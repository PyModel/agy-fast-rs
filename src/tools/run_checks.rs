//! Port of `src/tools/run-checks.ts`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Map, Value};
use tokio::task::JoinSet;

use crate::protocol::mcp::McpToolResult;
use crate::utils::arg_validation::{
    CorruptedItem, EXAMPLE_RUN_CHECKS, ParsedArrayResult, format_corrupted_array_error,
    is_plain_object, parse_maybe_json_array, with_validation_example,
};
use crate::utils::error_hydrate::hydrate_error_context;
use crate::utils::exec_utils::{
    ExecOptions, ExecResult, MCP_CALL_BUDGET_SEC, build_non_interactive_check_env,
    run_shell_command_async,
};
use crate::utils::fs_utils::resolve_path;
use crate::utils::output_filter::{
    DEFAULT_INLINE_MAX_BYTES, FormatCompactCommandOutputParams, PreparedCompactCommandOutput,
    TruncateMode, compute_water_fill_budgets, fit_sections_to_budget, fit_sections_to_byte_budget,
    format_exit_failure_label, normalize_terminal_output, prepare_compact_command_output,
    render_prepared_compact_command_output, truncate_with_byte_notice, truncate_with_notice,
};
use crate::utils::spill::{ReserveSpillOptions, SpillToolName, reserve_spill};
use crate::utils::utf16::{js_trim, slice_safe_chars, slice_utf8_bytes, utf16_len};

use super::batch_search::clamp_usize_opt;

const MAX_CMD_ECHO_CHARS: usize = 276;
const MAX_CMD_ECHO_BYTES: usize = 276;

static JSON_OBJECT_KEY_PREFIX: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"^\{\s*"[^"\r\n]*"\s*:"#).ok());
static WS_RUN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[\r\n\t]+").ok());

#[derive(Debug, Clone)]
struct CheckCommandSpec {
    name: Option<String>,
    command: Option<String>,
    cwd: Option<Value>,
    timeout_sec: Option<Value>,
}

impl CheckCommandSpec {
    fn from_map(map: &Map<String, Value>) -> Self {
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
struct NormalizedCommand {
    index: usize,
    name: String,
    command: String,
    cwd: PathBuf,
    timeout_ms: u64,
}

#[derive(Debug, Clone)]
struct CheckRunOutcome {
    spec: NormalizedCommand,
    result: Option<ExecResult>,
    passed: bool,
    skipped_by_fail_fast: bool,
    cancelled_by_fail_fast: bool,
}

enum DecodedStringCommand {
    Shell,
    Spec(CheckCommandSpec),
    Corrupted(&'static str),
}

fn decode_stringified_command_spec(raw: &str) -> DecodedStringCommand {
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
fn floor_ratio(value: usize, factor: f64) -> usize {
    if factor <= 0.0 {
        0
    } else {
        (value as f64 * factor).floor() as usize
    }
}

fn truncate_head_tail_chars(text: &str, max_chars: usize) -> String {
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

fn truncate_head_tail_bytes(text: &str, max_bytes: usize) -> String {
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

fn cap_cmd_display(cmd: &str, max_cmd_chars: usize, max_cmd_bytes: usize) -> String {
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

fn flatten_one_line_cmd(cmd: &str) -> String {
    let replaced = WS_RUN_RE.as_ref().map_or_else(
        || cmd.to_string(),
        |re| re.replace_all(cmd, " ").into_owned(),
    );
    js_trim(&replaced).to_string()
}

fn sanitize_one_line_cmd(cmd: &str) -> String {
    flatten_one_line_cmd(cmd).replace('`', "'")
}

struct CompactPassEntry {
    index: usize,
    compact_header: String,
    body: String,
    signal_tag: Option<String>,
    full_block: String,
    truncated: bool,
}

fn shrink_pass_blocks(
    pass_entries: &[CompactPassEntry],
    pass_pool_chars: usize,
    pass_pool_bytes: usize,
    blocks: &mut [String],
) -> (usize, usize, bool) {
    let no_cmds: Vec<String> = pass_entries
        .iter()
        .map(|p| format!("{}: {}", p.compact_header, p.body))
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
                        format!("{}: {trimmed_base}... {tag}", p.compact_header)
                    }
                } else {
                    let trimmed_body = slice_utf8_bytes(
                        slice_safe_chars(&p.body, body_chars_avail.saturating_sub(3)),
                        body_bytes_avail.saturating_sub(3),
                    );
                    if trimmed_body.is_empty() {
                        p.compact_header.clone()
                    } else {
                        format!("{}: {trimmed_body}...", p.compact_header)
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

struct FailFastState {
    aborted: Arc<AtomicBool>,
}

impl FailFastState {
    fn new() -> Self {
        Self {
            aborted: Arc::new(AtomicBool::new(false)),
        }
    }

    fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.aborted)
    }

    fn trigger(&self) {
        self.aborted.store(true, Ordering::Release);
    }
}

#[derive(Clone)]
enum FullPreparedEntry {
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

struct CompactFailEntry {
    index: usize,
    spec: NormalizedCommand,
    echo_cmd: String,
    badge_line: String,
    header: String,
    prepared: PreparedCompactCommandOutput,
    pass1_body: String,
    pass1_block: String,
    pass1_truncated: bool,
}

struct HydrateState {
    blocks: Vec<String>,
    fail_rendered: Vec<(usize, String)>,
    target_max_chars: usize,
    target_max_bytes: usize,
}

struct RenderedCheckOutput {
    text: String,
    truncated: bool,
    body_budget: usize,
    body_byte_budget: usize,
    hydrate_state: Option<HydrateState>,
}

fn format_not_run_block(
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

fn format_cmd_header_prefix(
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

fn build_run_checks_spill_content(summary_header: &str, outcomes: &[CheckRunOutcome]) -> String {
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

async fn apply_error_hydration(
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

/// Runs 1–12 shell check commands concurrently with tiered compact/full budgeting and spill.
pub async fn run_checks(args: &Map<String, Value>, default_cwd: &Path) -> McpToolResult {
    let raw_cmds_val = args.get("commands");
    let raw_commands = match parse_maybe_json_array(raw_cmds_val) {
        ParsedArrayResult::Ok(arr) => arr,
        ParsedArrayResult::CorruptedLiteral { value, .. } => {
            let synthetic = match value {
                None => Value::Null,
                Some(b) => Value::Bool(b),
            };
            return McpToolResult {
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
            };
        }
        ParsedArrayResult::WrongType { .. }
            if matches!(raw_cmds_val, Some(Value::Bool(_) | Value::Null)) =>
        {
            return McpToolResult {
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
            };
        }
        _ => {
            return McpToolResult {
                text: with_validation_example(
                    "Error: 'commands' must be a non-empty array of check commands.",
                    EXAMPLE_RUN_CHECKS,
                ),
                is_error: true,
            };
        }
    };

    if raw_commands.is_empty() {
        return McpToolResult {
            text: with_validation_example(
                "Error: 'commands' must be a non-empty array of check commands.",
                EXAMPLE_RUN_CHECKS,
            ),
            is_error: true,
        };
    }
    if raw_commands.len() > 12 {
        return McpToolResult {
            text: "Error: 'commands' supports at most 12 commands per call.".to_string(),
            is_error: true,
        };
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
        return McpToolResult {
            text: format_corrupted_array_error(
                "Validation failed",
                "run_checks",
                &items,
                "immediately fall back to a single compound run_command call.",
            ),
            is_error: true,
        };
    }

    let cwd_str = args
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let base_cwd = match cwd_str {
        Some(c) => resolve_path(c, Some(default_cwd)),
        None => resolve_path(&default_cwd.to_string_lossy(), None),
    };
    match tokio::fs::metadata(&base_cwd).await {
        Ok(st) if st.is_dir() => {}
        Ok(_) => {
            return McpToolResult {
                text: format!("Error: cwd is not a directory: {}", base_cwd.display()),
                is_error: true,
            };
        }
        Err(_) => {
            return McpToolResult {
                text: format!("Error: cwd does not exist: {}", base_cwd.display()),
                is_error: true,
            };
        }
    }

    let fail_fast = match args.get("failFast") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return McpToolResult {
                text: "Error: 'failFast' must be a boolean.".to_string(),
                is_error: true,
            };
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
            return McpToolResult {
                text: with_validation_example(
                    &format!("Error: 'outputMode' must be \"compact\" or \"full\" (got {repr})."),
                    EXAMPLE_RUN_CHECKS,
                ),
                is_error: true,
            };
        }
    };

    let max_budget_sec_usize = usize::try_from(MCP_CALL_BUDGET_SEC).unwrap_or(150);
    let concurrency = clamp_usize_opt(args.get("concurrency"), 1, 8, 4);
    let default_timeout_sec = clamp_usize_opt(args.get("timeoutSec"), 1, max_budget_sec_usize, 60);
    let max_chars = clamp_usize_opt(args.get("maxChars"), 500, DEFAULT_INLINE_MAX_BYTES, 8_000);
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
            return McpToolResult {
                text: with_validation_example(
                    &format!("Error: commands[{i}] must contain a non-empty 'command' string."),
                    EXAMPLE_RUN_CHECKS,
                ),
                is_error: true,
            };
        };

        let trimmed_spec_cwd = match spec.cwd.as_ref() {
            None | Some(Value::Null) => "",
            Some(Value::String(s)) => js_trim(s),
            Some(_) => {
                return McpToolResult {
                    text: format!("Error: commands[{i}].cwd must be a string path."),
                    is_error: true,
                };
            }
        };
        let cmd_cwd = if trimmed_spec_cwd.is_empty() {
            base_cwd.clone()
        } else {
            let resolved = resolve_path(trimmed_spec_cwd, Some(&base_cwd));
            match tokio::fs::metadata(&resolved).await {
                Ok(st) if st.is_dir() => resolved,
                Ok(_) => {
                    return McpToolResult {
                        text: format!(
                            "Error: commands[{i}].cwd is not a directory: {}",
                            resolved.display()
                        ),
                        is_error: true,
                    };
                }
                Err(_) => {
                    return McpToolResult {
                        text: format!(
                            "Error: commands[{i}].cwd does not exist: {}",
                            resolved.display()
                        ),
                        is_error: true,
                    };
                }
            }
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
            .map_or_else(|| format!("check-{}", i + 1), str::to_string);
        normalized.push(NormalizedCommand {
            index: i,
            name,
            command: js_trim(cmd_raw).to_string(),
            cwd: cmd_cwd,
            timeout_ms: u64::try_from(cmd_timeout_sec).unwrap_or(MCP_CALL_BUDGET_SEC) * 1000,
        });
    }

    let safe_budget_ms = MCP_CALL_BUDGET_SEC.saturating_mul(1000).max(100);
    let wall_start = Instant::now();
    let deadline = wall_start + Duration::from_millis(safe_budget_ms);
    let ff_state = fail_fast.then(|| Arc::new(FailFastState::new()));
    let check_env: Arc<HashMap<String, String>> = Arc::new(build_non_interactive_check_env(None));
    let specs_arc = Arc::new(normalized);
    let next_idx = Arc::new(AtomicUsize::new(0));
    let total_cmds = specs_arc.len();
    let worker_count = concurrency.min(total_cmds);

    let mut join_set = JoinSet::new();
    for _ in 0..worker_count {
        let specs = Arc::clone(&specs_arc);
        let cursor = Arc::clone(&next_idx);
        let env_arc = Arc::clone(&check_env);
        let ff = ff_state.clone();
        join_set.spawn(async move {
            let mut local = Vec::new();
            loop {
                let idx = cursor.fetch_add(1, Ordering::AcqRel);
                let Some(spec) = specs.get(idx).cloned() else {
                    break;
                };
                if ff.as_ref().is_some_and(|s| s.is_aborted()) {
                    local.push(CheckRunOutcome {
                        spec,
                        result: None,
                        passed: false,
                        skipped_by_fail_fast: true,
                        cancelled_by_fail_fast: false,
                    });
                    continue;
                }
                let now = Instant::now();
                let remaining_ms = if now >= deadline {
                    0
                } else {
                    u64::try_from(deadline.duration_since(now).as_millis()).unwrap_or(u64::MAX)
                };
                if remaining_ms < 100 {
                    local.push(CheckRunOutcome {
                        spec,
                        result: None,
                        passed: false,
                        skipped_by_fail_fast: false,
                        cancelled_by_fail_fast: false,
                    });
                    continue;
                }
                let opts = ExecOptions {
                    cwd: Some(spec.cwd.clone()),
                    timeout_ms: Some(spec.timeout_ms.min(remaining_ms)),
                    max_output_bytes: None,
                    env: Some((*env_arc).clone()),
                    cancel: ff.as_deref().map(FailFastState::cancel_flag),
                };
                let exec_res = run_shell_command_async(&spec.command, &opts).await;

                if exec_res.aborted {
                    local.push(CheckRunOutcome {
                        spec,
                        result: Some(exec_res),
                        passed: false,
                        skipped_by_fail_fast: false,
                        cancelled_by_fail_fast: true,
                    });
                    continue;
                }
                let passed = exec_res.error.is_none()
                    && !exec_res.timed_out
                    && exec_res.exit_code == Some(0);
                if !passed && let Some(ref ff_s) = ff {
                    ff_s.trigger();
                }
                local.push(CheckRunOutcome {
                    spec,
                    result: Some(exec_res),
                    passed,
                    skipped_by_fail_fast: false,
                    cancelled_by_fail_fast: false,
                });
            }
            local
        });
    }

    let mut outcomes_opt: Vec<Option<CheckRunOutcome>> = (0..total_cmds).map(|_| None).collect();
    let mut worker_errors: Vec<String> = Vec::new();
    while let Some(res) = join_set.join_next().await {
        match res {
            Ok(batch) => {
                for item in batch {
                    let i = item.spec.index;
                    if let Some(slot) = outcomes_opt.get_mut(i) {
                        *slot = Some(item);
                    }
                }
            }
            Err(join_err) => {
                worker_errors.push(format!("check worker task failed: {join_err}"));
            }
        }
    }
    let fallback_err = if worker_errors.is_empty() {
        "check worker task exited without producing an outcome".to_string()
    } else {
        worker_errors.join("; ")
    };
    let outcomes: Vec<CheckRunOutcome> = outcomes_opt
        .into_iter()
        .enumerate()
        .filter_map(|(idx, slot)| {
            if let Some(outcome) = slot {
                return Some(outcome);
            }
            let spec = specs_arc.get(idx)?.clone();
            Some(CheckRunOutcome {
                spec,
                result: Some(ExecResult {
                    error: Some(fallback_err.clone()),
                    ..ExecResult::default()
                }),
                passed: false,
                skipped_by_fail_fast: false,
                cancelled_by_fail_fast: false,
            })
        })
        .collect();
    let wall_ms = u64::try_from(wall_start.elapsed().as_millis()).unwrap_or(0);

    let passed_count = outcomes.iter().filter(|o| o.passed).count();
    let skipped_count = outcomes.iter().filter(|o| o.skipped_by_fail_fast).count();
    let cancelled_count = outcomes.iter().filter(|o| o.cancelled_by_fail_fast).count();
    let not_run_count = outcomes
        .iter()
        .filter(|o| o.result.is_none() && !o.skipped_by_fail_fast)
        .count();
    let failed_count = outcomes
        .len()
        .saturating_sub(passed_count + skipped_count + cancelled_count + not_run_count);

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
    let separator = "\n\n";
    let full_mode_tip = "\nTip: omit outputMode (defaults to \"compact\") for pass/fail checks to preserve failure logs.";
    let full_mode_tip_chars = utf16_len(full_mode_tip);
    let full_mode_tip_bytes = full_mode_tip.len();

    let raw_total_output_bytes: usize = outcomes
        .iter()
        .map(|o| {
            o.result
                .as_ref()
                .map_or(0, |r| r.stdout.len() + r.stderr.len())
        })
        .sum();
    let all_passed_cleanly = !outcomes.is_empty()
        && outcomes
            .iter()
            .all(|o| o.passed && !o.skipped_by_fail_fast && !o.cancelled_by_fail_fast);

    let full_prepared: Option<Vec<FullPreparedEntry>> = is_full_mode.then(|| {
        outcomes
            .iter()
            .map(|o| {
                if o.skipped_by_fail_fast {
                    let header_line = format!("- [SKIPPED] {}", o.spec.name);
                    let safe_cmd =
                        cap_cmd_display(&sanitize_one_line_cmd(&o.spec.command), 120, 120);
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
                    let header_line =
                        format!("- [CANCELLED {}ms] {}", res.duration_ms, o.spec.name);
                    let safe_cmd =
                        cap_cmd_display(&sanitize_one_line_cmd(&o.spec.command), 120, 120);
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
                let badge = if res.error.is_some() {
                    "ERROR".to_string()
                } else if res.timed_out {
                    "TIMEOUT".to_string()
                } else if o.passed {
                    "PASS".to_string()
                } else {
                    format!(
                        "FAIL ({})",
                        format_exit_failure_label(
                            res.exit_code.map(i64::from),
                            res.signal.as_deref()
                        )
                    )
                };
                let header_line = format!("## [{badge}] {} ({}ms)", o.spec.name, res.duration_ms);
                let echo_cmd = cap_cmd_display(
                    &flatten_one_line_cmd(&o.spec.command),
                    MAX_CMD_ECHO_CHARS,
                    MAX_CMD_ECHO_BYTES,
                );
                let full_prefix = format!("{header_line}\n$ {echo_cmd}\n");
                let out = normalize_terminal_output(&res.stdout);
                let err = normalize_terminal_output(&res.stderr);
                let combined = match (out.is_empty(), err.is_empty()) {
                    (true, true) => String::new(),
                    (false, true) => out,
                    (true, false) => err,
                    (false, false) => format!("{out}\n{err}"),
                };
                let raw_body = if let Some(ref e) = res.error {
                    format!("spawn error: {e}")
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
    });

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

    let mut compact_pass_prepared: Vec<CompactPassEntry> = Vec::new();
    let mut compact_fail_prepared: Vec<CompactFailEntry> = Vec::new();
    if !is_full_mode {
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
            if o.passed {
                let prepared_pass =
                    prepare_compact_command_output(&FormatCompactCommandOutputParams {
                        stdout: res.stdout.clone(),
                        stderr: res.stderr.clone(),
                        exit_code: res.exit_code.map(i64::from),
                        signal: res.signal.clone(),
                        timed_out: res.timed_out,
                        error: res.error.clone(),
                        max_chars: 300,
                    });
                let meta = render_prepared_compact_command_output(&prepared_pass, 300);
                let compact_header = format!("- [PASS {}ms] {}", res.duration_ms, o.spec.name);
                let safe_cmd = cap_cmd_display(&sanitize_one_line_cmd(&o.spec.command), 120, 120);
                let full_block = format!("{compact_header} (`{safe_cmd}`): {}", meta.text);
                let signal_tag = prepared_pass.pass_signals.as_ref().and_then(|sig| {
                    let bracketed = format!("[{sig}]");
                    meta.text.ends_with(&bracketed).then_some(bracketed)
                });
                compact_pass_prepared.push(CompactPassEntry {
                    index: i,
                    compact_header,
                    body: meta.text,
                    signal_tag,
                    full_block,
                    truncated: meta.truncated,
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
                stdout: res.stdout.clone(),
                stderr: res.stderr.clone(),
                exit_code: res.exit_code.map(i64::from),
                signal: res.signal.clone(),
                timed_out: res.timed_out,
                error: res.error.clone(),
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
    }

    let summary_hdr_chars = utf16_len(&summary_header);
    let summary_hdr_bytes = summary_header.len();
    let total_sep_chars = separator.len() * outcomes.len().saturating_sub(1);
    let total_sep_bytes = total_sep_chars;

    let render_output = |target_max_chars: usize, target_max_bytes: usize| -> RenderedCheckOutput {
        let body_budget = target_max_chars.saturating_sub(summary_hdr_chars + separator.len());
        let body_byte_budget = target_max_bytes.saturating_sub(summary_hdr_bytes + separator.len());
        let avail_chars = body_budget.saturating_sub(total_sep_chars);
        let avail_bytes = body_byte_budget.saturating_sub(total_sep_bytes);

        let mut truncated = false;
        let mut full_mode_truncated = false;
        let mut blocks: Vec<String> = vec![String::new(); outcomes.len()];
        let mut fail_rendered: Vec<(usize, String)> = Vec::new();

        if let Some(ref fp_entries) = full_prepared {
            enum RawEntry {
                NotRun {
                    block: String,
                    char_size: usize,
                    byte_size: usize,
                },
                Stop {
                    header_line: String,
                    full_block: String,
                    char_size: usize,
                    byte_size: usize,
                },
                Done {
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

            let initial_raw: Vec<RawEntry> = fp_entries
                .iter()
                .map(|entry| match entry {
                    FullPreparedEntry::NotRun { spec } => {
                        let block =
                            format_not_run_block(spec, avail_chars, failed_count, not_run_count);
                        RawEntry::NotRun {
                            char_size: utf16_len(&block),
                            byte_size: block.len(),
                            block,
                        }
                    }
                    FullPreparedEntry::FailFastStop {
                        header_line,
                        full_block,
                        char_size,
                        byte_size,
                        ..
                    } => RawEntry::Stop {
                        header_line: header_line.clone(),
                        full_block: full_block.clone(),
                        char_size: *char_size,
                        byte_size: *byte_size,
                    },
                    FullPreparedEntry::Completed {
                        passed,
                        is_collapsed_pass,
                        echo_cmd,
                        header_line,
                        raw_body,
                        full_block,
                        char_size,
                        byte_size,
                    } => RawEntry::Done {
                        passed: *passed,
                        is_collapsed_pass: *is_collapsed_pass,
                        echo_cmd: echo_cmd.clone(),
                        header_line: header_line.clone(),
                        raw_body: raw_body.clone(),
                        full_block: full_block.clone(),
                        char_size: *char_size,
                        byte_size: *byte_size,
                    },
                })
                .collect();

            let entry_sizes = |e: &RawEntry| -> (usize, usize) {
                match e {
                    RawEntry::NotRun {
                        char_size,
                        byte_size,
                        ..
                    }
                    | RawEntry::Stop {
                        char_size,
                        byte_size,
                        ..
                    }
                    | RawEntry::Done {
                        char_size,
                        byte_size,
                        ..
                    } => (*char_size, *byte_size),
                }
            };
            let initial_raw_chars: usize = initial_raw.iter().map(|e| entry_sizes(e).0).sum();
            let initial_raw_bytes: usize = initial_raw.iter().map(|e| entry_sizes(e).1).sum();
            let overflow_chars = initial_raw_chars > avail_chars;
            let overflow_bytes = initial_raw_bytes > avail_bytes;
            let needs_collapse = overflow_chars || overflow_bytes;
            let failures: Vec<bool> = initial_raw
                .iter()
                .map(|e| matches!(e, RawEntry::Done { passed: false, .. }))
                .collect();
            let has_full_failure = failures.iter().any(|&f| f);

            let raw_entries: Vec<RawEntry> = if needs_collapse {
                initial_raw
                    .into_iter()
                    .enumerate()
                    .map(|(idx, e)| match e {
                        RawEntry::Stop {
                            header_line,
                            full_block,
                            ..
                        } => {
                            let raw_body = match fp_entries.get(idx) {
                                Some(FullPreparedEntry::FailFastStop { raw_body, .. }) => {
                                    raw_body.as_str()
                                }
                                _ => "",
                            };
                            let compact_line = format!("{header_line}: {raw_body}");
                            if compact_line != full_block {
                                truncated = true;
                            }
                            RawEntry::Stop {
                                char_size: utf16_len(&compact_line),
                                byte_size: compact_line.len(),
                                header_line,
                                full_block: compact_line,
                            }
                        }
                        RawEntry::Done {
                            passed: true,
                            echo_cmd,
                            header_line,
                            raw_body,
                            full_block,
                            char_size,
                            byte_size,
                            is_collapsed_pass,
                        } if has_full_failure => {
                            let has_output = raw_body != "(no output)";
                            let compact_body = if has_output {
                                format!("passed ({} B output collapsed)", raw_body.len())
                            } else {
                                "passed (no output)".to_string()
                            };
                            let compact_pass = format!("{header_line}: {compact_body}");
                            let cp_chars = utf16_len(&compact_pass);
                            let cp_bytes = compact_pass.len();
                            if cp_chars < char_size
                                || (overflow_bytes && !overflow_chars && cp_bytes < byte_size)
                            {
                                truncated = true;
                                if has_output {
                                    full_mode_truncated = true;
                                }
                                RawEntry::Done {
                                    passed: true,
                                    is_collapsed_pass: true,
                                    echo_cmd,
                                    header_line,
                                    raw_body: compact_body,
                                    full_block: compact_pass,
                                    char_size: cp_chars,
                                    byte_size: cp_bytes,
                                }
                            } else {
                                RawEntry::Done {
                                    passed: true,
                                    is_collapsed_pass,
                                    echo_cmd,
                                    header_line,
                                    raw_body,
                                    full_block,
                                    char_size,
                                    byte_size,
                                }
                            }
                        }
                        other => other,
                    })
                    .collect()
            } else {
                initial_raw
            };

            let total_raw_chars: usize = raw_entries.iter().map(|e| entry_sizes(e).0).sum();
            let total_raw_bytes: usize = raw_entries.iter().map(|e| entry_sizes(e).1).sum();
            let will_truncate_full = full_mode_truncated
                || total_raw_chars > avail_chars
                || total_raw_bytes > avail_bytes;
            let can_reserve_full_tip = will_truncate_full
                && has_passing_output_in_full_mode
                && body_budget >= 400 + full_mode_tip_chars
                && body_byte_budget >= 400 + full_mode_tip_bytes;
            let reserve_tip_chars = if can_reserve_full_tip {
                full_mode_tip_chars
            } else {
                0
            };
            let reserve_tip_bytes = if can_reserve_full_tip {
                full_mode_tip_bytes
            } else {
                0
            };

            let allocate_full_budget = |sizes: &[usize], budget: usize| -> Vec<usize> {
                if !has_full_failure || !needs_collapse {
                    return compute_water_fill_budgets(sizes, budget);
                }
                let demand: usize = sizes
                    .iter()
                    .enumerate()
                    .filter(|&(i, _)| failures.get(i).copied().unwrap_or(false))
                    .map(|(_, &s)| s)
                    .sum();
                let reserve = demand.min(floor_ratio(budget, 0.6));
                let other_sizes: Vec<usize> = sizes
                    .iter()
                    .enumerate()
                    .map(|(i, &s)| {
                        if failures.get(i).copied().unwrap_or(false) {
                            0
                        } else {
                            s
                        }
                    })
                    .collect();
                let other_caps =
                    compute_water_fill_budgets(&other_sizes, budget.saturating_sub(reserve));
                let capped: Vec<usize> = sizes
                    .iter()
                    .enumerate()
                    .map(|(i, &s)| {
                        if failures.get(i).copied().unwrap_or(false) {
                            s
                        } else {
                            other_caps.get(i).copied().unwrap_or(0)
                        }
                    })
                    .collect();
                compute_water_fill_budgets(&capped, budget)
            };

            let sizes_c: Vec<usize> = raw_entries.iter().map(|e| entry_sizes(e).0).collect();
            let sizes_b: Vec<usize> = raw_entries.iter().map(|e| entry_sizes(e).1).collect();
            let full_char_budgets =
                allocate_full_budget(&sizes_c, avail_chars.saturating_sub(reserve_tip_chars));
            let full_byte_budgets =
                allocate_full_budget(&sizes_b, avail_bytes.saturating_sub(reserve_tip_bytes));

            blocks = raw_entries
                .into_iter()
                .enumerate()
                .map(|(idx, entry)| {
                    let char_share = full_char_budgets.get(idx).copied().unwrap_or(0);
                    let byte_share = full_byte_budgets.get(idx).copied().unwrap_or(0);
                    let fit = |text: &str| {
                        slice_utf8_bytes(slice_safe_chars(text, char_share), byte_share).to_string()
                    };
                    match entry {
                        RawEntry::NotRun { block, .. } => {
                            if has_full_failure {
                                fit(&block)
                            } else {
                                block
                            }
                        }
                        RawEntry::Stop {
                            header_line,
                            full_block,
                            char_size,
                            byte_size,
                        } => {
                            if char_size <= char_share && byte_size <= byte_share {
                                full_block
                            } else {
                                truncated = true;
                                full_mode_truncated = true;
                                fit(&header_line)
                            }
                        }
                        RawEntry::Done {
                            passed,
                            is_collapsed_pass,
                            echo_cmd,
                            header_line,
                            raw_body,
                            full_block,
                            char_size,
                            byte_size,
                        } => {
                            if char_size <= char_share && byte_size <= byte_share {
                                return full_block;
                            }
                            truncated = true;
                            full_mode_truncated = true;
                            if is_collapsed_pass || (has_full_failure && passed) {
                                return fit(&header_line);
                            }
                            let mut prefix = format_cmd_header_prefix(
                                &header_line,
                                &echo_cmd,
                                char_share,
                                byte_share,
                            );
                            if failures.get(idx).copied().unwrap_or(false) {
                                let header_chars = char_share.saturating_sub(
                                    utf16_len(&raw_body).min(char_share / 2).min(120),
                                );
                                let header_bytes = byte_share
                                    .saturating_sub(raw_body.len().min(byte_share / 2).min(120));
                                if utf16_len(&prefix) > header_chars || prefix.len() > header_bytes
                                {
                                    prefix = format!(
                                        "{}\n",
                                        slice_utf8_bytes(
                                            slice_safe_chars(
                                                &header_line,
                                                header_chars.saturating_sub(1),
                                            ),
                                            header_bytes.saturating_sub(1),
                                        )
                                    );
                                }
                            }
                            let allowed_chars = char_share.saturating_sub(utf16_len(&prefix));
                            let allowed_bytes = byte_share.saturating_sub(prefix.len());
                            let mut body = raw_body;
                            if body.len() > allowed_bytes {
                                body = truncate_head_tail_bytes(&body, allowed_bytes);
                            }
                            if utf16_len(&body) > allowed_chars {
                                body = truncate_head_tail_chars(&body, allowed_chars);
                            }
                            format!("{prefix}{body}")
                        }
                    }
                })
                .collect();
        } else {
            let mut not_run_chars = 0usize;
            let mut not_run_bytes = 0usize;
            let mut pass_chars = 0usize;
            let mut pass_bytes = 0usize;

            for (i, o) in outcomes.iter().enumerate() {
                if o.result.is_none() && !o.skipped_by_fail_fast {
                    let block =
                        format_not_run_block(&o.spec, avail_chars, failed_count, not_run_count);
                    not_run_chars += utf16_len(&block);
                    not_run_bytes += block.len();
                    if let Some(slot) = blocks.get_mut(i) {
                        *slot = block;
                    }
                }
            }

            for p in &compact_pass_prepared {
                if p.truncated {
                    truncated = true;
                }
                pass_chars += utf16_len(&p.full_block);
                pass_bytes += p.full_block.len();
                if let Some(slot) = blocks.get_mut(p.index) {
                    slot.clone_from(&p.full_block);
                }
            }

            let avail_after_nr_chars = avail_chars.saturating_sub(not_run_chars);
            let avail_after_nr_bytes = avail_bytes.saturating_sub(not_run_bytes);

            if !compact_fail_prepared.is_empty() {
                let raw_fail_pool_chars = avail_after_nr_chars.saturating_sub(pass_chars);
                let raw_fail_pool_bytes = avail_after_nr_bytes.saturating_sub(pass_bytes);

                if !compact_pass_prepared.is_empty() {
                    let total_fail_demand_chars: usize = compact_fail_prepared
                        .iter()
                        .map(|f| utf16_len(&f.pass1_block))
                        .sum();
                    let total_fail_demand_bytes: usize = compact_fail_prepared
                        .iter()
                        .map(|f| f.pass1_block.len())
                        .sum();
                    let max_fail_ceil_c = floor_ratio(avail_after_nr_chars, 0.85);
                    let max_fail_ceil_b = floor_ratio(avail_after_nr_bytes, 0.85);
                    let min_each_c: usize = compact_fail_prepared
                        .iter()
                        .map(|f| utf16_len(&f.header).min(120) + utf16_len(&f.pass1_body).min(160))
                        .sum();
                    let min_each_b: usize = compact_fail_prepared
                        .iter()
                        .map(|f| f.header.len().min(120) + f.pass1_body.len().min(160))
                        .sum();
                    let fail_floor_c =
                        max_fail_ceil_c.min(min_each_c.max(floor_ratio(avail_after_nr_chars, 0.6)));
                    let fail_floor_b =
                        max_fail_ceil_b.min(min_each_b.max(floor_ratio(avail_after_nr_bytes, 0.6)));
                    let desired_fail_c = total_fail_demand_chars.min(fail_floor_c);
                    let desired_fail_b = total_fail_demand_bytes.min(fail_floor_b);

                    if raw_fail_pool_chars < desired_fail_c || raw_fail_pool_bytes < desired_fail_b
                    {
                        let pass_pool_c = avail_after_nr_chars
                            .saturating_sub(raw_fail_pool_chars.max(desired_fail_c));
                        let pass_pool_b = avail_after_nr_bytes
                            .saturating_sub(raw_fail_pool_bytes.max(desired_fail_b));
                        let (pc, pb, pt) = shrink_pass_blocks(
                            &compact_pass_prepared,
                            pass_pool_c,
                            pass_pool_b,
                            &mut blocks,
                        );
                        pass_chars = pc;
                        pass_bytes = pb;
                        if pt {
                            truncated = true;
                        }
                    }
                }

                let fail_pool_chars = avail_after_nr_chars.saturating_sub(pass_chars);
                let fail_pool_bytes = avail_after_nr_bytes.saturating_sub(pass_bytes);
                let fail_sizes_c: Vec<usize> = compact_fail_prepared
                    .iter()
                    .map(|e| utf16_len(&e.pass1_block))
                    .collect();
                let fail_sizes_b: Vec<usize> = compact_fail_prepared
                    .iter()
                    .map(|e| e.pass1_block.len())
                    .collect();
                let char_block_budgets = compute_water_fill_budgets(&fail_sizes_c, fail_pool_chars);
                let byte_block_budgets = compute_water_fill_budgets(&fail_sizes_b, fail_pool_bytes);

                for (j, entry) in compact_fail_prepared.iter().enumerate() {
                    if entry.pass1_truncated {
                        truncated = true;
                    }
                    let block_char_budget = char_block_budgets.get(j).copied().unwrap_or(0);
                    let block_byte_budget = byte_block_budgets.get(j).copied().unwrap_or(0);
                    if utf16_len(&entry.pass1_block) <= block_char_budget
                        && entry.pass1_block.len() <= block_byte_budget
                    {
                        if let Some(slot) = blocks.get_mut(entry.index) {
                            slot.clone_from(&entry.pass1_block);
                        }
                        fail_rendered.push((j, entry.pass1_body.clone()));
                        continue;
                    }

                    let effective_header = format_cmd_header_prefix(
                        &entry.badge_line,
                        &entry.echo_cmd,
                        block_char_budget,
                        block_byte_budget,
                    );
                    let allowed_body_chars =
                        block_char_budget.saturating_sub(utf16_len(&effective_header));
                    let allowed_body_bytes =
                        block_byte_budget.saturating_sub(effective_header.len());
                    let pass1_body_chars = utf16_len(&entry.pass1_body);
                    let pass1_body_bytes = entry.pass1_body.len();
                    if pass1_body_chars <= allowed_body_chars
                        && pass1_body_bytes <= allowed_body_bytes
                    {
                        if let Some(slot) = blocks.get_mut(entry.index) {
                            *slot = format!("{effective_header}{}", entry.pass1_body);
                        }
                        fail_rendered.push((j, entry.pass1_body.clone()));
                        continue;
                    }

                    truncated = true;
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "bytes-per-char density estimate"
                    )]
                    let bytes_per_char =
                        (pass1_body_bytes as f64 / pass1_body_chars.max(1) as f64).max(1.0);
                    let mut target_chars = allowed_body_chars
                        .min(floor_ratio(allowed_body_bytes, 1.0 / bytes_per_char));
                    let mut compacted_body = if target_chars > 0 {
                        render_prepared_compact_command_output(&entry.prepared, target_chars).text
                    } else {
                        String::new()
                    };

                    for _ in 0..4 {
                        if target_chars <= 1 {
                            break;
                        }
                        let cur_bytes = compacted_body.len();
                        if cur_bytes <= allowed_body_bytes {
                            break;
                        }
                        let basis_chars = target_chars.min(utf16_len(&compacted_body));
                        if basis_chars <= 1 {
                            compacted_body =
                                render_prepared_compact_command_output(&entry.prepared, 1).text;
                            break;
                        }
                        #[expect(
                            clippy::cast_precision_loss,
                            reason = "byte-budget convergence ratio"
                        )]
                        let factor = (allowed_body_bytes as f64 / cur_bytes as f64) * 0.98;
                        target_chars = floor_ratio(basis_chars, factor).min(basis_chars - 1).max(1);
                        compacted_body =
                            render_prepared_compact_command_output(&entry.prepared, target_chars)
                                .text;
                    }

                    if compacted_body.len() > allowed_body_bytes {
                        compacted_body =
                            truncate_head_tail_bytes(&compacted_body, allowed_body_bytes);
                    }
                    if utf16_len(&compacted_body) > allowed_body_chars {
                        compacted_body =
                            truncate_head_tail_chars(&compacted_body, allowed_body_chars);
                    }

                    if let Some(slot) = blocks.get_mut(entry.index) {
                        *slot = format!("{effective_header}{compacted_body}");
                    }
                    fail_rendered.push((j, compacted_body));
                }
            } else if !compact_pass_prepared.is_empty()
                && (pass_chars > avail_after_nr_chars || pass_bytes > avail_after_nr_bytes)
            {
                let (_, _, pt) = shrink_pass_blocks(
                    &compact_pass_prepared,
                    avail_after_nr_chars,
                    avail_after_nr_bytes,
                    &mut blocks,
                );
                if pt {
                    truncated = true;
                }
            }
        }

        let append_full_tip = is_full_mode
            && full_mode_truncated
            && has_passing_output_in_full_mode
            && body_budget >= 400 + full_mode_tip_chars
            && body_byte_budget >= 400 + full_mode_tip_bytes;
        let non_empty_blocks: Vec<String> =
            blocks.iter().filter(|b| !b.is_empty()).cloned().collect();
        let raw_joined = non_empty_blocks.join(separator);
        let fitted_blocks = fit_sections_to_byte_budget(
            &non_empty_blocks,
            if append_full_tip {
                body_budget.saturating_sub(full_mode_tip_chars)
            } else {
                body_budget
            },
            Some(if append_full_tip {
                body_byte_budget.saturating_sub(full_mode_tip_bytes)
            } else {
                body_byte_budget
            }),
            separator,
            TruncateMode::HeadTail,
        );
        if fitted_blocks != raw_joined {
            truncated = true;
        }
        let mut assembled = format!("{summary_header}{separator}{fitted_blocks}");
        if append_full_tip
            && utf16_len(&assembled) + full_mode_tip_chars <= target_max_chars
            && assembled.len() + full_mode_tip_bytes <= target_max_bytes
        {
            assembled.push_str(full_mode_tip);
        } else if let Some(tip) = clean_usage_tip
            && !truncated
            && body_budget >= 400 + utf16_len(tip)
            && body_byte_budget >= 400 + tip.len()
            && utf16_len(&assembled) + utf16_len(tip) <= target_max_chars
            && assembled.len() + tip.len() <= target_max_bytes
        {
            assembled.push_str(tip);
        }

        let mut text = truncate_with_notice(&assembled, target_max_chars);
        if text != assembled {
            truncated = true;
        }
        let byte_capped = truncate_with_byte_notice(&text, target_max_bytes);
        if byte_capped != text {
            truncated = true;
        }
        text = byte_capped;
        if utf16_len(&text) > target_max_chars {
            let char_clamped = truncate_with_notice(&text, target_max_chars);
            if char_clamped != text {
                truncated = true;
            }
            text = char_clamped;
        }
        if text.len() > target_max_bytes {
            let hard = slice_utf8_bytes(&text, target_max_bytes).to_string();
            if hard != text {
                truncated = true;
            }
            text = hard;
        }

        let hydrate_state = (!is_full_mode
            && !fail_rendered.is_empty()
            && fitted_blocks == raw_joined
            && text == assembled)
            .then_some(HydrateState {
                blocks,
                fail_rendered,
                target_max_chars,
                target_max_bytes,
            });

        RenderedCheckOutput {
            text,
            truncated,
            body_budget,
            body_byte_budget,
            hydrate_state,
        }
    };

    let initial = render_output(max_chars, max_bytes);
    if initial.truncated {
        let spill_content = build_run_checks_spill_content(&summary_header, &outcomes);
        let available_body_chars = initial.body_budget;
        let available_body_bytes = initial.body_byte_budget;
        let spill_result = tokio::task::spawn_blocking(move || {
            let mut reservation = reserve_spill(&ReserveSpillOptions {
                tool: SpillToolName::RunChecks,
                raw_content: &spill_content,
                total_max_chars: max_chars,
                total_max_bytes: max_bytes,
                available_body_chars,
                available_body_bytes,
                min_body_chars: None,
                min_body_bytes: None,
                max_footer_share: None,
                env: None,
                now_ms: None,
            })?;
            let footer = reservation.commit()?;
            Some((reservation.footer_chars, reservation.footer_bytes, footer))
        })
        .await
        .ok()
        .flatten();
        if let Some((footer_chars, footer_bytes, footer)) = spill_result {
            let reduced = render_output(
                max_chars.saturating_sub(footer_chars),
                max_bytes.saturating_sub(footer_bytes),
            );
            let hydrated_reduced =
                apply_error_hydration(reduced, &compact_fail_prepared, &summary_header, separator)
                    .await;
            let with_footer = format!("{hydrated_reduced}{footer}");
            if utf16_len(&with_footer) <= max_chars && with_footer.len() <= max_bytes {
                return McpToolResult {
                    text: with_footer,
                    is_error: false,
                };
            }
        }
    }

    McpToolResult {
        text: apply_error_hydration(initial, &compact_fail_prepared, &summary_header, separator)
            .await,
        is_error: false,
    }
}
