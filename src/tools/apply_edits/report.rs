use super::{
    TruncateMode, fit_sections_to_byte_budget, slice_utf8_bytes, slice_utf8_bytes_tail,
    truncate_with_byte_notice,
};

pub(super) fn summarize(plans: &[super::PlannedWrite], numbered: bool) -> Vec<String> {
    plans
        .iter()
        .enumerate()
        .map(|(index, p)| {
            let id = if numbered {
                format!("#{} ", index + 1)
            } else {
                String::new()
            };
            if p.is_no_op {
                return format!(
                    "- {id}{}: unchanged (no-op: replacement identical to target)",
                    p.rel_path
                );
            }
            let shifted_note = if p.shifted_hunks.is_empty() {
                String::new()
            } else {
                format!("; auto-shifted {}", p.shifted_hunks.join(", "))
            };
            let action = if p.created {
                "created".to_string()
            } else {
                let plural = if p.hunk_count == 1 { "" } else { "es" };
                format!("updated ({} match{plural}{shifted_note})", p.hunk_count)
            };
            let hint = if p.api_impact {
                " [api-impact] check callers"
            } else {
                ""
            };
            format!(
                "- {id}{}: {action}, lines {:+}{hint}",
                p.rel_path, p.line_delta
            )
        })
        .collect()
}

pub(super) fn format_error_bullets_within_bytes(
    heading: &str,
    errors: &[String],
    max_bytes: usize,
) -> String {
    let full = format!("{heading}\n- {}", errors.join("\n- "));
    if full.len() <= max_bytes {
        return full;
    }
    let heading_prefix = format!("{heading}\n");
    let avail_bytes = max_bytes.saturating_sub(heading_prefix.len());
    if avail_bytes <= 64 || errors.len() <= 1 {
        return truncate_with_byte_notice(&full, max_bytes);
    }
    let bullets: Vec<String> = errors.iter().map(|e| format!("- {e}")).collect();
    let fitted = fit_sections_to_byte_budget(
        &bullets,
        avail_bytes,
        Some(avail_bytes),
        "\n",
        TruncateMode::Head,
    );
    let assembled = format!("{heading_prefix}{fitted}");
    if assembled.len() <= max_bytes {
        assembled
    } else {
        truncate_with_byte_notice(&assembled, max_bytes)
    }
}

pub(super) fn format_applied_count_phrase(
    total_count: usize,
    no_op_count: usize,
    dry_run: bool,
) -> String {
    if dry_run {
        if no_op_count > 0 {
            format!("{total_count} valid ({no_op_count} unchanged)")
        } else {
            format!("{total_count} valid")
        }
    } else {
        let written_count = total_count.saturating_sub(no_op_count);
        if no_op_count > 0 {
            format!("{written_count} written, {no_op_count} unchanged")
        } else {
            format!("{written_count} written")
        }
    }
}

pub(super) fn format_applied_summary_compact(
    total_count: usize,
    no_op_count: usize,
    dry_run: bool,
) -> String {
    if dry_run {
        if no_op_count > 0 {
            format!("{total_count} file(s) valid ({no_op_count} unchanged)")
        } else {
            format!("{total_count} file(s) valid")
        }
    } else {
        let written_count = total_count.saturating_sub(no_op_count);
        if no_op_count > 0 {
            format!("{written_count} file(s) written, {no_op_count} unchanged")
        } else {
            format!("{written_count} file(s) written")
        }
    }
}

pub(super) fn compact_summary_lines_to_bytes(
    header: &str,
    summary_lines: &[String],
    no_op_count: usize,
    max_bytes: usize,
) -> String {
    let full = format!("{header}\n{}", summary_lines.join("\n"));
    if full.len() <= max_bytes {
        return full;
    }
    let count_summary = format_applied_summary_compact(summary_lines.len(), no_op_count, false);
    let total_phrase = format_applied_count_phrase(summary_lines.len(), no_op_count, false);
    let minimal =
        format!("{header} ({count_summary}; list omitted to preserve verify diagnostics)");
    let header_prefix = format!("{header}\n");
    let mut kept: Vec<&str> = Vec::new();
    let mut used_bytes = header_prefix.len();

    for (i, line) in summary_lines.iter().enumerate() {
        let remaining = summary_lines.len() - (i + 1);
        let omit_notice = if remaining > 0 {
            format!("\n... (+{remaining} more applied file(s) omitted; total {total_phrase})")
        } else {
            String::new()
        };
        let line_bytes = usize::from(!kept.is_empty()) + line.len();
        if used_bytes + line_bytes + omit_notice.len() > max_bytes {
            break;
        }
        kept.push(line.as_str());
        used_bytes += line_bytes;
    }

    if !kept.is_empty() {
        let omitted = summary_lines.len() - kept.len();
        return if omitted > 0 {
            format!(
                "{header_prefix}{}\n... (+{omitted} more applied file(s) omitted; total {total_phrase})",
                kept.join("\n")
            )
        } else {
            format!("{header_prefix}{}", kept.join("\n"))
        };
    }
    if minimal.len() <= max_bytes {
        minimal
    } else {
        truncate_with_byte_notice(&minimal, max_bytes)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors formatBestEffortPartialResult in TS"
)]
pub(super) fn format_best_effort_partial_result(
    partial_header: &str,
    errors: &[String],
    summary_lines: &[String],
    applied_paths: &[&str],
    no_op_count: usize,
    dry_run: bool,
    verify_skipped: bool,
    max_bytes: usize,
) -> String {
    let failed_heading = if dry_run {
        "Failed (correct these files and retry the full dry run):"
    } else {
        "Failed (retry all intended edits for these failed files; skip applied files):"
    };
    let failed_full = format!("{failed_heading}\n- {}", errors.join("\n- "));
    let applied_full = format!("Applied:\n{}", summary_lines.join("\n"));
    let verify_note = if verify_skipped {
        "Verify skipped because failed file(s) remain; fix only the failed file(s) and re-run verify."
    } else {
        ""
    };

    let join_sections = |failed_text: &str, applied_text: &str| -> String {
        let mut parts = vec![partial_header, failed_text, applied_text];
        if !verify_note.is_empty() {
            parts.push(verify_note);
        }
        parts.join("\n\n")
    };

    let full_text = join_sections(&failed_full, &applied_full);
    if full_text.len() <= max_bytes {
        return full_text;
    }

    let count_summary = format_applied_summary_compact(summary_lines.len(), no_op_count, dry_run);
    let total_phrase = format_applied_count_phrase(summary_lines.len(), no_op_count, dry_run);
    let minimal_applied =
        format!("Applied: {count_summary} (list omitted to preserve failure diagnostics).");

    let fixed_bytes = partial_header.len()
        + 4
        + if verify_note.is_empty() {
            0
        } else {
            2 + verify_note.len()
        };
    let min_applied_bytes = applied_full.len().min(minimal_applied.len());
    let max_failed_bytes = max_bytes
        .saturating_sub(fixed_bytes + min_applied_bytes)
        .max(256);
    let failed_section =
        format_error_bullets_within_bytes(failed_heading, errors, max_failed_bytes);

    let remaining_for_applied = max_bytes.saturating_sub(fixed_bytes + failed_section.len());
    let mut applied_section = minimal_applied;
    if remaining_for_applied >= applied_full.len() {
        applied_section = applied_full;
    } else {
        let applied_prefix = "Applied:\n";
        let mut kept_lines: Vec<&str> = Vec::new();
        let mut used_bytes = applied_prefix.len();
        for (i, line) in summary_lines.iter().enumerate() {
            let remaining_count = summary_lines.len() - (i + 1);
            let omit_notice = if remaining_count > 0 {
                format!(
                    "\n... (+{remaining_count} more applied file(s) omitted; total {total_phrase})"
                )
            } else {
                String::new()
            };
            let line_bytes = usize::from(!kept_lines.is_empty()) + line.len();
            if used_bytes + line_bytes + omit_notice.len() > remaining_for_applied {
                break;
            }
            kept_lines.push(line.as_str());
            used_bytes += line_bytes;
        }
        if !kept_lines.is_empty() {
            let omitted = summary_lines.len() - kept_lines.len();
            applied_section = if omitted > 0 {
                format!(
                    "{applied_prefix}{}\n... (+{omitted} more applied file(s) omitted; total {total_phrase})",
                    kept_lines.join("\n")
                )
            } else {
                format!("{applied_prefix}{}", kept_lines.join("\n"))
            };
        } else if !applied_paths.is_empty() {
            let compact_prefix = if dry_run {
                "Applied paths (valid): "
            } else {
                "Applied paths (skip on retry): "
            };
            let mut kept_paths: Vec<&str> = Vec::new();
            let mut path_bytes = compact_prefix.len();
            for (i, &p) in applied_paths.iter().enumerate() {
                let rem = applied_paths.len() - (i + 1);
                let suffix = if rem > 0 {
                    format!(" (+{rem} more)")
                } else {
                    String::new()
                };
                let sep_len = if kept_paths.is_empty() { 0 } else { 2 };
                if path_bytes + sep_len + p.len() + suffix.len() > remaining_for_applied {
                    break;
                }
                kept_paths.push(p);
                path_bytes += sep_len + p.len();
            }
            if !kept_paths.is_empty() {
                let rem = applied_paths.len() - kept_paths.len();
                let suffix = if rem > 0 {
                    format!(" (+{rem} more)")
                } else {
                    String::new()
                };
                applied_section = format!("{compact_prefix}{}{suffix}", kept_paths.join(", "));
            }
        }
    }

    let assembled = join_sections(&failed_section, &applied_section);
    if assembled.len() <= max_bytes {
        assembled
    } else {
        truncate_with_byte_notice(&assembled, max_bytes)
    }
}

fn describe_fatal_exit_code(exit_code: Option<i32>) -> Option<&'static str> {
    match exit_code? {
        137 => Some("exit 137 / SIGKILL - possible OOM"),
        139 => Some("exit 139 / SIGSEGV - segmentation fault"),
        134 => Some("exit 134 / SIGABRT - process aborted"),
        -1_073_741_819 => Some("exit 0xC0000005 / STATUS_ACCESS_VIOLATION"),
        -1_073_741_571 => Some("exit 0xC00000FD / STATUS_STACK_OVERFLOW"),
        -1_073_740_791 => Some("exit 0xC0000409 / STATUS_STACK_BUFFER_OVERRUN"),
        _ => None,
    }
}

pub(super) fn format_exit_failure_label(exit_code: Option<i32>, signal: Option<&str>) -> String {
    if let Some(sig) = signal {
        return match sig {
            "SIGKILL" => "SIGKILL - possible OOM".to_string(),
            "SIGSEGV" => "SIGSEGV - segmentation fault".to_string(),
            "SIGABRT" => "SIGABRT - process aborted".to_string(),
            "SIGTERM" => "SIGTERM".to_string(),
            other => other.to_string(),
        };
    }
    if let Some(fatal) = describe_fatal_exit_code(exit_code) {
        return fatal.to_string();
    }
    match exit_code {
        Some(code) => format!("exit {code}"),
        None => "exit err".to_string(),
    }
}

pub(super) fn truncate_head_tail_with_byte_notice(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes < 80 {
        return truncate_with_byte_notice(text, max_bytes);
    }
    let notice_est = format!("\n... [truncated {} bytes] ...\n", text.len());
    if max_bytes <= notice_est.len() + 20 {
        return truncate_with_byte_notice(text, max_bytes);
    }
    let content_budget = max_bytes - notice_est.len();
    let head_budget = (content_budget * 2) / 3;
    let tail_budget = content_budget - head_budget;
    let head = slice_utf8_bytes(text, head_budget);
    let tail = slice_utf8_bytes_tail(text, tail_budget);
    let omitted = text.len().saturating_sub(head.len() + tail.len());
    let assembled = format!("{head}\n... [truncated {omitted} bytes] ...\n{tail}");
    if assembled.len() <= max_bytes {
        assembled
    } else {
        truncate_with_byte_notice(&assembled, max_bytes)
    }
}
