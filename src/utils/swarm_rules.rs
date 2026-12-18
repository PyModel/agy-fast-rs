//! Port of `src/utils/swarm-rules.ts` — opt-in workspace `GEMINI.md` worker-CLI rule
//! injection, `.git/info/exclude` management, and tracked-rule cleanup.

use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use jiff::Timestamp;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::Builder as TempFileBuilder;

use crate::utils::exec_utils::{ExecOptions, exec_binary_async, with_non_interactive_git_env};
use crate::utils::fs_utils::{
    HARDENED_GIT_CONFIG_ARGS, create_strict_dir_0700, detect_utf16_bom, home_dir,
    is_owned_by_current_user, read_regular_file_nofollow_bounded, relative_path, resolve_path,
    to_posix_path, verify_real_dir_owned,
};
use crate::utils::session_workspace::{
    canonicalize_dir_sync, detect_plugin_install_dir, is_home_or_system_root, is_same_or_subdir,
};

pub const SWARM_RULES_START_MARKER: &str = "<!-- agy-fast:swarm-cli:start -->";
pub const SWARM_RULES_END_MARKER: &str = "<!-- agy-fast:swarm-cli:end -->";
pub const SWARM_RULES_EXCLUDE_START: &str = "# agy-fast:swarm-cli:start";
pub const SWARM_RULES_EXCLUDE_END: &str = "# agy-fast:swarm-cli:end";
pub const SWARM_RULES_STATE_FILENAME: &str = "swarm-rules-state.json";
pub const SWARM_RULES_MAX_TRACKED: usize = 200;
pub const ANTIGRAVITY_RULE_CAP_BYTES: u64 = 24_000;

const SWARM_RULES_CONFIG_MAX_BYTES: u64 = 64 * 1024;
const SWARM_RULES_STATE_MAX_BYTES: u64 = 256 * 1024;
const SWARM_RULES_TARGET_MAX_BYTES: u64 = 256 * 1024;
const SWARM_RULES_GIT_META_MAX_BYTES: u64 = 8 * 1024;
const GIT_CHECK_TIMEOUT_MS: u64 = 350;

static GITDIR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?im)^gitdir:\s*(.+)$").ok());

/// One persisted record of an injected/updated workspace `GEMINI.md` rule block.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SwarmRulesTrackedEntry {
    pub workspace_dir: String,
    pub file_path: String,
    pub created_file: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_entry: Option<String>,
    pub updated_at: String,
}

/// On-disk JSON state file (`swarm-rules-state.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SwarmRulesStateFile {
    pub version: u32,
    pub entries: Vec<SwarmRulesTrackedEntry>,
}

/// Outcome status of [`sync_workspace_swarm_rules`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SwarmRulesSyncStatus {
    Disabled,
    SkippedUnsafe,
    SkippedSymlink,
    SkippedBinary,
    SkippedTracked,
    SkippedSizeCap,
    Unchanged,
    Created,
    Updated,
    Error,
}

/// Result of [`sync_workspace_swarm_rules`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmRulesSyncResult {
    pub status: SwarmRulesSyncStatus,
    pub file_path: Option<PathBuf>,
    pub exclude_updated: bool,
}

/// Options for [`sync_workspace_swarm_rules`].
#[derive(Debug, Clone)]
pub struct SwarmRulesSyncOptions {
    pub workspace_dir: PathBuf,
    pub plugin_dir: PathBuf,
    pub env: Option<HashMap<String, String>>,
    pub force_enable: bool,
}

/// Result of [`cleanup_tracked_swarm_rules`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SwarmRulesCleanupResult {
    pub cleaned_files: usize,
    pub deleted_files: usize,
    pub cleaned_excludes: usize,
    pub remaining_entries: usize,
}

/// Result of [`upsert_marked_block`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertMarkedResult {
    pub content: String,
    pub changed: bool,
}

/// Result of [`strip_marked_block`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripMarkedResult {
    pub content: String,
    pub removed: bool,
    pub is_empty: bool,
}

/// Result of [`ensure_git_info_exclude_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcludeEntryResult {
    pub exclude_path: PathBuf,
    pub entry: String,
    pub added: bool,
}

fn env_get(env: Option<&HashMap<String, String>>, key: &str) -> Option<String> {
    if let Some(map) = env {
        if let Some(v) = map.get(key) {
            return Some(v.clone());
        }
        if cfg!(windows) {
            return map
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v.clone());
        }
        return None;
    }
    std::env::var(key).ok()
}

fn has_unsafe_control_chars(p: &str) -> bool {
    p.contains(['\n', '\r', '\0'])
}

fn get_private_home_dir(env: Option<&HashMap<String, String>>) -> Option<String> {
    if cfg!(windows) {
        if let Some(up) = env_get(env, "USERPROFILE").filter(|s| !s.trim().is_empty()) {
            return Some(up.trim().to_owned());
        }
        if let (Some(drive), Some(hp)) = (env_get(env, "HOMEDRIVE"), env_get(env, "HOMEPATH")) {
            let combined = format!("{drive}{hp}");
            if !combined.trim().is_empty() {
                return Some(combined.trim().to_owned());
            }
        }
        if let Some(h) = env_get(env, "HOME").filter(|s| !s.trim().is_empty()) {
            return Some(h.trim().to_owned());
        }
    } else if let Some(h) = env_get(env, "HOME")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env_get(env, "USERPROFILE").filter(|s| !s.trim().is_empty()))
    {
        return Some(h.trim().to_owned());
    }
    home_dir()
        .map(|p| p.to_string_lossy().trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn resolve_gemini_base_dir(env: Option<&HashMap<String, String>>) -> Option<PathBuf> {
    if let Some(gh) = env_get(env, "GEMINI_HOME") {
        let t = gh.trim();
        if !t.is_empty() {
            if has_unsafe_control_chars(t) {
                return None;
            }
            return Some(resolve_path(t, None));
        }
    }
    let home = get_private_home_dir(env)?;
    if has_unsafe_control_chars(&home) {
        return None;
    }
    Some(resolve_path(&home, None).join(".gemini"))
}

struct ResolvedCachePaths {
    cache_dir: PathBuf,
    strict_dirs: Vec<PathBuf>,
}

fn resolve_cache_paths(env: Option<&HashMap<String, String>>) -> Option<ResolvedCachePaths> {
    if let Some(custom) = env_get(env, "AGY_FAST_CACHE_DIR") {
        let t = custom.trim();
        if !t.is_empty() {
            if has_unsafe_control_chars(t) {
                return None;
            }
            let cache_dir = resolve_path(t, None);
            return Some(ResolvedCachePaths {
                strict_dirs: vec![cache_dir.clone()],
                cache_dir,
            });
        }
    }
    if let Some(gh) = env_get(env, "GEMINI_HOME") {
        let t = gh.trim();
        if !t.is_empty() {
            if has_unsafe_control_chars(t) {
                return None;
            }
            let base = resolve_path(t, None);
            let cache_parent = base.join("cache");
            let cache_dir = cache_parent.join("agy-fast");
            return Some(ResolvedCachePaths {
                strict_dirs: vec![base, cache_parent, cache_dir.clone()],
                cache_dir,
            });
        }
    }
    let home = get_private_home_dir(env)?;
    if has_unsafe_control_chars(&home) {
        return None;
    }
    let base = resolve_path(&home, None).join(".gemini");
    let cache_parent = base.join("cache");
    let cache_dir = cache_parent.join("agy-fast");
    Some(ResolvedCachePaths {
        strict_dirs: vec![base, cache_parent, cache_dir.clone()],
        cache_dir,
    })
}

/// Resolves the `agy-fast` cache directory where `swarm-rules-state.json` is stored.
#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn resolve_swarm_rules_cache_dir(env: Option<&HashMap<String, String>>) -> Option<PathBuf> {
    resolve_cache_paths(env).map(|r| r.cache_dir)
}

/// Parses a boolean or string (`1`/`on`/`true`/`yes`, `0`/`off`/`false`/`no`) config value.
#[must_use]
pub fn parse_swarm_rules_config_value(val: &Value) -> Option<bool> {
    match val {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "on" | "true" | "yes" => Some(true),
            "0" | "off" | "false" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn is_real_dir(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
}

fn is_real_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
}

fn is_invalid_optional_entry(path: &Path, expect_dir: bool) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            meta.file_type().is_symlink()
                || (expect_dir && !meta.is_dir())
                || (!expect_dir && !meta.is_file())
        }
        Err(err) => err.kind() != ErrorKind::NotFound,
    }
}

fn is_valid_git_head(dir: &Path) -> bool {
    let head_path = dir.join("HEAD");
    let Ok(bytes) =
        read_regular_file_nofollow_bounded(&head_path, SWARM_RULES_GIT_META_MAX_BYTES, false)
    else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return false;
    };
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains(['\n', '\r', '\0']) {
        return false;
    }
    if let Some(target) = trimmed.strip_prefix("ref:") {
        let ref_name = target.trim();
        return ref_name.starts_with("refs/")
            && ref_name.len() > "refs/".len()
            && !ref_name.contains("..")
            && !ref_name
                .chars()
                .any(|c| c.is_control() || c.is_whitespace());
    }
    (trimmed.len() == 40 || trimmed.len() == 64) && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

fn read_safe_swarm_rules_flag(env: Option<&HashMap<String, String>>) -> Option<bool> {
    let resolved = resolve_cache_paths(env)?;
    for dir in &resolved.strict_dirs {
        if !verify_real_dir_owned(dir) {
            return None;
        }
    }
    if !verify_real_dir_owned(&resolved.cache_dir) {
        return None;
    }
    let real_cache = std::fs::canonicalize(&resolved.cache_dir).ok()?;
    if !verify_real_dir_owned(&real_cache) {
        return None;
    }
    let config_path = real_cache.join("config.json");
    let buf = read_regular_file_nofollow_bounded(&config_path, SWARM_RULES_CONFIG_MAX_BYTES, true)
        .ok()?;
    let parsed: Value = serde_json::from_slice(&buf).ok()?;
    let obj = parsed.as_object()?;
    parse_swarm_rules_config_value(obj.get("swarmRules")?)
}

/// Returns `true` if `AGY_FAST_SWARM_RULES` or the verified cache `config.json` enables
/// workspace swarm-rules injection.
#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn is_swarm_rules_enabled(env: Option<&HashMap<String, String>>) -> bool {
    if let Some(raw) = env_get(env, "AGY_FAST_SWARM_RULES") {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "on" | "true" | "yes" => return true,
            "0" | "off" | "false" | "no" => return false,
            _ => {}
        }
    }
    read_safe_swarm_rules_flag(env) == Some(true)
}

fn is_executable_bin_on_path(bin_name: &str, env: Option<&HashMap<String, String>>) -> bool {
    let raw_path = env_get(env, "PATH").unwrap_or_default();
    if raw_path.is_empty() {
        return false;
    }
    let sep = if cfg!(windows) { ';' } else { ':' };
    let candidates: Vec<String> = if cfg!(windows) {
        vec![
            format!("{bin_name}.cmd"),
            format!("{bin_name}.exe"),
            format!("{bin_name}.ps1"),
            bin_name.to_owned(),
        ]
    } else {
        vec![bin_name.to_owned()]
    };
    for raw_dir in raw_path.split(sep) {
        let dir = raw_dir.trim();
        let dir = dir
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(dir);
        if dir.is_empty() {
            continue;
        }
        for file in &candidates {
            let full = Path::new(dir).join(file);
            if let Ok(meta) = std::fs::metadata(&full)
                && meta.is_file()
            {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if (meta.permissions().mode() & 0o111) == 0 {
                        continue;
                    }
                }
                return true;
            }
        }
    }
    false
}

/// Returns the CLI invocation string embedded in the injected `GEMINI.md` block.
#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn resolve_swarm_cli_command(
    plugin_dir: &Path,
    env: Option<&HashMap<String, String>>,
) -> String {
    if is_executable_bin_on_path("agy-fast-mcp", env) {
        return "agy-fast-mcp --cli".to_owned();
    }
    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let plugin_bin = resolve_path(&plugin_dir.to_string_lossy(), None)
        .join("bin")
        .join(bin_name);
    let entry = if is_real_file(&plugin_bin) {
        plugin_bin
    } else {
        std::env::current_exe()
            .ok()
            .filter(|exe| {
                exe.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(bin_name))
                    && is_real_file(exe)
            })
            .unwrap_or(plugin_bin)
    };
    let posix = to_posix_path(&entry);
    let escaped = if cfg!(windows) {
        posix.replace('"', "\\\"")
    } else {
        let mut s = String::with_capacity(posix.len());
        for ch in posix.chars() {
            if matches!(ch, '"' | '\\' | '$' | '`') {
                s.push('\\');
            }
            s.push(ch);
        }
        s
    };
    format!("\"{escaped}\" --cli")
}

/// Renders the marked markdown block for `GEMINI.md`.
#[must_use]
pub fn render_workspace_swarm_rules_block(cli_cmd: &str) -> String {
    [
        SWARM_RULES_START_MARKER.to_owned(),
        "## agy-fast Worker CLI (only when `mcp_agy-fast_fast_*` tools are absent)".to_owned(),
        "If `mcp_agy-fast_fast_*` MCP tools are NOT mounted (e.g., Swarm workers / subagents), batch multi-op calls via `run_command` instead of serial `rg`/`find`/multi-`edit_file` turns (keep parallel `read_file` for `<=3` known-small files or known line ranges):".to_owned(),
        format!("- `{cli_cmd} search --path <dir> --text \"foo\" --git \"status --short\"` (per-query modifiers precede each query)"),
        format!("- `{cli_cmd} outline --skeleton a.ts b.ts` (before reading `>800`-line or `>=3` unknown files)"),
        format!("- `{cli_cmd} slice a.ts:1-60 b.ts::Sym` | `{cli_cmd} edit --best-effort --stdin` (omit `startLine`/`endLine` on unique blocks) | `{cli_cmd} check --compact \"c1\" \"c2\"`"),
        format!("If `mcp_agy-fast_fast_*` IS mounted, follow plugin rules instead (`{cli_cmd} --help` for full flags)."),
        SWARM_RULES_END_MARKER.to_owned(),
    ]
    .join("\n")
}

fn detect_eol(text: Option<&str>) -> &'static str {
    if text.is_some_and(|t| t.contains("\r\n")) {
        "\r\n"
    } else {
        "\n"
    }
}

fn find_marked_span(text: &str, start_marker: &str, end_marker: &str) -> Option<(usize, usize)> {
    let start = text.find(start_marker)?;
    let search_from = start + start_marker.len();
    let rel_end = text.get(search_from..)?.find(end_marker)?;
    Some((start, search_from + rel_end + end_marker.len()))
}

fn normalize_block_eol(block: &str, eol: &str) -> String {
    let lf = block.replace("\r\n", "\n");
    if eol == "\n" {
        lf
    } else {
        lf.replace('\n', "\r\n")
    }
}

/// Inserts or replaces a marker-delimited block while preserving the file's EOL style.
#[must_use]
pub fn upsert_marked_block(
    existing: Option<&str>,
    block: &str,
    start_marker: &str,
    end_marker: &str,
) -> UpsertMarkedResult {
    let eol = detect_eol(existing);
    let normalized = normalize_block_eol(block, eol);

    let Some(existing_str) = existing.filter(|s| !s.is_empty()) else {
        let content = format!("{normalized}{eol}");
        let changed = existing != Some(content.as_str());
        return UpsertMarkedResult { content, changed };
    };

    if let Some((start, end)) = find_marked_span(existing_str, start_marker, end_marker) {
        let before = existing_str.get(..start).unwrap_or("");
        let after = existing_str.get(end..).unwrap_or("");
        let next = format!("{before}{normalized}{after}");
        let changed = next != existing_str;
        return UpsertMarkedResult {
            content: next,
            changed,
        };
    }

    if existing_str.trim().is_empty() {
        let content = format!("{normalized}{eol}");
        let changed = content != existing_str;
        return UpsertMarkedResult { content, changed };
    }

    let double_eol = format!("{eol}{eol}");
    let sep = if existing_str.ends_with(&double_eol) {
        ""
    } else if existing_str.ends_with(eol) {
        eol
    } else {
        double_eol.as_str()
    };
    let content = format!("{existing_str}{sep}{normalized}{eol}");
    let changed = content != existing_str;
    UpsertMarkedResult { content, changed }
}

fn trim_trailing_newlines(s: &str) -> &str {
    s.trim_end_matches(['\r', '\n'])
}

fn trim_leading_newlines(s: &str) -> &str {
    s.trim_start_matches(['\r', '\n'])
}

/// Removes a marker-delimited block and collapses adjacent blank lines.
#[must_use]
pub fn strip_marked_block(
    existing: &str,
    start_marker: &str,
    end_marker: &str,
) -> StripMarkedResult {
    let Some((start, end)) = find_marked_span(existing, start_marker, end_marker) else {
        return StripMarkedResult {
            content: existing.to_owned(),
            removed: false,
            is_empty: existing.trim().is_empty(),
        };
    };
    let eol = detect_eol(Some(existing));
    let before = trim_trailing_newlines(existing.get(..start).unwrap_or(""));
    let after = trim_leading_newlines(existing.get(end..).unwrap_or(""));
    let content = if !before.is_empty() && !after.is_empty() {
        let mut s = format!("{before}{eol}{eol}{after}");
        if !s.ends_with(eol) {
            s.push_str(eol);
        }
        s
    } else if !before.is_empty() {
        format!("{before}{eol}")
    } else if !after.is_empty() {
        let mut s = after.to_owned();
        if !s.ends_with(eol) {
            s.push_str(eol);
        }
        s
    } else {
        String::new()
    };
    let is_empty = content.trim().is_empty();
    StripMarkedResult {
        content,
        removed: true,
        is_empty,
    }
}

struct GitRepoInfo {
    repo_root: PathBuf,
    git_common_dir: PathBuf,
}

fn resolve_git_repo_info_sync(workspace_dir: &Path) -> Option<GitRepoInfo> {
    let mut current = resolve_path(&workspace_dir.to_string_lossy(), None);
    for _ in 0..32 {
        let dot_git = current.join(".git");
        match std::fs::symlink_metadata(&dot_git) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return None;
                }
                let gd = if meta.is_dir() {
                    dot_git
                } else if meta.is_file() {
                    let bytes = read_regular_file_nofollow_bounded(
                        &dot_git,
                        SWARM_RULES_GIT_META_MAX_BYTES,
                        false,
                    )
                    .ok()?;
                    let raw = std::str::from_utf8(&bytes).ok()?;
                    let caps = GITDIR_RE.as_ref().and_then(|r| r.captures(raw.trim()))?;
                    let target = caps.get(1)?.as_str().trim();
                    if target.is_empty() || has_unsafe_control_chars(target) {
                        return None;
                    }
                    resolve_path(target, Some(&current))
                } else {
                    return None;
                };
                if !is_real_dir(&gd) || !is_valid_git_head(&gd) {
                    return None;
                }
                let mut common = gd.clone();
                let commondir_path = gd.join("commondir");
                match std::fs::symlink_metadata(&commondir_path) {
                    Ok(cm) => {
                        if cm.file_type().is_symlink() || !cm.is_file() {
                            return None;
                        }
                        let bytes = read_regular_file_nofollow_bounded(
                            &commondir_path,
                            SWARM_RULES_GIT_META_MAX_BYTES,
                            false,
                        )
                        .ok()?;
                        let common_raw = std::str::from_utf8(&bytes).ok()?;
                        let t = common_raw.trim();
                        if has_unsafe_control_chars(t) {
                            return None;
                        }
                        if !t.is_empty() {
                            common = resolve_path(t, Some(&gd));
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
                if common != gd && (!is_real_dir(&common) || !is_valid_git_head(&common)) {
                    return None;
                }
                let info_dir = common.join("info");
                if is_invalid_optional_entry(&info_dir, true) {
                    return None;
                }
                if is_real_dir(&info_dir)
                    && is_invalid_optional_entry(&info_dir.join("exclude"), false)
                {
                    return None;
                }
                return Some(GitRepoInfo {
                    repo_root: current,
                    git_common_dir: common,
                });
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent.to_path_buf();
    }
    None
}

async fn resolve_git_repo_info(workspace_dir: &Path) -> Option<GitRepoInfo> {
    let ws = workspace_dir.to_path_buf();
    tokio::task::spawn_blocking(move || resolve_git_repo_info_sync(&ws))
        .await
        .ok()
        .flatten()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrackedState {
    Tracked,
    Untracked,
    Unknown,
}

async fn is_git_tracked_file(repo_root: &Path, rel_posix: &str) -> TrackedState {
    let opts = ExecOptions {
        cwd: Some(repo_root.to_path_buf()),
        timeout_ms: Some(GIT_CHECK_TIMEOUT_MS),
        max_output_bytes: Some(4096),
        env: Some(with_non_interactive_git_env(None)),
        cancel: None,
    };
    let mut args: Vec<String> = HARDENED_GIT_CONFIG_ARGS
        .iter()
        .map(|&s| s.to_owned())
        .collect();
    args.extend([
        "-C".to_owned(),
        repo_root.to_string_lossy().into_owned(),
        "ls-files".to_owned(),
        "--error-unmatch".to_owned(),
        "--".to_owned(),
        rel_posix.to_owned(),
    ]);
    let res = exec_binary_async("git", &args, &opts).await;
    if res.error.is_none() && !res.timed_out {
        if res.exit_code == Some(0) {
            return TrackedState::Tracked;
        }
        if res.exit_code == Some(1) {
            return TrackedState::Untracked;
        }
    }
    TrackedState::Unknown
}

fn write_file_atomically_sync(file_path: &Path, content: &str) -> std::io::Result<()> {
    let dir = file_path.parent().unwrap_or_else(|| Path::new("."));
    let base = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let mut tmp = TempFileBuilder::new()
        .prefix(&format!(".{base}."))
        .suffix(".tmp")
        .tempfile_in(dir)?;
    tmp.write_all(content.as_bytes())?;
    tmp.persist(file_path).map(|_| ()).map_err(|e| e.error)
}

fn ensure_git_info_exclude_entry_sync(
    git_common_dir: &Path,
    rel_posix_path: &str,
) -> Option<ExcludeEntryResult> {
    if has_unsafe_control_chars(rel_posix_path) {
        return None;
    }
    if !is_real_dir(git_common_dir) {
        return None;
    }
    let entry = format!("/{}", rel_posix_path.trim_start_matches('/'));
    let info_dir = git_common_dir.join("info");
    let exclude_path = info_dir.join("exclude");

    match std::fs::symlink_metadata(&info_dir) {
        Ok(info_meta) => {
            if info_meta.file_type().is_symlink() || !info_meta.is_dir() {
                return None;
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            match std::fs::create_dir(&info_dir) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(_) => return None,
            }
            if !is_real_dir(&info_dir) {
                return None;
            }
        }
        Err(_) => return None,
    }

    let existing = match std::fs::symlink_metadata(&exclude_path) {
        Ok(ex_meta) => {
            if ex_meta.file_type().is_symlink() || !ex_meta.is_file() {
                return None;
            }
            let bytes = read_regular_file_nofollow_bounded(
                &exclude_path,
                SWARM_RULES_TARGET_MAX_BYTES,
                false,
            )
            .ok()?;
            Some(String::from_utf8(bytes).ok()?)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(_) => return None,
    };

    if let Some(ref text) = existing {
        let lines: HashSet<&str> = text.lines().map(str::trim).collect();
        if lines.contains(entry.as_str()) {
            return Some(ExcludeEntryResult {
                exclude_path,
                entry,
                added: false,
            });
        }
    }

    let mut managed: Vec<String> = Vec::new();
    if let Some(ref text) = existing
        && let Some((start, end)) =
            find_marked_span(text, SWARM_RULES_EXCLUDE_START, SWARM_RULES_EXCLUDE_END)
    {
        let body = text
            .get(start + SWARM_RULES_EXCLUDE_START.len()..end - SWARM_RULES_EXCLUDE_END.len())
            .unwrap_or("");
        managed = body
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    if !managed.contains(&entry) {
        managed.push(entry.clone());
    }
    let mut block_lines = Vec::with_capacity(managed.len() + 2);
    block_lines.push(SWARM_RULES_EXCLUDE_START.to_owned());
    block_lines.extend(managed);
    block_lines.push(SWARM_RULES_EXCLUDE_END.to_owned());
    let block = block_lines.join("\n");

    let upserted = upsert_marked_block(
        existing.as_deref(),
        &block,
        SWARM_RULES_EXCLUDE_START,
        SWARM_RULES_EXCLUDE_END,
    );
    if upserted.changed {
        if !is_real_dir(&info_dir) || is_invalid_optional_entry(&exclude_path, false) {
            return None;
        }
        write_file_atomically_sync(&exclude_path, &upserted.content).ok()?;
    }
    Some(ExcludeEntryResult {
        exclude_path,
        entry,
        added: true,
    })
}

/// Ensures `rel_posix_path` is listed inside `<git_common_dir>/info/exclude`.
pub async fn ensure_git_info_exclude_entry(
    git_common_dir: &Path,
    rel_posix_path: &str,
) -> Option<ExcludeEntryResult> {
    let common = git_common_dir.to_path_buf();
    let rel = rel_posix_path.to_owned();
    tokio::task::spawn_blocking(move || ensure_git_info_exclude_entry_sync(&common, &rel))
        .await
        .ok()
        .flatten()
}

fn remove_git_info_exclude_entry_sync(exclude_path: &Path, entry: &str) -> bool {
    if !exclude_path.parent().is_some_and(is_real_dir) || !is_real_file(exclude_path) {
        return false;
    }
    let Ok(bytes) =
        read_regular_file_nofollow_bounded(exclude_path, SWARM_RULES_TARGET_MAX_BYTES, false)
    else {
        return false;
    };
    let Ok(existing) = String::from_utf8(bytes) else {
        return false;
    };
    let Some((start, end)) = find_marked_span(
        &existing,
        SWARM_RULES_EXCLUDE_START,
        SWARM_RULES_EXCLUDE_END,
    ) else {
        return false;
    };
    let body = existing
        .get(start + SWARM_RULES_EXCLUDE_START.len()..end - SWARM_RULES_EXCLUDE_END.len())
        .unwrap_or("");
    let remaining: Vec<String> = body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && *l != entry)
        .map(ToOwned::to_owned)
        .collect();
    if remaining.is_empty() {
        let stripped = strip_marked_block(
            &existing,
            SWARM_RULES_EXCLUDE_START,
            SWARM_RULES_EXCLUDE_END,
        );
        if stripped.removed
            && exclude_path.parent().is_some_and(is_real_dir)
            && is_real_file(exclude_path)
        {
            return write_file_atomically_sync(exclude_path, &stripped.content).is_ok();
        }
        return false;
    }
    let mut block_lines = Vec::with_capacity(remaining.len() + 2);
    block_lines.push(SWARM_RULES_EXCLUDE_START.to_owned());
    block_lines.extend(remaining);
    block_lines.push(SWARM_RULES_EXCLUDE_END.to_owned());
    let upserted = upsert_marked_block(
        Some(&existing),
        &block_lines.join("\n"),
        SWARM_RULES_EXCLUDE_START,
        SWARM_RULES_EXCLUDE_END,
    );
    if upserted.changed
        && exclude_path.parent().is_some_and(is_real_dir)
        && is_real_file(exclude_path)
    {
        return write_file_atomically_sync(exclude_path, &upserted.content).is_ok();
    }
    false
}

/// Removes a managed entry from a `.git/info/exclude` file (and removes the block if empty).
pub async fn remove_git_info_exclude_entry(exclude_path: &Path, entry: &str) -> bool {
    let ep = exclude_path.to_path_buf();
    let ent = entry.to_owned();
    tokio::task::spawn_blocking(move || remove_git_info_exclude_entry_sync(&ep, &ent))
        .await
        .unwrap_or(false)
}

async fn is_safe_swarm_rules_workspace(
    workspace_dir: &Path,
    plugin_dir: &Path,
    env: Option<&HashMap<String, String>>,
) -> bool {
    let ws_str = workspace_dir.to_string_lossy();
    if ws_str.is_empty() || has_unsafe_control_chars(&ws_str) {
        return false;
    }
    let resolved = resolve_path(&ws_str, None);
    let Ok(meta) = tokio::fs::metadata(&resolved).await else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    if is_home_or_system_root(&resolved, env) {
        return false;
    }
    let canon_ws = canonicalize_dir_sync(&resolved);
    let canon_tmp = canonicalize_dir_sync(&std::env::temp_dir());
    let ci = cfg!(any(target_os = "windows", target_os = "macos"));
    let eq_tmp = if ci {
        canon_ws
            .to_string_lossy()
            .eq_ignore_ascii_case(&canon_tmp.to_string_lossy())
    } else {
        canon_ws == canon_tmp
    };
    if eq_tmp {
        return false;
    }
    if detect_plugin_install_dir(&resolved, plugin_dir, env, true).is_some() {
        return false;
    }
    if let Some(gemini_base) = resolve_gemini_base_dir(env) {
        let canon_gemini = canonicalize_dir_sync(&gemini_base);
        if is_same_or_subdir(&canon_ws, &canon_gemini) {
            return false;
        }
    }
    true
}

async fn ensure_verified_cache_dir(env: Option<&HashMap<String, String>>) -> Option<PathBuf> {
    let resolved = resolve_cache_paths(env)?;
    tokio::task::spawn_blocking(move || {
        create_strict_dir_0700(&resolved.cache_dir, &resolved.strict_dirs)
    })
    .await
    .ok()
    .flatten()
}

fn path_compare_key(p: &str) -> String {
    let resolved = resolve_path(p, None).to_string_lossy().into_owned();
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        resolved.to_lowercase()
    } else {
        resolved
    }
}

async fn record_tracked_swarm_rule(
    entry: SwarmRulesTrackedEntry,
    env: Option<&HashMap<String, String>>,
) {
    let Some(cache_dir) = ensure_verified_cache_dir(env).await else {
        return;
    };
    let state_path = cache_dir.join(SWARM_RULES_STATE_FILENAME);
    let state_path_for_read = state_path.clone();
    let Ok(Ok(raw_state_opt)) =
        tokio::task::spawn_blocking(move || {
            match std::fs::symlink_metadata(&state_path_for_read) {
                Ok(meta) => {
                    if meta.file_type().is_symlink()
                        || !meta.is_file()
                        || !is_owned_by_current_user(&meta)
                    {
                        return Err(());
                    }
                    Ok(read_regular_file_nofollow_bounded(
                        &state_path_for_read,
                        SWARM_RULES_STATE_MAX_BYTES,
                        true,
                    )
                    .ok())
                }
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
                Err(_) => Err(()),
            }
        })
        .await
    else {
        return;
    };
    let mut state = SwarmRulesStateFile {
        version: 1,
        entries: Vec::new(),
    };
    if let Some(raw) = raw_state_opt
        && let Ok(parsed) = serde_json::from_slice::<SwarmRulesStateFile>(&raw)
    {
        state.entries = parsed
            .entries
            .into_iter()
            .filter(|e| !e.file_path.is_empty() && !e.workspace_dir.is_empty())
            .collect();
    }

    let target_key = path_compare_key(&entry.file_path);
    let existing = state
        .entries
        .iter()
        .find(|e| path_compare_key(&e.file_path) == target_key)
        .cloned();
    let merged = if let Some(prev) = existing {
        SwarmRulesTrackedEntry {
            workspace_dir: entry.workspace_dir,
            file_path: entry.file_path,
            created_file: prev.created_file,
            exclude_path: prev.exclude_path.or(entry.exclude_path),
            exclude_entry: prev.exclude_entry.or(entry.exclude_entry),
            updated_at: entry.updated_at,
        }
    } else {
        entry
    };

    let mut filtered: Vec<SwarmRulesTrackedEntry> = state
        .entries
        .into_iter()
        .filter(|e| path_compare_key(&e.file_path) != target_key)
        .collect();
    filtered.insert(0, merged);
    filtered.truncate(SWARM_RULES_MAX_TRACKED);
    state.entries = filtered;

    if let Ok(json) = serde_json::to_string_pretty(&state) {
        let _ = write_file_atomically_sync(&state_path, &format!("{json}\n"));
    }
}

/// Synchronizes the marked `agy-fast` worker-CLI block into `<workspace>/GEMINI.md`.
pub async fn sync_workspace_swarm_rules(options: &SwarmRulesSyncOptions) -> SwarmRulesSyncResult {
    let env = options.env.as_ref();
    if !options.force_enable && !is_swarm_rules_enabled(env) {
        return SwarmRulesSyncResult {
            status: SwarmRulesSyncStatus::Disabled,
            file_path: None,
            exclude_updated: false,
        };
    }
    if !is_safe_swarm_rules_workspace(&options.workspace_dir, &options.plugin_dir, env).await {
        return SwarmRulesSyncResult {
            status: SwarmRulesSyncStatus::SkippedUnsafe,
            file_path: None,
            exclude_updated: false,
        };
    }

    let resolved_ws = resolve_path(&options.workspace_dir.to_string_lossy(), None);
    let gemini_path = resolved_ws.join("GEMINI.md");

    let mut existing_text: Option<String> = None;
    if let Ok(meta) = tokio::fs::symlink_metadata(&gemini_path).await {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return SwarmRulesSyncResult {
                status: SwarmRulesSyncStatus::SkippedSymlink,
                file_path: Some(gemini_path),
                exclude_updated: false,
            };
        }
        if meta.len() > ANTIGRAVITY_RULE_CAP_BYTES {
            return SwarmRulesSyncResult {
                status: SwarmRulesSyncStatus::SkippedSizeCap,
                file_path: Some(gemini_path),
                exclude_updated: false,
            };
        }
        let Ok(raw_buf) = tokio::fs::read(&gemini_path).await else {
            return SwarmRulesSyncResult {
                status: SwarmRulesSyncStatus::Error,
                file_path: Some(gemini_path),
                exclude_updated: false,
            };
        };
        if detect_utf16_bom(&raw_buf).is_some() || raw_buf.contains(&0) {
            return SwarmRulesSyncResult {
                status: SwarmRulesSyncStatus::SkippedBinary,
                file_path: Some(gemini_path),
                exclude_updated: false,
            };
        }
        existing_text = Some(String::from_utf8_lossy(&raw_buf).into_owned());
    }

    let cli_cmd = resolve_swarm_cli_command(&options.plugin_dir, env);
    let block = render_workspace_swarm_rules_block(&cli_cmd);
    let upserted = upsert_marked_block(
        existing_text.as_deref(),
        &block,
        SWARM_RULES_START_MARKER,
        SWARM_RULES_END_MARKER,
    );

    if existing_text.is_some() && !upserted.changed {
        return SwarmRulesSyncResult {
            status: SwarmRulesSyncStatus::Unchanged,
            file_path: Some(gemini_path),
            exclude_updated: false,
        };
    }

    if (upserted.content.len() as u64) > ANTIGRAVITY_RULE_CAP_BYTES {
        return SwarmRulesSyncResult {
            status: SwarmRulesSyncStatus::SkippedSizeCap,
            file_path: Some(gemini_path),
            exclude_updated: false,
        };
    }

    let git_info = resolve_git_repo_info(&resolved_ws).await;
    let mut exclude_path: Option<String> = None;
    let mut exclude_entry: Option<String> = None;
    let mut exclude_updated = false;

    if let Some(info) = git_info {
        let rel_posix = to_posix_path(&relative_path(&info.repo_root, &gemini_path));
        let tracked = is_git_tracked_file(&info.repo_root, &rel_posix).await;
        if tracked != TrackedState::Untracked {
            return SwarmRulesSyncResult {
                status: SwarmRulesSyncStatus::SkippedTracked,
                file_path: Some(gemini_path),
                exclude_updated: false,
            };
        }
        if existing_text.is_none()
            && let Some(ex_res) =
                ensure_git_info_exclude_entry(&info.git_common_dir, &rel_posix).await
            && ex_res.added
        {
            exclude_path = Some(ex_res.exclude_path.to_string_lossy().into_owned());
            exclude_entry = Some(ex_res.entry);
            exclude_updated = true;
        }
    }

    if write_file_atomically_sync(&gemini_path, &upserted.content).is_err() {
        return SwarmRulesSyncResult {
            status: SwarmRulesSyncStatus::Error,
            file_path: Some(gemini_path),
            exclude_updated,
        };
    }

    let created = existing_text.is_none();
    record_tracked_swarm_rule(
        SwarmRulesTrackedEntry {
            workspace_dir: resolved_ws.to_string_lossy().into_owned(),
            file_path: gemini_path.to_string_lossy().into_owned(),
            created_file: created,
            exclude_path,
            exclude_entry,
            updated_at: {
                let now = Timestamp::now();
                let ts = Timestamp::from_millisecond(now.as_millisecond()).unwrap_or(now);
                format!("{ts:.3}")
            },
        },
        env,
    )
    .await;

    SwarmRulesSyncResult {
        status: if created {
            SwarmRulesSyncStatus::Created
        } else {
            SwarmRulesSyncStatus::Updated
        },
        file_path: Some(gemini_path),
        exclude_updated,
    }
}

fn is_expected_gemini_md_path(path: &Path) -> bool {
    !path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
        && path.file_name().and_then(|n| n.to_str()) == Some("GEMINI.md")
}

fn is_expected_info_exclude_path(path: &Path) -> bool {
    !path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
        && path.file_name().and_then(|n| n.to_str()) == Some("exclude")
        && path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some("info")
}

/// Removes all previously tracked `agy-fast` worker-CLI blocks and their exclude entries.
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub async fn cleanup_tracked_swarm_rules(
    env: Option<&HashMap<String, String>>,
) -> SwarmRulesCleanupResult {
    let mut result = SwarmRulesCleanupResult::default();
    let Some(resolved) = resolve_cache_paths(env) else {
        return result;
    };
    let loaded = {
        let strict_dirs = resolved.strict_dirs;
        let cache_dir = resolved.cache_dir;
        tokio::task::spawn_blocking(move || {
            for dir in &strict_dirs {
                if !verify_real_dir_owned(dir) {
                    return None;
                }
            }
            if !verify_real_dir_owned(&cache_dir) {
                return None;
            }
            let real_cache = std::fs::canonicalize(&cache_dir).ok()?;
            if !verify_real_dir_owned(&real_cache) {
                return None;
            }
            let state_path = real_cache.join(SWARM_RULES_STATE_FILENAME);
            let raw =
                read_regular_file_nofollow_bounded(&state_path, SWARM_RULES_STATE_MAX_BYTES, true)
                    .ok()?;
            Some((real_cache, state_path, raw))
        })
        .await
        .ok()
        .flatten()
    };
    let Some((real_cache, state_path, raw_bytes)) = loaded else {
        return result;
    };
    let Ok(state) = serde_json::from_slice::<SwarmRulesStateFile>(&raw_bytes) else {
        return result;
    };

    let mut remaining: Vec<SwarmRulesTrackedEntry> = Vec::new();
    for entry in state.entries {
        if entry.file_path.is_empty() || has_unsafe_control_chars(&entry.file_path) {
            continue;
        }
        let fp = PathBuf::from(&entry.file_path);
        if !is_expected_gemini_md_path(&fp) {
            continue;
        }
        let mut failed = false;
        let fp_for_read = fp.clone();
        let read_outcome = tokio::task::spawn_blocking(move || {
            if !fp_for_read.parent().is_some_and(is_real_dir) || !is_real_file(&fp_for_read) {
                return None;
            }
            let content = read_regular_file_nofollow_bounded(
                &fp_for_read,
                SWARM_RULES_TARGET_MAX_BYTES,
                false,
            )
            .ok()
            .and_then(|b| String::from_utf8(b).ok());
            Some(content)
        })
        .await
        .ok()
        .flatten();
        if let Some(content_opt) = read_outcome {
            if let Some(content) = content_opt {
                let stripped =
                    strip_marked_block(&content, SWARM_RULES_START_MARKER, SWARM_RULES_END_MARKER);
                if stripped.removed {
                    let fp_for_write = fp.clone();
                    if entry.created_file && stripped.is_empty {
                        let deleted = tokio::task::spawn_blocking(move || {
                            fp_for_write.parent().is_some_and(is_real_dir)
                                && is_real_file(&fp_for_write)
                                && std::fs::remove_file(&fp_for_write).is_ok()
                        })
                        .await
                        .unwrap_or(false);
                        if deleted {
                            result.deleted_files += 1;
                        } else {
                            failed = true;
                        }
                    } else {
                        let next_content = stripped.content;
                        let written = tokio::task::spawn_blocking(move || {
                            fp_for_write.parent().is_some_and(is_real_dir)
                                && is_real_file(&fp_for_write)
                                && write_file_atomically_sync(&fp_for_write, &next_content).is_ok()
                        })
                        .await
                        .unwrap_or(false);
                        if written {
                            result.cleaned_files += 1;
                        } else {
                            failed = true;
                        }
                    }
                }
            } else {
                failed = true;
            }
        }
        if !failed
            && let (Some(ex_path), Some(ex_entry)) = (
                entry.exclude_path.as_deref(),
                entry.exclude_entry.as_deref(),
            )
            && !ex_path.is_empty()
            && !ex_entry.is_empty()
            && !has_unsafe_control_chars(ex_path)
            && is_expected_info_exclude_path(Path::new(ex_path))
            && remove_git_info_exclude_entry(Path::new(ex_path), ex_entry).await
        {
            result.cleaned_excludes += 1;
        }
        if failed {
            remaining.push(entry);
        }
    }

    result.remaining_entries = remaining.len();
    let _ = tokio::task::spawn_blocking(move || {
        if !verify_real_dir_owned(&real_cache) {
            return;
        }
        if remaining.is_empty() {
            if is_real_file(&state_path) {
                let _ = std::fs::remove_file(&state_path);
            }
        } else if is_real_file(&state_path)
            && let Ok(json) = serde_json::to_string_pretty(&SwarmRulesStateFile {
                version: 1,
                entries: remaining,
            })
        {
            let _ = write_file_atomically_sync(&state_path, &format!("{json}\n"));
        }
    })
    .await;
    result
}
