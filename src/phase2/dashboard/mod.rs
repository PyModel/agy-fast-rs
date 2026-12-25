//! Zero-dependency live local observability dashboard (`agy-fast dashboard`).
//!
//! Fuses every local `agy-fast` telemetry store with local Antigravity transcripts
//! into one exact-conservation ledger served over loopback HTTP/1.1 + SSE or exported
//! as a self-contained offline HTML report.

#![forbid(unsafe_code)]

mod attribution;
pub mod cli;
mod corpus_cache;
pub mod export;
mod http;
pub mod ledger;
mod ledger_types;
pub mod server;

use std::path::PathBuf;

use crate::phase2::benchmark::SessionKind;
use crate::phase2::telemetry::TelemetrySource;
use crate::utils::telemetry::TelemetrySurface;

pub use cli::run_dashboard_cli;
pub use export::{render_offline_export_html, write_offline_export_file};
pub use ledger::{
    AvailableFilters, ConservationCheck, CorpusRefreshResult, DashboardSnapshot, EffortTokenStats,
    InheritancePatternRow, MeasuredDirectSavings, ModelTokenStats, ModelTransitionRow,
    ModeledTurnEliminationSavings, OrchestratorSummary, SavingsByTool, ScanProgress,
    SessionKindTokenStats, SessionLedgerRow, StageTimings, SubagentInheritanceSummary,
    SurfaceTokenStats, TelemetrySection, TimeBucketStats, TokenSavingsLedger, TokenTotals,
    TranscriptCorpusCache, TranscriptSection, TranscriptStatus, WindowSummary,
    build_dashboard_snapshot, build_window_summary, serialize_snapshot_compact,
};
pub use server::{DashboardServer, DashboardServerConfig};

pub(crate) const EMBED_INDEX_HTML: &str = include_str!("assets/index.html");
pub(crate) const EMBED_STYLE_CSS: &str = include_str!("assets/style.css");
pub(crate) const EMBED_APP_JS: &str = include_str!("assets/app.js");

/// Resolved time window shared by telemetry events and Antigravity transcript steps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DashboardTimeWindow {
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub days: Option<u64>,
}

/// Interactive filter criteria applied across telemetry and transcript ledger views.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DashboardQueryFilter {
    pub window: DashboardTimeWindow,
    pub tool: Option<String>,
    pub telemetry_surface: Option<TelemetrySurface>,
    pub host_surface: Option<String>,
    pub model: Option<String>,
    pub session_kind: Option<SessionKind>,
}

/// Optional explicit source overrides (primarily for deterministic offline tests).
#[derive(Debug, Clone, Default)]
pub struct DashboardDataSources {
    pub telemetry_sources: Option<Vec<TelemetrySource>>,
    pub transcript_roots: Option<Vec<PathBuf>>,
    pub telemetry_enabled: Option<bool>,
}
