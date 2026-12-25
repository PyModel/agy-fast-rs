//! Closed-loop decision engine converting local telemetry aggregates into concrete,
//! evidence-backed tuning and debugging recommendations.

use std::collections::BTreeSet;

use crate::phase2::benchmark::suggest::TuningRecommendation;

use super::{TelemetrySummary, ToolTelemetryStats};

/// Tools whose nested-array parameters have string-mode schema support under `editsFormat=string`.
fn tool_mitigated_by_string_mode(tool: &str) -> bool {
    matches!(tool, "apply_edits" | "read_slices")
}

/// Optional host/config context used to tailor telemetry recommendations and avoid
/// suggesting settings that are already active or unsafe for the current host profile.
#[derive(Debug, Clone, Default)]
pub struct TelemetryDecisionContext<'a> {
    pub spill_enabled: Option<bool>,
    pub tool_loading: Option<&'a str>,
    pub acp_eager_risk: Option<bool>,
    pub edits_format: Option<&'a str>,
    pub target_flag: &'a str,
}

impl TelemetryDecisionContext<'_> {
    /// True when the only safe configuration mitigation for collapsed `call_mcp_tool` arguments
    /// is already active (`editsFormat=string` when eager loading is unavailable or already off).
    #[must_use]
    pub(crate) fn corrupted_args_already_mitigated(&self) -> bool {
        self.edits_format == Some("string")
            && (self.tool_loading != Some("lazy") || self.acp_eager_risk == Some(true))
    }

    /// True when every tool that experienced `corrupted_host_args` is covered by the active
    /// mitigation (`toolLoading=eager` without ACP risk, or `editsFormat=string` for tools that
    /// actually expose string-mode schemas).
    #[must_use]
    pub(crate) fn corrupted_args_mitigated_for_tools(&self, tools: &BTreeSet<String>) -> bool {
        if self.tool_loading == Some("eager") && self.acp_eager_risk != Some(true) {
            return true;
        }
        self.corrupted_args_already_mitigated()
            && tools.iter().all(|t| tool_mitigated_by_string_mode(t))
    }

    /// Returns `(command, rationale, severity)` for `corrupted_host_args`, accounting for which
    /// tools actually recorded corruption when known.
    #[must_use]
    pub(crate) fn corrupted_args_guidance_for_tools(
        &self,
        tools: &BTreeSet<String>,
    ) -> (String, String, &'static str) {
        let mitigated_all = self.corrupted_args_mitigated_for_tools(tools);
        let unmitigated_tools: Vec<&str> = tools
            .iter()
            .map(String::as_str)
            .filter(|t| !tool_mitigated_by_string_mode(t))
            .collect();
        let (command, rationale) = if !mitigated_all
            && self.corrupted_args_already_mitigated()
            && let Some(&first_tool) = unmitigated_tools.first()
        {
            (
                format!("agy-fast telemetry errors --tool {first_tool}"),
                format!(
                    "editsFormat=string mitigates apply_edits/read_slices only; {} still recorded call_mcp_tool argument corruption and needs host-level inspection or built-in fallback.",
                    unmitigated_tools.join(", ")
                ),
            )
        } else {
            self.corrupted_args_fix()
        };
        let severity = if mitigated_all { "info" } else { "warn" };
        (command, rationale, severity)
    }

    /// The one config change that addresses collapsed `call_mcp_tool` arguments on this
    /// host, as `(command, rationale)`.
    #[must_use]
    pub fn corrupted_args_fix(&self) -> (String, String) {
        let target_flag = self.target_flag;
        if self.tool_loading == Some("lazy") && self.acp_eager_risk != Some(true) {
            (
                format!("agy-fast config --tool-loading eager{target_flag}"),
                "Switch from untyped lazy call_mcp_tool to typed eager tools so the MCP host stops collapsing nested arrays/objects.".to_owned(),
            )
        } else if self.edits_format == Some("string") {
            (
                "agy-fast telemetry errors --tool apply_edits".to_owned(),
                "editsFormat=string is already active; inspect remaining call_mcp_tool argument corruption and fall back to built-in edit_file/write_file instead of retrying.".to_owned(),
            )
        } else {
            (
                format!("agy-fast config --edits-format string{target_flag}"),
                "Switch apply_edits to string-mode JSON encoding so untyped MCP host calls stop collapsing nested arrays/objects.".to_owned(),
            )
        }
    }
}

/// Hook events. Their own deadlines bound them, and many hooks start together when a host starts
/// many sessions, so a slow tail shows host load and not a workspace problem.
const HOOK_TOOLS: [&str; 3] = ["session_start", "routing_reminder", "context_notice"];
const SLOW_HOOK_P50_US: u64 = 250_000;

fn slow_hook_recommendation(stats: &ToolTelemetryStats) -> Option<TuningRecommendation> {
    if stats.calls < 5 || stats.p50_us < SLOW_HOOK_P50_US {
        return None;
    }
    let rationale = if stats.tool == "session_start" {
        "The session waits for this hook. Check the host load, and the time that `git status` takes in the workspace."
    } else {
        "The session waits for this hook. Check the host load."
    };
    Some(TuningRecommendation {
        id: format!("telemetry-slow-{}", stats.tool),
        severity: "info".to_owned(),
        evidence: format!(
            "{} median latency reached {} ms across {} calls.",
            stats.tool,
            stats.p50_us / 1000,
            stats.calls
        ),
        command: format!("agy-fast telemetry slow --tool {}", stats.tool),
        rationale: rationale.to_owned(),
    })
}

/// Evaluate a [`TelemetrySummary`] and emit deterministic, actionable recommendations.
#[must_use]
pub fn evaluate_telemetry_decisions(
    summary: &TelemetrySummary,
    spill_enabled: Option<bool>,
    target_flag: &str,
) -> Vec<TuningRecommendation> {
    evaluate_telemetry_decisions_with_context(
        summary,
        &TelemetryDecisionContext {
            spill_enabled,
            target_flag,
            ..TelemetryDecisionContext::default()
        },
    )
}

/// Context-aware variant of [`evaluate_telemetry_decisions`] honoring active host
/// `toolLoading`, `acpEagerRisk`, and `editsFormat` settings.
#[must_use]
pub fn evaluate_telemetry_decisions_with_context(
    summary: &TelemetrySummary,
    ctx: &TelemetryDecisionContext<'_>,
) -> Vec<TuningRecommendation> {
    if summary.calls == 0 {
        return Vec::new();
    }
    let mut recs = Vec::new();
    let target_flag = ctx.target_flag;

    let corrupted_count = summary
        .error_counts
        .get("corrupted_host_args")
        .copied()
        .unwrap_or(0);
    let mitigated_all = ctx.corrupted_args_mitigated_for_tools(&summary.corrupted_arg_tools);
    // Old corruption leaves nothing to do once telemetry shows that the active mitigation covers
    // every affected tool and works cleanly over the quiet window.
    let solved = mitigated_all && summary.corrupted_args_quiet_until.is_some();
    if corrupted_count >= 2 && !solved {
        let (command, rationale, severity) =
            ctx.corrupted_args_guidance_for_tools(&summary.corrupted_arg_tools);
        recs.push(TuningRecommendation {
            id: "telemetry-corrupted-host-args".to_owned(),
            severity: severity.to_owned(),
            evidence: format!(
                "Telemetry recorded {corrupted_count} nested-argument corruption errors from the MCP host."
            ),
            command,
            rationale,
        });
    }

    if summary.wire_clamped_total >= 3 && ctx.spill_enabled == Some(false) {
        recs.push(TuningRecommendation {
            id: "telemetry-wire-clamp-no-spill".to_owned(),
            severity: "warn".to_owned(),
            evidence: format!(
                "{} tool responses hit the 9.6 KB inline cap while spill cache is disabled.",
                summary.wire_clamped_total
            ),
            command: format!("agy-fast config --spill on{target_flag}"),
            rationale: "Enable private spill cache so truncated responses remain inspectable via ranged read_file instead of repeating wide searches.".to_owned(),
        });
    }

    if let Some(bs) = summary.by_tool.iter().find(|t| t.tool == "batch_search")
        && bs.calls >= 5
        && bs.avg_batch_size < 1.5
    {
        recs.push(TuningRecommendation {
            id: "telemetry-low-batch-search".to_owned(),
            severity: "info".to_owned(),
            evidence: format!(
                "batch_search averaged {:.2} queries/call across {} calls (saving only {} round-trips).",
                bs.avg_batch_size, bs.calls, bs.round_trips_saved
            ),
            command: format!("agy-fast config --rules-profile default{target_flag}"),
            rationale: "Pack >=2 searches per batch_search call to avoid paying serial cloud-review latency on single-query lookups.".to_owned(),
        });
    }

    if let Some(rc) = summary.by_tool.iter().find(|t| t.tool == "run_checks")
        && rc.calls >= 4
        && rc.avg_batch_size < 1.5
    {
        recs.push(TuningRecommendation {
            id: "telemetry-low-batch-checks".to_owned(),
            severity: "info".to_owned(),
            evidence: format!(
                "run_checks averaged {:.2} commands/call across {} calls.",
                rc.avg_batch_size, rc.calls
            ),
            command: "agy-fast telemetry summary --tool run_checks".to_owned(),
            rationale: "Batch >=2 independent checks per run_checks call (or use built-in run_command for single quick commands).".to_owned(),
        });
    }

    if let Some(ae) = summary.by_tool.iter().find(|t| t.tool == "apply_edits") {
        let hunk_errs = summary
            .error_counts
            .get("hunk_miss")
            .copied()
            .unwrap_or(0)
            .saturating_add(
                summary
                    .error_counts
                    .get("rev_mismatch")
                    .copied()
                    .unwrap_or(0),
            );
        if (ae.calls >= 4 && hunk_errs.saturating_mul(4) >= ae.calls)
            || (ae.calls >= 10 && hunk_errs.saturating_mul(10) >= ae.calls)
        {
            recs.push(TuningRecommendation {
                id: "telemetry-apply-edits-miss-rate".to_owned(),
                severity: "warn".to_owned(),
                evidence: format!(
                    "apply_edits had {hunk_errs} hunk_miss/rev_mismatch failures across {} calls.",
                    ae.calls
                ),
                command: "agy-fast telemetry errors --tool apply_edits".to_owned(),
                rationale: "Read fresh slices before editing and omit startLine/endLine on unique target blocks to eliminate stale-offset retries.".to_owned(),
            });
        }
        if ae.rollback_count >= 2 {
            recs.push(TuningRecommendation {
                id: "telemetry-frequent-rollbacks".to_owned(),
                severity: "warn".to_owned(),
                evidence: format!(
                    "apply_edits triggered {} verify-failure rollbacks.",
                    ae.rollback_count
                ),
                command: "agy-fast telemetry errors --tool apply_edits".to_owned(),
                rationale: "Inspect failing verify commands and isolate flaky checks before enabling rollbackOnVerifyFail.".to_owned(),
            });
        }
    }

    let timeout_count = summary.error_counts.get("timeout").copied().unwrap_or(0);
    if timeout_count >= 2 {
        recs.push(TuningRecommendation {
            id: "telemetry-timeout-spike".to_owned(),
            severity: "warn".to_owned(),
            evidence: format!(
                "Telemetry recorded {timeout_count} timeout failures across recent invocations."
            ),
            command: "agy-fast telemetry slow".to_owned(),
            rationale: "Narrow wide search paths/globs or defer >45s suites out of inline run_checks calls.".to_owned(),
        });
    }

    let total_cache_ops = summary
        .cache_hits_total
        .saturating_add(summary.cache_misses_total);
    if total_cache_ops >= 10
        && let Some(hit_rate) = summary.cache_hit_rate
        && hit_rate < 0.35
    {
        recs.push(TuningRecommendation {
            id: "telemetry-low-cache-hit-rate".to_owned(),
            severity: "info".to_owned(),
            evidence: format!(
                "Workspace/skeleton cache hit rate is {:.1}% ({} hits / {} lookups).",
                hit_rate * 100.0,
                summary.cache_hits_total,
                total_cache_ops
            ),
            command: "agy-fast telemetry slow".to_owned(),
            rationale: "Prefer long-lived MCP tool calls over cold --cli invocations and check for noisy build dirs missing from .gitignore.".to_owned(),
        });
    }

    let skeleton_ops = summary
        .skeleton_hits_total
        .saturating_add(summary.skeleton_misses_total);
    // Single-pass MCP `quick_outline` discovery legitimately outlines distinct files once, so only
    // warn on low skeleton cache hit rate when cold `--cli` invocations drive at least half of
    // the skeleton misses.
    if skeleton_ops >= 10
        && summary.cli_skeleton_misses >= 5
        && summary.cli_skeleton_misses.saturating_mul(2) >= summary.skeleton_misses_total
    {
        #[expect(
            clippy::cast_precision_loss,
            reason = "display-only cache hit-rate ratio"
        )]
        let skel_rate = (summary.skeleton_hits_total as f64) / (skeleton_ops as f64);
        if skel_rate < 0.15 {
            let tools = if summary.cli_skeleton_tools.is_empty() {
                &summary.skeleton_tools
            } else {
                &summary.cli_skeleton_tools
            };
            let command = if tools.len() == 1
                && let Some(only_tool) = tools.iter().next()
            {
                format!("agy-fast telemetry summary --tool {only_tool}")
            } else {
                "agy-fast telemetry summary".to_owned()
            };
            recs.push(TuningRecommendation {
                id: "telemetry-low-skeleton-cache-hit-rate".to_owned(),
                severity: "info".to_owned(),
                evidence: format!(
                    "Skeleton/outline cache hit rate is {:.1}% ({} hits / {} lookups; {} misses from cold --cli runs).",
                    skel_rate * 100.0,
                    summary.skeleton_hits_total,
                    skeleton_ops,
                    summary.cli_skeleton_misses,
                ),
                command,
                rationale: "Prefer long-lived MCP quick_outline/read_slices calls over cold --cli runs so parsed skeletons stay warm across repeated lookups.".to_owned(),
            });
        }
    }

    for tool_stats in &summary.by_tool {
        if HOOK_TOOLS.contains(&tool_stats.tool.as_str()) {
            recs.extend(slow_hook_recommendation(tool_stats));
            continue;
        }
        // Exclude inline `verify` execution time (including pre-v0.8.0 inline-verify records) so
        // slow user build/test suites inside `apply_edits(verify=...)` do not trigger false alerts.
        let eval_p95_us = if tool_stats.has_alert_latency_stats {
            tool_stats.alert_net_p95_us
        } else if tool_stats.verify_us_total > 0 || tool_stats.net_p95_us > 0 {
            tool_stats.net_p95_us
        } else {
            tool_stats.p95_us
        };
        let eval_calls = if tool_stats.has_alert_latency_stats {
            tool_stats.alert_calls
        } else {
            tool_stats.calls
        };
        // When warm MCP calls exist and stay fast (< 500 ms p95), intentionally suppress slow-tool
        // alerts driven by `--cli` latency: v1 telemetry records total CLI `total_us` without a
        // separate cold-start/index-build field, so CLI-only slowness cannot be separated from
        // process startup skew without a schema change.
        let cli_only_latency_skew =
            tool_stats.mcp_calls >= 5 && tool_stats.mcp_net_p95_us < 500_000;
        if tool_stats.tool != "run_checks"
            && eval_calls >= 5
            && !cli_only_latency_skew
            && eval_p95_us >= 500_000
        {
            #[expect(
                clippy::cast_precision_loss,
                reason = "display-only p95 microsecond to millisecond conversion"
            )]
            let p95_ms = (eval_p95_us as f64) / 1000.0;
            let latency_label = if tool_stats.verify_us_total > 0 {
                "net p95 latency (excluding inline verify)"
            } else {
                "p95 latency"
            };
            let rationale = if tool_stats.tool == "apply_edits" {
                "Inspect slow inline verify commands (pre-v0.8.0 records without verify_us include verify time) or split large multi-file edit batches."
            } else {
                "Inspect slow workspace patterns, narrow target paths, or trim large generated directories from search walks."
            };
            recs.push(TuningRecommendation {
                id: format!("telemetry-slow-{}", tool_stats.tool),
                severity: "info".to_owned(),
                evidence: format!(
                    "{} {latency_label} reached {p95_ms:.1} ms across {eval_calls} calls.",
                    tool_stats.tool
                ),
                command: format!("agy-fast telemetry slow --tool {}", tool_stats.tool),
                rationale: rationale.to_owned(),
            });
        }
    }

    recs
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::phase2::telemetry::{TelemetryFilter, aggregate_events};
    use crate::utils::telemetry::{ReadEventsResult, TelemetryEvent};

    const HOUR_MS: u64 = 3_600_000;

    fn event(
        tool: &str,
        surface: &str,
        hour: u64,
        total_us: u64,
        error: Option<&str>,
    ) -> TelemetryEvent {
        serde_json::from_value(json!({
            "v": 1, "ts_ms": hour * HOUR_MS, "surface": surface, "tool": tool, "ws": "ws:1",
            "total_us": total_us, "batch_size": 3, "ok": error.is_none(), "error_code": error,
        }))
        .unwrap_or_else(|err| unreachable!("sample event: {err}"))
    }

    fn filtered(events: Vec<TelemetryEvent>, filter: &TelemetryFilter) -> TelemetrySummary {
        let read = ReadEventsResult {
            events,
            corrupt_lines: 0,
            files_read: 1,
            total_bytes: 0,
            read_errors: 0,
            gap_markers: Vec::new(),
            hook_attributions: Vec::new(),
        };
        aggregate_events(&read, filter)
    }

    fn summary(events: Vec<TelemetryEvent>) -> TelemetrySummary {
        filtered(events, &TelemetryFilter::default())
    }

    fn recommends(summary: &TelemetrySummary, edits_format: &str, id: &str) -> bool {
        let ctx = TelemetryDecisionContext {
            tool_loading: Some("lazy"),
            acp_eager_risk: Some(true),
            edits_format: Some(edits_format),
            ..TelemetryDecisionContext::default()
        };
        evaluate_telemetry_decisions_with_context(summary, &ctx)
            .iter()
            .any(|rec| rec.id == id)
    }

    /// Two corrupted calls in hours 1 and 2, then `count` good calls in `hour`.
    fn corrupted_then_good(surface: &str, hour: u64, count: usize) -> Vec<TelemetryEvent> {
        let mut events = vec![event("batch_search", surface, hour, 10, None); count];
        for hour in [1, 2] {
            events.push(event(
                "apply_edits",
                "mcp",
                hour,
                10,
                Some("corrupted_host_args"),
            ));
        }
        events
    }

    #[test]
    fn corrupted_arguments_are_history_after_a_day_of_good_calls_with_the_fix_active() {
        let shown = |surface: &str, hour, count, format: &str| {
            recommends(
                &summary(corrupted_then_good(surface, hour, count)),
                format,
                "telemetry-corrupted-host-args",
            )
        };
        assert!(!shown("mcp", 26, 100, "string"));
        assert!(shown("mcp", 25, 100, "string"), "less than a day");
        assert!(shown("mcp", 26, 99, "string"), "too few calls to prove it");
        assert!(shown("mcp", 26, 100, "array"), "no fix is active");
        assert!(
            shown("cli", 26, 100, "string"),
            "CLI calls do not pass the MCP host"
        );
    }

    #[test]
    fn a_filter_does_not_hide_corruption_in_another_tool() {
        let mut events = corrupted_then_good("mcp", 26, 100);
        let only_search = TelemetryFilter {
            tool: Some("batch_search".to_owned()),
            ..TelemetryFilter::default()
        };
        let quiet = filtered(events.clone(), &only_search);
        assert!(quiet.corrupted_args_quiet_until.is_some());
        let hour = |h: i64| Some(h * 3_600_000);
        assert!(quiet.corruption_ended(hour(2)));
        assert!(
            !quiet.corruption_ended(hour(3)),
            "a transcript shows newer corruption"
        );
        assert!(!quiet.corruption_ended(Some(i64::MAX)), "no time is known");
        events.push(event(
            "apply_edits",
            "mcp",
            26,
            10,
            Some("corrupted_host_args"),
        ));
        assert!(
            filtered(events, &only_search)
                .corrupted_args_quiet_until
                .is_none()
        );
    }

    #[test]
    fn a_slow_hook_tail_is_host_load_but_a_slow_median_is_reported() {
        const ID: &str = "telemetry-slow-session_start";
        let starts = |slow: u64| {
            summary(
                (0..10)
                    .map(|i| {
                        let us = if i < slow { 1_000_000 } else { 20_000 };
                        event("session_start", "hook", i, us, None)
                    })
                    .collect(),
            )
        };
        assert!(!recommends(&starts(3), "string", ID));
        assert!(recommends(&starts(8), "string", ID));
    }

    #[test]
    fn edits_format_string_does_not_silence_unmitigated_tool_corruption() {
        let mut events = vec![event("batch_search", "mcp", 26, 10, None); 100];
        for hour in [1, 2] {
            events.push(event(
                "batch_search",
                "mcp",
                hour,
                10,
                Some("corrupted_host_args"),
            ));
        }
        let s = summary(events);
        let ctx = TelemetryDecisionContext {
            tool_loading: Some("lazy"),
            acp_eager_risk: Some(true),
            edits_format: Some("string"),
            ..TelemetryDecisionContext::default()
        };
        let recs = evaluate_telemetry_decisions_with_context(&s, &ctx);
        let rec = recs
            .iter()
            .find(|r| r.id == "telemetry-corrupted-host-args");
        assert!(
            rec.is_some(),
            "unmitigated batch_search corruption must alert"
        );
        if let Some(rec) = rec {
            assert_eq!(rec.severity, "warn");
            assert!(rec.command.contains("batch_search"), "{rec:?}");
        }
    }

    #[test]
    fn apply_edits_miss_rate_alerts_at_ten_percent_with_ten_calls_and_skeleton_cache_alerts_independently()
     {
        let mut events = Vec::new();
        for i in 0..10 {
            let err = if i == 0 { Some("hunk_miss") } else { None };
            events.push(event("apply_edits", "mcp", i, 10_000, err));
        }
        for i in 0..15 {
            let mut ev = event("batch_search", "mcp", i, 5_000, None);
            ev.file_index_hits = 10;
            events.push(ev);
        }
        for i in 0..12 {
            let mut ev = event("quick_outline", "cli", i, 5_000, None);
            ev.skeleton_misses = 1;
            events.push(ev);
        }
        let s = summary(events);
        assert!(recommends(&s, "string", "telemetry-apply-edits-miss-rate"));
        assert!(recommends(
            &s,
            "string",
            "telemetry-low-skeleton-cache-hit-rate"
        ));
        assert!(
            !recommends(&s, "string", "telemetry-low-cache-hit-rate"),
            "blended cache rate stays high while skeleton alert still fires"
        );

        // Healthy long-lived MCP single-pass outlining (0 hits across distinct files) must not
        // trigger a contradictory "prefer MCP over cold --cli" alert.
        let mcp_only: Vec<TelemetryEvent> = (0..14)
            .map(|i| {
                let mut ev = event("quick_outline", "mcp", i, 5_000, None);
                ev.skeleton_misses = 2;
                ev
            })
            .collect();
        assert!(
            !recommends(
                &summary(mcp_only),
                "string",
                "telemetry-low-skeleton-cache-hit-rate"
            ),
            "MCP-only single-pass outlining must not emit cold --cli skeleton cache warning"
        );

        // read_slices-only cold CLI skeleton misses must target read_slices, not quick_outline.
        let rs_only: Vec<TelemetryEvent> = (0..10)
            .map(|i| {
                let mut ev = event("read_slices", "cli", i, 5_000, None);
                ev.skeleton_misses = 1;
                ev
            })
            .collect();
        let rs_recs = evaluate_telemetry_decisions(&summary(rs_only), Some(true), "");
        let rs_skel = rs_recs
            .iter()
            .find(|r| r.id == "telemetry-low-skeleton-cache-hit-rate");
        assert_eq!(
            rs_skel.map(|r| r.command.as_str()),
            Some("agy-fast telemetry summary --tool read_slices")
        );

        // Mixed read_slices + quick_outline cold CLI misses must not filter out either tool.
        let mut mixed = Vec::new();
        for i in 0..5 {
            let mut a = event("read_slices", "cli", i, 5_000, None);
            a.skeleton_misses = 1;
            let mut b = event("quick_outline", "cli", i, 5_000, None);
            b.skeleton_misses = 1;
            mixed.push(a);
            mixed.push(b);
        }
        let mixed_recs = evaluate_telemetry_decisions(&summary(mixed), Some(true), "");
        let mixed_skel = mixed_recs
            .iter()
            .find(|r| r.id == "telemetry-low-skeleton-cache-hit-rate");
        assert_eq!(
            mixed_skel.map(|r| r.command.as_str()),
            Some("agy-fast telemetry summary")
        );
    }
}
