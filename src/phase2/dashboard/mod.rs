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
use std::time::{SystemTime, UNIX_EPOCH};

use crate::phase2::benchmark::SessionKind;
use crate::phase2::telemetry::TelemetrySource;
use crate::utils::telemetry::TelemetrySurface;

pub use cli::run_dashboard_cli;
pub use export::{render_offline_export_html, write_offline_export_file};
pub use ledger::{
    AvailableFilters, ConservationCheck, CorpusRefreshResult, DashboardRuntimeInfo,
    DashboardSnapshot, EffortTokenStats, InheritancePatternRow, MeasuredDirectSavings,
    ModelTokenStats, ModelTransitionRow, ModeledTurnEliminationSavings, OrchestratorSummary,
    SavingsByTool, ScanProgress, SessionKindTokenStats, SessionLedgerRow, StageTimings,
    SubagentInheritanceSummary, SurfaceTokenStats, TelemetrySection, TimeBucketStats,
    TokenSavingsLedger, TokenTotals, TranscriptCorpusCache, TranscriptSection, TranscriptStatus,
    WindowSummary, build_dashboard_snapshot, build_window_summary, serialize_snapshot_compact,
};
pub use server::{DashboardServer, DashboardServerConfig};

pub(crate) const EMBED_INDEX_HTML: &str = include_str!("assets/index.html");
pub(crate) const EMBED_STYLE_CSS: &str = include_str!("assets/style.css");
pub(crate) const EMBED_APP_JS: &str = include_str!("assets/app.js");

/// Current wall-clock time as whole milliseconds since Unix epoch (saturating to `0` if pre-epoch).
#[must_use]
pub(crate) fn now_epoch_ms_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// Default rolling day span for live dashboard views when no explicit window is given.
pub const DEFAULT_LIVE_DAYS: u64 = 7;

/// Resolved time window shared by telemetry events and Antigravity transcript steps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DashboardTimeWindow {
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub days: Option<u64>,
}

impl DashboardTimeWindow {
    fn validate(self) -> Result<Self, String> {
        if let (Some(since), Some(until)) = (self.since_ms, self.until_ms)
            && since > until
        {
            return Err("since must be earlier than or equal to until".to_owned());
        }
        Ok(self)
    }

    /// Resolve a rolling `--days N` / `?days=N` window quantized to whole minutes at `now_ms`.
    #[must_use]
    pub(crate) fn rolling_days_at(days: u64, now_ms: i64, until_ms: Option<i64>) -> Self {
        let bucketed_now = now_ms - now_ms.rem_euclid(60_000);
        let delta = i64::try_from(days)
            .unwrap_or(i64::MAX)
            .saturating_mul(86_400_000);
        Self {
            since_ms: Some(bucketed_now.saturating_sub(delta)),
            until_ms,
            days: Some(days),
        }
    }

    /// True when this window uses the default live 7-day rolling range with no upper bound.
    #[must_use]
    pub const fn is_default_live_window(self) -> bool {
        matches!(self.days, Some(DEFAULT_LIVE_DAYS)) && self.until_ms.is_none()
    }

    /// Resolve a rolling `--days N` / `?days=N` window quantized to whole minutes at current time.
    #[must_use]
    pub(crate) fn rolling_days_now(days: u64, until_ms: Option<i64>) -> Self {
        Self::rolling_days_at(days, now_epoch_ms_i64(), until_ms)
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::phase2::telemetry::SourceEvents;
    use crate::utils::telemetry::{ReadEventsResult, TelemetryEvent, TelemetryPaths};

    #[test]
    fn historical_cli_tool_names_are_safe_and_filterable_across_the_dashboard()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let mut read = ReadEventsResult::default();
        for (surface, name) in [
            (TelemetrySurface::Cli, "caller-provided-value"),
            (TelemetrySurface::Cli, "another-private-value"),
            (TelemetrySurface::Cli, "pack"),
            (TelemetrySurface::Mcp, "custom_mcp_tool"),
            (TelemetrySurface::Hook, "session_start"),
        ] {
            let mut ev = TelemetryEvent::gap_marker("ws:aabbccddeeff".to_owned(), 0);
            ev.surface = surface;
            ev.ts_ms = 1_797_700_000_000;
            name.clone_into(&mut ev.tool);
            ev.ok = false;
            ev.tokens_saved = 1;
            read.events.push(ev);
        }
        let stores = [SourceEvents {
            source: TelemetrySource {
                label: "test".to_owned(),
                paths: TelemetryPaths {
                    cache_dir: root.path().to_owned(),
                    telemetry_dir: root.path().join("telemetry"),
                    strict_dirs: vec![],
                },
            },
            read,
        }];
        let snapshot = |tool| {
            build_dashboard_snapshot(
                &stores,
                true,
                "telemetry",
                &[],
                &[],
                &DashboardQueryFilter {
                    tool,
                    ..DashboardQueryFilter::default()
                },
                StageTimings::default(),
                TranscriptStatus::Ready,
                ScanProgress::default(),
            )
        };
        let all = snapshot(None);
        let json = serde_json::to_string(&all)?;
        assert!(!json.contains("caller-provided-value"));
        assert!(!json.contains("another-private-value"));
        assert_eq!(
            all.available_filters.tools,
            ["custom_mcp_tool", "read_slices", "session_start", "unknown"]
        );
        for (tool, count) in [("unknown", 2_u64), ("read_slices", 1)] {
            let filtered = snapshot(Some(tool.to_owned()));
            let summary = &filtered.telemetry.summary;
            assert_eq!(summary.calls, count);
            assert_eq!(filtered.telemetry.sources[0].calls, usize::try_from(count)?);
            assert_eq!(summary.by_tool[0].tool, tool);
            assert!(summary.recent_errors.iter().all(|e| e.tool == tool));
            assert!(summary.slowest.iter().all(|s| s.tool == tool));
            assert_eq!(
                filtered.time_series[0].by_tool_saved.get(tool),
                Some(&count)
            );
        }
        Ok(())
    }
}
