use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::sync::oneshot;

use crate::plan_renderer::PlanRenderer;
use pg_plansight_core::analysis::engine::EngineResult;

#[derive(Debug, Clone, PartialEq)]
pub enum AnalysisStatus {
    NotStarted,
    Delayed(Instant), // Waiting for delay period
    Running,          // Analysis in progress
    Completed,        // Analysis finished
    Failed(String),   // Analysis failed with error
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummarySource {
    #[allow(dead_code)]
    LocalLlm,
    #[allow(dead_code)]
    LocalLlmLora,
    #[allow(dead_code)]
    CausalTemplate,
}

impl SummarySource {
    pub fn tag(self) -> &'static str {
        match self {
            SummarySource::LocalLlm => "[Local 52M LLM]",
            SummarySource::LocalLlmLora => "[Local 52M LLM + LoRA]",
            SummarySource::CausalTemplate => "[Causal Template]",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootCauseSummary {
    pub text: String,
    pub source: SummarySource,
    pub notice: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SummaryStatus {
    NotStarted,
    #[cfg_attr(not(feature = "llm-summary"), allow(dead_code))]
    Generating,
    Completed(RootCauseSummary),
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AnalysisTab {
    Statistics,
    Complexity,
    Metadata,
    Regression,
    AnalysisInsights,
}

/// The pane of the detail view that the arrow keys scroll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailPane {
    Analysis,
    Plan,
    Query,
}

/// View-specific state for query detail display.
/// Holds only lightweight UI state; syntax highlighting and query data are
/// owned by the parent [`ResultsState`].
pub struct QueryDetailView {
    // UI state
    pub query_scroll: u16,
    #[allow(dead_code)]
    pub plan_scroll: u16,
    pub plan_horizontal_scroll: u16,
    pub ascii_plan_scroll: u16,
    pub focused_pane: DetailPane,
    pub analysis_scroll: u16,
    pub analysis_max_scroll: Option<u16>,
    pub selected_tab: AnalysisTab,

    // Analysis state
    pub analysis_status: AnalysisStatus,
    pub analysis_result: Option<EngineResult>,
    pub analysis_receiver: Option<oneshot::Receiver<Result<EngineResult, String>>>,
    pub analysis_delay_timer: Option<Instant>,

    // Root-cause summary state
    pub summary_status: SummaryStatus,
    pub summary_cancel: Option<Arc<AtomicBool>>,
    pub summary_receiver: Option<oneshot::Receiver<Result<RootCauseSummary, String>>>,

    pub plan_renderer: PlanRenderer,
}

impl QueryDetailView {
    pub fn new() -> Self {
        Self {
            query_scroll: 0,
            plan_scroll: 0,
            plan_horizontal_scroll: 0,
            ascii_plan_scroll: 0,
            focused_pane: DetailPane::Analysis,
            analysis_scroll: 0,
            analysis_max_scroll: None,
            selected_tab: AnalysisTab::Statistics,
            analysis_status: AnalysisStatus::NotStarted,
            analysis_result: None,
            analysis_receiver: None,
            analysis_delay_timer: None,
            summary_status: SummaryStatus::NotStarted,
            summary_cancel: None,
            summary_receiver: None,
            plan_renderer: PlanRenderer::new(),
        }
    }

    #[allow(dead_code)]
    pub fn reset_scroll_positions(&mut self) {
        self.query_scroll = 0;
        self.plan_scroll = 0;
        self.plan_horizontal_scroll = 0;
        self.ascii_plan_scroll = 0;
        self.analysis_scroll = 0;
        self.analysis_max_scroll = None;
    }

    pub fn focus_next_pane(&mut self) {
        self.focused_pane = match self.focused_pane {
            DetailPane::Analysis => DetailPane::Plan,
            DetailPane::Plan => DetailPane::Query,
            DetailPane::Query => DetailPane::Analysis,
        };
    }

    /// Scroll the focused pane. Rendering limits the plan and query offsets to
    /// the content, because only the renderer knows the pane size.
    pub fn scroll_by(&mut self, lines: i16) {
        match self.focused_pane {
            DetailPane::Analysis => {
                let next = self.analysis_scroll.saturating_add_signed(lines);
                self.analysis_scroll = match self.analysis_max_scroll {
                    Some(max) if lines > 0 => next.min(max),
                    _ => next,
                };
            }
            DetailPane::Plan => {
                self.ascii_plan_scroll = self.ascii_plan_scroll.saturating_add_signed(lines);
            }
            DetailPane::Query => {
                self.query_scroll = self.query_scroll.saturating_add_signed(lines);
            }
        }
    }

    pub fn start_analysis_delay(&mut self) {
        self.analysis_delay_timer = Some(Instant::now());
        self.analysis_status = AnalysisStatus::Delayed(Instant::now());
    }

    /// Signal cooperative cancellation to any in-flight LLM summary task and
    /// drop its receiver handle.
    pub fn cancel_summary(&mut self) {
        if let Some(cancel) = self.summary_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.summary_receiver = None;
    }
}

impl Drop for QueryDetailView {
    fn drop(&mut self) {
        self.cancel_summary();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_initial_status_is_not_started() {
        let view = QueryDetailView::new();
        assert_eq!(view.analysis_status, AnalysisStatus::NotStarted);
    }

    #[test]
    fn test_initial_scroll_positions_are_zero() {
        let view = QueryDetailView::new();
        assert_eq!(view.query_scroll, 0);
        assert_eq!(view.ascii_plan_scroll, 0);
        assert_eq!(view.analysis_scroll, 0);
    }

    #[test]
    fn test_initial_analysis_result_is_none() {
        let view = QueryDetailView::new();
        assert!(view.analysis_result.is_none());
    }

    #[test]
    fn test_initial_tab_is_statistics() {
        let view = QueryDetailView::new();
        assert_eq!(view.selected_tab, AnalysisTab::Statistics);
    }

    #[test]
    fn test_start_analysis_delay_transitions_to_delayed() {
        let mut view = QueryDetailView::new();
        assert_eq!(view.analysis_status, AnalysisStatus::NotStarted);
        view.start_analysis_delay();
        assert!(
            matches!(view.analysis_status, AnalysisStatus::Delayed(_)),
            "Expected Delayed status after start_analysis_delay()"
        );
    }

    #[test]
    fn test_start_analysis_delay_sets_timer() {
        let mut view = QueryDetailView::new();
        assert!(view.analysis_delay_timer.is_none());
        view.start_analysis_delay();
        assert!(view.analysis_delay_timer.is_some());
    }

    #[test]
    fn test_reset_scroll_positions_clears_all_scrolls() {
        let mut view = QueryDetailView::new();
        view.query_scroll = 10;
        view.ascii_plan_scroll = 5;
        view.analysis_scroll = 7;
        view.reset_scroll_positions();
        assert_eq!(view.query_scroll, 0);
        assert_eq!(view.ascii_plan_scroll, 0);
        assert_eq!(view.analysis_scroll, 0);
    }

    #[test]
    fn test_cancel_summary_sets_atomic_flag() {
        let mut view = QueryDetailView::new();
        let cancel = Arc::new(AtomicBool::new(false));
        view.summary_cancel = Some(Arc::clone(&cancel));
        view.cancel_summary();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(view.summary_cancel.is_none());
        assert!(view.summary_receiver.is_none());
    }

    #[test]
    fn test_drop_cancels_in_flight_summary() {
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut view = QueryDetailView::new();
            view.summary_cancel = Some(Arc::clone(&cancel));
        }
        assert!(cancel.load(Ordering::Relaxed));
    }
}
