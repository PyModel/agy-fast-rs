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
const SNAPSHOT_CONFIG_MAX_BYTES: u64 = 64 * 1024;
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
        "src", "app", "apps", "lib", "packages", "crates", "cmd", "internal", "pkg", "services",
        "modules", "server", "backend", "web", "frontend", "client", "api", "tests", "test",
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
        "docs",
        "doc",
        "assets",
        "scripts",
        "test",
        "tests",
        "fixtures",
        "examples",
        "evals",
        "eval",
        "bench",
        "benches",
        "benchmarks",
        "target",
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
    let dir_owned = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&dir_owned)?.flatten() {
            if let Ok(ft) = entry.file_type() {
                out.push(DirEntryInfo {
                    name: entry.file_name().to_string_lossy().into_owned(),
                    is_dir: ft.is_dir(),
                    is_file: ft.is_file(),
                    is_symlink: ft.is_symlink(),
                });
            }
        }
        Ok(out)
    })
    .await
    .map_err(std::io::Error::other)?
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

pub(crate) fn fit_section_to_bytes(section: &str, budget_bytes: usize, marker: &str) -> String {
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
    build_session_snapshot(cwd, options, false)
        .await
        .map(|(text, _)| text)
}

pub(crate) async fn build_session_snapshot(
    cwd: &Path,
    options: &SnapshotOptions,
    stable_prefix_only: bool,
) -> Option<(String, usize)> {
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

    let git_task = (!stable_prefix_only).then(|| {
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
        for ignore_name in crate::utils::gitignore::IGNORE_FILENAMES {
            let priority = crate::utils::gitignore::ignore_priority_for_filename(ignore_name);
            if entries
                .iter()
                .any(|e| e.is_file && !e.is_symlink && e.name == ignore_name)
                && let Some(raw) = read_bounded_text_file(
                    &workspace_canon,
                    &cwd.join(ignore_name),
                    deadline,
                    crate::utils::gitignore::MAX_IGNORE_FILE_BYTES,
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
    let static_cap_bytes = (max_bytes.saturating_mul(72) / 100)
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
                    proj_s
                        .len()
                        .min((available.saturating_mul(35) / 100).max(80))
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

    let stable_len = static_prefix.len();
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

    Some((static_prefix, stable_len))
}

mod git;
use git::get_git_summary;
pub use git::{parse_porcelain_branch_header, to_workspace_relative_status_line};
mod layout;
use layout::{SubdirCache, get_two_level_tree, should_skip_snapshot_entry};
mod manifests;
use manifests::{detect_manifests_in_dir, get_project_and_env_summary};

mod workspace;
use workspace::{
    is_strictly_inside_dir, parse_pnpm_workspace_packages, parse_snapshot_jsonc,
    sanitize_workspace_pattern,
};
