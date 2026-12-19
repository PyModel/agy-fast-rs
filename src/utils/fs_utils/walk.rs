use super::{DEFAULT_IGNORE_DIRS, resolve_path};
use crate::utils::utf16::cmp_utf16;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::utils::gitignore::{
    GitignoreRule, IgnoreCache, is_gitignored, load_ancestor_ignore_context_sync,
    load_dir_ignore_rules_sync,
};

fn find_closing_bracket(chars: &[char], open_idx: usize) -> Option<usize> {
    let mut i = open_idx + 1;
    if matches!(chars.get(i).copied(), Some('!' | '^')) {
        i += 1;
    }
    if chars.get(i).copied() == Some(']') {
        i += 1;
    }
    while let Some(&c) = chars.get(i) {
        if c == ']' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_matching_brace(chars: &[char], open_idx: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open_idx;
    while let Some(&c) = chars.get(i) {
        if c == '['
            && let Some(close) = find_closing_bracket(chars, i)
        {
            i = close + 1;
            continue;
        }
        if c == '{' {
            depth += 1;
        } else if c == '}' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn split_brace_alternatives(inner: &str) -> Vec<String> {
    let chars: Vec<char> = inner.chars().collect();
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while let Some(&c) = chars.get(i) {
        if c == '['
            && let Some(close) = find_closing_bracket(&chars, i)
        {
            i = close + 1;
            continue;
        }
        if c == '{' {
            depth += 1;
        } else if c == '}' {
            depth = depth.saturating_sub(1);
        } else if c == ',' && depth == 0 {
            parts.push(chars.get(start..i).unwrap_or(&[]).iter().collect());
            start = i + 1;
        }
        i += 1;
    }
    parts.push(chars.get(start..).unwrap_or(&[]).iter().collect());
    parts
}

fn collapse_stars(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut star_run = 0usize;
    for ch in s.chars() {
        if ch == '*' {
            star_run += 1;
            if star_run <= 2 {
                out.push('*');
            }
        } else {
            star_run = 0;
            out.push(ch);
        }
    }
    while out.contains("**/**/") {
        out = out.replace("**/**/", "**/");
    }
    out
}

const MAX_GLOB_BRACE_DEPTH: usize = 16;

fn escape_glob_char_class_inner(rest: &str) -> String {
    let chars: Vec<char> = rest.chars().collect();
    let mut out = String::with_capacity(rest.len());
    for (idx, &ch) in chars.iter().enumerate() {
        match ch {
            '\\' | ']' | '[' | '&' | '~' => {
                out.push('\\');
                out.push(ch);
            }
            '-' => {
                let at_edge = idx == 0 || idx + 1 == chars.len();
                let repeated = (idx > 0 && chars.get(idx - 1) == Some(&'-'))
                    || chars.get(idx + 1) == Some(&'-');
                if at_edge || repeated {
                    out.push('\\');
                }
                out.push('-');
            }
            other => out.push(other),
        }
    }
    out
}

fn compile_glob_body(normalized: &str, depth: usize) -> Result<String, String> {
    let chars: Vec<char> = normalized.chars().collect();
    let mut re = String::new();
    let mut i = 0usize;
    while let Some(&ch) = chars.get(i) {
        if ch == '*' {
            if chars.get(i + 1).copied() == Some('*') {
                if chars.get(i + 2).copied() == Some('/') {
                    re.push_str("(?:.*/)?");
                    i += 3;
                } else {
                    re.push_str(".*");
                    i += 2;
                }
            } else {
                re.push_str("[^/]*");
                i += 1;
            }
        } else if ch == '?' {
            re.push_str("[^/]");
            i += 1;
        } else if ch == '[' {
            if let Some(close) = find_closing_bracket(&chars, i) {
                let raw_inner: String = chars.get(i + 1..close).unwrap_or(&[]).iter().collect();
                let (negated, rest) = if let Some(r) = raw_inner.strip_prefix('!') {
                    (true, r)
                } else if let Some(r) = raw_inner.strip_prefix('^') {
                    (true, r)
                } else {
                    (false, raw_inner.as_str())
                };
                let escaped = escape_glob_char_class_inner(rest);
                if negated {
                    // Rewrite TS `(?!/)[^{inner}]` without lookahead.
                    re.push_str("[^/");
                    re.push_str(&escaped);
                    re.push(']');
                } else {
                    re.push('[');
                    re.push_str(&escaped);
                    re.push(']');
                }
                i = close + 1;
            } else {
                re.push_str("\\[");
                i += 1;
            }
        } else if ch == '{' {
            if let Some(close) = find_matching_brace(&chars, i) {
                if depth >= MAX_GLOB_BRACE_DEPTH {
                    return Err(format!(
                        "Glob brace nesting exceeds maximum depth of {MAX_GLOB_BRACE_DEPTH}"
                    ));
                }
                let inner: String = chars.get(i + 1..close).unwrap_or(&[]).iter().collect();
                let parts = split_brace_alternatives(&inner);
                let mut compiled = Vec::with_capacity(parts.len());
                for part in &parts {
                    compiled.push(compile_glob_body(&collapse_stars(part), depth + 1)?);
                }
                re.push_str("(?:");
                re.push_str(&compiled.join("|"));
                re.push(')');
                i = close + 1;
            } else {
                re.push_str("\\{");
                i += 1;
            }
        } else if ".+^$()|\\".contains(ch) {
            re.push('\\');
            re.push(ch);
            i += 1;
        } else {
            re.push(ch);
            i += 1;
        }
    }
    Ok(re)
}

pub fn glob_to_regex(pattern: &str) -> Result<Regex, String> {
    let trimmed = pattern.trim().replace('\\', "/");
    let no_dot = trimmed.strip_prefix("./").unwrap_or(&trimmed);
    let normalized = collapse_stars(no_dot);
    let body = compile_glob_body(&normalized, 0)
        .map_err(|e| format!("Invalid glob pattern '{pattern}': {e}"))?;
    let full = format!("^{body}$");
    Regex::new(&full).map_err(|e| format!("Invalid glob pattern '{pattern}': {e}"))
}

#[derive(Debug, Clone)]
pub struct WalkDirEntry {
    pub name: String,
    pub is_directory: bool,
    pub is_file: bool,
    pub is_symlink: bool,
}

const DEFAULT_DIR_CACHE_MAX_ENTRIES: usize = 4096;

#[derive(Debug)]
pub struct DirCache {
    inner: Mutex<HashMap<PathBuf, Option<Arc<[WalkDirEntry]>>>>,
    max_entries: usize,
}

impl Default for DirCache {
    fn default() -> Self {
        Self::new(DEFAULT_DIR_CACHE_MAX_ENTRIES)
    }
}

impl DirCache {
    #[must_use]
    pub fn new(max_entries: usize) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            max_entries,
        }
    }

    pub fn get(&self, dir: &Path) -> Option<Option<Arc<[WalkDirEntry]>>> {
        self.inner.lock().ok()?.get(dir).cloned()
    }

    pub fn insert(&self, dir: PathBuf, entries: Option<Arc<[WalkDirEntry]>>) {
        if let Ok(mut guard) = self.inner.lock()
            && guard.len() < self.max_entries
        {
            guard.insert(dir, entries);
        }
    }
}

pub struct WalkOptions<'a> {
    pub max_files: usize,
    pub max_depth: usize,
    pub include_hidden: bool,
    pub ignore_dirs: Option<&'a HashSet<String>>,
    pub file_filter: Option<&'a dyn Fn(&str) -> bool>,
    pub timeout_ms: Option<u64>,
    pub max_dirs: Option<usize>,
    pub dir_cache: Option<&'a DirCache>,
    pub respect_gitignore: bool,
    pub require_git_for_gitignore: bool,
    pub file_filter_overrides_ignore: bool,
    pub ignore_cache: Option<&'a IgnoreCache>,
    pub ignore_boundary_root: Option<&'a Path>,
    pub unignore_gitignore_dir: Option<DirUnignoreFn<'a>>,
}

impl std::fmt::Debug for WalkOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalkOptions")
            .field("max_files", &self.max_files)
            .field("max_depth", &self.max_depth)
            .field("include_hidden", &self.include_hidden)
            .field("ignore_dirs", &self.ignore_dirs)
            .field("file_filter", &self.file_filter.map(|_| "<fn>"))
            .field("timeout_ms", &self.timeout_ms)
            .field("max_dirs", &self.max_dirs)
            .field("dir_cache", &self.dir_cache)
            .field("respect_gitignore", &self.respect_gitignore)
            .field("require_git_for_gitignore", &self.require_git_for_gitignore)
            .field(
                "file_filter_overrides_ignore",
                &self.file_filter_overrides_ignore,
            )
            .field("ignore_cache", &self.ignore_cache)
            .field("ignore_boundary_root", &self.ignore_boundary_root)
            .field(
                "unignore_gitignore_dir",
                &self.unignore_gitignore_dir.map(|_| "<fn>"),
            )
            .finish()
    }
}

pub type DirUnignoreFn<'a> = &'a dyn Fn(&str, &str) -> bool;

impl Default for WalkOptions<'_> {
    fn default() -> Self {
        Self {
            max_files: 5000,
            max_depth: 32,
            include_hidden: false,
            ignore_dirs: None,
            file_filter: None,
            timeout_ms: None,
            max_dirs: None,
            dir_cache: None,
            respect_gitignore: false,
            require_git_for_gitignore: false,
            file_filter_overrides_ignore: false,
            ignore_cache: None,
            ignore_boundary_root: None,
            unignore_gitignore_dir: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct WalkResult {
    pub files: Vec<String>,
    pub truncated: bool,
    pub timed_out: bool,
    pub dirs_truncated: bool,
    pub permission_denied_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IgnoreMode {
    Off,
    NonGit,
    All,
}

struct WalkState<'a> {
    opts: &'a WalkOptions<'a>,
    deadline: Option<Instant>,
    root_prefix: String,
    visited_dirs: usize,
    result: WalkResult,
}

impl WalkState<'_> {
    fn is_expired(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }

    fn is_ignored_dir_name(&self, name: &str) -> bool {
        match self.opts.ignore_dirs {
            Some(set) => set.contains(name),
            None => DEFAULT_IGNORE_DIRS.contains(name),
        }
    }

    fn read_dir_entries(&mut self, dir: &Path) -> Option<Arc<[WalkDirEntry]>> {
        if let Some(cache) = self.opts.dir_cache
            && let Some(hit) = cache.get(dir)
        {
            return hit;
        }
        let read_res = std::fs::read_dir(dir);
        let Ok(iter) = read_res else {
            if let Err(err) = read_res
                && err.kind() == std::io::ErrorKind::PermissionDenied
            {
                self.result.permission_denied_count += 1;
            }
            if let Some(cache) = self.opts.dir_cache {
                cache.insert(dir.to_path_buf(), None);
            }
            return None;
        };
        let mut entries = Vec::new();
        for item in iter.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            if let Ok(ft) = item.file_type() {
                entries.push(WalkDirEntry {
                    name,
                    is_directory: ft.is_dir(),
                    is_file: ft.is_file(),
                    is_symlink: ft.is_symlink(),
                });
            }
        }
        entries.sort_by(|a, b| cmp_utf16(&a.name, &b.name));
        let arc: Arc<[WalkDirEntry]> = Arc::from(entries);
        if let Some(cache) = self.opts.dir_cache {
            cache.insert(dir.to_path_buf(), Some(Arc::clone(&arc)));
        }
        Some(arc)
    }

    fn visit(
        &mut self,
        dir: &Path,
        rel_dir: &str,
        depth: usize,
        inherited_rules: &[GitignoreRule],
        mut ignore_mode: IgnoreMode,
    ) -> bool {
        if depth > self.opts.max_depth {
            return true;
        }
        if self.is_expired() {
            self.result.timed_out = true;
            self.result.truncated = true;
            return false;
        }
        if let Some(max_d) = self.opts.max_dirs
            && self.visited_dirs >= max_d
        {
            self.result.dirs_truncated = true;
            self.result.truncated = true;
            return false;
        }
        self.visited_dirs += 1;

        let Some(entries) = self.read_dir_entries(dir) else {
            return true;
        };

        let owned_rules;
        let active_rules: &[GitignoreRule] = if ignore_mode == IgnoreMode::Off {
            inherited_rules
        } else {
            let mut present = HashSet::new();
            for e in entries.iter() {
                if e.name == ".git" {
                    ignore_mode = IgnoreMode::All;
                }
                if (e.is_file || e.is_symlink)
                    && crate::utils::gitignore::IGNORE_FILENAMES.contains(&e.name.as_str())
                {
                    present.insert(e.name.clone());
                }
            }
            if ignore_mode == IgnoreMode::NonGit {
                present.remove(".gitignore");
            }
            if present.is_empty() {
                inherited_rules
            } else {
                let dir_base = if self.root_prefix.is_empty() {
                    rel_dir.to_string()
                } else if rel_dir.is_empty() {
                    self.root_prefix.clone()
                } else {
                    format!("{}/{rel_dir}", self.root_prefix)
                };
                let local = load_dir_ignore_rules_sync(
                    dir,
                    &dir_base,
                    &present,
                    self.opts.ignore_cache,
                    self.deadline,
                );
                if local.is_empty() {
                    inherited_rules
                } else {
                    let mut combined = Vec::with_capacity(inherited_rules.len() + local.len());
                    combined.extend_from_slice(inherited_rules);
                    combined.extend(local);
                    owned_rules = combined;
                    &owned_rules
                }
            }
        };

        let mut subdirs: Vec<(PathBuf, String, IgnoreMode)> = Vec::new();
        for entry in entries.iter() {
            let name = entry.name.as_str();
            if !self.opts.include_hidden
                && name.starts_with('.')
                && !(entry.is_directory && name == ".agents")
            {
                continue;
            }
            let rel_posix = if rel_dir.is_empty() {
                name.to_string()
            } else {
                format!("{rel_dir}/{name}")
            };
            if entry.is_directory {
                if self.is_ignored_dir_name(name) {
                    continue;
                }
                let mut child_mode = ignore_mode;
                if ignore_mode != IgnoreMode::Off
                    && !active_rules.is_empty()
                    && is_gitignored(
                        &rel_posix,
                        crate::utils::gitignore::EntryKind::Dir,
                        active_rules,
                        &self.root_prefix,
                    )
                {
                    if self
                        .opts
                        .unignore_gitignore_dir
                        .is_some_and(|f| f(name, &rel_posix))
                    {
                        child_mode = IgnoreMode::Off;
                    } else {
                        continue;
                    }
                }
                subdirs.push((dir.join(name), rel_posix, child_mode));
            } else if entry.is_file {
                let skip_ignore =
                    self.opts.file_filter.is_some() && self.opts.file_filter_overrides_ignore;
                if ignore_mode != IgnoreMode::Off
                    && !skip_ignore
                    && !active_rules.is_empty()
                    && is_gitignored(
                        &rel_posix,
                        crate::utils::gitignore::EntryKind::File,
                        active_rules,
                        &self.root_prefix,
                    )
                {
                    continue;
                }
                if let Some(filter) = self.opts.file_filter
                    && !filter(&rel_posix)
                {
                    continue;
                }
                if self.result.files.len() >= self.opts.max_files {
                    self.result.truncated = true;
                    return false;
                }
                self.result.files.push(rel_posix);
            }
        }

        if depth >= self.opts.max_depth {
            return true;
        }
        for (sub_abs, sub_rel, child_mode) in subdirs {
            if !self.visit(&sub_abs, &sub_rel, depth + 1, active_rules, child_mode) {
                return false;
            }
        }
        true
    }
}

#[must_use]
pub fn walk_files_sync(root_dir: &Path, opts: &WalkOptions<'_>) -> WalkResult {
    let resolved_root = resolve_path(&root_dir.to_string_lossy(), None);
    let deadline = opts
        .timeout_ms
        .filter(|&ms| ms > 0)
        .map(|ms| Instant::now() + Duration::from_millis(ms));
    let (root_prefix, initial_mode, initial_rules) = if opts.respect_gitignore {
        let ctx = load_ancestor_ignore_context_sync(
            &resolved_root,
            opts.ignore_cache,
            opts.ignore_boundary_root,
            deadline,
        );
        let mode = if opts.require_git_for_gitignore && !ctx.in_git_repo {
            IgnoreMode::NonGit
        } else {
            IgnoreMode::All
        };
        (ctx.root_prefix, mode, ctx.rules)
    } else {
        (String::new(), IgnoreMode::Off, Vec::new())
    };
    let mut state = WalkState {
        opts,
        deadline,
        root_prefix,
        visited_dirs: 0,
        result: WalkResult::default(),
    };
    state.visit(&resolved_root, "", 0, &initial_rules, initial_mode);
    state.result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_char_class_and_brace_depth_limits() {
        let re = glob_to_regex("a[x[]b");
        assert!(re.is_ok(), "expected a[x[]b to compile: {re:?}");
        if let Ok(r) = re {
            assert!(r.is_match("a[b"));
            assert!(r.is_match("axb"));
            assert!(!r.is_match("ab"));
        }
        assert!(glob_to_regex("a[a--z]b").is_ok());
        assert!(glob_to_regex("a[a&&b]b").is_ok());
        assert!(glob_to_regex("a[a~~b]b").is_ok());

        let ok_nested = format!("{}x{}", "{".repeat(16), "}".repeat(16));
        assert!(glob_to_regex(&ok_nested).is_ok());
        let too_deep = format!("{}x{}", "{".repeat(17), "}".repeat(17));
        assert!(glob_to_regex(&too_deep).is_err());
    }

    #[test]
    fn dir_cache_default_accepts_entries() {
        let cache = DirCache::default();
        cache.insert(PathBuf::from("/tmp/a"), None);
        assert!(cache.get(Path::new("/tmp/a")).is_some());
    }
}
