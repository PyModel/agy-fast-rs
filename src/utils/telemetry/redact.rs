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

/// `host:5432?user=x`: the `@` that follows belongs to the query or the fragment.
fn is_host_and_port(userinfo: &str) -> bool {
    userinfo.split_once(':').is_some_and(|(_, rest)| {
        let after_port = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        after_port.len() < rest.len() && after_port.starts_with(['?', '#'])
    })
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

const fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')
}

/// Splits a line into what a tool wrote before the text (a line number, a time, a name) and the last
/// run of key characters. Quotes and other signs behind the run are ignored.
fn split_last_run(line: &str) -> (&str, &str) {
    let line = line.trim_end_matches(|c| !is_key_char(c));
    let start = line
        .rfind(|c| !is_key_char(c))
        .and_then(|at| line.get(at..)?.chars().next().map(|c| at + c.len_utf8()))
        .unwrap_or(0);
    line.split_at(start)
}

/// The prefix without its numbers, which change from line to line.
fn prefix_shape(prefix: &str) -> String {
    let mut shape = String::with_capacity(prefix.len());
    for c in prefix.chars() {
        if !c.is_ascii_digit() {
            shape.push(c);
        } else if !shape.ends_with('0') {
            shape.push('0');
        }
    }
    shape
}

/// Whether a text holds no word. The letters of `2026-12-23T12:00:01Z` are no word.
fn has_no_word(text: &str) -> bool {
    text.split_whitespace()
        .all(|part| part.chars().filter(|c| c.is_alphabetic()).count() <= 2)
}

/// Whether a short run can be the end of a key, and not a word such as `ok` or `FAILED`.
fn is_key_end(run: &str) -> bool {
    let has = |test: fn(&u8) -> bool| run.as_bytes().iter().any(test);
    (run.ends_with('=') && run.len() >= 4)
        || (has(u8::is_ascii_digit) && has(u8::is_ascii_uppercase) && has(u8::is_ascii_lowercase))
}

/// Finds the lines of key data that follow the BEGIN line of a private key.
///
/// It stops at the first other line, so a text that only names the header keeps what follows. The
/// lines can have a prefix, such as a line number, a time or a quote.
#[derive(Default)]
pub(crate) struct KeyDataScan {
    state: KeyDataState,
    /// The shape of the prefix of the last key line.
    shape: String,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum KeyDataState {
    #[default]
    Start,
    Headers,
    Data,
    Done,
}

impl KeyDataScan {
    /// Full lines of a key have 64 characters. The last one is shorter.
    const FIRST_RUN: usize = 40;
    const NEXT_RUN: usize = 20;

    /// Whether this line belongs to the key.
    pub(crate) fn takes(&mut self, line: &str) -> bool {
        let run = line
            .split(|c| !is_key_char(c))
            .map(str::len)
            .max()
            .unwrap_or(0);
        let is_header = line.contains("Proc-Type:") || line.contains("DEK-Info:");
        let (prefix, last) = split_last_run(line);
        // Some tools write shorter lines. A file path or name is no key data.
        let is_first = run >= Self::FIRST_RUN
            || (last.len() >= Self::NEXT_RUN
                && !last.starts_with('/')
                && !prefix.ends_with(['.', '_']));
        let is_last =
            || is_key_end(last) && (has_no_word(prefix) || prefix_shape(prefix) == self.shape);
        let (state, taken) = match self.state {
            KeyDataState::Start | KeyDataState::Headers if is_header => {
                (KeyDataState::Headers, true)
            }
            KeyDataState::Start if is_first => (KeyDataState::Data, true),
            KeyDataState::Start if has_no_word(line) => (KeyDataState::Start, false),
            // A blank line separates the headers from the data.
            KeyDataState::Headers if !is_first => (KeyDataState::Start, false),
            KeyDataState::Headers => (KeyDataState::Data, true),
            KeyDataState::Data if run >= Self::NEXT_RUN => (KeyDataState::Data, true),
            KeyDataState::Data if is_last() => (KeyDataState::Done, true),
            _ => (KeyDataState::Done, false),
        };
        if state == KeyDataState::Data {
            self.shape = prefix_shape(prefix);
        }
        self.state = state;
        taken
    }

    /// The text behind the BEGIN marker on its own line. It can be the start of the data, or only
    /// syntax such as `\n" +`.
    fn takes_rest_of_begin_line(&mut self, rest: &str) -> bool {
        let taken = self.takes(rest);
        if !taken {
            self.state = KeyDataState::Start;
        }
        taken
    }

    const fn is_done(&self) -> bool {
        matches!(self.state, KeyDataState::Done)
    }
}

/// Replaces private keys. A key without an END line, as in cut output, loses its data lines. One pass:
/// a text with many BEGIN lines must not be searched again for each of them.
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
        if let Some(end) = ends.next_if(|end| end.start() < next_begin) {
            done = end.end();
            continue;
        }
        done = begin.end();
        let mut scan = KeyDataScan::default();
        let mut line_start = done;
        // Not past the next key: it could be on a line that this one takes.
        for line in text
            .get(done..next_begin)
            .unwrap_or_default()
            .split_inclusive('\n')
        {
            let content = line.trim_end_matches(['\n', '\r']);
            let taken = if line_start == begin.end() {
                scan.takes_rest_of_begin_line(content)
            } else {
                scan.takes(content)
            };
            if taken {
                // The line break stays, so the next line is still on its own.
                done = line_start + content.len();
            }
            line_start += line.len();
            if scan.is_done() {
                break;
            }
        }
    }
    out.push_str(text.get(done..).unwrap_or_default());
    Cow::Owned(out)
}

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
    if let Cow::Owned(replaced) = redact_private_keys(&current) {
        current = Cow::Owned(replaced);
    }
    if let Some(re) = URL_USERINFO_RE.as_ref()
        && let Cow::Owned(replaced) = re.replace_all(&current, |caps: &Captures<'_>| {
            let part = |i: usize| caps.get(i).map_or("", |m| m.as_str());
            let (scheme, userinfo) = (part(1), part(2));
            if is_host_and_port(userinfo) {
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

    #[test]
    fn private_keys_are_redacted_and_the_text_around_them_is_kept() {
        const BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
        const END: &str = "-----END PRIVATE KEY-----";
        const MARK: &str = "[REDACTED_PRIVATE_KEY]";
        let data = "QUJD".repeat(16);
        let is = |raw: String, expected: String| assert_eq!(scrub_secrets(&raw), expected, "{raw}");

        is(
            format!("a {BEGIN}\n{data}\nQQ==\n{END} b {BEGIN}\r\n{data}\r\n{END}\nc"),
            format!("a {MARK} b {MARK}\nc"),
        );
        // Cut before the END line, with a short last line.
        for last in ["QQ==", "aB3dE"] {
            is(
                format!("{BEGIN}\n{data}\n{last}\nFAILED\nok"),
                format!("{MARK}\nFAILED\nok"),
            );
        }
        // Only the header is named.
        is(
            format!("expected {BEGIN} header\nat /Users/me/project/src/a.rs\nFAILED tests: 3"),
            format!("expected {MARK} header\nat /Users/me/project/src/a.rs\nFAILED tests: 3"),
        );
        // The END line is missing, and the lines can have a prefix.
        for prefix in ["", "2:", "-", "12:00:01 | ", "  \"", "> "] {
            is(
                format!("{prefix}{BEGIN}\n{prefix}{data}\n{prefix}{data}\nFAILED tests: 3"),
                format!("{prefix}{MARK}\n\n\nFAILED tests: 3").replace("\n\n\n", "\n"),
            );
        }
        is(
            format!("{BEGIN}\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,0A\n\n{data}\nok"),
            format!("{MARK}\nok"),
        );
        is(
            format!("K = \"{BEGIN}\\n{data}\\n{data}"),
            format!("K = \"{MARK}"),
        );
    }

    #[test]
    fn a_key_that_starts_on_a_line_of_key_data_is_redacted() {
        const BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
        let data = "QUJD".repeat(16);
        for joint in [
            data.clone(),
            format!("{data}\n/var/lib/secrets/production/apiserver/key:"),
        ] {
            let raw = format!("{BEGIN}\n{joint}{BEGIN}\n{data}\n-----END PRIVATE KEY-----\nok");
            let scrubbed = scrub_secrets(&raw);
            assert!(
                !scrubbed.contains("QUJD") && scrubbed.ends_with("\nok"),
                "{scrubbed}"
            );
        }
        for gap in ["\n\n", "\n", "\n2: ", "\n12:00:01 | \""] {
            let raw = format!("{BEGIN}{gap}{}\nok", &data[..32]);
            assert!(!scrub_secrets(&raw).contains("QUJD"), "{raw}");
        }
    }

    /// Cut keys in every mix of line prefix, line width, line end and last line.
    #[test]
    fn cut_keys_are_redacted_in_every_line_format() {
        const BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
        let data = "QUJDREVG".repeat(24);
        let prefixes = [
            "",
            "  ",
            "2:",
            "17: ",
            "-",
            "+ ",
            "> ",
            "\"",
            "12:00:01 | ",
            "2026-12-23T12:00:01Z | ",
            "2026-12-23T12:00:01.123456+00:00 ",
            "[12:00:01] ",
            "web_1  | ",
            "Dec 23 12:00:01 host app[17]: ",
            "INFO 2026-12-23 stdout: ",
        ];
        for prefix in prefixes {
            for width in [24, 32, 64, 76] {
                for eol in ["\n", "\r\n", "\"\n"] {
                    for last in ["QQ==", "QUI=", "aB3dE", "QUJDREVGQUJDREVGQUI="] {
                        let mut raw = format!("{prefix}{BEGIN}{eol}");
                        for start in (0..data.len()).step_by(width) {
                            let end = data.len().min(start + width);
                            raw.push_str(&[prefix, &data[start..end], eol].concat());
                        }
                        raw.push_str(&[prefix, last, eol].concat());
                        for after in ["FAILED tests: 3", "ok", "error at src/a.rs:3"] {
                            let scrubbed =
                                scrub_secrets(&format!("{raw}{prefix}{after}")).into_owned();
                            assert!(
                                !scrubbed.contains("QUJD") && !scrubbed.contains(last),
                                "{raw}\n->\n{scrubbed}"
                            );
                            assert!(scrubbed.ends_with(after), "{raw}{after}\n->\n{scrubbed}");
                        }
                    }
                }
            }
        }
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
}
