//! Unified read view over every local telemetry store.
//!
//! Each Antigravity surface writes events below its own `GEMINI_HOME`, so T3 Code ACP
//! profiles never share a directory with `~/.gemini`. Stores stay separate on disk; only
//! readers (`telemetry`, `doctor`, `benchmark suggest`) merge them.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::Serialize;

use super::TelemetryFilter;
use crate::phase2::installer::{agy_cli, canonicalize_entry_compare_path, config};
use crate::utils::telemetry::storage::read_events_with_legacy_count;
use crate::utils::telemetry::{
    ReadEventsResult, TelemetryPaths, TelemetrySurface, resolve_telemetry_paths,
};

/// Fewer session starts than this say nothing about the host: one swarm run can cause them.
const MIN_SESSION_STARTS: usize = 10;
const MIN_CLI_CALLS: usize = 10;
/// `--cli` calls per MCP call from which the fallback looks like the only way that works.
const CLI_CALLS_PER_MCP_CALL: usize = 10;

/// One local telemetry store and the Antigravity surface that writes it.
#[derive(Debug, Clone)]
pub struct TelemetrySource {
    pub label: String,
    pub paths: TelemetryPaths,
}

/// Events read from one store.
#[derive(Debug, Clone)]
pub struct SourceEvents {
    pub source: TelemetrySource,
    pub read: ReadEventsResult,
}

/// Per-store share of a filtered telemetry view.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSummary {
    pub label: String,
    pub dir: String,
    pub calls: usize,
    pub errors: usize,
    pub read_errors: usize,
    pub unsupported_lines: usize,
    pub corrupt_lines: usize,
    pub storage_bytes: u64,
    pub session_starts: usize,
    pub mcp_calls: usize,
    pub cli_calls: usize,
    /// Agents use agy-fast, but almost only through `--cli`: the host may hide the MCP tools.
    pub mcp_rarely_used: bool,
}

fn paths_for_home(gemini_home: &Path) -> Option<TelemetryPaths> {
    let env = HashMap::from([(
        "GEMINI_HOME".to_owned(),
        gemini_home.to_string_lossy().into_owned(),
    )]);
    resolve_telemetry_paths(Some(&env))
}

/// Every telemetry store on this machine, `~/.gemini` first.
///
/// An explicit `AGY_FAST_TELEMETRY_DIR` or `AGY_FAST_CACHE_DIR` pins the view to that one
/// store. Isolated profiles without recorded telemetry are omitted.
#[must_use]
pub fn discover_telemetry_sources() -> Vec<TelemetrySource> {
    let pinned = ["AGY_FAST_TELEMETRY_DIR", "AGY_FAST_CACHE_DIR"]
        .iter()
        .any(|key| {
            std::env::var_os(key).is_some_and(|v| {
                v.to_str()
                    .is_none_or(|s| !s.trim().is_empty() || s.chars().any(char::is_control))
            })
        });
    if pinned {
        return resolve_telemetry_paths(None)
            .map(|paths| TelemetrySource {
                label: "override".to_owned(),
                paths,
            })
            .into_iter()
            .collect();
    }

    let default_root = config::get_home_dir().join(".gemini");
    let mut candidates = vec![("~/.gemini".to_owned(), paths_for_home(&default_root), true)];
    for iso in agy_cli::discover_isolated_plugin_dirs(&config::get_global_plugin_dir()) {
        let paths = paths_for_home(&iso.gemini_root);
        candidates.push((iso.label, paths, false));
    }
    // A `GEMINI_HOME` without plugin directories is still the store this process writes.
    candidates.push((
        "GEMINI_HOME".to_owned(),
        resolve_telemetry_paths(None),
        false,
    ));

    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter_map(|(label, paths, keep_empty)| {
            let paths = paths?;
            let first = seen.insert(canonicalize_entry_compare_path(&paths.telemetry_dir));
            (first
                && (keep_empty
                    || !std::fs::symlink_metadata(&paths.telemetry_dir)
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)))
            .then_some(TelemetrySource { label, paths })
        })
        .collect()
}

/// Read every discovered store.
#[must_use]
pub fn read_all_sources() -> Vec<SourceEvents> {
    read_all_sources_with_legacy_count().0
}

pub(crate) fn read_all_sources_with_legacy_count() -> (Vec<SourceEvents>, usize) {
    let mut legacy_count = 0;
    let stores = discover_telemetry_sources()
        .into_iter()
        .map(|source| {
            let (read, legacy) = read_events_with_legacy_count(&source.paths);
            legacy_count += legacy;
            SourceEvents { source, read }
        })
        .collect();
    (stores, legacy_count)
}

/// Merge stores into one chronological event stream.
#[must_use]
pub fn merge_source_events(sources: &[SourceEvents]) -> ReadEventsResult {
    let mut merged = ReadEventsResult::default();
    if let [only] = sources {
        merged = only.read.clone();
        for ev in &mut merged.events {
            ev.source_index = 0;
        }
        for ev in &mut merged.hook_attributions {
            ev.source_index = 0;
        }
    } else {
        let total_events: usize = sources.iter().map(|s| s.read.events.len()).sum();
        let total_gaps: usize = sources.iter().map(|s| s.read.gap_markers.len()).sum();
        let total_hooks: usize = sources.iter().map(|s| s.read.hook_attributions.len()).sum();
        merged.events.reserve(total_events);
        merged.gap_markers.reserve(total_gaps);
        merged.hook_attributions.reserve(total_hooks);
        for (index, src) in sources.iter().enumerate() {
            let scoped = |mut ev: crate::utils::telemetry::TelemetryEvent| {
                ev.source_index = index;
                ev
            };
            merged
                .events
                .extend(src.read.events.iter().cloned().map(scoped));
            merged
                .gap_markers
                .extend(src.read.gap_markers.iter().cloned());
            merged
                .hook_attributions
                .extend(src.read.hook_attributions.iter().cloned().map(scoped));
            merged.unsupported_lines += src.read.unsupported_lines;
            merged.corrupt_lines += src.read.corrupt_lines;
            merged.files_read += src.read.files_read;
            merged.total_bytes = merged.total_bytes.saturating_add(src.read.total_bytes);
            merged.read_errors += src.read.read_errors;
        }
    }
    // Independent writers can append out of order even in a single store.
    for stream in [&mut merged.events, &mut merged.hook_attributions] {
        if !stream.is_sorted_by_key(|ev| ev.ts_ms) {
            stream.sort_by_key(|ev| ev.ts_ms);
        }
    }
    merged
}

/// Borrow the single store directly when it is already sorted and `source_index == 0`, falling
/// back to [`merge_source_events`] when multiple stores or out-of-order events require merging.
pub(crate) fn merge_source_events_cow(sources: &[SourceEvents]) -> Cow<'_, ReadEventsResult> {
    if let [only] = sources
        && only.read.events.is_sorted_by_key(|ev| ev.ts_ms)
        && only.read.hook_attributions.is_sorted_by_key(|ev| ev.ts_ms)
        && only.read.events.iter().all(|ev| ev.source_index == 0)
        && only
            .read
            .hook_attributions
            .iter()
            .all(|ev| ev.source_index == 0)
    {
        return Cow::Borrowed(&only.read);
    }
    Cow::Owned(merge_source_events(sources))
}

/// Per-store counts for the events selected by `filter`.
#[must_use]
pub fn summarize_sources(sources: &[SourceEvents], filter: &TelemetryFilter) -> Vec<SourceSummary> {
    sources
        .iter()
        .map(|src| {
            let mut calls = 0usize;
            let mut errors = 0usize;
            let mut session_starts = 0usize;
            let mut mcp_calls = 0usize;
            let mut cli_calls = 0usize;
            for ev in &src.read.events {
                if !filter.matches(ev) {
                    continue;
                }
                calls += 1;
                if !ev.ok {
                    errors += 1;
                }
                if ev.tool_name() == "session_start" {
                    session_starts += 1;
                }
                match ev.surface {
                    TelemetrySurface::Mcp => mcp_calls += 1,
                    TelemetrySurface::Cli => cli_calls += 1,
                    TelemetrySurface::Hook => {}
                }
            }
            SourceSummary {
                label: src.source.label.clone(),
                dir: src.source.paths.telemetry_dir.display().to_string(),
                calls,
                errors,
                read_errors: src.read.read_errors,
                unsupported_lines: src.read.unsupported_lines,
                corrupt_lines: src.read.corrupt_lines,
                storage_bytes: src.read.total_bytes,
                session_starts,
                mcp_calls,
                cli_calls,
                mcp_rarely_used: super::ReadHealth::new(&src.read, filter)
                    .coverage
                    .is_complete()
                    && session_starts >= MIN_SESSION_STARTS
                    && cli_calls >= MIN_CLI_CALLS
                    && mcp_calls.saturating_mul(CLI_CALLS_PER_MCP_CALL) <= cli_calls,
            }
        })
        .collect()
}
