//! One logged execution, before its plan tree is built.
//!
//! A log holds many executions per statement, and grouping keeps the plan of
//! only one of them. So the parser hands over a [`PlanEntry`], which is cheap,
//! and the full [`QueryPlan`] is built only for the entries that need it.

use crate::parser_utils::format_sql_query;
use crate::parsing::errors::{ParseError, ParseResult};
use crate::plan_parser::PlanParser;
use crate::sql_analysis::normalize_query_enhanced;
use crate::{
    JsonPlan, NodeType, ParsedPlan, PlanCost, PlanNode, PlanSource, PlanSourceFormat, QueryPlan,
};
use chrono::{DateTime, Utc};
use serde::Deserialize as _;
use std::sync::Arc;

/// An execution read from a log or captured in the server.
///
/// The constructors reject a plan that [`into_query_plan`](Self::into_query_plan)
/// could not turn into a tree. A caller can therefore count an entry and drop it
/// without ever building the tree.
#[derive(Debug)]
pub struct PlanEntry(Entry);

#[derive(Debug)]
enum Entry {
    Raw(RawEntry),
    Built(Box<QueryPlan>),
}

#[derive(Debug)]
struct RawEntry {
    timestamp: DateTime<Utc>,
    duration_ms: f64,
    query_text: String,
    database: Option<Arc<str>>,
    plan: RawPlan,
}

#[derive(Debug)]
enum RawPlan {
    NotCaptured,
    Text(String),
    Json(Box<JsonDocument>),
}

#[derive(Debug)]
struct JsonDocument {
    raw: RawJson,
    plan: JsonPlan,
}

#[derive(Debug)]
enum RawJson {
    /// The plan object as logged.
    Object(serde_json::Value),
    /// The text of an exported plan.
    Text(String),
}

impl PlanEntry {
    /// An entry with a plan in PostgreSQL's text format.
    pub fn from_text(
        timestamp: DateTime<Utc>,
        duration_ms: f64,
        query_text: String,
        plan_text: String,
    ) -> ParseResult<Self> {
        if plan_text.trim().is_empty() {
            return Err(ParseError::EmptyInput {
                expected: "text plan content".to_string(),
            });
        }
        PlanParser::check_text_plan(&plan_text).map_err(text_plan_error)?;
        Ok(Self::raw(
            timestamp,
            duration_ms,
            query_text,
            RawPlan::Text(plan_text),
        ))
    }

    /// An entry with a plan in PostgreSQL's JSON format. `document` is the
    /// object that holds the `Plan` key.
    pub fn from_json(
        timestamp: DateTime<Utc>,
        duration_ms: f64,
        query_text: String,
        document: serde_json::Value,
    ) -> ParseResult<Self> {
        let plan = JsonPlan::deserialize(&document).map_err(json_schema_error)?;
        Ok(Self::raw(
            timestamp,
            duration_ms,
            query_text,
            RawPlan::Json(Box::new(JsonDocument {
                raw: RawJson::Object(document),
                plan,
            })),
        ))
    }

    /// An entry with the text of a plan that was stored in either format.
    pub fn from_stored(
        timestamp: DateTime<Utc>,
        duration_ms: f64,
        query_text: String,
        format: PlanSourceFormat,
        plan: String,
    ) -> ParseResult<Self> {
        if format == PlanSourceFormat::Text {
            return Self::from_text(timestamp, duration_ms, query_text, plan);
        }
        let parsed = JsonPlan::from_text(&plan)?;
        Ok(Self::raw(
            timestamp,
            duration_ms,
            query_text,
            RawPlan::Json(Box::new(JsonDocument {
                raw: RawJson::Text(plan),
                plan: parsed,
            })),
        ))
    }

    /// An entry that has only a query text and a duration.
    pub fn without_plan(timestamp: DateTime<Utc>, duration_ms: f64, query_text: String) -> Self {
        Self::raw(timestamp, duration_ms, query_text, RawPlan::NotCaptured)
    }

    fn raw(timestamp: DateTime<Utc>, duration_ms: f64, query_text: String, plan: RawPlan) -> Self {
        Self(Entry::Raw(RawEntry {
            timestamp,
            duration_ms,
            query_text,
            database: None,
            plan,
        }))
    }

    /// Set the database that the statement ran in.
    pub fn with_database(mut self, database: Option<Arc<str>>) -> Self {
        match &mut self.0 {
            Entry::Raw(raw) => raw.database = database,
            Entry::Built(plan) => plan.database = database,
        }
        self
    }

    pub fn timestamp(&self) -> DateTime<Utc> {
        match &self.0 {
            Entry::Raw(raw) => raw.timestamp,
            Entry::Built(plan) => plan.timestamp,
        }
    }

    pub fn duration_ms(&self) -> f64 {
        match &self.0 {
            Entry::Raw(raw) => raw.duration_ms,
            Entry::Built(plan) => plan.duration_ms,
        }
    }

    pub fn query_text(&self) -> &str {
        match &self.0 {
            Entry::Raw(raw) => &raw.query_text,
            Entry::Built(plan) => &plan.query_text,
        }
    }

    pub fn database(&self) -> Option<&Arc<str>> {
        match &self.0 {
            Entry::Raw(raw) => raw.database.as_ref(),
            Entry::Built(plan) => plan.database.as_ref(),
        }
    }

    /// The normalized query, when a finished plan already carries it.
    pub(crate) fn normalized_query(&self) -> Option<&str> {
        match &self.0 {
            Entry::Raw(_) => None,
            Entry::Built(plan) => Some(&plan.normalized_query),
        }
    }

    /// Normalize the query and build the plan tree.
    pub fn into_query_plan(self) -> ParseResult<QueryPlan> {
        self.build(None, None)
    }

    /// Build the plan tree. The caller passes the forms of the query text that it
    /// already has, so that they are not computed again.
    pub fn build(
        self,
        normalized_query: Option<String>,
        formatted_query: Option<String>,
    ) -> ParseResult<QueryPlan> {
        let raw = match self.0 {
            Entry::Raw(raw) => raw,
            Entry::Built(plan) => return Ok(*plan),
        };
        let (source, parsed) = raw.plan.build()?;
        let normalized_query = match normalized_query {
            Some(normalized) => normalized,
            None => {
                normalize_query_enhanced(&raw.query_text)
                    .map_err(|e| ParseError::NormalizationError {
                        message: format!("Failed to normalize query: {e}"),
                    })?
                    .normalized_sql
            }
        };
        Ok(QueryPlan {
            database: raw.database,
            timestamp: raw.timestamp,
            duration_ms: raw.duration_ms,
            formatted_query: formatted_query.unwrap_or_else(|| format_sql_query(&raw.query_text)),
            normalized_query,
            query_text: raw.query_text,
            source,
            parsed,
        })
    }
}

impl From<QueryPlan> for PlanEntry {
    fn from(plan: QueryPlan) -> Self {
        Self(Entry::Built(Box::new(plan)))
    }
}

impl RawPlan {
    fn build(self) -> ParseResult<(PlanSource, ParsedPlan)> {
        match self {
            Self::NotCaptured => Ok((
                PlanSource::Text {
                    raw_text: String::new(),
                },
                ParsedPlan::new(PlanNode::new(
                    NodeType::Unknown("(plan not captured)".to_string()),
                    PlanCost {
                        startup_cost: 0.0,
                        min_total_cost: 0.0,
                        max_total_cost: 0.0,
                        estimated_rows: 0,
                        estimated_width: 0,
                    },
                    String::new(),
                )),
            )),
            Self::Text(raw_text) => {
                let parsed = ParsedPlan::from_text_plan(&raw_text).map_err(text_plan_error)?;
                Ok((PlanSource::Text { raw_text }, parsed))
            }
            Self::Json(document) => {
                let JsonDocument { raw, plan } = *document;
                let parsed = ParsedPlan::from_json_plan_struct(&plan).map_err(|e| {
                    ParseError::InvalidJsonFormat {
                        message: "Failed to convert JSON plan to a structured plan".to_string(),
                        json_error: format!("{e:?}"),
                    }
                })?;
                Ok((
                    PlanSource::Json {
                        raw_json: match raw {
                            // `EXPLAIN (FORMAT JSON)` prints a one-element array,
                            // and exports use that form for both log formats.
                            RawJson::Object(plan) => {
                                serde_json::Value::Array(vec![plan]).to_string()
                            }
                            RawJson::Text(text) => text,
                        },
                        parsed_json: plan,
                    },
                    parsed,
                ))
            }
        }
    }
}

impl JsonPlan {
    /// Read a JSON plan document. PostgreSQL produces two shapes: EXPLAIN
    /// (FORMAT JSON) prints an array of plans, and auto_explain logs one object.
    pub fn from_text(json: &str) -> ParseResult<Self> {
        let document: serde_json::Value =
            serde_json::from_str(json).map_err(|e| ParseError::InvalidJsonFormat {
                message: "Input is not valid JSON".to_string(),
                json_error: e.to_string(),
            })?;
        let plan = match document {
            serde_json::Value::Array(plans) => {
                plans
                    .into_iter()
                    .next()
                    .ok_or_else(|| ParseError::MissingJsonPlanData {
                        message: "JSON plan array is empty".to_string(),
                        field: "Plan".to_string(),
                    })?
            }
            plan => plan,
        };
        serde_json::from_value(plan).map_err(json_schema_error)
    }
}

fn json_schema_error(error: serde_json::Error) -> ParseError {
    ParseError::InvalidJsonFormat {
        message: "JSON does not match the PostgreSQL plan schema".to_string(),
        json_error: error.to_string(),
    }
}

fn text_plan_error(error: crate::plan_parser::ParseError) -> ParseError {
    ParseError::InvalidNodeStructure {
        message: "Failed to parse text plan".to_string(),
        context: format!("{error:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_plan_that_cannot_be_read_is_an_error() {
        let stored = |format, plan: &str| {
            PlanEntry::from_stored(Utc::now(), 1.0, "SELECT 1".into(), format, plan.into())
                .expect_err("the plan is not readable")
        };
        use ParseError::{EmptyInput, InvalidJsonFormat, MissingJsonPlanData};
        let text = PlanSourceFormat::Text;
        let json = PlanSourceFormat::Json;
        assert!(matches!(stored(text.clone(), " \n"), EmptyInput { .. }));
        stored(text, "no plan here");
        assert!(matches!(
            stored(json.clone(), "[]"),
            MissingJsonPlanData { .. }
        ));
        assert!(matches!(
            stored(json.clone(), "not json"),
            InvalidJsonFormat { .. }
        ));
        assert!(matches!(
            stored(json, r#"{"Plan": 1}"#),
            InvalidJsonFormat { .. }
        ));
    }
}
