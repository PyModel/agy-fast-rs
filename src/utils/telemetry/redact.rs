//! Secret redaction, workspace hashing, and deterministic error classification for local telemetry.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use sha2::{Digest, Sha256};

use crate::utils::utf16::slice_utf8_bytes;

pub const MAX_ERROR_SUMMARY_BYTES: usize = 160;
const WS_HASH_CACHE_CAP: usize = 64;

static WS_HASH_CACHE: LazyLock<Mutex<HashMap<PathBuf, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static SECRET_TOKEN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?-u:\b)(?:",
        r"gh[pousr]_[A-Za-z0-9]{20,}",
        r"|github_pat_[A-Za-z0-9_]{20,}",
        r"|sk-(?:proj-|ant-|live-|test-)?[A-Za-z0-9_-]{20,}",
        r"|(?:pk|rk)_(?:live|test)_[A-Za-z0-9]{16,}",
        r"|A(?:KIA|SIA)[0-9A-Z]{16}",
        r"|AIza[0-9A-Za-z_-]{35}",
        r"|xox[baprs]-[A-Za-z0-9-]{10,}",
        r"|eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
        r")(?-u:\b)",
    ))
    .ok()
});

static AUTH_HEADER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(?-u:\b)((?:Bearer|Basic)\s+)[A-Za-z0-9._~+/=-]{12,}").ok());

static PEM_KEY_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)",
    )
    .ok()
});

static URL_USERINFO_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(https?://)([^/\s@:]+:[^/\s@]+)@").ok());

static KV_SECRET_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?-u:\b)((?:api[_-]?key|access[_-]?token|auth[_-]?token|secret[_-]?key|password|passwd|client[_-]?secret)\s*[:=]\s*["']?)([^\s"',;}{]{8,})"#,
    )
    .ok()
});

static ABS_PATH_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"(?:/(?:Users|home|Volumes|private|var|tmp|etc|opt)/[^\s:'",;)\]]+|[A-Za-z]:\\[^\s:'",;)\]]+)"#).ok()
});

/// Scrub known credentials, bearer/basic auth headers, PEM keys, URL userinfo, and
/// secret key-value assignments from text before writing to disk.
#[must_use]
pub(crate) fn scrub_secrets(raw: &str) -> Cow<'_, str> {
    let mut current = match SECRET_TOKEN_RE.as_ref() {
        Some(re) => re.replace_all(raw, "[REDACTED]"),
        None => Cow::Borrowed(raw),
    };
    if let Some(re) = AUTH_HEADER_RE.as_ref()
        && let Cow::Owned(replaced) = re.replace_all(&current, "${1}[REDACTED]")
    {
        current = Cow::Owned(replaced);
    }
    if let Some(re) = PEM_KEY_RE.as_ref()
        && let Cow::Owned(replaced) = re.replace_all(&current, "[REDACTED_PRIVATE_KEY]")
    {
        current = Cow::Owned(replaced);
    }
    if let Some(re) = URL_USERINFO_RE.as_ref()
        && let Cow::Owned(replaced) = re.replace_all(&current, "${1}[REDACTED]@")
    {
        current = Cow::Owned(replaced);
    }
    if let Some(re) = KV_SECRET_RE.as_ref()
        && let Cow::Owned(replaced) = re.replace_all(&current, "${1}[REDACTED]")
    {
        current = Cow::Owned(replaced);
    }
    current
}

/// Produce a short, irreversible workspace identifier (`ws:<12-hex>`) from a directory path,
/// memoizing canonicalization + SHA-256 across repeated calls in the same workspace.
#[must_use]
pub fn hash_workspace(cwd: &Path) -> String {
    if let Ok(cache) = WS_HASH_CACHE.lock()
        && let Some(hit) = cache.get(cwd)
    {
        return hit.clone();
    }
    let canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let digest = hex::encode(hasher.finalize());
    let prefix = digest.get(..12).unwrap_or(&digest);
    let ws_id = format!("ws:{prefix}");
    if let Ok(mut cache) = WS_HASH_CACHE.lock() {
        if cache.len() >= WS_HASH_CACHE_CAP {
            cache.clear();
        }
        cache.insert(cwd.to_path_buf(), ws_id.clone());
    }
    ws_id
}

/// Strip embedded source-code snippets (`Closest match near line ...:` + indented body)
/// and trailing `Example:` blocks so error classification only inspects diagnostic lines
/// rather than user source identifiers (e.g., `brokenSymlink` or `fs::symlink`).
fn extract_diagnostic_text(raw: &str) -> String {
    let mut kept = Vec::new();
    let mut in_snippet = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Example:") {
            break;
        }
        if trimmed.starts_with("Closest match near line ") {
            in_snippet = true;
            continue;
        }
        if in_snippet {
            if trimmed.is_empty() || line.starts_with("  ") || line.starts_with('\t') {
                continue;
            }
            in_snippet = false;
        }
        kept.push(line);
    }
    kept.join("\n")
}

/// Extract a concise single-line summary from raw tool error output.
/// When the first line is a generic wrapper heading ending in `:` (such as
/// `"Atomic edit aborted (0 files modified):"`), append the first `- ` failure bullet
/// so telemetry retains the actual failure cause.
fn extract_summary_line(raw: &str) -> Cow<'_, str> {
    let mut non_empty = raw.lines().map(str::trim).filter(|line| !line.is_empty());
    let Some(first_line) = non_empty.next() else {
        return Cow::Borrowed("");
    };
    if first_line.ends_with(':') {
        for line in non_empty {
            if line.starts_with("Example:")
                || line.starts_with("Closest match near line ")
                || line.starts_with("Applied:")
            {
                break;
            }
            if line.starts_with("- ") {
                return Cow::Owned(format!("{first_line} {line}"));
            }
        }
    }
    Cow::Borrowed(first_line)
}

/// Scrub secrets and absolute filesystem paths from a short diagnostic line, bounding
/// the result to [`MAX_ERROR_SUMMARY_BYTES`] UTF-8 bytes with single-line whitespace.
#[must_use]
pub fn sanitize_diagnostic_summary(raw: &str) -> String {
    let headline = extract_summary_line(raw);
    if headline.is_empty() {
        return String::new();
    }
    let scrubbed = scrub_secrets(&headline);
    let path_free = match ABS_PATH_RE.as_ref() {
        Some(re) => re.replace_all(&scrubbed, "<path>"),
        None => scrubbed,
    };
    let collapsed: String = path_free.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.len() <= MAX_ERROR_SUMMARY_BYTES {
        collapsed
    } else {
        format!(
            "{}...",
            slice_utf8_bytes(&collapsed, MAX_ERROR_SUMMARY_BYTES.saturating_sub(3))
        )
    }
}

fn is_apply_edits_hunk_miss(diag_lower: &str) -> bool {
    diag_lower.contains("hunk #")
        || diag_lower.contains("target not found")
        || diag_lower.contains("not found")
        || diag_lower.contains("multiple matches")
        || diag_lower.contains("overlapping")
}

fn is_symlink_blocked_error(diag_lower: &str) -> bool {
    diag_lower.contains("refusing to follow symlink")
        || diag_lower.contains("dangling symlink")
        || diag_lower.contains("unexpected symlink")
        || diag_lower.contains("is a symlink")
        || diag_lower.contains("symlinked")
        || diag_lower.contains("escapes workspace")
}

/// Deterministically classify tool/protocol failures into a compact telemetry error code
/// plus a scrubbed short diagnostic summary.
#[must_use]
pub fn classify_error(
    tool: &str,
    output_text: &str,
    is_error: bool,
    corrupted_args: bool,
    rollback_triggered: bool,
) -> (Option<String>, Option<String>) {
    if !is_error {
        return (None, None);
    }
    let diag_text = extract_diagnostic_text(output_text);
    let lower = diag_text.to_ascii_lowercase();
    // Classify anchored CLI parser/usage diagnostics before scanning free-text keywords like
    // `timeout`, because unknown-flag errors append usage hints containing `--timeout` /
    // `--verify-timeout`.
    let is_cli_parse_error = lower.starts_with("error: unknown option")
        || lower.starts_with("error: unknown --cli command")
        || lower.starts_with("error: cannot pass ")
        || lower.starts_with("error: cannot combine ")
        || lower.starts_with("error: missing value after ")
        || lower.starts_with("error: missing file path after ")
        || lower.starts_with("error: expected integer value after ")
        || lower.starts_with("error: unexpected positional argument")
        || lower.starts_with("error: invalid ")
        || lower.starts_with("error: '--cwd' must be")
        || lower.starts_with("error: 'cwd' in json")
        || lower.starts_with("error: '--stdin' was specified");
    // These lines name a file, which can contain any of the words below.
    let is_edit = tool == "apply_edits";
    let is_write_failure = is_edit
        && (lower.starts_with("write failed (changes rolled back)")
            || lower.starts_with("write failed (rollback incomplete"));
    let is_hunk_miss = is_edit
        && lower.starts_with("atomic edit aborted")
        && lower.contains(" hunk #")
        && !lower.contains("expectedrev mismatch");
    let code = if corrupted_args {
        "corrupted_host_args"
    } else if is_cli_parse_error {
        "protocol_error"
    } else if is_write_failure {
        "rollback_triggered"
    } else if is_hunk_miss {
        "hunk_miss"
    } else if lower.contains("corrupted")
        || lower.contains("boolean/null")
        || lower.contains("json array string")
    {
        "corrupted_host_args"
    } else if lower.contains("cancelled") || lower.contains("canceled") {
        "cancelled"
    } else if lower.contains("timed out") || lower.contains("timeout") || lower.contains("deadline")
    {
        "timeout"
    } else if lower.contains("expectedrev mismatch") {
        "rev_mismatch"
    } else if rollback_triggered || lower.contains("rolled back") || lower.contains("rollback") {
        "rollback_triggered"
    } else if lower.contains("outside workspace cwd") || lower.contains("refusing to write outside")
    {
        "outside_cwd"
    } else if is_symlink_blocked_error(&lower) {
        "symlink_blocked"
    } else if tool == "apply_edits" && is_apply_edits_hunk_miss(&lower) {
        "hunk_miss"
    } else if tool == "run_checks"
        && (lower.contains("exit ")
            || lower.contains("exit code")
            || lower.contains("failed")
            || lower.contains("signal"))
    {
        "non_zero_exit"
    } else if lower.contains("invalid")
        || lower.contains("must be")
        || lower.contains("missing required")
        || lower.contains("unknown tool")
        || lower.contains("unknown option")
        || lower.contains("unknown --cli command")
        || lower.contains("cannot pass ")
    {
        "protocol_error"
    } else {
        "tool_error"
    };
    let summary = sanitize_diagnostic_summary(output_text);
    (
        Some(code.to_owned()),
        (!summary.is_empty()).then_some(summary),
    )
}
