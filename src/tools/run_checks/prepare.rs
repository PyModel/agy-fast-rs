use crate::utils::output_filter::{
    FormatCompactCommandOutputParams, PreparedCompactCommandOutput, PreparedOutputKind,
    format_exit_failure_label, normalize_terminal_output, prepare_compact_command_output,
    render_prepared_compact_command_output, truncate_head_tail_with_notice,
};
use crate::utils::telemetry::{scrub_command_output, scrub_secrets};
use crate::utils::utf16::utf16_len;

use super::helpers::{
    cap_cmd_display, flatten_one_line_cmd, join_pass_body, sanitize_one_line_cmd,
};
use super::{
    CheckRunOutcome, CompactFailEntry, CompactPassEntry, FullPreparedEntry, MAX_CMD_ECHO_BYTES,
    MAX_CMD_ECHO_CHARS,
};

/// How much of a passing command's data compact mode shows. The rest goes to the saved output.
const MAX_PASS_DATA_CHARS: usize = 2_000;

pub(super) struct PreparedCheckRender {
    pub(super) is_full_mode: bool,
    pub(super) summary_header: String,
    pub(super) failed_count: usize,
    pub(super) not_run_count: usize,
    pub(super) full_prepared: Option<Vec<FullPreparedEntry>>,
    pub(super) has_passing_output_in_full_mode: bool,
    pub(super) clean_usage_tip: Option<&'static str>,
    pub(super) compact_pass_prepared: Vec<CompactPassEntry>,
    pub(super) compact_fail_prepared: Vec<CompactFailEntry>,
}

fn outcome_badge(passed: bool, res: &crate::utils::exec_utils::ExecResult) -> String {
    if res.error.is_some() {
        "ERROR".to_string()
    } else if res.timed_out {
        "TIMEOUT".to_string()
    } else if passed {
        "PASS".to_string()
    } else {
        format!(
            "FAIL ({})",
            format_exit_failure_label(res.exit_code.map(i64::from), res.signal.as_deref())
        )
    }
}

pub(super) fn prepare_check_render(
    outcomes: &[CheckRunOutcome],
    is_full_mode: bool,
    max_chars: usize,
    wall_ms: u64,
    safe_budget_ms: u64,
) -> PreparedCheckRender {
    let mut passed_count = 0;
    let mut failed_count = 0;
    let mut skipped_count = 0;
    let mut cancelled_count = 0;
    let mut not_run_count = 0;
    let mut raw_total_output_bytes = 0;
    let mut timed_out = false;
    let mut unavailable = 0;
    for outcome in outcomes {
        if outcome.skipped_by_fail_fast {
            skipped_count += 1;
        } else if outcome.cancelled_by_fail_fast {
            cancelled_count += 1;
        } else if let Some(result) = &outcome.result {
            raw_total_output_bytes += result.stdout.len() + result.stderr.len();
            if outcome.passed {
                passed_count += 1;
            } else {
                failed_count += 1;
                timed_out |= result.timed_out;
                unavailable += usize::from(!result.has_process_outcome());
            }
        } else {
            not_run_count += 1;
        }
    }

    let mut counts = vec![format!("{passed_count}/{} passed", outcomes.len())];
    if failed_count > 0 {
        counts.push(format!("{failed_count} failed"));
    }
    if cancelled_count > 0 && skipped_count > 0 {
        counts.push(format!(
            "{cancelled_count} cancelled, {skipped_count} skipped (failFast)"
        ));
    } else if cancelled_count > 0 {
        counts.push(format!("{cancelled_count} cancelled (failFast)"));
    } else if skipped_count > 0 {
        counts.push(format!("{skipped_count} skipped (failFast)"));
    }
    if not_run_count > 0 {
        let budget_sec = (safe_budget_ms + 500) / 1000;
        counts.push(format!(
            "{not_run_count} not run (call time budget of {budget_sec}s used up; run them in another call)"
        ));
    }
    let summary_header = format!("Checks: {} (wall: {wall_ms}ms)", counts.join(", "));
    let failure_summary = outcomes.iter().find_map(|o| {
        if o.skipped_by_fail_fast || o.cancelled_by_fail_fast || o.passed {
            return None;
        }
        let res = o.result.as_ref()?;
        Some(format!(
            "{summary_header} | ## [{}] {} ({}ms)",
            outcome_badge(false, res),
            o.spec.name,
            res.duration_ms
        ))
    });

    crate::utils::telemetry::record_check_failures(
        failed_count,
        timed_out,
        unavailable > 0,
        failure_summary,
    );
    crate::utils::telemetry::record_unanswered(
        skipped_count + cancelled_count + not_run_count + unavailable,
    );
    crate::utils::telemetry::record_raw_bytes_at_least(
        u64::try_from(raw_total_output_bytes).unwrap_or(u64::MAX),
    );

    let all_passed_cleanly = !outcomes.is_empty() && passed_count == outcomes.len();

    let full_prepared = is_full_mode.then(|| build_full_prepared(outcomes));

    let has_passing_output_in_full_mode = is_full_mode
        && full_prepared.as_ref().is_some_and(|entries| {
            entries.iter().enumerate().any(|(idx, entry)| {
                outcomes.get(idx).is_some_and(|o| o.passed)
                    && matches!(
                        entry,
                        FullPreparedEntry::Completed { raw_body, .. } if raw_body != "(no output)"
                    )
            })
        });

    let clean_usage_tip: Option<&'static str> = if !all_passed_cleanly {
        None
    } else if outcomes.len() == 1 && is_full_mode && has_passing_output_in_full_mode {
        Some(
            "\nTip: use run_command for 1 command or stdout probes; omit outputMode (\"compact\") for pass/fail checks.",
        )
    } else if outcomes.len() > 1 && is_full_mode && has_passing_output_in_full_mode {
        Some(
            "\nTip: omit outputMode (defaults to \"compact\") for pass/fail checks; reserve \"full\" for exit-0 warnings.",
        )
    } else if outcomes.len() == 1 && !is_full_mode && raw_total_output_bytes <= 10_240 {
        Some(
            "\nTip: for 1 lightweight command, prefer run_command; reserve run_checks for >=2 commands or >10KB noisy logs.",
        )
    } else {
        None
    };

    let (compact_pass_prepared, compact_fail_prepared) = if is_full_mode {
        (Vec::new(), Vec::new())
    } else {
        build_compact_prepared(outcomes, max_chars)
    };

    PreparedCheckRender {
        is_full_mode,
        summary_header,
        failed_count,
        not_run_count,
        full_prepared,
        has_passing_output_in_full_mode,
        clean_usage_tip,
        compact_pass_prepared,
        compact_fail_prepared,
    }
}

fn build_full_prepared(outcomes: &[CheckRunOutcome]) -> Vec<FullPreparedEntry> {
    outcomes
        .iter()
        .map(|o| {
            if o.skipped_by_fail_fast {
                let header_line = format!("- [SKIPPED] {}", o.spec.name);
                let safe_cmd = cap_cmd_display(&sanitize_one_line_cmd(&o.spec.command), 120, 120);
                let raw_body = "skipped (failFast)".to_string();
                let full_block = format!("{header_line} (`{safe_cmd}`): {raw_body}");
                return FullPreparedEntry::FailFastStop {
                    char_size: utf16_len(&full_block),
                    byte_size: full_block.len(),
                    header_line,
                    raw_body,
                    full_block,
                };
            }
            if o.cancelled_by_fail_fast
                && let Some(ref res) = o.result
            {
                let header_line = format!("- [CANCELLED {}ms] {}", res.duration_ms, o.spec.name);
                let safe_cmd = cap_cmd_display(&sanitize_one_line_cmd(&o.spec.command), 120, 120);
                let raw_body = "cancelled (failFast)".to_string();
                let full_block = format!("{header_line} (`{safe_cmd}`): {raw_body}");
                return FullPreparedEntry::FailFastStop {
                    char_size: utf16_len(&full_block),
                    byte_size: full_block.len(),
                    header_line,
                    raw_body,
                    full_block,
                };
            }
            let Some(ref res) = o.result else {
                return FullPreparedEntry::NotRun {
                    spec: o.spec.clone(),
                };
            };
            let badge = outcome_badge(o.passed, res);
            let header_line = format!("## [{badge}] {} ({}ms)", o.spec.name, res.duration_ms);
            let echo_cmd = cap_cmd_display(
                &flatten_one_line_cmd(&o.spec.command),
                MAX_CMD_ECHO_CHARS,
                MAX_CMD_ECHO_BYTES,
            );
            let full_prefix = format!("{header_line}\n$ {echo_cmd}\n");
            // Like the compact answer and the spill file, this answer redacts secrets.
            let combined = combined_output(
                &scrub_command_output(&res.stdout),
                &scrub_command_output(&res.stderr),
            );
            let raw_body = if let Some(ref e) = res.error {
                format!("spawn error: {}", scrub_secrets(e))
            } else if combined.is_empty() {
                "(no output)".to_string()
            } else {
                combined
            };
            let full_block = format!("{full_prefix}{raw_body}");
            FullPreparedEntry::Completed {
                passed: o.passed,
                is_collapsed_pass: false,
                echo_cmd,
                header_line,
                raw_body,
                char_size: utf16_len(&full_block),
                byte_size: full_block.len(),
                full_block,
            }
        })
        .collect()
}

fn combined_output(stdout: &str, stderr: &str) -> String {
    let out = normalize_terminal_output(stdout);
    let err = normalize_terminal_output(stderr);
    match (out.is_empty(), err.is_empty()) {
        (_, true) => out,
        (true, false) => err,
        (false, false) => format!("{out}\n{err}"),
    }
}

/// The body of a passing check, its trailing warning tag, and whether it leaves output out.
///
/// The log of a known tool is reduced to its summary line. Any other output is an answer that the
/// caller asked for, so it is shown.
fn render_pass_body(
    prepared: &PreparedCompactCommandOutput,
    stdout: &str,
    stderr: &str,
) -> (String, Option<String>, bool) {
    let signals = prepared.pass_signals.as_ref().map(|sig| format!("[{sig}]"));
    if matches!(
        prepared.kind,
        PreparedOutputKind::PassData | PreparedOutputKind::PassMixed
    ) {
        let output = combined_output(stdout, stderr);
        let shown = truncate_head_tail_with_notice(&output, MAX_PASS_DATA_CHARS);
        if shown == output {
            return (format!("\n{output}"), None, false);
        }
        if prepared.kind == PreparedOutputKind::PassData {
            let tag = signals
                .as_ref()
                .map_or_else(String::new, |tag| format!(" {tag}"));
            return (format!("\n{shown}{tag}"), signals, true);
        }
    }
    let meta = render_prepared_compact_command_output(prepared, 300);
    if prepared.kind == PreparedOutputKind::PassMixed {
        let note = format!(
            "[1 of {} lines; outputMode \"full\" shows all]",
            prepared.raw_lines
        );
        return (format!("{} {note}", meta.text), Some(note), meta.truncated);
    }
    let tag = signals.filter(|tag| meta.text.ends_with(tag));
    (meta.text, tag, meta.truncated)
}

fn build_compact_prepared(
    outcomes: &[CheckRunOutcome],
    max_chars: usize,
) -> (Vec<CompactPassEntry>, Vec<CompactFailEntry>) {
    let mut compact_pass_prepared: Vec<CompactPassEntry> = Vec::new();
    let mut compact_fail_prepared: Vec<CompactFailEntry> = Vec::new();

    for (i, o) in outcomes.iter().enumerate() {
        if o.skipped_by_fail_fast {
            let compact_header = format!("- [SKIPPED] {}", o.spec.name);
            let safe_cmd = cap_cmd_display(&sanitize_one_line_cmd(&o.spec.command), 120, 120);
            let body = "skipped (failFast)".to_string();
            let full_block = format!("{compact_header} (`{safe_cmd}`): {body}");
            compact_pass_prepared.push(CompactPassEntry {
                index: i,
                compact_header,
                body,
                signal_tag: None,
                full_block,
                truncated: false,
            });
            continue;
        }
        if o.cancelled_by_fail_fast
            && let Some(ref res) = o.result
        {
            let compact_header = format!("- [CANCELLED {}ms] {}", res.duration_ms, o.spec.name);
            let safe_cmd = cap_cmd_display(&sanitize_one_line_cmd(&o.spec.command), 120, 120);
            let body = "cancelled (failFast)".to_string();
            let full_block = format!("{compact_header} (`{safe_cmd}`): {body}");
            compact_pass_prepared.push(CompactPassEntry {
                index: i,
                compact_header,
                body,
                signal_tag: None,
                full_block,
                truncated: false,
            });
            continue;
        }
        let Some(ref res) = o.result else {
            continue;
        };
        // The answer redacts secrets like the spill file does.
        let stdout = scrub_command_output(&res.stdout);
        let stderr = scrub_command_output(&res.stderr);
        if o.passed {
            let prepared_pass = prepare_compact_command_output(&FormatCompactCommandOutputParams {
                stdout: stdout.clone(),
                stderr: stderr.clone(),
                exit_code: res.exit_code.map(i64::from),
                signal: res.signal.clone(),
                timed_out: res.timed_out,
                error: res.error.as_deref().map(|e| scrub_secrets(e).into_owned()),
                max_chars: 300,
            });
            let (body, signal_tag, truncated) = render_pass_body(&prepared_pass, &stdout, &stderr);
            let compact_header = format!("- [PASS {}ms] {}", res.duration_ms, o.spec.name);
            let safe_cmd = cap_cmd_display(&sanitize_one_line_cmd(&o.spec.command), 120, 120);
            let full_block = join_pass_body(&format!("{compact_header} (`{safe_cmd}`)"), &body);
            compact_pass_prepared.push(CompactPassEntry {
                index: i,
                compact_header,
                body,
                signal_tag,
                full_block,
                truncated,
            });
            continue;
        }

        let badge = if res.error.is_some() {
            "ERROR".to_string()
        } else if res.timed_out {
            "TIMEOUT".to_string()
        } else {
            format!(
                "FAIL ({})",
                format_exit_failure_label(res.exit_code.map(i64::from), res.signal.as_deref())
            )
        };
        let badge_line = format!("## [{badge} {}ms] {}", res.duration_ms, o.spec.name);
        let echo_cmd = cap_cmd_display(
            &flatten_one_line_cmd(&o.spec.command),
            MAX_CMD_ECHO_CHARS,
            MAX_CMD_ECHO_BYTES,
        );
        let header = format!("{badge_line}\n$ {echo_cmd}\n");
        let prepared = prepare_compact_command_output(&FormatCompactCommandOutputParams {
            stdout,
            stderr,
            exit_code: res.exit_code.map(i64::from),
            signal: res.signal.clone(),
            timed_out: res.timed_out,
            error: res.error.as_deref().map(|e| scrub_secrets(e).into_owned()),
            max_chars,
        });
        let pass1_ceiling = max_chars.max(utf16_len(&prepared.body_text) + 256);
        let pass1_meta = render_prepared_compact_command_output(&prepared, pass1_ceiling);
        let pass1_block = format!("{header}{}", pass1_meta.text);
        compact_fail_prepared.push(CompactFailEntry {
            index: i,
            spec: o.spec.clone(),
            echo_cmd,
            badge_line,
            header,
            prepared,
            pass1_body: pass1_meta.text,
            pass1_block,
            pass1_truncated: pass1_meta.truncated,
        });
    }

    (compact_pass_prepared, compact_fail_prepared)
}
