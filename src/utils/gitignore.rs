//! Port of `src/utils/gitignore.ts`.
//!
//! Custom iterative two-pointer wildmatch (`O(P*T)` per segment, `O(P*S)` across segments)
//! with zero regex backtracking, matching ripgrep's ignore precedence plus `.antigravityignore`:
//! `.antigravityignore` (3) > `.rgignore` (2) > `.ignore` (1) > `.gitignore` & `.git/info/exclude` (0).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use regex::Regex;

use crate::utils::fs_utils::{home_dir, read_regular_file_nofollow_bounded};

mod chain;
pub(crate) use chain::RuleChain;

pub type IgnoreRulePriority = u8; // 0, 1, 2, or 3

pub const MAX_IGNORE_FILE_BYTES: u64 = 256 * 1024;
pub const MAX_IGNORE_PATTERN_LENGTH: usize = 1024;
pub const MAX_IGNORE_RULES_PER_FILE: usize = 4096;
pub const DEFAULT_MAX_IGNORE_CACHE_ENTRIES: usize = 4096;

pub(crate) const IGNORE_FILENAMES: [&str; 4] =
    [".gitignore", ".ignore", ".rgignore", ".antigravityignore"];
const NON_GIT_IGNORE_FILENAMES: [&str; 3] = [".ignore", ".rgignore", ".antigravityignore"];
const STACK_PATH_SEGS_CAP: usize = 16;

static GITDIR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?im)^gitdir:\s*(.+)$").ok());

#[derive(Debug, Clone, PartialEq, Eq)]
enum SegmentCharToken {
    Star,
    Qmark,
    Lit(char),
    Class {
        negated: bool,
        singles: Vec<char>,
        ranges: Vec<(char, char)>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PatternSegment {
    Globstar { require_one: bool },
    Seg(Vec<SegmentCharToken>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FastMatcher {
    BasenameExact(String),
    BasenameSuffix(String),
    PathExact(String),
    General,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitignoreRule {
    pub base_dir: String,
    pub negated: bool,
    pub dir_only: bool,
    pub anchored: bool,
    pub priority: IgnoreRulePriority,
    base_dir_depth: u16,
    fast: FastMatcher,
    segments: Vec<PatternSegment>,
    pub raw: String,
}

fn compute_base_dir_depth(norm_base: &str) -> u16 {
    if norm_base.is_empty() {
        1
    } else {
        let slashes = norm_base.bytes().filter(|&b| b == b'/').count();
        u16::try_from(slashes.saturating_add(2)).unwrap_or(u16::MAX)
    }
}

fn tokens_to_literal(tokens: &[SegmentCharToken]) -> Option<String> {
    let mut out = String::with_capacity(tokens.len());
    for tok in tokens {
        match tok {
            SegmentCharToken::Lit(ch) => out.push(*ch),
            _ => return None,
        }
    }
    Some(out)
}

fn build_fast_matcher(anchored: bool, segments: &[PatternSegment]) -> FastMatcher {
    if !anchored && segments.len() == 1 {
        if let Some(PatternSegment::Seg(tokens)) = segments.first() {
            if let Some(lit) = tokens_to_literal(tokens) {
                return FastMatcher::BasenameExact(lit);
            }
            if matches!(tokens.first(), Some(SegmentCharToken::Star))
                && tokens.len() >= 2
                && let Some(rest) = tokens.get(1..).and_then(tokens_to_literal)
            {
                return FastMatcher::BasenameSuffix(rest);
            }
        }
        return FastMatcher::General;
    }
    if anchored && !segments.is_empty() {
        let mut parts: Vec<String> = Vec::with_capacity(segments.len());
        for seg in segments {
            match seg {
                PatternSegment::Seg(tokens) => {
                    let Some(lit) = tokens_to_literal(tokens) else {
                        return FastMatcher::General;
                    };
                    parts.push(lit);
                }
                PatternSegment::Globstar { .. } => return FastMatcher::General,
            }
        }
        return FastMatcher::PathExact(parts.join("/"));
    }
    FastMatcher::General
}

#[must_use]
pub fn ignore_priority_for_filename(file_name: &str) -> IgnoreRulePriority {
    match file_name {
        ".antigravityignore" => 3,
        ".rgignore" => 2,
        ".ignore" => 1,
        _ => 0,
    }
}

fn strip_unescaped_trailing_spaces(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes.get(end - 1).copied() == Some(b' ') {
        let mut bs = 0usize;
        let mut k = end - 1;
        while k > 0 && bytes.get(k - 1).copied() == Some(b'\\') {
            bs += 1;
            k -= 1;
        }
        if bs % 2 == 1 {
            break;
        }
        end -= 1;
    }
    line.get(..end).unwrap_or(line)
}

fn strip_unescaped_trailing_slashes(pat: &str) -> (&str, bool) {
    let bytes = pat.as_bytes();
    let mut end = bytes.len();
    let mut dir_only = false;
    while end > 0 && bytes.get(end - 1).copied() == Some(b'/') {
        let mut bs = 0usize;
        let mut k = end - 1;
        while k > 0 && bytes.get(k - 1).copied() == Some(b'\\') {
            bs += 1;
            k -= 1;
        }
        if bs % 2 == 1 {
            break;
        }
        dir_only = true;
        end -= 1;
    }
    (pat.get(..end).unwrap_or(pat), dir_only)
}

fn find_closing_bracket(chars: &[char], open_idx: usize) -> Option<usize> {
    let mut i = open_idx + 1;
    if matches!(chars.get(i).copied(), Some('!' | '^')) {
        i += 1;
    }
    if chars.get(i).copied() == Some(']') {
        i += 1;
    }
    while let Some(&ch) = chars.get(i) {
        if ch == '\\' && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        if ch == ']' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn split_pattern_segments(pat: &str) -> Vec<String> {
    let chars: Vec<char> = pat.chars().collect();
    let mut segs = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while let Some(&ch) = chars.get(i) {
        if ch == '\\' && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        if ch == '[' {
            if let Some(close) = find_closing_bracket(&chars, i) {
                i = close + 1;
                continue;
            }
            i += 1;
            continue;
        }
        if ch == '/' {
            segs.push(chars.get(start..i).unwrap_or(&[]).iter().collect());
            start = i + 1;
            i += 1;
            continue;
        }
        i += 1;
    }
    segs.push(chars.get(start..).unwrap_or(&[]).iter().collect());
    segs
}

fn parse_char_class(chars: &[char], open_idx: usize, close_idx: usize) -> SegmentCharToken {
    let mut i = open_idx + 1;
    let mut negated = false;
    if i < close_idx && matches!(chars.get(i).copied(), Some('!' | '^')) {
        negated = true;
        i += 1;
    }
    let mut singles = Vec::new();
    let mut ranges = Vec::new();
    while i < close_idx {
        let first = if chars.get(i).copied() == Some('\\') && i + 1 < close_idx {
            let c = chars.get(i + 1).copied().unwrap_or('\\');
            i += 2;
            c
        } else {
            let c = chars.get(i).copied().unwrap_or('\0');
            i += 1;
            c
        };
        if i + 1 < close_idx && chars.get(i).copied() == Some('-') {
            i += 1;
            let second = if chars.get(i).copied() == Some('\\') && i + 1 < close_idx {
                let c = chars.get(i + 1).copied().unwrap_or('\\');
                i += 2;
                c
            } else {
                let c = chars.get(i).copied().unwrap_or('\0');
                i += 1;
                c
            };
            let lo = first.min(second);
            let hi = first.max(second);
            ranges.push((lo, hi));
        } else if !singles.contains(&first) {
            singles.push(first);
        }
    }
    SegmentCharToken::Class {
        negated,
        singles,
        ranges,
    }
}

fn tokenize_segment(seg: &str) -> Vec<SegmentCharToken> {
    let chars: Vec<char> = seg.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while let Some(&ch) = chars.get(i) {
        if ch == '\\' && i + 1 < chars.len() {
            if let Some(&next) = chars.get(i + 1) {
                tokens.push(SegmentCharToken::Lit(next));
            }
            i += 2;
            continue;
        }
        if ch == '*' {
            if !matches!(tokens.last(), Some(SegmentCharToken::Star)) {
                tokens.push(SegmentCharToken::Star);
            }
            i += 1;
            continue;
        }
        if ch == '?' {
            tokens.push(SegmentCharToken::Qmark);
            i += 1;
            continue;
        }
        if ch == '[' {
            if let Some(close) = find_closing_bracket(&chars, i) {
                tokens.push(parse_char_class(&chars, i, close));
                i = close + 1;
                continue;
            }
            tokens.push(SegmentCharToken::Lit('['));
            i += 1;
            continue;
        }
        tokens.push(SegmentCharToken::Lit(ch));
        i += 1;
    }
    tokens
}

fn match_single_char_token(tok: &SegmentCharToken, ch: char) -> bool {
    match tok {
        SegmentCharToken::Lit(c) => *c == ch,
        SegmentCharToken::Qmark => ch != '/',
        SegmentCharToken::Class {
            negated,
            singles,
            ranges,
        } => {
            if ch == '/' {
                return false;
            }
            let hit = singles.contains(&ch) || ranges.iter().any(|&(lo, hi)| ch >= lo && ch <= hi);
            if *negated { !hit } else { hit }
        }
        SegmentCharToken::Star => false,
    }
}

fn match_segment_ascii(tokens: &[SegmentCharToken], bytes: &[u8]) -> bool {
    let mut ti = 0usize;
    let mut si = 0usize;
    let mut star_ti: Option<usize> = None;
    let mut star_str_idx = 0usize;

    while let Some(&b) = bytes.get(si) {
        let ch = char::from(b);
        if matches!(tokens.get(ti), Some(SegmentCharToken::Star)) {
            star_ti = Some(ti);
            ti += 1;
            star_str_idx = si;
        } else if let Some(tok) = tokens.get(ti)
            && match_single_char_token(tok, ch)
        {
            ti += 1;
            si += 1;
        } else if let Some(st) = star_ti {
            ti = st + 1;
            star_str_idx += 1;
            si = star_str_idx;
        } else {
            return false;
        }
    }

    while matches!(tokens.get(ti), Some(SegmentCharToken::Star)) {
        ti += 1;
    }
    ti == tokens.len()
}

fn match_segment(tokens: &[SegmentCharToken], s: &str) -> bool {
    if s.is_ascii() {
        return match_segment_ascii(tokens, s.as_bytes());
    }
    let chars: Vec<char> = s.chars().collect();
    let mut ti = 0usize;
    let mut si = 0usize;
    let mut star_ti: Option<usize> = None;
    let mut star_str_idx = 0usize;

    while let Some(&ch) = chars.get(si) {
        if matches!(tokens.get(ti), Some(SegmentCharToken::Star)) {
            star_ti = Some(ti);
            ti += 1;
            star_str_idx = si;
        } else if let Some(tok) = tokens.get(ti)
            && match_single_char_token(tok, ch)
        {
            ti += 1;
            si += 1;
        } else if let Some(st) = star_ti {
            ti = st + 1;
            star_str_idx += 1;
            si = star_str_idx;
        } else {
            return false;
        }
    }

    while matches!(tokens.get(ti), Some(SegmentCharToken::Star)) {
        ti += 1;
    }
    ti == tokens.len()
}

fn match_segments(pat_segs: &[PatternSegment], target_segs: &[&str]) -> bool {
    let mut pi = 0usize;
    let mut si = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_seg_idx = 0usize;

    while let Some(&seg) = target_segs.get(si) {
        match pat_segs.get(pi) {
            Some(PatternSegment::Globstar { require_one: true }) => return true,
            Some(PatternSegment::Globstar { require_one: false }) => {
                star_pi = Some(pi);
                pi += 1;
                star_seg_idx = si;
            }
            Some(PatternSegment::Seg(tokens)) if match_segment(tokens, seg) => {
                pi += 1;
                si += 1;
            }
            _ => {
                if let Some(sp) = star_pi {
                    pi = sp + 1;
                    star_seg_idx += 1;
                    si = star_seg_idx;
                } else {
                    return false;
                }
            }
        }
    }

    while let Some(PatternSegment::Globstar { require_one: false }) = pat_segs.get(pi) {
        pi += 1;
    }
    pi == pat_segs.len()
}

fn compile_pattern_segments(pat: &str, anchored: bool) -> Option<Vec<PatternSegment>> {
    let all_segs = split_pattern_segments(pat);
    let raw_segs: Vec<String> = if all_segs.len() == 1 {
        all_segs
    } else {
        all_segs.into_iter().filter(|s| !s.is_empty()).collect()
    };
    if raw_segs.is_empty()
        || (raw_segs.len() == 1 && raw_segs.first().is_some_and(String::is_empty))
    {
        return None;
    }

    let mut compiled = Vec::new();
    if !anchored && raw_segs.len() > 1 {
        compiled.push(PatternSegment::Globstar { require_one: false });
    }

    let last_idx = raw_segs.len().saturating_sub(1);
    for (i, seg) in raw_segs.iter().enumerate() {
        if seg == "**" {
            let is_trailing = i == last_idx && raw_segs.len() > 1;
            if let Some(PatternSegment::Globstar { require_one }) = compiled.last_mut() {
                if is_trailing {
                    *require_one = true;
                }
            } else {
                compiled.push(PatternSegment::Globstar {
                    require_one: is_trailing,
                });
            }
        } else {
            compiled.push(PatternSegment::Seg(tokenize_segment(seg)));
        }
    }

    if compiled.is_empty() {
        None
    } else {
        Some(compiled)
    }
}

#[must_use]
pub fn parse_gitignore_rules(
    content: &str,
    base_dir: &str,
    priority: IgnoreRulePriority,
) -> Vec<GitignoreRule> {
    let mut rules = Vec::new();
    let norm_base = base_dir.replace('\\', "/").trim_matches('/').to_string();
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);

    for raw_line in stripped.split('\n') {
        if rules.len() >= MAX_IGNORE_RULES_PER_FILE {
            break;
        }
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = strip_unescaped_trailing_spaces(line);
        if trimmed.is_empty()
            || trimmed.encode_utf16().count() > MAX_IGNORE_PATTERN_LENGTH
            || trimmed.starts_with('#')
        {
            continue;
        }

        let (negated, mut pat) = match trimmed.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, trimmed),
        };
        if pat.is_empty() {
            continue;
        }

        let (no_slash, dir_only) = strip_unescaped_trailing_slashes(pat);
        pat = no_slash;
        if pat.is_empty() {
            continue;
        }

        let mut anchored = false;
        if let Some(rest) = pat.strip_prefix('/') {
            anchored = true;
            pat = rest;
            if pat.is_empty() {
                continue;
            }
        } else if split_pattern_segments(pat).len() > 1 {
            anchored = true;
        }

        while let Some(rest) = pat.strip_prefix("**/") {
            anchored = false;
            pat = rest;
        }
        if pat.is_empty() {
            continue;
        }

        let Some(segments) = compile_pattern_segments(pat, anchored) else {
            continue;
        };
        let fast = build_fast_matcher(anchored, &segments);
        let base_dir_depth = compute_base_dir_depth(&norm_base);

        rules.push(GitignoreRule {
            base_dir: norm_base.clone(),
            negated,
            dir_only,
            anchored,
            priority,
            base_dir_depth,
            fast,
            segments,
            raw: trimmed.to_string(),
        });
    }

    rules
}

fn test_rule(rule: &GitignoreRule, target_path: &str, is_dir: bool) -> bool {
    if rule.dir_only && !is_dir {
        return false;
    }
    let rel = if rule.base_dir.is_empty() {
        target_path
    } else {
        let Some(after_base) = target_path.strip_prefix(&rule.base_dir) else {
            return false;
        };
        let Some(after_slash) = after_base.strip_prefix('/') else {
            return false;
        };
        after_slash
    };
    if rel.is_empty() {
        return false;
    }
    match &rule.fast {
        FastMatcher::BasenameExact(lit) => {
            let base = rel.rsplit('/').next().unwrap_or(rel);
            return base == lit;
        }
        FastMatcher::BasenameSuffix(suffix) => {
            let base = rel.rsplit('/').next().unwrap_or(rel);
            return base.ends_with(suffix.as_str());
        }
        FastMatcher::PathExact(lit) => {
            return rel == lit;
        }
        FastMatcher::General => {}
    }
    if !rule.anchored && rule.segments.len() == 1 {
        return match rule.segments.first() {
            Some(PatternSegment::Globstar { .. }) => true,
            Some(PatternSegment::Seg(tokens)) => {
                let base = rel.rsplit('/').next().unwrap_or(rel);
                match_segment(tokens, base)
            }
            None => false,
        };
    }
    let mut stack_segs: [&str; STACK_PATH_SEGS_CAP] = [""; STACK_PATH_SEGS_CAP];
    let mut count = 0usize;
    let mut overflow = false;
    for seg in rel.split('/') {
        if let Some(slot) = stack_segs.get_mut(count) {
            *slot = seg;
            count += 1;
        } else {
            overflow = true;
            break;
        }
    }
    if overflow {
        let path_segs: Vec<&str> = rel.split('/').collect();
        match_segments(&rule.segments, &path_segs)
    } else {
        match_segments(&rule.segments, stack_segs.get(..count).unwrap_or(&[]))
    }
}

/// Filesystem entry kind for gitignore matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
}

impl EntryKind {
    #[must_use]
    pub(crate) const fn from_is_dir(is_dir: bool) -> Self {
        if is_dir { Self::Dir } else { Self::File }
    }
}

#[must_use]
pub fn is_gitignored(
    rel_posix: &str,
    kind: EntryKind,
    rules: &[GitignoreRule],
    root_prefix: &str,
) -> bool {
    !rules.is_empty() && is_ignored_by(rel_posix, kind, rules, root_prefix)
}

/// [`is_gitignored`] for rules in several parts, outermost first.
pub(crate) fn is_ignored_by<'r>(
    rel_posix: &str,
    kind: EntryKind,
    rules: impl IntoIterator<Item = &'r GitignoreRule>,
    root_prefix: &str,
) -> bool {
    let is_dir = kind == EntryKind::Dir;
    let owned_full;
    let full_rel = if root_prefix.is_empty() {
        rel_posix
    } else {
        owned_full = format!("{root_prefix}/{rel_posix}");
        &owned_full
    };
    let mut ignored = false;
    let mut matched_rank: Option<(IgnoreRulePriority, u16)> = None;
    for rule in rules {
        let rank = (rule.priority, rule.base_dir_depth);
        if matched_rank.is_some_and(|best| rank < best) {
            continue;
        }
        if test_rule(rule, full_rel, is_dir) {
            matched_rank = Some(rank);
            ignored = !rule.negated;
        }
    }
    ignored
}

const DEFAULT_IGNORE_CACHE_MAX_ENTRIES: usize = 256;

#[derive(Debug)]
pub struct IgnoreCache {
    inner: Mutex<HashMap<String, Arc<[GitignoreRule]>>>,
    max_entries: usize,
}

impl Default for IgnoreCache {
    fn default() -> Self {
        Self::new(DEFAULT_IGNORE_CACHE_MAX_ENTRIES)
    }
}

impl IgnoreCache {
    #[must_use]
    pub fn new(max_entries: usize) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            max_entries,
        }
    }

    pub fn get(&self, key: &str) -> Option<Arc<[GitignoreRule]>> {
        self.inner.lock().ok()?.get(key).cloned()
    }

    pub fn insert(&self, key: String, rules: Arc<[GitignoreRule]>) {
        if let Ok(mut guard) = self.inner.lock()
            && guard.len() < self.max_entries
        {
            guard.insert(key, rules);
        }
    }
}

#[derive(Debug, Clone)]
pub struct AncestorIgnoreContext {
    pub in_git_repo: bool,
    pub root_prefix: String,
    pub rules: Vec<GitignoreRule>,
}

fn is_expired(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

fn read_ignore_file_sync(path: &Path) -> Option<String> {
    let bytes = read_regular_file_nofollow_bounded(path, MAX_IGNORE_FILE_BYTES, false).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn resolve_global_gitignore_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("git").join("ignore"));
    }
    home_dir().map(|h| h.join(".config").join("git").join("ignore"))
}

fn load_global_gitignore_rules_sync(
    cache: Option<&IgnoreCache>,
    deadline: Option<Instant>,
) -> Vec<GitignoreRule> {
    if is_expired(deadline) {
        return Vec::new();
    }
    let Some(path) = resolve_global_gitignore_path() else {
        return Vec::new();
    };
    let key = format!("{}\0__global__\00", path.display());
    if let Some(c) = cache
        && let Some(hit) = c.get(&key)
    {
        return hit.to_vec();
    }
    let mut rules = match read_ignore_file_sync(&path) {
        Some(text) => parse_gitignore_rules(&text, "", 0),
        None => Vec::new(),
    };
    for rule in &mut rules {
        rule.base_dir_depth = 0;
    }
    if let Some(c) = cache {
        c.insert(key, Arc::from(rules.clone()));
    }
    rules
}

#[must_use]
pub fn load_single_ignore_file_sync(
    file_path: &Path,
    base_dir: &str,
    priority: IgnoreRulePriority,
    cache: Option<&IgnoreCache>,
    deadline: Option<Instant>,
) -> Vec<GitignoreRule> {
    let key = format!("{}\0{base_dir}\0{priority}", file_path.display());
    if let Some(c) = cache
        && let Some(hit) = c.get(&key)
    {
        return hit.to_vec();
    }
    if is_expired(deadline) {
        return Vec::new();
    }
    let rules = match read_ignore_file_sync(file_path) {
        Some(text) => parse_gitignore_rules(&text, base_dir, priority),
        None => Vec::new(),
    };
    if let Some(c) = cache {
        c.insert(key, Arc::from(rules.clone()));
    }
    rules
}

#[must_use]
pub fn load_dir_ignore_rules_sync<S: std::hash::BuildHasher>(
    dir: &Path,
    base_dir: &str,
    present_names: &HashSet<String, S>,
    cache: Option<&IgnoreCache>,
    deadline: Option<Instant>,
) -> Vec<GitignoreRule> {
    let mut out = Vec::new();
    for name in IGNORE_FILENAMES {
        if is_expired(deadline) {
            break;
        }
        if present_names.contains(name) {
            let loaded = load_single_ignore_file_sync(
                &dir.join(name),
                base_dir,
                ignore_priority_for_filename(name),
                cache,
                deadline,
            );
            out.extend(loaded);
        }
    }
    out
}

fn resolve_git_exclude_paths_sync(git_root: &Path) -> Vec<PathBuf> {
    let dot_git = git_root.join(".git");
    let Ok(meta) = std::fs::symlink_metadata(&dot_git) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() {
        return Vec::new();
    }
    if meta.is_dir() {
        return vec![dot_git.join("info").join("exclude")];
    }
    if !meta.is_file() {
        return Vec::new();
    }
    let Ok(ptr_bytes) = read_regular_file_nofollow_bounded(&dot_git, 8192, false) else {
        return Vec::new();
    };
    let Ok(ptr) = std::str::from_utf8(&ptr_bytes) else {
        return Vec::new();
    };
    let Some(re) = GITDIR_RE.as_ref() else {
        return Vec::new();
    };
    let Some(caps) = re.captures(ptr.trim()) else {
        return Vec::new();
    };
    let Some(raw_dir) = caps.get(1) else {
        return Vec::new();
    };
    let git_dir = git_root.join(raw_dir.as_str().trim());
    let mut out = Vec::new();
    let common_file = git_dir.join("commondir");
    if let Ok(common_bytes) = read_regular_file_nofollow_bounded(&common_file, 8192, false)
        && let Ok(common_rel) = std::str::from_utf8(&common_bytes)
    {
        let trimmed = common_rel.trim();
        if !trimmed.is_empty() {
            out.push(git_dir.join(trimmed).join("info").join("exclude"));
        }
    }
    let local_exclude = git_dir.join("info").join("exclude");
    if !out.contains(&local_exclude) {
        out.push(local_exclude);
    }
    out
}

#[must_use]
pub fn find_git_root_sync(start_dir: &Path, deadline: Option<Instant>) -> Option<PathBuf> {
    let mut cur = start_dir.to_path_buf();
    for _ in 0..64 {
        if is_expired(deadline) {
            return None;
        }
        if std::fs::metadata(cur.join(".git")).is_ok() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
    None
}

fn rel_posix_between(base: &Path, target: &Path) -> Option<String> {
    let rel = target.strip_prefix(base).ok()?;
    let s = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    if s.is_empty() || s == "." {
        None
    } else {
        Some(s)
    }
}

#[must_use]
pub fn load_ancestor_ignore_context_sync(
    search_root: &Path,
    cache: Option<&IgnoreCache>,
    boundary_root: Option<&Path>,
    deadline: Option<Instant>,
) -> AncestorIgnoreContext {
    let resolved = std::path::absolute(search_root).unwrap_or_else(|_| search_root.to_path_buf());
    if let Some(git_root) = find_git_root_sync(&resolved, deadline) {
        let mut rules = load_global_gitignore_rules_sync(cache, deadline);
        for exclude_path in resolve_git_exclude_paths_sync(&git_root) {
            if is_expired(deadline) {
                break;
            }
            rules.extend(load_single_ignore_file_sync(
                &exclude_path,
                "",
                0,
                cache,
                deadline,
            ));
        }
        let Some(rel_to_root) = rel_posix_between(&git_root, &resolved) else {
            return AncestorIgnoreContext {
                in_git_repo: true,
                root_prefix: String::new(),
                rules,
            };
        };
        let mut cur_dir = git_root;
        let mut cur_rel = String::new();
        for seg in rel_to_root.split('/') {
            if is_expired(deadline) {
                break;
            }
            for file_name in IGNORE_FILENAMES {
                if is_expired(deadline) {
                    break;
                }
                rules.extend(load_single_ignore_file_sync(
                    &cur_dir.join(file_name),
                    &cur_rel,
                    ignore_priority_for_filename(file_name),
                    cache,
                    deadline,
                ));
            }
            cur_dir.push(seg);
            if cur_rel.is_empty() {
                cur_rel.push_str(seg);
            } else {
                cur_rel.push('/');
                cur_rel.push_str(seg);
            }
        }
        return AncestorIgnoreContext {
            in_git_repo: true,
            root_prefix: rel_to_root,
            rules,
        };
    }

    if let Some(boundary) = boundary_root {
        let resolved_boundary =
            std::path::absolute(boundary).unwrap_or_else(|_| boundary.to_path_buf());
        if let Some(rel_to_boundary) = rel_posix_between(&resolved_boundary, &resolved) {
            let mut rules = Vec::new();
            let mut cur_dir = resolved_boundary;
            let mut cur_rel = String::new();
            for seg in rel_to_boundary.split('/') {
                if is_expired(deadline) {
                    break;
                }
                for file_name in NON_GIT_IGNORE_FILENAMES {
                    if is_expired(deadline) {
                        break;
                    }
                    rules.extend(load_single_ignore_file_sync(
                        &cur_dir.join(file_name),
                        &cur_rel,
                        ignore_priority_for_filename(file_name),
                        cache,
                        deadline,
                    ));
                }
                cur_dir.push(seg);
                if cur_rel.is_empty() {
                    cur_rel.push_str(seg);
                } else {
                    cur_rel.push('/');
                    cur_rel.push_str(seg);
                }
            }
            return AncestorIgnoreContext {
                in_git_repo: false,
                root_prefix: rel_to_boundary,
                rules,
            };
        }
    }

    AncestorIgnoreContext {
        in_git_repo: false,
        root_prefix: String::new(),
        rules: Vec::new(),
    }
}
