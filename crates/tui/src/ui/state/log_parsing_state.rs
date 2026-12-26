use async_trait::async_trait;
use chrono::{DateTime, Utc};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Style},
    text::Line,
    widgets::{Block, Borders, Gauge, Paragraph, Wrap},
};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Instant;
use tokio::task::JoinHandle;

use crate::log_inputs::{InputError, LogInputs, NoPlansReason};
use crate::ui::app::{App, AppState, LlmConfig, StateChange};
use crate::ui::state::results_state::ResultsState;
use hashbrown::HashMap;
use pg_plansight_core::{
    DateFilter, GroupedPlans, LogLinePrefix, ParseProgress, PostgreSQLLogParser, ProcessedQuery,
};

#[derive(Debug, Clone, PartialEq)]
pub enum ProcessingPhase {
    DateRange,
    QueryNormalization,
    StatisticalAnalysis,
    HistogramGeneration,
    ComplexityAnalysis,
    MetadataExtraction,
    RegressionAnalysis,
    PlanAnalysis,
    Complete,
}

#[derive(Debug, Clone)]
pub enum ProcessingProgress {
    PhaseStarted(ProcessingPhase),
    #[allow(dead_code)]
    PhaseProgress {
        phase: ProcessingPhase,
        progress: f64,
        message: String,
    },
    #[allow(dead_code)]
    PhaseComplete(ProcessingPhase),
    AllComplete(HashMap<String, ProcessedQuery>),
    #[allow(dead_code)]
    Error(String),
}

#[derive(Debug, Clone)]
pub struct FileProgress {
    pub path: PathBuf,
    pub progress: f64,
    pub status: String,
    pub completed: bool,
    pub error: Option<String>,
}

pub struct LogParsingState {
    log_file_paths: Vec<PathBuf>,
    /// Requested paths that could not be opened, so they are not in `file_progress`.
    input_errors: Vec<InputError>,
    /// Configuration warnings from the command line.
    warnings: Vec<String>,
    /// Set when parsing finished without a single plan.
    no_plans: Option<NoPlansReason>,
    date_filter: DateFilter,
    log_line_prefix: LogLinePrefix,
    llm_config: LlmConfig,
    parsing_task: Option<JoinHandle<()>>,
    progress_receiver: Option<mpsc::Receiver<ParseProgress>>,
    file_progress: Vec<FileProgress>,
    overall_progress: f64,
    status_message: String,
    error_message: Option<String>,
    parsing_start_time: Option<Instant>,
    parsing_end_time: Option<Instant>,
    max_parallel_threads: usize,
    total_queries_parsed: Arc<AtomicUsize>,
    final_result: Option<anyhow::Result<GroupedPlans>>,
    parsing_complete: bool,
    awaiting_user_input: bool,
    // Post-processing fields
    post_processing_started: bool,
    post_processing_complete: bool,
    post_processing_start_time: Option<Instant>,
    date_range_start: Option<DateTime<Utc>>,
    date_range_end: Option<DateTime<Utc>>,
    date_range_complete: bool,
    // Multi-phase post-processing
    processing_phase: ProcessingPhase,
    processed_queries: Option<HashMap<String, pg_plansight_core::ProcessedQuery>>,
    processing_task: Option<JoinHandle<()>>,
    processing_receiver: Option<mpsc::Receiver<ProcessingProgress>>,
}

impl LogParsingState {
    /// Start parsing `inputs`. Paths that could not be read and `warnings` from
    /// the command line are shown on this screen and on the results screen.
    pub fn from_inputs(
        inputs: LogInputs,
        date_filter: DateFilter,
        log_line_prefix: LogLinePrefix,
        llm_config: LlmConfig,
        warnings: Vec<String>,
    ) -> Self {
        let log_file_paths = inputs.files;
        let file_progress: Vec<FileProgress> = log_file_paths
            .iter()
            .map(|path| FileProgress {
                path: path.clone(),
                progress: 0.0,
                status: "Waiting".to_string(),
                completed: false,
                error: None,
            })
            .collect();

        let mut instance = Self {
            log_file_paths,
            input_errors: inputs.errors,
            warnings,
            no_plans: None,
            date_filter,
            log_line_prefix,
            llm_config,
            parsing_task: None,
            progress_receiver: None,
            file_progress,
            overall_progress: 0.0,
            status_message: "Ready to parse log files".to_string(),
            error_message: None,
            parsing_start_time: None,
            parsing_end_time: None,
            max_parallel_threads: rayon::current_num_threads(),
            total_queries_parsed: Arc::new(AtomicUsize::new(0)),
            final_result: None,
            parsing_complete: false,
            awaiting_user_input: false,
            // Post-processing fields
            post_processing_started: false,
            post_processing_complete: false,
            post_processing_start_time: None,
            date_range_start: None,
            date_range_end: None,
            date_range_complete: false,
            // Multi-phase post-processing
            processing_phase: ProcessingPhase::DateRange,
            processed_queries: None,
            processing_task: None,
            processing_receiver: None,
        };

        // Start parsing immediately
        instance.start_parsing();
        instance
    }

    fn start_parsing(&mut self) {
        let file_paths = self.log_file_paths.clone();
        self.status_message = format!(
            "Starting parallel parsing of {} log file(s) using {} threads...",
            file_paths.len(),
            self.max_parallel_threads
        );
        self.overall_progress = 0.0;
        self.parsing_start_time = Some(Instant::now());

        // Get the receiver from the new async parsing function
        let progress_receiver = PostgreSQLLogParser::parse_multiple_files_with_prefix_async(
            file_paths,
            self.date_filter.clone(),
            self.log_line_prefix.clone(),
        );
        self.progress_receiver = Some(progress_receiver);

        // Create a dummy task to maintain the same interface
        let task = tokio::spawn(async move {
            // The actual parsing is handled by the background thread
            // This task just exists to maintain compatibility
        });

        self.parsing_task = Some(task);
    }

    fn check_parsing_progress_sync(&mut self) {
        // Don't process progress updates if parsing is already complete
        if self.parsing_complete {
            return;
        }

        let mut should_close_receiver = false;

        // Check for progress updates from the parsing task
        if let Some(ref mut progress_receiver) = self.progress_receiver {
            while let Ok(progress) = progress_receiver.try_recv() {
                match progress {
                    ParseProgress::Progress {
                        file_index,
                        progress,
                        queries_parsed,
                        ..
                    } => {
                        if file_index < self.file_progress.len() {
                            self.file_progress[file_index].progress = progress;

                            if progress >= 1.0 {
                                self.file_progress[file_index].completed = true;
                                self.file_progress[file_index].status = "Completed".to_string();
                            } else {
                                self.file_progress[file_index].status =
                                    format!("Parsing... {:.1}%", progress * 100.0);
                            }
                        }

                        // Update the total queries parsed counter
                        self.total_queries_parsed
                            .fetch_add(queries_parsed, Ordering::AcqRel);
                    }
                    ParseProgress::Error {
                        file_index, error, ..
                    } => {
                        if file_index < self.file_progress.len() {
                            self.file_progress[file_index].progress = 0.0;
                            self.file_progress[file_index].completed = true;
                            self.file_progress[file_index].status = "Failed".to_string();
                            self.file_progress[file_index].error = Some(error);
                        }
                    }
                    ParseProgress::Complete { result } => {
                        self.final_result = Some(result);
                        should_close_receiver = true;
                    }
                }

                // Calculate overall progress (completed files count as 1.0, failed files as 0.0)
                let total_progress: f64 = self
                    .file_progress
                    .iter()
                    .map(|fp| {
                        if fp.error.is_some() {
                            0.0 // Failed files don't contribute to progress
                        } else {
                            fp.progress
                        }
                    })
                    .sum();
                self.overall_progress = total_progress / self.file_progress.len() as f64;

                let completed_files = self
                    .file_progress
                    .iter()
                    .filter(|fp| fp.completed && fp.error.is_none())
                    .count();
                let failed_files = self
                    .file_progress
                    .iter()
                    .filter(|fp| fp.error.is_some())
                    .count();

                let active_files = self
                    .file_progress
                    .iter()
                    .filter(|fp| !fp.completed && fp.error.is_none())
                    .count();
                if failed_files > 0 {
                    self.status_message = format!(
                        "Parsing files in parallel... {:.1}% ({}/{} completed, {} active, {} failed)",
                        self.overall_progress * 100.0,
                        completed_files,
                        self.file_progress.len(),
                        active_files,
                        failed_files
                    );
                } else {
                    self.status_message = format!(
                        "Parsing files in parallel... {:.1}% ({}/{} completed, {} active)",
                        self.overall_progress * 100.0,
                        completed_files,
                        self.file_progress.len(),
                        active_files
                    );
                }
            }
        }

        // Close receiver if needed
        if should_close_receiver {
            self.progress_receiver = None;
        }

        // Check if we have a final result
        if let Some(result) = self.final_result.take() {
            match result {
                Ok(grouped) => {
                    // Mark any remaining files as completed
                    for fp in &mut self.file_progress {
                        if !fp.completed && fp.error.is_none() {
                            fp.progress = 1.0;
                            fp.completed = true;
                            fp.status = "Completed".to_string();
                        }
                    }

                    let successful_files = self
                        .file_progress
                        .iter()
                        .filter(|fp| fp.error.is_none())
                        .count();
                    let failed_files = self
                        .file_progress
                        .iter()
                        .filter(|fp| fp.error.is_some())
                        .count();

                    self.overall_progress = if successful_files == 0 { 0.0 } else { 1.0 };
                    if grouped.plan_count == 0 && successful_files > 0 {
                        let date_filtered =
                            self.date_filter.since.is_some() || self.date_filter.until.is_some();
                        self.no_plans =
                            Some(NoPlansReason::diagnose(&self.log_file_paths, date_filtered));
                    }

                    self.total_queries_parsed
                        .store(grouped.plan_count, Ordering::Relaxed);
                    let elapsed = self
                        .parsing_start_time
                        .map(|t| t.elapsed().as_secs_f64())
                        .unwrap_or(0.0);
                    let queries_per_sec = if elapsed > 0.0 {
                        grouped.plan_count as f64 / elapsed
                    } else {
                        0.0
                    };

                    if failed_files > 0 {
                        self.status_message = format!(
                            "Parallel parsing complete! {} queries from {}/{} files ({} failed) - {:.1} queries/sec",
                            grouped.plan_count,
                            successful_files,
                            self.file_progress.len(),
                            failed_files,
                            queries_per_sec
                        );
                    } else {
                        self.status_message = format!(
                            "Parallel parsing complete! {} queries from {} files - {:.1} queries/sec using {} threads",
                            grouped.plan_count,
                            self.file_progress.len(),
                            queries_per_sec,
                            self.max_parallel_threads
                        );
                    }

                    // Mark parsing as complete and start post-processing. The
                    // parse already reduced plans to one group each, so what
                    // moves into post-processing is the grouped map, not a
                    // vector of every plan.
                    self.parsing_complete = true;
                    self.parsing_end_time = Some(Instant::now());

                    // Start post-processing automatically
                    self.start_post_processing(grouped);
                }
                Err(err) => {
                    self.error_message = Some(format!("Failed to parse: {err:?}"));
                    self.status_message = "Parsing failed".to_string();
                    self.overall_progress = 0.0;
                }
            }
        }
    }

    async fn check_parsing_progress(&mut self) -> Option<StateChange> {
        // Just call the sync version and don't block
        self.check_parsing_progress_sync();

        // Also check post-processing progress
        self.check_post_processing_progress();

        None
    }

    fn check_post_processing_progress(&mut self) {
        if !self.post_processing_started || self.post_processing_complete {
            return;
        }

        if let Some(ref mut receiver) = self.processing_receiver {
            while let Ok(progress) = receiver.try_recv() {
                match progress {
                    ProcessingProgress::PhaseStarted(phase) => {
                        self.processing_phase = phase.clone();
                        self.status_message = match phase {
                            ProcessingPhase::DateRange => "Calculating date ranges...".to_string(),
                            ProcessingPhase::QueryNormalization => {
                                "Normalizing and grouping queries...".to_string()
                            }
                            ProcessingPhase::StatisticalAnalysis => {
                                "Computing statistical analysis...".to_string()
                            }
                            ProcessingPhase::HistogramGeneration => {
                                "Generating execution histograms...".to_string()
                            }
                            ProcessingPhase::ComplexityAnalysis => {
                                "Analyzing query complexity...".to_string()
                            }
                            ProcessingPhase::MetadataExtraction => {
                                "Extracting query metadata...".to_string()
                            }
                            ProcessingPhase::RegressionAnalysis => {
                                "Detecting performance regressions...".to_string()
                            }
                            ProcessingPhase::PlanAnalysis => {
                                "Running execution plan analysis...".to_string()
                            }
                            ProcessingPhase::Complete => "Post-processing complete!".to_string(),
                        };
                    }
                    ProcessingProgress::PhaseProgress {
                        phase,
                        progress: _prog,
                        message,
                    } => {
                        self.processing_phase = phase;
                        self.status_message = message;
                    }
                    ProcessingProgress::PhaseComplete(phase) => {
                        self.status_message = format!("{:?} phase complete", phase);
                    }
                    ProcessingProgress::AllComplete(processed_queries) => {
                        self.processed_queries = Some(processed_queries);
                        self.processing_phase = ProcessingPhase::Complete;
                        self.post_processing_complete = true;
                        self.awaiting_user_input = true;
                        self.status_message =
                            "Post-processing complete! Press ENTER to view results".to_string();
                        self.processing_receiver = None;
                        break;
                    }
                    ProcessingProgress::Error(error) => {
                        self.error_message = Some(format!("Post-processing failed: {}", error));
                        self.processing_receiver = None;
                        break;
                    }
                }
            }
        }
    }

    fn start_post_processing(&mut self, grouped: GroupedPlans) {
        self.post_processing_started = true;
        self.post_processing_start_time = Some(Instant::now());
        self.processing_phase = ProcessingPhase::DateRange;

        // Calculate date range first (existing functionality)
        self.calculate_date_range(&grouped.groups);

        // Start the heavy processing in the background
        self.start_heavy_processing(grouped.groups);
    }

    /// Derive the overall window from the per-group timestamp ranges. Each
    /// group already tracked its own min/max while folding, so this no longer
    /// needs every plan's timestamp.
    fn calculate_date_range(&mut self, groups: &HashMap<String, ProcessedQuery>) {
        if !groups.is_empty() {
            let min_date = groups
                .values()
                .map(|q| q.statistics.min_timestamp)
                .min()
                .expect("non-empty");
            let max_date = groups
                .values()
                .map(|q| q.statistics.max_timestamp)
                .max()
                .expect("non-empty");

            self.date_range_start = Some(min_date);
            self.date_range_end = Some(max_date);
            self.date_range_complete = true;
        }
    }

    #[allow(clippy::redundant_pattern_matching)]
    fn start_heavy_processing(&mut self, groups: HashMap<String, ProcessedQuery>) {
        let (tx, rx) = mpsc::channel();
        self.processing_receiver = Some(rx);

        let task = tokio::spawn(async move {
            use rayon::prelude::*;

            let parser = PostgreSQLLogParser::new();

            // Phase 1: Query Normalization & Grouping
            if let Err(_) = tx.send(ProcessingProgress::PhaseStarted(
                ProcessingPhase::QueryNormalization,
            )) {
                return;
            }

            // Grouping and statistics now happen during parsing, so the plans
            // are already reduced by the time they arrive here.
            let mut processed_queries = groups;

            // Phase 2: Statistical Analysis
            if let Err(_) = tx.send(ProcessingProgress::PhaseStarted(
                ProcessingPhase::StatisticalAnalysis,
            )) {
                return;
            }
            // (Statistical analysis is already done while folding, in finalize_group)

            // Phase 3: Histogram Generation
            if let Err(_) = tx.send(ProcessingProgress::PhaseStarted(
                ProcessingPhase::HistogramGeneration,
            )) {
                return;
            }
            // (Histogram generation is already done while folding, in finalize_group)

            // Phase 4: Complexity Analysis
            if let Err(_) = tx.send(ProcessingProgress::PhaseStarted(
                ProcessingPhase::ComplexityAnalysis,
            )) {
                return;
            }

            // Process complexity analysis in parallel for all query groups
            processed_queries
                .par_iter_mut()
                .for_each(|(_, processed_query)| {
                    processed_query.complexity_score =
                        parser.analyze_complexity(&processed_query.representative_plan);
                });

            // Phase 5: Metadata Extraction
            if let Err(_) = tx.send(ProcessingProgress::PhaseStarted(
                ProcessingPhase::MetadataExtraction,
            )) {
                return;
            }

            // Process metadata extraction in parallel for all query groups
            processed_queries
                .par_iter_mut()
                .for_each(|(_, processed_query)| {
                    processed_query.metadata =
                        parser.extract_metadata(&processed_query.representative_plan);
                });

            // Phase 6: Regression Analysis
            if let Err(_) = tx.send(ProcessingProgress::PhaseStarted(
                ProcessingPhase::RegressionAnalysis,
            )) {
                return;
            }

            // Process regression analysis in parallel for all query groups
            processed_queries
                .par_iter_mut()
                .for_each(|(_, processed_query)| {
                    // The group's own execution records carry the timestamps and
                    // durations the regression engine reads — no need to reach
                    // back into a retained vector of plans.
                    processed_query.regression_analysis =
                        parser.analyze_regression(&processed_query.statistics.executions);
                });

            // Phase 7: Plan Analysis Engine
            if let Err(_) = tx.send(ProcessingProgress::PhaseStarted(
                ProcessingPhase::PlanAnalysis,
            )) {
                return;
            }

            // Compute total DB time across all query groups for workload_time_share
            let total_db_time_ms: f64 = processed_queries
                .values()
                .map(|q| q.statistics.total_duration_ms)
                .filter(|t| t.is_finite() && *t > 0.0)
                .sum();

            // The canonical analyzer set lives in core so the TUI and
            // the pg extension report identical findings.
            let analysis_engine = pg_plansight_core::analysis::engine::AnalysisEngineBuilder::new()
                .with_default_analyzers()
                .build();

            // Run the analysis engine on each query group's representative plan
            processed_queries
                .par_iter_mut()
                .for_each(|(_, processed_query)| {
                    use pg_plansight_core::analysis::{AnalysisContext, WorkloadImpactContext};

                    let query_total = processed_query.statistics.total_duration_ms;
                    let workload_time_share = if total_db_time_ms.is_finite()
                        && total_db_time_ms > 0.0
                        && query_total.is_finite()
                    {
                        (query_total / total_db_time_ms).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let workload_ctx = WorkloadImpactContext {
                        execution_count: processed_query.statistics.count as u64,
                        mean_duration_ms: processed_query.statistics.mean_duration_ms,
                        p95_duration_ms: processed_query.statistics.percentiles.p95,
                        total_time_share: workload_time_share,
                    };

                    // Create analysis context with workload impact statistics
                    let context = AnalysisContext::new()
                        .with_query_duration(processed_query.representative_plan.duration_ms)
                        .with_workload_context(workload_ctx);

                    // Run analysis on the representative plan
                    let result = analysis_engine
                        .analyze(&processed_query.representative_plan.parsed, &context);
                    processed_query.plan_analysis = Some(result);
                });

            // Send completion
            let _ = tx.send(ProcessingProgress::AllComplete(processed_queries));
        });

        self.processing_task = Some(task);
    }

    fn failed_file_count(&self) -> usize {
        let failed = self.file_progress.iter().filter(|fp| fp.error.is_some());
        failed.count() + self.input_errors.len()
    }

    /// Everything that makes the result incomplete or less useful, most
    /// important first.
    fn problems(&self) -> Vec<String> {
        let input_errors = self.input_errors.iter().cloned();
        let parse_errors = self.file_progress.iter().filter_map(|fp| {
            Some(InputError {
                path: fp.path.clone(),
                error: fp.error.clone()?,
            })
        });
        let mut problems: Vec<String> = input_errors
            .chain(parse_errors)
            .map(|e| e.to_string())
            .collect();
        problems.extend(self.no_plans.map(|reason| reason.message().to_string()));
        problems.extend(self.warnings.iter().cloned());
        problems
    }

    fn results_state(&self, queries: HashMap<String, ProcessedQuery>) -> ResultsState {
        ResultsState::new_with_processed_queries_and_llm_config(
            queries,
            self.date_range_start,
            self.date_range_end,
            self.llm_config.clone(),
        )
        .with_notices(self.problems())
    }

    fn render_parsing_screen(&self, f: &mut Frame, area: Rect) {
        // Problems need room for their text. The title row gives way for them on
        // a 24-line terminal, where the counters use every other line.
        let problems = self.problems();
        let status_height = if problems.is_empty() {
            6
        } else {
            let width = area.width.saturating_sub(2).max(1) as usize;
            let lines: usize = problems
                .iter()
                .map(|p| textwrap::wrap(p, width).len())
                .sum();
            // Two borders, the status message and the key hint.
            u16::try_from(lines)
                .unwrap_or(u16::MAX)
                .saturating_add(4)
                .min(area.height.saturating_sub(15).max(9))
        };
        let title_height = if area.height < 18 + status_height {
            0
        } else {
            3
        };
        let main_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(title_height),
                Constraint::Min(8), // Main content area (split horizontally)
                Constraint::Length(status_height),
            ])
            .split(area);

        // Title
        let title_text = "Plansight";
        let title = Paragraph::new(title_text)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Parsing & Post-Processing Dashboard"),
            )
            .style(Style::default().fg(Color::Cyan));
        f.render_widget(title, main_chunks[0]);

        if self.parsing_complete {
            // Split the main content area horizontally when parsing is complete
            let content_chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(50), // Left: Parsing statistics
                    Constraint::Percentage(50), // Right: Post-processing statistics
                ])
                .split(main_chunks[1]);

            // Render left pane (parsing statistics)
            self.render_parsing_pane(f, content_chunks[0]);

            // Render right pane (post-processing statistics)
            self.render_post_processing_pane(f, content_chunks[1]);
        } else {
            // Show only parsing statistics centered when parsing is in progress
            self.render_parsing_pane_full(f, main_chunks[1]);
        }

        // Status area
        self.render_status_area(f, main_chunks[2], &problems);
    }

    fn render_parsing_pane(&self, f: &mut Frame, area: Rect) {
        // Create layout for parsing pane
        let pane_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(5), // Overall progress gauge
                Constraint::Length(3), // File counter
                Constraint::Length(3), // Query counter
                Constraint::Length(4), // Performance statistics
            ])
            .split(area);

        let queries_count = self.total_queries_parsed.load(Ordering::Acquire);
        let completed_files = self
            .file_progress
            .iter()
            .filter(|fp| fp.completed && fp.error.is_none())
            .count();
        let failed_files = self.failed_file_count();

        // Overall Progress Gauge
        let overall_color = if failed_files > 0 && completed_files == 0 {
            Color::Red
        } else if failed_files > 0 {
            Color::Yellow
        } else if self.overall_progress >= 1.0 {
            Color::Green
        } else {
            Color::Cyan
        };

        let progress_title = if !self.parsing_complete {
            "Parsing Progress"
        } else if failed_files == 0 {
            "Parsing Complete!"
        } else if completed_files == 0 {
            "Parsing Failed"
        } else {
            "Parsing Complete, With Errors"
        };

        let progress_block = Block::default()
            .borders(Borders::ALL)
            .title(progress_title)
            .title_style(Style::default().fg(overall_color));
        let progress = Gauge::default()
            .block(progress_block)
            .gauge_style(Style::default().fg(overall_color))
            .percent((self.overall_progress * 100.0) as u16)
            .label(format!("{:.1}%", self.overall_progress * 100.0));
        f.render_widget(progress, pane_chunks[0]);

        // Files Counter
        let total_files = self.file_progress.len() + self.input_errors.len();
        let processing_files = self
            .file_progress
            .iter()
            .filter(|fp| !fp.completed && fp.error.is_none())
            .count();

        let files_text = if self.parsing_complete && failed_files > 0 {
            format!("{completed_files}/{total_files} files processed, {failed_files} failed")
        } else if self.parsing_complete {
            format!("{completed_files}/{total_files} files processed")
        } else {
            format!("{completed_files}/{total_files} files ({processing_files} processing)")
        };

        let files_widget = Paragraph::new(files_text)
            .block(Block::default().borders(Borders::ALL).title("Files"))
            .style(Style::default().fg(Color::White));
        f.render_widget(files_widget, pane_chunks[1]);

        // Queries Counter
        let queries_text = format!("{queries_count} queries parsed");
        let queries_widget = Paragraph::new(queries_text)
            .block(Block::default().borders(Borders::ALL).title("Queries"))
            .style(Style::default().fg(Color::White));
        f.render_widget(queries_widget, pane_chunks[2]);

        // Performance Statistics
        let performance_info = if let Some(start_time) = self.parsing_start_time {
            let elapsed = if let Some(end_time) = self.parsing_end_time {
                end_time.duration_since(start_time).as_secs_f64()
            } else {
                start_time.elapsed().as_secs_f64()
            };

            if elapsed > 0.0 && queries_count > 0 {
                format!("{:.1} queries/sec", queries_count as f64 / elapsed,)
            } else {
                "0.0 queries/sec".to_string()
            }
        } else {
            "0.0 queries/sec".to_string()
        };

        let stats_text = format!(
            "{} | {} threads",
            performance_info, self.max_parallel_threads
        );
        let stats_color = if self.parsing_complete {
            Color::Green
        } else {
            Color::Cyan
        };

        let stats_widget = Paragraph::new(stats_text)
            .block(Block::default().borders(Borders::ALL).title("Performance"))
            .style(Style::default().fg(stats_color));
        f.render_widget(stats_widget, pane_chunks[3]);
    }

    fn render_parsing_pane_full(&self, f: &mut Frame, area: Rect) {
        // Center the parsing statistics when no post-processing pane is shown
        let center_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(20),
                Constraint::Percentage(60),
                Constraint::Percentage(20),
            ])
            .split(area);

        // Use the same layout as the parsing pane but centered
        self.render_parsing_pane(f, center_chunks[1]);
    }

    fn render_post_processing_pane(&self, f: &mut Frame, area: Rect) {
        // Create layout for post-processing pane
        let pane_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(5), // Post-processing progress gauge
                Constraint::Length(3), // Date range status
                Constraint::Length(3), // Additional stats placeholder
                Constraint::Length(4), // Post-processing performance
            ])
            .split(area);

        // Post-processing Progress Gauge
        let (post_progress, post_title) = if !self.parsing_complete {
            (0.0, "Waiting for Parsing...")
        } else if self.post_processing_complete {
            (1.0, "Post-Processing Complete!")
        } else {
            let phase_progress = match self.processing_phase {
                ProcessingPhase::DateRange => 0.05,
                ProcessingPhase::QueryNormalization => 0.18,
                ProcessingPhase::StatisticalAnalysis => 0.35,
                ProcessingPhase::HistogramGeneration => 0.50,
                ProcessingPhase::ComplexityAnalysis => 0.65,
                ProcessingPhase::MetadataExtraction => 0.78,
                ProcessingPhase::RegressionAnalysis => 0.90,
                ProcessingPhase::PlanAnalysis => 0.97,
                ProcessingPhase::Complete => 1.0,
            };
            let phase_name = match self.processing_phase {
                ProcessingPhase::DateRange => "Date Range Analysis",
                ProcessingPhase::QueryNormalization => "Query Normalization",
                ProcessingPhase::StatisticalAnalysis => "Statistical Analysis",
                ProcessingPhase::HistogramGeneration => "Histogram Generation",
                ProcessingPhase::ComplexityAnalysis => "Complexity Analysis",
                ProcessingPhase::MetadataExtraction => "Metadata Extraction",
                ProcessingPhase::RegressionAnalysis => "Regression Analysis",
                ProcessingPhase::PlanAnalysis => "Plan Analysis",
                ProcessingPhase::Complete => "Complete",
            };
            (phase_progress, phase_name)
        };

        let post_color = if !self.parsing_complete {
            Color::Gray
        } else if self.post_processing_complete {
            Color::Green
        } else {
            Color::Magenta
        };

        let post_progress_block = Block::default()
            .borders(Borders::ALL)
            .title(post_title)
            .title_style(Style::default().fg(post_color));
        let post_progress_gauge = Gauge::default()
            .block(post_progress_block)
            .gauge_style(Style::default().fg(post_color))
            .percent((post_progress * 100.0) as u16)
            .label(format!("{:.1}%", post_progress * 100.0));
        f.render_widget(post_progress_gauge, pane_chunks[0]);

        // Date Range Status
        let date_range_text = if !self.parsing_complete {
            "Waiting...".to_string()
        } else if self.date_range_complete {
            match (self.date_range_start, self.date_range_end) {
                (Some(start), Some(end)) => {
                    if start.date_naive() == end.date_naive() {
                        format!("✓ Date: {}", start.format("%Y-%m-%d"))
                    } else {
                        format!(
                            "✓ Range: {} to {}",
                            start.format("%Y-%m-%d"),
                            end.format("%Y-%m-%d")
                        )
                    }
                }
                _ => "✓ No date range".to_string(),
            }
        } else if self.post_processing_complete {
            "No plans".to_string()
        } else {
            "Processing date ranges...".to_string()
        };

        let date_range_widget = Paragraph::new(date_range_text)
            .block(Block::default().borders(Borders::ALL).title("Date Range"))
            .style(Style::default().fg(Color::White));
        f.render_widget(date_range_widget, pane_chunks[1]);

        // Additional Stats Placeholder
        let additional_text = if !self.parsing_complete {
            "Waiting...".to_string()
        } else {
            "Ready for analysis".to_string()
        };

        let additional_widget = Paragraph::new(additional_text)
            .block(Block::default().borders(Borders::ALL).title("Analysis"))
            .style(Style::default().fg(Color::White));
        f.render_widget(additional_widget, pane_chunks[2]);

        // Post-processing Performance
        let post_performance_info = if let Some(start_time) = self.post_processing_start_time {
            let elapsed = start_time.elapsed().as_secs_f64();
            let queries_count = self.total_queries_parsed.load(Ordering::Relaxed);
            if elapsed > 0.0 && queries_count > 0 {
                format!("{:.1} queries/sec", queries_count as f64 / elapsed)
            } else {
                "0.0 queries/sec".to_string()
            }
        } else {
            "0.0 queries/sec".to_string()
        };

        let post_stats_text = if !self.parsing_complete {
            "Waiting for parsing...".to_string()
        } else {
            format!("{post_performance_info} | Analysis")
        };

        let post_stats_color = if !self.parsing_complete {
            Color::Gray
        } else if self.post_processing_complete {
            Color::Green
        } else {
            Color::Magenta
        };

        let post_stats_widget = Paragraph::new(post_stats_text)
            .block(Block::default().borders(Borders::ALL).title("Performance"))
            .style(Style::default().fg(post_stats_color));
        f.render_widget(post_stats_widget, pane_chunks[3]);
    }

    fn render_status_area(&self, f: &mut Frame, area: Rect, problems: &[String]) {
        if let Some(ref error) = self.error_message {
            let error_widget = Paragraph::new(error.as_str())
                .block(Block::default().borders(Borders::ALL).title("Error"))
                .style(Style::default().fg(Color::Red));
            f.render_widget(error_widget, area);
        } else if !problems.is_empty() {
            let failed = self.failed_file_count() > 0;
            let hint = if self.awaiting_user_input {
                "Press ENTER to view results or 'q' to quit"
            } else {
                "Press 'q' to quit"
            };
            let mut lines = vec![Line::from(hint).style(Style::default().fg(Color::Green))];
            if !self.awaiting_user_input {
                lines.insert(0, Line::from(self.status_message.as_str()));
            }
            lines.extend(problems.iter().map(|p| Line::from(p.as_str())));
            let color = if failed { Color::Red } else { Color::Yellow };
            let title = if failed { "Errors" } else { "Warnings" };
            let widget = Paragraph::new(lines)
                .wrap(Wrap { trim: true })
                .block(Block::default().borders(Borders::ALL).title(title))
                .style(Style::default().fg(color));
            f.render_widget(widget, area);
        } else {
            let status_text = if self.awaiting_user_input {
                format!(
                    "{}\n\nPress ENTER to view results or 'q' to quit",
                    self.status_message
                )
            } else {
                let (elapsed_time, performance_info) =
                    if let Some(start_time) = self.parsing_start_time {
                        let elapsed = if let Some(end_time) = self.parsing_end_time {
                            end_time.duration_since(start_time).as_secs_f64()
                        } else {
                            start_time.elapsed().as_secs_f64()
                        };

                        let rate = if elapsed > 0.0 {
                            let queries_count = self.total_queries_parsed.load(Ordering::Relaxed);
                            format!("{:.1} queries/sec", queries_count as f64 / elapsed)
                        } else {
                            "0.0 queries/sec".to_string()
                        };
                        (format!("Elapsed: {elapsed:.1}s"), rate)
                    } else {
                        ("Elapsed: 0.0s".to_string(), "0.0 queries/sec".to_string())
                    };

                format!(
                    "{}\n{} | {} | Threads: {}\n\nPress 'q' to quit",
                    self.status_message, elapsed_time, performance_info, self.max_parallel_threads
                )
            };

            let status_widget = Paragraph::new(status_text)
                .block(Block::default().borders(Borders::ALL).title("Status"))
                .style(Style::default().fg(if self.awaiting_user_input {
                    Color::Green
                } else {
                    Color::Yellow
                }));
            f.render_widget(status_widget, area);
        }
    }
}

#[async_trait]
impl AppState for LogParsingState {
    fn ui(&mut self, f: &mut Frame, _app: &App) {
        let area = f.area();
        self.render_parsing_screen(f, area);
    }

    async fn process_key(&mut self, key_event: KeyEvent, _app: &mut App) -> StateChange {
        // Check parsing progress first (this also handles the Null key for auto-refresh)
        if let Some(state_change) = self.check_parsing_progress().await {
            return state_change;
        }

        match key_event.code {
            KeyCode::Char('q') => StateChange::Exit,
            KeyCode::Enter => {
                if self.awaiting_user_input {
                    // User pressed Enter, transition to results
                    if let Some(processed_queries) = self.processed_queries.take() {
                        let results_state = self.results_state(processed_queries);
                        return StateChange::Change(Box::new(results_state));
                    }
                    if let Some(Ok(grouped)) = self.final_result.take() {
                        // Fallback: grouped plans that post-processing has not
                        // annotated yet (no complexity/metadata/regression).
                        let results_state = self.results_state(grouped.groups);
                        return StateChange::Change(Box::new(results_state));
                    }
                }
                StateChange::Keep
            }
            // Handle null key (used for continuous updates during parsing)
            KeyCode::Null => {
                // This is the key that gets generated during auto-refresh cycles
                // The progress check above should handle updating the UI
                StateChange::Keep
            }
            _ => StateChange::Keep,
        }
    }

    fn is_noninteractive(&self) -> bool {
        // Return true during parsing to enable auto-refresh, false when awaiting user input
        !self.awaiting_user_input
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fold plans into groups the way parsing now does, so the date-range
    /// helper is exercised through the same shape it sees in production.
    /// A state that never started its background work.
    fn idle_state() -> LogParsingState {
        LogParsingState {
            log_file_paths: vec![],
            input_errors: vec![],
            warnings: vec![],
            no_plans: None,
            date_filter: DateFilter::new(None, None),
            log_line_prefix: LogLinePrefix::default(),
            llm_config: LlmConfig::default(),
            parsing_task: None,
            progress_receiver: None,
            file_progress: vec![],
            overall_progress: 0.0,
            status_message: String::new(),
            error_message: None,
            parsing_start_time: None,
            parsing_end_time: None,
            max_parallel_threads: 1,
            total_queries_parsed: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            final_result: None,
            parsing_complete: false,
            awaiting_user_input: false,
            post_processing_started: false,
            post_processing_complete: false,
            post_processing_start_time: None,
            date_range_start: None,
            date_range_end: None,
            date_range_complete: false,
            processing_phase: ProcessingPhase::DateRange,
            processed_queries: None,
            processing_task: None,
            processing_receiver: None,
        }
    }

    fn screen(state: &LogParsingState, width: u16, height: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|f| state.render_parsing_screen(f, f.area()))
            .unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn a_failed_file_is_shown_with_its_cause_at_80x24() {
        let state = LogParsingState {
            file_progress: vec![FileProgress {
                path: "/var/log/pg.log".into(),
                progress: 0.0,
                status: "Failed".to_string(),
                completed: true,
                error: Some("Permission denied (os error 13)".to_string()),
            }],
            parsing_complete: true,
            awaiting_user_input: true,
            ..idle_state()
        };
        let text = screen(&state, 80, 24);
        assert!(
            text.contains("cannot read /var/log/pg.log: Permission denied"),
            "{text}"
        );
        assert!(text.contains("0/1 files processed, 1 failed"), "{text}");
        assert!(!text.contains("Parsing Complete"), "{text}");
        assert!(text.contains("Press ENTER"), "{text}");
    }

    #[test]
    fn a_run_without_plans_explains_the_cause() {
        let state = LogParsingState {
            no_plans: Some(NoPlansReason::NotPostgresLog),
            parsing_complete: true,
            awaiting_user_input: true,
            ..idle_state()
        };
        let text = screen(&state, 80, 24);
        assert!(
            text.contains("does not look like a PostgreSQL log"),
            "{text}"
        );
    }

    fn groups_from(plans: Vec<QueryPlan>) -> HashMap<String, ProcessedQuery> {
        let mut grouper = pg_plansight_core::QueryGrouper::new();
        for plan in plans {
            grouper.fold(plan);
        }
        grouper.finish()
    }
    use crate::ui::app::AppState;
    use chrono::{TimeZone, Utc};
    use pg_plansight_core::{
        DateFilter, NodeType, ParsedPlan, PlanCost, PlanNode, PlanSource, QueryPlan, ScanType,
        TableReference,
    };

    fn make_query_plan_at(ts_secs: i64, duration_ms: f64) -> QueryPlan {
        let ts = Utc.timestamp_opt(ts_secs, 0).single().unwrap();
        QueryPlan {
            database: None,
            timestamp: ts,
            duration_ms,
            query_text: "SELECT 1".to_string(),
            normalized_query: "SELECT ?".to_string(),
            formatted_query: "SELECT 1".to_string(),
            source: PlanSource::Text {
                raw_text: "Seq Scan on t".to_string(),
                plan_lines: vec![],
            },
            parsed: ParsedPlan::new(PlanNode::new(
                NodeType::Scan(ScanType::SeqScan {
                    table: TableReference {
                        schema: None,
                        name: "t".to_string(),
                        alias: None,
                    },
                }),
                PlanCost {
                    startup_cost: 0.0,
                    min_total_cost: 1.0,
                    max_total_cost: 1.0,
                    estimated_rows: 1,
                    estimated_width: 4,
                },
                "Seq Scan on t".to_string(),
            )),
        }
    }

    // ─── is_noninteractive ───────────────────────────────────────────────────

    #[test]
    fn test_is_noninteractive_returns_true_when_not_awaiting_input() {
        // Create a state with awaiting_user_input = false (the default)
        // We can't call new() easily (it spawns background tasks), but we can
        // directly verify the logic by checking that !awaiting_user_input == true
        // when awaiting_user_input is false.
        //
        // We indirectly test this: a freshly constructed state (before parsing
        // completes) should be non-interactive.
        let state = idle_state();
        assert!(state.is_noninteractive());
    }

    #[test]
    fn test_is_noninteractive_returns_false_when_awaiting_input() {
        let state = LogParsingState {
            parsing_complete: true,
            awaiting_user_input: true,
            ..idle_state()
        };
        assert!(!state.is_noninteractive());
    }

    // ─── calculate_date_range ─────────────────────────────────────────────────

    #[test]
    fn test_calculate_date_range_empty_slice_leaves_none() {
        let mut state = idle_state();
        state.calculate_date_range(&HashMap::new());
        assert!(state.date_range_start.is_none());
        assert!(state.date_range_end.is_none());
    }

    #[test]
    fn test_calculate_date_range_single_plan() {
        let ts = Utc.timestamp_opt(1_700_000_000, 0).single().unwrap();
        let plans = vec![make_query_plan_at(1_700_000_000, 10.0)];

        let mut state = idle_state();
        state.calculate_date_range(&groups_from(plans));

        assert_eq!(state.date_range_start, Some(ts));
        assert_eq!(state.date_range_end, Some(ts));
        assert!(state.date_range_complete);
    }

    #[test]
    fn test_calculate_date_range_multiple_plans_min_max() {
        // Three timestamps: 1000, 2000, 3000
        let plans = vec![
            make_query_plan_at(2000, 5.0),
            make_query_plan_at(1000, 5.0),
            make_query_plan_at(3000, 5.0),
        ];
        let ts_min = Utc.timestamp_opt(1000, 0).single().unwrap();
        let ts_max = Utc.timestamp_opt(3000, 0).single().unwrap();

        let mut state = idle_state();
        state.calculate_date_range(&groups_from(plans));

        assert_eq!(state.date_range_start, Some(ts_min));
        assert_eq!(state.date_range_end, Some(ts_max));
    }
}
