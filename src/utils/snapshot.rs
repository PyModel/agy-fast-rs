//! Port of `src/utils/snapshot.ts` — bounded workspace startup snapshot (git summary,
//! project manifests, env/workspace/path anchors, nested rule files, 2-level layout)
//! and oversized workspace rule-file detection.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use indexmap::IndexSet;
use regex::Regex;
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use crate::utils::exec_utils::{ExecOptions, exec_binary_async, with_non_interactive_git_env};
use crate::utils::fs_utils::{
    DEFAULT_IGNORE_DIRS, read_regular_file_nofollow_bounded, relative_path, resolve_path,
};
use crate::utils::gitignore::{GitignoreRule, is_gitignored, parse_gitignore_rules};
use crate::utils::session_workspace::{
    is_home_or_system_root as session_is_home_or_system_root, is_same_or_subdir,
};
use crate::utils::utf16::{slice_safe_chars, slice_utf8_bytes, utf16_len};

/// Default filesystem scan budget for workspace snapshots and rule checks.
pub const DEFAULT_SCAN_TIMEOUT_MS: u64 = 250;

/// Per-file rule byte cap enforced silently by Antigravity (`rules.go:736`).
pub const ANTIGRAVITY_RULE_FILE_MAX_BYTES: u64 = 24_000;

const DEFAULT_MAX_CHARS: usize = 1500;
const DEFAULT_GIT_TIMEOUT_MS: u64 = 800;
const GIT_STATUS_TRACKED_FALLBACK_MAX_MS: u64 = 350;
const SNAPSHOT_IGNORE_MAX_BYTES: u64 = 64 * 1024;
const SNAPSHOT_MANIFEST_MAX_BYTES: u64 = 256 * 1024;
const SNAPSHOT_GIT_META_MAX_BYTES: u64 = 8 * 1024;
const MAX_NESTED_RULE_ANCHOR_CHARS: usize = 120;
const MAX_NESTED_RULE_ITEMS: usize = 4;
const MAX_ENV_ANCHOR_CHARS: usize = 96;
const MAX_WORKSPACE_ANCHOR_BYTES: usize = 120;

const WORKSPACE_RULE_FILES: &[&str] = &["AGENTS.md", "GEMINI.md", "CLAUDE.md"];
const WORKSPACE_RULE_DIRS: &[&str] = &[".agent/rules", ".agents/rules", ".gemini/rules"];
const VERIFY_SCRIPT_PRIORITY: &[&str] = &["typecheck", "test", "lint", "build", "validate"];

fn hardened_git_base_args() -> Vec<String> {
    crate::utils::fs_utils::HARDENED_GIT_CONFIG_ARGS
        .iter()
        .chain(std::iter::once(&"--no-pager"))
        .map(|s| (*s).to_string())
        .collect()
}

static PNPM_PACKAGES_TOP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^packages\s*:(.*)$").ok());
static YAML_SEQ_ITEM_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*-\s+(.+)$").ok());
static GITDIR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?im)^gitdir:\s*(.+)$").ok());
static UNBORN_BRANCH_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:No commits yet|Initial commit) on (.+)$").ok());
static HEAD_DETACHED_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^HEAD\s*\(no branch\)$").ok());
static SYS_USER_WIN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z]:/(?:users|documents and settings)$").ok());
static WORD_VITEST_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\bvitest\b").ok());
static WORD_JEST_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)\bjest\b").ok());
static WORD_MOCHA_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)\bmocha\b").ok());
static WORD_NODE_TEST_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\bnode\b[^&|;\n]*--test\b|\bscripts[\\/]test\b").ok());
static WORD_PYTEST_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\bpytest\b").ok());
static MAKEFILE_TARGET_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z0-9_.-]+)\s*:").ok());
static POM_PARENT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?is)<parent>.*?</parent>").ok());
static POM_ARTIFACT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)<artifactId>\s*([^<\s]+)\s*</artifactId>").ok());
static PYPROJECT_PYTEST_EQ_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*pytest\s*=").ok());
static PYPROJECT_PYTEST_DEP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?m)["']pytest(?:[\s"'<>=!~;\[]|$)"#).ok());
static GO_MOD_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^module\s+(\S+)").ok());
static SIMPLE_WS_GLOB_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([^/*]+)/\*$").ok());
static PKG_SCOPE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^(@[^/]+)/").ok());

static SNAPSHOT_COLLAPSE_DIRS_LOWER: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "tmp",
        "temp",
        "output",
        "outputs",
        "artifacts",
        "ssl",
        "playwright-report",
        "test-results",
        "coverage",
        "logs",
    ]
    .into_iter()
    .collect()
});

static SNAPSHOT_PRIORITY_SUBDIRS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "src", "app", "lib", "packages", "server", "web", "client", "api", "tests", "test",
        "scripts",
    ]
    .into_iter()
    .collect()
});

static SNAPSHOT_ALWAYS_SKIP_DIRS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "appdata",
        "application data",
        "application support",
        "local settings",
        "program files",
        "program files (x86)",
        "programdata",
        "$recycle.bin",
        "system volume information",
        "onedrive",
        "icloud drive",
        "mobile documents",
        "creative cloud files",
        "msocache",
        "perflogs",
        "system32",
        "syswow64",
        "winsxs",
    ]
    .into_iter()
    .collect()
});

static SNAPSHOT_HOME_ROOT_SKIP_DIRS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "desktop",
        "documents",
        "downloads",
        "pictures",
        "photos",
        "movies",
        "videos",
        "music",
        "library",
        "applications",
        "public",
        "favorites",
        "contacts",
        "links",
        "saved games",
        "searches",
        "3d objects",
        "my documents",
        "my music",
        "my pictures",
        "my videos",
        "nethood",
        "printhood",
        "recent",
        "sendto",
        "start menu",
        "templates",
        "cookies",
        "documents and settings",
        "all users",
        "default user",
        "recovery",
        "windows",
        "users",
        "intel",
        "dropbox",
        "google drive",
        "parallels",
        "virtualbox vms",
        "trash",
        "proc",
        "sys",
        "dev",
        "mnt",
        "media",
        "run",
        "volumes",
        "private",
        "system",
    ]
    .into_iter()
    .collect()
});

static DEFAULT_IGNORE_DIRS_LOWER: LazyLock<HashSet<String>> = LazyLock::new(|| {
    DEFAULT_IGNORE_DIRS
        .iter()
        .map(|d| d.to_ascii_lowercase())
        .collect()
});

static SNAPSHOT_SKIP_FILES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        ".ds_store",
        "thumbs.db",
        "desktop.ini",
        "ntuser.dat",
        "ntuser.ini",
    ]
    .into_iter()
    .collect()
});

static MANIFEST_SKIP_SUBDIRS_LOWER: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    let mut set: HashSet<&'static str> = [
        "docs", "doc", "assets", "scripts", "test", "tests", "fixtures", "examples",
    ]
    .into_iter()
    .collect();
    set.extend(SNAPSHOT_COLLAPSE_DIRS_LOWER.iter().copied());
    set
});

/// Options controlling [`build_workspace_snapshot_with_options`].
#[derive(Debug, Clone, Default)]
pub struct SnapshotOptions {
    pub max_chars: Option<usize>,
    pub max_bytes: Option<usize>,
    pub git_timeout_ms: Option<u64>,
    pub scan_timeout_ms: Option<u64>,
    /// Omit volatile Git branch/status/log output so the Turn-0 snapshot stays byte-identical
    /// across turns and subagents without spawning `git`.
    pub stable_prefix_only: bool,
}

/// Parsed `## ...` header from `git status --porcelain=v1 --branch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PorcelainBranchHeader {
    pub branch: String,
    pub is_unborn: bool,
}

#[derive(Debug, Clone)]
struct DirEntryInfo {
    name: String,
    is_dir: bool,
    is_file: bool,
    is_symlink: bool,
}

#[derive(Debug, Clone)]
enum RaceOutcome<T> {
    Ok(T),
    TimedOut,
    Err,
}

async fn race_with_deadline<T, E, F>(fut: F, deadline: tokio::time::Instant) -> RaceOutcome<T>
where
    F: std::future::Future<Output = Result<T, E>>,
{
    if tokio::time::Instant::now() >= deadline {
        return RaceOutcome::TimedOut;
    }
    match tokio::time::timeout_at(deadline, fut).await {
        Ok(Ok(val)) => RaceOutcome::Ok(val),
        Ok(Err(_)) => RaceOutcome::Err,
        Err(_) => RaceOutcome::TimedOut,
    }
}

async fn read_dir_infos(dir: &Path) -> std::io::Result<Vec<DirEntryInfo>> {
    let mut rd = tokio::fs::read_dir(dir).await?;
    let mut out = Vec::new();
    while let Some(entry) = rd.next_entry().await? {
        if let Ok(ft) = entry.file_type().await {
            out.push(DirEntryInfo {
                name: entry.file_name().to_string_lossy().into_owned(),
                is_dir: ft.is_dir(),
                is_file: ft.is_file(),
                is_symlink: ft.is_symlink(),
            });
        }
    }
    Ok(out)
}

fn resolve_contained_leaf(root_canon: &Path, path: &Path) -> Option<PathBuf> {
    let file_name = path.file_name()?;
    let parent = path.parent()?;
    let parent_canon = std::fs::canonicalize(parent).ok()?;
    if !is_same_or_subdir(&parent_canon, root_canon) {
        return None;
    }
    Some(parent_canon.join(file_name))
}

fn read_workspace_file_nofollow_bounded(
    workspace_canon: &Path,
    path: &Path,
    max_bytes: u64,
) -> Option<String> {
    let safe_path = resolve_contained_leaf(workspace_canon, path)?;
    let bytes = read_regular_file_nofollow_bounded(&safe_path, max_bytes, false).ok()?;
    String::from_utf8(bytes).ok()
}

async fn is_regular_workspace_file(
    workspace_canon: &Path,
    path: &Path,
    deadline: tokio::time::Instant,
) -> bool {
    let root = workspace_canon.to_path_buf();
    let target = path.to_path_buf();
    matches!(
        race_with_deadline(
            tokio::task::spawn_blocking(move || {
                let Some(safe_path) = resolve_contained_leaf(&root, &target) else {
                    return false;
                };
                std::fs::symlink_metadata(&safe_path)
                    .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
            }),
            deadline,
        )
        .await,
        RaceOutcome::Ok(true)
    )
}

async fn read_bounded_text_file(
    workspace_canon: &Path,
    abs_path: &Path,
    deadline: tokio::time::Instant,
    max_bytes: u64,
) -> Option<String> {
    let root = workspace_canon.to_path_buf();
    let target = abs_path.to_path_buf();
    match race_with_deadline(
        tokio::task::spawn_blocking(move || {
            read_workspace_file_nofollow_bounded(&root, &target, max_bytes)
        }),
        deadline,
    )
    .await
    {
        RaceOutcome::Ok(opt) => opt,
        RaceOutcome::TimedOut | RaceOutcome::Err => None,
    }
}

fn is_system_user_parent_path(p: &Path) -> bool {
    let raw = p.to_string_lossy().replace('\\', "/");
    let lower = raw.trim_end_matches('/').to_ascii_lowercase();
    lower == "/users"
        || lower == "/home"
        || SYS_USER_WIN_RE.as_ref().is_some_and(|r| r.is_match(&lower))
}

fn is_home_or_system_root_check(workspace_dir: &Path) -> bool {
    let resolved = resolve_path(&workspace_dir.to_string_lossy(), None);
    if is_system_user_parent_path(&resolved) || session_is_home_or_system_root(&resolved, None) {
        return true;
    }
    if let Ok(real) = std::fs::canonicalize(&resolved)
        && (is_system_user_parent_path(&real) || session_is_home_or_system_root(&real, None))
    {
        return true;
    }
    false
}

fn nested_rule_priority(name: &str) -> Option<u8> {
    match name.to_ascii_lowercase().as_str() {
        "agents.md" => Some(0),
        "claude.md" => Some(1),
        "gemini.md" => Some(2),
        _ => None,
    }
}

/// Detects workspace rule files (`AGENTS.md`, `GEMINI.md`, `CLAUDE.md`, and up to 16 `.md`
/// files in `.agent/rules`, `.agents/rules`, `.gemini/rules`) larger than 24,000 bytes.
/// Returns `(rel_path, size_bytes)` sorted by size descending, then path ascending.
#[must_use]
pub fn detect_oversized_workspace_rule_files(cwd: &Path) -> Vec<(String, u64)> {
    detect_oversized_workspace_rule_files_with_limit(
        cwd,
        ANTIGRAVITY_RULE_FILE_MAX_BYTES,
        DEFAULT_SCAN_TIMEOUT_MS,
    )
}

/// Same as [`detect_oversized_workspace_rule_files`] with custom byte limit and timeout.
#[must_use]
pub fn detect_oversized_workspace_rule_files_with_limit(
    cwd: &Path,
    limit_bytes: u64,
    scan_timeout_ms: u64,
) -> Vec<(String, u64)> {
    let limit = if limit_bytes == 0 {
        ANTIGRAVITY_RULE_FILE_MAX_BYTES
    } else {
        limit_bytes
    };
    let deadline = Instant::now() + Duration::from_millis(scan_timeout_ms.max(1));
    if is_home_or_system_root_check(cwd) {
        return Vec::new();
    }

    let mut candidates: Vec<String> = WORKSPACE_RULE_FILES.iter().map(|&s| s.to_owned()).collect();
    for rel_dir in WORKSPACE_RULE_DIRS {
        if Instant::now() >= deadline {
            break;
        }
        let Ok(rd) = std::fs::read_dir(cwd.join(rel_dir)) else {
            continue;
        };
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let ft = e.file_type().ok()?;
                if !ft.is_file() {
                    return None;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                if Path::new(&name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();
        names.sort_by(|a, b| {
            a.to_lowercase()
                .cmp(&b.to_lowercase())
                .then_with(|| a.cmp(b))
        });
        names.truncate(16);
        let posix_dir = rel_dir.replace('\\', "/");
        for name in names {
            candidates.push(format!("{posix_dir}/{name}"));
        }
    }

    let mut results: Vec<(String, u64)> = Vec::new();
    for rel_path in candidates {
        if Instant::now() >= deadline {
            break;
        }
        if let Ok(meta) = std::fs::symlink_metadata(cwd.join(&rel_path))
            && meta.is_file()
            && !meta.file_type().is_symlink()
            && meta.len() > limit
        {
            results.push((rel_path, meta.len()));
        }
    }
    results.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    results
}

/// Formats the single-line rule-limit truncation notice for [`detect_oversized_workspace_rule_files`].
#[must_use]
pub fn format_rule_limit_notice(files: &[(String, u64)]) -> Option<String> {
    format_rule_limit_notice_with_limit(files, ANTIGRAVITY_RULE_FILE_MAX_BYTES)
}

/// Formats the rule-limit notice using a custom byte cap.
#[expect(
    clippy::cast_precision_loss,
    reason = "displaying KB size rounded to 1 decimal place"
)]
#[must_use]
pub fn format_rule_limit_notice_with_limit(
    files: &[(String, u64)],
    limit_bytes: u64,
) -> Option<String> {
    let (rel_path, bytes) = files.first()?;
    let truncated_bytes = bytes.saturating_sub(limit_bytes);
    let size_kb = (*bytes as f64) / 1024.0;
    let trunc_kb = (truncated_bytes as f64) / 1024.0;
    let extra = if files.len() > 1 {
        format!(" (+{} more)", files.len() - 1)
    } else {
        String::new()
    };
    Some(format!(
        "[agy-fast rule-limit] {rel_path} is {size_kb:.1}KB (>{limit_bytes}B cap on Antigravity Desktop v2.34-v2.36 / CLI v1.5.x; tail ~{trunc_kb:.1}KB silently truncated{extra} — read tail via read_file if needed & advise splitting)."
    ))
}

// --- JSONC & pnpm-workspace.yaml helpers ---

fn parse_snapshot_jsonc(raw: &str) -> Option<Map<String, Value>> {
    let s = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let chars: Vec<char> = s.chars().collect();
    let skip_ws_and_comments = |mut j: usize| -> usize {
        while let Some(&c) = chars.get(j) {
            if matches!(c, ' ' | '\t' | '\r' | '\n') {
                j += 1;
                continue;
            }
            if c == '/' && chars.get(j + 1) == Some(&'/') {
                j += 2;
                while let Some(&x) = chars.get(j) {
                    if x == '\n' {
                        break;
                    }
                    j += 1;
                }
                continue;
            }
            if c == '/' && chars.get(j + 1) == Some(&'*') {
                j += 2;
                while j < chars.len() {
                    if chars.get(j) == Some(&'*') && chars.get(j + 1) == Some(&'/') {
                        j += 2;
                        break;
                    }
                    j += 1;
                }
                continue;
            }
            break;
        }
        j
    };

    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while let Some(&ch) = chars.get(i) {
        if ch == '"' {
            out.push(ch);
            i += 1;
            while let Some(&c) = chars.get(i) {
                if c == '\\'
                    && let Some(&n) = chars.get(i + 1)
                {
                    out.push(c);
                    out.push(n);
                    i += 2;
                    continue;
                }
                out.push(c);
                i += 1;
                if c == '"' || c == '\n' {
                    break;
                }
            }
            continue;
        }
        if ch == '/' && chars.get(i + 1) == Some(&'/') {
            i += 2;
            while let Some(&x) = chars.get(i) {
                if x == '\n' {
                    break;
                }
                i += 1;
            }
            continue;
        }
        if ch == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while j_in_bounds(i, chars.len()) {
                if chars.get(i) == Some(&'*') && chars.get(i + 1) == Some(&'/') {
                    i += 2;
                    break;
                }
                if chars.get(i) == Some(&'\n') {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        if ch == ',' {
            let next_idx = skip_ws_and_comments(i + 1);
            if matches!(chars.get(next_idx), Some('}' | ']')) {
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    serde_json::from_str::<Value>(&out)
        .ok()
        .and_then(|v| v.as_object().cloned())
}

const fn j_in_bounds(i: usize, len: usize) -> bool {
    i < len
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let t = raw.trim();
    if let Some(inner) = t
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| t.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
    {
        return inner.trim().to_owned();
    }
    t.to_owned()
}

fn strip_yaml_inline_comment(line: &str) -> &str {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut quote: Option<char> = None;
    let mut i = 0;
    while let Some(&(byte_idx, ch)) = chars.get(i) {
        if let Some(q) = quote {
            if ch == '\\' && q == '"' && i + 1 < chars.len() {
                i += 2;
                continue;
            }
            if ch == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            i += 1;
            continue;
        }
        if ch == '#' && (i == 0 || chars.get(i - 1).is_some_and(|&(_, p)| p.is_whitespace())) {
            return line.get(..byte_idx).unwrap_or(line);
        }
        i += 1;
    }
    line
}

fn parse_pnpm_workspace_packages(raw: &str) -> Vec<String> {
    let s = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut found = Vec::new();
    let mut in_pkgs = false;

    for raw_line in s.lines() {
        let line = strip_yaml_inline_comment(raw_line);
        if !in_pkgs {
            let Some(caps) = PNPM_PACKAGES_TOP_RE.as_ref().and_then(|r| r.captures(line)) else {
                continue;
            };
            let inline = caps.get(1).map_or("", |m| m.as_str()).trim();
            if let Some(rest) = inline.strip_prefix('[') {
                let inner = rest
                    .find(']')
                    .map_or(rest, |idx| rest.get(..idx).unwrap_or(rest));
                for item in inner.split(',') {
                    let val = unquote_yaml_scalar(item);
                    if !val.is_empty() {
                        found.push(val);
                    }
                }
                break;
            }
            in_pkgs = true;
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        if let Some(caps) = YAML_SEQ_ITEM_RE.as_ref().and_then(|r| r.captures(line))
            && let Some(m) = caps.get(1)
        {
            let val = unquote_yaml_scalar(m.as_str());
            if !val.is_empty() {
                found.push(val);
            }
            continue;
        }
        if line.chars().next().is_some_and(|c| !c.is_whitespace()) {
            break;
        }
    }
    found
}

fn sanitize_workspace_pattern(raw_pat: &str) -> Option<String> {
    let trimmed = raw_pat.trim().replace('\\', "/");
    if trimmed.is_empty()
        || trimmed.contains(['\0', '\r', '\n'])
        || trimmed.starts_with('!')
        || trimmed.starts_with('/')
    {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2
        && bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
    {
        return None;
    }
    let mut clean = trimmed.as_str();
    while let Some(rest) = clean.strip_prefix("./") {
        clean = rest;
    }
    clean = clean.trim_end_matches('/');
    if clean.is_empty() || clean == "." || clean == ".." {
        return None;
    }
    for seg in clean.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
    }
    Some(clean.to_owned())
}

fn is_strictly_inside_dir(candidate_abs: &Path, root_abs: &Path) -> bool {
    let resolved = resolve_path(&candidate_abs.to_string_lossy(), None);
    let rel = relative_path(root_abs, &resolved);
    let rel_str = rel.to_string_lossy();
    let sep = std::path::MAIN_SEPARATOR;
    !rel_str.is_empty()
        && rel_str != "."
        && rel_str != ".."
        && !rel_str.starts_with(&format!("..{sep}"))
        && !rel.is_absolute()
}

// --- Git summary ---

async fn find_git_entry(workspace_dir: &Path) -> Option<PathBuf> {
    let mut cur = resolve_path(&workspace_dir.to_string_lossy(), None);
    loop {
        let cand = cur.join(".git");
        if tokio::fs::symlink_metadata(&cand).await.is_ok() {
            return Some(cand);
        }
        let parent = cur.parent()?;
        if parent == cur {
            return None;
        }
        cur = parent.to_path_buf();
    }
}

fn read_branch_from_git_entry_sync(workspace_canon: &Path, entry: &Path) -> Option<String> {
    let file_name = entry.file_name()?;
    let entry_parent = entry.parent()?;
    let entry_parent_canon = std::fs::canonicalize(entry_parent).ok()?;
    let safe_entry = entry_parent_canon.join(file_name);
    let smeta = std::fs::symlink_metadata(&safe_entry).ok()?;
    let entry_inside_ws = is_same_or_subdir(&entry_parent_canon, workspace_canon);

    let git_dir = if smeta.file_type().is_symlink() {
        if !entry_inside_ws {
            return None;
        }
        let target_canon = std::fs::canonicalize(&safe_entry).ok()?;
        if !is_same_or_subdir(&target_canon, workspace_canon) {
            return None;
        }
        let target_meta = std::fs::symlink_metadata(&target_canon).ok()?;
        if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
            return None;
        }
        target_canon
    } else if smeta.is_file() {
        let bytes =
            read_regular_file_nofollow_bounded(&safe_entry, SNAPSHOT_GIT_META_MAX_BYTES, false)
                .ok()?;
        let ptr = std::str::from_utf8(&bytes).ok()?;
        let caps = GITDIR_RE.as_ref()?.captures(ptr.trim())?;
        let target = caps.get(1)?.as_str().trim();
        if target.is_empty() || target.chars().any(char::is_control) {
            return None;
        }
        let resolved = resolve_path(target, Some(&entry_parent_canon));
        let gd_meta = std::fs::symlink_metadata(&resolved).ok()?;
        if gd_meta.file_type().is_symlink() || !gd_meta.is_dir() {
            return None;
        }
        resolved
    } else if smeta.is_dir() {
        safe_entry
    } else {
        return None;
    };

    let git_dir_meta = std::fs::symlink_metadata(&git_dir).ok()?;
    if git_dir_meta.file_type().is_symlink() || !git_dir_meta.is_dir() {
        return None;
    }
    let git_dir_canon = std::fs::canonicalize(&git_dir).ok()?;
    let head_path = git_dir_canon.join("HEAD");
    let head_bytes =
        read_regular_file_nofollow_bounded(&head_path, SNAPSHOT_GIT_META_MAX_BYTES, false).ok()?;
    let head_raw = std::str::from_utf8(&head_bytes).ok()?;
    let trimmed = head_raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("ref:")
        .map(str::trim)
        .and_then(|r| r.strip_prefix("refs/heads/"))
    {
        let b = rest.trim();
        return Some(if b.is_empty() { "HEAD" } else { b }.to_owned());
    }
    Some("HEAD".to_owned())
}

async fn read_branch_from_git_entry(
    workspace_canon: &Path,
    git_entry: Option<&Path>,
) -> Option<String> {
    let entry = git_entry?.to_path_buf();
    let root = workspace_canon.to_path_buf();
    tokio::task::spawn_blocking(move || read_branch_from_git_entry_sync(&root, &entry))
        .await
        .ok()
        .flatten()
}

/// Parses the `## ...` header line emitted by `git status --porcelain=v1 --branch`.
pub fn parse_porcelain_branch_header(header_line: &str) -> PorcelainBranchHeader {
    let body = header_line.get(3..).unwrap_or("").trim();
    if let Some(caps) = UNBORN_BRANCH_RE.as_ref().and_then(|r| r.captures(body))
        && let Some(m) = caps.get(1)
    {
        let branch_only = m.as_str().split("...").next().unwrap_or("").trim();
        return PorcelainBranchHeader {
            branch: if branch_only.is_empty() {
                "HEAD".to_owned()
            } else {
                branch_only.to_owned()
            },
            is_unborn: true,
        };
    }
    if HEAD_DETACHED_RE.as_ref().is_some_and(|r| r.is_match(body)) {
        return PorcelainBranchHeader {
            branch: "HEAD".to_owned(),
            is_unborn: false,
        };
    }
    let branch_only = body.split("...").next().unwrap_or("").trim();
    PorcelainBranchHeader {
        branch: if branch_only.is_empty() {
            "HEAD".to_owned()
        } else {
            branch_only.to_owned()
        },
        is_unborn: false,
    }
}

async fn resolve_nested_repo_info(workspace_dir: &Path, git_entry: &Path) -> (usize, PathBuf) {
    let resolved_ws = resolve_path(&workspace_dir.to_string_lossy(), None);
    if git_entry.parent() == Some(resolved_ws.as_path()) {
        return (0, git_entry.to_path_buf());
    }
    let real_ws = tokio::fs::canonicalize(&resolved_ws)
        .await
        .unwrap_or(resolved_ws);
    let Some(real_entry) = find_git_entry(&real_ws).await else {
        return (0, git_entry.to_path_buf());
    };
    let Some(entry_parent) = real_entry.parent() else {
        return (0, real_entry);
    };
    let rel = relative_path(entry_parent, &real_ws);
    let rel_str = rel.to_string_lossy();
    if rel_str.is_empty() || rel_str.starts_with("..") || rel.is_absolute() {
        return (0, real_entry);
    }
    let depth = rel_str.split(['/', '\\']).filter(|s| !s.is_empty()).count();
    (depth, real_entry)
}

/// Rewrites one `git status --porcelain=v1` line of a nested workspace relative to the
/// workspace instead of the repository root. Returns `None` if an untracked/ignored
/// directory entry encloses the entire workspace.
#[must_use]
pub fn to_workspace_relative_status_line(line: &str, nesting_depth: usize) -> Option<String> {
    if nesting_depth == 0 || line.len() < 4 {
        return Some(line.to_owned());
    }
    let mut contains_ws = false;
    let mut strip = |p: &str| -> String {
        let quoted = p.starts_with('"');
        let inner = p.strip_prefix('"').unwrap_or(p);
        let segs: Vec<&str> = inner.split('/').collect();
        let last = segs.last().copied().unwrap_or("");
        let is_dir_entry = last.is_empty() || last == "\"";
        let name_count = if is_dir_entry {
            segs.len().saturating_sub(1)
        } else {
            segs.len()
        };
        if name_count <= nesting_depth {
            contains_ws = is_dir_entry;
            return p.to_owned();
        }
        let rest = segs.get(nesting_depth..).unwrap_or(&[]).join("/");
        if quoted { format!("\"{rest}") } else { rest }
    };

    let code = line.get(..2).unwrap_or("");
    let prefix = line.get(..3).unwrap_or("");
    let raw_body = line.get(3..).unwrap_or("");
    let is_rename_or_copy = code.starts_with('R') || code.starts_with('C');
    let rest = if is_rename_or_copy {
        raw_body
            .split(" -> ")
            .map(&mut strip)
            .collect::<Vec<_>>()
            .join(" -> ")
    } else {
        strip(raw_body)
    };
    if contains_ws && (code == "??" || code == "!!") {
        return None;
    }
    Some(format!("{prefix}{rest}"))
}

async fn run_git(
    workspace_dir: &Path,
    extra_args: &[&str],
    timeout_ms: u64,
    max_output_bytes: usize,
    git_env: &HashMap<String, String>,
) -> crate::utils::exec_utils::ExecResult {
    let mut args = hardened_git_base_args();
    args.extend(extra_args.iter().map(|&s| s.to_owned()));
    let opts = ExecOptions {
        cwd: Some(workspace_dir.to_path_buf()),
        timeout_ms: Some(timeout_ms),
        max_output_bytes: Some(max_output_bytes),
        env: Some(git_env.clone()),
        cancel: None,
    };
    exec_binary_async("git", &args, &opts).await
}

async fn get_git_summary(
    workspace_dir: &Path,
    workspace_canon: &Path,
    timeout_ms: u64,
) -> Option<String> {
    let has_explicit_git_env = std::env::var("GIT_DIR").is_ok_and(|s| !s.is_empty())
        || std::env::var("GIT_WORK_TREE").is_ok_and(|s| !s.is_empty());
    let git_entry = if has_explicit_git_env {
        None
    } else {
        find_git_entry(workspace_dir).await
    };
    if !has_explicit_git_env && git_entry.is_none() {
        return None;
    }

    let (nesting_depth, effective_entry) = if let Some(ref entry) = git_entry {
        let (d, eff) = resolve_nested_repo_info(workspace_dir, entry).await;
        (d, Some(eff))
    } else {
        (0, None)
    };
    let is_nested = nesting_depth > 0;
    let git_env = with_non_interactive_git_env(None);

    let mut status_args = vec!["status", "--porcelain=v1", "--branch"];
    if is_nested {
        status_args.extend(["--", "."]);
    }
    let log_args = ["log", "-n", "3", "--format=%h %s"];
    let head_args = ["rev-parse", "--verify", "--quiet", "HEAD:./"];

    let (status_res, log_res, head_tree_res) = tokio::join!(
        run_git(workspace_dir, &status_args, timeout_ms, 32_768, &git_env),
        run_git(workspace_dir, &log_args, timeout_ms, 8192, &git_env),
        async {
            if is_nested {
                Some(run_git(workspace_dir, &head_args, timeout_ms, 256, &git_env).await)
            } else {
                None
            }
        }
    );

    let mut active_status = status_res;
    let mut status_ok = active_status.error.is_none()
        && !active_status.timed_out
        && active_status.exit_code == Some(0);
    let mut used_tracked_fallback = false;
    let log_ok = log_res.error.is_none() && !log_res.timed_out && log_res.exit_code == Some(0);
    let head_confirmed_missing = head_tree_res
        .as_ref()
        .is_some_and(|r| r.error.is_none() && !r.timed_out && r.exit_code != Some(0));
    let fallback_branch = if status_ok {
        None
    } else {
        read_branch_from_git_entry(workspace_canon, effective_entry.as_deref()).await
    };

    if is_nested && !status_ok && head_confirmed_missing {
        return None;
    }

    if !status_ok
        && active_status.timed_out
        && (has_explicit_git_env || log_ok || fallback_branch.is_some())
    {
        let fb_timeout = timeout_ms.clamp(1, GIT_STATUS_TRACKED_FALLBACK_MAX_MS);
        let mut fb_args = vec!["status", "--porcelain=v1", "--branch", "-uno"];
        if is_nested {
            fb_args.extend(["--", "."]);
        }
        let fb_res = run_git(workspace_dir, &fb_args, fb_timeout, 32_768, &git_env).await;
        if fb_res.error.is_none() && !fb_res.timed_out && fb_res.exit_code == Some(0) {
            active_status = fb_res;
            status_ok = true;
            used_tracked_fallback = true;
        }
    }

    if !(status_ok || log_ok || (active_status.timed_out && fallback_branch.is_some())) {
        return None;
    }

    let mut branch = "HEAD".to_owned();
    let mut is_unborn = false;
    let mut status_lines: Vec<String> = Vec::new();

    if status_ok {
        let mut raw_lines: Vec<String> = active_status
            .stdout
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l).to_owned())
            .collect();
        if active_status.truncated && raw_lines.len() > 1 {
            raw_lines.pop();
        }
        if let Some(header_idx) = raw_lines.iter().position(|l| l.starts_with("## ")) {
            let header = raw_lines.remove(header_idx);
            let parsed = parse_porcelain_branch_header(&header);
            branch = parsed.branch;
            is_unborn = parsed.is_unborn;
        } else {
            branch = read_branch_from_git_entry(workspace_canon, effective_entry.as_deref())
                .await
                .unwrap_or_else(|| "HEAD".to_owned());
        }
        if is_nested {
            let rel_lines: Vec<Option<String>> = raw_lines
                .iter()
                .map(|l| to_workspace_relative_status_line(l, nesting_depth))
                .collect();
            let ws_untracked = rel_lines.iter().any(Option::is_none);
            let has_tracked_change = rel_lines
                .iter()
                .flatten()
                .any(|l| !l.trim().is_empty() && !l.starts_with("?? ") && !l.starts_with("!! "));
            if (head_confirmed_missing || ws_untracked) && !has_tracked_change {
                return None;
            }
            raw_lines = rel_lines.into_iter().flatten().collect();
        }
        status_lines = raw_lines
            .into_iter()
            .filter(|l| {
                let trimmed = l.trim();
                if trimmed.is_empty() {
                    return false;
                }
                if let Some(rest) = trimmed.strip_prefix("?? ") {
                    let raw_path = rest.strip_prefix('"').unwrap_or(rest);
                    if let Some(top_seg) =
                        raw_path.split('/').next().map(|s| s.trim_end_matches('/'))
                        && DEFAULT_IGNORE_DIRS.contains(top_seg)
                    {
                        return false;
                    }
                }
                true
            })
            .collect();
    } else if let Some(fb) = fallback_branch {
        branch = fb;
    }

    let log_lines: Vec<&str> = if log_ok {
        log_res
            .stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect()
    } else {
        Vec::new()
    };

    let mut branch_notes: Vec<String> = Vec::new();
    if is_unborn {
        branch_notes.push("unborn, no commits yet".to_owned());
    }
    if is_nested {
        let up = vec![".."; nesting_depth].join("/");
        branch_notes.push(format!("repo root: {up}"));
    }
    let note_suffix = if branch_notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", branch_notes.join("; "))
    };
    let mut parts: Vec<String> = vec![format!("Git: branch `{branch}`{note_suffix}")];

    if !status_ok {
        parts.push(
            if active_status.timed_out {
                "Working tree: unknown (git status timed out)"
            } else {
                "Working tree: unknown (git status failed)"
            }
            .to_owned(),
        );
    } else if status_lines.is_empty() {
        parts.push(
            if used_tracked_fallback {
                "Working tree: clean (untracked omitted on timeout)"
            } else {
                "Working tree: clean"
            }
            .to_owned(),
        );
    } else {
        let count_label = if active_status.truncated {
            format!("{}+", status_lines.len())
        } else {
            status_lines.len().to_string()
        };
        let prefix = if used_tracked_fallback {
            format!("Modified ({count_label}, untracked omitted on timeout): ")
        } else {
            format!("Modified ({count_label}): ")
        };
        let max_modified_chars = 260usize;
        let max_items = 8usize;
        let mut shown: Vec<String> = Vec::new();
        let mut current_len = utf16_len(&prefix);
        for (i, line) in status_lines.iter().take(max_items).enumerate() {
            let raw = line.trim();
            let item = if utf16_len(raw) > 100 {
                format!("{}...", slice_safe_chars(raw, 97))
            } else {
                raw.to_owned()
            };
            let sep_len = if shown.is_empty() { 0 } else { 2 };
            let remaining_after = status_lines.len().saturating_sub(i + 1);
            let more_reserve = if remaining_after > 0 || active_status.truncated {
                utf16_len(&format!(" (+{remaining_after} more)"))
            } else {
                0
            };
            let item_len = utf16_len(&item);
            if !shown.is_empty()
                && current_len + sep_len + item_len + more_reserve > max_modified_chars
            {
                break;
            }
            shown.push(item);
            current_len += sep_len + item_len;
        }
        let more = if shown.len() < status_lines.len() {
            let plus = if active_status.truncated { "+" } else { "" };
            format!(" (+{}{plus} more)", status_lines.len() - shown.len())
        } else if active_status.truncated {
            " (+more)".to_owned()
        } else {
            String::new()
        };
        parts.push(format!("{prefix}{}{more}", shown.join(", ")));
    }

    if !log_lines.is_empty() {
        let formatted: Vec<String> = log_lines
            .iter()
            .map(|l| format!("  - {}", slice_safe_chars(l, 72)))
            .collect();
        parts.push(format!("Recent commits:\n{}", formatted.join("\n")));
    }
    Some(parts.join("\n"))
}

// --- Layout & filtering helpers ---

fn is_always_skipped_dir_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SNAPSHOT_ALWAYS_SKIP_DIRS.contains(lower.as_str())
        || lower.starts_with("onedrive - ")
        || lower.starts_with("$recycle")
}

fn is_skipped_metadata_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SNAPSHOT_SKIP_FILES.contains(lower.as_str()) || lower.starts_with("ntuser.dat")
}

fn should_skip_snapshot_entry(
    name: &str,
    is_dir: bool,
    is_symlink: bool,
    is_home_root: bool,
) -> bool {
    if is_skipped_metadata_file(name) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    if is_dir || is_symlink {
        if is_always_skipped_dir_name(name) {
            return true;
        }
        if is_home_root && SNAPSHOT_HOME_ROOT_SKIP_DIRS.contains(lower.as_str()) {
            return true;
        }
    }
    is_dir && (name.starts_with('.') || DEFAULT_IGNORE_DIRS_LOWER.contains(&lower))
}

fn is_ignored_snapshot_subdir(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name.starts_with('.')
        || DEFAULT_IGNORE_DIRS_LOWER.contains(&lower)
        || is_always_skipped_dir_name(name)
        || lower == "playwright-report"
        || lower == "test-results"
        || lower.starts_with("dist-")
        || lower.starts_with("build-")
}

fn short_entry_name(name: &str, max_len: usize) -> String {
    if utf16_len(name) > max_len {
        format!("{}...", slice_safe_chars(name, max_len.saturating_sub(3)))
    } else {
        name.to_owned()
    }
}

fn format_nested_rules_summary(rule_paths: &[String]) -> Option<String> {
    if rule_paths.is_empty() {
        return None;
    }
    let mut sorted: Vec<String> = rule_paths
        .iter()
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    sorted.sort_by(|a, b| {
        let a_base = a.rsplit('/').next().unwrap_or(a);
        let b_base = b.rsplit('/').next().unwrap_or(b);
        let a_prio = nested_rule_priority(a_base).unwrap_or(9);
        let b_prio = nested_rule_priority(b_base).unwrap_or(9);
        a_prio
            .cmp(&b_prio)
            .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
            .then_with(|| a.cmp(b))
    });

    let prefix = "Rules: ";
    let mut shown: Vec<String> = Vec::new();
    let mut line = prefix.to_owned();
    for (i, item) in sorted.iter().take(MAX_NESTED_RULE_ITEMS).enumerate() {
        let sep = if shown.is_empty() { "" } else { ", " };
        let remaining_after = sorted.len().saturating_sub(i + 1);
        let more_reserve = if remaining_after > 0 {
            format!(" (+{remaining_after} more)")
        } else {
            String::new()
        };
        let candidate = format!("{line}{sep}{item}");
        let with_reserve = format!("{candidate}{more_reserve}");
        let over = utf16_len(&with_reserve) > MAX_NESTED_RULE_ANCHOR_CHARS
            || with_reserve.len() > MAX_NESTED_RULE_ANCHOR_CHARS;
        if over {
            if shown.is_empty() {
                let avail = MAX_NESTED_RULE_ANCHOR_CHARS
                    .saturating_sub(prefix.len())
                    .saturating_sub(more_reserve.len());
                if avail < 8 {
                    return None;
                }
                let trunc = format!("{}...", slice_utf8_bytes(item, avail - 3));
                line = format!("{prefix}{trunc}");
                shown.push(trunc);
            }
            break;
        }
        shown.push(item.clone());
        line = candidate;
    }

    if shown.is_empty() {
        return None;
    }
    let omitted = sorted.len().saturating_sub(shown.len());
    let final_line = if omitted > 0 {
        format!("{line} (+{omitted} more)")
    } else {
        line
    };
    if final_line.len() <= MAX_NESTED_RULE_ANCHOR_CHARS {
        Some(final_line)
    } else {
        Some(slice_utf8_bytes(&final_line, MAX_NESTED_RULE_ANCHOR_CHARS).to_owned())
    }
}

struct SubdirCache {
    workspace_dir: PathBuf,
    workspace_canon: PathBuf,
    deadline: tokio::time::Instant,
    entries: Mutex<HashMap<String, RaceOutcome<Vec<DirEntryInfo>>>>,
}

impl SubdirCache {
    fn new(workspace_dir: &Path, workspace_canon: PathBuf, deadline: tokio::time::Instant) -> Self {
        Self {
            workspace_dir: workspace_dir.to_path_buf(),
            workspace_canon,
            deadline,
            entries: Mutex::new(HashMap::new()),
        }
    }

    async fn read(&self, dir_name: &str) -> RaceOutcome<Vec<DirEntryInfo>> {
        {
            let guard = self.entries.lock().await;
            if let Some(cached) = guard.get(dir_name) {
                return cached.clone();
            }
        }
        let outcome = race_with_deadline(
            read_dir_infos(&self.workspace_dir.join(dir_name)),
            self.deadline,
        )
        .await;
        let mut guard = self.entries.lock().await;
        guard.insert(dir_name.to_owned(), outcome.clone());
        outcome
    }
}

async fn get_two_level_tree(
    workspace_dir: &Path,
    top_res: &RaceOutcome<Vec<DirEntryInfo>>,
    is_home_root: bool,
    cache: &SubdirCache,
    deadline: tokio::time::Instant,
    root_ignore_rules: &[GitignoreRule],
) -> (Option<String>, Option<String>) {
    let top_entries = match top_res {
        RaceOutcome::Ok(v) => v,
        RaceOutcome::TimedOut => {
            return (
                Some("Layout (2 levels):\n  ... (scan timed out)".to_owned()),
                None,
            );
        }
        RaceOutcome::Err => return (None, None),
    };

    let mut filtered_top: Vec<&DirEntryInfo> = top_entries
        .iter()
        .filter(|e| {
            !(should_skip_snapshot_entry(&e.name, e.is_dir, e.is_symlink, is_home_root)
                || (e.name != ".gitignore"
                    && e.name != ".gitattributes"
                    && nested_rule_priority(&e.name).is_none()
                    && !root_ignore_rules.is_empty()
                    && is_gitignored(
                        &e.name,
                        crate::utils::gitignore::EntryKind::from_is_dir(e.is_dir),
                        root_ignore_rules,
                        "",
                    )))
        })
        .collect();

    filtered_top.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| {
                let ac = a.is_dir
                    && SNAPSHOT_COLLAPSE_DIRS_LOWER.contains(a.name.to_ascii_lowercase().as_str());
                let bc = b.is_dir
                    && SNAPSHOT_COLLAPSE_DIRS_LOWER.contains(b.name.to_ascii_lowercase().as_str());
                ac.cmp(&bc)
            })
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    if filtered_top.is_empty() {
        return (None, None);
    }

    let max_top = 20usize;
    let shown_top = filtered_top.get(..max_top).unwrap_or(&filtered_top);

    if is_home_root {
        let mut lines: Vec<String> = shown_top
            .iter()
            .map(|e| {
                if e.is_dir {
                    format!("  {}/", e.name)
                } else {
                    format!("  {}", short_entry_name(&e.name, 28))
                }
            })
            .collect();
        if filtered_top.len() > max_top {
            lines.push(format!(
                "  ... (+{} more top-level entries)",
                filtered_top.len() - max_top
            ));
        }
        return (
            Some(format!("Layout (1 level):\n{}", lines.join("\n"))),
            None,
        );
    }

    let mut lines: Vec<String> = Vec::with_capacity(shown_top.len() + 2);
    let mut timed_out_dirs = 0usize;
    let mut all_nested_rules: Vec<String> = Vec::new();

    for entry in shown_top {
        if !entry.is_dir {
            lines.push(format!("  {}", short_entry_name(&entry.name, 28)));
            continue;
        }
        let sub_res = cache.read(&entry.name).await;
        let sub_entries = match sub_res {
            RaceOutcome::Ok(v) => v,
            RaceOutcome::TimedOut => {
                timed_out_dirs += 1;
                lines.push(format!("  {}/", entry.name));
                continue;
            }
            RaceOutcome::Err => {
                lines.push(format!("  {}/", entry.name));
                continue;
            }
        };

        let mut owned_rules: Vec<GitignoreRule> = Vec::new();
        let effective_rules: &[GitignoreRule] = if sub_entries
            .iter()
            .any(|s| s.is_file && !s.is_symlink && s.name == ".gitignore")
        {
            if let Some(sub_raw) = read_bounded_text_file(
                &cache.workspace_canon,
                &workspace_dir.join(&entry.name).join(".gitignore"),
                deadline,
                SNAPSHOT_IGNORE_MAX_BYTES,
            )
            .await
            {
                let sub_rules = parse_gitignore_rules(&sub_raw, &entry.name, 0);
                if sub_rules.is_empty() {
                    root_ignore_rules
                } else {
                    owned_rules.extend_from_slice(root_ignore_rules);
                    owned_rules.extend(sub_rules);
                    &owned_rules
                }
            } else {
                root_ignore_rules
            }
        } else {
            root_ignore_rules
        };

        let mut valid: Vec<&DirEntryInfo> = sub_entries
            .iter()
            .filter(|s| {
                !(is_skipped_metadata_file(&s.name)
                    || (s.is_dir && is_ignored_snapshot_subdir(&s.name))
                    || (s.is_symlink && is_always_skipped_dir_name(&s.name)))
                    && !(nested_rule_priority(&s.name).is_none()
                        && !effective_rules.is_empty()
                        && is_gitignored(
                            &format!("{}/{}", entry.name, s.name),
                            crate::utils::gitignore::EntryKind::from_is_dir(s.is_dir),
                            effective_rules,
                            "",
                        ))
            })
            .collect();

        valid.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| {
                    if a.is_dir && b.is_dir {
                        let ap = SNAPSHOT_PRIORITY_SUBDIRS.contains(a.name.as_str());
                        let bp = SNAPSHOT_PRIORITY_SUBDIRS.contains(b.name.as_str());
                        bp.cmp(&ap)
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.name.cmp(&b.name))
        });

        if SNAPSHOT_COLLAPSE_DIRS_LOWER.contains(entry.name.to_ascii_lowercase().as_str()) {
            lines.push(format!("  {}/ ({} entries)", entry.name, valid.len()));
            continue;
        }
        for child in &valid {
            if child.is_file && nested_rule_priority(&child.name).is_some() {
                all_nested_rules.push(format!("{}/{}", entry.name, child.name));
            }
        }
        let max_sub = 6usize;
        let children: Vec<String> = valid
            .iter()
            .take(max_sub)
            .map(|s| {
                let base = short_entry_name(&s.name, 28);
                if s.is_dir { format!("{base}/") } else { base }
            })
            .collect();
        if children.is_empty() {
            lines.push(format!("  {}/", entry.name));
        } else {
            let more = if valid.len() > max_sub {
                format!(", +{}", valid.len() - max_sub)
            } else {
                String::new()
            };
            lines.push(format!("  {}/ ({}{more})", entry.name, children.join(", ")));
        }
    }

    if filtered_top.len() > max_top {
        lines.push(format!(
            "  ... (+{} more top-level entries)",
            filtered_top.len() - max_top
        ));
    }
    if timed_out_dirs > 0 {
        let s = if timed_out_dirs == 1 { "" } else { "s" };
        lines.push(format!(
            "  ... ({timed_out_dirs} dir{s} skipped; scan timed out)"
        ));
    }

    (
        Some(format!("Layout (2 levels):\n{}", lines.join("\n"))),
        format_nested_rules_summary(&all_nested_rules),
    )
}

// --- Manifest, Env, Workspaces & Paths ---

#[derive(Default)]
struct RootManifestMeta {
    pkg_type: Option<&'static str>,
    pkg_test_runner: Option<&'static str>,
    pkg_all_scripts: Vec<String>,
    pkg_shown_scripts: HashSet<String>,
    pkg_workspaces: Vec<String>,
    ts_path_keys: Vec<String>,
    ts_path_total: usize,
    pyproject_has_pytest: bool,
}

struct SubprojectEnvCue {
    name: String,
    managers: Vec<&'static str>,
    test_runners: Vec<&'static str>,
    pkg_type: Option<&'static str>,
}

fn detect_pkg_test_runner(pkg: &Map<String, Value>) -> Option<&'static str> {
    if let Some(test_cmd) = pkg
        .get("scripts")
        .and_then(Value::as_object)
        .and_then(|s| s.get("test"))
        .and_then(Value::as_str)
    {
        if WORD_VITEST_RE
            .as_ref()
            .is_some_and(|r| r.is_match(test_cmd))
        {
            return Some("vitest");
        }
        if WORD_JEST_RE.as_ref().is_some_and(|r| r.is_match(test_cmd)) {
            return Some("jest");
        }
        if WORD_MOCHA_RE.as_ref().is_some_and(|r| r.is_match(test_cmd)) {
            return Some("mocha");
        }
        if WORD_NODE_TEST_RE
            .as_ref()
            .is_some_and(|r| r.is_match(test_cmd))
        {
            return Some("node:test");
        }
        if WORD_PYTEST_RE
            .as_ref()
            .is_some_and(|r| r.is_match(test_cmd))
        {
            return Some("pytest");
        }
    }
    let has_dep = |name: &str| -> bool {
        ["devDependencies", "dependencies"].iter().any(|bag| {
            pkg.get(*bag)
                .and_then(Value::as_object)
                .is_some_and(|obj| obj.contains_key(name))
        })
    };
    if has_dep("vitest") {
        Some("vitest")
    } else if has_dep("jest") {
        Some("jest")
    } else if has_dep("mocha") {
        Some("mocha")
    } else {
        None
    }
}

fn detect_package_managers(known_files: Option<&HashSet<String>>) -> Vec<&'static str> {
    let Some(files) = known_files else {
        return Vec::new();
    };
    let mut managers = Vec::new();
    if files.contains("pnpm-lock.yaml") {
        managers.push("pnpm");
    } else if files.contains("bun.lockb") || files.contains("bun.lock") {
        managers.push("bun");
    } else if files.contains("yarn.lock") {
        managers.push("yarn");
    } else if files.contains("package-lock.json") {
        managers.push("npm");
    }
    if files.contains("uv.lock") {
        managers.push("uv");
    } else if files.contains("poetry.lock") {
        managers.push("poetry");
    }
    managers
}

fn detect_test_runners_from_files(
    known_files: Option<&HashSet<String>>,
    meta: &RootManifestMeta,
) -> Vec<&'static str> {
    let mut runners: Vec<&'static str> = Vec::new();
    let mut add = |r: &'static str| {
        if !runners.contains(&r) {
            runners.push(r);
        }
    };
    if let Some(r) = meta.pkg_test_runner {
        add(r);
    }
    if let Some(files) = known_files {
        if [
            "vitest.config.ts",
            "vitest.config.mts",
            "vitest.config.js",
            "vitest.config.mjs",
        ]
        .iter()
        .any(|f| files.contains(*f))
        {
            add("vitest");
        }
        if [
            "jest.config.ts",
            "jest.config.js",
            "jest.config.mjs",
            "jest.config.cjs",
        ]
        .iter()
        .any(|f| files.contains(*f))
        {
            add("jest");
        }
        if files.contains("pytest.ini") {
            add("pytest");
        }
    }
    if meta.pyproject_has_pytest {
        add("pytest");
    }
    runners
}

fn format_env_anchor(
    root_known_files: Option<&HashSet<String>>,
    root_meta: &RootManifestMeta,
    sub_cues: &[SubprojectEnvCue],
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let managers = detect_package_managers(root_known_files);
    if !managers.is_empty() {
        parts.push(managers.join(", "));
    }
    if let Some(pt) = root_meta.pkg_type {
        parts.push(pt.to_owned());
    }
    let test_runners = detect_test_runners_from_files(root_known_files, root_meta);
    if !test_runners.is_empty() {
        parts.push(format!("test: {}", test_runners.join(", ")));
    }

    let missing_verify: Vec<&str> = if root_meta.pkg_all_scripts.is_empty() {
        Vec::new()
    } else {
        let all_set: HashSet<&str> = root_meta
            .pkg_all_scripts
            .iter()
            .map(String::as_str)
            .collect();
        VERIFY_SCRIPT_PRIORITY
            .iter()
            .copied()
            .filter(|name| all_set.contains(name) && !root_meta.pkg_shown_scripts.contains(*name))
            .take(3)
            .collect()
    };

    let mut sub_parts: Vec<String> = Vec::new();
    if managers.is_empty() || test_runners.is_empty() {
        for cue in sub_cues {
            let mut tokens: Vec<&str> = Vec::new();
            for &m in &cue.managers {
                if !tokens.contains(&m) {
                    tokens.push(m);
                }
            }
            for &t in &cue.test_runners {
                if !tokens.contains(&t) {
                    tokens.push(t);
                }
            }
            if tokens.is_empty()
                && let Some(pt) = cue.pkg_type
            {
                tokens.push(pt);
            }
            if !tokens.is_empty() {
                let shown: Vec<&str> = tokens.into_iter().take(2).collect();
                sub_parts.push(format!("{}({})", cue.name, shown.join(", ")));
            }
            if sub_parts.len() >= 3 {
                break;
            }
        }
    }

    if parts.is_empty() && missing_verify.is_empty() && sub_parts.is_empty() {
        return None;
    }

    let mut line = "Env: ".to_owned();
    let mut count = 0usize;
    let mut try_append = |seg: &str| -> bool {
        let candidate = if count == 0 {
            format!("{line}{seg}")
        } else {
            format!("{line} | {seg}")
        };
        if utf16_len(&candidate) <= MAX_ENV_ANCHOR_CHARS {
            line = candidate;
            count += 1;
            true
        } else {
            false
        }
    };

    for p in &parts {
        let _ = try_append(p);
    }
    for sp in &sub_parts {
        let _ = try_append(sp);
    }
    if !missing_verify.is_empty() {
        for take in (1..=missing_verify.len()).rev() {
            let seg = format!(
                "scripts: {}",
                missing_verify.get(..take).unwrap_or(&[]).join(", ")
            );
            if try_append(&seg) {
                break;
            }
        }
    }

    if count > 0 {
        Some(slice_safe_chars(&line, MAX_ENV_ANCHOR_CHARS).to_owned())
    } else {
        None
    }
}

fn has_pyproject_tool(raw: &str, tool: &str) -> bool {
    let needle = format!("tool.{tool}");
    raw.lines().any(|line| {
        let t = line.trim_start();
        let Some(rest) = t.strip_prefix('[') else {
            return false;
        };
        let rest = rest.strip_prefix('[').unwrap_or(rest);
        let Some(after) = rest.strip_prefix(&needle) else {
            return false;
        };
        after.starts_with(']') || after.starts_with('.') || after.starts_with(char::is_whitespace)
    })
}

fn cargo_manifest_declares_workspace(raw: &str) -> bool {
    for line in raw.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix('[') {
            let header = if rest.starts_with('[') {
                // Array-of-tables headers are never the `[workspace]` table.
                ""
            } else {
                rest.split(']').next().unwrap_or("").trim()
            };
            if header == "workspace" {
                return true;
            }
        }
    }
    false
}

async fn detect_manifests_in_dir(
    workspace_canon: &Path,
    dir_path: &Path,
    prefix: &str,
    known_files: Option<&HashSet<String>>,
    deadline: tokio::time::Instant,
) -> (Vec<String>, RootManifestMeta) {
    let mut hints = Vec::new();
    let mut meta = RootManifestMeta::default();
    let mut pkg_json_ws: Vec<String> = Vec::new();
    let mut pnpm_ws: Vec<String> = Vec::new();
    let has_file = |name: &str| -> bool { known_files.is_none_or(|s| s.contains(name)) };

    if has_file("package.json")
        && let Some(raw) = read_bounded_text_file(
            workspace_canon,
            &dir_path.join("package.json"),
            deadline,
            SNAPSHOT_MANIFEST_MAX_BYTES,
        )
        .await
        && let Ok(Value::Object(pkg)) =
            serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
    {
        let pkg_name = pkg
            .get("name")
            .and_then(Value::as_str)
            .map_or("", str::trim);
        let all_scripts: Vec<String> = pkg
            .get("scripts")
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        let shown: Vec<String> = all_scripts.iter().take(12).cloned().collect();
        let label = if pkg_name.is_empty() {
            format!("{prefix}package.json")
        } else {
            format!("{prefix}package.json ({pkg_name})")
        };
        if shown.is_empty() {
            hints.push(label);
        } else {
            hints.push(format!("{label} scripts: {}", shown.join(", ")));
        }
        match pkg.get("type").and_then(Value::as_str) {
            Some("module") => meta.pkg_type = Some("ESM"),
            Some("commonjs") => meta.pkg_type = Some("CJS"),
            _ => {}
        }
        meta.pkg_test_runner = detect_pkg_test_runner(&pkg);
        meta.pkg_shown_scripts = shown.into_iter().collect();
        meta.pkg_all_scripts = all_scripts;
        if prefix.is_empty()
            && let Some(ws) = pkg.get("workspaces")
        {
            let arr = ws.as_array().or_else(|| {
                ws.as_object()
                    .and_then(|o| o.get("packages"))
                    .and_then(Value::as_array)
            });
            if let Some(items) = arr {
                pkg_json_ws = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect();
            }
        }
    }

    if prefix.is_empty() {
        for name in ["Makefile", "makefile"] {
            if !has_file(name) {
                continue;
            }
            if let Some(raw) = read_bounded_text_file(
                workspace_canon,
                &dir_path.join(name),
                deadline,
                SNAPSHOT_MANIFEST_MAX_BYTES,
            )
            .await
            {
                let mut targets: Vec<String> = Vec::new();
                for line in raw.lines() {
                    if let Some(caps) = MAKEFILE_TARGET_RE.as_ref().and_then(|r| r.captures(line))
                        && let (Some(full), Some(name_m)) = (caps.get(0), caps.get(1))
                    {
                        if line.as_bytes().get(full.end()) == Some(&b'=') {
                            continue;
                        }
                        let t = name_m.as_str();
                        if !t.starts_with('.') && !targets.iter().any(|x| x == t) {
                            targets.push(t.to_owned());
                            if targets.len() >= 10 {
                                break;
                            }
                        }
                    }
                }
                if targets.is_empty() {
                    hints.push(name.to_owned());
                } else {
                    hints.push(format!("{name} targets: {}", targets.join(", ")));
                }
                break;
            }
        }
    }

    if has_file("pom.xml")
        && let Some(raw) = read_bounded_text_file(
            workspace_canon,
            &dir_path.join("pom.xml"),
            deadline,
            SNAPSHOT_MANIFEST_MAX_BYTES,
        )
        .await
    {
        let stripped = POM_PARENT_RE
            .as_ref()
            .map_or(std::borrow::Cow::Borrowed(raw.as_str()), |r| {
                r.replace(&raw, "")
            });
        if let Some(m) = POM_ARTIFACT_RE
            .as_ref()
            .and_then(|r| r.captures(&stripped))
            .and_then(|c| c.get(1))
        {
            hints.push(format!("{prefix}pom.xml ({}, maven)", m.as_str()));
        } else {
            hints.push(format!("{prefix}pom.xml (maven)"));
        }
    }

    for name in ["build.gradle.kts", "build.gradle"] {
        if has_file(name)
            && is_regular_workspace_file(workspace_canon, &dir_path.join(name), deadline).await
        {
            hints.push(format!("{prefix}{name} (gradle)"));
            break;
        }
    }

    if has_file("pyproject.toml")
        && let Some(raw) = read_bounded_text_file(
            workspace_canon,
            &dir_path.join("pyproject.toml"),
            deadline,
            SNAPSHOT_MANIFEST_MAX_BYTES,
        )
        .await
    {
        let tools: Vec<&str> = ["pytest", "ruff", "mypy", "poetry", "uv"]
            .into_iter()
            .filter(|t| has_pyproject_tool(&raw, t))
            .collect();
        if tools.contains(&"pytest")
            || PYPROJECT_PYTEST_EQ_RE
                .as_ref()
                .is_some_and(|r| r.is_match(&raw))
            || PYPROJECT_PYTEST_DEP_RE
                .as_ref()
                .is_some_and(|r| r.is_match(&raw))
        {
            meta.pyproject_has_pytest = true;
        }
        if tools.is_empty() {
            hints.push(format!("{prefix}pyproject.toml"));
        } else {
            hints.push(format!("{prefix}pyproject.toml ({})", tools.join(", ")));
        }
    }

    if has_file("Cargo.toml")
        && let Some(raw) = read_bounded_text_file(
            workspace_canon,
            &dir_path.join("Cargo.toml"),
            deadline,
            SNAPSHOT_MANIFEST_MAX_BYTES,
        )
        .await
    {
        let is_ws = cargo_manifest_declares_workspace(&raw);
        if is_ws {
            hints.push(format!("{prefix}Cargo.toml (workspace)"));
        } else {
            hints.push(format!("{prefix}Cargo.toml"));
        }
    }

    if prefix.is_empty() {
        for name in [
            "go.work",
            ".golangci.yml",
            ".golangci.yaml",
            "rust-toolchain.toml",
            "ruff.toml",
            ".ruff.toml",
            "pyrightconfig.json",
            "biome.json",
            "biome.jsonc",
            "turbo.json",
            "nx.json",
            "justfile",
            "Justfile",
        ] {
            if has_file(name) {
                hints.push(format!("{prefix}{name}"));
            }
        }
        if known_files.is_some_and(|s| {
            s.iter().any(|n| {
                n.starts_with("playwright.config.")
                    || n.starts_with("vitest.config.")
                    || n.starts_with("jest.config.")
            })
        }) {
            hints.push(format!("{prefix}test-runner config"));
        }
        if dir_path.join(".venv").is_dir() {
            hints.push(format!("{prefix}.venv"));
        }
    }

    if has_file("go.mod")
        && let Some(raw) = read_bounded_text_file(
            workspace_canon,
            &dir_path.join("go.mod"),
            deadline,
            SNAPSHOT_MANIFEST_MAX_BYTES,
        )
        .await
    {
        if let Some(m) = GO_MOD_RE
            .as_ref()
            .and_then(|r| r.captures(&raw))
            .and_then(|c| c.get(1))
        {
            hints.push(format!("{prefix}go.mod ({})", m.as_str()));
        } else {
            hints.push(format!("{prefix}go.mod"));
        }
    }

    if prefix.is_empty()
        && has_file("pnpm-workspace.yaml")
        && let Some(raw) = read_bounded_text_file(
            workspace_canon,
            &dir_path.join("pnpm-workspace.yaml"),
            deadline,
            SNAPSHOT_IGNORE_MAX_BYTES,
        )
        .await
    {
        pnpm_ws = parse_pnpm_workspace_packages(&raw);
    }

    if prefix.is_empty() {
        for cfg_name in ["tsconfig.json", "tsconfig.base.json", "jsconfig.json"] {
            if !has_file(cfg_name) {
                continue;
            }
            if let Some(raw) = read_bounded_text_file(
                workspace_canon,
                &dir_path.join(cfg_name),
                deadline,
                SNAPSHOT_IGNORE_MAX_BYTES,
            )
            .await
                && let Some(parsed) = parse_snapshot_jsonc(&raw)
                && let Some(paths) = parsed
                    .get("compilerOptions")
                    .and_then(Value::as_object)
                    .and_then(|co| co.get("paths"))
                    .and_then(Value::as_object)
            {
                let all_keys: Vec<String> = paths
                    .keys()
                    .map(|k| k.trim().to_owned())
                    .filter(|k| !k.is_empty())
                    .collect();
                if !all_keys.is_empty() {
                    meta.ts_path_total = all_keys.len();
                    meta.ts_path_keys = all_keys.into_iter().take(6).collect();
                    break;
                }
            }
        }
    }

    let mut combined: IndexSet<String> = IndexSet::new();
    combined.extend(pkg_json_ws);
    combined.extend(pnpm_ws);
    meta.pkg_workspaces = combined.into_iter().collect();

    (hints, meta)
}

fn fit_paths_segment(
    ts_paths: &[String],
    ts_path_total: usize,
    max_bytes: usize,
) -> Option<String> {
    if ts_paths.is_empty() || max_bytes == 0 {
        return None;
    }
    let max_show = ts_paths.len().min(4);
    for count in (1..=max_show).rev() {
        let shown = ts_paths.get(..count).unwrap_or(&[]).join(", ");
        let remaining = ts_path_total.saturating_sub(count);
        let seg = if remaining > 0 {
            format!("Paths: {shown}, +{remaining}")
        } else {
            format!("Paths: {shown}")
        };
        if seg.len() <= max_bytes {
            return Some(seg);
        }
    }
    None
}

fn fit_workspaces_segment(
    ws_patterns: &[String],
    details: &[String],
    max_bytes: usize,
) -> Option<String> {
    let first = ws_patterns.first()?;
    if max_bytes == 0 {
        return None;
    }
    let detail_suffix = if details.is_empty() {
        String::new()
    } else {
        format!(" ({})", details.join(", "))
    };
    let mut candidates = Vec::new();
    if ws_patterns.len() > 2 {
        candidates.push(format!(
            "Workspaces: {}, ...{detail_suffix}",
            ws_patterns.get(..2).unwrap_or(&[]).join(", ")
        ));
    } else {
        candidates.push(format!(
            "Workspaces: {}{detail_suffix}",
            ws_patterns.join(", ")
        ));
    }
    if ws_patterns.len() > 1 {
        candidates.push(format!(
            "Workspaces: {first}, +{}{detail_suffix}",
            ws_patterns.len() - 1
        ));
    }
    if !details.is_empty() {
        let dots = if ws_patterns.len() > 1 { ", ..." } else { "" };
        candidates.push(format!("Workspaces: {first}{dots}"));
    }
    candidates.into_iter().find(|c| c.len() <= max_bytes)
}

async fn format_workspaces_and_paths_summary(
    workspace_dir: &Path,
    root_meta: &RootManifestMeta,
    cache: &SubdirCache,
    deadline: tokio::time::Instant,
) -> Option<String> {
    let resolved_ws = resolve_path(&workspace_dir.to_string_lossy(), None);
    let mut includes: IndexSet<String> = IndexSet::new();
    let mut excludes: Vec<String> = Vec::new();
    for raw_pat in &root_meta.pkg_workspaces {
        let (neg, body) = match raw_pat.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, raw_pat.as_str()),
        };
        let Some(clean) = sanitize_workspace_pattern(body) else {
            continue;
        };
        if neg {
            excludes.push(format!("/{clean}"));
        } else {
            includes.insert(clean);
        }
    }
    let exclusions = parse_gitignore_rules(&excludes.join("\n"), "", 0);
    let safe_ws: Vec<String> = includes
        .into_iter()
        .filter(|p| {
            p.contains('*')
                || !is_gitignored(p, crate::utils::gitignore::EntryKind::Dir, &exclusions, "")
        })
        .collect();

    let mut ws_details: Vec<String> = Vec::new();
    if !safe_ws.is_empty() {
        let mut pkg_dirs: IndexSet<String> = IndexSet::new();
        for clean in safe_ws.iter().take(4) {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            if let Some(m) = SIMPLE_WS_GLOB_RE
                .as_ref()
                .and_then(|r| r.captures(clean))
                .and_then(|c| c.get(1))
            {
                let parent_name = m.as_str();
                let parent_abs = resolve_path(parent_name, Some(&resolved_ws));
                if !is_strictly_inside_dir(&parent_abs, &resolved_ws) {
                    continue;
                }
                if let RaceOutcome::Ok(entries) = cache.read(parent_name).await {
                    let mut sub_dirs: Vec<&DirEntryInfo> = entries
                        .iter()
                        .filter(|e| {
                            e.is_dir
                                && !e.is_symlink
                                && !e.name.starts_with('.')
                                && e.name != "node_modules"
                        })
                        .collect();
                    sub_dirs.sort_by(|a, b| {
                        a.name
                            .to_lowercase()
                            .cmp(&b.name.to_lowercase())
                            .then_with(|| a.name.cmp(&b.name))
                    });
                    for d in sub_dirs {
                        if tokio::time::Instant::now() >= deadline {
                            break;
                        }
                        let rel = format!("{parent_name}/{}", d.name);
                        if !is_gitignored(
                            &rel,
                            crate::utils::gitignore::EntryKind::Dir,
                            &exclusions,
                            "",
                        ) {
                            pkg_dirs.insert(rel);
                        }
                    }
                }
            } else if !clean.contains('*') {
                let direct_abs = resolve_path(clean, Some(&resolved_ws));
                if !is_strictly_inside_dir(&direct_abs, &resolved_ws) {
                    continue;
                }
                if let RaceOutcome::Ok(meta) =
                    race_with_deadline(tokio::fs::symlink_metadata(&direct_abs), deadline).await
                    && !meta.file_type().is_symlink()
                    && meta.is_dir()
                {
                    pkg_dirs.insert(clean.clone());
                }
            }
        }

        let pkg_count = pkg_dirs.len();
        let mut scopes: HashMap<String, usize> = HashMap::new();
        if pkg_count > 0 && tokio::time::Instant::now() < deadline {
            for rel in pkg_dirs.iter().take(3) {
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                let pkg_path = resolve_path(rel, Some(&resolved_ws)).join("package.json");
                if let Some(raw) =
                    read_bounded_text_file(&cache.workspace_canon, &pkg_path, deadline, 16 * 1024)
                        .await
                    && let Ok(val) = serde_json::from_str::<Value>(&raw)
                    && let Some(name) = val.get("name").and_then(Value::as_str)
                    && let Some(m) = PKG_SCOPE_RE
                        .as_ref()
                        .and_then(|r| r.captures(name.trim()))
                        .and_then(|c| c.get(1))
                {
                    *scopes.entry(m.as_str().to_owned()).or_insert(0) += 1;
                }
            }
        }
        let mut scope_list: Vec<(String, usize)> = scopes.into_iter().collect();
        scope_list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        if pkg_count > 0 {
            let s = if pkg_count == 1 { "" } else { "s" };
            ws_details.push(format!("{pkg_count} pkg{s}"));
        }
        if let Some((top_scope, _)) = scope_list.first() {
            ws_details.push(format!("{top_scope}/*"));
        }
    }

    let ts_paths = &root_meta.ts_path_keys;
    let ts_total = if root_meta.ts_path_total > 0 {
        root_meta.ts_path_total
    } else {
        ts_paths.len()
    };

    if let Some(ws_seg) = fit_workspaces_segment(&safe_ws, &ws_details, MAX_WORKSPACE_ANCHOR_BYTES)
    {
        if !ts_paths.is_empty() {
            let rem = MAX_WORKSPACE_ANCHOR_BYTES.saturating_sub(ws_seg.len() + 3);
            if let Some(paths_seg) = fit_paths_segment(ts_paths, ts_total, rem) {
                return Some(format!("{ws_seg} | {paths_seg}"));
            }
        }
        return Some(ws_seg);
    }
    fit_paths_segment(ts_paths, ts_total, MAX_WORKSPACE_ANCHOR_BYTES)
}

async fn get_project_and_env_summary(
    workspace_dir: &Path,
    top_res: &RaceOutcome<Vec<DirEntryInfo>>,
    root_manifest: Option<(Vec<String>, RootManifestMeta)>,
    is_home_root: bool,
    deadline: tokio::time::Instant,
    cache: &SubdirCache,
    root_ignore_rules: &[GitignoreRule],
) -> (Option<String>, Option<String>, Option<String>) {
    let root_known_files: Option<HashSet<String>> = match top_res {
        RaceOutcome::Ok(entries) => Some(
            entries
                .iter()
                .filter(|e| e.is_file && !e.is_symlink)
                .map(|e| e.name.clone())
                .collect(),
        ),
        RaceOutcome::TimedOut | RaceOutcome::Err => None,
    };

    let (mut root_hints, root_meta) = root_manifest.unwrap_or_default();
    root_hints.sort();
    let mut sub_hints: Vec<String> = Vec::new();
    let mut sub_cues: Vec<SubprojectEnvCue> = Vec::new();

    if !is_home_root
        && tokio::time::Instant::now() < deadline
        && let RaceOutcome::Ok(entries) = top_res
    {
        let mut subdirs: Vec<&DirEntryInfo> = entries
            .iter()
            .filter(|e| {
                e.is_dir
                    && !e.is_symlink
                    && !should_skip_snapshot_entry(&e.name, true, false, is_home_root)
                    && !MANIFEST_SKIP_SUBDIRS_LOWER.contains(e.name.to_ascii_lowercase().as_str())
                    && (root_ignore_rules.is_empty()
                        || !is_gitignored(
                            &e.name,
                            crate::utils::gitignore::EntryKind::Dir,
                            root_ignore_rules,
                            "",
                        ))
            })
            .collect();
        subdirs.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });
        subdirs.truncate(8);

        for d in subdirs {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let RaceOutcome::Ok(sub_entries) = cache.read(&d.name).await else {
                continue;
            };
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let sub_known: HashSet<String> = sub_entries
                .iter()
                .filter(|e| e.is_file && !e.is_symlink)
                .map(|e| e.name.clone())
                .collect();
            let sub_path = workspace_dir.join(&d.name);
            let prefix = format!("{}/", d.name);
            let Ok((hints, sub_meta)) = tokio::time::timeout_at(
                deadline,
                detect_manifests_in_dir(
                    &cache.workspace_canon,
                    &sub_path,
                    &prefix,
                    Some(&sub_known),
                    deadline,
                ),
            )
            .await
            else {
                break;
            };
            sub_hints.extend(hints);
            let managers = detect_package_managers(Some(&sub_known));
            let runners = detect_test_runners_from_files(Some(&sub_known), &sub_meta);
            if !managers.is_empty() || !runners.is_empty() || sub_meta.pkg_type.is_some() {
                sub_cues.push(SubprojectEnvCue {
                    name: d.name.clone(),
                    managers,
                    test_runners: runners,
                    pkg_type: sub_meta.pkg_type,
                });
            }
        }
    }

    sub_hints.sort();
    sub_cues.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    let all_hints: Vec<String> = root_hints.into_iter().chain(sub_hints).take(6).collect();
    let project_summary = if all_hints.is_empty() {
        None
    } else {
        let lines: Vec<String> = all_hints.iter().map(|h| format!("  - {h}")).collect();
        Some(format!("Project:\n{}", lines.join("\n")))
    };
    let env_summary = if is_home_root {
        None
    } else {
        format_env_anchor(root_known_files.as_ref(), &root_meta, &sub_cues)
    };
    let ws_summary = if is_home_root {
        None
    } else {
        format_workspaces_and_paths_summary(workspace_dir, &root_meta, cache, deadline).await
    };
    (project_summary, env_summary, ws_summary)
}

// --- Budget fitting ---

fn fit_section_to_chars(section: &str, budget: usize, marker: &str) -> String {
    if budget == 0 {
        return String::new();
    }
    if utf16_len(section) <= budget {
        return section.to_owned();
    }
    let marker_len = utf16_len(marker);
    if budget <= marker_len + 1 {
        return slice_safe_chars(section, budget).to_owned();
    }
    let cutoff = budget - marker_len - 1;
    let mut trimmed = slice_safe_chars(section, cutoff);
    if let Some(last_nl) = trimmed.rfind('\n')
        && last_nl > 0
    {
        trimmed = trimmed.get(..last_nl).unwrap_or(trimmed);
    }
    format!("{trimmed}\n{marker}")
}

fn fit_section_to_bytes(section: &str, budget_bytes: usize, marker: &str) -> String {
    if budget_bytes == 0 {
        return String::new();
    }
    if section.len() <= budget_bytes {
        return section.to_owned();
    }
    if budget_bytes <= marker.len() + 1 {
        return slice_utf8_bytes(section, budget_bytes).to_owned();
    }
    let cutoff = budget_bytes - marker.len() - 1;
    let mut trimmed = slice_utf8_bytes(section, cutoff);
    if let Some(last_nl) = trimmed.rfind('\n')
        && last_nl > 0
    {
        trimmed = trimmed.get(..last_nl).unwrap_or(trimmed);
    }
    let result = format!("{trimmed}\n{marker}");
    if result.len() <= budget_bytes {
        result
    } else {
        slice_utf8_bytes(&result, budget_bytes).to_owned()
    }
}

/// Builds a compact workspace startup snapshot capped to `max_bytes` UTF-8 bytes
/// (matching `[agy-fast startup snapshot]`). Returns `Err` if `cwd` is not a readable
/// directory, or `Ok(String::new())` if no snapshot sections could be collected.
pub async fn build_workspace_snapshot(cwd: &Path, max_bytes: usize) -> Result<String, String> {
    if !cwd.is_dir() {
        return Err(format!(
            "Workspace directory does not exist or is not a directory: {}",
            cwd.display()
        ));
    }
    let opts = SnapshotOptions {
        max_chars: Some(max_bytes),
        max_bytes: Some(max_bytes),
        ..SnapshotOptions::default()
    };
    Ok(build_workspace_snapshot_with_options(cwd, &opts)
        .await
        .unwrap_or_default())
}

/// Builds a workspace startup snapshot with full [`SnapshotOptions`], returning `None`
/// if `cwd` is not a directory or no sections were produced.
pub async fn build_workspace_snapshot_with_options(
    cwd: &Path,
    options: &SnapshotOptions,
) -> Option<String> {
    let max_chars = options.max_chars.unwrap_or(DEFAULT_MAX_CHARS);
    let max_bytes = options.max_bytes.unwrap_or(max_chars).min(max_chars);
    let git_timeout_ms = options.git_timeout_ms.unwrap_or(DEFAULT_GIT_TIMEOUT_MS);
    let scan_timeout_ms = options
        .scan_timeout_ms
        .unwrap_or(DEFAULT_SCAN_TIMEOUT_MS)
        .max(1);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(scan_timeout_ms);

    let RaceOutcome::Ok(meta) = race_with_deadline(tokio::fs::metadata(cwd), deadline).await else {
        return None;
    };
    if !meta.is_dir() {
        return None;
    }

    let RaceOutcome::Ok(workspace_canon) =
        race_with_deadline(tokio::fs::canonicalize(cwd), deadline).await
    else {
        return None;
    };

    let git_task = (!options.stable_prefix_only).then(|| {
        let cwd_owned = cwd.to_path_buf();
        let canon_owned = workspace_canon.clone();
        tokio::spawn(async move { get_git_summary(&cwd_owned, &canon_owned, git_timeout_ms).await })
    });
    let top_res = race_with_deadline(read_dir_infos(cwd), deadline).await;
    let is_home_root = is_home_or_system_root_check(cwd);

    let root_manifest_fut = async {
        let RaceOutcome::Ok(ref entries) = top_res else {
            return None;
        };
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        let known: HashSet<String> = entries
            .iter()
            .filter(|e| e.is_file && !e.is_symlink)
            .map(|e| e.name.clone())
            .collect();
        tokio::time::timeout_at(
            deadline,
            detect_manifests_in_dir(&workspace_canon, cwd, "", Some(&known), deadline),
        )
        .await
        .ok()
    };

    let mut root_ignore_rules: Vec<GitignoreRule> = Vec::new();
    if !is_home_root && let RaceOutcome::Ok(ref entries) = top_res {
        for (ignore_name, priority) in [(".gitignore", 0u8), (".antigravityignore", 3u8)] {
            if entries
                .iter()
                .any(|e| e.is_file && !e.is_symlink && e.name == ignore_name)
                && let Some(raw) = read_bounded_text_file(
                    &workspace_canon,
                    &cwd.join(ignore_name),
                    deadline,
                    SNAPSHOT_IGNORE_MAX_BYTES,
                )
                .await
            {
                root_ignore_rules.extend(parse_gitignore_rules(&raw, "", priority));
            }
        }
    }

    let cache = SubdirCache::new(cwd, workspace_canon.clone(), deadline);
    let root_manifest = root_manifest_fut.await;
    let (git_summary, (tree_summary, rules_summary), (project_summary, env_summary, ws_summary)) = tokio::join!(
        async {
            match git_task {
                Some(task) => task.await.ok().flatten(),
                None => None,
            }
        },
        get_two_level_tree(
            cwd,
            &top_res,
            is_home_root,
            &cache,
            deadline,
            &root_ignore_rules
        ),
        get_project_and_env_summary(
            cwd,
            &top_res,
            root_manifest,
            is_home_root,
            deadline,
            &cache,
            &root_ignore_rules,
        ),
    );

    let header = format!("[agy-fast startup snapshot] Workspace: {}", cwd.display());
    let static_sections: Vec<&str> = [
        project_summary.as_deref(),
        env_summary.as_deref(),
        ws_summary.as_deref(),
        rules_summary.as_deref(),
        tree_summary.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .collect();
    if static_sections.is_empty() && git_summary.as_deref().is_none_or(str::is_empty) {
        return None;
    }

    // Emit static, high-reuse sections FIRST and volatile Git state LAST to preserve LLM KV-cache
    // prefix stability across turns/compactions. Compute the static prefix strictly from `max_bytes`
    // alone (never inspecting `git_summary`) so `full.starts_with(&stable)` always holds.
    let suffix = "... [snapshot capped]";
    let static_cap_bytes = (max_bytes * 72 / 100)
        .max(header.len().saturating_add(128))
        .min(max_bytes);
    let static_cap_chars = static_cap_bytes.min(max_chars);

    let mut static_prefix = {
        let mut raw_parts = Vec::with_capacity(1 + static_sections.len());
        raw_parts.push(header.as_str());
        raw_parts.extend(static_sections.iter().copied());
        let raw_static = raw_parts.join("\n");
        if utf16_len(&raw_static) <= static_cap_chars && raw_static.len() <= static_cap_bytes {
            raw_static
        } else if static_cap_chars <= utf16_len(&header) + utf16_len(suffix) + 4
            || static_cap_bytes <= header.len() + suffix.len() + 4
        {
            let char_capped = fit_section_to_chars(&raw_static, static_cap_chars, suffix);
            if char_capped.len() <= static_cap_bytes {
                char_capped
            } else {
                fit_section_to_bytes(&char_capped, static_cap_bytes, suffix)
            }
        } else {
            let static_count = static_sections.len();
            let available = static_cap_bytes
                .saturating_sub(header.len())
                .saturating_sub(static_count);
            let mut project_part = String::new();
            let mut env_part = String::new();
            let mut ws_part = String::new();
            let mut rules_part = String::new();
            let mut tree_part = String::new();
            let mut budget_left = available;

            if let Some(ref env_s) = env_summary
                && env_s.len() <= budget_left
            {
                env_part.clone_from(env_s);
                budget_left -= env_s.len();
            }
            if let Some(ref proj_s) = project_summary
                && budget_left > 0
            {
                let cap = if tree_summary.is_some() {
                    proj_s.len().min((available * 35 / 100).max(80))
                } else {
                    budget_left
                };
                project_part =
                    fit_section_to_bytes(proj_s, budget_left.min(cap), "  ... [project capped]");
                budget_left = budget_left.saturating_sub(project_part.len());
            }
            if let Some(ref rules_s) = rules_summary
                && budget_left > 0
            {
                let reserve = if tree_summary.is_some() { 64 } else { 0 };
                if rules_s.len() + reserve <= budget_left {
                    rules_part.clone_from(rules_s);
                    budget_left -= rules_s.len();
                }
            }
            if let Some(ref ws_s) = ws_summary
                && budget_left > 0
            {
                let reserve = if tree_summary.is_some() { 64 } else { 0 };
                if ws_s.len() + reserve <= budget_left {
                    ws_part.clone_from(ws_s);
                    budget_left -= ws_s.len();
                }
            }
            if let Some(ref tree_s) = tree_summary
                && budget_left > 0
            {
                tree_part = fit_section_to_bytes(tree_s, budget_left, suffix);
            }
            let mut assembled = [
                header,
                project_part,
                env_part,
                ws_part,
                rules_part,
                tree_part,
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
            if utf16_len(&assembled) > static_cap_chars {
                assembled = fit_section_to_chars(&assembled, static_cap_chars, suffix);
            }
            if assembled.len() > static_cap_bytes {
                assembled = fit_section_to_bytes(&assembled, static_cap_bytes, suffix);
            }
            assembled
        }
    };

    if let Some(ref git_s) = git_summary
        && !git_s.is_empty()
    {
        let rem_bytes = max_bytes
            .saturating_sub(static_prefix.len())
            .saturating_sub(1);
        let rem_chars = max_chars
            .saturating_sub(utf16_len(&static_prefix))
            .saturating_sub(1);
        if rem_bytes >= 32 && rem_chars >= 32 {
            let mut git_part = fit_section_to_bytes(git_s, rem_bytes, "  ... [git capped]");
            if utf16_len(&git_part) > rem_chars {
                git_part = fit_section_to_chars(&git_part, rem_chars, "  ... [git capped]");
            }
            if !git_part.is_empty() {
                static_prefix.push('\n');
                static_prefix.push_str(&git_part);
            }
        }
    }

    Some(static_prefix)
}
