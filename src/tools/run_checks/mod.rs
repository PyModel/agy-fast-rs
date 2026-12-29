//! Port of `src/tools/run-checks.ts`.

mod exec;
mod helpers;
mod prepare;
mod render;

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::protocol::mcp::McpToolResult;
use crate::utils::arg_validation::{
    CorruptedItem, EXAMPLE_RUN_CHECKS, ParsedArrayResult, format_corrupted_array_error,
    is_plain_object, parse_maybe_json_array, with_validation_example,
};
use crate::utils::exec_utils::{ExecResult, MCP_CALL_BUDGET_SEC};
use crate::utils::fs_utils::resolve_path;
use crate::utils::output_filter::{DEFAULT_INLINE_MAX_BYTES, PreparedCompactCommandOutput};
use crate::utils::spill::{SpillToolName, reserve_and_commit_spill_async};
use crate::utils::telemetry::scrub_secrets;
use crate::utils::utf16::{js_trim, utf16_len};

use super::batch_search::clamp_usize_opt;
use exec::execute_checks_concurrently;
use helpers::{
    DecodedStringCommand, apply_error_hydration, build_run_checks_spill_content,
    decode_stringified_command_spec,
};
use prepare::prepare_check_render;
use render::render_check_output;

pub(super) const MAX_CMD_ECHO_CHARS: usize = 276;
pub(super) const MAX_CMD_ECHO_BYTES: usize = 276;

#[derive(Debug, Clone)]
pub(super) struct CheckCommandSpec {
    pub(super) name: Option<String>,
    pub(super) command: Option<String>,
    pub(super) cwd: Option<Value>,
    pub(super) timeout_sec: Option<Value>,
}

impl CheckCommandSpec {
    pub(super) fn from_map(map: &Map<String, Value>) -> Self {
        Self {
            name: map.get("name").and_then(Value::as_str).map(str::to_string),
            command: map
                .get("command")
                .and_then(Value::as_str)
                .map(str::to_string),
            cwd: map.get("cwd").cloned(),
            timeout_sec: map.get("timeoutSec").cloned(),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct NormalizedCommand {
    pub(super) index: usize,
    pub(super) name: String,
    pub(super) command: String,
    pub(super) cwd: PathBuf,
    pub(super) timeout_ms: u64,
}

#[derive(Debug, Clone)]
pub(super) struct CheckRunOutcome {
    pub(super) spec: NormalizedCommand,
    pub(super) result: Option<ExecResult>,
    pub(super) duration_us: u64,
    pub(super) passed: bool,
    pub(super) skipped_by_fail_fast: bool,
    pub(super) cancelled_by_fail_fast: bool,
}

pub(super) struct CompactPassEntry {
    pub(super) index: usize,
    pub(super) compact_header: String,
    pub(super) body: String,
    pub(super) signal_tag: Option<String>,
    pub(super) full_block: String,
    pub(super) truncated: bool,
}

#[derive(Clone)]
pub(super) enum FullPreparedEntry {
    NotRun {
        spec: NormalizedCommand,
    },
    FailFastStop {
        header_line: String,
        raw_body: String,
        full_block: String,
        char_size: usize,
        byte_size: usize,
    },
    Completed {
        passed: bool,
        is_collapsed_pass: bool,
        echo_cmd: String,
        header_line: String,
        raw_body: String,
        full_block: String,
        char_size: usize,
        byte_size: usize,
    },
}

pub(super) struct CompactFailEntry {
    pub(super) index: usize,
    pub(super) spec: NormalizedCommand,
    pub(super) echo_cmd: String,
    pub(super) badge_line: String,
    pub(super) header: String,
    pub(super) prepared: PreparedCompactCommandOutput,
    pub(super) pass1_body: String,
    pub(super) pass1_block: String,
    pub(super) pass1_truncated: bool,
}

pub(super) struct HydrateState {
    pub(super) blocks: Vec<String>,
    pub(super) fail_rendered: Vec<(usize, String)>,
    pub(super) target_max_chars: usize,
    pub(super) target_max_bytes: usize,
}

pub(super) struct RenderedCheckOutput {
    pub(super) text: String,
    pub(super) truncated: bool,
    pub(super) body_budget: usize,
    pub(super) body_byte_budget: usize,
    pub(super) hydrate_state: Option<HydrateState>,
}

struct ParsedRunChecksArgs {
    normalized: Vec<NormalizedCommand>,
    fail_fast: bool,
    is_full_mode: bool,
    concurrency: usize,
    max_chars: usize,
    max_bytes: usize,
}

async fn parse_run_checks_args(
    args: &Map<String, Value>,
    default_cwd: &Path,
) -> Result<ParsedRunChecksArgs, McpToolResult> {
    let raw_cmds_val = args.get("commands");
    let raw_commands = match parse_maybe_json_array(raw_cmds_val) {
        ParsedArrayResult::Ok(arr) => arr,
        ParsedArrayResult::CorruptedLiteral { value, .. } => {
            let synthetic = match value {
                None => Value::Null,
                Some(b) => Value::Bool(b),
            };
            return Err(McpToolResult {
                text: format_corrupted_array_error(
                    "Validation failed",
                    "run_checks",
                    &[CorruptedItem {
                        label: "commands".to_string(),
                        value: Some(&synthetic),
                        expected: Some("an array of command specs"),
                    }],
                    "immediately fall back to a single compound run_command call.",
                ),
                is_error: true,
            });
        }
        ParsedArrayResult::WrongType { .. }
            if matches!(raw_cmds_val, Some(Value::Bool(_) | Value::Null)) =>
        {
            return Err(McpToolResult {
                text: format_corrupted_array_error(
                    "Validation failed",
                    "run_checks",
                    &[CorruptedItem {
                        label: "commands".to_string(),
                        value: raw_cmds_val,
                        expected: Some("an array of command specs"),
                    }],
                    "immediately fall back to a single compound run_command call.",
                ),
                is_error: true,
            });
        }
        _ => {
            return Err(McpToolResult {
                text: with_validation_example(
                    "Error: 'commands' must be a non-empty array of check commands.",
                    EXAMPLE_RUN_CHECKS,
                ),
                is_error: true,
            });
        }
    };

    crate::utils::telemetry::record_batch_size(raw_commands.len());
    if raw_commands.is_empty() {
        return Err(McpToolResult {
            text: with_validation_example(
                &format_corrupted_array_error(
                    "Error: 'commands' must be a non-empty array of check commands",
                    "run_checks",
                    &[CorruptedItem {
                        label: "commands".to_string(),
                        value: raw_cmds_val,
                        expected: Some("1-12 command specs"),
                    }],
                    "immediately fall back to a single compound run_command call.",
                ),
                EXAMPLE_RUN_CHECKS,
            ),
            is_error: true,
        });
    }
    if raw_commands.len() > 12 {
        return Err(McpToolResult {
            text: "Error: 'commands' supports at most 12 commands per call.".to_string(),
            is_error: true,
        });
    }

    let mut corrupted_msgs: Vec<(usize, String)> = Vec::new();
    let mut decoded_specs: Vec<Option<CheckCommandSpec>> = vec![None; raw_commands.len()];
    for (i, raw) in raw_commands.iter().enumerate() {
        if !raw.is_string() && !is_plain_object(raw) {
            corrupted_msgs.push((
                i,
                "a command string or object ({ name?, command, cwd?, timeoutSec? })".to_string(),
            ));
            continue;
        }
        if let Some(s) = raw.as_str() {
            match decode_stringified_command_spec(s) {
                DecodedStringCommand::Shell => {}
                DecodedStringCommand::Spec(spec) => {
                    if let Some(slot) = decoded_specs.get_mut(i) {
                        *slot = Some(spec);
                    }
                }
                DecodedStringCommand::Corrupted(detail) => {
                    corrupted_msgs.push((
                        i,
                        format!(
                            "a command object ({detail}; refusing to run JSON text as a shell command)"
                        ),
                    ));
                }
            }
        }
    }
    if !corrupted_msgs.is_empty() {
        let items: Vec<CorruptedItem<'_>> = corrupted_msgs
            .iter()
            .map(|(i, expected)| CorruptedItem {
                label: format!("commands[{i}]"),
                value: raw_commands.get(*i),
                expected: Some(expected.as_str()),
            })
            .collect();
        return Err(McpToolResult {
            text: format_corrupted_array_error(
                "Validation failed",
                "run_checks",
                &items,
                "immediately fall back to a single compound run_command call.",
            ),
            is_error: true,
        });
    }

    let cwd_str = args
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let base_cwd = match cwd_str {
        Some(c) => resolve_path(c, Some(default_cwd)),
        None => resolve_path(&default_cwd.to_string_lossy(), None),
    };
    let cwd_error = |message: String| McpToolResult {
        text: format!("Error: {message}"),
        is_error: true,
    };
    super::check_cwd(&base_cwd, "cwd")
        .await
        .map_err(cwd_error)?;

    let fail_fast = match args.get("failFast") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(McpToolResult {
                text: "Error: 'failFast' must be a boolean.".to_string(),
                is_error: true,
            });
        }
    };

    let raw_output_mode = args
        .get("outputMode")
        .filter(|v| !v.is_null() && v.as_str() != Some(""));
    let is_full_mode = match raw_output_mode {
        None => false,
        Some(Value::String(s)) if s == "compact" => false,
        Some(Value::String(s)) if s == "full" => true,
        Some(other) => {
            let repr = serde_json::to_string(other).unwrap_or_else(|_| other.to_string());
            return Err(McpToolResult {
                text: with_validation_example(
                    &format!("Error: 'outputMode' must be \"compact\" or \"full\" (got {repr})."),
                    EXAMPLE_RUN_CHECKS,
                ),
                is_error: true,
            });
        }
    };

    let max_budget_sec_usize = usize::try_from(MCP_CALL_BUDGET_SEC).unwrap_or(150);
    let concurrency = clamp_usize_opt(args.get("concurrency"), 1, 8, 4);
    let default_timeout_sec = clamp_usize_opt(args.get("timeoutSec"), 1, max_budget_sec_usize, 60);
    let max_chars = clamp_usize_opt(
        args.get("maxChars"),
        500,
        DEFAULT_INLINE_MAX_BYTES,
        DEFAULT_INLINE_MAX_BYTES,
    );
    let max_bytes = DEFAULT_INLINE_MAX_BYTES;

    let mut normalized: Vec<NormalizedCommand> = Vec::with_capacity(raw_commands.len());
    for (i, raw) in raw_commands.iter().enumerate() {
        let spec = if let Some(Some(ds)) = decoded_specs.get(i) {
            ds.clone()
        } else if let Some(s) = raw.as_str() {
            CheckCommandSpec {
                name: None,
                command: Some(s.to_string()),
                cwd: None,
                timeout_sec: None,
            }
        } else if let Value::Object(m) = raw {
            CheckCommandSpec::from_map(m)
        } else {
            CheckCommandSpec {
                name: None,
                command: None,
                cwd: None,
                timeout_sec: None,
            }
        };

        let Some(cmd_raw) = spec.command.as_deref().filter(|c| !js_trim(c).is_empty()) else {
            return Err(McpToolResult {
                text: with_validation_example(
                    &format!("Error: commands[{i}] must contain a non-empty 'command' string."),
                    EXAMPLE_RUN_CHECKS,
                ),
                is_error: true,
            });
        };

        super::validate_shell_command(cmd_raw).map_err(|reason| McpToolResult {
            text: format!("Validation failed: commands[{i}] {reason}"),
            is_error: true,
        })?;

        let trimmed_spec_cwd = match spec.cwd.as_ref() {
            None | Some(Value::Null) => "",
            Some(Value::String(s)) => js_trim(s),
            Some(_) => {
                return Err(McpToolResult {
                    text: format!("Error: commands[{i}].cwd must be a string path."),
                    is_error: true,
                });
            }
        };
        let cmd_cwd = if trimmed_spec_cwd.is_empty() {
            base_cwd.clone()
        } else {
            let resolved = resolve_path(trimmed_spec_cwd, Some(&base_cwd));
            super::check_cwd(&resolved, &format!("commands[{i}].cwd"))
                .await
                .map_err(cwd_error)?;
            resolved
        };

        let cmd_timeout_sec = clamp_usize_opt(
            spec.timeout_sec.as_ref(),
            1,
            max_budget_sec_usize,
            default_timeout_sec,
        );
        let name = spec
            .name
            .as_deref()
            .map(js_trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || format!("check-{}", i + 1),
                |s| scrub_secrets(s).into_owned(),
            );
        normalized.push(NormalizedCommand {
            index: i,
            name,
            command: js_trim(cmd_raw).to_string(),
            cwd: cmd_cwd,
            timeout_ms: u64::try_from(cmd_timeout_sec).unwrap_or(MCP_CALL_BUDGET_SEC) * 1000,
        });
    }

    Ok(ParsedRunChecksArgs {
        normalized,
        fail_fast,
        is_full_mode,
        concurrency,
        max_chars,
        max_bytes,
    })
}

/// Runs 1–12 shell check commands concurrently with tiered compact/full budgeting and spill.
pub async fn run_checks(args: &Map<String, Value>, default_cwd: &Path) -> McpToolResult {
    let parsed = match parse_run_checks_args(args, default_cwd).await {
        Ok(p) => p,
        Err(err_res) => return err_res,
    };

    let safe_budget_ms = MCP_CALL_BUDGET_SEC.saturating_mul(1000).max(100);
    let batch = execute_checks_concurrently(
        parsed.normalized,
        parsed.concurrency,
        parsed.fail_fast,
        safe_budget_ms,
    )
    .await;

    let separator = "\n\n";
    let prep = prepare_check_render(
        &batch.outcomes,
        parsed.is_full_mode,
        parsed.max_chars,
        batch.wall_ms,
        safe_budget_ms,
    );

    let initial = render_check_output(
        &prep,
        &batch.outcomes,
        separator,
        parsed.max_chars,
        parsed.max_bytes,
    );
    if initial.truncated {
        crate::utils::telemetry::record_wire_clamped();
        let spill_content = build_run_checks_spill_content(&prep.summary_header, &batch.outcomes);
        let spill_result = reserve_and_commit_spill_async(
            SpillToolName::RunChecks,
            spill_content,
            parsed.max_chars,
            parsed.max_bytes,
            initial.body_budget,
            initial.body_byte_budget,
            None,
        )
        .await;
        if let Some((footer_chars, footer_bytes, footer)) = spill_result {
            let reduced = render_check_output(
                &prep,
                &batch.outcomes,
                separator,
                parsed.max_chars.saturating_sub(footer_chars),
                parsed.max_bytes.saturating_sub(footer_bytes),
            );
            let hydrated_reduced = apply_error_hydration(
                reduced,
                &prep.compact_fail_prepared,
                &prep.summary_header,
                separator,
            )
            .await;
            let with_footer = format!("{hydrated_reduced}{footer}");
            if utf16_len(&with_footer) <= parsed.max_chars && with_footer.len() <= parsed.max_bytes
            {
                return McpToolResult {
                    text: with_footer,
                    is_error: false,
                };
            }
        }
    }

    McpToolResult {
        text: apply_error_hydration(
            initial,
            &prep.compact_fail_prepared,
            &prep.summary_header,
            separator,
        )
        .await,
        is_error: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec(name: &str) -> NormalizedCommand {
        NormalizedCommand {
            index: 0,
            name: name.to_owned(),
            command: "echo test".to_owned(),
            cwd: PathBuf::from("."),
            timeout_ms: 1000,
        }
    }

    fn sample_exec(exit_code: Option<i32>) -> ExecResult {
        ExecResult {
            exit_code,
            duration_ms: 1,
            ..ExecResult::default()
        }
    }

    #[test]
    fn process_outcomes_distinguish_timeouts_and_signals_from_launch_failures() {
        use crate::utils::telemetry::{
            CallStats, SyncCallStatsGuard, TelemetrySurface, build_event,
        };
        let launch = ExecResult {
            error: Some("spawn error".to_owned()),
            ..ExecResult::default()
        };
        let timeout = ExecResult {
            timed_out: true,
            ..ExecResult::default()
        };
        let signal = ExecResult {
            signal: Some("SIGTERM".to_owned()),
            ..ExecResult::default()
        };
        for (results, surface_error, code, trips, badge) in [
            (
                [launch.clone(), launch.clone()],
                false,
                "tool_error",
                0,
                "[ERROR]",
            ),
            (
                [signal.clone(), launch.clone()],
                true,
                "tool_error",
                0,
                "[ERROR]",
            ),
            ([launch, timeout.clone()], true, "timeout", 0, "[TIMEOUT]"),
            ([signal.clone(), timeout], true, "timeout", 1, "[TIMEOUT]"),
            (
                [signal, sample_exec(Some(1))],
                true,
                "non_zero_exit",
                1,
                "SIGTERM",
            ),
        ] {
            let outcomes = results.map(|result| CheckRunOutcome {
                spec: sample_spec("check"),
                result: Some(result),
                duration_us: 1,
                passed: false,
                skipped_by_fail_fast: false,
                cancelled_by_fail_fast: false,
            });
            let stats = std::sync::Arc::new(CallStats::default());
            let _guard = SyncCallStatsGuard::enter(std::sync::Arc::clone(&stats));
            let prep = prepare_check_render(&outcomes, false, 1000, 10, 1000);
            let event = build_event(
                TelemetrySurface::Mcp,
                "run_checks",
                Path::new("."),
                10,
                2,
                0,
                0,
                &prep.summary_header,
                surface_error,
                &stats,
            );
            assert!(!event.ok);
            assert_eq!(event.error_code.as_deref(), Some(code));
            let summary = event.error_summary.unwrap_or_default();
            assert!(summary.contains(badge), "{summary}");
            assert_eq!(event.checks_failed, 2);
            assert_eq!(event.round_trips_saved, trips);
        }
    }

    #[test]
    fn count_failed_check_outcomes_excludes_not_run_passed_skipped_and_cancelled() {
        let outcomes = vec![
            // Passed
            CheckRunOutcome {
                spec: sample_spec("pass"),
                result: Some(sample_exec(Some(0))),
                duration_us: 10,
                passed: true,
                skipped_by_fail_fast: false,
                cancelled_by_fail_fast: false,
            },
            // Genuine failure
            CheckRunOutcome {
                spec: sample_spec("fail"),
                result: Some(sample_exec(Some(1))),
                duration_us: 10,
                passed: false,
                skipped_by_fail_fast: false,
                cancelled_by_fail_fast: false,
            },
            // Skipped by fail-fast
            CheckRunOutcome {
                spec: sample_spec("skipped"),
                result: None,
                duration_us: 0,
                passed: false,
                skipped_by_fail_fast: true,
                cancelled_by_fail_fast: false,
            },
            // Cancelled by fail-fast
            CheckRunOutcome {
                spec: sample_spec("cancelled"),
                result: Some(sample_exec(None)),
                duration_us: 5,
                passed: false,
                skipped_by_fail_fast: false,
                cancelled_by_fail_fast: true,
            },
            // Not run due to call budget exhaustion (result: None)
            CheckRunOutcome {
                spec: sample_spec("not-run"),
                result: None,
                duration_us: 0,
                passed: false,
                skipped_by_fail_fast: false,
                cancelled_by_fail_fast: false,
            },
        ];
        let stats = std::sync::Arc::new(crate::utils::telemetry::CallStats::default());
        let _guard =
            crate::utils::telemetry::SyncCallStatsGuard::enter(std::sync::Arc::clone(&stats));
        let prep = prepare_check_render(&outcomes, false, 1000, 10, 1000);
        let event = crate::utils::telemetry::build_event(
            crate::utils::telemetry::TelemetrySurface::Mcp,
            "run_checks",
            Path::new("."),
            1,
            5,
            0,
            0,
            &prep.summary_header,
            false,
            &stats,
        );
        assert_eq!(event.checks_failed, 1);
        assert_eq!(event.round_trips_saved, 1);
    }

    #[test]
    fn full_mode_diagnostic_uses_failed_check_outcome_not_passing_stdout() {
        let outcomes = vec![
            CheckRunOutcome {
                spec: sample_spec("pass-fake"),
                result: Some(ExecResult {
                    exit_code: Some(0),
                    stdout: "## [FAIL (exit 99)] fixture-example (1ms)\n".to_owned(),
                    ..ExecResult::default()
                }),
                duration_us: 10,
                passed: true,
                skipped_by_fail_fast: false,
                cancelled_by_fail_fast: false,
            },
            CheckRunOutcome {
                spec: sample_spec("actual-check"),
                result: Some(ExecResult {
                    exit_code: Some(1),
                    stderr: "boom\n".to_owned(),
                    ..ExecResult::default()
                }),
                duration_us: 10,
                passed: false,
                skipped_by_fail_fast: false,
                cancelled_by_fail_fast: false,
            },
        ];
        let stats = std::sync::Arc::new(crate::utils::telemetry::CallStats::default());
        let _guard =
            crate::utils::telemetry::SyncCallStatsGuard::enter(std::sync::Arc::clone(&stats));
        let prep = prepare_check_render(&outcomes, true, 8000, 10, 5000);
        let output_text = format!(
            "{}\n## [PASS] pass-fake (0ms)\n## [FAIL (exit 99)] fixture-example (1ms)\n## [FAIL (exit 1)] actual-check (0ms)\nboom\n",
            prep.summary_header
        );
        let event = crate::utils::telemetry::build_event(
            crate::utils::telemetry::TelemetrySurface::Cli,
            "run_checks",
            Path::new("."),
            10,
            2,
            0,
            0,
            &output_text,
            true,
            &stats,
        );
        let summary = event.error_summary.unwrap_or_default();
        assert!(summary.contains("actual-check"), "{summary}");
        assert!(!summary.contains("fixture-example"), "{summary}");
    }
}
