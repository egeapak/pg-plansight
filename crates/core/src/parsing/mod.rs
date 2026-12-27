//! Parsing module for PostgreSQL execution plans
//!
//! This module separates parsing logic from data models, providing
//! dedicated parsers for different plan formats.

pub mod errors;
pub mod format_detection;
pub mod log_entry_parser;
pub mod plan_builders;
pub mod plan_entry;
mod sql_scanner;

pub use errors::{ParseError, ParseResult};
pub use log_entry_parser::LogParsingState;
pub use plan_builders::{
    JsonLineOutcome, JsonPlanBuilder, QueryPlanBuilder, TextPlanBuilder, UntypedPlanBuilder,
};
pub use plan_entry::PlanEntry;
