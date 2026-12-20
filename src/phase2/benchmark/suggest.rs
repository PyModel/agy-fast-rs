//! Self-reinforcing local tuning advisor (`agy-fast-mcp benchmark suggest` / `agy-fast doctor --tune`).
//!
//! Derives concrete, copy-pasteable configuration and workflow recommendations strictly from
//! local Antigravity transcripts and `doctor` diagnostics (100% offline, zero cloud upload).

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::core::{BenchmarkMetrics, evaluate_benchmark_diagnostics};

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
    if is_windows {
        let escaped = trimmed.replace('\'', "''");
        format!(" --target '{escaped}'")
    } else {
        let escaped = crate::phase2::installer::escape_posix_double_quoted(trimmed);
        format!(" --target \"{escaped}\"")
    }
}

fn format_target_flag(report: &Value) -> String {
    let Some(target) = report.get("targetDir").and_then(Value::as_str) else {
        return String::new();
    };
    format_target_flag_for_platform(target, cfg!(windows))
}

/// Generate concrete local configuration and routing recommendations from
/// optional transcript [`BenchmarkMetrics`] and optional `doctor` JSON report,
/// merging live local telemetry decisions when telemetry is active.
#[must_use]
pub fn generate_tuning_recommendations(
    metrics: Option<&BenchmarkMetrics>,
    doctor_report: Option<&Value>,
) -> Vec<TuningRecommendation> {
    let live_telemetry = if crate::utils::telemetry::is_telemetry_enabled(None) {
        crate::utils::telemetry::resolve_telemetry_paths(None).and_then(|paths| {
            let read = crate::utils::telemetry::read_events(&paths);
            (!read.events.is_empty()).then(|| {
                crate::phase2::telemetry::aggregate_events(
                    &read,
                    &crate::phase2::telemetry::TelemetryFilter::default(),
                )
            })
        })
    } else {
        None
    };
    generate_tuning_recommendations_with_telemetry(metrics, doctor_report, live_telemetry.as_ref())
}

/// Pure variant of [`generate_tuning_recommendations`] accepting an explicit
/// [`crate::phase2::telemetry::TelemetrySummary`] without touching host disk.
#[must_use]
pub fn generate_tuning_recommendations_with_telemetry(
    metrics: Option<&BenchmarkMetrics>,
    doctor_report: Option<&Value>,
    telemetry: Option<&crate::phase2::telemetry::TelemetrySummary>,
) -> Vec<TuningRecommendation> {
    let mut recs: Vec<TuningRecommendation> = Vec::new();

    // Resolve already-enabled preferences so we avoid recommending settings that are already active.
    // When a `doctor` report is supplied, trust its inspected state; otherwise read local `config.json`.
    let (
        spill_already_enabled,
        swarm_rules_already_enabled,
        rules_profile_effective,
        tool_loading_effective,
        acp_eager_risk,
        edits_format_effective,
    ) = if let Some(report) = doctor_report {
        (
            report
                .pointer("/spillCache/enabled")
                .and_then(Value::as_bool),
            report
                .pointer("/swarmRules/enabled")
                .and_then(Value::as_bool),
            report
                .pointer("/rulesProfile/effective")
                .and_then(Value::as_str)
                .map(str::to_string),
            report
                .pointer("/toolLoading/effective")
                .and_then(Value::as_str)
                .map(str::to_string),
            report
                .pointer("/toolLoading/acpEagerRisk")
                .and_then(Value::as_bool),
            report
                .pointer("/hostCompat/editsFormat")
                .and_then(Value::as_str)
                .map(str::to_string),
        )
    } else {
        let cfg = crate::phase2::installer::config::load_updater_config_map();
        let spill_env = std::env::var("AGY_FAST_SPILL")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let spill = match spill_env.as_deref() {
            Some("0" | "off" | "false" | "no") => Some(false),
            Some(_) => Some(true),
            None => cfg
                .get("spill")
                .and_then(crate::phase2::installer::config::parse_spill_value),
        };
        let swarm = std::env::var("AGY_FAST_SWARM_RULES")
            .ok()
            .as_deref()
            .and_then(crate::phase2::installer::config::parse_swarm_rules_flag_value)
            .or_else(|| {
                cfg.get("swarmRules")
                    .and_then(crate::phase2::installer::config::parse_swarm_rules_value)
            });
        let rules_prof = std::env::var("AGY_FAST_RULES_PROFILE")
            .ok()
            .as_deref()
            .and_then(crate::phase2::installer::rules::parse_rules_profile_value)
            .or_else(|| {
                cfg.get("rulesProfile")
                    .and_then(Value::as_str)
                    .and_then(crate::phase2::installer::rules::parse_rules_profile_value)
            })
            .map(str::to_string);
        let tool_loading = cfg
            .get("toolLoading")
            .and_then(Value::as_str)
            .map(str::to_string);
        let edits_fmt = std::env::var("AGY_FAST_EDITS_FORMAT")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                cfg.get("editsFormat")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        (spill, swarm, rules_prof, tool_loading, None, edits_fmt)
    };
    let target_flag = doctor_report.map_or_else(String::new, format_target_flag);

    if let Some(m) = metrics {
        for diag in evaluate_benchmark_diagnostics(m, None) {
            if diag.code == "swarm-low-coverage" && swarm_rules_already_enabled == Some(true) {
                continue;
            }
            if diag.code == "run-checks-full-overuse" && spill_already_enabled == Some(true) {
                continue;
            }
            let (command, rationale) = match diag.code {
                "redundant-edit-file" => (
                    format!("agy-fast config --rules-profile default{target_flag}"),
                    "Keep multi-file edit batching rules active so consecutive edits collapse into one apply_edits call.".to_owned(),
                ),
                "run-checks-full-overuse" => (
                    format!("agy-fast config --spill on{target_flag}"),
                    "Omit outputMode (defaults to compact) on build/test checks and enable spill cache for verbose logs.".to_owned(),
                ),
                "run-checks-single-cmd" => (
                    format!("agy-fast doctor{target_flag}"),
                    "Route single shell commands to built-in run_command and reserve run_checks for >=2 concurrent checks.".to_owned(),
                ),
                "swarm-low-coverage" => (
                    format!("agy-fast config --swarm-rules on{target_flag}"),
                    "Enable swarm worker routing guidance so subagents and swarm workers use agy-fast-mcp --cli.".to_owned(),
                ),
                "corrupted-host-args" => {
                    if tool_loading_effective.as_deref() == Some("lazy")
                        && acp_eager_risk != Some(true)
                    {
                        (
                            format!("agy-fast config --tool-loading eager{target_flag}"),
                            "Switch from untyped lazy call_mcp_tool to typed eager tools so nested arguments stop collapsing.".to_owned(),
                        )
                    } else if edits_format_effective.as_deref() == Some("string") {
                        (
                            "agy-fast telemetry errors --tool apply_edits".to_owned(),
                            "editsFormat=string is already active; inspect remaining call_mcp_tool corruption and avoid retrying corrupted calls.".to_owned(),
                        )
                    } else {
                        (
                            format!("agy-fast config --edits-format string{target_flag}"),
                            "Switch apply_edits to JSON-array string encoding so untyped lazy call_mcp_tool stops collapsing nested edits.".to_owned(),
                        )
                    }
                }
                _ => (
                    format!("agy-fast doctor{target_flag}"),
                    "Review local routing rules and tool configuration.".to_owned(),
                ),
            };
            recs.push(TuningRecommendation {
                id: diag.code.to_owned(),
                severity: diag.severity.to_owned(),
                evidence: diag.message,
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
            && rules_profile_effective.as_deref() != Some("compact")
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
        let ctx = crate::phase2::telemetry::TelemetryDecisionContext {
            spill_enabled: spill_already_enabled,
            tool_loading: tool_loading_effective.as_deref(),
            acp_eager_risk,
            edits_format: edits_format_effective.as_deref(),
            target_flag: &target_flag,
        };
        for rec in
            crate::phase2::telemetry::evaluate_telemetry_decisions_with_context(summary, &ctx)
        {
            if !recs.iter().any(|existing| {
                existing.id == rec.id
                    || (rec.id == "telemetry-corrupted-host-args"
                        && existing.id == "corrupted-host-args")
            }) {
                recs.push(rec);
            }
        }
    }

    recs
}

/// Format tuning recommendations as a concise Markdown list.
#[must_use]
pub fn format_recommendations_markdown(recs: &[TuningRecommendation]) -> String {
    if recs.is_empty() {
        return String::from(
            "# agy-fast Tuning Advisor\n\nNo tuning issues detected. Your current configuration looks healthy.\n",
        );
    }
    let mut out = String::from("# agy-fast Tuning Advisor\n\n");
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
