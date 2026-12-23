use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::utils::error_hydrate::hydrate_error_context;
use crate::utils::output_filter::{
    TruncateMode, compute_water_fill_budgets, fit_sections_to_budget, fit_sections_to_byte_budget,
    format_exit_failure_label, normalize_terminal_output,
};
use crate::utils::telemetry::scrub_secrets;
use crate::utils::utf16::{js_trim, slice_safe_chars, slice_utf8_bytes, utf16_len};

use super::{
    CheckCommandSpec, CheckRunOutcome, CompactFailEntry, CompactPassEntry, NormalizedCommand,
    RenderedCheckOutput,
};

static JSON_OBJECT_KEY_PREFIX: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"^\{\s*"[^"\r\n]*"\s*:"#).ok());
static WS_RUN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[\r\n\t]+").ok());

pub(super) enum DecodedStringCommand {
    Shell,
    Spec(CheckCommandSpec),
    Corrupted(&'static str),
}

pub(super) fn decode_stringified_command_spec(raw: &str) -> DecodedStringCommand {
    let trimmed = js_trim(raw);
    let looks_like_json_key = || {
        JSON_OBJECT_KEY_PREFIX
            .as_ref()
            .is_some_and(|re| re.is_match(trimmed))
    };
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return if looks_like_json_key() {
            DecodedStringCommand::Corrupted("received truncated JSON object text")
        } else {
            DecodedStringCommand::Shell
        };
    }
    let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
        return if looks_like_json_key() {
            DecodedStringCommand::Corrupted("received malformed JSON object text")
        } else {
            DecodedStringCommand::Shell
        };
    };
    let Value::Object(map) = parsed else {
        return DecodedStringCommand::Shell;
    };
    if map
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| !js_trim(c).is_empty())
    {
        DecodedStringCommand::Spec(CheckCommandSpec::from_map(&map))
    } else {
        DecodedStringCommand::Corrupted("received JSON object text without a 'command' string")
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "bounded non-negative ratio calculation matching TS Math.floor"
)]
pub(super) fn floor_ratio(value: usize, factor: f64) -> usize {
    if factor <= 0.0 {
        0
    } else {
        (value as f64 * factor).floor() as usize
    }
}

pub(super) fn truncate_head_tail_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 || text.is_empty() {
        return String::new();
    }
    if utf16_len(text) <= max_chars {
        return text.to_string();
    }
    fit_sections_to_budget(
        &[text.to_string()],
        max_chars,
        "\n\n",
        TruncateMode::HeadTail,
    )
}

pub(super) fn truncate_head_tail_bytes(text: &str, max_bytes: usize) -> String {
    if max_bytes == 0 || text.is_empty() {
        return String::new();
    }
    if text.len() <= max_bytes {
        return text.to_string();
    }
    fit_sections_to_byte_budget(
        &[text.to_string()],
        usize::MAX,
        Some(max_bytes),
        "\n\n",
        TruncateMode::HeadTail,
    )
}

pub(super) fn cap_cmd_display(cmd: &str, max_cmd_chars: usize, max_cmd_bytes: usize) -> String {
    if utf16_len(cmd) <= max_cmd_chars && cmd.len() <= max_cmd_bytes {
        return cmd.to_string();
    }
    let char_cap = max_cmd_chars.saturating_sub(3).max(8);
    let byte_cap = max_cmd_bytes.saturating_sub(3).max(8);
    format!(
        "{}...",
        slice_utf8_bytes(slice_safe_chars(cmd, char_cap), byte_cap)
    )
}

/// The command as it is shown: on one line and without secrets.
pub(super) fn flatten_one_line_cmd(cmd: &str) -> String {
    let replaced = WS_RUN_RE.as_ref().map_or_else(
        || cmd.to_string(),
        |re| re.replace_all(cmd, " ").into_owned(),
    );
    scrub_secrets(js_trim(&replaced)).into_owned()
}

pub(super) fn sanitize_one_line_cmd(cmd: &str) -> String {
    flatten_one_line_cmd(cmd).replace('`', "'")
}

/// Joins a pass header to its body, which starts on its own line when it holds several.
pub(super) fn join_pass_body(header: &str, body: &str) -> String {
    let gap = if body.starts_with('\n') { "" } else { " " };
    format!("{header}:{gap}{body}")
}

pub(super) fn shrink_pass_blocks(
    pass_entries: &[CompactPassEntry],
    pass_pool_chars: usize,
    pass_pool_bytes: usize,
    blocks: &mut [String],
) -> (usize, usize, bool) {
    let no_cmds: Vec<String> = pass_entries
        .iter()
        .map(|p| join_pass_body(&p.compact_header, &p.body))
        .collect();
    let total_no_cmd_chars: usize = no_cmds.iter().map(|s| utf16_len(s)).sum();
    let total_no_cmd_bytes: usize = no_cmds.iter().map(String::len).sum();

    let mut pass_chars = 0usize;
    let mut pass_bytes = 0usize;
    let mut truncated = false;

    if total_no_cmd_chars <= pass_pool_chars && total_no_cmd_bytes <= pass_pool_bytes {
        let cmd_overhead_chars: Vec<usize> = pass_entries
            .iter()
            .zip(&no_cmds)
            .map(|(p, nc)| utf16_len(&p.full_block).saturating_sub(utf16_len(nc)))
            .collect();
        let cmd_overhead_bytes: Vec<usize> = pass_entries
            .iter()
            .zip(&no_cmds)
            .map(|(p, nc)| p.full_block.len().saturating_sub(nc.len()))
            .collect();
        let extra_char_shares =
            compute_water_fill_budgets(&cmd_overhead_chars, pass_pool_chars - total_no_cmd_chars);
        let extra_byte_shares =
            compute_water_fill_budgets(&cmd_overhead_bytes, pass_pool_bytes - total_no_cmd_bytes);
        for (idx, p) in pass_entries.iter().enumerate() {
            let keep_full = cmd_overhead_chars.get(idx).copied().unwrap_or(0)
                <= extra_char_shares.get(idx).copied().unwrap_or(0)
                && cmd_overhead_bytes.get(idx).copied().unwrap_or(0)
                    <= extra_byte_shares.get(idx).copied().unwrap_or(0);
            let chosen = if keep_full {
                p.full_block.clone()
            } else {
                no_cmds.get(idx).cloned().unwrap_or_default()
            };
            if chosen != p.full_block {
                truncated = true;
            }
            pass_chars += utf16_len(&chosen);
            pass_bytes += chosen.len();
            if let Some(slot) = blocks.get_mut(p.index) {
                *slot = chosen;
            }
        }
        return (pass_chars, pass_bytes, truncated);
    }

    let no_cmd_c: Vec<usize> = no_cmds.iter().map(|s| utf16_len(s)).collect();
    let no_cmd_b: Vec<usize> = no_cmds.iter().map(String::len).collect();
    let pass_char_shares = compute_water_fill_budgets(&no_cmd_c, pass_pool_chars);
    let pass_byte_shares = compute_water_fill_budgets(&no_cmd_b, pass_pool_bytes);

    for (idx, p) in pass_entries.iter().enumerate() {
        let no_cmd = no_cmds.get(idx).map_or("", String::as_str);
        let share_chars = pass_char_shares.get(idx).copied().unwrap_or(0);
        let share_bytes = pass_byte_shares.get(idx).copied().unwrap_or(0);
        let shrunk = if utf16_len(no_cmd) <= share_chars && no_cmd.len() <= share_bytes {
            no_cmd.to_string()
        } else {
            let hdr_chars = utf16_len(&p.compact_header);
            let hdr_bytes = p.compact_header.len();
            if share_chars >= hdr_chars + 10 && share_bytes >= hdr_bytes + 10 {
                let body_chars_avail = share_chars - hdr_chars - 2;
                let body_bytes_avail = share_bytes - hdr_bytes - 2;
                if let Some(ref tag) = p.signal_tag
                    && p.body.ends_with(&format!(" {tag}"))
                    && body_chars_avail >= utf16_len(tag) + 12
                    && body_bytes_avail >= tag.len() + 12
                {
                    let suffix_len = tag.len() + 1;
                    let base_body = p
                        .body
                        .get(..p.body.len().saturating_sub(suffix_len))
                        .unwrap_or("");
                    let base_chars_avail = body_chars_avail - (utf16_len(tag) + 1);
                    let base_bytes_avail = body_bytes_avail - suffix_len;
                    let trimmed_base = slice_utf8_bytes(
                        slice_safe_chars(base_body, base_chars_avail.saturating_sub(3)),
                        base_bytes_avail.saturating_sub(3),
                    );
                    if trimmed_base.is_empty() {
                        format!("{}: {tag}", p.compact_header)
                    } else {
                        join_pass_body(&p.compact_header, &format!("{trimmed_base}... {tag}"))
                    }
                } else {
                    let trimmed_body = slice_utf8_bytes(
                        slice_safe_chars(&p.body, body_chars_avail.saturating_sub(3)),
                        body_bytes_avail.saturating_sub(3),
                    );
                    if trimmed_body.is_empty() {
                        p.compact_header.clone()
                    } else {
                        join_pass_body(&p.compact_header, &format!("{trimmed_body}..."))
                    }
                }
            } else if hdr_chars <= share_chars && hdr_bytes <= share_bytes {
                p.compact_header.clone()
            } else {
                slice_utf8_bytes(
                    slice_safe_chars(&p.compact_header, share_chars),
                    share_bytes,
                )
                .to_string()
            }
        };
        if shrunk != p.full_block {
            truncated = true;
        }
        pass_chars += utf16_len(&shrunk);
        pass_bytes += shrunk.len();
        if let Some(slot) = blocks.get_mut(p.index) {
            *slot = shrunk;
        }
    }
    (pass_chars, pass_bytes, truncated)
}

pub(super) fn format_not_run_block(
    spec: &NormalizedCommand,
    avail_chars: usize,
    failed_count: usize,
    not_run_count: usize,
) -> String {
    let base_header = format!("## [NOT RUN] {}", spec.name);
    let not_run_budget_total = if failed_count > 0 {
        avail_chars.min(floor_ratio(avail_chars, 0.35))
    } else {
        avail_chars
    };
    let per_not_run_share = not_run_budget_total / not_run_count.max(1);
    let base_hdr_chars = utf16_len(&base_header);
    if per_not_run_share < base_hdr_chars + 19 {
        return if base_hdr_chars <= per_not_run_share || per_not_run_share < 16 {
            base_header
        } else {
            format!(
                "{}...",
                slice_safe_chars(&base_header, per_not_run_share.saturating_sub(3))
            )
        };
    }
    let cmd_room = per_not_run_share - base_hdr_chars - 3;
    let per_not_run_cap = 180.min(cmd_room);
    let short_cmd = cap_cmd_display(
        &flatten_one_line_cmd(&spec.command),
        per_not_run_cap,
        per_not_run_cap,
    );
    format!("{base_header}\n$ {short_cmd}")
}

pub(super) fn format_cmd_header_prefix(
    header_line: &str,
    cmd: &str,
    block_char_share: usize,
    block_byte_share: usize,
) -> String {
    let single_line_cmd = flatten_one_line_cmd(cmd);
    let full_prefix = format!("{header_line}\n$ {single_line_cmd}\n");
    let hdr_chars = utf16_len(header_line);
    let hdr_bytes = header_line.len();
    let max_prefix_chars =
        (hdr_chars + 280).min((hdr_chars + 24).max(floor_ratio(block_char_share, 0.35)));
    let max_prefix_bytes =
        (hdr_bytes + 280).min((hdr_bytes + 24).max(floor_ratio(block_byte_share, 0.35)));
    if utf16_len(&full_prefix) <= max_prefix_chars && full_prefix.len() <= max_prefix_bytes {
        return full_prefix;
    }
    if block_char_share < hdr_chars + 49 || block_byte_share < hdr_bytes + 49 {
        return format!("{header_line}\n");
    }
    let max_cmd_chars = max_prefix_chars.saturating_sub(hdr_chars + 4).max(20);
    let max_cmd_bytes = max_prefix_bytes.saturating_sub(hdr_bytes + 4).max(20);
    let display_cmd = cap_cmd_display(&single_line_cmd, max_cmd_chars, max_cmd_bytes);
    format!("{header_line}\n$ {display_cmd}\n")
}

pub(super) fn build_run_checks_spill_content(
    summary_header: &str,
    outcomes: &[CheckRunOutcome],
) -> String {
    let mut sections: Vec<String> = vec![summary_header.to_string()];
    for o in outcomes {
        if o.skipped_by_fail_fast {
            sections.push(format!(
                "- [SKIPPED] {} (`{}`): skipped (failFast)",
                o.spec.name, o.spec.command
            ));
            continue;
        }
        if o.cancelled_by_fail_fast
            && let Some(ref res) = o.result
        {
            sections.push(format!(
                "- [CANCELLED {}ms] {} (`{}`): cancelled (failFast)",
                res.duration_ms, o.spec.name, o.spec.command
            ));
            continue;
        }
        let Some(ref res) = o.result else {
            sections.push(format!(
                "## [NOT RUN] {}\n$ {}",
                o.spec.name, o.spec.command
            ));
            continue;
        };
        let badge = if res.error.is_some() {
            "ERROR".to_string()
        } else if res.timed_out {
            "TIMEOUT".to_string()
        } else if o.passed {
            "PASS".to_string()
        } else {
            format!(
                "FAIL ({})",
                format_exit_failure_label(res.exit_code.map(i64::from), res.signal.as_deref())
            )
        };
        let header_line = format!(
            "## [{badge} {}ms] {}\n$ {}",
            res.duration_ms, o.spec.name, o.spec.command
        );
        if let Some(ref err) = res.error {
            sections.push(format!("{header_line}\nspawn error: {err}"));
            continue;
        }
        let out = normalize_terminal_output(&res.stdout);
        let err = normalize_terminal_output(&res.stderr);
        let combined = match (out.is_empty(), err.is_empty()) {
            (true, true) => String::new(),
            (false, true) => out,
            (true, false) => err,
            (false, false) => format!("{out}\n{err}"),
        };
        let body = if res.timed_out {
            if combined.is_empty() {
                "TIMED OUT (no output)".to_string()
            } else {
                format!("TIMED OUT\n{combined}")
            }
        } else if combined.is_empty() {
            "(no output)".to_string()
        } else {
            combined
        };
        sections.push(format!("{header_line}\n{body}"));
    }
    format!("{}\n", sections.join("\n\n"))
}

pub(super) async fn apply_error_hydration(
    rendered: RenderedCheckOutput,
    compact_fail_prepared: &[CompactFailEntry],
    summary_header: &str,
    separator: &str,
) -> String {
    let Some(state) = rendered.hydrate_state else {
        return rendered.text;
    };
    let remaining_chars = state
        .target_max_chars
        .saturating_sub(utf16_len(&rendered.text));
    let remaining_bytes = state.target_max_bytes.saturating_sub(rendered.text.len());
    if remaining_chars < 140 || remaining_bytes < 140 {
        return rendered.text;
    }
    let total_fr = state.fail_rendered.len();
    let fail_items: Vec<(usize, usize, PathBuf, String)> = state
        .fail_rendered
        .into_iter()
        .enumerate()
        .filter_map(|(k, (fail_idx, body))| {
            let entry = compact_fail_prepared.get(fail_idx)?;
            Some((k, entry.index, entry.spec.cwd.clone(), body))
        })
        .collect();
    if fail_items.is_empty() {
        return rendered.text;
    }
    let mut blocks_copy = state.blocks;
    let target_max_chars = state.target_max_chars;
    let target_max_bytes = state.target_max_bytes;
    let header = summary_header.to_owned();
    let sep = separator.to_owned();

    let hydrated_text = tokio::task::spawn_blocking(move || {
        let mut rem_chars = remaining_chars;
        let mut rem_bytes = remaining_bytes;
        let mut any_hydrated = false;
        for (k, entry_index, cwd, body) in fail_items {
            if rem_chars < 140 || rem_bytes < 140 {
                break;
            }
            let remaining_fails = total_fr - k;
            let char_cap = if remaining_fails > 1 {
                (rem_chars - 1).min(360.max((rem_chars - 1) / remaining_fails))
            } else {
                rem_chars - 1
            };
            let byte_cap = if remaining_fails > 1 {
                (rem_bytes - 1).min(360.max((rem_bytes - 1) / remaining_fails))
            } else {
                rem_bytes - 1
            };
            let Some(hydrated) =
                hydrate_error_context(&body, &cwd, char_cap, Some(byte_cap), None, None)
            else {
                continue;
            };
            let add_chars = 1 + utf16_len(&hydrated);
            let add_bytes = 1 + hydrated.len();
            if add_chars <= rem_chars && add_bytes <= rem_bytes {
                if let Some(slot) = blocks_copy.get_mut(entry_index) {
                    slot.push('\n');
                    slot.push_str(&hydrated);
                }
                rem_chars -= add_chars;
                rem_bytes -= add_bytes;
                any_hydrated = true;
            }
        }
        if !any_hydrated {
            return None;
        }
        let joined = blocks_copy
            .into_iter()
            .filter(|b| !b.is_empty())
            .collect::<Vec<_>>()
            .join(&sep);
        let candidate = format!("{header}{sep}{joined}");
        if utf16_len(&candidate) <= target_max_chars && candidate.len() <= target_max_bytes {
            Some(candidate)
        } else {
            None
        }
    })
    .await
    .ok()
    .flatten();

    hydrated_text.unwrap_or(rendered.text)
}
