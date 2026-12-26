use async_trait::async_trait;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use pg_plansight_core::{DateFilter, LogLinePrefix};
use ratatui::{Frame, Terminal, backend::CrosstermBackend};
use std::{io, path::PathBuf};
use tokio::time::Duration;

use super::state::log_parsing_state::LogParsingState;
use crate::log_inputs::LogInputs;

pub enum StateChange {
    Keep,
    Change(Box<dyn AppState>),
    Exit,
}

#[async_trait]
pub trait AppState {
    fn ui(&mut self, f: &mut Frame, app: &App);
    async fn process_key(&mut self, key_event: KeyEvent, app: &mut App) -> StateChange;
    fn is_noninteractive(&self) -> bool;
}

/// Restores the terminal (raw mode, alternate screen, mouse capture) no
/// matter how `run` exits — normal return, `?` early-return, or panic. A
/// panic hook alone is not enough: `?` on a draw/read error skips straight
/// past any inline cleanup, leaving the user's shell in raw mode.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture)?;
        Ok(guard)
    }

    fn restore() {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
        let _ = crossterm::execute!(io::stdout(), crossterm::cursor::Show);
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        Self::restore();
    }
}

/// Install a panic hook that restores the terminal before the default hook
/// prints the message, so the report is readable instead of being smeared
/// across a raw-mode alternate screen.
fn install_panic_hook() {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            TerminalGuard::restore();
            default_hook(info);
        }));
    });
}

/// Configuration for optional local LLM root-cause summary generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmConfig {
    /// Explicit path to a `.pslm` model file (from `--model-path` or `PG_PLANSIGHT_MODEL_PATH`).
    pub model_path: Option<PathBuf>,
    /// Explicit path to a `.psla` LoRA adapter file (from `--lora-path` or `PG_PLANSIGHT_LORA_PATH`).
    pub lora_path: Option<PathBuf>,
    /// Disable local LLM inference and always use the deterministic causal-chain template.
    pub no_llm: bool,
    /// Number of CPU threads for local LLM inference (default: 4).
    pub llm_threads: usize,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            model_path: None,
            lora_path: None,
            no_llm: false,
            llm_threads: 4,
        }
    }
}

impl LlmConfig {
    /// Default XDG cache directory for local models and LoRA adapters:
    /// 1. `$XDG_CACHE_HOME/pg-plansight/models`
    /// 2. `$HOME/.cache/pg-plansight/models`
    pub fn default_models_dir() -> Option<PathBuf> {
        if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
            && !xdg.is_empty()
        {
            return Some(PathBuf::from(xdg).join("pg-plansight").join("models"));
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            return Some(
                PathBuf::from(home)
                    .join(".cache")
                    .join("pg-plansight")
                    .join("models"),
            );
        }
        None
    }

    /// Resolve the `.pslm` model path:
    /// 1. Explicit `model_path` (`--model-path` / `PG_PLANSIGHT_MODEL_PATH`)
    /// 2. `$XDG_CACHE_HOME/pg-plansight/models/plansight-summary-v1.pslm`
    /// 3. `$HOME/.cache/pg-plansight/models/plansight-summary-v1.pslm`
    ///
    /// Returns `None` when `no_llm` is set or no candidate path can be formed.
    pub fn resolve_model_path(&self) -> Option<PathBuf> {
        if self.no_llm {
            return None;
        }
        if let Some(path) = &self.model_path {
            return Some(path.clone());
        }
        Self::default_models_dir().map(|dir| dir.join("plansight-summary-v1.pslm"))
    }

    /// Resolve the `.psla` LoRA adapter path:
    /// 1. Explicit `lora_path` (`--lora-path` / `PG_PLANSIGHT_LORA_PATH`)
    /// 2. `$XDG_CACHE_HOME/pg-plansight/models/plansight-lora.psla`
    /// 3. `$HOME/.cache/pg-plansight/models/plansight-lora.psla`
    ///
    /// Returns `None` when `no_llm` is set or no candidate path can be formed.
    pub fn resolve_lora_path(&self) -> Option<PathBuf> {
        if self.no_llm {
            return None;
        }
        if let Some(path) = &self.lora_path {
            return Some(path.clone());
        }
        Self::default_models_dir().map(|dir| dir.join("plansight-lora.psla"))
    }
}

pub struct App {
    should_quit: bool,
    llm_config: LlmConfig,
}

impl App {
    pub fn new() -> Self {
        Self::with_llm_config(LlmConfig::default())
    }

    pub fn with_llm_config(llm_config: LlmConfig) -> Self {
        Self {
            should_quit: false,
            llm_config,
        }
    }

    pub fn llm_config(&self) -> &LlmConfig {
        &self.llm_config
    }

    fn quit(&mut self) {
        self.should_quit = true;
    }

    fn wait_event(&self, is_noninteractive: bool) -> io::Result<KeyEvent> {
        let should_read = if is_noninteractive {
            event::poll(Duration::from_millis(50))?
        } else {
            true
        };

        if should_read {
            let event = event::read()?;
            // Only react to Press: Windows delivers Release (and Repeat)
            // events too, which would dispatch every keystroke twice.
            if let Event::Key(key) = event
                && key.kind == KeyEventKind::Press
            {
                return Ok(key);
            }
        }

        Ok(KeyEvent::new(KeyCode::Null, KeyModifiers::NONE))
    }

    pub async fn start(
        mut self,
        paths: Vec<PathBuf>,
        date_filter: DateFilter,
        log_line_prefix: LogLinePrefix,
        warnings: Vec<String>,
    ) -> io::Result<()> {
        let inputs = LogInputs::expand(&paths);
        if inputs.files.is_empty() {
            // Report this in the shell instead of opening an empty screen.
            let mut message = "no log files to parse".to_string();
            for error in &inputs.errors {
                message.push_str(&format!("\n  {error}"));
            }
            return Err(io::Error::new(io::ErrorKind::NotFound, message));
        }
        let state = LogParsingState::from_inputs(
            inputs,
            date_filter,
            log_line_prefix,
            self.llm_config.clone(),
            warnings,
        );

        self.run(Box::new(state)).await
    }

    pub async fn start_from_import(mut self, import_path: PathBuf) -> io::Result<()> {
        use super::state::results_state::ResultsState;
        use pg_plansight_core::AnalysisExport;
        use pg_plansight_storage::{IndexedParquetStore, is_bundle_dir};

        let not_an_export = "--import needs a .plansight bundle or a JSON file from --export; \
                             to analyze a log file, pass its path without --import";

        let state = if is_bundle_dir(&import_path) {
            let store = IndexedParquetStore::open(&import_path)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            ResultsState::from_store_with_llm_config(Box::new(store), self.llm_config.clone())
        } else {
            // Load legacy JSON v1-v3 export file
            if import_path.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} is a directory. {not_an_export}", import_path.display()),
                ));
            }
            let export = AnalysisExport::from_file(&import_path).map_err(|e| {
                let e = if e.is::<serde_json::Error>() {
                    e.context(not_an_export)
                } else {
                    e
                };
                io::Error::new(io::ErrorKind::InvalidData, e)
            })?;

            let processed_queries = export.to_processed_queries();
            let processed_queries: hashbrown::HashMap<_, _> =
                processed_queries.into_iter().collect();

            ResultsState::from_imported_data_with_llm_config(
                processed_queries,
                Some(export.analysis_period.start),
                Some(export.analysis_period.end),
                self.llm_config.clone(),
            )
        };

        self.run(Box::new(state)).await
    }

    pub async fn start_from_store(
        mut self,
        store: Box<dyn pg_plansight_storage::QueryStore>,
        warnings: Vec<String>,
    ) -> io::Result<()> {
        use super::state::results_state::ResultsState;
        let state = ResultsState::from_store_with_llm_config(store, self.llm_config.clone())
            .with_notices(warnings);
        self.run(Box::new(state)).await
    }

    async fn run(&mut self, initial_state: Box<dyn AppState>) -> io::Result<()> {
        install_panic_hook();
        let _guard = TerminalGuard::enter()?;
        let backend = CrosstermBackend::new(io::stdout());
        let mut terminal = Terminal::new(backend)?;

        let mut current_state = initial_state;

        while !self.should_quit {
            terminal.draw(|f| current_state.ui(f, self))?;

            let key = self.wait_event(current_state.is_noninteractive())?;

            let next_state = current_state.process_key(key, self).await;

            match next_state {
                StateChange::Keep => {}
                StateChange::Change(new_state) => {
                    current_state = new_state;
                }
                StateChange::Exit => {
                    self.quit();
                }
            }
        }

        // Terminal restoration happens in TerminalGuard::drop (also on `?`
        // early-returns above and on panic via the hook).
        Ok(())
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}
