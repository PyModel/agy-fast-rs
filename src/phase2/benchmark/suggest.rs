//! Self-reinforcing local tuning advisor (`agy-fast-mcp benchmark suggest` / `agy-fast doctor --tune`).
//!
//! Derives concrete, copy-pasteable configuration and workflow recommendations strictly from
//! local Antigravity transcripts and `doctor` diagnostics (100% offline, zero cloud upload).

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::core::{BenchmarkMetrics, evaluate_benchmark_diagnostics};
use crate::phase2::host_tuning::HostTuning;
use crate::phase2::telemetry::{
    Coverage, TelemetryFilter, TelemetrySummary, aggregate_events,
    evaluate_telemetry_decisions_with_context, merge_source_events, read_all_sources,
};

/// Actionable tuning recommendation backed by local evidence.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TuningRecommendation {
    pub id: String,
    pub severity: String,
    pub evidence: String,
    pub command: String,
    pub rationale: String,
}

/// Format a shell-safe `--target` flag for the given platform.
///
/// On Windows, uses PowerShell single-quoted literal syntax (`'...'` with `'` doubled to `''`)
/// so `$var` and backtick expressions are not expanded by PowerShell.
/// On Unix, uses POSIX double-quoted escaping.
#[must_use]
pub fn format_target_flag_for_platform(target: &str, is_windows: bool) -> String {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    format!(
        " --target {}",
        crate::phase2::installer::quote_shell_arg(trimmed, is_windows)
    )
}

fn format_target_flag(report: &Value) -> String {
    let Some(target) = report.get("targetDir").and_then(Value::as_str) else {
        return String::new();
    };
    format_target_flag_for_platform(target, cfg!(windows))
}

/// Signs that the host does not offer the MCP tools to its sessions, which a probe of the server
/// itself cannot see.
fn mcp_visibility_recommendations(report: &Value, target_flag: &str) -> Vec<TuningRecommendation> {
    let mut recs = Vec::new();
    let command = format!("agy-fast doctor --json{target_flag}");
    let count = |v: &Value, key: &str| v.get(key).and_then(Value::as_u64).unwrap_or(0);
    if let Some(skills) = report.pointer("/hostHygiene/cliSkills")
        && skills.get("mayHideMcpTools").and_then(Value::as_bool) == Some(true)
    {
        recs.push(TuningRecommendation {
            id: "cli-skills-hide-mcp".to_owned(),
            severity: "warn".to_owned(),
            evidence: format!(
                "{} skill(s) in `{}` have {} bytes of descriptions; agy CLI sessions can lose every MCP tool.",
                count(skills, "skills"),
                skills.get("dir").and_then(Value::as_str).unwrap_or(""),
                count(skills, "descriptionBytes"),
            ),
            command: command.clone(),
            rationale: "agy 1.6.1 stops offering call_mcp_tool when these descriptions reach about 50 KB. Keep the skills in the config/skills directory of the same Gemini root, which does not have this effect, then start a new session.".to_owned(),
        });
    }
    let sources = report
        .pointer("/telemetry/sources")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    if let Some(source) = sources
        .into_iter()
        .find(|s| s.get("mcpRarelyUsed").and_then(Value::as_bool) == Some(true))
    {
        recs.push(TuningRecommendation {
            id: "mcp-tools-unused".to_owned(),
            severity: "info".to_owned(),
            evidence: format!(
                "{}: {} --cli call(s) but {} MCP call(s) in {} session start(s) during the last 24 hours.",
                source.get("label").and_then(Value::as_str).unwrap_or(""),
                count(source, "cliCalls"),
                count(source, "mcpCalls"),
                count(source, "sessionStarts"),
            ),
            command,
            rationale: "Agents fall back to --cli when the host does not offer the MCP tools. Check hostHygiene.cliSkills and /mcp in a new session. Swarm workers have no MCP tools, so many of them give the same numbers.".to_owned(),
        });
    }
    recs
}

/// Generate concrete local configuration and routing recommendations from
/// optional transcript [`BenchmarkMetrics`] and optional `doctor` JSON report,
/// merging live local telemetry decisions when telemetry is active.
#[must_use]
pub fn generate_tuning_recommendations(
    metrics: Option<&BenchmarkMetrics>,
    doctor_report: Option<&Value>,
) -> Vec<TuningRecommendation> {
    generate_tuning_recommendations_for_window(metrics, doctor_report, &TelemetryFilter::default())
}

/// Generate concrete local configuration and routing recommendations using live
/// local telemetry filtered by `telemetry_filter` (for example, matching CLI
/// `--days` / `--since` / `--until` bounds).
#[must_use]
pub fn generate_tuning_recommendations_for_window(
    metrics: Option<&BenchmarkMetrics>,
    doctor_report: Option<&Value>,
    telemetry_filter: &TelemetryFilter,
) -> Vec<TuningRecommendation> {
    recommendations_with_coverage(metrics, doctor_report, telemetry_filter).0
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum TelemetryCoverage {
    Disabled,
    ReadError,
    NoCalls,
    Analyzed {
        calls: u64,
    },
    Partial {
        calls: u64,
    },
    Unavailable {
        #[serde(rename = "unsupportedLines")]
        unsupported_lines: usize,
    },
}

impl std::fmt::Display for TelemetryCoverage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => f.write_str("Telemetry checks unavailable. Telemetry is disabled."),
            Self::ReadError => f.write_str(
                "Telemetry checks unavailable. The advisor could not read local telemetry.",
            ),
            Self::NoCalls => {
                f.write_str("Telemetry checks unavailable. No calls matched the selected window.")
            }
            Self::Unavailable { unsupported_lines } => write!(f,
                "Telemetry checks unavailable. {unsupported_lines} records use an unsupported schema."
            ),
            Self::Partial { calls: 0 } => f.write_str(
                "Partial telemetry coverage. The advisor skipped telemetry tuning. No calls matched the selected window.",
            ),
            Self::Partial { calls } => write!(
                f,
                "Partial telemetry coverage. The advisor skipped telemetry tuning. Readable matching calls: {calls}."
            ),
            Self::Analyzed { calls } => write!(
                f,
                "Telemetry calls analyzed in the selected window: {calls}."
            ),
        }
    }
}

pub(super) fn recommendations_with_coverage(
    metrics: Option<&BenchmarkMetrics>,
    doctor_report: Option<&Value>,
    telemetry_filter: &TelemetryFilter,
) -> (Vec<TuningRecommendation>, TelemetryCoverage) {
    let recommend =
        |summary| generate_tuning_recommendations_with_telemetry(metrics, doctor_report, summary);
    if !crate::utils::telemetry::is_telemetry_enabled(None) {
        return (recommend(None), TelemetryCoverage::Disabled);
    }
    let read = {
        let sources = read_all_sources();
        if sources.is_empty() || sources.iter().any(|source| source.read.read_errors > 0) {
            return (recommend(None), TelemetryCoverage::ReadError);
        }
        merge_source_events(&sources)
    };
    let summary = aggregate_events(&read, telemetry_filter);
    let calls = summary.calls;
    let coverage = match summary.coverage {
        Coverage::Unavailable => TelemetryCoverage::Unavailable {
            unsupported_lines: summary.unsupported_lines,
        },
        Coverage::Partial => TelemetryCoverage::Partial { calls },
        Coverage::Complete if calls == 0 => TelemetryCoverage::NoCalls,
        Coverage::Complete => TelemetryCoverage::Analyzed { calls },
    };
    (
        recommend((summary.coverage.is_complete() && calls > 0).then_some(&summary)),
        coverage,
    )
}

/// Pure variant of [`generate_tuning_recommendations`] accepting an explicit
/// [`TelemetrySummary`] without touching host disk.
#[must_use]
#[optimize(size)]
pub fn generate_tuning_recommendations_with_telemetry(
    metrics: Option<&BenchmarkMetrics>,
    doctor_report: Option<&Value>,
    telemetry: Option<&TelemetrySummary>,
) -> Vec<TuningRecommendation> {
    let mut recs: Vec<TuningRecommendation> = Vec::new();

    // Skip settings that are already active. An inspected `doctor` report wins over local config.
    let host = doctor_report.map_or_else(
        HostTuning::from_local_config,
        HostTuning::from_doctor_report,
    );
    let target_flag = doctor_report.map_or_else(String::new, format_target_flag);

    if let Some(m) = metrics {
        for diag in evaluate_benchmark_diagnostics(m, None) {
            let mitigated_swarm =
                diag.code == "swarm-low-coverage" && host.swarm_rules_enabled == Some(true);
            let mitigated_full_checks =
                diag.code == "run-checks-full-overuse" && host.spill_enabled == Some(true);
            let ctx = host.decision_context(&target_flag);
            let corrupted_tools = telemetry
                .map(|t| &t.corrupted_arg_tools)
                .filter(|tools| !tools.is_empty());
            let mitigated_corrupted = diag.code == "corrupted-host-args"
                && corrupted_tools.map_or_else(
                    || ctx.corrupted_args_already_mitigated(),
                    |tools| ctx.corrupted_args_mitigated_for_tools(tools),
                );
            if mitigated_corrupted
                && telemetry.is_some_and(|t| t.corruption_ended(m.agy_corrupted_arg_last_ms))
            {
                continue;
            }
            let (command, rationale) = match diag.code {
                "multi-file-reads" => (
                    "agy-fast --cli slice --help".to_owned(),
                    "For large files, use quick_outline in skeleton mode to pick lineRanges for read_slices. Use delta for repeated ranges in one session. Keep read_file when you need entire files.".to_owned(),
                ),
                "redundant-edit-file" => (
                    format!("agy-fast config --rules-profile default{target_flag}"),
                    "Keep multi-file edit batching rules active so consecutive edits collapse into one apply_edits call.".to_owned(),
                ),
                "run-checks-full-overuse" if mitigated_full_checks => (
                    "agy-fast telemetry summary --tool run_checks".to_owned(),
                    "Spill cache is already enabled; omit outputMode (defaults to compact) on routine build/test checks so verbose logs stay in spill files instead of bloating inline turns.".to_owned(),
                ),
                "run-checks-full-overuse" => (
                    format!("agy-fast config --spill on{target_flag}"),
                    "Omit outputMode (defaults to compact) on build/test checks and enable spill cache for verbose logs.".to_owned(),
                ),
                "run-checks-single-cmd" => (
                    format!("agy-fast doctor{target_flag}"),
                    "Route single shell commands to built-in run_command and reserve run_checks for >=2 concurrent checks.".to_owned(),
                ),
                "swarm-low-coverage" if mitigated_swarm => (
                    format!("agy-fast swarm-brief{target_flag}"),
                    "swarmRules is already enabled. Run `agy-fast doctor` to check the hook that adds the CLI commands to each assignment. Workers that Antigravity started before the update do not have them.".to_owned(),
                ),
                "swarm-low-coverage" => (
                    format!("agy-fast config --swarm-rules on{target_flag}"),
                    "Add the agy-fast-mcp --cli commands to the assignment of each new swarm worker.".to_owned(),
                ),
                "corrupted-host-args" => {
                    if let Some(tools) = corrupted_tools {
                        let (cmd, rat, _) = ctx.corrupted_args_guidance_for_tools(tools);
                        (cmd, rat)
                    } else {
                        ctx.corrupted_args_fix()
                    }
                }
                _ => (
                    format!("agy-fast doctor{target_flag}"),
                    "Review local routing rules and tool configuration.".to_owned(),
                ),
            };
            let evidence =
                if diag.code == "corrupted-host-args" && ctx.corrupted_args_already_mitigated() {
                    diag.message
                        .split_once("; prefer eager tool loading")
                        .map_or_else(|| diag.message.clone(), |(head, _)| format!("{head}."))
                } else if mitigated_swarm {
                    diag.message
                        .split_once("; workers have no MCP tools")
                        .map_or_else(|| diag.message.clone(), |(head, _)| format!("{head}."))
                } else {
                    diag.message
                };
            let severity = if mitigated_corrupted || mitigated_swarm || mitigated_full_checks {
                "info"
            } else {
                diag.severity
            };
            recs.push(TuningRecommendation {
                id: diag.code.to_owned(),
                severity: severity.to_owned(),
                evidence,
                command,
                rationale,
            });
        }
    }

    if let Some(report) = doctor_report {
        let target_flag = format_target_flag(report);
        let tool_loading_already_lazy = report
            .pointer("/toolLoading/effective")
            .and_then(Value::as_str)
            == Some("lazy");
        if report
            .pointer("/toolLoading/acpEagerRisk")
            .and_then(Value::as_bool)
            == Some(true)
            && !tool_loading_already_lazy
        {
            recs.push(TuningRecommendation {
                id: "acp-tool-loading-lazy".to_owned(),
                severity: "warn".to_owned(),
                evidence: "ACP/Desktop profile has eager tool loading risk.".to_owned(),
                command: format!("agy-fast config --tool-loading lazy{target_flag}"),
                rationale: "Switch to lazy tool loading to avoid upfront schema bloat in isolated ACP profiles.".to_owned(),
            });
        }

        if report
            .pointer("/toolLoading/mismatch")
            .and_then(Value::as_bool)
            == Some(true)
            || report
                .pointer("/toolProfile/mismatch")
                .and_then(Value::as_bool)
                == Some(true)
        {
            recs.push(TuningRecommendation {
                id: "sync-tool-config".to_owned(),
                severity: "warn".to_owned(),
                evidence: "Saved toolLoading/toolProfile differs from installed mcp_config.json."
                    .to_owned(),
                command: format!("agy-fast install --force{target_flag}"),
                rationale: "Re-sync installed mcp_config.json with saved preferences.".to_owned(),
            });
        }

        if let Some(oversized) = report
            .pointer("/hostHygiene/oversizedRules")
            .and_then(Value::as_array)
            && !oversized.is_empty()
            && host.rules_profile.as_deref() != Some("compact")
        {
            recs.push(TuningRecommendation {
                id: "compact-rules-profile".to_owned(),
                severity: "warn".to_owned(),
                evidence: format!(
                    "{} workspace/global rule file(s) exceed Antigravity's 24,000 B truncation cap.",
                    oversized.len()
                ),
                command: format!("agy-fast config --rules-profile compact{target_flag}"),
                rationale: "Use the compact plugin rules profile and trim oversized workspace rules to avoid silent truncation.".to_owned(),
            });
        }

        if let Some(stale) = report
            .pointer("/hostHygiene/staleDisabledMcp")
            .and_then(Value::as_array)
            && !stale.is_empty()
        {
            recs.push(TuningRecommendation {
                id: "clean-disabled-mcp-schemas".to_owned(),
                severity: "info".to_owned(),
                evidence: format!(
                    "{} stale MCP schema dir(s) remain from disabled plugins.",
                    stale.len()
                ),
                command: format!("agy-fast doctor --json{target_flag}"),
                rationale: "Inspect hostHygiene.staleDisabledMcp and remove unused plugin schema directories manually.".to_owned(),
            });
        }

        recs.extend(mcp_visibility_recommendations(report, &target_flag));

        if report
            .pointer("/spillCache/enabled")
            .and_then(Value::as_bool)
            == Some(false)
        {
            recs.push(TuningRecommendation {
                id: "enable-spill-cache".to_owned(),
                severity: "info".to_owned(),
                evidence: "Spill cache is currently disabled.".to_owned(),
                command: format!("agy-fast config --spill on{target_flag}"),
                rationale: "Enabling spill cache preserves full truncated tool output on disk for targeted follow-up reads.".to_owned(),
            });
        }

        let total_bytes = report
            .pointer("/localStorage/totalTrackedBytes")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let stale_sessions = report
            .pointer("/localStorage/staleSessions60d")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if total_bytes >= crate::phase2::installer::hygiene::STORAGE_WARN_BYTES
            || usize::try_from(stale_sessions).unwrap_or(usize::MAX)
                >= crate::phase2::installer::hygiene::STORAGE_WARN_STALE_SESSIONS
        {
            let human_size = crate::phase2::installer::format_byte_size(total_bytes);
            recs.push(TuningRecommendation {
                id: "prune-old-storage".to_owned(),
                severity: "info".to_owned(),
                evidence: format!(
                    "Local Antigravity storage tracks {human_size} ({total_bytes} bytes) with {stale_sessions} sessions older than 60 days."
                ),
                command: format!("agy-fast doctor --json{target_flag}"),
                rationale: "Archive or prune old Antigravity brain sessions manually if disk usage or startup slows down.".to_owned(),
            });
        }
    }

    if let Some(summary) = telemetry {
        let ctx = host.decision_context(&target_flag);
        for rec in evaluate_telemetry_decisions_with_context(summary, &ctx) {
            if rec.id == "telemetry-corrupted-host-args"
                && let Some(pos) = recs.iter().position(|e| e.id == "corrupted-host-args")
            {
                if rec.severity == "warn" && recs[pos].severity != "warn" {
                    recs[pos] = rec;
                }
                continue;
            }
            if !recs.iter().any(|existing| existing.id == rec.id) {
                recs.push(rec);
            }
        }
    }

    recs
}

const ADVISOR_HEADING: &str = "# agy-fast Tuning Advisor";

/// Format tuning recommendations as a concise Markdown list.
#[must_use]
pub fn format_recommendations_markdown(recs: &[TuningRecommendation]) -> String {
    if recs.is_empty() {
        return format!(
            "{ADVISOR_HEADING}\n\nNo tuning recommendations from the available data.\n"
        );
    }
    let mut out = format!("{ADVISOR_HEADING}\n\n");
    if recs.iter().any(|r| r.command.contains(" --target '")) {
        out.push_str("_Note: `--target '...'` commands use PowerShell literal quoting._\n\n");
    }
    for (idx, r) in recs.iter().enumerate() {
        let _ = writeln!(
            out,
            "{}. **[{}]** `{}` — {}\n   - Suggested command: `{}`\n   - Why: {}",
            idx + 1,
            r.severity,
            r.id,
            r.evidence,
            r.command,
            r.rationale
        );
    }
    out
}

pub(super) fn format_suggest_report_markdown(
    recs: &[TuningRecommendation],
    sessions_analyzed: u64,
    coverage: &TelemetryCoverage,
) -> String {
    let mut out = if sessions_analyzed == 0 && recs.is_empty() {
        format!("{ADVISOR_HEADING}\n")
    } else {
        format_recommendations_markdown(recs)
    };
    if sessions_analyzed == 0 {
        out.push_str(
            "\nNo matching sessions analyzed. Pass an explicit transcript path, use --local, or adjust --days / --since / --until (or run `agy-fast doctor --tune` for live config checks).\n",
        );
    }
    let _ = writeln!(out, "\n{coverage}");
    out
}
