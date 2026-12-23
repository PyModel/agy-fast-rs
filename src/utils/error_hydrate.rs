//! Port of `src/utils/error-hydrate.ts`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::utils::fs_utils::{
    detect_utf16_bom, has_utf8_bom, read_regular_file_nofollow_bounded, relative_path,
    resolve_path, to_posix_path,
};
use crate::utils::output_filter::strip_ansi;
use crate::utils::telemetry::{KeyDataScan, scrub_secrets};
use crate::utils::utf16::{slice_safe_chars, utf16_len};

const MAX_SOURCE_FILE_BYTES: u64 = 512 * 1024;
const MAX_SOURCE_LINE_CHARS: usize = 160;
const MIN_HYDRATE_BUDGET: usize = 120;
const MAX_PROBES: usize = 30;

static PAREN_DIAG_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(?:[-*]\s+)?((?:[A-Za-z]:[\\/])?[^():\r\n]+?)\(([0-9]+)(?:,[0-9]+)?\)\s*:\s*(?:fatal\s+)?(error|warning)(?-u:\b)").ok()
});
static COLON_ERR_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:[-*]\s+)?((?:[A-Za-z]:[\\/])?[^:\r\n]+?):([0-9]+)(?::([0-9]+))?(?::|\s+-\s+)\s*(.+)$").ok()
});
static RUST_PANIC_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?-u:\b)panicked at\s+(?:(?:'[^'\r\n]*'|"[^"\r\n]*"),\s*)?((?:[A-Za-z]:[\\/])?[^\s:\r\n]+?):([0-9]+)(?::[0-9]+)?:?\s*$"#).ok()
});
static BIOME_DIAG_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:[-*]\s+)?((?:[A-Za-z]:[\\/])?[^:\r\n]+?):([0-9]+):([0-9]+)\s+(?:lint/[A-Za-z0-9_/-]+|format|parse|assist/[A-Za-z0-9_/-]+)(?:\s|$)").ok()
});
static GO_PANIC_FRAME_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\t((?:[A-Za-z]:[\\/])?[^:\r\n]+?\.go):([0-9]+)(?:\s+\+0x[0-9a-fA-F]+)?\s*$").ok()
});
static JS_STACK_PAREN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^\s*at\s+.+\((file://)?((?:[A-Za-z]:[\\/])?[^()\r\n]+?):([0-9]+)(?::[0-9]+)?\)\s*$",
    )
    .ok()
});
static JS_STACK_BARE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\s*at\s+(file://)?((?:[A-Za-z]:[\\/])?[^\s()\r\n]+?):([0-9]+)(?::[0-9]+)?\s*$")
        .ok()
});
static PY_TRACE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"^\s*File\s+"([^"\r\n]+)",\s*line\s+([0-9]+)(?-u:\b)"#).ok());
static PY_TRACE_HEADER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*Traceback\s+\(most recent call last\):").ok());
static OMISSION_MARKER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\.\.\.\s+(?:\[truncated:|\()").ok());
static FRAME_PIPE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*(?:>\s*)?[0-9]+\s*[|│]\s").ok());
static FRAME_POINTER_GUTTER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*>\s*[0-9]+\s*[|│]\s").ok());
static FRAME_UNDERLINE_PIPE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*[|│╵]\s*[\^~]+").ok());
static FRAME_ARROW_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*-->\s+\S+:[0-9]+:[0-9]+").ok());
static FRAME_GUTTER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*(?:>\s*)?[0-9]*\s*[|│]").ok());
static FRAME_TILDE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*[0-9]+\s{2,}\S.*\r?\n\s+~{2,}\s*$").ok());
static ERR_MSG_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:fatal|syntax|type|runtime|parse|compile|build)\s+)?error(?-u:\b)").ok()
});
static ERR_CODE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:TS[0-9]{4}|[A-Z]{1,4}[0-9]{3,4})(?-u:\b)").ok());
static WARN_MSG_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^warning(?-u:\b)").ok());
static WARN_CODE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^W[0-9]{3,4}(?-u:\b)").ok());

struct CandidateSite {
    raw_path: String,
    line: usize,
}

struct CachedSourceFile {
    buf: Vec<u8>,
    effective_end: usize,
    line_starts: Vec<usize>,
}

impl CachedSourceFile {
    fn from_bytes(buf: Vec<u8>) -> Self {
        let start = if has_utf8_bom(&buf) { 3 } else { 0 };
        let mut effective_end = buf.len();
        if effective_end > start && buf.get(effective_end - 1) == Some(&b'\n') {
            effective_end -= 1;
        }
        let mut line_starts = vec![start];
        if let Some(slice) = buf.get(start..effective_end) {
            for nl in memchr::memchr_iter(b'\n', slice) {
                line_starts.push(start + nl + 1);
            }
        }
        Self {
            buf,
            effective_end,
            line_starts,
        }
    }

    const fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    fn line_cow(&self, one_based_line: usize) -> std::borrow::Cow<'_, str> {
        let Some(&start) = self.line_starts.get(one_based_line.saturating_sub(1)) else {
            return std::borrow::Cow::Borrowed("");
        };
        let mut end = self
            .line_starts
            .get(one_based_line)
            .map_or(self.effective_end, |&next| next.saturating_sub(1));
        if end > start && self.buf.get(end - 1) == Some(&b'\r') {
            end -= 1;
        }
        String::from_utf8_lossy(self.buf.get(start..end).unwrap_or(&[]))
    }
}

/// The lines from `start` to `end` that hold data of a private key. The key can begin before them.
fn private_key_lines(file: &CachedSourceFile, start: usize, end: usize) -> HashSet<usize> {
    let mut found = HashSet::new();
    let mut scan: Option<KeyDataScan> = None;
    // One line more, because the END line shows that a short line before it is data.
    for ln in 1..=(end + 1).min(file.line_count()) {
        let line = file.line_cow(ln);
        if line.contains("PRIVATE KEY-----") {
            let begin = line.rfind("-----BEGIN ");
            let stop = line.rfind("-----END ");
            if stop.is_some() && ln > 2 && found.contains(&(ln - 2)) {
                found.insert(ln - 1);
            }
            scan = (begin > stop).then(KeyDataScan::default);
        } else if scan.as_mut().is_some_and(|scan| scan.takes(&line)) {
            found.insert(ln);
        }
    }
    found.retain(|ln| (start..=end).contains(ln));
    found
}

fn has_existing_code_frames(text: &str) -> bool {
    if FRAME_ARROW_RE.as_ref().is_some_and(|r| r.is_match(text))
        && FRAME_GUTTER_RE.as_ref().is_some_and(|r| r.is_match(text))
    {
        return true;
    }
    if FRAME_PIPE_RE.as_ref().is_some_and(|r| r.is_match(text)) {
        if FRAME_UNDERLINE_PIPE_RE
            .as_ref()
            .is_some_and(|r| r.is_match(text))
        {
            return true;
        }
        if FRAME_POINTER_GUTTER_RE
            .as_ref()
            .is_some_and(|r| r.is_match(text))
            && FRAME_GUTTER_RE
                .as_ref()
                .is_some_and(|r| r.find_iter(text).take(2).count() >= 2)
        {
            return true;
        }
    }
    FRAME_TILDE_RE.as_ref().is_some_and(|r| r.is_match(text))
}

fn is_inside_dir(target: &Path, root: &Path) -> bool {
    let root_components: Vec<_> = root.components().collect();
    let target_components: Vec<_> = target.components().collect();
    target_components.len() > root_components.len()
        && target_components.get(..root_components.len()) == Some(root_components.as_slice())
}

fn is_sensitive_file(p: &Path) -> bool {
    let Some(base) = p.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = base.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        ".env"
            | ".npmrc"
            | ".netrc"
            | ".pypirc"
            | ".pgpass"
            | ".git-credentials"
            | "credentials.json"
    ) || lower.starts_with(".env.")
        || lower.starts_with("id_rsa")
        || lower.starts_with("id_ed25519")
        || lower.starts_with("id_ecdsa")
        || [".pem", ".key", ".p12", ".pfx"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let hex_value = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// Convert the portion of a `file://` URL after the scheme to a native filesystem path.
fn file_url_to_native_path(raw_after_scheme: &str) -> Option<String> {
    let decoded = percent_decode_utf8(raw_after_scheme)?;
    if cfg!(windows) {
        let stripped = decoded
            .strip_prefix('/')
            .filter(|rest| {
                let bytes = rest.as_bytes();
                bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
            })
            .map_or(decoded.as_str(), |rest| rest);
        Some(stripped.replace('/', "\\"))
    } else {
        Some(decoded)
    }
}

fn parse_valid_candidate(raw_path: &str, raw_line: &str) -> Option<CandidateSite> {
    let cleaned = raw_path.trim();
    if cleaned.is_empty()
        || cleaned.contains("://")
        || cleaned.contains('\0')
        || cleaned.starts_with('-')
    {
        return None;
    }
    let line: usize = raw_line.parse().ok()?;
    if line < 1 {
        return None;
    }
    Some(CandidateSite {
        raw_path: cleaned.to_string(),
        line,
    })
}

fn extract_candidate_sites(failure_text: &str) -> Vec<CandidateSite> {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut pending_py = Vec::new();
    let flush_py = |pending: &mut Vec<CandidateSite>, errs: &mut Vec<CandidateSite>| {
        while let Some(c) = pending.pop() {
            errs.push(c);
        }
    };

    for raw_line in failure_text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.trim().is_empty() {
            continue;
        }
        if PY_TRACE_HEADER_RE
            .as_ref()
            .is_some_and(|r| r.is_match(line))
        {
            flush_py(&mut pending_py, &mut errors);
            continue;
        }
        if let Some(caps) = PY_TRACE_RE.as_ref().and_then(|r| r.captures(line)) {
            if let (Some(p), Some(l)) = (caps.get(1), caps.get(2))
                && let Some(c) = parse_valid_candidate(p.as_str(), l.as_str())
            {
                pending_py.push(c);
            }
            continue;
        }
        if let Some(caps) = PAREN_DIAG_RE.as_ref().and_then(|r| r.captures(line)) {
            flush_py(&mut pending_py, &mut errors);
            if let (Some(p), Some(l), Some(sev)) = (caps.get(1), caps.get(2), caps.get(3))
                && let Some(c) = parse_valid_candidate(p.as_str(), l.as_str())
            {
                if sev.as_str().eq_ignore_ascii_case("warning") {
                    warnings.push(c);
                } else {
                    errors.push(c);
                }
            }
            continue;
        }
        if let Some(caps) = RUST_PANIC_RE.as_ref().and_then(|r| r.captures(line)) {
            flush_py(&mut pending_py, &mut errors);
            if let (Some(p), Some(l)) = (caps.get(1), caps.get(2))
                && let Some(c) = parse_valid_candidate(p.as_str(), l.as_str())
            {
                errors.push(c);
            }
            continue;
        }
        if let Some(caps) = BIOME_DIAG_RE.as_ref().and_then(|r| r.captures(line)) {
            flush_py(&mut pending_py, &mut errors);
            if let (Some(p), Some(l)) = (caps.get(1), caps.get(2))
                && let Some(c) = parse_valid_candidate(p.as_str(), l.as_str())
            {
                errors.push(c);
            }
            continue;
        }
        if let Some(caps) = GO_PANIC_FRAME_RE.as_ref().and_then(|r| r.captures(line)) {
            flush_py(&mut pending_py, &mut errors);
            if let (Some(p), Some(l)) = (caps.get(1), caps.get(2))
                && let Some(c) = parse_valid_candidate(p.as_str(), l.as_str())
            {
                errors.push(c);
            }
            continue;
        }
        if let Some(caps) = JS_STACK_PAREN_RE
            .as_ref()
            .and_then(|r| r.captures(line))
            .or_else(|| JS_STACK_BARE_RE.as_ref().and_then(|r| r.captures(line)))
        {
            flush_py(&mut pending_py, &mut errors);
            if let (Some(p), Some(l)) = (caps.get(2), caps.get(3)) {
                let normalized = if caps.get(1).is_some() {
                    let Some(decoded) = file_url_to_native_path(p.as_str()) else {
                        continue;
                    };
                    decoded
                } else {
                    p.as_str().to_string()
                };
                if let Some(c) = parse_valid_candidate(&normalized, l.as_str()) {
                    errors.push(c);
                }
            }
            continue;
        }
        if let Some(caps) = COLON_ERR_RE.as_ref().and_then(|r| r.captures(line))
            && let (Some(p), Some(l), Some(m)) = (caps.get(1), caps.get(2), caps.get(4))
        {
            let cand_path = p.as_str().trim();
            let msg = m.as_str().trim();
            let is_warn_code = WARN_CODE_RE.as_ref().is_some_and(|r| r.is_match(msg));
            let is_err = ERR_MSG_RE.as_ref().is_some_and(|r| r.is_match(msg))
                || (!is_warn_code && ERR_CODE_RE.as_ref().is_some_and(|r| r.is_match(msg)));
            let is_warn =
                !is_err && (WARN_MSG_RE.as_ref().is_some_and(|r| r.is_match(msg)) || is_warn_code);
            let lower_path = cand_path.to_ascii_lowercase();
            let path_ext = Path::new(&lower_path).extension().and_then(|e| e.to_str());
            let is_go = !is_err && !is_warn && path_ext == Some("go");
            let is_pytest_short =
                !is_err && !is_warn && path_ext == Some("py") && msg.starts_with("in ");
            if is_err || is_warn || is_go || is_pytest_short {
                flush_py(&mut pending_py, &mut errors);
                if let Some(c) = parse_valid_candidate(cand_path, l.as_str()) {
                    if is_warn {
                        warnings.push(c);
                    } else {
                        errors.push(c);
                    }
                }
                continue;
            }
        }
        if !pending_py.is_empty()
            && !line.starts_with(char::is_whitespace)
            && !OMISSION_MARKER_RE
                .as_ref()
                .is_some_and(|r| r.is_match(line))
        {
            flush_py(&mut pending_py, &mut errors);
        }
    }
    flush_py(&mut pending_py, &mut errors);
    errors.extend(warnings);
    errors
}

fn format_snippet(
    rel_path: &str,
    file: &CachedSourceFile,
    target_line: usize,
    radius: usize,
) -> String {
    let start = target_line.saturating_sub(radius).max(1);
    let end = (target_line + radius).min(file.line_count());
    let width = end.to_string().len();
    let mut out = vec![format!("@ {rel_path}:{start}-{end}")];
    let key_lines = private_key_lines(file, start, end);
    for ln in start..=end {
        let marker = if ln == target_line { "> " } else { "  " };
        // Scrubbed before it is cut, so that a cut cannot leave a part of a secret.
        let line = file.line_cow(ln);
        let content = if key_lines.contains(&ln) {
            "[REDACTED_PRIVATE_KEY]".into()
        } else {
            scrub_secrets(&line)
        };
        if utf16_len(&content) > MAX_SOURCE_LINE_CHARS {
            out.push(format!(
                "{marker}{ln:>width$}: {}...",
                slice_safe_chars(&content, MAX_SOURCE_LINE_CHARS - 3)
            ));
        } else {
            out.push(format!("{marker}{ln:>width$}: {content}"));
        }
    }
    // Again as a whole, for a private key that spans lines.
    scrub_secrets(&out.join("\n")).into_owned()
}

#[must_use]
pub fn hydrate_error_context(
    failure_text: &str,
    cwd: &Path,
    max_extra_chars: usize,
    max_extra_bytes: Option<usize>,
    max_sites: Option<usize>,
    context_radius: Option<usize>,
) -> Option<String> {
    if failure_text.is_empty() || max_extra_chars < MIN_HYDRATE_BUDGET {
        return None;
    }
    let byte_cap = max_extra_bytes.unwrap_or(usize::MAX);
    if byte_cap < MIN_HYDRATE_BUDGET {
        return None;
    }
    let clean_owned;
    let clean = if failure_text.contains('\x1b') {
        clean_owned = strip_ansi(failure_text);
        &clean_owned
    } else {
        failure_text
    };
    if has_existing_code_frames(clean) {
        return None;
    }
    let max_sites = max_sites.unwrap_or(3).clamp(1, 10);
    let radius = context_radius.unwrap_or(2).min(5);
    let cwd_abs = resolve_path(&cwd.to_string_lossy(), None);
    let cwd_real = std::fs::canonicalize(&cwd_abs).ok()?;
    let candidates = extract_candidate_sites(clean);
    if candidates.is_empty() {
        return None;
    }

    let mut real_cache: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    let mut file_cache: HashMap<PathBuf, Option<CachedSourceFile>> = HashMap::new();
    let mut seen: HashSet<(PathBuf, usize)> = HashSet::new();
    let mut resolved_sites: Vec<(String, PathBuf, usize)> = Vec::new();
    let mut unmatched_probes = 0usize;

    for cand in candidates {
        if resolved_sites.len() >= max_sites {
            break;
        }
        let cand_abs = resolve_path(&cand.raw_path, Some(&cwd_abs));
        if (!is_inside_dir(&cand_abs, &cwd_abs) && !is_inside_dir(&cand_abs, &cwd_real))
            || is_sensitive_file(&cand_abs)
        {
            continue;
        }
        let real_opt = if let Some(cached) = real_cache.get(&cand_abs) {
            cached.clone()
        } else {
            if unmatched_probes >= MAX_PROBES {
                break;
            }
            let r = std::fs::canonicalize(&cand_abs)
                .ok()
                .filter(|rp| is_inside_dir(rp, &cwd_real) && !is_sensitive_file(rp));
            if r.is_none() {
                unmatched_probes += 1;
            }
            real_cache.insert(cand_abs, r.clone());
            r
        };
        let Some(real_path) = real_opt else {
            continue;
        };
        if seen.contains(&(real_path.clone(), cand.line)) {
            continue;
        }
        if !file_cache.contains_key(&real_path) {
            if unmatched_probes >= MAX_PROBES {
                break;
            }
            let loaded =
                read_regular_file_nofollow_bounded(&real_path, MAX_SOURCE_FILE_BYTES, false)
                    .ok()
                    .filter(|buf| {
                        !buf.is_empty()
                            && memchr::memchr(0, buf).is_none()
                            && detect_utf16_bom(buf).is_none()
                    })
                    .map(CachedSourceFile::from_bytes);
            if loaded.is_none() {
                unmatched_probes += 1;
            }
            file_cache.insert(real_path.clone(), loaded);
        }
        let Some(Some(source_file)) = file_cache.get(&real_path) else {
            continue;
        };
        if cand.line < 1 || cand.line > source_file.line_count() {
            unmatched_probes += 1;
            if unmatched_probes >= MAX_PROBES {
                break;
            }
            continue;
        }
        seen.insert((real_path.clone(), cand.line));
        let rel = to_posix_path(&relative_path(&cwd_real, &real_path));
        resolved_sites.push((rel, real_path, cand.line));
    }

    if resolved_sites.is_empty() {
        return None;
    }

    let prefix = "Source context:\n";
    let mut accepted: Vec<String> = Vec::new();
    for (rel, real_path, line) in resolved_sites {
        let Some(Some(source_file)) = file_cache.get(&real_path) else {
            continue;
        };
        let radii: Vec<usize> = if accepted.is_empty() {
            vec![radius, radius.min(1), 0]
        } else {
            vec![radius]
        };
        for r in radii {
            let snippet = format_snippet(&rel, source_file, line, r);
            let mut trial = accepted.clone();
            trial.push(snippet.clone());
            let next_text = format!("{prefix}{}", trial.join("\n"));
            if utf16_len(&next_text) <= max_extra_chars && next_text.len() <= byte_cap {
                accepted.push(snippet);
                break;
            }
        }
    }
    if accepted.is_empty() {
        return None;
    }
    let output = format!("{prefix}{}", accepted.join("\n"));
    if utf16_len(&output) > max_extra_chars || output.len() > byte_cap {
        return None;
    }
    Some(output)
}
