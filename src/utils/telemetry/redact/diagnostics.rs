//! Workspace hashing, diagnostic path scrubbing, and deterministic error classification.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use regex::{Captures, Regex};
use sha2::{Digest, Sha256};

use super::scrub_secrets;
use crate::utils::utf16::slice_utf8_bytes;

pub const MAX_ERROR_SUMMARY_BYTES: usize = 160;
const WS_HASH_CACHE_CAP: usize = 64;

static WS_HASH_CACHE: LazyLock<Mutex<HashMap<PathBuf, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static ABS_PATH_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    // Older versions stopped at the first space, leaving a quoted "<path> Last/..." suffix.
    // Match all `file://` URIs before general URLs (allowing balanced `[...]` / `{...}` segments
    // like `[REDACTED]`, IPv6 `[::1]`, and URI templates `{id}` inside URIs while stopping at
    // unmatched closing/punctuation delimiters), require an opening delimiter (plus optional
    // outer quote) before quoted paths so closing quotes like `'fn()'/sub` or `"arr[0]"/"b"`
    // stay intact, and stop general URLs before punctuation delimiters so adjacent paths still
    // scrub.
    Regex::new(&format!(
        concat!(
            r#"(?P<single>(?:^|[\s(=:\[,;{{<])["`]?'){root}[^']*"#,
            r#"|(?P<double>(?:^|[\s(=:\[,;{{<])['`]?"){root}[^"]*"#,
            r#"|(?P<tick>(?:^|[\s(=:\[,;{{<])['"]?`){root}[^`]*"#,
            r#"|(?P<file>(?i:file://)){uri_body}"#,
            r#"|(?P<url>[a-zA-Z][a-zA-Z0-9+.-]*://{uri_body})"#,
            r#"|(?P<lead>^|[\s"'`(=:\[,;)\]{{}}<>])/+(?:Users|home|Volumes|private|var|tmp|etc|opt|root|mnt|srv|data)/[^\s:'",;)\]>}}]+"#,
            r#"|(?:\\\\+[?.]\\+|(?-u:\b))[A-Za-z]:(?:\\[^\s:'",;)\]>}}]+|/[^/\s:'",;)\]>}}][^\s:'",;)\]>}}]*)"#,
            r#"|\\\\+[^\s\\:'",;)\]>}}]+\\+[^\s:'",;)\]>}}]+"#,
        ),
        root = r"(?:<path>|(?i:file://)|/|[A-Za-z]:[/\\]|\\\\)",
        uri_body = r#"(?:<path>|\[[^\s"'`,;)\[\]{}<>]*\]|\{[^\s"'`,;)\[\]{}<>]*\}|[^\s"'`,;)\[\]{}<>])+"#,
    ))
    .ok()
});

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
///
/// - For Markdown section outputs starting with `"## "` (`batch_search`, `quick_outline`,
///   `read_slices`), prefer the first `ERROR:`/`Error:` or `--- ... NOT FOUND ---` line so
///   telemetry keeps the failure cause instead of leaking search patterns.
/// - For `run_checks` outputs starting with `"Checks: "`, append the first `ERROR:`/`Error:` or
///   failing `## [FAIL`, `## [TIMEOUT` or `## [ERROR` section heading.
/// - For generic wrapper headings ending in `:` (such as `apply_edits`), append the first `- `
///   failure bullet.
fn extract_summary_line(raw: &str) -> Cow<'_, str> {
    let mut non_empty = raw.lines().map(str::trim).filter(|line| !line.is_empty());
    let Some(first_line) = non_empty.next() else {
        return Cow::Borrowed("");
    };
    if first_line.starts_with("## ") {
        for line in non_empty {
            if line.starts_with("Example:")
                || line.starts_with("Closest match near line ")
                || line.starts_with("Applied:")
            {
                break;
            }
            if line.starts_with("ERROR:")
                || line.starts_with("Error:")
                || (line.starts_with("--- ")
                    && line.ends_with(" ---")
                    && line.contains("NOT FOUND"))
            {
                return Cow::Borrowed(line);
            }
        }
    } else if first_line.starts_with("Checks: ") {
        for line in non_empty {
            if line.starts_with("Example:") || line.starts_with("Closest match near line ") {
                break;
            }
            if line.starts_with("ERROR:")
                || line.starts_with("Error:")
                || line.starts_with("## [FAIL")
                || line.starts_with("## [TIMEOUT")
                || line.starts_with("## [ERROR")
            {
                return Cow::Owned(format!("{first_line} | {line}"));
            }
        }
    } else if first_line.ends_with(':') {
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

#[cfg(test)]
thread_local! {
    pub(crate) static DIAGNOSTIC_SCRUBS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Scrub secrets and absolute filesystem paths from a short diagnostic line, bounding
/// the result to [`MAX_ERROR_SUMMARY_BYTES`] UTF-8 bytes with single-line whitespace.
#[must_use]
pub fn sanitize_diagnostic_summary(raw: &str) -> String {
    #[cfg(test)]
    DIAGNOSTIC_SCRUBS.set(DIAGNOSTIC_SCRUBS.get() + 1);
    let headline = extract_summary_line(raw);
    if headline.is_empty() {
        return String::new();
    }
    let scrubbed = scrub_secrets(&headline);
    let path_free = match ABS_PATH_RE.as_ref() {
        Some(re) => re.replace_all(&scrubbed, |caps: &Captures<'_>| {
            if let Some(url) = caps.name("url") {
                return url.as_str().to_owned();
            }
            let prefix = caps
                .iter()
                .skip(1)
                .flatten()
                .next()
                .map_or("", |m| m.as_str());
            format!("{prefix}<path>")
        }),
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

/// The words with which `arg_validation` reports arguments that the host damaged.
const HOST_CORRUPTION_MARKER: &str = "nested argument serialization corruption";

fn is_outside_cwd_error(diag_lower: &str) -> bool {
    diag_lower.contains("outside workspace cwd")
        || diag_lower.contains("refusing to write outside")
        || diag_lower.contains("escapes workspace cwd")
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
    // Rejected arguments never ran. Words such as `timeoutSec` name a field.
    let is_rejected_input = lower.starts_with("validation failed");
    // Only the headline counts, because the lines after it name files.
    let is_host_corruption = is_rejected_input
        && lower
            .lines()
            .next()
            .is_some_and(|headline| headline.contains(HOST_CORRUPTION_MARKER));
    let code = if corrupted_args || is_host_corruption {
        "corrupted_host_args"
    } else if rollback_triggered || is_write_failure {
        "rollback_triggered"
    } else if let Some(code) = super::super::diagnostics::known_failure(tool, &lower) {
        code
    } else if is_rejected_input && !is_edit && is_outside_cwd_error(&lower) {
        "outside_cwd"
    } else if is_rejected_input && !is_edit && is_symlink_blocked_error(&lower) {
        "symlink_blocked"
    } else if is_cli_parse_error || is_rejected_input {
        "protocol_error"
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
    } else if lower.contains("rolled back") || lower.contains("rollback") {
        "rollback_triggered"
    } else if is_outside_cwd_error(&lower) {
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
    diagnostic(code, output_text)
}

pub(in super::super) fn diagnostic(
    code: &str,
    output_text: &str,
) -> (Option<String>, Option<String>) {
    let summary = sanitize_diagnostic_summary(output_text);
    (
        Some(code.to_owned()),
        (!summary.is_empty()).then_some(summary),
    )
}
