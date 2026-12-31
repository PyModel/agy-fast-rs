//! Secret redaction, workspace hashing, and deterministic error classification for local telemetry.

mod diagnostics;
#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Captures, Regex, RegexSet};

use crate::utils::output_filter::normalize_terminal_output;

#[cfg(test)]
pub(crate) use diagnostics::DIAGNOSTIC_SCRUBS;
pub(super) use diagnostics::diagnostic;
pub use diagnostics::{
    MAX_ERROR_SUMMARY_BYTES, classify_error, hash_workspace, sanitize_diagnostic_summary,
};

const SECRET_TOKEN_PATTERN: &str = concat!(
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
);

const AUTH_HEADER_PATTERN: &str = r"(?i)(?-u:\b)((?:Bearer|Basic)\s+)[A-Za-z0-9._~+/=-]{12,}";
const KEY_BEGIN_PATTERN: &str = r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----";
const URL_USERINFO_PATTERN: &str = r"(?i)([a-z][a-z0-9+.-]*://)([^/\s@:]*:[^/\s@]+)@";
const URL_USERINFO_PRECHECK: &str = r"://[^/\s@:]*:[^/\s@]+@";
const KV_SECRET_PATTERN: &str = r#"(?i)(?-u:\b)((?:api[_-]?key|access[_-]?token|auth[_-]?token|secret[_-]?key|password|passwd|client[_-]?secret)\s*[:=]\s*["']?)([^\s"',;}{]{8,})"#;
const PREFIXED_SECRET_PATTERN: &str = r#"(?i)(?-u:\b)([a-z0-9_-]*(?:api[_-]?key|access[_-]?token|auth[_-]?token|secret[_-]?key|secret[_-]?access[_-]?key|password|passwd|client[_-]?secret)["']?)(\s*[:=]\s*["']?)([^\s"',;}{]{8,})"#;
const KV_AND_PREFIXED_PRECHECK: &str = r#"(?i)(?:api[_-]?key|access[_-]?token|auth[_-]?token|secret[_-]?key|secret[_-]?access[_-]?key|password|passwd|client[_-]?secret)["']?\s*[:=]\s*["']?[^\s"',;}{]{8,}"#;
const ENV_SECRET_PATTERN: &str = r#"(?-u:\b)([A-Z][A-Z0-9_]*_(?:TOKEN|SECRET|PASS|PRIVATE_KEY|ACCESS_KEY)["']?)(\s*[:=]\s*["']?)([^\s"',;}{]{8,})"#;
const ENV_SECRET_PRECHECK: &str =
    r#"_(?:TOKEN|SECRET|PASS|PRIVATE_KEY|ACCESS_KEY)["']?\s*[:=]\s*["']?[^\s"',;}{]{8,}"#;

/// Single-pass pre-check covering every pattern in [`scrub_secrets`].
///
/// Each entry is either identical to or a strict literal-anchored superset of its corresponding
/// scrubbing pass, so a clean payload returns `Cow::Borrowed` in one scan with zero false
/// negatives, and dirty payloads only run the passes that actually matched.
static SCRUB_PRECHECK_SET: LazyLock<Option<RegexSet>> =
    LazyLock::new(|| RegexSet::new(SCRUB_PRECHECKS).ok());

/// The patterns of [`SCRUB_PRECHECK_SET`], in the order of the `PRECHECK_*` indexes.
const SCRUB_PRECHECKS: [&str; 6] = [
    SECRET_TOKEN_PATTERN,
    AUTH_HEADER_PATTERN,
    KEY_BEGIN_PATTERN,
    URL_USERINFO_PRECHECK,
    KV_AND_PREFIXED_PRECHECK,
    ENV_SECRET_PRECHECK,
];
const PRECHECK_TOKENS: usize = 0;
const PRECHECK_AUTH: usize = 1;
const PRECHECK_KEYS: usize = 2;
const PRECHECK_URL: usize = 3;
const PRECHECK_KV_PREFIXED: usize = 4;
const PRECHECK_ENV: usize = 5;

static SECRET_TOKEN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(SECRET_TOKEN_PATTERN).ok());

static AUTH_HEADER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(AUTH_HEADER_PATTERN).ok());

static KEY_BEGIN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(KEY_BEGIN_PATTERN).ok());

static KEY_END_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"-----END [A-Z0-9 ]*PRIVATE KEY-----").ok());

static URL_USERINFO_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(URL_USERINFO_PATTERN).ok());

static KV_SECRET_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(KV_SECRET_PATTERN).ok());

/// The same names with a prefix or as a quoted key: `DB_PASSWORD`, `dbPassword`, `"password"`.
/// Ordinary code and logs hold them too, so [`is_not_a_secret`] checks the value.
static PREFIXED_SECRET_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(PREFIXED_SECRET_PATTERN).ok());

/// Environment variables such as `GITHUB_TOKEN=…`.
static ENV_SECRET_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(ENV_SECRET_PATTERN).ok());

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
        b'A'..=b'Z' => 0u8,
        b'a'..=b'z' => 1u8,
        _ => 2u8,
    };
    line.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '+' | '/' | '='))
        .filter(|run| run.len() >= MIN_RUN)
        .any(|run| {
            // A path has many slashes, and random text has few.
            let mut has_upper = false;
            let mut has_lower = false;
            let mut prev: Option<u8> = None;
            let mut changes = 0usize;
            for b in run.bytes() {
                if b == b'/' {
                    continue;
                }
                let c = class(b);
                has_upper |= c == 0;
                has_lower |= c == 1;
                if let Some(p) = prev
                    && p != c
                {
                    changes += 1;
                }
                prev = Some(c);
            }
            has_upper && has_lower && changes * 5 >= run.len() * 2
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

/// Scrub known credentials, bearer/basic auth headers, PEM keys, URL userinfo, and
/// secret key-value assignments from text before writing to disk.
#[must_use]
pub(crate) fn scrub_secrets(raw: &str) -> Cow<'_, str> {
    let (run_tokens, run_auth, run_keys, run_url, run_kv_prefixed, run_env) =
        match SCRUB_PRECHECK_SET.as_ref() {
            Some(set) => {
                let matches = set.matches(raw);
                if !matches.matched_any() {
                    return Cow::Borrowed(raw);
                }
                // A PEM marker inside URL userinfo contains whitespace so `URL_USERINFO_PRECHECK`
                // misses it until `redact_private_keys` collapses it to `[REDACTED_PRIVATE_KEY]`.
                // `URL_USERINFO_RE` can also expand a 7-byte `a://:b@` value to 15 bytes
                // (`a://[REDACTED]@`), which crosses the `{8,}` threshold of KV/prefixed/env
                // rules, so propagate `keys -> url -> kv_prefixed/env`.
                let keys = matches.matched(PRECHECK_KEYS);
                let url = matches.matched(PRECHECK_URL) || keys;
                (
                    matches.matched(PRECHECK_TOKENS),
                    matches.matched(PRECHECK_AUTH),
                    keys,
                    url,
                    matches.matched(PRECHECK_KV_PREFIXED) || url,
                    matches.matched(PRECHECK_ENV) || url,
                )
            }
            None => (true, true, true, true, true, true),
        };

    let mut current = if run_tokens {
        match SECRET_TOKEN_RE.as_ref() {
            Some(re) => re.replace_all(raw, "[REDACTED]"),
            None => Cow::Borrowed(raw),
        }
    } else {
        Cow::Borrowed(raw)
    };
    if run_auth
        && let Some(re) = AUTH_HEADER_RE.as_ref()
        && let Cow::Owned(replaced) = re.replace_all(&current, "${1}[REDACTED]")
    {
        current = Cow::Owned(replaced);
    }
    if run_keys && let Cow::Owned(replaced) = redact_private_keys(&current) {
        current = Cow::Owned(replaced);
    }
    if run_url
        && let Some(re) = URL_USERINFO_RE.as_ref()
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
    if run_kv_prefixed
        && let Some(re) = KV_SECRET_RE.as_ref()
        && let Cow::Owned(replaced) = re.replace_all(&current, "${1}[REDACTED]")
    {
        current = Cow::Owned(replaced);
    }
    for (should_run, re) in [
        (run_kv_prefixed, &PREFIXED_SECRET_RE),
        (run_env, &ENV_SECRET_RE),
    ] {
        if should_run
            && let Some(re) = re.as_ref()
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
