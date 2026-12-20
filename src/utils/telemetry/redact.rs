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

/// Scrub secrets and absolute filesystem paths from a short diagnostic line, bounding
/// the result to [`MAX_ERROR_SUMMARY_BYTES`] UTF-8 bytes with single-line whitespace.
#[must_use]
pub fn sanitize_diagnostic_summary(raw: &str) -> String {
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first_line.is_empty() {
        return String::new();
    }
    let scrubbed = scrub_secrets(first_line);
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
    let lower = output_text.to_ascii_lowercase();
    let code = if corrupted_args
        || lower.contains("corrupted")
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
    } else if lower.contains("symlink") || lower.contains("escapes workspace") {
        "symlink_blocked"
    } else if lower.contains("outside workspace cwd") || lower.contains("refusing to write outside")
    {
        "outside_cwd"
    } else if tool == "apply_edits"
        && (lower.contains("not found")
            || lower.contains("multiple matches")
            || lower.contains("overlapping")
            || lower.contains("hunk #"))
    {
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
