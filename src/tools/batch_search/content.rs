//! In-process `text` and `regex` content search (`src/tools/batch-search.ts`).

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Instant;

use memchr::memmem;
use regex::{Regex, RegexBuilder};
use tokio::task::JoinSet;

use crate::utils::fs_utils::{
    DEFAULT_IGNORE_DIR_LIST, DecodeTextBufferOptions, DecodedTextBuffer, TextFileEncoding,
    WalkOptions, decode_text_buffer, detect_utf16_bom, glob_to_regex, is_likely_binary,
    read_regular_file_bounded, relative_path, resolve_path, to_posix_path, walk_files_sync,
};
use crate::utils::utf16::{cmp_utf16, is_js_whitespace, js_trim, utf16_len};
use crate::utils::workspace_cache::SharedWalkResult;

use super::{OutputMode, QueryBudgetContext, SearchQuery, SearchQueryType, clamp_usize_opt};

pub const MAX_CONTEXT_LINES: usize = 20;
/// The largest file that a content search reads. An answer names each file above it.
const MAX_CONTENT_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// Files up to this size are indexed and scanned in parallel. Larger ones are read one at a time.
const MAX_ORDINARY_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// How much one scan reads from files above the ordinary size, so that a folder of large data
/// files cannot use up the time for the source files next to it.
const MAX_LARGE_FILE_BYTES_PER_SCAN: u64 = 128 * 1024 * 1024;
/// How long a query works on all large files that it does not name, and how long a scan waits for
/// the large files of other searches. In microseconds.
const MAX_LARGE_FILE_MICROS: u64 = 3_000_000;
/// The most files that one search lists.
const MAX_WALK_FILES: usize = 8000;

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
    pub is_generated_header: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ContentSearchResult {
    pub files: Vec<FileMatches>,
    pub total_matches: usize,
    pub truncated: bool,
    pub budget_exceeded: bool,
    pub permission_denied: bool,
    pub skipped: SkippedFiles,
    /// The folder has more files than one search lists.
    pub reached_file_limit: bool,
}

impl ContentSearchResult {
    pub(super) fn incomplete(&self) -> bool {
        self.budget_exceeded
            || self.reached_file_limit
            || self.permission_denied
            || !self.skipped.is_empty()
    }

    /// Names what the answer does not cover. Empty when every file was searched.
    pub(crate) fn unsearched_note(&self) -> String {
        let mut note = self.skipped.warning();
        if self.reached_file_limit {
            let _ = write!(
                note,
                "\n[warning: only the first {MAX_WALK_FILES} files were searched; narrow 'path', 'glob' or 'fileType']"
            );
        }
        if self.permission_denied {
            note.push_str(PERMISSION_DENIED_WARNING);
        }
        note
    }

    /// The answer when the call's time ran out before this query could start.
    fn out_of_budget() -> Self {
        Self {
            truncated: true,
            budget_exceeded: true,
            ..Self::default()
        }
    }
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

pub(crate) struct CompiledContentFilter {
    pub(super) matches_type: FileTypeMatcher,
    pub(super) noise_flags: NoiseExcludeFlags,
    pub(super) glob_regex: Option<Regex>,
    pub(super) glob_negated: bool,
    pub(super) raw_glob_has_slash: bool,
    pub(super) positive_glob: Option<String>,
    pub(super) glob_prefix: String,
}

impl CompiledContentFilter {
    pub(crate) fn compile(
        query: &SearchQuery,
        use_fast_prefix: bool,
        root_rel: &str,
    ) -> Result<Self, String> {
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
        Ok(Self {
            matches_type,
            noise_flags,
            glob_regex,
            glob_negated,
            raw_glob_has_slash,
            positive_glob: positive_glob.map(str::to_owned),
            glob_prefix,
        })
    }

    pub(crate) fn matches_rel(&self, rel_from_root: &str, is_single_file_target: bool) -> bool {
        let candidate = if self.glob_prefix.is_empty() || is_single_file_target {
            std::borrow::Cow::Borrowed(rel_from_root)
        } else {
            std::borrow::Cow::Owned(format!("{}{rel_from_root}", self.glob_prefix))
        };
        if !self.matches_type.matches_rel(&candidate) {
            return false;
        }
        let base = candidate.rsplit('/').next().unwrap_or(&candidate);
        if !is_single_file_target && is_noise_excluded_basename(base, self.noise_flags) {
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

/// Lists every file a content search of `root` covers, before the query's own path filters.
/// Queries of one call share one walk.
pub(crate) fn walk_content_files_sync(
    root: &Path,
    cwd: &Path,
    include_hidden: bool,
    walk_remaining_ms: u64,
    budget: &QueryBudgetContext,
) -> SharedWalkResult {
    let run = || {
        let walked = walk_files_sync(
            root,
            &WalkOptions {
                max_files: MAX_WALK_FILES,
                include_hidden,
                require_git_for_gitignore: true,
                timeout_ms: Some(walk_remaining_ms),
                max_dirs: Some(budget.walk_max_dirs),
                dir_cache: budget.dir_cache.as_deref(),
                respect_gitignore: true,
                ignore_cache: budget.ignore_cache.as_deref(),
                ignore_boundary_root: Some(cwd),
                ..WalkOptions::default()
            },
        );
        walked.record_reuse();
        walked.into()
    };
    match budget.walk_cache.as_deref() {
        Some(shared) => shared.get_or_walk(root, include_hidden, run),
        None => run(),
    }
}

mod scan;
use scan::{
    FileContents, LazyDecodedBuffer, ReadFile, ScanPlan, ScannedFile, build_file_matches,
    build_scan_plan, read_scannable_file, scan_file_bytes,
};
mod pipeline;
mod single;
mod skipped;
use skipped::{SkipReason, SkippedFile, SkippedFiles};
pub(crate) mod warm;
pub(crate) use single::{run_content_search_in_process, walk_content_files_for_query_sync};
mod fused;
pub(crate) use fused::{is_fusable_directory_content_query, run_fused_content_searches_in_process};
