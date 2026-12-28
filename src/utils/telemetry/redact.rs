//! Secret redaction, workspace hashing, and deterministic error classification for local telemetry.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use regex::{Captures, Regex};
use sha2::{Digest, Sha256};

use crate::utils::output_filter::normalize_terminal_output;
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

static KEY_BEGIN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").ok());

static KEY_END_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"-----END [A-Z0-9 ]*PRIVATE KEY-----").ok());

static URL_USERINFO_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)([a-z][a-z0-9+.-]*://)([^/\s@:]*:[^/\s@]+)@").ok());

static KV_SECRET_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?-u:\b)((?:api[_-]?key|access[_-]?token|auth[_-]?token|secret[_-]?key|password|passwd|client[_-]?secret)\s*[:=]\s*["']?)([^\s"',;}{]{8,})"#,
    )
    .ok()
});

/// The same names with a prefix or as a quoted key: `DB_PASSWORD`, `dbPassword`, `"password"`.
/// Ordinary code and logs hold them too, so [`is_not_a_secret`] checks the value.
static PREFIXED_SECRET_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?-u:\b)([a-z0-9_-]*(?:api[_-]?key|access[_-]?token|auth[_-]?token|secret[_-]?key|secret[_-]?access[_-]?key|password|passwd|client[_-]?secret)["']?)(\s*[:=]\s*["']?)([^\s"',;}{]{8,})"#,
    )
    .ok()
});

/// Environment variables such as `GITHUB_TOKEN=…`.
static ENV_SECRET_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"(?-u:\b)([A-Z][A-Z0-9_]*_(?:TOKEN|SECRET|PASS|PRIVATE_KEY|ACCESS_KEY)["']?)(\s*[:=]\s*["']?)([^\s"',;}{]{8,})"#,
    )
    .ok()
});

/// A type or a call, such as `Option<String>` or `std::env::var(`.
static CODE_VALUE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^&?[A-Za-z_][A-Za-z_.]*(?:::|[(<])").ok());

/// `db://host:5432?user=x@y`: the `@` belongs to the query. A password could look similar, so the text
/// must hold a port and a parameter, and `http` addresses are always redacted.
fn is_host_and_port(scheme: &str, userinfo: &str) -> bool {
    let Some((_, rest)) = userinfo.split_once(':') else {
        return false;
    };
    let query = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    !scheme.to_ascii_lowercase().starts_with("http")
        && (1..=5).contains(&(rest.len() - query.len()))
        && query.starts_with(['?', '#'])
        && query.contains('=')
}

/// Whether the text after a prefixed name is a reference, code or a message, and not the secret.
fn is_not_a_secret(separator: &str, value: &str) -> bool {
    // `reset_password::tests::sends_mail`
    if value.starts_with(':') {
        return separator == ":";
    }
    // `$OTHER_NAME`, but not a hash such as `$2b$12$…`.
    if let Some(name) = value.strip_prefix('$') {
        return name.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
            && name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    }
    if !separator.ends_with(char::is_whitespace) {
        return false;
    }
    // `test_reset_password: AssertionError`
    let is_message =
        separator.starts_with(':') && value.bytes().all(|b| b.is_ascii_alphabetic() || b == b':');
    is_message || CODE_VALUE_RE.as_ref().is_some_and(|re| re.is_match(value))
}

/// The first bytes of a key, in base64: the length and the version of the formats that OpenSSL writes,
/// or the name of the OpenSSH format. They come before the first secret byte, so a key that was cut
/// in its first line is found too.
static KEY_START_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"M[A-H][AEIMQUYcgkosw048]CAQ[AE]|MI[GH].AgE[AB]|MII[A-P]..IB[AD]|b3BlbnNzaC1r|DEK-Info: ",
    )
    .ok()
});

/// Whether key data follows a BEGIN marker. `after` holds the lines up to the next marker.
///
/// The start of a key is distinctive, so it counts at any distance. Random text counts only near the
/// marker, because hashes and tokens look similar.
pub(crate) fn key_follows<S: AsRef<str>>(after: impl IntoIterator<Item = S>) -> bool {
    /// The rest of the marker line, two headers, and some lines of a log.
    const NEAR_LINES: usize = 6;
    let mut near = 0;
    after.into_iter().any(|line| {
        let line = line.as_ref();
        if !line.trim().is_empty() {
            near += 1;
        }
        KEY_START_RE.as_ref().is_some_and(|re| re.is_match(line))
            || (near <= NEAR_LINES && has_key_data(line))
    })
}

/// Whether a line holds a run of random base64, and not only words, names, paths or a hash.
///
/// Random text changes between upper case, lower case and other characters at most positions. A name
/// such as `InvalidKeySpecException` does so at few, and a hash has one case only.
fn has_key_data(line: &str) -> bool {
    const MIN_RUN: usize = 20;
    let class = |b: u8| match b {
        b'A'..=b'Z' => 0,
        b'a'..=b'z' => 1,
        _ => 2,
    };
    line.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '+' | '/' | '='))
        .filter(|run| run.len() >= MIN_RUN)
        .any(|run| {
            // A path has many slashes, and random text has few.
            let classes: Vec<u8> = run.bytes().filter(|b| *b != b'/').map(class).collect();
            let changes = classes.windows(2).filter(|w| w.first() != w.last()).count();
            classes.contains(&0) && classes.contains(&1) && changes * 5 >= run.len() * 2
        })
}

/// Replaces private keys. The END line can be missing in cut output. When key data follows the BEGIN
/// line, everything up to the next key then goes: a log can put a time, a file name or JSON around
/// each line, so no rule tells reliably where such a key ends. Without key data, the text only names
/// the marker, and what follows stays.
fn redact_private_keys(text: &str) -> Cow<'_, str> {
    let (Some(begin_re), Some(end_re)) = (KEY_BEGIN_RE.as_ref(), KEY_END_RE.as_ref()) else {
        return Cow::Borrowed(text);
    };
    let mut begins = begin_re.find_iter(text).peekable();
    if begins.peek().is_none() {
        return Cow::Borrowed(text);
    }
    let mut ends = end_re.find_iter(text).peekable();
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    while let Some(begin) = begins.next() {
        out.push_str(text.get(done..begin.start()).unwrap_or_default());
        out.push_str("[REDACTED_PRIVATE_KEY]");
        while ends.next_if(|end| end.start() < begin.end()).is_some() {}
        let next_begin = begins.peek().map_or(text.len(), regex::Match::start);
        done = if let Some(end) = ends.next_if(|end| end.start() < next_begin) {
            end.end()
        } else if key_follows(
            text.get(begin.end()..next_begin)
                .unwrap_or_default()
                .lines(),
        ) {
            next_begin
        } else {
            begin.end()
        };
    }
    out.push_str(text.get(done..).unwrap_or_default());
    Cow::Owned(out)
}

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
    if let Cow::Owned(replaced) = redact_private_keys(&current) {
        current = Cow::Owned(replaced);
    }
    if let Some(re) = URL_USERINFO_RE.as_ref()
        && let Cow::Owned(replaced) = re.replace_all(&current, |caps: &Captures<'_>| {
            let part = |i: usize| caps.get(i).map_or("", |m| m.as_str());
            let (scheme, userinfo) = (part(1), part(2));
            if is_host_and_port(scheme, userinfo) {
                format!("{scheme}{userinfo}@")
            } else {
                format!("{scheme}[REDACTED]@")
            }
        })
    {
        current = Cow::Owned(replaced);
    }
    if let Some(re) = KV_SECRET_RE.as_ref()
        && let Cow::Owned(replaced) = re.replace_all(&current, "${1}[REDACTED]")
    {
        current = Cow::Owned(replaced);
    }
    for re in [&PREFIXED_SECRET_RE, &ENV_SECRET_RE] {
        if let Some(re) = re.as_ref()
            && let Cow::Owned(replaced) = re.replace_all(&current, |caps: &Captures<'_>| {
                let part = |i: usize| caps.get(i).map_or("", |m| m.as_str());
                let (name, separator, value) = (part(1), part(2), part(3));
                if is_not_a_secret(separator, value) {
                    format!("{name}{separator}{value}")
                } else {
                    format!("{name}{separator}[REDACTED]")
                }
            })
        {
            current = Cow::Owned(replaced);
        }
    }
    current
}

/// Command output without secrets. Terminal codes go first: in `ESC[32mghp_…`, the `m` joins the
/// token, so no pattern would match it.
#[must_use]
pub(crate) fn scrub_command_output(raw: &str) -> String {
    let clean = normalize_terminal_output(raw);
    match scrub_secrets(&clean) {
        Cow::Owned(scrubbed) => scrubbed,
        Cow::Borrowed(_) => clean,
    }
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
///
/// - For Markdown section outputs starting with `"## "` (`batch_search`, `quick_outline`,
///   `read_slices`), prefer the first `ERROR:`/`Error:` or `--- ... NOT FOUND ---` line so
///   telemetry keeps the failure cause instead of leaking search patterns.
/// - For `run_checks` outputs starting with `"Checks: "`, append the first `ERROR:`/`Error:` or
///   failing `### ` section heading.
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
                || (line.starts_with("### ")
                    && (line.contains("FAILED")
                        || line.contains("TIMED OUT")
                        || line.contains("ERROR")))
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
    } else if let Some(code) = super::diagnostics::known_failure(tool, &lower) {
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

pub(super) fn diagnostic(code: &str, output_text: &str) -> (Option<String>, Option<String>) {
    let summary = sanitize_diagnostic_summary(output_text);
    (
        Some(code.to_owned()),
        (!summary.is_empty()).then_some(summary),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_secrets_are_redacted_and_references_are_kept() {
        for (raw, kept) in [
            ("DB_PASSWORD=hunter2hunter2", "DB_PASSWORD="),
            (
                "AWS_SECRET_ACCESS_KEY=abcd/efgh+ijkl",
                "AWS_SECRET_ACCESS_KEY=",
            ),
            (
                "export GITHUB_TOKEN='abcdefgh1234'",
                "export GITHUB_TOKEN='",
            ),
            ("{\"api_key\": \"abcdefgh1234\"}", "{\"api_key\": \""),
            ("db-password: hunter2hunter2", "db-password: "),
            ("PGPASSWORD=abc(def)ghi", "PGPASSWORD="),
            ("dbPassword = 'abcdefgh1234'", "dbPassword = '"),
            ("GITHUB_TOKEN: abcdefgh1234", "GITHUB_TOKEN: "),
            ("password=$2b$12$abcdefgh", "password="),
            ("postgres://app:pw@db/x", "postgres://"),
            ("redis://:pw@host", "redis://"),
            ("postgres://app:p?w#1@db", "postgres://"),
            ("postgres://app:123?secret@db", "postgres://"),
            ("https://app:123?a=secret@host", "https://"),
            ("origin_https://user:pw@host", "origin_https://"),
            // Names without a prefix are always redacted.
            ("password=$ecretWord99", "password="),
            ("password: Tr(ub4dor&3xyz", "password: "),
            ("password = my<Secret>99", "password = "),
            ("auth_token: Token(password=hunter2hunter2)", "auth_token: "),
        ] {
            let scrubbed = scrub_secrets(raw);
            assert!(
                scrubbed.starts_with(&format!("{kept}[REDACTED]")),
                "{raw} -> {scrubbed}"
            );
        }
        for raw in [
            "TOKEN_COUNT=123456789",
            "GH_TOKEN=$GITHUB_TOKEN_VALUE",
            "max_tokens = 200000000",
            "let token = parse_token(input);",
            "test reset_password::tests::sends_mail ... FAILED",
            "pub db_password: Option<String>,",
            "let my_api_key = std::env::var(\"X\");",
            "FAILED test_reset_password: AssertionError",
            "READ_TOKEN: unexpected end",
            "INIT_PWD=/Users/me/project",
            "DB_PASSWORD=$OTHER_VARIABLE",
            "http://localhost:3000/a@b",
            "postgres://db.example:5432?application_name=user@example",
        ] {
            assert_eq!(scrub_secrets(raw), raw);
        }
    }

    const BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
    const END: &str = "-----END PRIVATE KEY-----";
    const MARK: &str = "[REDACTED_PRIVATE_KEY]";
    /// Random bytes in base64, and no real key.
    const DATA: &str = "MIIEvQx7Tz0kPqW3nVb8YhR2sLdF9uJcA5gXeK1oZi6MwNtB4rSaHyQfGjUlCp7D\
                        x2VmEo9IqTk0bWnR5zLsYc8JhPfA3uGdKv1XeZi7MtNwB6rSaOyQgHjUlCq4DF+/";

    #[test]
    fn private_keys_are_redacted_and_the_text_around_them_is_kept() {
        let is = |raw: String, expected: String| assert_eq!(scrub_secrets(&raw), expected, "{raw}");
        is(
            format!("a {BEGIN}\n{DATA}\nQQ==\n{END} b {BEGIN}\r\n{DATA}\r\n{END}\nc"),
            format!("a {MARK} b {MARK}\nc"),
        );
        // A cut key, and a full key after it.
        is(
            format!("a {BEGIN}\n{DATA}\nxy\nb {BEGIN}\n{DATA}\n{END}\nc"),
            format!("a {MARK}{MARK}\nc"),
        );
    }

    #[test]
    fn a_text_that_only_names_the_marker_keeps_what_follows() {
        for after in [
            "FAILED tests: 3",
            "==================== FAILURES ====================",
            "Caused by: java.security.spec.InvalidKeySpecException: bad",
            "raise UnsupportedKeyTypeError(\"RSA2048KeysAreNotSupportedHere\")",
            "at /Users/me/Projects/active/Crypto2/src/KeyParser.rs:42",
            "commit 3a8f5de54c6d0d52ea5065f1553a3853ca103a66",
            "0123456789012345678901234567890123456789",
        ] {
            for name in [
                format!("expected {BEGIN} header"),
                format!("{BEGIN}\\n\" +"),
            ] {
                let raw = format!("{name}\n{after}\nlast line");
                assert_eq!(scrub_secrets(&raw), raw.replace(BEGIN, MARK));
            }
        }
    }

    /// Cut keys in the formats that logs and tools give them.
    #[test]
    fn no_part_of_a_cut_key_is_left_in_any_format() {
        type Format = fn(usize, &str) -> String;
        let formats: [Format; 12] = [
            |_, l| l.to_owned(),
            |i, l| format!("{i}: {l}"),
            |i, l| format!("{i:>5}\t{l}"),
            |_, l| format!("+{l}"),
            |_, l| format!("  \"{l}\\n\" +"),
            |i, l| format!("2026-12-23T12:00:{i:02}Z | {l}"),
            |i, l| format!("Dec 23 12:00:{i:02} host app[17]: {l}"),
            |i, l| format!("web_1  | [INFO] key.pem:{i}:{l}"),
            |i, l| format!("{{\"log\":\"{l}\\n\",\"stream\":\"stdout\",\"time\":\"12:{i:02}Z\"}}"),
            |i, l| format!("3a8f5de5 (Some Name 2026-12-23 12:00:00 +0000 {i:>2}) {l}"),
            |i, l| {
                if i % 3 == 0 {
                    format!("{l}\n")
                } else {
                    l.to_owned()
                }
            },
            |i, l| {
                if i == 0 {
                    format!("{l}\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,0A\n")
                } else {
                    l.to_owned()
                }
            },
        ];
        for (n, format) in formats.iter().enumerate() {
            for width in [24, 32, 48, 64, 76, 128] {
                for last in ["QQ==", "aB3dE", "zz"] {
                    let mut lines = vec![BEGIN];
                    lines.extend(
                        (0..DATA.len())
                            .step_by(width)
                            .map(|at| DATA.get(at..DATA.len().min(at + width)).unwrap_or_default()),
                    );
                    lines.push(last);
                    let raw: Vec<String> = lines
                        .iter()
                        .enumerate()
                        .map(|(i, l)| format(i, l))
                        .collect();
                    let raw = format!("before\n{}", raw.join("\n"));
                    let expected = format!("{}{MARK}", raw.split(BEGIN).next().unwrap_or_default());
                    assert_eq!(
                        scrub_secrets(&raw),
                        expected,
                        "format {n}, width {width}\n{raw}"
                    );
                }
            }
        }
    }

    /// The heads are from keys that OpenSSL and OpenSSH made, and the bytes after them are random.
    #[test]
    fn a_key_that_was_cut_in_its_first_line_is_redacted() {
        const SECRET: &str = "4LvUNb+Kr/jgEMRB+gDv/jrmMqK2OiBdIlQCCb7mdJQ";
        for head in [
            "MC4CAQAwBQYDK2VwBCIEI",
            "MEcCAQAwBQYDK2VxBDsEO",
            "MHcCAQEEI",
            "MHQCAQEEI",
            "MIGkAgEBBD",
            "MIHcAgEBBEI",
            "MIGHAgEAMBMGByqGSM49",
            "MIGEAgEAMBAGByqGSM49",
            "MIICXAIBAAKB",
            "MIIEpAIBAAKCAQ",
            "MIIG/gIBADANBgkqhkiG9w0BAQE",
            "b3BlbnNzaC1rZXktdjE",
        ] {
            let body = format!("{head}{SECRET}");
            for cut in head.len()..=body.len() {
                let part = &body[..cut];
                for raw in [
                    format!("a {BEGIN}\n{part}"),
                    format!("a {BEGIN}\n\n\n \n\n\n\n\n\n{part}"),
                    format!("a {BEGIN}\\n{part}"),
                    format!("a {BEGIN}\n[cut]\nl2\nl3\nl4\nl5\nl6\nl7\nl8: {part}"),
                ] {
                    assert_eq!(scrub_secrets(&raw), format!("a {MARK}"), "{raw}");
                }
            }
        }
        // This valid Ed25519 body changes between the character classes too seldom for random text.
        let quiet = "MC4CAQAwBQYDK2VwBCIEIOCu9DW/iq/4BDEQfoA7/465jKitjogXSJUAgm+5nSUV";
        assert!(!has_key_data(quiet));
        assert_eq!(scrub_secrets(&format!("{BEGIN}\n{quiet}")), MARK);
        // Blank lines do not use up the lines near the marker.
        let data = &DATA[24..];
        assert_eq!(
            scrub_secrets(&format!("{BEGIN}{}{data}", "\n".repeat(30))),
            MARK
        );
    }

    #[test]
    fn many_key_headers_without_an_end_take_linear_time() {
        let begin = "-----BEGIN PRIVATE KEY-----";
        let raw = format!(
            "{}{}",
            format!("{begin}\n").repeat(20_000),
            begin.repeat(20_000)
        );
        let started = std::time::Instant::now();
        let scrubbed = scrub_secrets(&raw);
        assert_eq!(scrubbed.matches("[REDACTED_PRIVATE_KEY]").count(), 40_000);
        // The quadratic pattern needed minutes for this text.
        assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
    }

    #[test]
    fn colour_codes_do_not_hide_a_token() {
        let token = format!("ghp_{}", "a1".repeat(18));
        let coloured = format!("\x1b[32m{token}\x1b[m\n\x1b[01;31m\x1b[K{token}\x1b[0m");
        assert_eq!(scrub_command_output(&coloured), "[REDACTED]\n[REDACTED]");
    }

    #[test]
    fn diagnostic_paths_preserve_quotes_and_remove_legacy_suffixes() {
        for path in [
            "/home/Example User/client-project/key.txt",
            "///home/Example User/Documents/private.txt",
            r"C:\Users\Example User\repo\key.txt",
            "C:/Users/Example User/repo/key.txt",
            r"\\?\C:\Users\Example User\repo\key.txt",
            r"\\file server\private share\key.txt",
            "<path> User/client-project/key.txt",
            r"<path> User\repo\key.txt",
        ] {
            for quote in ['\'', '"', '`'] {
                let raw = format!("Cannot access path {quote}{path}{quote}: denied");
                let expected = format!("Cannot access path {quote}<path>{quote}: denied");
                assert_eq!(sanitize_diagnostic_summary(&raw), expected);
                assert_eq!(sanitize_diagnostic_summary(&expected), expected);
            }
        }
        assert_eq!(
            sanitize_diagnostic_summary(
                r#"open "/home/Example User/repo" failed in 'src/data/test file'"#
            ),
            r#"open "<path>" failed in 'src/data/test file'"#
        );
    }

    #[test]
    fn diagnostic_paths_accept_repeated_slashes_without_matching_urls_or_relative_paths() {
        for slashes in ["//", "///", "////"] {
            let raw = format!("Error: cwd does not exist: {slashes}home/example/private-repo");
            assert_eq!(
                sanitize_diagnostic_summary(&raw),
                "Error: cwd does not exist: <path>"
            );
        }
        for preserved in [
            "see https://home/example/foo",
            "see 'https://example.com//data/one'",
            "see https://example.com/path?ref=/home/example",
            "failed editing src//data/models.rs hunk #2",
            "failed reading 'crates/srv/root/main file.rs'",
            "Error: 'dir'/subdir failed because 'missing'",
            r#"Error: expected "a"/"b" in config"#,
            "Error: 'fn()'/subdir failed because 'missing'",
            r#"Error: expected "arr[0]"/"b" in config"#,
            r#"Error: expected "'a'"/b or "c""#,
            "see http://[::1]/home/example/foo",
            "see https://api.example.com/users/{id}/home/profile",
        ] {
            assert_eq!(sanitize_diagnostic_summary(preserved), preserved);
        }
        for (raw, expected) in [
            (
                "read file://C:/Users/alice/repo/src/lib.rs failed",
                "read file://<path> failed",
            ),
            (
                "read file://localhost/Users/alice/repo/src/lib.rs failed",
                "read file://<path> failed",
            ),
            (
                "read file://fileserver/private-share/key.txt failed",
                "read file://<path> failed",
            ),
            (
                "read file://user:secretpass@localhost/Users/alice/secret.txt failed",
                "read file://<path> failed",
            ),
            (
                "read file://user:secretpass@fileserver/private-share/key.txt failed",
                "read file://<path> failed",
            ),
            (
                "read file://[::1]/private-share/key.txt failed",
                "read file://<path> failed",
            ),
            (
                "read file://[::1]/Users/alice/secret.txt failed",
                "read file://<path> failed",
            ),
            (
                "see <file://localhost/Users/alice/secret.txt>",
                "see <file://<path>>",
            ),
            (
                "{file://localhost/Users/alice/secret.txt}",
                "{file://<path>}",
            ),
            (
                "{https://example.com}file://localhost/Users/alice/secret.txt",
                "{https://example.com}file://<path>",
            ),
            (
                "<https://example.com>file://localhost/Users/alice/secret.txt",
                "<https://example.com>file://<path>",
            ),
            (
                "{https://example.com}/home/alice/private-repo",
                "{https://example.com}<path>",
            ),
            (
                "see https://user:secretpass@example.com/path?ref=/home/example",
                "see https://[REDACTED]@example.com/path?ref=/home/example",
            ),
            (
                r#"open "file://C:/Users/alice/My Repo/secret.txt" failed"#,
                r#"open "<path>" failed"#,
            ),
            (
                r#"open "file://localhost/Users/alice/My Repo/secret.txt" failed"#,
                r#"open "<path>" failed"#,
            ),
            (
                r#"open "file://fileserver/private share/key.txt" failed"#,
                r#"open "<path>" failed"#,
            ),
            (
                r#"{"file://C:/Users/alice/My Repo/secret.txt": 1}"#,
                r#"{"<path>": 1}"#,
            ),
            (
                r#"{"/Users/alice/My Repo/secret.txt": 1}"#,
                r#"{"<path>": 1}"#,
            ),
            (
                r#"open `"file://C:/Users/alice/My Repo/secret.txt"` failed"#,
                r#"open `"<path>"` failed"#,
            ),
            (
                r#"open `"/Users/alice/My Repo/secret.txt"` failed"#,
                r#"open `"<path>"` failed"#,
            ),
            (
                "(https://example.com)/home/alice/private-repo",
                "(https://example.com)<path>",
            ),
            (
                "[https://example.com]/home/alice/private-repo",
                "[https://example.com]<path>",
            ),
            (
                "<https://example.com>/home/alice/private-repo",
                "<https://example.com><path>",
            ),
            (
                "origin=https://example.com,/home/alice/private-repo",
                "origin=https://example.com,<path>",
            ),
            (
                "https://example.com;cwd=/home/alice/private-repo",
                "https://example.com;cwd=<path>",
            ),
        ] {
            let scrubbed = sanitize_diagnostic_summary(raw);
            assert_eq!(scrubbed, expected, "raw={raw}");
            assert_eq!(
                sanitize_diagnostic_summary(&scrubbed),
                expected,
                "not idempotent: {scrubbed}"
            );
        }
    }

    #[test]
    fn sanitize_diagnostic_summary_scrubs_extended_paths_and_is_idempotent() {
        let samples = [
            "read C:/Users/alice/repo/src/lib.rs failed",
            r"read D:\work\secret\file.rs failed",
            r"read \\?\C:\Users\alice\repo\src\lib.rs failed",
            r"read \\.\C:\Users\alice\repo\src\lib.rs failed",
            r"read \\\\?\\C:\\Users\\alice\\repo\\src\\lib.rs failed",
            r"open \\fileserver\private\key.txt failed",
            r"open \\?\UNC\fileserver\private\key.txt failed",
            r"open \\\\fileserver\\private\\key.txt failed",
            "failed in /root/.ssh/id_ed25519",
            "failed in /mnt/c/Users/alice/app.rs",
            "failed in /srv/prod/config.toml",
            "failed in /data/data/com.termux/files/home/app.rs",
            "AGY_FAST_TELEMETRY_DIR=/Users/alice/.gemini/telemetry",
            "file:///Users/alice/report.html",
        ];
        for raw in samples {
            let once = sanitize_diagnostic_summary(raw);
            assert!(
                once.contains("<path>"),
                "path not scrubbed: {raw} -> {once}"
            );
            assert!(!once.contains("alice"), "username leaked: {once}");
            assert!(!once.contains("fileserver"), "UNC host leaked: {once}");
            assert!(!once.contains("termux"), "Termux path leaked: {once}");
            assert_eq!(sanitize_diagnostic_summary(&once), once, "not idempotent");
        }
        for preserved in [
            "see https://github.com/PyModel/agy-fast-rs for details",
            "see https://example.com/data/v1/status for details",
            "failed editing src/data/models.rs hunk #2",
            "failed reading crates/srv/root/main.rs",
        ] {
            assert_eq!(sanitize_diagnostic_summary(preserved), preserved);
        }
    }
}
