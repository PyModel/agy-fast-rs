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
static PY_TRACE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"^\s*File\s+"([^"\r\n]+)",\s*line\s+([0-9]+)(?-u:\b)"#).ok());
static PY_TRACE_HEADER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*Traceback\s+\(most recent call last\):").ok());
static OMISSION_MARKER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\.\.\.\s+(?:\[truncated:|\()").ok());
static FRAME_PIPE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*(?:>\s*)?[0-9]+\s*\|\s").ok());
static FRAME_ARROW_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*-->\s+\S+:[0-9]+:[0-9]+").ok());
static FRAME_GUTTER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*[0-9]*\s*\|").ok());
static FRAME_TILDE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*[0-9]+\s{2,}\S.*\r?\n\s+~{2,}\s*$").ok());
static ERR_MSG_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:fatal|syntax|type|runtime|parse|compile|build)\s+)?error(?-u:\b)").ok()
});
static ERR_CODE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:TS[0-9]{4}|[EF][0-9]{3,4})(?-u:\b)").ok());
static WARN_MSG_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^warning(?-u:\b)").ok());
static WARN_CODE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^W[0-9]{3,4}(?-u:\b)").ok());

struct CandidateSite {
    raw_path: String,
    line: usize,
}

fn has_existing_code_frames(text: &str) -> bool {
    if FRAME_PIPE_RE.as_ref().is_some_and(|r| r.is_match(text)) {
        return true;
    }
    if FRAME_ARROW_RE.as_ref().is_some_and(|r| r.is_match(text))
        && FRAME_GUTTER_RE.as_ref().is_some_and(|r| r.is_match(text))
    {
        return true;
    }
    FRAME_TILDE_RE.as_ref().is_some_and(|r| r.is_match(text))
}

fn is_inside_dir(target: &Path, root: &Path) -> bool {
    let rel = relative_path(root, target);
    let s = rel.to_string_lossy();
    if s.is_empty() {
        return false;
    }
    let sep = std::path::MAIN_SEPARATOR;
    s != ".." && !s.starts_with(&format!("..{sep}")) && !rel.is_absolute()
}

fn is_sensitive_file(p: &Path) -> bool {
    let Some(base) = p.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = base.to_ascii_lowercase();
    lower == ".env"
        || lower.starts_with(".env.")
        || lower == ".npmrc"
        || lower == ".netrc"
        || lower.starts_with("id_rsa")
        || lower.starts_with("id_ed25519")
        || [".pem", ".key", ".p12", ".pfx"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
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
        if let Some(caps) = COLON_ERR_RE.as_ref().and_then(|r| r.captures(line))
            && let (Some(p), Some(l), Some(m)) = (caps.get(1), caps.get(2), caps.get(4))
        {
            let cand_path = p.as_str().trim();
            let has_col = caps.get(3).is_some();
            let msg = m.as_str().trim();
            let is_err = ERR_MSG_RE.as_ref().is_some_and(|r| r.is_match(msg))
                || ERR_CODE_RE.as_ref().is_some_and(|r| r.is_match(msg));
            let is_warn = !is_err
                && (WARN_MSG_RE.as_ref().is_some_and(|r| r.is_match(msg))
                    || WARN_CODE_RE.as_ref().is_some_and(|r| r.is_match(msg)));
            let is_go =
                !is_err && !is_warn && has_col && cand_path.to_ascii_lowercase().ends_with(".go");
            if is_err || is_warn || is_go {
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

fn format_snippet(rel_path: &str, lines: &[String], target_line: usize, radius: usize) -> String {
    let start = target_line.saturating_sub(radius).max(1);
    let end = (target_line + radius).min(lines.len());
    let width = end.to_string().len();
    let mut out = vec![format!("@ {rel_path}:{start}-{end}")];
    for ln in start..=end {
        let marker = if ln == target_line { "> " } else { "  " };
        let content = lines.get(ln - 1).map_or("", String::as_str);
        if utf16_len(content) > MAX_SOURCE_LINE_CHARS {
            out.push(format!(
                "{marker}{ln:>width$}: {}...",
                slice_safe_chars(content, MAX_SOURCE_LINE_CHARS - 3)
            ));
        } else {
            out.push(format!("{marker}{ln:>width$}: {content}"));
        }
    }
    out.join("\n")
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
    let mut lines_cache: HashMap<PathBuf, Option<Vec<String>>> = HashMap::new();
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
        if !lines_cache.contains_key(&real_path) {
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
                    .map(|buf| {
                        let slice = if has_utf8_bom(&buf) {
                            buf.get(3..).unwrap_or(&[])
                        } else {
                            &buf
                        };
                        let text = String::from_utf8_lossy(slice).replace("\r\n", "\n");
                        let trimmed = text.strip_suffix('\n').unwrap_or(&text);
                        trimmed.split('\n').map(str::to_string).collect::<Vec<_>>()
                    });
            if loaded.is_none() {
                unmatched_probes += 1;
            }
            lines_cache.insert(real_path.clone(), loaded);
        }
        let Some(Some(file_lines)) = lines_cache.get(&real_path) else {
            continue;
        };
        if cand.line < 1 || cand.line > file_lines.len() {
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
        let Some(Some(file_lines)) = lines_cache.get(&real_path) else {
            continue;
        };
        let radii: Vec<usize> = if accepted.is_empty() {
            vec![radius, radius.min(1), 0]
        } else {
            vec![radius]
        };
        for r in radii {
            let snippet = format_snippet(&rel, file_lines, line, r);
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
