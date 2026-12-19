//! Port of `src/tools/apply-edits.ts` (`apply_edits`).

mod diff;
mod hunks;

use std::collections::{HashMap, HashSet};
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
    CorruptedItem, EXAMPLE_APPLY_EDITS, ParsedArrayResult, format_corrupted_array_error,
    is_plain_object, parse_maybe_json_array, with_validation_example,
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
    fit_sections_to_byte_budget, normalize_terminal_output, prepare_compact_command_output,
    render_prepared_compact_command_output, truncate_with_byte_notice,
};
use crate::utils::spill::{ReserveSpillOptions, SpillToolName, reserve_spill};
use crate::utils::utf16::{js_trim, slice_utf8_bytes, slice_utf8_bytes_tail, utf16_len};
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

struct OwnedCorruptedItem {
    label: String,
    value: Option<Value>,
    expected: &'static str,
}

fn corrupted_edits_error(items: &[OwnedCorruptedItem]) -> McpToolResult {
    let borrowed: Vec<CorruptedItem<'_>> = items
        .iter()
        .map(|it| CorruptedItem {
            label: it.label.clone(),
            value: it.value.as_ref(),
            expected: Some(it.expected),
        })
        .collect();
    McpToolResult {
        text: format_corrupted_array_error(
            "Validation failed (0 files modified)",
            "apply_edits",
            &borrowed,
            "fall back to built-in edit_file / write_file for this batch only. Use apply_edits again for the next batch.",
        ),
        is_error: true,
    }
}

fn corrupted_literal_value(value: Option<bool>) -> Value {
    match value {
        Some(b) => Value::Bool(b),
        None => Value::Null,
    }
}

fn is_null_or_bool(v: &Value) -> bool {
    matches!(v, Value::Null | Value::Bool(_))
}

fn parse_optional_f64(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    match val {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => {
            let trimmed = js_trim(s);
            if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<f64>().ok().filter(|f| f.is_finite())
            }
        }
        _ => None,
    }
}

fn js_to_f64(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => {
            let trimmed = js_trim(s);
            if trimmed.is_empty() {
                0.0
            } else {
                trimmed.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                0.0
            } else if arr.len() == 1 {
                arr.first().map_or(0.0, js_to_f64)
            } else {
                f64::NAN
            }
        }
        Value::Object(_) => f64::NAN,
    }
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

fn open_regular_file_nofollow(path: &Path) -> Result<File, std::io::Error> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags};
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = rustix::fs::open(path, flags, Mode::empty()).map_err(std::io::Error::from)?;
        Ok(File::from(fd))
    }
    #[cfg(not(unix))]
    {
        let smeta = fs::symlink_metadata(path)?;
        if smeta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "refusing to follow symlink",
            ));
        }
        File::open(path)
    }
}

fn read_file_header_bytes(file_path: &Path, max_bytes: usize) -> Result<Vec<u8>, std::io::Error> {
    let mut file = open_regular_file_nofollow(file_path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut buf = vec![0u8; max_bytes];
    let n = file.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

fn hash_bytes_sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hash_file_nofollow_exact(path: &Path, expected_len: u64) -> Option<[u8; 32]> {
    let file = open_regular_file_nofollow(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() != expected_len {
        return None;
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_CHUNK_BYTES].into_boxed_slice();
    let mut reader = file.take(expected_len.saturating_add(1));
    let mut total: u64 = 0;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        let chunk = buf.get(..n)?;
        hasher.update(chunk);
        total = total.saturating_add(u64::try_from(n).ok()?);
        if total > expected_len {
            return None;
        }
    }
    if total != expected_len {
        return None;
    }
    Some(hasher.finalize().into())
}

fn classify_non_text_overwrite_buffer(buf: &[u8], rel_path: &str) -> Option<String> {
    if let Some(utf16_bom) = detect_utf16_bom(buf) {
        return Some(format!(
            "{rel_path}: UTF-16 encoded file is not supported (convert to UTF-8 first) [{}]",
            utf16_bom.label()
        ));
    }
    if is_likely_binary(buf) {
        return Some(format!(
            "{rel_path}: Cannot overwrite binary file with text content"
        ));
    }
    None
}

fn read_overwrite_original(
    write_target_path: &Path,
    size: u64,
    rel_path: &str,
) -> Result<Vec<u8>, String> {
    if size > DEFAULT_MAX_FILE_BYTES {
        return Err(format!(
            "{rel_path}: File exceeds maximum size ({size} bytes > {DEFAULT_MAX_FILE_BYTES} bytes)"
        ));
    }
    if size > OVERWRITE_HEADER_PEEK_BYTES as u64 {
        let header = read_file_header_bytes(write_target_path, OVERWRITE_HEADER_PEEK_BYTES)
            .map_err(|e| format!("{rel_path}: {e}"))?;
        if let Some(err) = classify_non_text_overwrite_buffer(&header, rel_path) {
            return Err(err);
        }
    }
    let buffer =
        read_regular_file_nofollow_bounded(write_target_path, DEFAULT_MAX_FILE_BYTES, false)
            .map_err(|e| format!("{rel_path}: {e}"))?;
    if let Some(err) = classify_non_text_overwrite_buffer(&buffer, rel_path) {
        return Err(err);
    }
    Ok(buffer)
}

/// Returns true if any path segment targets Git internal metadata (`.git`).
#[must_use]
pub fn is_git_internal_path(file_path: &str) -> bool {
    for raw_seg in file_path.split(['/', '\\']) {
        if raw_seg.is_empty() {
            continue;
        }
        let mut seg = raw_seg.to_lowercase();
        if cfg!(windows) {
            seg = seg.trim_end_matches(['.', ' ']).to_string();
            if let Some((before_colon, _)) = seg.split_once(':') {
                seg = before_colon.trim_end_matches(['.', ' ']).to_string();
            }
        }
        if seg == ".git" {
            return true;
        }
    }
    false
}

/// Returns true if `target_path` lies within (or equals) `base_dir`.
#[must_use]
pub fn is_path_within_dir(target_path: &Path, base_dir: &Path) -> bool {
    let norm_base = resolve_path(&base_dir.to_string_lossy(), None);
    let norm_target = resolve_path(&target_path.to_string_lossy(), None);
    let rel = if cfg!(windows) {
        let b = PathBuf::from(norm_base.to_string_lossy().to_lowercase());
        let t = PathBuf::from(norm_target.to_string_lossy().to_lowercase());
        relative_path(&b, &t)
    } else {
        relative_path(&norm_base, &norm_target)
    };
    let rel_str = rel.to_string_lossy();
    if rel_str.is_empty() {
        return true;
    }
    if rel.is_absolute() || rel_str == ".." {
        return false;
    }
    let sep = std::path::MAIN_SEPARATOR;
    !rel_str.starts_with(&format!("..{sep}")) && !rel_str.starts_with("../")
}

fn is_outside_cwd_write_allowed() -> bool {
    let raw = if cfg!(windows) {
        std::env::vars()
            .find(|(k, _)| k.eq_ignore_ascii_case("AGY_FAST_ALLOW_OUTSIDE_CWD"))
            .map(|(_, v)| v)
    } else {
        std::env::var("AGY_FAST_ALLOW_OUTSIDE_CWD").ok()
    };
    let norm = raw.as_deref().map_or("", js_trim).to_ascii_lowercase();
    matches!(norm.as_str(), "1" | "true" | "yes" | "on")
}

fn canonicalize_target_path(abs_path: &Path) -> PathBuf {
    if let Ok(real) = fs::canonicalize(abs_path) {
        return real;
    }
    let mut trailing: Vec<std::ffi::OsString> = Vec::new();
    let mut current = abs_path.to_path_buf();
    loop {
        let Some(parent) = current.parent() else {
            return abs_path.to_path_buf();
        };
        if parent == current {
            return abs_path.to_path_buf();
        }
        if let Some(name) = current.file_name() {
            trailing.push(name.to_os_string());
        }
        current = parent.to_path_buf();
        if let Ok(mut real_ancestor) = fs::canonicalize(&current) {
            for seg in trailing.into_iter().rev() {
                real_ancestor.push(seg);
            }
            return real_ancestor;
        }
    }
}

fn find_missing_ancestor_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut current = resolve_path(&dir.to_string_lossy(), None);
    loop {
        match fs::symlink_metadata(&current) {
            Err(err) if err.kind() == ErrorKind::NotFound => {
                missing.push(current.clone());
                let Some(parent) = current.parent() else {
                    break;
                };
                if parent == current {
                    break;
                }
                current = parent.to_path_buf();
            }
            Ok(_) | Err(_) => break,
        }
    }
    missing
}

#[cfg(unix)]
fn apply_file_mode(file: &File, mode: u32) -> Result<(), std::io::Error> {
    use std::os::unix::fs::PermissionsExt;
    if file.metadata().ok().map(|meta| metadata_mode(&meta)) != Some(mode) {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches unix apply_file_mode signature"
)]
fn apply_file_mode(_file: &File, _mode: u32) -> Result<(), std::io::Error> {
    Ok(())
}

fn write_staged_temp_file(
    dir: &Path,
    bytes: &[u8],
    mode: Option<u32>,
) -> Result<tempfile::TempPath, std::io::Error> {
    let named = tempfile::Builder::new()
        .prefix(".agy-edit-")
        .make_in(dir, |path| {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            if let Some(m) = mode {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(m);
            }
            opts.open(path)
        })?;
    let (file, temp_path) = named.into_parts();
    {
        let mut file = file;
        file.write_all(bytes)?;
        if let Some(m) = mode {
            apply_file_mode(&file, m)?;
        }
    }
    Ok(temp_path)
}

fn open_write_nofollow(path: &Path, mode: Option<u32>) -> Result<File, std::io::Error> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed());
        if let Some(m) = mode {
            opts.mode(m);
        }
    }
    #[cfg(not(unix))]
    let _ = mode;
    opts.open(path)
}

#[cfg(unix)]
fn metadata_mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn metadata_mode(_meta: &fs::Metadata) -> u32 {
    0o644
}

#[cfg(unix)]
fn restore_symlink(target: &Path, link_path: &Path) -> Result<(), std::io::Error> {
    std::os::unix::fs::symlink(target, link_path)
}

#[cfg(not(unix))]
fn restore_symlink(_target: &Path, _link_path: &Path) -> Result<(), std::io::Error> {
    Err(std::io::Error::new(
        ErrorKind::Unsupported,
        "symlink restoration unsupported on this platform",
    ))
}

fn write_bytes_with_fallback(
    target: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    allow_replace_symlink: bool,
    disallow_dir_set: Option<&HashSet<PathBuf>>,
    on_started_mutation: &mut dyn FnMut(),
) -> Result<(), std::io::Error> {
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp_path = write_staged_temp_file(dir, bytes, mode)?;
    if let Err(persist_err) = tmp_path.persist(target) {
        let rename_err = persist_err.error;
        drop(persist_err.path);
        if disallow_dir_set.is_some_and(|s| s.contains(target)) {
            return Err(rename_err);
        }
        if allow_replace_symlink {
            match fs::remove_file(target) {
                Ok(()) => on_started_mutation(),
                Err(rm_err) if rm_err.kind() == ErrorKind::NotFound => {}
                Err(rm_err) => return Err(rm_err),
            }
        } else {
            match fs::symlink_metadata(target) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(std::io::Error::new(
                        ErrorKind::InvalidInput,
                        "refusing to overwrite unexpected symlink on rename fallback",
                    ));
                }
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        let mut file = open_write_nofollow(target, mode)?;
        on_started_mutation();
        file.write_all(bytes)?;
        if let Some(m) = mode {
            let _ = apply_file_mode(&file, m);
        }
    } else {
        on_started_mutation();
    }
    Ok(())
}

fn write_planned_files(plans: &[PlannedWrite]) -> Result<(), String> {
    let mut written: Vec<usize> = Vec::new();
    let mut created_dirs: Vec<PathBuf> = Vec::new();
    let mut created_dir_set: HashSet<PathBuf> = HashSet::new();

    let write_res: Result<(), std::io::Error> = (|| {
        for (idx, plan) in plans.iter().enumerate() {
            if plan.is_no_op {
                continue;
            }
            let target = &plan.write_target_path;
            let dir = target
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let missing_dirs = find_missing_ancestor_dirs(dir);
            for d in missing_dirs.into_iter().rev() {
                if created_dir_set.insert(d.clone()) {
                    created_dirs.push(d);
                }
            }
            fs::create_dir_all(dir)?;
            let mut pushed = false;
            write_bytes_with_fallback(
                target,
                plan.new_content.as_bytes(),
                plan.original_mode,
                plan.original_symlink_target.is_some(),
                Some(&created_dir_set),
                &mut || {
                    if !pushed {
                        written.push(idx);
                        pushed = true;
                    }
                },
            )?;
        }
        Ok(())
    })();

    let Err(err) = write_res else {
        return Ok(());
    };

    let mut rollback_failures: Vec<String> = Vec::new();
    for &idx in written.iter().rev() {
        let Some(item) = plans.get(idx) else {
            continue;
        };
        let target = &item.write_target_path;
        let rb_res: Result<(), std::io::Error> =
            if let Some(ref sym_target) = item.original_symlink_target {
                let _ = fs::remove_file(target);
                restore_symlink(sym_target, target)
            } else if item.existed {
                if let Some(ref orig_buf) = item.original_buffer {
                    write_bytes_with_fallback(
                        target,
                        orig_buf,
                        item.original_mode,
                        false,
                        None,
                        &mut || {},
                    )
                } else {
                    Ok(())
                }
            } else {
                match fs::remove_file(target) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                }
            };
        if let Err(rb_err) = rb_res {
            rollback_failures.push(format!("{}: {rb_err}", item.rel_path));
        }
    }

    for d in created_dirs.iter().rev() {
        if let Err(cleanup_err) = fs::remove_dir(d)
            && cleanup_err.kind() != ErrorKind::NotFound
        {
            rollback_failures.push(format!("{}: {cleanup_err}", d.display()));
        }
    }

    let message = err.to_string();
    if !rollback_failures.is_empty() {
        let mut bullets = Vec::with_capacity(rollback_failures.len() + 1);
        bullets.push(format!("Original write error: {message}"));
        bullets.extend(rollback_failures);
        return Err(format_error_bullets_within_bytes(
            "Write failed (rollback incomplete; inspect affected files before retrying):",
            &bullets,
            DEFAULT_INLINE_MAX_BYTES,
        ));
    }
    Err(format!("Write failed (changes rolled back): {message}"))
}

fn commit_planned_writes_sync(plans: &[PlannedWrite]) -> Result<(), String> {
    for plan in plans {
        if plan.is_no_op {
            continue;
        }
        let target = &plan.write_target_path;
        let current = match fs::symlink_metadata(target) {
            Ok(meta) => Some(meta),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        };
        let matches = if let Some(ref orig_sym) = plan.original_symlink_target {
            current.as_ref().is_some_and(|m| m.file_type().is_symlink())
                && fs::read_link(target).ok().as_ref() == Some(orig_sym)
        } else if !plan.existed {
            current.is_none()
        } else if let (Some(meta), Some(orig_buf)) =
            (current.as_ref(), plan.original_buffer.as_ref())
            && !meta.file_type().is_symlink()
            && meta.is_file()
            && let Ok(expected_len) = u64::try_from(orig_buf.len())
        {
            meta.len() == expected_len
                && expected_len <= DEFAULT_MAX_FILE_BYTES
                && hash_file_nofollow_exact(target, expected_len)
                    == Some(hash_bytes_sha256(orig_buf))
        } else {
            false
        };
        if !matches {
            return Err(format!(
                "Edit conflict: {} changed after planning; re-read and retry",
                plan.rel_path
            ));
        }
    }

    write_planned_files(plans)
}

async fn commit_planned_writes(plans: Vec<PlannedWrite>) -> Result<Vec<PlannedWrite>, String> {
    let _guard = PENDING_EDIT_COMMIT.lock().await;
    let plans = tokio::task::spawn_blocking(move || {
        commit_planned_writes_sync(&plans)?;
        Ok::<Vec<PlannedWrite>, String>(plans)
    })
    .await
    .map_err(|err| format!("Write failed (commit task panicked or cancelled): {err}"))??;

    let mut affected_paths: Vec<PathBuf> = Vec::new();
    let mut created_any = false;
    for plan in &plans {
        if plan.is_no_op {
            continue;
        }
        affected_paths.push(plan.abs_path.clone());
        if plan.write_target_path != plan.abs_path {
            affected_paths.push(plan.write_target_path.clone());
        }
        if plan.created {
            created_any = true;
        }
    }
    if !affected_paths.is_empty() {
        invalidate_caches_after_write(&affected_paths, created_any);
    }
    Ok(plans)
}

fn resolve_hunk_field_with_aliases<'a>(
    raw_hunk: &'a Map<String, Value>,
    canonical_key: &str,
    alias_keys: &[&str],
) -> Result<Option<&'a Value>, String> {
    let present_aliases: Vec<&str> = alias_keys
        .iter()
        .copied()
        .filter(|k| raw_hunk.contains_key(*k))
        .collect();

    if let Some(canonical_val) = raw_hunk.get(canonical_key) {
        for alias_key in present_aliases {
            if raw_hunk.get(alias_key) != Some(canonical_val) {
                return Err(format!(
                    "conflicting '{canonical_key}' and alias '{alias_key}' (values differ; omit the alias or make them identical)"
                ));
            }
        }
        return Ok(Some(canonical_val));
    }

    let Some(&first_key) = present_aliases.first() else {
        return Ok(None);
    };
    let first_val = raw_hunk.get(first_key);
    for &other_key in present_aliases.iter().skip(1) {
        if raw_hunk.get(other_key) != first_val {
            return Err(format!(
                "conflicting aliases '{first_key}' and '{other_key}' (values differ; use '{canonical_key}')"
            ));
        }
    }
    Ok(first_val)
}

fn normalize_edit_hunk(raw_hunk: &Map<String, Value>) -> Result<NormalizedHunk, Vec<String>> {
    let target_res =
        resolve_hunk_field_with_aliases(raw_hunk, "target", &["oldText", "old_string"]);
    let replacement_res =
        resolve_hunk_field_with_aliases(raw_hunk, "replacement", &["newText", "new_string"]);
    let mut errors = Vec::new();
    let target = match target_res {
        Ok(v) => v.cloned(),
        Err(e) => {
            errors.push(e);
            None
        }
    };
    let replacement = match replacement_res {
        Ok(v) => v.cloned(),
        Err(e) => {
            errors.push(e);
            None
        }
    };
    let replace_all = match raw_hunk.get("replaceAll").filter(|v| !v.is_null()) {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            errors.push("'replaceAll' must be a boolean".to_string());
            false
        }
    };
    if !errors.is_empty() {
        return Err(errors);
    }
    let start_line = raw_hunk.get("startLine").filter(|v| !v.is_null()).cloned();
    let end_line = raw_hunk.get("endLine").filter(|v| !v.is_null()).cloned();
    Ok(NormalizedHunk {
        target,
        replacement,
        start_line,
        end_line,
        replace_all,
    })
}

fn format_error_bullets_within_bytes(heading: &str, errors: &[String], max_bytes: usize) -> String {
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

fn format_applied_count_phrase(total_count: usize, no_op_count: usize, dry_run: bool) -> String {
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

fn format_applied_summary_compact(total_count: usize, no_op_count: usize, dry_run: bool) -> String {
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

fn compact_summary_lines_to_bytes(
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
fn format_best_effort_partial_result(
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

fn format_exit_failure_label(exit_code: Option<i32>, signal: Option<&str>) -> String {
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

fn truncate_head_tail_with_byte_notice(text: &str, max_bytes: usize) -> String {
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

struct NormalizedFileEdit {
    path: Option<String>,
    hunks: Option<Vec<NormalizedHunk>>,
    create: Option<String>,
    overwrite: Option<bool>,
    hunk_alias_errors: Vec<(usize, String)>,
    entry_errors: Vec<String>,
}

fn path_merge_key(path: &Path) -> String {
    let s = path.to_string_lossy();
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        s.to_lowercase()
    } else {
        s.into_owned()
    }
}

#[cfg(unix)]
fn regular_file_dev_ino(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    Some((meta.dev(), meta.ino()))
}

struct MergedFileEdit {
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

        normalized_edits.push(NormalizedFileEdit {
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
        let mut merged_by_path: IndexMap<String, MergedFileEdit> = IndexMap::new();
        #[cfg(unix)]
        let mut dev_ino_to_key: HashMap<(u64, u64), String> = HashMap::new();
        let mut validation_errors: Vec<String> = Vec::new();

        for (i, entry) in normalized_edits.into_iter().enumerate() {
            let Some(ref path_str) = entry.path else {
                validation_errors.push(format!("edits[{i}]: 'path' must be a non-empty string"));
                for msg in entry.entry_errors {
                    validation_errors.push(format!("edits[{i}]: {msg}"));
                }
                for (h_idx, msg) in entry.hunk_alias_errors {
                    validation_errors.push(format!("edits[{i}] hunk #{}: {msg}", h_idx + 1));
                }
                continue;
            };
            if js_trim(path_str).is_empty() {
                validation_errors.push(format!("edits[{i}]: 'path' must be a non-empty string"));
                for msg in entry.entry_errors {
                    validation_errors.push(format!("edits[{i}]: {msg}"));
                }
                for (h_idx, msg) in entry.hunk_alias_errors {
                    validation_errors.push(format!("edits[{i}] hunk #{}: {msg}", h_idx + 1));
                }
                continue;
            }

            let abs_path = resolve_path(path_str, Some(&base_cwd_plan));
            let write_target_path = canonicalize_target_path(&abs_path);
            let rel_path = rel_display_path(&base_cwd_plan, &abs_path);

            if !entry.entry_errors.is_empty() {
                for msg in entry.entry_errors {
                    validation_errors.push(format!("{rel_path}: {msg}"));
                }
                continue;
            }
            if !entry.hunk_alias_errors.is_empty() {
                for (h_idx, msg) in entry.hunk_alias_errors {
                    validation_errors.push(format!("{rel_path} hunk #{}: {msg}", h_idx + 1));
                }
                continue;
            }
            if !allow_outside_cwd
                && (!is_path_within_dir(&abs_path, &base_cwd_plan)
                    || !is_path_within_dir(&write_target_path, &canonical_base_cwd_plan))
            {
                validation_errors.push(format!(
                    "{rel_path}: refusing to write outside workspace cwd ({}). Pass the target project's 'cwd' explicitly, or set AGY_FAST_ALLOW_OUTSIDE_CWD=1 if cross-workspace writes are intentional",
                    base_cwd_plan.display()
                ));
                continue;
            }
            if is_git_internal_path(&abs_path.to_string_lossy())
                || is_git_internal_path(&write_target_path.to_string_lossy())
            {
                validation_errors.push(format!(
                    "{rel_path}: refusing to modify Git internal metadata path (.git)"
                ));
                continue;
            }

            let has_create = entry.create.is_some();
            let has_hunks = entry.hunks.as_ref().is_some_and(|h| !h.is_empty());
            if !has_create && !has_hunks {
                validation_errors.push(format!(
                    "{rel_path}: must specify either non-empty 'hunks' or 'create'"
                ));
                continue;
            }
            if has_create && has_hunks {
                validation_errors.push(format!(
                    "{rel_path}: cannot specify both 'create' and 'hunks' on the same entry"
                ));
                continue;
            }

            let mut merge_key = path_merge_key(&write_target_path);
            #[cfg(unix)]
            let file_dev_ino = regular_file_dev_ino(&write_target_path);
            #[cfg(unix)]
            if let Some(di) = file_dev_ino
                && let Some(existing_key) = dev_ino_to_key.get(&di)
            {
                merge_key.clone_from(existing_key);
            }

            if let Some(existing) = merged_by_path.get_mut(&merge_key) {
                if has_create || existing.create.is_some() {
                    validation_errors.push(format!(
                        "{rel_path}: duplicate entries cannot mix 'create' with other edits"
                    ));
                    continue;
                }
                if let Some(new_hunks) = entry.hunks {
                    existing.hunks.extend(new_hunks);
                }
            } else {
                #[cfg(unix)]
                if let Some(di) = file_dev_ino {
                    dev_ino_to_key.insert(di, merge_key.clone());
                }
                merged_by_path.insert(
                    merge_key,
                    MergedFileEdit {
                        abs_path,
                        write_target_path,
                        rel_path,
                        create: entry.create,
                        overwrite: entry.overwrite.unwrap_or(false),
                        hunks: entry.hunks.unwrap_or_default(),
                    },
                );
            }
        }

        if !validation_errors.is_empty() {
            return (Vec::new(), validation_errors, true, 0usize);
        }

        // Phase 1: validate and plan every file in memory
        let mut plans: Vec<PlannedWrite> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        for item in merged_by_path.values() {
            if let Some(ref create_text) = item.create {
                let mut exists = false;
                let mut original_buffer: Option<Vec<u8>> = None;
                let mut original_mode: Option<u32> = None;
                let mut original_symlink_target: Option<PathBuf> = None;

                match fs::symlink_metadata(&item.write_target_path) {
                    Ok(lst) if lst.file_type().is_symlink() => {
                        match fs::metadata(&item.write_target_path) {
                            Ok(st) => {
                                if st.is_dir() {
                                    errors.push(format!(
                                        "{}: target path is a directory",
                                        item.rel_path
                                    ));
                                    continue;
                                }
                                exists = true;
                                if !item.overwrite {
                                    errors.push(format!(
                                        "{}: file already exists (set overwrite: true to replace it)",
                                        item.rel_path
                                    ));
                                    continue;
                                }
                                original_mode = Some(metadata_mode(&st));
                                match read_overwrite_original(
                                    &item.write_target_path,
                                    st.len(),
                                    &item.rel_path,
                                ) {
                                    Ok(buf) => original_buffer = Some(buf),
                                    Err(err) => {
                                        errors.push(err);
                                        continue;
                                    }
                                }
                            }
                            Err(stat_err) if stat_err.kind() == ErrorKind::NotFound => {
                                exists = true;
                                if !item.overwrite {
                                    errors.push(format!(
                                        "{}: dangling symlink already exists (set overwrite: true to replace it)",
                                        item.rel_path
                                    ));
                                    continue;
                                }
                                match fs::read_link(&item.write_target_path) {
                                    Ok(target) => original_symlink_target = Some(target),
                                    Err(e) => {
                                        errors.push(format!("{}: {e}", item.rel_path));
                                        continue;
                                    }
                                }
                            }
                            Err(stat_err) => {
                                errors.push(format!("{}: {stat_err}", item.rel_path));
                                continue;
                            }
                        }
                    }
                    Ok(_) => match fs::metadata(&item.write_target_path) {
                        Ok(st) => {
                            if st.is_dir() {
                                errors.push(format!("{}: target path is a directory", item.rel_path));
                                continue;
                            }
                            exists = true;
                            if !item.overwrite {
                                errors.push(format!(
                                    "{}: file already exists (set overwrite: true to replace it)",
                                    item.rel_path
                                ));
                                continue;
                            }
                            original_mode = Some(metadata_mode(&st));
                            match read_overwrite_original(
                                &item.write_target_path,
                                st.len(),
                                &item.rel_path,
                            ) {
                                Ok(buf) => original_buffer = Some(buf),
                                Err(err) => {
                                    errors.push(err);
                                    continue;
                                }
                            }
                        }
                        Err(e) => {
                            errors.push(format!("{}: {e}", item.rel_path));
                            continue;
                        }
                    },
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => {
                        errors.push(format!("{}: {e}", item.rel_path));
                        continue;
                    }
                }

                let original_had_bom = original_buffer.as_deref().is_some_and(has_utf8_bom);
                let old_lines = original_buffer.as_deref().map_or(0, |buf| {
                    if let Ok(decoded) = decode_text_buffer(
                        buf,
                        &DecodeTextBufferOptions {
                            decode_utf16: false,
                            allow_legacy_encoding: true,
                            file_path: Some(&item.rel_path),
                        },
                    ) {
                        count_lines(&decoded.content)
                    } else {
                        let payload = if original_had_bom {
                            buf.get(3..).unwrap_or(&[])
                        } else {
                            buf
                        };
                        count_lines(&String::from_utf8_lossy(payload))
                    }
                });
                let new_content = if original_had_bom && !create_text.starts_with('\u{feff}') {
                    format!("\u{feff}{create_text}")
                } else {
                    create_text.clone()
                };
                let is_no_op = exists
                    && original_symlink_target.is_none()
                    && original_buffer.as_deref() == Some(new_content.as_bytes());
                let create_body = create_text.strip_prefix('\u{feff}').unwrap_or(create_text);
                let new_lines = count_lines(create_body);
                let diff_text = if include_diff && !is_no_op {
                    let norm_body = create_body.replace("\r\n", "\n");
                    let d = build_compact_diff_for_create(
                        &item.rel_path,
                        original_buffer.as_deref(),
                        &norm_body,
                        exists,
                    );
                    (!d.is_empty()).then_some(d)
                } else {
                    None
                };
                let line_delta = if is_no_op {
                    0
                } else {
                    isize::try_from(new_lines).unwrap_or(0)
                        - isize::try_from(old_lines).unwrap_or(0)
                };
                plans.push(PlannedWrite {
                    abs_path: item.abs_path.clone(),
                    write_target_path: item.write_target_path.clone(),
                    rel_path: item.rel_path.clone(),
                    existed: exists,
                    original_buffer,
                    original_mode,
                    original_symlink_target,
                    new_content,
                    hunk_count: 1,
                    line_delta,
                    created: !exists,
                    is_no_op,
                    shifted_hunks: Vec::new(),
                    diff_text,
                });
                continue;
            }

            // Existing file hunks
            if let Err(err) = fs::metadata(&item.write_target_path) {
                let (msg, is_enoent) = format_io_stat_error(&err, &item.write_target_path);
                let hint = if is_enoent {
                    format_did_you_mean_suffix_sync(&item.abs_path, &base_cwd_plan, false)
                } else {
                    String::new()
                };
                errors.push(format!("{}: {msg}{hint}", item.rel_path));
                continue;
            }
            let file_data = match read_text_file_sync(
                &item.write_target_path,
                DEFAULT_MAX_FILE_BYTES,
                false,
                false,
            ) {
                Ok(d) => d,
                Err(msg) => {
                    if msg.starts_with("File is not valid UTF-8 (detected gb18030") {
                        errors.push(format!(
                            "{}: File is not valid UTF-8 (detected gb18030 / legacy encoding); refusing to modify to prevent silent encoding corruption (convert to UTF-8 first or rewrite the whole file with create + overwrite: true)",
                            item.rel_path
                        ));
                    } else if msg.starts_with("File is not valid UTF-8") {
                        errors.push(format!(
                            "{}: file is not valid UTF-8 (hunk edits would corrupt non-UTF-8 bytes; convert to UTF-8 first or rewrite the whole file with create + overwrite: true)",
                            item.rel_path
                        ));
                    } else {
                        errors.push(format!("{}: {msg}", item.rel_path));
                    }
                    continue;
                }
            };
            if std::str::from_utf8(&file_data.raw_buffer).is_err() {
                errors.push(format!(
                    "{}: file is not valid UTF-8 (hunk edits would corrupt non-UTF-8 bytes; convert to UTF-8 first or rewrite the whole file with create + overwrite: true)",
                    item.rel_path
                ));
                continue;
            }

            let normalized_original = file_data.content.replace("\r\n", "\n");
            let planned =
                plan_hunks_for_content(&normalized_original, &item.hunks, &item.rel_path);
            if !planned.errors.is_empty() {
                errors.extend(planned.errors);
                continue;
            }

            let normalized_unchanged = planned.new_normalized == normalized_original;
            let mut new_content = String::new();
            let mut is_no_op = normalized_unchanged;
            if !normalized_unchanged {
                let final_content = if file_data.mixed_eol {
                    apply_spans_preserving_mixed_eol(
                        &file_data.content,
                        &planned.spans,
                        file_data.eol,
                    )
                } else if file_data.eol == "\r\n" {
                    planned.new_normalized.replace('\n', "\r\n")
                } else {
                    planned.new_normalized.clone()
                };
                new_content = if file_data.has_bom && !final_content.starts_with('\u{feff}') {
                    format!("\u{feff}{final_content}")
                } else {
                    final_content
                };
                is_no_op = new_content.as_bytes() == file_data.raw_buffer.as_slice();
            }

            let line_delta = if normalized_unchanged {
                0
            } else {
                isize::try_from(count_lines(&planned.new_normalized)).unwrap_or(0)
                    - isize::try_from(count_lines(&normalized_original)).unwrap_or(0)
            };
            let diff_text = if include_diff && !is_no_op {
                let d = build_compact_diff_for_hunk_plans(
                    &item.rel_path,
                    &normalized_original,
                    &planned.spans,
                );
                (!d.is_empty()).then_some(d)
            } else {
                None
            };

            plans.push(PlannedWrite {
                abs_path: item.abs_path.clone(),
                write_target_path: item.write_target_path.clone(),
                rel_path: item.rel_path.clone(),
                existed: true,
                original_buffer: Some(file_data.raw_buffer),
                original_mode: Some(file_data.mode),
                original_symlink_target: None,
                new_content,
                hunk_count: planned.applied_matches,
                line_delta,
                created: false,
                is_no_op,
                shifted_hunks: planned.shifted_hunks,
                diff_text,
            });
        }
        (plans, errors, false, merged_by_path.len())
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

    // Phase 2: write valid planned files (unless dryRun)
    if !dry_run {
        match commit_planned_writes(plans).await {
            Ok(committed) => plans = committed,
            Err(err_msg) => {
                return McpToolResult {
                    text: truncate_with_byte_notice(&err_msg, DEFAULT_INLINE_MAX_BYTES),
                    is_error: true,
                };
            }
        }
    }

    let summary_lines: Vec<String> = plans
        .iter()
        .map(|p| {
            if p.is_no_op {
                return format!(
                    "- {}: unchanged (no-op: replacement identical to target)",
                    p.rel_path
                );
            }
            let delta_str = if p.line_delta >= 0 {
                format!("+{}", p.line_delta)
            } else {
                p.line_delta.to_string()
            };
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
            format!("- {}: {action}, lines {delta_str}", p.rel_path)
        })
        .collect();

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

    // Phase 3: optional inline verify
    if !dry_run && let Some(ref verify_spec) = validated_verify {
        let verify_cwd = match verify_spec.cwd.as_deref() {
            Some(c) if !c.is_empty() => resolve_path(c, Some(&base_cwd)),
            _ => base_cwd.clone(),
        };
        let raw_timeout_sec = verify_spec
            .timeout_sec
            .or_else(|| parse_optional_f64(args.get("verifyTimeoutSec").filter(|v| !v.is_null())))
            .unwrap_or(60.0);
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

        let raw_max_verify_chars = args
            .get("maxVerifyChars")
            .filter(|v| !v.is_null())
            .map_or(4000.0, js_to_f64);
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
        let res = run_shell_command_async(&verify_spec.command, &exec_opts).await;

        let status = if res.timed_out {
            "TIMEOUT".to_string()
        } else if res.error.is_some() {
            "ERROR".to_string()
        } else if res.exit_code == Some(0) {
            "PASS".to_string()
        } else {
            format!(
                "FAIL ({})",
                format_exit_failure_label(res.exit_code, res.signal.as_deref())
            )
        };
        let verify_prefix = format!(
            "\n\nVerify [{status} in {}ms] `{}`:\n",
            res.duration_ms, verify_spec.command
        );

        let prepared_compact = prepare_compact_command_output(&FormatCompactCommandOutputParams {
            stdout: res.stdout.clone(),
            stderr: res.stderr.clone(),
            exit_code: res.exit_code.map(i64::from),
            signal: res.signal.clone(),
            timed_out: res.timed_out,
            error: res.error.clone(),
            max_chars: usize::MAX / 4,
        });
        let full_compact =
            render_prepared_compact_command_output(&prepared_compact, usize::MAX / 4).text;

        let verify_scoped_header = if status == "PASS" {
            header.clone()
        } else {
            format!("{header} [VERIFY {status} — fix before proceeding]")
        };
        let verify_applied_full = format!("{verify_scoped_header}\n{}", summary_lines.join("\n"));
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
                    render_prepared_compact_command_output(&prepared_compact, target_chars).text;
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
                    formatted = truncate_head_tail_with_byte_notice(&formatted, body_byte_limit);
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
            let spill_res = tokio::task::spawn_blocking(move || {
                let mut reservation = reserve_spill(&ReserveSpillOptions {
                    tool: SpillToolName::ApplyEdits,
                    raw_content: &raw_verify_spill,
                    total_max_chars: max_verify_chars.min(DEFAULT_INLINE_MAX_BYTES),
                    total_max_bytes: DEFAULT_INLINE_MAX_BYTES,
                    available_body_chars: max_verify_chars,
                    available_body_bytes: max_verify_body_bytes,
                    min_body_chars: Some(240),
                    min_body_bytes: Some(240),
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
            is_error: false,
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

    McpToolResult {
        text: truncate_with_byte_notice(&applied_full, DEFAULT_INLINE_MAX_BYTES),
        is_error: false,
    }
}
