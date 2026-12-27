//! Streaming query grouping.
//!
//! The batch path ([`crate::log_parser::PostgreSQLLogParser::get_processed_queries`])
//! needs every [`QueryPlan`] of the run in memory at once, at several times the
//! size of the log. [`QueryGrouper`] folds each [`PlanEntry`] into its group as
//! it is read and keeps only the group's representative, still unparsed. So
//!
//! * peak memory is `distinct fingerprints x sizeof(PlanEntry) + executions x 24
//!   bytes`, not `executions x sizeof(QueryPlan)`. Literals are parameterized
//!   away, so the number of fingerprints depends on the application and not on
//!   the length of the log.
//! * the query text is normalized once per distinct text, and a plan tree is
//!   built once per group, when the group is finished.
//!
//! Two honest caveats on the memory formula:
//!
//! * The 24 bytes is `sizeof(ExecutionRecord)`, but the vector holding them
//!   grows by doubling, so the real cost is 24 bytes per *capacity* slot — up to
//!   2x the naive figure — and `finalize_group` transiently allocates a
//!   further 8 bytes per execution for the duration sort. Budget ~1.7x the
//!   formula's second term.
//! * Parsing several files in parallel gives each file its own grouper, so the
//!   first term is multiplied by however many are alive at once. The merge is a
//!   rayon `reduce`, which folds adjacent results as they finish rather than
//!   holding all of them, so that is bounded by the in-flight set rather than by
//!   the file count.
//!
//! The output is intended to be *identical* to the batch path, not merely
//! equivalent: same representative (slowest, last-wins on ties), same execution
//! order within a group, same statistics. `streamed_grouping_matches_batched`
//! asserts exactly that, against the batch path as the oracle.

use chrono::{DateTime, Utc};
use hashbrown::HashMap;
use std::sync::Arc;

use crate::models::{DateFilter, ExecutionRecord, ProcessedQuery, QueryGroupStatistics, QueryPlan};
use crate::parser_utils::QueryStatisticsCalculator;
use crate::parsing::PlanEntry;
use crate::sql_analysis::normalize_query_enhanced;

/// Upper bound on the persistent fingerprint cache. Long-lived groupers (the
/// exporter daemon reuses one across poll cycles) otherwise grow an entry per
/// distinct raw query text forever.
const MAX_FINGERPRINT_CACHE_ENTRIES: usize = 100_000;

/// Distinct-fingerprint count at which a memory warning is emitted.
///
/// With streaming grouping this — not the execution count — is what drives peak
/// memory, since one representative plan is retained per fingerprint. A normal
/// workload settles in the hundreds; reaching this many means normalization is
/// failing to collapse something (each malformed statement falls back to a
/// per-text fingerprint) and memory will grow with the log.
///
/// The number is chosen so the warning is still actionable. A retained group
/// measures ~7.4 KB (representative plan plus its execution vector), so 50,000
/// groups is roughly 370 MB already committed — enough to be worth reporting,
/// while an earlier warning at the previous 200,000 would only have arrived
/// past 1.5 GB, by which point an operator can no longer do anything about it.
pub const GROUP_RETENTION_WARN_THRESHOLD: usize = 50_000;

/// Bounded cache from the hash of a query text to its fingerprint.
///
/// Distinct *texts* are unbounded even when distinct *fingerprints* are not,
/// since `WHERE id = 1` and `WHERE id = 2` are two texts with one fingerprint.
/// So the cache keeps two generations: when the recent one is full, it replaces
/// the previous one. An entry that is still in use moves back to the recent
/// generation, so the texts that repeat stay cached.
#[derive(Debug)]
struct FingerprintCache {
    generation_size: usize,
    recent: HashMap<u64, u64>,
    previous: HashMap<u64, u64>,
}

impl FingerprintCache {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            generation_size: (capacity / 2).max(1),
            recent: HashMap::new(),
            previous: HashMap::new(),
        }
    }

    fn get(&mut self, text_hash: u64) -> Option<u64> {
        if let Some(fingerprint) = self.recent.get(&text_hash) {
            return Some(*fingerprint);
        }
        let fingerprint = self.previous.remove(&text_hash)?;
        self.insert(text_hash, fingerprint);
        Some(fingerprint)
    }

    fn insert(&mut self, text_hash: u64, fingerprint: u64) {
        if self.recent.len() >= self.generation_size {
            self.previous = std::mem::take(&mut self.recent);
        }
        self.recent.insert(text_hash, fingerprint);
    }

    fn clear(&mut self) {
        self.recent.clear();
        self.previous.clear();
    }

    fn len(&self) -> usize {
        self.recent.len() + self.previous.len()
    }
}

/// The fingerprint of a statement: xxh3 of its normalized text. Every public id
/// is this number as 16 hexadecimal digits.
pub(crate) fn normalized_fingerprint(normalized_query: &str) -> u64 {
    xxhash_rust::xxh3::xxh3_64(normalized_query.as_bytes())
}

/// Key of a group in the grouper's map. Plans without a database are keyed by the
/// bare fingerprint; otherwise the database is appended, so one statement in two
/// databases forms two groups. The key is internal: public ids come from
/// [`ProcessedQuery::fingerprint`], never from the key.
pub fn group_key(fingerprint: &str, database: &str) -> String {
    format!("{fingerprint}\u{1f}{database}")
}

/// What a [`QueryGrouper`] groups by: the statement and its database.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct GroupId {
    pub(crate) fingerprint: u64,
    pub(crate) database: Option<Arc<str>>,
}

impl GroupId {
    /// The key of this group in the finished map.
    pub(crate) fn into_key(self) -> String {
        let fingerprint = format!("{:016x}", self.fingerprint);
        match self.database {
            Some(database) => group_key(&fingerprint, &database),
            None => fingerprint,
        }
    }
}

/// One fingerprint's in-progress aggregate: the representative plan plus the
/// lightweight per-execution records the statistics are computed from.
#[derive(Debug)]
struct GroupAccumulator {
    /// Slowest execution seen so far. Ties resolve to the *last* one, matching
    /// the batch path's `is_ge` comparison against `Iterator::max_by`.
    representative: PlanEntry,
    /// The normalized query, if it was at hand when the group was created. All
    /// executions of a group share it.
    normalized_query: Option<String>,
    executions: Vec<ExecutionRecord>,
    min_timestamp: DateTime<Utc>,
    max_timestamp: DateTime<Utc>,
}

impl GroupAccumulator {
    fn new(entry: PlanEntry, normalized_query: Option<String>) -> Self {
        let timestamp = entry.timestamp();
        let duration_ms = entry.duration_ms();
        Self {
            representative: entry,
            normalized_query,
            executions: vec![ExecutionRecord {
                timestamp,
                duration_ms,
            }],
            min_timestamp: timestamp,
            max_timestamp: timestamp,
        }
    }

    fn push(&mut self, entry: PlanEntry) {
        let timestamp = entry.timestamp();
        self.min_timestamp = self.min_timestamp.min(timestamp);
        self.max_timestamp = self.max_timestamp.max(timestamp);
        self.executions.push(ExecutionRecord {
            timestamp,
            duration_ms: entry.duration_ms(),
        });
        self.offer_representative(entry);
        // The entry is dropped here unless it became the representative — this
        // is the whole point of the streaming path.
    }

    /// `is_ge` makes the LAST maximum win on duration ties, matching
    /// `Iterator::max_by`; `total_cmp` orders NaN deterministically instead of
    /// collapsing to `false` the way `>=` would.
    fn offer_representative(&mut self, entry: PlanEntry) {
        let current = self.representative.duration_ms();
        if entry.duration_ms().total_cmp(&current).is_ge() {
            self.representative = entry;
        }
    }

    /// Fold `other` in, preserving the ordering semantics of a single sequential
    /// pass in which every execution of `self` preceded every execution of
    /// `other`. Callers must merge in that order (see
    /// `PostgreSQLLogParser::parse_multiple_files_async`, which merges per-file
    /// groupers in file order).
    fn merge(&mut self, other: GroupAccumulator) {
        self.min_timestamp = self.min_timestamp.min(other.min_timestamp);
        self.max_timestamp = self.max_timestamp.max(other.max_timestamp);
        self.executions.extend(other.executions);
        self.normalized_query = self.normalized_query.take().or(other.normalized_query);
        self.offer_representative(other.representative);
    }

    fn finish(self) -> Option<ProcessedQuery> {
        match self.representative.build(self.normalized_query, None) {
            Ok(plan) => Some(finalize_group(
                plan,
                self.executions,
                self.min_timestamp,
                self.max_timestamp,
            )),
            Err(e) => {
                // `PlanEntry` checks a plan when it is read, so this is a bug.
                tracing::error!(error = %e, "Dropping a query group without a usable plan");
                None
            }
        }
    }
}

/// Assemble the statistics for one group. Shared by the streaming path and by
/// [`PostgreSQLLogParser::get_processed_queries`] so the two cannot drift.
pub(crate) fn finalize_group(
    representative_plan: QueryPlan,
    executions: Vec<ExecutionRecord>,
    min_timestamp: DateTime<Utc>,
    max_timestamp: DateTime<Utc>,
) -> ProcessedQuery {
    let count = executions.len();

    // Sum/mean/std-dev/min/max/percentiles in one fused calculation with a
    // single shared sort.
    let mut durations: Vec<f64> = executions.iter().map(|e| e.duration_ms).collect();
    let stats = QueryStatisticsCalculator::calculate_group_duration_stats(&mut durations);
    let hourly_histogram = QueryStatisticsCalculator::generate_hourly_histogram(&executions);

    let statistics = QueryGroupStatistics {
        count,
        total_duration_ms: stats.total,
        min_duration_ms: stats.min,
        max_duration_ms: stats.max,
        mean_duration_ms: stats.mean,
        std_dev_ms: stats.std_dev,
        min_timestamp,
        max_timestamp,
        percentiles: stats.percentiles,
        hourly_histogram,
        executions,
    };

    ProcessedQuery {
        representative_plan,
        statistics,
        // Phase 2/3 analysis stays lazy — the TUI fills these in after grouping.
        complexity_score: None,
        metadata: None,
        regression_analysis: None,
        plan_analysis: None,
        imported_fingerprint: None,
    }
}

/// Folds plans into per-fingerprint groups as they are produced, retaining one
/// representative plan per group rather than every plan of the run.
///
/// The fingerprint cache survives [`take_groups`](Self::take_groups), so a
/// long-lived caller (the exporter reuses one grouper across poll cycles) keeps
/// a warm cache while still getting per-cycle isolation of the group map.
#[derive(Debug)]
pub struct QueryGrouper {
    groups: HashMap<GroupId, GroupAccumulator>,
    cache: FingerprintCache,
    /// Optional time window. Applied before folding so out-of-window plans are
    /// never retained — the batch path filtered only after every plan of every
    /// file was already resident, which made `--since` useless for memory.
    filter: Option<DateFilter>,
    /// Stop folding after this many *accepted* plans (0 = unlimited).
    max_plans: usize,
    accepted: usize,
    truncated: bool,
    /// Distinct-fingerprint count that triggers the high-cardinality warning.
    /// Overridable so the behaviour is testable without folding a threshold's
    /// worth of real plans, and so an embedder under tighter memory limits than
    /// a CLI — the pg extension runs inside a backend — can lower it.
    group_warn_threshold: usize,
    /// Emit the high-cardinality warning at most once per grouper. Deliberately
    /// *not* reset by [`take_groups`](Self::take_groups): the point is one
    /// report per process, not one per poll cycle.
    retention_warned: bool,
}

impl QueryGrouper {
    pub fn new() -> Self {
        Self {
            groups: HashMap::new(),
            cache: FingerprintCache::with_capacity(MAX_FINGERPRINT_CACHE_ENTRIES),
            filter: None,
            max_plans: 0,
            accepted: 0,
            truncated: false,
            group_warn_threshold: GROUP_RETENTION_WARN_THRESHOLD,
            retention_warned: false,
        }
    }

    /// Drop plans outside `filter` instead of folding them.
    pub fn with_filter(mut self, filter: DateFilter) -> Self {
        self.filter = Some(filter);
        self
    }

    /// Stop accepting plans after `max_plans` (`0` disables the cap). Plans past
    /// the cap are dropped and [`truncated`](Self::truncated) becomes true;
    /// which plans survive is the same "first N in parse order" the batch path's
    /// `&plans[..max]` slice produced.
    pub fn with_max_plans(mut self, max_plans: usize) -> Self {
        self.max_plans = max_plans;
        self
    }

    /// Override the distinct-fingerprint count at which the high-cardinality
    /// warning fires (see [`GROUP_RETENTION_WARN_THRESHOLD`]).
    pub fn with_group_warn_threshold(mut self, threshold: usize) -> Self {
        self.group_warn_threshold = threshold;
        self
    }

    /// True once the high-cardinality warning has fired for this grouper.
    pub fn warned_high_cardinality(&self) -> bool {
        self.retention_warned
    }

    /// Change the plan cap on an existing grouper.
    ///
    /// Distinct from [`with_max_plans`](Self::with_max_plans) because a
    /// long-lived caller must be able to apply a reconfiguration — the exporter
    /// reloads its config on SIGHUP — without rebuilding the grouper and
    /// throwing away its warm fingerprint cache.
    pub fn set_max_plans(&mut self, max_plans: usize) {
        self.max_plans = max_plans;
    }

    /// True once the plan cap has been reached, so the caller can stop reading.
    pub fn is_full(&self) -> bool {
        self.max_plans > 0 && self.accepted >= self.max_plans
    }

    /// True if any plan was dropped because the cap was reached.
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Record that input was dropped because the cap was reached. The read loop
    /// calls this when it stops early with bytes still pending; `fold` cannot
    /// observe it itself, since a full grouper is never offered another plan.
    pub fn mark_truncated(&mut self) {
        self.truncated = true;
    }

    /// Number of plans folded in (excludes filtered and truncated plans).
    pub fn accepted(&self) -> usize {
        self.accepted
    }

    /// Number of distinct fingerprints seen so far — the term that drives peak
    /// memory on the streaming path.
    pub fn group_count(&self) -> usize {
        self.groups.len()
    }

    pub fn fingerprint_cache_size(&self) -> usize {
        self.cache.len()
    }

    pub fn clear_fingerprint_cache(&mut self) {
        self.cache.clear();
    }

    /// The fingerprint of an entry, and the normalized query if it had to be
    /// computed.
    fn resolve(&mut self, entry: &PlanEntry) -> (u64, Option<String>) {
        if let Some(normalized) = entry.normalized_query() {
            return (normalized_fingerprint(normalized), None);
        }
        let query_text = entry.query_text();
        let text_hash = xxhash_rust::xxh3::xxh3_64(query_text.as_bytes());
        if let Some(fingerprint) = self.cache.get(text_hash) {
            return (fingerprint, None);
        }
        // A statement that sqlparser rejects keeps its text, so such statements
        // group by exact text rather than collapsing into one bucket.
        let normalized = normalize_query_enhanced(query_text)
            .map_or_else(|_| query_text.to_string(), |result| result.normalized_sql);
        let fingerprint = normalized_fingerprint(&normalized);
        self.cache.insert(text_hash, fingerprint);
        (fingerprint, Some(normalized))
    }

    /// Fold one execution into its group. Returns false if it was dropped
    /// (outside the time window, or past the plan cap).
    pub fn fold(&mut self, entry: impl Into<PlanEntry>) -> bool {
        self.fold_and_identify(entry).is_some()
    }

    /// [`fold`](Self::fold), and return the fingerprint of the statement, or `None` if
    /// the execution was dropped. [`ProcessedQuery::fingerprint`] is the same number as
    /// 16 hexadecimal digits.
    pub fn fold_and_identify(&mut self, entry: impl Into<PlanEntry>) -> Option<u64> {
        let entry = entry.into();
        if let Some(filter) = &self.filter
            && !filter.matches(entry.timestamp())
        {
            return None;
        }
        if self.is_full() {
            self.truncated = true;
            return None;
        }
        self.accepted += 1;

        let (fingerprint, normalized_query) = self.resolve(&entry);
        let id = GroupId {
            fingerprint,
            database: entry.database().cloned(),
        };
        match self.groups.get_mut(&id) {
            Some(group) => group.push(entry),
            None => {
                self.groups
                    .insert(id, GroupAccumulator::new(entry, normalized_query));
                self.warn_if_high_cardinality();
            }
        }
        Some(fingerprint)
    }

    /// Report once per grouper that the retained-representative count has grown
    /// past the point where it drives memory.
    ///
    /// Called from every path that can add a group — `fold` and `merge` alike.
    /// Checking only `fold` missed the multi-file case entirely, where each
    /// file's grouper can stay under the threshold and only the merged map
    /// exceeds it.
    fn warn_if_high_cardinality(&mut self) {
        if self.retention_warned || self.groups.len() < self.group_warn_threshold {
            return;
        }
        self.retention_warned = true;
        tracing::warn!(
            groups = self.groups.len(),
            "Very large number of distinct query fingerprints. One representative \
             plan is retained per fingerprint, so memory grows with this count. \
             A normal workload settles in the hundreds; this many usually means \
             normalization is not collapsing something (statements sqlparser \
             cannot parse fall back to grouping by exact text). Narrow the window \
             with --since/--until if this run is at risk of exhausting memory."
        );
    }

    /// Fold every plan of `other` in. `other` must cover a range that follows
    /// `self`'s in parse order, so that representatives and execution ordering
    /// match a single sequential pass.
    pub fn merge(&mut self, other: QueryGrouper) {
        self.accepted += other.accepted;
        self.truncated |= other.truncated;
        for (id, group) in other.groups {
            match self.groups.get_mut(&id) {
                Some(existing) => existing.merge(group),
                None => {
                    self.groups.insert(id, group);
                }
            }
        }
        self.warn_if_high_cardinality();
    }

    /// Finalize and take the accumulated groups, leaving the grouper empty and
    /// ready to accumulate again. The fingerprint cache is deliberately kept.
    pub fn take_groups(&mut self) -> HashMap<String, ProcessedQuery> {
        self.accepted = 0;
        self.truncated = false;
        let groups = std::mem::take(&mut self.groups);
        finalize_groups(groups)
    }

    /// Consume the grouper and produce its groups.
    pub fn finish(mut self) -> HashMap<String, ProcessedQuery> {
        self.take_groups()
    }
}

/// Finalize every group, in parallel where the feature allows.
fn finalize_groups(groups: HashMap<GroupId, GroupAccumulator>) -> HashMap<String, ProcessedQuery> {
    let finish = |(id, group): (GroupId, GroupAccumulator)| Some((id.into_key(), group.finish()?));
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        groups.into_par_iter().filter_map(finish).collect()
    }
    #[cfg(not(feature = "parallel"))]
    {
        groups.into_iter().filter_map(finish).collect()
    }
}

impl Default for QueryGrouper {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_cache_keeps_the_texts_that_repeat() {
        let mut cache = FingerprintCache::with_capacity(4);
        cache.insert(1, 10);
        for text in 2..50 {
            assert_eq!(cache.get(1), Some(10), "text 1 repeats, so it stays");
            cache.insert(text, text);
            assert!(cache.len() <= 4, "the cache stays within its capacity");
        }
        assert_eq!(cache.get(2), None, "text 2 did not repeat");
        assert_eq!(cache.get(49), Some(49));
        cache.clear();
        assert_eq!((cache.len(), cache.get(1)), (0, None));
    }

    #[test]
    fn take_groups_resets_groups_but_keeps_the_cache() {
        let mut grouper = QueryGrouper::new();
        let entry = crate::capture::plan_entry_from_capture(
            chrono::Utc::now(),
            1.0,
            "SELECT 1".to_string(),
            "Result  (cost=0.00..0.01 rows=1 width=4)",
        )
        .unwrap();
        assert!(grouper.fold(entry));
        assert_eq!(grouper.group_count(), 1);

        let first = grouper.take_groups();
        assert_eq!(first.len(), 1);
        assert_eq!(grouper.group_count(), 0, "groups reset for the next batch");
        assert_eq!(grouper.accepted(), 0);
        assert!(
            grouper.fingerprint_cache_size() > 0,
            "the fingerprint cache must survive so a long-lived caller stays warm"
        );
    }

    fn plan_in(database: Option<&str>, sql: &str) -> QueryPlan {
        let mut plan = crate::capture::query_plan_from_capture(
            chrono::Utc::now(),
            1.0,
            sql.to_string(),
            "Result  (cost=0.00..0.01 rows=1 width=4)",
        )
        .unwrap();
        plan.database = database.map(std::sync::Arc::from);
        plan
    }

    #[test]
    fn one_statement_in_two_databases_forms_two_groups_with_one_fingerprint() {
        let mut grouper = QueryGrouper::new();
        grouper.fold(plan_in(Some("shop"), "SELECT * FROM t WHERE id = 1"));
        grouper.fold(plan_in(Some("crm"), "SELECT * FROM t WHERE id = 2"));
        grouper.fold(plan_in(Some("shop"), "SELECT * FROM t WHERE id = 3"));
        let groups = grouper.take_groups();
        assert_eq!(groups.len(), 2);
        let expected = crate::calculate_query_fingerprint("SELECT * FROM t WHERE id = 1").unwrap();
        for query in groups.values() {
            assert_eq!(query.fingerprint(), expected);
        }
        let shop = groups
            .values()
            .find(|q| q.database() == Some("shop"))
            .unwrap();
        assert_eq!(shop.statistics.count, 2);
    }

    #[test]
    fn fold_and_identify_returns_the_fingerprint_that_the_group_reports() {
        let mut grouper = QueryGrouper::new().with_max_plans(2);
        let first = grouper.fold_and_identify(plan_in(None, "SELECT * FROM t WHERE id = 1"));
        let second = grouper.fold_and_identify(plan_in(None, "SELECT * FROM t WHERE id = 2"));
        assert_eq!(first, second);
        let dropped = grouper.fold_and_identify(plan_in(None, "SELECT * FROM t WHERE id = 3"));
        assert_eq!(dropped, None, "the plan is past the cap");
        let groups = grouper.take_groups();
        assert_eq!(groups.len(), 1);
        let reported = groups.values().next().unwrap().fingerprint();
        assert_eq!(first.map(|f| format!("{f:016x}")), Some(reported));
    }

    #[test]
    fn without_a_database_the_group_key_is_the_bare_fingerprint() {
        let mut grouper = QueryGrouper::new();
        grouper.fold(plan_in(None, "SELECT * FROM t WHERE id = 1"));
        let groups = grouper.take_groups();
        let (key, query) = groups.iter().next().unwrap();
        assert_eq!(*key, query.fingerprint());
        assert_eq!(query.database(), None);
    }
}
