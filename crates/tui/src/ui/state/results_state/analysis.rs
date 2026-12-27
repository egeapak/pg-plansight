//! Background work of the detail view: the plan analysis and the summary.

#[cfg(feature = "llm-summary")]
use super::llm::start_summary;
use crate::ui::app::LlmConfig;
use crate::ui::state::query_detail_view::{
    AnalysisStatus, QueryDetailView, RootCauseSummary, SummaryStatus,
};
use hashbrown::HashMap;
use pg_plansight_core::ProcessedQuery;
#[cfg(not(feature = "llm-summary"))]
use pg_plansight_core::analysis::engine::EngineResult;
use pg_plansight_core::analysis::{AnalysisContext, engine::AnalysisEngineBuilder};

/// Start the work that is due, and collect the work that has finished.
pub(super) fn update_analysis(
    detail_view: &mut QueryDetailView,
    query_fingerprint: &str,
    query: &ProcessedQuery,
    total_db_time_ms: f64,
    llm_config: &LlmConfig,
    summary_cache: &mut HashMap<String, RootCauseSummary>,
) {
    // Check if we need to start analysis
    if let AnalysisStatus::Delayed(start_time) = detail_view.analysis_status
        && start_time.elapsed().as_millis() >= 200
    {
        start_analysis(detail_view, query, total_db_time_ms);
    }

    // Check for analysis completion
    if let Some(receiver) = &mut detail_view.analysis_receiver {
        match receiver.try_recv() {
            Ok(Ok(result)) => {
                detail_view.analysis_result = Some(result);
                detail_view.analysis_status = AnalysisStatus::Completed;
                detail_view.analysis_receiver = None;
            }
            Ok(Err(error)) => {
                detail_view.analysis_status = AnalysisStatus::Failed(error);
                detail_view.analysis_receiver = None;
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                detail_view.analysis_status =
                    AnalysisStatus::Failed("Analysis task terminated unexpectedly".to_string());
                detail_view.analysis_receiver = None;
            }
        }
    }

    // Once plan analysis is available, trigger Root-Cause Summary generation if not started.
    if detail_view.summary_status == SummaryStatus::NotStarted {
        let analysis_ref = detail_view
            .analysis_result
            .as_ref()
            .or(query.plan_analysis.as_ref());
        if let Some(plan_analysis) = analysis_ref.cloned() {
            start_summary(
                detail_view,
                query_fingerprint,
                query,
                &plan_analysis,
                llm_config,
                summary_cache,
            );
        }
    }

    // Poll in-flight summary generation
    if let Some(receiver) = &mut detail_view.summary_receiver {
        match receiver.try_recv() {
            Ok(Ok(summary)) => {
                summary_cache.insert(query_fingerprint.to_string(), summary.clone());
                detail_view.summary_status = SummaryStatus::Completed(summary);
                detail_view.summary_receiver = None;
                detail_view.summary_cancel = None;
            }
            Ok(Err(error)) => {
                detail_view.summary_status = SummaryStatus::Failed(error);
                detail_view.summary_receiver = None;
                detail_view.summary_cancel = None;
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                if matches!(detail_view.summary_status, SummaryStatus::Generating) {
                    detail_view.summary_status =
                        SummaryStatus::Failed("Summary generation cancelled".to_string());
                }
                detail_view.summary_receiver = None;
                detail_view.summary_cancel = None;
            }
        }
    }
}

pub(super) fn start_analysis(
    detail_view: &mut QueryDetailView,
    query: &ProcessedQuery,
    total_db_time_ms: f64,
) {
    // Reuse precomputed plan analysis from post-processing when available.
    if let Some(existing) = &query.plan_analysis {
        detail_view.analysis_result = Some(existing.clone());
        detail_view.analysis_status = AnalysisStatus::Completed;
        return;
    }

    let parsed_plan = query.representative_plan.parsed.clone();
    let context = AnalysisContext::for_query(query, total_db_time_ms);

    let run_engine = move || {
        let engine = AnalysisEngineBuilder::new()
            .with_default_analyzers()
            .build();
        engine.analyze(&parsed_plan, &context)
    };

    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        detail_view.analysis_receiver = Some(rx);
        detail_view.analysis_status = AnalysisStatus::Running;
        handle.spawn_blocking(move || {
            let result = run_engine();
            let _ = tx.send(Ok(result));
        });
    } else {
        // Synchronous fallback for non-tokio unit tests.
        detail_view.analysis_result = Some(run_engine());
        detail_view.analysis_status = AnalysisStatus::Completed;
    }
}

#[cfg(not(feature = "llm-summary"))]
fn start_summary(
    detail_view: &mut QueryDetailView,
    _query_fingerprint: &str,
    _query: &ProcessedQuery,
    _plan_analysis: &EngineResult,
    _llm_config: &LlmConfig,
    _summary_cache: &mut HashMap<String, RootCauseSummary>,
) {
    detail_view.summary_status = SummaryStatus::Failed(
        "Root-cause summary unavailable (built without `llm-summary` feature).".to_string(),
    );
}
