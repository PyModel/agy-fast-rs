//! In-process `text` and `regex` content search (`src/tools/batch-search.ts`).

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Instant;

use memchr::memmem;
use regex::{Regex, RegexBuilder};
use tokio::task::JoinSet;

use crate::utils::fs_utils::{
    DEFAULT_IGNORE_DIR_LIST, DecodeTextBufferOptions, DecodedTextBuffer, TextFileEncoding,
    WalkOptions, decode_text_buffer, glob_to_regex, is_likely_binary, read_regular_file_bounded,
    relative_path, resolve_path, to_posix_path, walk_files_sync,
};
use crate::utils::trigram::{
    extract_conservative_regex_trigrams, extract_literal_query_trigrams, extract_unique_trigrams,
};
use crate::utils::utf16::{cmp_utf16, is_js_whitespace, js_trim, utf16_len};
use crate::utils::workspace_cache::{
    current_trigram_gen, get_or_build_content_file_index_sync, query_workspace_trigram_masks,
    record_workspace_trigrams,
};

use super::{OutputMode, QueryBudgetContext, SearchQuery, SearchQueryType, clamp_usize_opt};

pub const MAX_CONTEXT_LINES: usize = 20;
const MAX_CONTENT_FILE_BYTES: u64 = 2 * 1024 * 1024;
type ChunkScanResults = Vec<Result<Option<ScannedFile>, bool>>;
type NewlyIndexedTrigrams = Vec<(String, Option<Vec<u32>>)>;
type ChunkTaskOutput = (usize, bool, ChunkScanResults, NewlyIndexedTrigrams);
pub(crate) const PERMISSION_DENIED_WARNING: &str =
    "\n[warning: skipped unreadable file(s)/dir(s) due to permission denied]";

pub const DEFAULT_LOCKFILE_EXCLUDES: &[&str] = &[
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "Cargo.lock",
    "uv.lock",
    "poetry.lock",
    "composer.lock",
    "Gemfile.lock",
    "Podfile.lock",
];

pub const DEFAULT_MINIFIED_EXCLUDES: &[&str] = &["*.min.js", "*.min.css", "*.min.mjs", "*.min.cjs"];
const DEFAULT_MINIFIED_LOWER_SUFFIXES: &[&str] = &[".min.js", ".min.css", ".min.mjs", ".min.cjs"];
pub const DEFAULT_SOURCEMAP_EXCLUDES: &[&str] = &["*.map"];

static DEFAULT_LOCKFILE_LOWER_SET: LazyLock<HashSet<String>> = LazyLock::new(|| {
    DEFAULT_LOCKFILE_EXCLUDES
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect()
});

// Rewrite of batch-search.ts:787 sticky `y` regex -> anchored `^` on slice `&pattern[byte_idx..]`.
static RG_INLINE_FLAG_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\(\?([imsUuRx]*)(?:-([imsUuRx]*))?([):])").ok());

// Rewrite of batch-search.ts:967 negative lookahead -> match prefix+dot, inspect next 1-2 chars.
static HIDDEN_DOT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:^|[/{,(\s])\.").ok());

// Rewrite of batch-search.ts:1015 `\b(?![/\\])` -> `(?-u:\b)(?:[^/\\]|$)`.
static GLOB_LOCKFILE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^A-Za-z0-9])(?i-u:lock)(?:(?i-u:file|b)|(?-u:\b)(?:[^/\\]|$))").ok()
});

// Rewrite of batch-search.ts:1019 `(?=[,}])` -> consume `[,}]`.
static GLOB_MINIFIED_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i-u:\.min)(?:\.|[*?\[\]{}]|,|$)|\.\{(?:[^}]*,)?(?i-u:min)(?:\.|[*?\[{,}])").ok()
});

// Rewrite of batch-search.ts:1023 `(?=[,}])` -> consume `[,}]`.
static GLOB_SOURCEMAP_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i-u:\.map)(?:[^A-Za-z0-9]|$)|\.\{(?:[^}]*,)?(?i-u:map)[*?\[{,}]").ok()
});

static GLOB_DOT_SLASH_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(^|[,{])(?:\./)+").ok());

static REGEX_UNSAFE_WHOLE_FILE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\(\?<?[=!]|\(\?[A-Za-z]*-[A-Za-z]*m|\\[Az]").ok());

#[derive(Debug, Clone)]
pub struct SearchLine {
    pub line_number: usize,
    pub text: String,
    pub is_match: bool,
    /// Match start in UTF-16 code units within `text`.
    pub match_start: Option<usize>,
    /// Match end in UTF-16 code units within `text`.
    pub match_end: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
struct MatchedLineInfo {
    line_index: usize,
    match_start: Option<usize>,
    match_end: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct FileMatches {
    pub file: String,
    pub lines: Vec<SearchLine>,
    pub count: Option<usize>,
    pub encoding: Option<TextFileEncoding>,
}

#[derive(Debug, Clone, Default)]
pub struct ContentSearchResult {
    pub files: Vec<FileMatches>,
    pub total_matches: usize,
    pub truncated: bool,
    pub budget_exceeded: bool,
    pub permission_denied: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct NoiseExcludeFlags {
    pub exclude_lockfiles: bool,
    pub exclude_minified: bool,
    pub exclude_sourcemaps: bool,
}

pub(crate) fn format_matched_file_header(fm: &FileMatches) -> String {
    if fm.encoding == Some(TextFileEncoding::Gb18030) {
        format!("{} [encoding: gb18030 (read-only)]", fm.file)
    } else {
        fm.file.clone()
    }
}

pub(crate) fn relative_file(base_cwd: &Path, file: &Path) -> String {
    let resolved = resolve_path(&file.to_string_lossy(), Some(base_cwd));
    let rel = to_posix_path(&relative_path(base_cwd, &resolved));
    if rel.is_empty() {
        file.file_name()
            .and_then(|n| n.to_str())
            .map_or_else(|| file.to_string_lossy().into_owned(), str::to_string)
    } else {
        rel
    }
}

pub(crate) fn resolve_file_type_globs(
    file_type: Option<&str>,
) -> Result<Option<Vec<String>>, String> {
    let Some(raw) = file_type else {
        return Ok(None);
    };
    let lower = js_trim(raw).to_ascii_lowercase();
    let key = lower.strip_prefix('.').unwrap_or(&lower);
    if key.is_empty() {
        return Ok(None);
    }
    let mapped: Option<&[&str]> = match key {
        "ts" | "typescript" => Some(&["*.ts", "*.tsx", "*.mts", "*.cts"]),
        "js" | "javascript" => Some(&["*.js", "*.jsx", "*.mjs", "*.cjs"]),
        "py" | "python" => Some(&["*.py", "*.pyi"]),
        "go" => Some(&["*.go"]),
        "gd" | "gdscript" => Some(&["*.gd"]),
        "rust" | "rs" => Some(&["*.rs"]),
        "java" => Some(&["*.java"]),
        "kt" | "kotlin" => Some(&["*.kt", "*.kts"]),
        "c" => Some(&["*.c", "*.h"]),
        "cpp" => Some(&["*.cc", "*.cpp", "*.cxx", "*.hpp", "*.hh", "*.hxx", "*.h"]),
        "cs" | "csharp" => Some(&["*.cs"]),
        "swift" => Some(&["*.swift"]),
        "rb" | "ruby" => Some(&["*.rb"]),
        "php" => Some(&["*.php"]),
        "css" => Some(&["*.css", "*.scss", "*.sass", "*.less"]),
        "html" => Some(&["*.html", "*.htm"]),
        "vue" => Some(&["*.vue"]),
        "svelte" => Some(&["*.svelte"]),
        "md" | "markdown" => Some(&["*.md", "*.mdx", "*.markdown"]),
        "json" => Some(&["*.json", "*.jsonc"]),
        "yaml" | "yml" => Some(&["*.yml", "*.yaml"]),
        "toml" => Some(&["*.toml"]),
        "xml" => Some(&["*.xml"]),
        "sql" => Some(&["*.sql"]),
        "sh" | "shell" => Some(&["*.sh", "*.bash", "*.zsh"]),
        _ => None,
    };
    if let Some(globs) = mapped {
        return Ok(Some(globs.iter().map(|s| (*s).to_string()).collect()));
    }
    if key.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Ok(Some(vec![format!("*.{key}")]));
    }
    Err(format!("Unsupported fileType '{raw}'"))
}

#[derive(Debug, Clone)]
pub(crate) struct FileTypeMatcher {
    matchers: Vec<Regex>,
}

impl FileTypeMatcher {
    pub(crate) fn new(type_globs: Option<&[String]>) -> Result<Self, String> {
        let mut matchers = Vec::new();
        if let Some(globs) = type_globs {
            for g in globs {
                matchers.push(glob_to_regex(g)?);
            }
        }
        Ok(Self { matchers })
    }

    pub(crate) fn matches_rel(&self, rel_posix: &str) -> bool {
        if self.matchers.is_empty() {
            return true;
        }
        let base = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
        self.matchers.iter().any(|re| re.is_match(base))
    }

    pub(crate) fn matches_path(&self, path: &Path) -> bool {
        if self.matchers.is_empty() {
            return true;
        }
        let base = path
            .file_name()
            .and_then(|n| n.to_str())
            .map_or_else(|| path.to_string_lossy().into_owned(), str::to_string);
        self.matchers.iter().any(|re| re.is_match(&base))
    }
}

fn is_always_safe_rg_identity_escape(ch: char) -> bool {
    matches!(
        ch,
        '/' | '!' | '"' | '\'' | ';' | ',' | '@' | '%' | '=' | '`' | '_'
    )
}

fn is_outside_class_safe_rg_identity_escape(ch: char) -> bool {
    matches!(ch, ':' | '~' | '&')
}

fn is_valid_rg_letter_escape(ch: char) -> bool {
    matches!(
        ch,
        'a' | 'b'
            | 'd'
            | 'f'
            | 'n'
            | 'r'
            | 's'
            | 't'
            | 'v'
            | 'w'
            | 'z'
            | 'A'
            | 'B'
            | 'D'
            | 'P'
            | 'S'
            | 'U'
            | 'W'
            | 'p'
            | 'u'
            | 'x'
    )
}

fn is_rg_meta_escape(ch: char) -> bool {
    matches!(
        ch,
        '\\' | '.'
            | '+'
            | '*'
            | '?'
            | '('
            | ')'
            | '|'
            | '['
            | ']'
            | '{'
            | '}'
            | '^'
            | '$'
            | '-'
            | '<'
            | '>'
    )
}

#[derive(Debug, Clone)]
pub(crate) struct RgEscapeAnalysis {
    pub sanitized: String,
    #[expect(dead_code, reason = "kept for parity with TS analyzeRgIdentityEscapes")]
    pub has_preserved_safe_identity_escape: bool,
    #[expect(dead_code, reason = "kept for parity with TS analyzeRgIdentityEscapes")]
    pub has_unknown_escape: bool,
}

#[derive(Debug, Clone, Copy)]
struct ClassState {
    allow_leading_close: bool,
    allow_negation: bool,
}

pub(crate) fn analyze_rg_identity_escapes(pattern: &str) -> RgEscapeAnalysis {
    if !pattern.contains('\\') {
        return RgEscapeAnalysis {
            sanitized: pattern.to_string(),
            has_preserved_safe_identity_escape: false,
            has_unknown_escape: false,
        };
    }

    let mut out = String::with_capacity(pattern.len());
    let mut x_mode = false;
    let mut x_mode_stack: Vec<bool> = Vec::new();
    let mut class_stack: Vec<ClassState> = Vec::new();
    let mut has_preserved_safe_identity_escape = false;
    let mut has_unknown_escape = false;

    let mut i = 0usize;
    let len = pattern.len();
    while i < len {
        let Some(rest) = pattern.get(i..) else {
            break;
        };
        let Some(ch) = rest.chars().next() else {
            break;
        };
        let ch_len = ch.len_utf8();

        if x_mode && ch == '#' {
            if let Some(rel_nl) = rest.find('\n') {
                out.push_str(rest.get(..=rel_nl).unwrap_or(rest));
                i += rel_nl + 1;
                continue;
            }
            out.push_str(rest);
            break;
        }

        if ch == '\\'
            && let Some(next_rest) = rest.get(ch_len..)
            && let Some(next) = next_rest.chars().next()
        {
            let in_class = !class_stack.is_empty();
            if let Some(top) = class_stack.last_mut() {
                top.allow_leading_close = false;
                top.allow_negation = false;
            }

            let can_strip = is_always_safe_rg_identity_escape(next)
                || (!in_class
                    && is_outside_class_safe_rg_identity_escape(next)
                    && !(next == ':' && out.ends_with("(?")))
                || (!in_class && !x_mode && next == '#');

            if can_strip {
                out.push(next);
                i += ch_len + next.len_utf8();
                continue;
            }

            if is_always_safe_rg_identity_escape(next)
                || is_outside_class_safe_rg_identity_escape(next)
                || next == '#'
            {
                has_preserved_safe_identity_escape = true;
            } else if !(is_rg_meta_escape(next)
                || is_valid_rg_letter_escape(next)
                || (x_mode && is_js_whitespace(next)))
            {
                has_unknown_escape = true;
            }

            out.push(ch);
            out.push(next);
            i += ch_len + next.len_utf8();
            continue;
        }

        if let Some(top) = class_stack.last_mut() {
            if x_mode && is_js_whitespace(ch) {
                out.push(ch);
                i += ch_len;
                continue;
            }
            if ch == '^' && top.allow_negation {
                top.allow_negation = false;
                out.push(ch);
                i += ch_len;
                continue;
            }
            if ch == ']' && top.allow_leading_close {
                top.allow_leading_close = false;
                top.allow_negation = false;
                out.push(ch);
                i += ch_len;
                continue;
            }
            if ch == '[' {
                top.allow_leading_close = false;
                top.allow_negation = false;
                class_stack.push(ClassState {
                    allow_leading_close: true,
                    allow_negation: true,
                });
                out.push(ch);
                i += ch_len;
                continue;
            }
            if ch == ']' {
                class_stack.pop();
                out.push(ch);
                i += ch_len;
                continue;
            }
            top.allow_leading_close = false;
            top.allow_negation = false;
            out.push(ch);
            i += ch_len;
            continue;
        }

        if ch == '[' {
            class_stack.push(ClassState {
                allow_leading_close: true,
                allow_negation: true,
            });
            out.push(ch);
            i += ch_len;
            continue;
        }

        if ch == '(' {
            if let Some(caps) = RG_INLINE_FLAG_RE.as_ref().and_then(|re| re.captures(rest))
                && let Some(full) = caps.get(0)
            {
                let on_flags = caps.get(1).map_or("", |m| m.as_str());
                let off_flags = caps.get(2).map_or("", |m| m.as_str());
                let closer = caps.get(3).map_or("", |m| m.as_str());
                if closer == ":" {
                    x_mode_stack.push(x_mode);
                    if on_flags.contains('x') {
                        x_mode = true;
                    }
                    if off_flags.contains('x') {
                        x_mode = false;
                    }
                    out.push_str(full.as_str());
                    i += full.as_str().len();
                    continue;
                }
                if !on_flags.is_empty() || !off_flags.is_empty() {
                    if on_flags.contains('x') {
                        x_mode = true;
                    }
                    if off_flags.contains('x') {
                        x_mode = false;
                    }
                    out.push_str(full.as_str());
                    i += full.as_str().len();
                    continue;
                }
            }
            x_mode_stack.push(x_mode);
            out.push(ch);
            i += ch_len;
            continue;
        }

        if ch == ')' {
            if let Some(prev) = x_mode_stack.pop() {
                x_mode = prev;
            }
            out.push(ch);
            i += ch_len;
            continue;
        }

        out.push(ch);
        i += ch_len;
    }

    RgEscapeAnalysis {
        sanitized: out,
        has_preserved_safe_identity_escape,
        has_unknown_escape,
    }
}

/// Checks whether a path or glob targets a hidden segment (ignoring `.` and `..`).
pub fn pattern_targets_hidden_path(raw: Option<&str>) -> bool {
    let Some(raw_str) = raw else {
        return false;
    };
    let trimmed = js_trim(raw_str);
    if trimmed.is_empty() || trimmed.starts_with('!') {
        return false;
    }
    let norm = trimmed.replace('\\', "/");
    let Some(re) = HIDDEN_DOT_RE.as_ref() else {
        return false;
    };
    for m in re.find_iter(&norm) {
        let rest = norm.get(m.end()..).unwrap_or("");
        let after_opt_dot = rest.strip_prefix('.').unwrap_or(rest);
        match after_opt_dot.chars().next() {
            None => {}
            Some(c) if matches!(c, '/' | ',' | '}' | ')') || is_js_whitespace(c) => {}
            Some(_) => return true,
        }
    }
    false
}

pub(crate) fn should_include_hidden(
    search_root: &Path,
    base_cwd: &Path,
    patterns: &[Option<&str>],
) -> bool {
    let rel_search_root = to_posix_path(&relative_path(base_cwd, search_root));
    if pattern_targets_hidden_path(Some(&rel_search_root)) {
        return true;
    }
    patterns.iter().any(|p| pattern_targets_hidden_path(*p))
}

fn glob_targets_lockfiles(glob: &str) -> bool {
    GLOB_LOCKFILE_RE
        .as_ref()
        .is_some_and(|re| re.is_match(glob))
}

fn glob_targets_minified(glob: &str) -> bool {
    GLOB_MINIFIED_RE
        .as_ref()
        .is_some_and(|re| re.is_match(glob))
}

fn glob_targets_sourcemaps(glob: &str) -> bool {
    GLOB_SOURCEMAP_RE
        .as_ref()
        .is_some_and(|re| re.is_match(glob))
}

pub(crate) fn glob_targets_dir(glob: &str, dir: &str) -> bool {
    if dir.is_empty() {
        return false;
    }
    let replaced = glob.replace('\\', "/");
    let normalized = GLOB_DOT_SLASH_RE.as_ref().map_or_else(
        || replaced.clone(),
        |re| re.replace_all(&replaced, "$1").into_owned(),
    );
    // Segment match equivalent to `(?:^|[/,{])dir(?:$|[/},])` without compiling a regex per directory.
    let mut search_from = 0usize;
    while let Some(rel_idx) = normalized.get(search_from..).and_then(|s| s.find(dir)) {
        let idx = search_from.saturating_add(rel_idx);
        let before = normalized.get(..idx).and_then(|s| s.chars().next_back());
        let after = normalized
            .get(idx.saturating_add(dir.len())..)
            .and_then(|s| s.chars().next());
        let before_ok = before.is_none_or(|c| matches!(c, '/' | ',' | '{'));
        let after_ok = after.is_none_or(|c| matches!(c, '/' | '}' | ','));
        if before_ok && after_ok {
            return true;
        }
        let advance = normalized
            .get(idx..)
            .and_then(|s| s.chars().next())
            .map_or(1, char::len_utf8);
        search_from = idx.saturating_add(advance);
    }
    false
}

pub(crate) fn resolve_noise_exclude_flags(
    positive_glob: Option<&str>,
    type_globs: Option<&[String]>,
) -> NoiseExcludeFlags {
    let targeted = |pred: fn(&str) -> bool| -> bool {
        positive_glob.is_some_and(pred) || type_globs.is_some_and(|gs| gs.iter().any(|g| pred(g)))
    };
    NoiseExcludeFlags {
        exclude_lockfiles: !targeted(glob_targets_lockfiles),
        exclude_minified: !targeted(glob_targets_minified),
        exclude_sourcemaps: !targeted(glob_targets_sourcemaps),
    }
}

pub(crate) fn is_noise_excluded_basename(basename: &str, flags: NoiseExcludeFlags) -> bool {
    if !flags.exclude_lockfiles && !flags.exclude_minified && !flags.exclude_sourcemaps {
        return false;
    }
    let lower = basename.to_ascii_lowercase();
    if flags.exclude_lockfiles && DEFAULT_LOCKFILE_LOWER_SET.contains(&lower) {
        return true;
    }
    if flags.exclude_minified
        && DEFAULT_MINIFIED_LOWER_SUFFIXES
            .iter()
            .any(|suffix| lower.ends_with(suffix))
    {
        return true;
    }
    if flags.exclude_sourcemaps
        && std::path::Path::new(&lower)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("map"))
    {
        return true;
    }
    false
}

/// Zero-allocation borrowed line iterator matching `split_lines_like_js`:
/// strips `\r` only immediately before `\n` and drops only a trailing empty slice after a final `\n`.
fn iter_lines_like_js(content: &str) -> impl Iterator<Item = &str> {
    let bytes = content.as_bytes();
    let mut start = 0usize;
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        if let Some(rel_nl) = memchr::memchr(b'\n', bytes.get(start..).unwrap_or(&[])) {
            let nl = start + rel_nl;
            let end = if nl > start && bytes.get(nl - 1).copied() == Some(b'\r') {
                nl - 1
            } else {
                nl
            };
            let line = content.get(start..end).unwrap_or("");
            start = nl + 1;
            Some(line)
        } else {
            done = true;
            let tail = content.get(start..).unwrap_or("");
            if tail.is_empty() { None } else { Some(tail) }
        }
    })
}

fn split_lines_like_js(content: &str) -> Vec<String> {
    iter_lines_like_js(content).map(str::to_string).collect()
}

fn multiline_match_spans(content: &str, regex: &Regex) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut previous_end: Option<usize> = None;
    let bytes = content.as_bytes();
    for m in regex.find_iter(content) {
        let start = m.start();
        let end = m.end();
        if start == content.len() && (content.is_empty() || content.ends_with('\n')) {
            break;
        }
        if start == end {
            let adj_prev = previous_end == Some(start);
            let between_crlf = start > 0
                && bytes.get(start - 1).copied() == Some(b'\r')
                && bytes.get(start).copied() == Some(b'\n');
            if adj_prev || between_crlf {
                continue;
            }
        }
        previous_end = Some(end);
        spans.push((start, end));
    }
    spans
}

fn multiline_match_lines(content: &str, regex: &Regex, limit: usize) -> Vec<MatchedLineInfo> {
    let mut results: Vec<MatchedLineInfo> = Vec::new();
    let bytes = content.as_bytes();
    let mut line = 0usize;
    let mut line_start = 0usize;
    let mut next_break = memchr::memchr(b'\n', bytes);

    for (start, raw_end) in multiline_match_spans(content, regex) {
        let end = if raw_end > start { raw_end - 1 } else { start };
        while let Some(nb) = next_break {
            if nb >= start {
                break;
            }
            line += 1;
            line_start = nb + 1;
            next_break = memchr::memchr(b'\n', bytes.get(line_start..).unwrap_or(&[]))
                .map(|off| line_start + off);
        }
        loop {
            if results.last().is_none_or(|r| r.line_index != line) {
                let raw_line_end = next_break.unwrap_or(content.len());
                let line_end = if raw_line_end > line_start
                    && bytes.get(raw_line_end - 1).copied() == Some(b'\r')
                {
                    raw_line_end - 1
                } else {
                    raw_line_end
                };
                let line_str = content.get(line_start..line_end).unwrap_or("");
                let ms_bytes = start.saturating_sub(line_start).min(line_str.len());
                let match_end_bytes = raw_end
                    .saturating_sub(line_start)
                    .max(ms_bytes)
                    .min(line_str.len());
                let match_start = utf16_len(line_str.get(..ms_bytes).unwrap_or(""));
                let match_end = utf16_len(line_str.get(..match_end_bytes).unwrap_or(""));
                results.push(MatchedLineInfo {
                    line_index: line,
                    match_start: Some(match_start),
                    match_end: Some(match_end),
                });
            }
            if results.len() >= limit {
                return results;
            }
            let Some(nb) = next_break else {
                break;
            };
            if nb >= end {
                break;
            }
            line += 1;
            line_start = nb + 1;
            next_break = memchr::memchr(b'\n', bytes.get(line_start..).unwrap_or(&[]))
                .map(|off| line_start + off);
        }
    }
    results
}

fn build_file_matches(
    rel_file: String,
    all_lines: &[String],
    kept_matches: &[MatchedLineInfo],
    context_lines: usize,
    encoding: TextFileEncoding,
) -> FileMatches {
    let mut line_map: BTreeMap<usize, SearchLine> = BTreeMap::new();
    for m in kept_matches {
        let m_idx = m.line_index;
        let from = m_idx.saturating_sub(context_lines);
        let to = (m_idx + context_lines).min(all_lines.len().saturating_sub(1));
        for j in from..=to {
            let ln = j + 1;
            let text = all_lines.get(j).cloned().unwrap_or_default();
            if j == m_idx {
                let already_match = line_map.get(&ln).is_some_and(|prev| prev.is_match);
                if !already_match {
                    line_map.insert(
                        ln,
                        SearchLine {
                            line_number: ln,
                            text,
                            is_match: true,
                            match_start: m.match_start,
                            match_end: m.match_end,
                        },
                    );
                }
            } else {
                line_map.entry(ln).or_insert(SearchLine {
                    line_number: ln,
                    text,
                    is_match: false,
                    match_start: None,
                    match_end: None,
                });
            }
        }
    }
    FileMatches {
        file: rel_file,
        lines: line_map.into_values().collect(),
        count: None,
        encoding: if encoding == TextFileEncoding::Gb18030 {
            Some(encoding)
        } else {
            None
        },
    }
}

fn compile_search_regex(
    query_type: SearchQueryType,
    pattern: &str,
    case_sensitive: bool,
    multiline: bool,
) -> Result<(Regex, String), String> {
    let build = |pat: &str| -> Result<Regex, regex::Error> {
        RegexBuilder::new(pat)
            .case_insensitive(!case_sensitive)
            .multi_line(multiline)
            .dot_matches_new_line(multiline)
            .crlf(multiline)
            .build()
    };
    if query_type == SearchQueryType::Text {
        let escaped = regex::escape(pattern);
        let re = build(&escaped).map_err(|e| format!("Invalid regex '{pattern}': {e}"))?;
        return Ok((re, escaped));
    }
    match build(pattern) {
        Ok(re) => Ok((re, pattern.to_string())),
        Err(err) => {
            let msg = err.to_string();
            if msg
                .to_ascii_lowercase()
                .contains("unrecognized escape sequence")
            {
                let analysis = analyze_rg_identity_escapes(pattern);
                if analysis.sanitized != pattern
                    && let Ok(re) = build(&analysis.sanitized)
                {
                    return Ok((re, analysis.sanitized));
                }
            }
            Err(format!("Invalid regex '{pattern}': {err}"))
        }
    }
}

struct ScannedFile {
    rel_file: String,
    lines: Vec<String>,
    matched_lines: Vec<MatchedLineInfo>,
    count: usize,
    file_truncated: bool,
    encoding: TextFileEncoding,
}

#[derive(Clone)]
struct ScanPlan {
    regex: Regex,
    whole_file_regex: Option<Regex>,
    regex_has_dollar: bool,
    literal_finder: Option<memmem::Finder<'static>>,
    can_raw_fmatch_fast_path: bool,
    pattern_is_ascii: bool,
    can_text_ci_precheck: bool,
    multiline: bool,
    output_mode: OutputMode,
    per_file_cap: usize,
    required_trigrams: Option<Vec<u32>>,
}

fn build_scan_plan(query: &SearchQuery, per_file_cap: usize) -> Result<ScanPlan, String> {
    let case_sensitive = query.case_sensitive != Some(false);
    let multiline = query.multiline == Some(true);
    let (regex, compiled_source) =
        compile_search_regex(query.query_type, &query.pattern, case_sensitive, multiline)?;

    let can_buf_precheck = query.query_type == SearchQueryType::Text
        && case_sensitive
        && !multiline
        && !query.pattern.is_empty()
        && !query.pattern.contains('\u{FFFD}');
    let literal_finder =
        can_buf_precheck.then(|| memmem::Finder::new(query.pattern.as_bytes()).into_owned());
    // Raw-byte FilesWithMatches fast path is only sound when a raw match guarantees a single-line
    // decoded match (no CR/LF crossing line boundaries and no BOM stripped during UTF-8 decoding).
    let can_raw_fmatch_fast_path =
        literal_finder.is_some() && !query.pattern.contains(['\n', '\r', '\u{FEFF}']);
    let pattern_is_ascii = query.pattern.is_ascii();
    let can_text_ci_precheck = query.query_type == SearchQueryType::Text
        && !case_sensitive
        && !multiline
        && !query.pattern.is_empty();
    let regex_has_dollar =
        query.query_type == SearchQueryType::Regex && query.pattern.contains('$');
    let regex_unsafe = query.query_type == SearchQueryType::Regex
        && REGEX_UNSAFE_WHOLE_FILE_RE
            .as_ref()
            .is_some_and(|re| re.is_match(&query.pattern));
    let whole_file_regex =
        if query.query_type == SearchQueryType::Regex && !multiline && !regex_unsafe {
            RegexBuilder::new(&compiled_source)
                .case_insensitive(!case_sensitive)
                .multi_line(true)
                .build()
                .ok()
        } else {
            None
        };
    let required_trigrams = if multiline {
        None
    } else if query.query_type == SearchQueryType::Text {
        if query.pattern.contains(['\n', '\r']) {
            None
        } else {
            extract_literal_query_trigrams(&query.pattern, case_sensitive)
        }
    } else if query.query_type == SearchQueryType::Regex {
        extract_conservative_regex_trigrams(&compiled_source, case_sensitive)
    } else {
        None
    };

    Ok(ScanPlan {
        regex,
        whole_file_regex,
        regex_has_dollar,
        literal_finder,
        can_raw_fmatch_fast_path,
        pattern_is_ascii,
        can_text_ci_precheck,
        multiline,
        output_mode: query.output_mode,
        per_file_cap,
        required_trigrams,
    })
}

fn read_scannable_file_bytes(abs_file: &Path) -> Result<Option<Vec<u8>>, bool> {
    match read_regular_file_bounded(abs_file, MAX_CONTENT_FILE_BYTES) {
        Ok(buf) => {
            if is_likely_binary(&buf) {
                Ok(None)
            } else {
                Ok(Some(buf))
            }
        }
        Err(err) => match err.kind() {
            std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput => Ok(None),
            std::io::ErrorKind::PermissionDenied => Err(true),
            _ => Err(false),
        },
    }
}

enum LazyDecodedBuffer {
    Unloaded,
    Failed,
    Decoded(DecodedTextBuffer),
}

impl LazyDecodedBuffer {
    fn get_or_decode(&mut self, abs_file: &Path, buf: &[u8]) -> Option<&DecodedTextBuffer> {
        if matches!(self, Self::Unloaded) {
            let label = abs_file.display().to_string();
            *self = match decode_text_buffer(
                buf,
                &DecodeTextBufferOptions {
                    decode_utf16: false,
                    allow_legacy_encoding: true,
                    file_path: Some(&label),
                },
            ) {
                Ok(decoded) => Self::Decoded(decoded),
                Err(_) => Self::Failed,
            };
        }
        match self {
            Self::Decoded(d) => Some(d),
            Self::Unloaded | Self::Failed => None,
        }
    }
}

fn scan_file_bytes(
    abs_file: &Path,
    rel_file: String,
    buf: &[u8],
    decoded_slot: &mut LazyDecodedBuffer,
    plan: &ScanPlan,
) -> Option<ScannedFile> {
    if let Some(ref finder) = plan.literal_finder
        && finder.find(buf).is_none()
        && (plan.pattern_is_ascii || std::str::from_utf8(buf).is_ok())
    {
        return None;
    }

    // Ultra-fast path for FilesWithMatches + safe single-line literal text:
    // if UTF-8 is valid (no GB18030 needed) and the needle is already present in `buf`,
    // we do not need to copy/decode or split lines at all.
    if plan.output_mode == OutputMode::FilesWithMatches
        && !plan.multiline
        && plan.can_raw_fmatch_fast_path
        && std::str::from_utf8(buf).is_ok()
    {
        return Some(ScannedFile {
            rel_file,
            lines: Vec::new(),
            matched_lines: vec![MatchedLineInfo {
                line_index: 0,
                match_start: Some(0),
                match_end: Some(0),
            }],
            count: 1,
            file_truncated: false,
            encoding: TextFileEncoding::Utf8,
        });
    }

    let decoded = decoded_slot.get_or_decode(abs_file, buf)?;
    let content = &decoded.content;
    if plan.can_text_ci_precheck && !plan.regex.is_match(content) {
        return None;
    }
    if let Some(wfr) = &plan.whole_file_regex
        && (!plan.regex_has_dollar || memchr::memchr(b'\r', buf).is_none())
        && !wfr.is_match(content)
    {
        return None;
    }

    let summary = matches!(
        plan.output_mode,
        OutputMode::Count | OutputMode::FilesWithMatches
    );
    let mut lines: Vec<String> = Vec::new();
    let mut matched_lines: Vec<MatchedLineInfo> = Vec::new();
    let mut count = 0usize;
    let mut file_truncated = false;

    if plan.multiline && summary {
        for _ in multiline_match_spans(content, &plan.regex) {
            count += 1;
            if plan.output_mode == OutputMode::FilesWithMatches {
                break;
            }
        }
    } else if plan.multiline {
        let cap = plan.per_file_cap.max(1);
        matched_lines = multiline_match_lines(content, &plan.regex, cap.saturating_add(1));
        if matched_lines.len() > cap {
            matched_lines.truncate(cap);
            file_truncated = true;
        }
        count = matched_lines.len();
        if count > 0 {
            lines = split_lines_like_js(content);
        }
    } else if summary {
        // Zero-allocation line scan over `&str` slices matching `split_lines_like_js` exactly.
        for line in iter_lines_like_js(content) {
            let matched = if let Some(ref f) = plan.literal_finder {
                f.find(line.as_bytes()).is_some()
            } else {
                plan.regex.is_match(line)
            };
            if matched {
                count += 1;
                if plan.output_mode == OutputMode::FilesWithMatches {
                    break;
                }
            }
        }
    } else {
        for (idx, line) in iter_lines_like_js(content).enumerate() {
            let hit: Option<(usize, usize)> = if let Some(ref f) = plan.literal_finder {
                f.find(line.as_bytes()).map(|start| {
                    let end = start + f.needle().len();
                    (start, end)
                })
            } else {
                plan.regex.find(line).map(|m| (m.start(), m.end()))
            };
            if let Some((start_b, end_b)) = hit {
                if matched_lines.len() >= plan.per_file_cap {
                    file_truncated = true;
                    break;
                }
                let ms = Some(utf16_len(line.get(..start_b).unwrap_or("")));
                let me = Some(utf16_len(line.get(..end_b).unwrap_or("")));
                matched_lines.push(MatchedLineInfo {
                    line_index: idx,
                    match_start: ms,
                    match_end: me,
                });
            }
        }
        count = matched_lines.len();
        if count > 0 {
            lines = split_lines_like_js(content);
        }
    }

    if count == 0 {
        return None;
    }
    Some(ScannedFile {
        rel_file,
        lines: if summary { Vec::new() } else { lines },
        matched_lines,
        count,
        file_truncated,
        encoding: decoded.encoding,
    })
}

fn scan_single_file(
    abs_file: &Path,
    rel_file: String,
    plan: &ScanPlan,
    rel_for_trigram: Option<String>,
    newly_indexed: &mut NewlyIndexedTrigrams,
) -> Result<Option<ScannedFile>, bool> {
    let Some(buf) = read_scannable_file_bytes(abs_file)? else {
        if let Some(rel_key) = rel_for_trigram {
            newly_indexed.push((rel_key, Some(Vec::new())));
        }
        return Ok(None);
    };
    if let Some(rel_key) = rel_for_trigram {
        newly_indexed.push((rel_key, extract_unique_trigrams(&buf)));
    }
    let mut decoded_slot = LazyDecodedBuffer::Unloaded;
    Ok(scan_file_bytes(
        abs_file,
        rel_file,
        &buf,
        &mut decoded_slot,
        plan,
    ))
}

pub(crate) async fn run_content_search_in_process(
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    budget: &QueryBudgetContext,
) -> Result<ContentSearchResult, String> {
    let max_results = clamp_usize_opt(query.max_results.as_ref(), 1, 200, 40);
    let context_lines = clamp_usize_opt(query.context_lines.as_ref(), 0, MAX_CONTEXT_LINES, 0);
    let summary = matches!(
        query.output_mode,
        OutputMode::Count | OutputMode::FilesWithMatches
    );
    let type_globs = resolve_file_type_globs(query.file_type.as_deref())?;
    let matches_type = FileTypeMatcher::new(type_globs.as_deref())?;
    let glob_negated = query.glob.as_deref().is_some_and(|g| g.starts_with('!'));
    let raw_glob = query
        .glob
        .as_deref()
        .map(|g| g.strip_prefix('!').unwrap_or(g));
    let glob_regex = match raw_glob {
        Some(g) => Some(glob_to_regex(g)?),
        None => None,
    };
    let positive_glob = if glob_negated { None } else { raw_glob };
    let noise_flags = resolve_noise_exclude_flags(positive_glob, type_globs.as_deref());
    let raw_glob_has_slash = raw_glob.is_some_and(|g| g.contains('/'));

    let glob_matches_file = Arc::new(
        move |rel_posix: &str, is_single_file_target: bool| -> bool {
            if !matches_type.matches_rel(rel_posix) {
                return false;
            }
            if !is_single_file_target {
                let base = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
                if is_noise_excluded_basename(base, noise_flags) {
                    return false;
                }
            }
            let Some(ref re) = glob_regex else {
                return true;
            };
            let mut matched = re.is_match(rel_posix);
            if !matched && !raw_glob_has_slash {
                let base = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
                matched = re.is_match(base);
            }
            if glob_negated { !matched } else { matched }
        },
    );

    let stat = tokio::fs::metadata(search_root)
        .await
        .map_err(|e| format!("Cannot access path '{}': {e}", search_root.display()))?;
    let is_file_target = stat.is_file();
    let per_file_cap = if is_file_target {
        max_results
    } else {
        max_results.min(50)
    };
    let plan = Arc::new(build_scan_plan(query, per_file_cap)?);

    let mut discovery_truncated = false;
    let mut discovery_budget_exceeded = false;
    let mut permission_denied_count = 0usize;

    let trigram_gen = current_trigram_gen();
    let target_files: Vec<(PathBuf, Option<String>, String)> = if is_file_target {
        let rel = relative_file(base_cwd, search_root);
        if glob_matches_file(&rel, true) {
            vec![(search_root.to_path_buf(), None, rel)]
        } else {
            Vec::new()
        }
    } else {
        let include_hidden = should_include_hidden(search_root, base_cwd, &[query.glob.as_deref()]);
        let ignore_dirs: Option<HashSet<String>> = positive_glob.and_then(|pg| {
            let targeted: Vec<&str> = DEFAULT_IGNORE_DIR_LIST
                .iter()
                .copied()
                .filter(|dir| glob_targets_dir(pg, dir))
                .collect();
            if targeted.is_empty() {
                None
            } else {
                let mut set: HashSet<String> = DEFAULT_IGNORE_DIR_LIST
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect();
                for dir in targeted {
                    set.remove(dir);
                }
                Some(set)
            }
        });
        let walk_remaining_ms = budget.effective_walk_timeout_ms();
        if walk_remaining_ms == 0 {
            return Ok(ContentSearchResult {
                files: Vec::new(),
                total_matches: 0,
                truncated: true,
                budget_exceeded: true,
                permission_denied: false,
            });
        }
        let root_rel = to_posix_path(&relative_path(base_cwd, search_root));
        let use_fast_prefix = root_rel.is_empty()
            || (!root_rel.starts_with("..") && !Path::new(&root_rel).is_absolute());
        let glob_prefix = if use_fast_prefix && !root_rel.is_empty() && raw_glob_has_slash {
            format!("{root_rel}/")
        } else {
            String::new()
        };
        let has_positive_glob = positive_glob.is_some();
        let has_narrowing_filter = query.file_type.is_some() || query.glob.is_some();
        let can_use_index_cache = !has_positive_glob && ignore_dirs.is_none();
        let root_owned = search_root.to_path_buf();
        let cwd_owned = base_cwd.to_path_buf();
        let dir_cache = budget.dir_cache.clone();
        let ignore_cache = budget.ignore_cache.clone();
        let walk_cache = budget.walk_cache.clone();
        let max_dirs = budget.walk_max_dirs;
        let gmf = Arc::clone(&glob_matches_file);

        let walked = tokio::task::spawn_blocking(move || {
            let filter = move |rel_posix: &str| -> bool {
                if glob_prefix.is_empty() {
                    gmf(rel_posix, false)
                } else {
                    gmf(&format!("{glob_prefix}{rel_posix}"), false)
                }
            };
            if can_use_index_cache {
                let mut res = match walk_cache.as_deref() {
                    Some(wc) => wc.get_or_walk(&root_owned, include_hidden, || {
                        get_or_build_content_file_index_sync(
                            &root_owned,
                            include_hidden,
                            true,
                            &cwd_owned,
                            8000,
                            max_dirs,
                            walk_remaining_ms,
                            dir_cache.as_deref(),
                            ignore_cache.as_deref(),
                        )
                    }),
                    None => get_or_build_content_file_index_sync(
                        &root_owned,
                        include_hidden,
                        true,
                        &cwd_owned,
                        8000,
                        max_dirs,
                        walk_remaining_ms,
                        dir_cache.as_deref(),
                        ignore_cache.as_deref(),
                    ),
                };
                if !(res.truncated && has_narrowing_filter) {
                    res.files.retain(|rel| filter(rel));
                    return res;
                }
            }
            walk_files_sync(
                &root_owned,
                &WalkOptions {
                    max_files: 8000,
                    include_hidden,
                    ignore_dirs: ignore_dirs.as_ref(),
                    file_filter: Some(&filter),
                    file_filter_overrides_ignore: has_positive_glob,
                    require_git_for_gitignore: true,
                    timeout_ms: Some(walk_remaining_ms),
                    max_dirs: Some(max_dirs),
                    dir_cache: dir_cache.as_deref(),
                    respect_gitignore: true,
                    ignore_cache: ignore_cache.as_deref(),
                    ignore_boundary_root: Some(&cwd_owned),
                    ..WalkOptions::default()
                },
            )
        })
        .await
        .map_err(|e| format!("content walk task failed: {e}"))?;

        discovery_truncated = walked.truncated;
        if walked.timed_out || walked.dirs_truncated {
            discovery_budget_exceeded = true;
        }
        permission_denied_count += walked.permission_denied_count;

        let mut raw_list: Vec<(PathBuf, String, String)> = walked
            .files
            .into_iter()
            .map(|rel| {
                let abs = search_root.join(&rel);
                let display_rel = if use_fast_prefix {
                    if root_rel.is_empty() {
                        rel.clone()
                    } else {
                        format!("{root_rel}/{rel}")
                    }
                } else {
                    relative_file(base_cwd, &abs)
                };
                (abs, rel, display_rel)
            })
            .collect();
        raw_list.sort_by(|a, b| cmp_utf16(&a.2, &b.2));

        let rel_refs: Vec<&str> = raw_list.iter().map(|(_, r, _)| r.as_str()).collect();
        let (indexed_mask, mut masks) = query_workspace_trigram_masks(
            search_root,
            &rel_refs,
            &[plan.required_trigrams.as_deref()],
        );
        let cand_mask = masks.pop().flatten();
        raw_list
            .into_iter()
            .enumerate()
            .filter_map(|(i, (abs, rel_from_root, display_rel))| {
                if cand_mask
                    .as_ref()
                    .is_some_and(|m| !m.get(i).copied().unwrap_or(true))
                {
                    return None;
                }
                let need_index = !indexed_mask.get(i).copied().unwrap_or(false);
                Some((abs, need_index.then_some(rel_from_root), display_rel))
            })
            .collect()
    };

    let mut files: Vec<FileMatches> = Vec::new();
    let mut total_matches = 0usize;
    let mut truncated = false;
    let mut any_file_truncated = false;
    let mut scan_timed_out = false;
    let mut newly_indexed_all: NewlyIndexedTrigrams = Vec::new();

    let chunks: Vec<Vec<(PathBuf, Option<String>, String)>> =
        target_files.chunks(16).map(<[_]>::to_vec).collect();
    let total_chunks = chunks.len();
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get().clamp(2, 8))
        .min(total_chunks.max(1));

    let stop_flag = Arc::new(AtomicBool::new(false));
    let call_deadline = budget.call_deadline;

    let mut join_set: JoinSet<ChunkTaskOutput> = JoinSet::new();
    let mut chunks_iter = chunks.into_iter().enumerate();
    let mut ready_chunks: BTreeMap<usize, (bool, ChunkScanResults)> = BTreeMap::new();
    let mut next_chunk_idx = 0usize;

    let spawn_chunk = |js: &mut JoinSet<ChunkTaskOutput>,
                       idx: usize,
                       batch: Vec<(PathBuf, Option<String>, String)>| {
        let plan_clone = Arc::clone(&plan);
        let stop_clone = Arc::clone(&stop_flag);
        js.spawn_blocking(move || {
            let mut timed_out = false;
            let mut results = Vec::with_capacity(batch.len());
            let mut chunk_trigrams: NewlyIndexedTrigrams = Vec::new();
            for (abs, rel_for_trigram, rel) in batch {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                if Instant::now() >= call_deadline {
                    timed_out = true;
                    break;
                }
                results.push(scan_single_file(
                    &abs,
                    rel,
                    &plan_clone,
                    rel_for_trigram,
                    &mut chunk_trigrams,
                ));
            }
            (idx, timed_out, results, chunk_trigrams)
        });
    };

    let mut cap_reached = false;
    let mut chunk_timed_out = false;
    let mut dispatch_timed_out = false;

    while !dispatch_timed_out && join_set.len() + ready_chunks.len() < workers {
        let Some((idx, batch)) = chunks_iter.next() else {
            break;
        };
        if Instant::now() >= call_deadline {
            dispatch_timed_out = true;
            stop_flag.store(true, Ordering::Relaxed);
            break;
        }
        spawn_chunk(&mut join_set, idx, batch);
    }

    let tokio_deadline = tokio::time::Instant::from_std(call_deadline);
    'collect: while !join_set.is_empty() {
        let joined = match tokio::time::timeout_at(tokio_deadline, join_set.join_next()).await {
            Ok(Some(res)) => res,
            Ok(None) => break,
            Err(_) => {
                dispatch_timed_out = true;
                stop_flag.store(true, Ordering::Relaxed);
                join_set.abort_all();
                break;
            }
        };
        let (chunk_idx, this_chunk_timed_out, batch_results, chunk_trigrams) = match joined {
            Ok(value) => value,
            Err(e) => {
                stop_flag.store(true, Ordering::Relaxed);
                return Err(format!("content scan batch failed: {e}"));
            }
        };
        if !chunk_trigrams.is_empty() {
            newly_indexed_all.extend(chunk_trigrams);
        }
        ready_chunks.insert(chunk_idx, (this_chunk_timed_out, batch_results));

        while let Some((timed_out, batch_results)) = ready_chunks.remove(&next_chunk_idx) {
            next_chunk_idx += 1;
            for res in batch_results {
                let item = match res {
                    Ok(Some(v)) => v,
                    Ok(None) => continue,
                    Err(is_perm) => {
                        if is_perm {
                            permission_denied_count += 1;
                        }
                        continue;
                    }
                };
                if summary {
                    if files.len() == max_results {
                        cap_reached = true;
                        stop_flag.store(true, Ordering::Relaxed);
                        break;
                    }
                    files.push(FileMatches {
                        file: item.rel_file,
                        lines: Vec::new(),
                        count: Some(item.count),
                        encoding: if item.encoding == TextFileEncoding::Gb18030 {
                            Some(item.encoding)
                        } else {
                            None
                        },
                    });
                    continue;
                }
                if item.file_truncated {
                    any_file_truncated = true;
                }
                if total_matches + item.matched_lines.len() > max_results {
                    let remaining = max_results.saturating_sub(total_matches);
                    if remaining > 0 {
                        let kept = item.matched_lines.get(..remaining).unwrap_or(&[]);
                        files.push(build_file_matches(
                            item.rel_file,
                            &item.lines,
                            kept,
                            context_lines,
                            item.encoding,
                        ));
                        total_matches += kept.len();
                    }
                    cap_reached = true;
                    stop_flag.store(true, Ordering::Relaxed);
                    break;
                }
                total_matches += item.matched_lines.len();
                files.push(build_file_matches(
                    item.rel_file,
                    &item.lines,
                    &item.matched_lines,
                    context_lines,
                    item.encoding,
                ));
            }
            if cap_reached {
                join_set.abort_all();
                break 'collect;
            }
            if timed_out {
                chunk_timed_out = true;
                stop_flag.store(true, Ordering::Relaxed);
                join_set.abort_all();
                break 'collect;
            }
        }

        while !dispatch_timed_out && join_set.len() + ready_chunks.len() < workers {
            let Some((idx, batch)) = chunks_iter.next() else {
                break;
            };
            if Instant::now() >= call_deadline {
                dispatch_timed_out = true;
                stop_flag.store(true, Ordering::Relaxed);
                break;
            }
            spawn_chunk(&mut join_set, idx, batch);
        }
    }

    if !newly_indexed_all.is_empty() && !is_file_target {
        record_workspace_trigrams(search_root, trigram_gen, newly_indexed_all);
    }

    if cap_reached {
        truncated = true;
    } else if chunk_timed_out || dispatch_timed_out {
        scan_timed_out = true;
        truncated = true;
    }

    Ok(ContentSearchResult {
        files,
        total_matches,
        truncated: truncated || any_file_truncated || discovery_truncated,
        budget_exceeded: discovery_budget_exceeded || scan_timed_out,
        permission_denied: permission_denied_count > 0,
    })
}

struct FusedQuerySpec {
    slot: usize,
    max_results: usize,
    context_lines: usize,
    summary: bool,
    matches_type: FileTypeMatcher,
    noise_flags: NoiseExcludeFlags,
    glob_regex: Option<Regex>,
    glob_negated: bool,
    raw_glob_has_slash: bool,
    glob_prefix: String,
    plan: ScanPlan,
    stop_flag: AtomicBool,
}

impl FusedQuerySpec {
    fn matches_file(&self, rel_from_root: &str) -> bool {
        let candidate = if self.glob_prefix.is_empty() {
            std::borrow::Cow::Borrowed(rel_from_root)
        } else {
            std::borrow::Cow::Owned(format!("{}{rel_from_root}", self.glob_prefix))
        };
        if !self.matches_type.matches_rel(&candidate) {
            return false;
        }
        let base = candidate.rsplit('/').next().unwrap_or(&candidate);
        if is_noise_excluded_basename(base, self.noise_flags) {
            return false;
        }
        let Some(ref re) = self.glob_regex else {
            return true;
        };
        let mut matched = re.is_match(&candidate);
        if !matched && !self.raw_glob_has_slash {
            matched = re.is_match(base);
        }
        if self.glob_negated { !matched } else { matched }
    }
}

struct FusedCollector {
    files: Vec<FileMatches>,
    total_matches: usize,
    truncated: bool,
    any_file_truncated: bool,
    cap_reached: bool,
    permission_denied_count: usize,
}

impl FusedCollector {
    const fn new() -> Self {
        Self {
            files: Vec::new(),
            total_matches: 0,
            truncated: false,
            any_file_truncated: false,
            cap_reached: false,
            permission_denied_count: 0,
        }
    }
}

type FusedFileEntry = (usize, bool, PathBuf, String, String);
type FusedChunkHits = Vec<(usize, Result<ScannedFile, bool>)>;
type FusedChunkOutput = (usize, bool, FusedChunkHits, NewlyIndexedTrigrams);

/// Returns `true` when a directory-targeted `Text`/`Regex`/`Symbol` query can safely join a
/// fused single-walk + single-read batch without changing gitignore-override semantics.
pub(crate) fn is_fusable_directory_content_query(query: &SearchQuery) -> bool {
    let has_positive_glob = query
        .glob
        .as_deref()
        .is_some_and(|g| !g.is_empty() && !g.starts_with('!'));
    !has_positive_glob
}

/// Runs multiple directory-targeted content queries sharing `(search_root, include_hidden)`
/// using ONE shared file walk (`FILE_INDEX_CACHE`-backed) and ONE bounded read per file.
pub(crate) async fn run_fused_content_searches_in_process(
    queries: &[SearchQuery],
    search_root: &Path,
    base_cwd: &Path,
    include_hidden: bool,
    budget: &QueryBudgetContext,
) -> Vec<Result<ContentSearchResult, String>> {
    let q_count = queries.len();
    let mut results: Vec<Option<Result<ContentSearchResult, String>>> =
        (0..q_count).map(|_| None).collect();

    let root_rel = to_posix_path(&relative_path(base_cwd, search_root));
    let use_fast_prefix =
        root_rel.is_empty() || (!root_rel.starts_with("..") && !Path::new(&root_rel).is_absolute());

    let mut specs: Vec<FusedQuerySpec> = Vec::with_capacity(q_count);
    for (slot, query) in queries.iter().enumerate() {
        let max_results = clamp_usize_opt(query.max_results.as_ref(), 1, 200, 40);
        let context_lines = clamp_usize_opt(query.context_lines.as_ref(), 0, MAX_CONTEXT_LINES, 0);
        let summary = matches!(
            query.output_mode,
            OutputMode::Count | OutputMode::FilesWithMatches
        );
        let per_file_cap = max_results.min(50);

        let compiled = (|| -> Result<FusedQuerySpec, String> {
            let type_globs = resolve_file_type_globs(query.file_type.as_deref())?;
            let matches_type = FileTypeMatcher::new(type_globs.as_deref())?;
            let glob_negated = query.glob.as_deref().is_some_and(|g| g.starts_with('!'));
            let raw_glob = query
                .glob
                .as_deref()
                .map(|g| g.strip_prefix('!').unwrap_or(g));
            let glob_regex = match raw_glob {
                Some(g) => Some(glob_to_regex(g)?),
                None => None,
            };
            let positive_glob = if glob_negated { None } else { raw_glob };
            let noise_flags = resolve_noise_exclude_flags(positive_glob, type_globs.as_deref());
            let raw_glob_has_slash = raw_glob.is_some_and(|g| g.contains('/'));
            let glob_prefix = if use_fast_prefix && !root_rel.is_empty() && raw_glob_has_slash {
                format!("{root_rel}/")
            } else {
                String::new()
            };
            let plan = build_scan_plan(query, per_file_cap)?;
            Ok(FusedQuerySpec {
                slot,
                max_results,
                context_lines,
                summary,
                matches_type,
                noise_flags,
                glob_regex,
                glob_negated,
                raw_glob_has_slash,
                glob_prefix,
                plan,
                stop_flag: AtomicBool::new(false),
            })
        })();

        match compiled {
            Ok(spec) => specs.push(spec),
            Err(err) => {
                if let Some(entry) = results.get_mut(slot) {
                    *entry = Some(Err(err));
                }
            }
        }
    }

    if specs.is_empty() {
        return results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(String::from("fused content query missing result"))))
            .collect();
    }

    let walk_remaining_ms = budget.effective_walk_timeout_ms();
    if walk_remaining_ms == 0 {
        for spec in &specs {
            if let Some(entry) = results.get_mut(spec.slot) {
                *entry = Some(Ok(ContentSearchResult {
                    files: Vec::new(),
                    total_matches: 0,
                    truncated: true,
                    budget_exceeded: true,
                    permission_denied: false,
                }));
            }
        }
        return results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(String::from("fused content query missing result"))))
            .collect();
    }

    let root_owned = search_root.to_path_buf();
    let cwd_owned = base_cwd.to_path_buf();
    let dir_cache = budget.dir_cache.clone();
    let ignore_cache = budget.ignore_cache.clone();
    let walk_cache = budget.walk_cache.clone();
    let max_dirs = budget.walk_max_dirs;

    let walked = match tokio::task::spawn_blocking(move || match walk_cache.as_deref() {
        Some(wc) => wc.get_or_walk(&root_owned, include_hidden, || {
            get_or_build_content_file_index_sync(
                &root_owned,
                include_hidden,
                true,
                &cwd_owned,
                8000,
                max_dirs,
                walk_remaining_ms,
                dir_cache.as_deref(),
                ignore_cache.as_deref(),
            )
        }),
        None => get_or_build_content_file_index_sync(
            &root_owned,
            include_hidden,
            true,
            &cwd_owned,
            8000,
            max_dirs,
            walk_remaining_ms,
            dir_cache.as_deref(),
            ignore_cache.as_deref(),
        ),
    })
    .await
    {
        Ok(w) => w,
        Err(e) => {
            let msg = format!("content walk task failed: {e}");
            for spec in &specs {
                if let Some(entry) = results.get_mut(spec.slot) {
                    *entry = Some(Err(msg.clone()));
                }
            }
            return results
                .into_iter()
                .map(|r| r.unwrap_or_else(|| Err(msg.clone())))
                .collect();
        }
    };

    let discovery_truncated = walked.truncated;
    let discovery_budget_exceeded = walked.timed_out || walked.dirs_truncated;
    let walk_perm_denied = walked.permission_denied_count;

    // If the shared unfiltered walk hit the 8,000-file cap, queries with narrowing `fileType` or
    // `glob` filters might have had their matching files crowded out by unrelated files.
    // Re-run only those narrowed queries through the filtered walk path so recall is preserved.
    let mut deferred_narrowed: Vec<usize> = Vec::new();
    if discovery_truncated {
        let mut kept_specs = Vec::with_capacity(specs.len());
        for spec in specs {
            let slot = spec.slot;
            let has_narrowing = queries
                .get(slot)
                .is_some_and(|q| q.file_type.is_some() || q.glob.is_some());
            if has_narrowing {
                deferred_narrowed.push(slot);
            } else {
                kept_specs.push(spec);
            }
        }
        specs = kept_specs;
    }

    for slot in deferred_narrowed {
        if let Some(q) = queries.get(slot) {
            let res = run_content_search_in_process(q, search_root, base_cwd, budget).await;
            if let Some(entry) = results.get_mut(slot) {
                *entry = Some(res);
            }
        }
    }

    if specs.is_empty() {
        return results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(String::from("fused content query missing result"))))
            .collect();
    }

    let trigram_gen = current_trigram_gen();
    let mut raw_target_files: Vec<(PathBuf, String, String)> = walked
        .files
        .into_iter()
        .map(|rel| {
            let abs = search_root.join(&rel);
            let display_rel = if use_fast_prefix {
                if root_rel.is_empty() {
                    rel.clone()
                } else {
                    format!("{root_rel}/{rel}")
                }
            } else {
                relative_file(base_cwd, &abs)
            };
            (abs, rel, display_rel)
        })
        .collect();
    raw_target_files.sort_by(|a, b| cmp_utf16(&a.2, &b.2));

    let rel_refs: Vec<&str> = raw_target_files
        .iter()
        .map(|(_, r, _)| r.as_str())
        .collect();
    let spec_tris: Vec<Option<&[u32]>> = specs
        .iter()
        .map(|s| s.plan.required_trigrams.as_deref())
        .collect();
    let (indexed_mask, spec_masks) =
        query_workspace_trigram_masks(search_root, &rel_refs, &spec_tris);
    let target_files: Vec<FusedFileEntry> = raw_target_files
        .into_iter()
        .enumerate()
        .filter_map(|(file_idx, (abs, rel, display_rel))| {
            // Skip files pruned by EVERY spec in the fused batch without ever enqueueing them!
            let any_spec_might_match = spec_masks.iter().any(|m| {
                m.as_ref()
                    .is_none_or(|mask| mask.get(file_idx).copied().unwrap_or(true))
            });
            if !any_spec_might_match {
                return None;
            }
            let is_indexed = indexed_mask.get(file_idx).copied().unwrap_or(false);
            Some((file_idx, is_indexed, abs, rel, display_rel))
        })
        .collect();
    let spec_masks_arc = Arc::new(spec_masks);

    let specs_arc = Arc::new(specs);
    let active_queries = Arc::new(AtomicUsize::new(specs_arc.len()));
    let global_stop = Arc::new(AtomicBool::new(false));
    let call_deadline = budget.call_deadline;

    let chunks: Vec<Vec<FusedFileEntry>> = target_files.chunks(32).map(<[_]>::to_vec).collect();
    let total_chunks = chunks.len();
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get().clamp(2, 8))
        .min(total_chunks.max(1));

    let mut join_set: JoinSet<FusedChunkOutput> = JoinSet::new();
    let mut chunks_iter = chunks.into_iter().enumerate();
    let mut ready_chunks: BTreeMap<usize, (bool, FusedChunkHits)> = BTreeMap::new();
    let mut next_chunk_idx = 0usize;
    let mut newly_indexed_all: NewlyIndexedTrigrams = Vec::new();

    let spawn_chunk = |js: &mut JoinSet<FusedChunkOutput>,
                       idx: usize,
                       batch: Vec<FusedFileEntry>| {
        let specs_clone = Arc::clone(&specs_arc);
        let masks_clone = Arc::clone(&spec_masks_arc);
        let active_clone = Arc::clone(&active_queries);
        let stop_clone = Arc::clone(&global_stop);
        js.spawn_blocking(move || {
            let mut timed_out = false;
            let mut hits: FusedChunkHits = Vec::new();
            let mut chunk_trigrams: NewlyIndexedTrigrams = Vec::new();
            let mut wanted: Vec<usize> = Vec::with_capacity(specs_clone.len());
            for (file_idx, is_indexed, abs, rel_from_root, display_rel) in batch {
                if stop_clone.load(Ordering::Relaxed) || active_clone.load(Ordering::Relaxed) == 0 {
                    break;
                }
                if Instant::now() >= call_deadline {
                    timed_out = true;
                    break;
                }
                wanted.clear();
                for (si, spec) in specs_clone.iter().enumerate() {
                    if !spec.stop_flag.load(Ordering::Relaxed)
                        && masks_clone
                            .get(si)
                            .and_then(Option::as_ref)
                            .is_none_or(|m| m.get(file_idx).copied().unwrap_or(true))
                        && spec.matches_file(&rel_from_root)
                    {
                        wanted.push(si);
                    }
                }
                if wanted.is_empty() {
                    continue;
                }
                let buf = match read_scannable_file_bytes(&abs) {
                    Ok(Some(b)) => b,
                    Ok(None) => {
                        if !is_indexed {
                            chunk_trigrams.push((rel_from_root, Some(Vec::new())));
                        }
                        continue;
                    }
                    Err(is_perm) => {
                        if is_perm {
                            for &si in &wanted {
                                hits.push((si, Err(true)));
                            }
                        }
                        continue;
                    }
                };
                if !is_indexed {
                    chunk_trigrams.push((rel_from_root, extract_unique_trigrams(&buf)));
                }
                let mut decoded_slot = LazyDecodedBuffer::Unloaded;
                for &si in &wanted {
                    let Some(spec) = specs_clone.get(si) else {
                        continue;
                    };
                    if spec.stop_flag.load(Ordering::Relaxed) {
                        continue;
                    }
                    if let Some(scanned) = scan_file_bytes(
                        &abs,
                        display_rel.clone(),
                        &buf,
                        &mut decoded_slot,
                        &spec.plan,
                    ) {
                        hits.push((si, Ok(scanned)));
                    }
                }
            }
            (idx, timed_out, hits, chunk_trigrams)
        });
    };

    let mut collectors: Vec<FusedCollector> = (0..specs_arc.len())
        .map(|_| FusedCollector::new())
        .collect();
    let mut chunk_timed_out = false;
    let mut dispatch_timed_out = false;
    let mut worker_error: Option<String> = None;

    while !dispatch_timed_out && join_set.len() + ready_chunks.len() < workers {
        let Some((idx, batch)) = chunks_iter.next() else {
            break;
        };
        if Instant::now() >= call_deadline {
            dispatch_timed_out = true;
            global_stop.store(true, Ordering::Relaxed);
            break;
        }
        spawn_chunk(&mut join_set, idx, batch);
    }

    let tokio_deadline = tokio::time::Instant::from_std(call_deadline);
    'collect: while !join_set.is_empty() {
        let joined = match tokio::time::timeout_at(tokio_deadline, join_set.join_next()).await {
            Ok(Some(res)) => res,
            Ok(None) => break,
            Err(_) => {
                dispatch_timed_out = true;
                global_stop.store(true, Ordering::Relaxed);
                join_set.abort_all();
                break;
            }
        };
        let (chunk_idx, this_chunk_timed_out, batch_hits, chunk_trigrams) = match joined {
            Ok(value) => value,
            Err(e) => {
                global_stop.store(true, Ordering::Relaxed);
                join_set.abort_all();
                worker_error = Some(format!("content scan batch failed: {e}"));
                break;
            }
        };
        if !chunk_trigrams.is_empty() {
            newly_indexed_all.extend(chunk_trigrams);
        }
        ready_chunks.insert(chunk_idx, (this_chunk_timed_out, batch_hits));

        while let Some((timed_out, batch_hits)) = ready_chunks.remove(&next_chunk_idx) {
            next_chunk_idx += 1;
            for (si, item_res) in batch_hits {
                let (Some(spec), Some(col)) = (specs_arc.get(si), collectors.get_mut(si)) else {
                    continue;
                };
                if col.cap_reached {
                    continue;
                }
                let item = match item_res {
                    Ok(v) => v,
                    Err(is_perm) => {
                        if is_perm {
                            col.permission_denied_count += 1;
                        }
                        continue;
                    }
                };
                if spec.summary {
                    if col.files.len() == spec.max_results {
                        col.cap_reached = true;
                        if !spec.stop_flag.swap(true, Ordering::Relaxed) {
                            active_queries.fetch_sub(1, Ordering::Relaxed);
                        }
                        continue;
                    }
                    col.files.push(FileMatches {
                        file: item.rel_file,
                        lines: Vec::new(),
                        count: Some(item.count),
                        encoding: if item.encoding == TextFileEncoding::Gb18030 {
                            Some(item.encoding)
                        } else {
                            None
                        },
                    });
                    continue;
                }
                if item.file_truncated {
                    col.any_file_truncated = true;
                }
                if col.total_matches + item.matched_lines.len() > spec.max_results {
                    let remaining = spec.max_results.saturating_sub(col.total_matches);
                    if remaining > 0 {
                        let kept = item.matched_lines.get(..remaining).unwrap_or(&[]);
                        col.files.push(build_file_matches(
                            item.rel_file,
                            &item.lines,
                            kept,
                            spec.context_lines,
                            item.encoding,
                        ));
                        col.total_matches += kept.len();
                    }
                    col.cap_reached = true;
                    if !spec.stop_flag.swap(true, Ordering::Relaxed) {
                        active_queries.fetch_sub(1, Ordering::Relaxed);
                    }
                    continue;
                }
                col.total_matches += item.matched_lines.len();
                col.files.push(build_file_matches(
                    item.rel_file,
                    &item.lines,
                    &item.matched_lines,
                    spec.context_lines,
                    item.encoding,
                ));
            }
            if active_queries.load(Ordering::Relaxed) == 0 {
                global_stop.store(true, Ordering::Relaxed);
                join_set.abort_all();
                break 'collect;
            }
            if timed_out {
                chunk_timed_out = true;
                global_stop.store(true, Ordering::Relaxed);
                join_set.abort_all();
                break 'collect;
            }
        }

        while !dispatch_timed_out
            && !global_stop.load(Ordering::Relaxed)
            && join_set.len() + ready_chunks.len() < workers
        {
            let Some((idx, batch)) = chunks_iter.next() else {
                break;
            };
            if Instant::now() >= call_deadline {
                dispatch_timed_out = true;
                global_stop.store(true, Ordering::Relaxed);
                break;
            }
            spawn_chunk(&mut join_set, idx, batch);
        }
    }

    if !newly_indexed_all.is_empty() {
        record_workspace_trigrams(search_root, trigram_gen, newly_indexed_all);
    }

    for (spec, mut col) in specs_arc.iter().zip(collectors) {
        let out = if let Some(ref err_msg) = worker_error {
            Err(err_msg.clone())
        } else {
            let mut scan_timed_out = false;
            if col.cap_reached {
                col.truncated = true;
            } else if chunk_timed_out || dispatch_timed_out {
                scan_timed_out = true;
                col.truncated = true;
            }
            Ok(ContentSearchResult {
                files: col.files,
                total_matches: col.total_matches,
                truncated: col.truncated || col.any_file_truncated || discovery_truncated,
                budget_exceeded: discovery_budget_exceeded || scan_timed_out,
                permission_denied: (col.permission_denied_count + walk_perm_denied) > 0,
            })
        };
        if let Some(entry) = results.get_mut(spec.slot) {
            *entry = Some(out);
        }
    }

    results
        .into_iter()
        .map(|r| r.unwrap_or_else(|| Err(String::from("fused content query missing result"))))
        .collect()
}
