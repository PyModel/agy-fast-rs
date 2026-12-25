//! Port of `src/tools/apply-edits.ts` (`apply_edits`).

mod diff;
mod hunks;

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use indexmap::IndexMap;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::protocol::mcp::McpToolResult;
use crate::utils::arg_validation::{
    EXAMPLE_APPLY_EDITS, OwnedCorruptedItem, ParsedArrayResult, corrupted_literal_value,
    format_owned_corrupted, is_null_or_bool, is_plain_object, js_to_f64, parse_maybe_json_array,
    with_validation_example,
};
use crate::utils::error_hydrate::hydrate_error_context;
use crate::utils::exec_utils::{
    ExecOptions, build_non_interactive_check_env, run_shell_command_async,
};
use crate::utils::fs_utils::{
    DecodeTextBufferOptions, decode_text_buffer, detect_utf16_bom, has_utf8_bom, is_likely_binary,
    read_regular_file_nofollow_bounded, read_text_file_sync, relative_path, resolve_path,
    to_posix_path,
};
use crate::utils::output_filter::{
    DEFAULT_INLINE_MAX_BYTES, FormatCompactCommandOutputParams, TruncateMode,
    fit_sections_to_byte_budget, format_exit_failure_label, normalize_terminal_output,
    prepare_compact_command_output, render_prepared_compact_command_output,
    truncate_head_tail_with_byte_notice, truncate_with_byte_notice,
};
use crate::utils::spill::{SpillToolName, reserve_and_commit_spill_async};
use crate::utils::telemetry::{scrub_command_output, scrub_secrets};
use crate::utils::utf16::{js_trim, utf16_len};
use crate::utils::workspace_cache::{
    format_did_you_mean_suffix_sync, invalidate_caches_after_write,
};

use diff::{
    build_compact_diff_for_create, build_compact_diff_for_hunk_plans,
    pack_compact_diffs_within_budget,
};
use hunks::{
    NormalizedHunk, apply_spans_preserving_mixed_eol, count_lines, plan_hunks_for_content,
};

const DEFAULT_MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const OVERWRITE_HEADER_PEEK_BYTES: usize = 8192;
const HASH_CHUNK_BYTES: usize = 64 * 1024;
const MCP_CALL_BUDGET_SEC: u64 = 150;

static PENDING_EDIT_COMMIT: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

struct PlannedWrite {
    api_impact: bool,
    abs_path: PathBuf,
    write_target_path: PathBuf,
    rel_path: String,
    existed: bool,
    original_buffer: Option<Vec<u8>>,
    original_mode: Option<u32>,
    original_symlink_target: Option<PathBuf>,
    new_content: String,
    hunk_count: usize,
    line_delta: isize,
    created: bool,
    is_no_op: bool,
    shifted_hunks: Vec<String>,
    diff_text: Option<String>,
}

fn rel_display_path(base_cwd: &Path, abs_path: &Path) -> String {
    let rel = to_posix_path(&relative_path(base_cwd, abs_path));
    if rel.is_empty() {
        abs_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        rel
    }
}

fn format_io_stat_error(err: &std::io::Error, abs_path: &Path) -> (String, bool) {
    if err.kind() == ErrorKind::NotFound {
        (
            format!(
                "ENOENT: no such file or directory, stat '{}'",
                abs_path.display()
            ),
            true,
        )
    } else {
        (format!("{err}: {}", abs_path.display()), false)
    }
}

struct NormalizedFileEdit {
    expected_rev: Option<String>,
    path: Option<String>,
    hunks: Option<Vec<NormalizedHunk>>,
    create: Option<String>,
    overwrite: Option<bool>,
    hunk_alias_errors: Vec<(usize, String)>,
    entry_errors: Vec<String>,
}

struct MergedFileEdit {
    expected_rev: Option<String>,
    abs_path: PathBuf,
    write_target_path: PathBuf,
    rel_path: String,
    create: Option<String>,
    overwrite: bool,
    hunks: Vec<NormalizedHunk>,
}

struct VerifySpec {
    command: String,
    cwd: Option<String>,
    timeout_sec: Option<f64>,
}

/// MCP `apply_edits` tool entrypoint.
pub async fn run_apply_edits(args: &Map<String, Value>, default_cwd: &Path) -> McpToolResult {
    let raw_edits_val = args.get("edits");
    let raw_edits = match parse_maybe_json_array(raw_edits_val) {
        ParsedArrayResult::Ok(items) => items,
        ParsedArrayResult::CorruptedLiteral { value, .. } => {
            return corrupted_edits_error(&[OwnedCorruptedItem {
                label: "edits".to_string(),
                value: Some(corrupted_literal_value(value)),
                expected: "an array of edit objects",
            }]);
        }
        ParsedArrayResult::WrongType { .. } if raw_edits_val.is_some_and(is_null_or_bool) => {
            return corrupted_edits_error(&[OwnedCorruptedItem {
                label: "edits".to_string(),
                value: raw_edits_val.cloned(),
                expected: "an array of edit objects",
            }]);
        }
        ParsedArrayResult::InvalidJson { detail } => {
            return McpToolResult {
                text: with_validation_example(
                    &format!(
                        "Error: 'edits' is not a valid JSON array (0 files modified): {detail}"
                    ),
                    EXAMPLE_APPLY_EDITS,
                ),
                is_error: true,
            };
        }
        ParsedArrayResult::Missing { .. } | ParsedArrayResult::WrongType { .. } => {
            return McpToolResult {
                text: with_validation_example(
                    "Error: 'edits' must be a non-empty JSON array string (or array) of file edit objects.",
                    EXAMPLE_APPLY_EDITS,
                ),
                is_error: true,
            };
        }
    };

    if raw_edits.is_empty() {
        return corrupted_edits_error(&[OwnedCorruptedItem {
            label: "edits".to_string(),
            value: Some(Value::Array(Vec::new())),
            expected: "a non-empty array of edit objects",
        }]);
    }
    if raw_edits.len() > 50 {
        return McpToolResult {
            text: "Error: 'edits' supports at most 50 file entries per call.".to_string(),
            is_error: true,
        };
    }

    let mut corrupted_items: Vec<OwnedCorruptedItem> = Vec::new();
    let mut normalized_edits: Vec<NormalizedFileEdit> = Vec::new();

    for (i, raw_entry) in raw_edits.iter().enumerate() {
        if !is_plain_object(raw_entry) {
            corrupted_items.push(OwnedCorruptedItem {
                label: format!("edits[{i}]"),
                value: Some(raw_entry.clone()),
                expected: "an edit object",
            });
            continue;
        }
        let Some(entry_obj) = raw_entry.as_object() else {
            continue;
        };
        let normalized_create = entry_obj.get("create").filter(|v| !v.is_null());
        let mut entry_errors: Vec<String> = Vec::new();
        if let Some(raw_create) = normalized_create
            && !raw_create.is_string()
        {
            entry_errors.push("'create' must be a string".to_string());
        }
        let normalized_overwrite = match entry_obj.get("overwrite").filter(|v| !v.is_null()) {
            None => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => {
                entry_errors.push("'overwrite' must be a boolean".to_string());
                None
            }
        };
        let raw_hunks = entry_obj.get("hunks");
        let ignore_strict_null_hunks = raw_hunks.is_some_and(Value::is_null)
            && normalized_create.is_some_and(Value::is_string);

        let mut normalized_hunks: Option<Vec<NormalizedHunk>> = None;
        let mut hunk_alias_errors: Vec<(usize, String)> = Vec::new();
        if let Some(rh) = raw_hunks
            && !ignore_strict_null_hunks
        {
            match parse_maybe_json_array(Some(rh)) {
                ParsedArrayResult::CorruptedLiteral { value, .. } => {
                    corrupted_items.push(OwnedCorruptedItem {
                        label: format!("edits[{i}].hunks"),
                        value: Some(corrupted_literal_value(value)),
                        expected: "an array of hunk objects",
                    });
                    continue;
                }
                ParsedArrayResult::Missing { .. }
                | ParsedArrayResult::InvalidJson { .. }
                | ParsedArrayResult::WrongType { .. } => {
                    corrupted_items.push(OwnedCorruptedItem {
                        label: format!("edits[{i}].hunks"),
                        value: Some(rh.clone()),
                        expected: "an array of hunk objects",
                    });
                    continue;
                }
                ParsedArrayResult::Ok(hunk_items) => {
                    let mut hunk_corrupted = false;
                    let mut resolved_hunks = Vec::new();
                    for (j, raw_hunk) in hunk_items.iter().enumerate() {
                        if !is_plain_object(raw_hunk) {
                            corrupted_items.push(OwnedCorruptedItem {
                                label: format!("edits[{i}].hunks[{j}]"),
                                value: Some(raw_hunk.clone()),
                                expected: "a hunk object",
                            });
                            hunk_corrupted = true;
                            continue;
                        }
                        if let Some(hunk_obj) = raw_hunk.as_object() {
                            match normalize_edit_hunk(hunk_obj) {
                                Ok(nh) => resolved_hunks.push(nh),
                                Err(errs) => {
                                    for msg in errs {
                                        hunk_alias_errors.push((j, msg));
                                    }
                                }
                            }
                        }
                    }
                    if hunk_corrupted {
                        continue;
                    }
                    normalized_hunks = Some(resolved_hunks);
                }
            }
        }

        let effective_create = match normalized_create.and_then(Value::as_str) {
            Some("")
                if normalized_hunks.as_ref().is_some_and(|h| !h.is_empty())
                    && normalized_overwrite != Some(true) =>
            {
                None
            }
            Some(s) => Some(s.to_string()),
            None => None,
        };

        let expected_rev = match entry_obj.get("expectedRev").filter(|v| !v.is_null()) {
            None => None,
            Some(Value::String(rev))
                if rev.len() == 12 && rev.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                Some(rev.to_ascii_lowercase())
            }
            _ => {
                entry_errors
                    .push("'expectedRev' must be a 12-digit hexadecimal revision".to_owned());
                None
            }
        };
        normalized_edits.push(NormalizedFileEdit {
            expected_rev,
            path: entry_obj
                .get("path")
                .and_then(Value::as_str)
                .map(String::from),
            hunks: normalized_hunks,
            create: effective_create,
            overwrite: normalized_overwrite,
            hunk_alias_errors,
            entry_errors,
        });
    }

    if !corrupted_items.is_empty() {
        return corrupted_edits_error(&corrupted_items);
    }

    // Validate optional verify spec up front
    let mut validated_verify: Option<VerifySpec> = None;
    if let Some(raw_verify) = args.get("verify").filter(|v| !v.is_null()) {
        if let Some(cmd) = raw_verify.as_str() {
            if !js_trim(cmd).is_empty() {
                validated_verify = Some(VerifySpec {
                    command: cmd.to_string(),
                    cwd: None,
                    timeout_sec: None,
                });
            }
        } else if let Some(v_obj) = raw_verify.as_object() {
            let Some(cmd) = v_obj.get("command").and_then(Value::as_str) else {
                return McpToolResult {
                    text: with_validation_example(
                        "Validation failed (0 files modified):\n- 'verify.command' must be a non-empty string.",
                        EXAMPLE_APPLY_EDITS,
                    ),
                    is_error: true,
                };
            };
            if js_trim(cmd).is_empty() {
                return McpToolResult {
                    text: with_validation_example(
                        "Validation failed (0 files modified):\n- 'verify.command' must be a non-empty string.",
                        EXAMPLE_APPLY_EDITS,
                    ),
                    is_error: true,
                };
            }
            let verify_cwd = match v_obj.get("cwd").filter(|v| !v.is_null()) {
                None => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => {
                    return McpToolResult {
                        text: with_validation_example(
                            "Validation failed (0 files modified):\n- 'verify.cwd' must be a string.",
                            EXAMPLE_APPLY_EDITS,
                        ),
                        is_error: true,
                    };
                }
            };
            let timeout_sec = parse_optional_f64(v_obj.get("timeoutSec").filter(|v| !v.is_null()));
            validated_verify = Some(VerifySpec {
                command: cmd.to_string(),
                cwd: verify_cwd,
                timeout_sec,
            });
        } else {
            return McpToolResult {
                text: with_validation_example(
                    "Validation failed (0 files modified):\n- 'verify' must be a command string or { command, cwd?, timeoutSec? } object.",
                    EXAMPLE_APPLY_EDITS,
                ),
                is_error: true,
            };
        }
    }

    let include_diff = match args.get("diff").filter(|v| !v.is_null()) {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return McpToolResult {
                text: with_validation_example(
                    "Validation failed (0 files modified):\n- 'diff' must be a boolean.",
                    EXAMPLE_APPLY_EDITS,
                ),
                is_error: true,
            };
        }
    };

    let dry_run = match args.get("dryRun").filter(|v| !v.is_null()) {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return McpToolResult {
                text: with_validation_example(
                    "Validation failed (0 files modified):\n- 'dryRun' must be a boolean.",
                    EXAMPLE_APPLY_EDITS,
                ),
                is_error: true,
            };
        }
    };
    let best_effort = match args.get("bestEffort").filter(|v| !v.is_null()) {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return McpToolResult {
                text: with_validation_example(
                    "Validation failed (0 files modified):\n- 'bestEffort' must be a boolean.",
                    EXAMPLE_APPLY_EDITS,
                ),
                is_error: true,
            };
        }
    };
    let rollback = match args.get("rollbackOnVerifyFail").filter(|v| !v.is_null()) {
        None | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) if validated_verify.is_some() && !best_effort => true,
        _ => return McpToolResult {
            text: "Validation failed (0 files modified): rollbackOnVerifyFail must be boolean; true requires verify and excludes bestEffort.".to_owned(),
            is_error: true,
        },
    };
    let base_cwd = match args.get("cwd").and_then(Value::as_str) {
        Some(c) if !c.is_empty() => resolve_path(c, Some(default_cwd)),
        _ => resolve_path(&default_cwd.to_string_lossy(), None),
    };
    match tokio::fs::metadata(&base_cwd).await {
        Ok(st) if st.is_dir() => {}
        Ok(_) => {
            return McpToolResult {
                text: format!(
                    "Validation failed (0 files modified):\n- 'cwd' is not a directory: {}",
                    base_cwd.display()
                ),
                is_error: true,
            };
        }
        Err(_) => {
            return McpToolResult {
                text: format!(
                    "Validation failed (0 files modified):\n- 'cwd' directory does not exist: {}",
                    base_cwd.display()
                ),
                is_error: true,
            };
        }
    }
    let allow_outside_cwd = is_outside_cwd_write_allowed();
    let canonical_base_cwd = {
        let cwd_for_canon = base_cwd.clone();
        tokio::task::spawn_blocking(move || canonicalize_target_path(&cwd_for_canon))
            .await
            .unwrap_or_else(|_| base_cwd.clone())
    };

    if let Some(ref v_spec) = validated_verify
        && let Some(ref v_cwd_str) = v_spec.cwd
        && !v_cwd_str.is_empty()
    {
        let resolved_verify_cwd = resolve_path(v_cwd_str, Some(&base_cwd));
        let canonical_verify_cwd = {
            let v_for_canon = resolved_verify_cwd.clone();
            tokio::task::spawn_blocking(move || canonicalize_target_path(&v_for_canon))
                .await
                .unwrap_or_else(|_| resolved_verify_cwd.clone())
        };
        if !allow_outside_cwd
            && (!is_path_within_dir(&resolved_verify_cwd, &base_cwd)
                || !is_path_within_dir(&canonical_verify_cwd, &canonical_base_cwd))
        {
            return McpToolResult {
                text: format!(
                    "Validation failed (0 files modified):\n- 'verify.cwd' escapes workspace cwd ({}): {v_cwd_str}. Pass the target project's 'cwd' explicitly, or set AGY_FAST_ALLOW_OUTSIDE_CWD=1 if cross-workspace execution is intentional.",
                    base_cwd.display()
                ),
                is_error: true,
            };
        }
        match tokio::fs::metadata(&resolved_verify_cwd).await {
            Ok(st) if st.is_dir() => {}
            Ok(_) => {
                return McpToolResult {
                    text: format!(
                        "Validation failed (0 files modified):\n- 'verify.cwd' is not a directory: {v_cwd_str}"
                    ),
                    is_error: true,
                };
            }
            Err(_) => {
                return McpToolResult {
                    text: format!(
                        "Validation failed (0 files modified):\n- 'verify.cwd' directory not found: {v_cwd_str}"
                    ),
                    is_error: true,
                };
            }
        }
    }

    let base_cwd_plan = base_cwd.clone();
    let canonical_base_cwd_plan = canonical_base_cwd.clone();
    let plan_res = tokio::task::spawn_blocking(move || {
        plan_edits(
            normalized_edits,
            &base_cwd_plan,
            &canonical_base_cwd_plan,
            allow_outside_cwd,
            include_diff,
        )
    })
    .await;

    let (mut plans, errors, is_validation_err, total_merged_files) = match plan_res {
        Ok(tuple) => tuple,
        Err(err) => {
            return McpToolResult {
                text: format!("Edit planning failed (0 files modified): {err}"),
                is_error: true,
            };
        }
    };

    if is_validation_err {
        let example_suffix = format!("\nExample: {EXAMPLE_APPLY_EDITS}");
        let formatted = format_error_bullets_within_bytes(
            "Validation failed (0 files modified):",
            &errors,
            DEFAULT_INLINE_MAX_BYTES.saturating_sub(example_suffix.len()),
        );
        return McpToolResult {
            text: with_validation_example(&formatted, EXAMPLE_APPLY_EDITS),
            is_error: true,
        };
    }

    if !errors.is_empty() && (!best_effort || plans.is_empty()) {
        let heading = if best_effort {
            "Edit aborted (0 files modified):"
        } else {
            "Atomic edit aborted (0 files modified):"
        };
        let prefix = format!("{heading}\nRetry the full corrected batch.");
        let has_schema_type_error = errors.iter().any(|e| {
            e.contains("'target' must be")
                || e.contains("'replacement' must be")
                || e.contains("must be an object with 'target' and 'replacement'")
        });
        if has_schema_type_error {
            let example_suffix = format!("\nExample: {EXAMPLE_APPLY_EDITS}");
            let formatted = format_error_bullets_within_bytes(
                &prefix,
                &errors,
                DEFAULT_INLINE_MAX_BYTES.saturating_sub(example_suffix.len()),
            );
            return McpToolResult {
                text: with_validation_example(&formatted, EXAMPLE_APPLY_EDITS),
                is_error: true,
            };
        }
        return McpToolResult {
            text: format_error_bullets_within_bytes(&prefix, &errors, DEFAULT_INLINE_MAX_BYTES),
            is_error: true,
        };
    }

    let verify_timeout = parse_optional_f64(args.get("verifyTimeoutSec").filter(|v| !v.is_null()));
    let raw_max_verify_chars = args
        .get("maxVerifyChars")
        .filter(|v| !v.is_null())
        .map_or(4000.0, js_to_f64);
    // Once a guarded commit starts, cancellation may drop the reply but must not drop recovery.
    let operation = async move {
        let warm_callers = report::collect_warm_api_impact(&plans, &base_cwd).await;
        let mut receipt = commit::Receipt::default();
        if !dry_run {
            match commit_planned_writes(plans, rollback).await {
                Ok(committed) => (plans, receipt) = committed,
                Err(err_msg) => {
                    if err_msg.len() > DEFAULT_INLINE_MAX_BYTES {
                        crate::utils::telemetry::record_wire_clamped();
                    }
                    return McpToolResult {
                        text: truncate_with_byte_notice(&err_msg, DEFAULT_INLINE_MAX_BYTES),
                        is_error: true,
                    };
                }
            }
        }

        let shifted_total: usize = plans.iter().map(|p| p.shifted_hunks.len()).sum();
        if shifted_total > 0 {
            crate::utils::telemetry::record_drift_recovered(
                u32::try_from(shifted_total).unwrap_or(u32::MAX),
            );
        }
        let summary_lines = report::summarize(&plans, rollback, &warm_callers);

        let no_op_count = plans.iter().filter(|p| p.is_no_op).count();
        let written_count = plans.len().saturating_sub(no_op_count);

        if best_effort && !errors.is_empty() {
            let total_files = total_merged_files;
            let failed_file_count = total_files.saturating_sub(plans.len()).max(1);
            let unchanged_suffix = if no_op_count > 0 {
                format!(", {no_op_count} unchanged")
            } else {
                String::new()
            };
            let partial_header = if dry_run {
                format!(
                    "Partial dry-run ({}/{total_files} file(s) valid; {failed_file_count} file(s) failed):",
                    plans.len()
                )
            } else {
                format!(
                    "Partial edit applied ({written_count}/{total_files} file(s) written{unchanged_suffix}; {failed_file_count} file(s) failed — do NOT re-send applied files):"
                )
            };
            let applied_paths: Vec<&str> = plans.iter().map(|p| p.rel_path.as_str()).collect();
            return McpToolResult {
                text: format_best_effort_partial_result(
                    &partial_header,
                    &errors,
                    &summary_lines,
                    &applied_paths,
                    no_op_count,
                    dry_run,
                    !dry_run && validated_verify.is_some(),
                    DEFAULT_INLINE_MAX_BYTES,
                ),
                is_error: true,
            };
        }

        let header = if dry_run {
            format!(
                "Dry run validated {} file(s) (0 files modified):",
                plans.len()
            )
        } else if no_op_count > 0 {
            format!("Applied edits to {written_count} file(s) ({no_op_count} unchanged):")
        } else {
            format!("Applied edits to {} file(s):", plans.len())
        };
        let applied_full = format!("{header}\n{}", summary_lines.join("\n"));
        crate::utils::telemetry::record_raw_bytes_at_least(
            u64::try_from(applied_full.len()).unwrap_or(u64::MAX),
        );

        // Phase 3: optional inline verify
        if !dry_run && let Some(ref verify_spec) = validated_verify {
            let verify_cwd = match verify_spec.cwd.as_deref() {
                Some(c) if !c.is_empty() => resolve_path(c, Some(&base_cwd)),
                _ => base_cwd.clone(),
            };
            let raw_timeout_sec = verify_spec.timeout_sec.or(verify_timeout).unwrap_or(60.0);
            #[expect(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "clamped to [1, MCP_CALL_BUDGET_SEC]"
            )]
            let timeout_sec = raw_timeout_sec
                .trunc()
                .clamp(1.0, MCP_CALL_BUDGET_SEC as f64) as u64;
            let timeout_ms = timeout_sec * 1000;

            let max_verify_chars = if raw_max_verify_chars.is_finite() {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "clamped to [300, 7500]"
                )]
                {
                    raw_max_verify_chars.trunc().clamp(300.0, 7500.0) as usize
                }
            } else {
                4000
            };

            let verify_env = build_non_interactive_check_env(None);
            let exec_opts = ExecOptions {
                cwd: Some(verify_cwd.clone()),
                timeout_ms: Some(timeout_ms),
                max_output_bytes: None,
                env: Some(verify_env),
                cancel: None,
            };
            let verify_started = std::time::Instant::now();
            let res = run_shell_command_async(&verify_spec.command, &exec_opts).await;
            crate::utils::telemetry::record_verify_us(
                u64::try_from(verify_started.elapsed().as_micros()).unwrap_or(u64::MAX),
            );
            let raw_verify_total = applied_full
                .len()
                .saturating_add(res.stdout.len())
                .saturating_add(res.stderr.len());
            crate::utils::telemetry::record_raw_bytes_at_least(
                u64::try_from(raw_verify_total).unwrap_or(u64::MAX),
            );

            let status = if res.timed_out {
                "TIMEOUT".to_string()
            } else if res.error.is_some() {
                "ERROR".to_string()
            } else if res.exit_code == Some(0) {
                "PASS".to_string()
            } else {
                format!(
                    "FAIL ({})",
                    format_exit_failure_label(res.exit_code.map(i64::from), res.signal.as_deref())
                )
            };
            let verify_prefix = format!(
                "\n\nVerify [{status} in {}ms] `{}`:\n",
                res.duration_ms,
                scrub_secrets(&verify_spec.command)
            );

            let prepared_compact =
                prepare_compact_command_output(&FormatCompactCommandOutputParams {
                    stdout: scrub_command_output(&res.stdout),
                    stderr: scrub_command_output(&res.stderr),
                    exit_code: res.exit_code.map(i64::from),
                    signal: res.signal.clone(),
                    timed_out: res.timed_out,
                    error: res.error.as_deref().map(|e| scrub_secrets(e).into_owned()),
                    max_chars: usize::MAX / 4,
                });
            let full_compact =
                render_prepared_compact_command_output(&prepared_compact, usize::MAX / 4).text;

            let rolled_back = rollback && status != "PASS";
            if status != "PASS" {
                crate::utils::telemetry::record_checks_failed(1);
            }
            if rolled_back {
                crate::utils::telemetry::record_rollback_triggered();
            }
            let verify_scoped_header = if rolled_back {
                let outcome =
                    commit::rollback_verified_edits(std::mem::take(&mut plans), receipt).await;
                format!("[VERIFY {status}] {outcome}\nAttempted edits:")
            } else if status == "PASS" {
                header.clone()
            } else {
                format!("{header} [VERIFY {status} — fix before proceeding]")
            };
            let verify_applied_full =
                format!("{verify_scoped_header}\n{}", summary_lines.join("\n"));
            let min_applied = format!(
                "{verify_scoped_header} ({}; list omitted to preserve verify diagnostics)",
                format_applied_summary_compact(summary_lines.len(), no_op_count, false)
            );
            let reserved_for_applied = if status == "PASS" {
                applied_full.len().min(DEFAULT_INLINE_MAX_BYTES - 512)
            } else {
                verify_applied_full.len().min(min_applied.len())
            };
            let max_verify_body_bytes = DEFAULT_INLINE_MAX_BYTES
                .saturating_sub(reserved_for_applied + verify_prefix.len())
                .max(256);

            let render_verify_response =
                |body_char_limit: usize, body_byte_limit: usize, total_byte_limit: usize| {
                    let mut target_chars = body_char_limit.min(body_byte_limit);
                    let mut formatted =
                        render_prepared_compact_command_output(&prepared_compact, target_chars)
                            .text;
                    let mut verify_truncated =
                        formatted != full_compact || utf16_len(&full_compact) > target_chars;
                    for _ in 0..4 {
                        let actual_bytes = formatted.len();
                        if actual_bytes <= body_byte_limit || target_chars <= 64 {
                            break;
                        }
                        #[expect(
                            clippy::cast_precision_loss,
                            clippy::cast_possible_truncation,
                            clippy::cast_sign_loss,
                            reason = "iterative proportional shrink for UTF-8 byte budget"
                        )]
                        let next_chars = ((target_chars as f64)
                            * (body_byte_limit as f64 / actual_bytes as f64)
                            * 0.94)
                            .floor() as usize;
                        target_chars = next_chars.max(64);
                        formatted =
                            render_prepared_compact_command_output(&prepared_compact, target_chars)
                                .text;
                        if formatted != full_compact {
                            verify_truncated = true;
                        }
                    }
                    if formatted.len() > body_byte_limit {
                        formatted =
                            truncate_head_tail_with_byte_notice(&formatted, body_byte_limit);
                        verify_truncated = true;
                    }
                    let verify_section = format!("{verify_prefix}{formatted}");
                    let remaining_applied_bytes = total_byte_limit
                        .saturating_sub(verify_section.len())
                        .max(64);
                    let applied_section = compact_summary_lines_to_bytes(
                        &verify_scoped_header,
                        &summary_lines,
                        no_op_count,
                        remaining_applied_bytes,
                    );
                    let combined = format!("{applied_section}{verify_section}");
                    if combined.len() <= total_byte_limit {
                        (combined, applied_section, formatted, verify_truncated)
                    } else {
                        (
                            truncate_with_byte_notice(&combined, total_byte_limit),
                            applied_section,
                            formatted,
                            true,
                        )
                    }
                };

            let (mut final_text, mut applied_section, mut verify_body, initial_truncated) =
                render_verify_response(
                    max_verify_chars,
                    max_verify_body_bytes,
                    DEFAULT_INLINE_MAX_BYTES,
                );
            let mut spill_footer = String::new();

            if initial_truncated {
                crate::utils::telemetry::record_wire_clamped();
                let raw_out = normalize_terminal_output(&res.stdout);
                let raw_err = normalize_terminal_output(&res.stderr);
                let raw_combined = match (raw_out.is_empty(), raw_err.is_empty()) {
                    (true, true) => String::new(),
                    (false, true) => raw_out,
                    (true, false) => raw_err,
                    (false, false) => format!("{raw_out}\n{raw_err}"),
                };
                let raw_verify_body = if let Some(ref e) = res.error {
                    format!("spawn error: {e}")
                } else if res.timed_out {
                    if raw_combined.is_empty() {
                        "TIMED OUT (no output)".to_string()
                    } else {
                        format!("TIMED OUT\n{raw_combined}")
                    }
                } else if raw_combined.is_empty() {
                    "(no output)".to_string()
                } else {
                    raw_combined
                };
                let raw_verify_spill = format!(
                    "Verify [{status} in {}ms] `{}`:\n{raw_verify_body}\n",
                    res.duration_ms, verify_spec.command
                );
                let spill_res = reserve_and_commit_spill_async(
                    SpillToolName::ApplyEdits,
                    raw_verify_spill,
                    max_verify_chars.min(DEFAULT_INLINE_MAX_BYTES),
                    DEFAULT_INLINE_MAX_BYTES,
                    max_verify_chars,
                    max_verify_body_bytes,
                    Some(240),
                )
                .await;
                if let Some((footer_chars, footer_bytes, footer)) = spill_res {
                    let (red_text, red_applied, red_body, _) = render_verify_response(
                        max_verify_chars.saturating_sub(footer_chars),
                        max_verify_body_bytes.saturating_sub(footer_bytes),
                        DEFAULT_INLINE_MAX_BYTES.saturating_sub(footer_bytes),
                    );
                    if red_text.len() + footer.len() <= DEFAULT_INLINE_MAX_BYTES {
                        final_text = red_text;
                        applied_section = red_applied;
                        verify_body = red_body;
                        spill_footer = footer;
                    }
                }
            }

            if status.starts_with("FAIL") {
                let spill_bytes = spill_footer.len();
                let leftover_bytes =
                    DEFAULT_INLINE_MAX_BYTES.saturating_sub(final_text.len() + spill_bytes + 2);
                if leftover_bytes >= 140 {
                    let body_for_hydrate = verify_body.clone();
                    let cwd_for_hydrate = verify_cwd.clone();
                    let hydrated = tokio::task::spawn_blocking(move || {
                        hydrate_error_context(
                            &body_for_hydrate,
                            &cwd_for_hydrate,
                            1200.min(leftover_bytes),
                            Some(leftover_bytes),
                            None,
                            None,
                        )
                    })
                    .await
                    .ok()
                    .flatten();
                    if let Some(hydrated) = hydrated
                        && final_text.len() + 2 + hydrated.len() + spill_bytes
                            <= DEFAULT_INLINE_MAX_BYTES
                    {
                        final_text = format!("{final_text}\n\n{hydrated}");
                    }
                }
            }

            if include_diff && status == "PASS" && applied_section == applied_full {
                let diff_blocks: Vec<&str> = plans
                    .iter()
                    .filter_map(|p| p.diff_text.as_deref())
                    .collect();
                if !diff_blocks.is_empty() {
                    let remaining = DEFAULT_INLINE_MAX_BYTES
                        .saturating_sub(final_text.len() + spill_footer.len() + 2);
                    let packed_diff = pack_compact_diffs_within_budget(&diff_blocks, remaining);
                    if !packed_diff.is_empty() {
                        final_text = format!("{final_text}\n\n{packed_diff}");
                    }
                }
            }

            let text = if spill_footer.is_empty() {
                final_text
            } else {
                format!("{final_text}{spill_footer}")
            };
            return McpToolResult {
                text,
                is_error: rolled_back,
            };
        }

        if include_diff {
            let diff_blocks: Vec<&str> = plans
                .iter()
                .filter_map(|p| p.diff_text.as_deref())
                .collect();
            if !diff_blocks.is_empty() && applied_full.len() <= DEFAULT_INLINE_MAX_BYTES {
                let remaining = DEFAULT_INLINE_MAX_BYTES.saturating_sub(applied_full.len() + 2);
                let packed_diff = pack_compact_diffs_within_budget(&diff_blocks, remaining);
                if !packed_diff.is_empty() {
                    return McpToolResult {
                        text: format!("{applied_full}\n\n{packed_diff}"),
                        is_error: false,
                    };
                }
            }
        }

        if applied_full.len() > DEFAULT_INLINE_MAX_BYTES {
            crate::utils::telemetry::record_wire_clamped();
        }
        McpToolResult {
            text: truncate_with_byte_notice(&applied_full, DEFAULT_INLINE_MAX_BYTES),
            is_error: false,
        }
    };
    if rollback && !dry_run {
        let call_stats = crate::utils::telemetry::current_call_stats();
        tokio::spawn(crate::utils::telemetry::scope_optional_call_stats(
            call_stats, operation,
        ))
        .await
        .unwrap_or_else(|err| McpToolResult {
            text: format!("Edit interrupted; inspect files before retrying: {err}"),
            is_error: true,
        })
    } else {
        operation.await
    }
}

mod commit;
use commit::{
    canonicalize_target_path, commit_planned_writes, is_outside_cwd_write_allowed, metadata_mode,
    read_overwrite_original,
};
pub use commit::{is_git_internal_path, is_path_within_dir};
mod report;
use report::{
    compact_summary_lines_to_bytes, format_applied_summary_compact,
    format_best_effort_partial_result, format_error_bullets_within_bytes,
};
mod planning;
use planning::plan_edits;

mod arguments;
use arguments::{corrupted_edits_error, parse_optional_f64};
mod normalize;
use normalize::normalize_edit_hunk;
