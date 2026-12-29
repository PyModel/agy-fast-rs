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
const DEFAULT_GIT_TIMEOUT_MS: u64 = 250;
const GIT_STATUS_TRACKED_FALLBACK_MAX_MS: u64 = 125;
const SNAPSHOT_CONFIG_MAX_BYTES: u64 = 64 * 1024;
const SNAPSHOT_MANIFEST_MAX_BYTES: u64 = 256 * 1024;
const SNAPSHOT_GIT_META_MAX_BYTES: u64 = 8 * 1024;
const MAX_NESTED_RULE_ANCHOR_CHARS: usize = 120;
const MAX_NESTED_RULE_ITEMS: usize = 4;
const MAX_ENV_ANCHOR_CHARS: usize = 96;
const MAX_WORKSPACE_ANCHOR_BYTES: usize = 120;

const WORKSPACE_RULE_FILES: &[&str] = &["AGENTS.md", "GEMINI.md", "CLAUDE.md"];
const WORKSPACE_RULE_DIRS: &[&str] = &[".agent/rules", ".agents/rules", ".gemini/rules"];
const SCRIPT_PRIORITY: &[&str] = &[
    "test",
    "lint",
    "typecheck",
    "build",
    "check",
    "validate",
    "verify",
    "dev",
    "start",
    "run",
    "format",
    "fmt",
    "e2e",
    "ci",
];
/// Share of the byte budget for the stable sections. The rest is for the Git state.
const STABLE_PERCENT: usize = 72;
/// Share of the stable sections for the manifests and their scripts.
const PROJECT_PERCENT: usize = 30;
/// What the other stable sections leave for the layout.
const LAYOUT_RESERVE_BYTES: usize = 160;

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
static WORD_NODE_TEST_EXPLICIT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\bnode\b[^&|;\n]*--test\b").ok());
static WORD_SCRIPTS_TEST_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\bscripts[\\/]test\b").ok());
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

impl SnapshotOptions {
    /// The byte limit that also meets the UTF-16 limit: UTF-8 never takes fewer bytes than UTF-16
    /// takes units.
    fn byte_budget(&self) -> usize {
        let max_chars = self.max_chars.unwrap_or(DEFAULT_MAX_CHARS);
        self.max_bytes.unwrap_or(max_chars).min(max_chars)
    }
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
        "[agy-fast rule-limit] {rel_path} is {size_kb:.1}KB (>{limit_bytes}B cap on Antigravity Desktop / CLI; tail ~{trunc_kb:.1}KB silently truncated{extra} — read tail via read_file if needed & advise splitting)."
    ))
}

/// The stable sections of a startup snapshot and the Git state that follows them.
pub(crate) struct SessionSnapshot {
    /// Derived from the workspace files and the byte budget alone, so that the prompt prefix does
    /// not change with the Git state.
    pub(crate) stable: String,
    pub(crate) git: Option<GitSummary>,
    /// A section did not fit, so the snapshot leaves it out.
    pub(crate) is_cut: bool,
}

fn join_with_count(names: &[String], max_names: usize) -> String {
    let shown = names.get(..max_names).unwrap_or(names);
    let hidden = names.len() - shown.len();
    if hidden > 0 {
        format!("{}, +{hidden}", shown.join(", "))
    } else {
        shown.join(", ")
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
    let max_bytes = options.byte_budget();
    let snapshot = build_session_snapshot(cwd, options, false).await?;
    let mut text = snapshot.stable;
    if let Some(git) = snapshot.git.as_ref()
        && let Some(git) = git.fit(max_bytes.saturating_sub(text.len() + 1))
    {
        text.push('\n');
        text.push_str(&git);
    }
    Some(text)
}

#[optimize(speed)]
pub(crate) async fn build_session_snapshot(
    cwd: &Path,
    options: &SnapshotOptions,
    stable_prefix_only: bool,
) -> Option<SessionSnapshot> {
    let max_bytes = options.byte_budget();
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
    let (git, (layout, rules_summary), (project_hints, env_summary, ws_summary)) = tokio::join!(
        async {
            match git_task {
                Some(task) => task.await.ok().flatten(),
                None => None,
            }
        },
        read_layout(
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

    let (stable, is_cut) = assemble_stable(
        &format!("[agy-fast startup snapshot] Workspace: {}", cwd.display()),
        &StableSections {
            project: &project_hints,
            env: env_summary.as_deref(),
            workspaces: ws_summary.as_deref(),
            rules: rules_summary.as_deref(),
            layout: &layout,
        },
        max_bytes,
    );
    (git.is_some() || stable.contains('\n') || is_cut).then_some(SessionSnapshot {
        stable,
        git,
        is_cut,
    })
}

struct StableSections<'a> {
    project: &'a [ManifestHint],
    env: Option<&'a str>,
    workspaces: Option<&'a str>,
    rules: Option<&'a str>,
    layout: &'a Layout,
}

/// Joins the stable sections within their share of `max_bytes`. The second value reports that a
/// section did not fit.
fn assemble_stable(
    header: &str,
    sections: &StableSections<'_>,
    max_bytes: usize,
) -> (String, bool) {
    let budget = (max_bytes.saturating_mul(STABLE_PERCENT) / 100)
        .max(header.len().saturating_add(128))
        .min(max_bytes);
    let header = slice_utf8_bytes(header, budget);
    let mut left = budget - header.len();
    let mut is_cut = false;
    let mut take = |section: Option<String>, reserve: usize, wanted: bool| {
        let fits = section.filter(|text| text.len() + 1 + reserve <= left);
        match &fits {
            Some(text) => left -= text.len() + 1,
            None => is_cut |= wanted,
        }
        fits
    };

    let env = take(
        sections.env.map(ToOwned::to_owned),
        0,
        sections.env.is_some(),
    );
    let project_budget = budget.saturating_mul(PROJECT_PERCENT) / 100;
    let project = take(
        fit_project(sections.project, project_budget.max(80)),
        LAYOUT_RESERVE_BYTES.min(budget / 4),
        !sections.project.is_empty(),
    );
    let rules = take(
        sections.rules.map(ToOwned::to_owned),
        LAYOUT_RESERVE_BYTES,
        sections.rules.is_some(),
    );
    let workspaces = take(
        sections.workspaces.map(ToOwned::to_owned),
        LAYOUT_RESERVE_BYTES,
        sections.workspaces.is_some(),
    );
    let layout_budget = left.saturating_sub(1);
    let layout = sections.layout.fit(layout_budget);
    is_cut |= layout.is_none() && !sections.layout.is_empty();
    let remaining_after_layout = layout
        .as_ref()
        .map_or(left, |text| left.saturating_sub(text.len() + 1));
    let header_line = if layout.is_some()
        && !sections.layout.scan_timed_out()
        && remaining_after_layout >= " | fresh; skip ls".len()
    {
        format!("{header} | fresh; skip ls")
    } else {
        header.to_owned()
    };

    let stable = std::iter::once(header_line)
        .chain(
            [project, env, workspaces, rules, layout]
                .into_iter()
                .flatten(),
        )
        .collect::<Vec<_>>()
        .join("\n");
    (stable, is_cut)
}

mod env_detect;
mod git;
pub(crate) use git::GitSummary;
use git::get_git_summary;
pub use git::{parse_porcelain_branch_header, to_workspace_relative_status_line};
mod layout;
use layout::{Layout, SubdirCache, read_layout, should_skip_snapshot_entry};
mod manifests;
use manifests::{ManifestHint, detect_manifests_in_dir, fit_project, get_project_and_env_summary};

mod workspace;
use workspace::{
    is_strictly_inside_dir, parse_pnpm_workspace_packages, parse_snapshot_jsonc,
    sanitize_workspace_pattern,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assemble_stable_emits_skip_ls_only_when_layout_is_present_and_complete() {
        let header = "[agy-fast startup snapshot] Workspace: /repo";
        let complete_layout = Layout::from_test_parts(vec!["Cargo.toml".to_owned()], false);
        let (complete_out, _) = assemble_stable(
            header,
            &StableSections {
                project: &[],
                env: None,
                workspaces: None,
                rules: None,
                layout: &complete_layout,
            },
            512,
        );
        assert!(complete_out.contains("Workspace: /repo | fresh; skip ls\nLayout: Cargo.toml"));

        let timed_out_unknown = Layout::from_test_parts(Vec::new(), true);
        let (unknown_out, _) = assemble_stable(
            header,
            &StableSections {
                project: &[],
                env: None,
                workspaces: None,
                rules: None,
                layout: &timed_out_unknown,
            },
            512,
        );
        assert!(unknown_out.contains("Layout: unknown (scan timed out)"));
        assert!(!unknown_out.contains("skip ls"));

        let timed_out_partial = Layout::from_test_parts(vec!["Cargo.toml".to_owned()], true);
        let (partial_out, _) = assemble_stable(
            header,
            &StableSections {
                project: &[],
                env: None,
                workspaces: None,
                rules: None,
                layout: &timed_out_partial,
            },
            512,
        );
        assert!(partial_out.contains("Layout: Cargo.toml (scan timed out)"));
        assert!(!partial_out.contains("skip ls"));

        let empty_layout = Layout::default();
        let (empty_out, _) = assemble_stable(
            header,
            &StableSections {
                project: &[],
                env: None,
                workspaces: None,
                rules: None,
                layout: &empty_layout,
            },
            512,
        );
        assert!(!empty_out.contains("skip ls"));
    }
}
