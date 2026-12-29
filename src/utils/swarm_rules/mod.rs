//! Port of `src/utils/swarm-rules.ts` — opt-in workspace `GEMINI.md` worker-CLI rule
//! injection, `.git/info/exclude` management, and tracked-rule cleanup.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use jiff::Timestamp;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod git;
pub use git::ensure_git_info_exclude_entry;
pub(crate) use git::strip_exclude_entry;
use git::{
    TrackedState, ensure_git_info_exclude_entry_sync, is_git_tracked_file,
    prune_stale_tracked_entries_sync, remove_git_info_exclude_entry_sync, resolve_git_repo_info,
    write_file_atomically_sync,
};

use crate::utils::fs_utils::{
    create_strict_dir_0700, detect_utf16_bom, is_owned_by_current_user, normalize_lexical,
    read_regular_file_nofollow_bounded, relative_path, resolve_agy_fast_cache_dir,
    resolve_gemini_base_dir, resolve_path, to_posix_path,
};
use crate::utils::saved_settings::saved_setting;
use crate::utils::session_workspace::{
    canonicalize_dir_sync, detect_plugin_install_dir, is_home_or_system_root, is_same_or_subdir,
    strip_verbatim_prefix_path,
};

pub const SWARM_RULES_START_MARKER: &str = "<!-- agy-fast:swarm-cli:start -->";
pub const SWARM_RULES_END_MARKER: &str = "<!-- agy-fast:swarm-cli:end -->";
pub const SWARM_RULES_EXCLUDE_START: &str = "# agy-fast:swarm-cli:start";
pub const SWARM_RULES_EXCLUDE_END: &str = "# agy-fast:swarm-cli:end";
pub const SWARM_RULES_STATE_FILENAME: &str = "swarm-rules-state.json";
pub const SWARM_RULES_MAX_TRACKED: usize = 200;
pub const ANTIGRAVITY_RULE_CAP_BYTES: u64 = 24_000;

const SWARM_RULES_STATE_MAX_BYTES: u64 = 256 * 1024;
pub(super) const SWARM_RULES_TARGET_MAX_BYTES: u64 = 256 * 1024;
pub(super) const SWARM_RULES_GIT_META_MAX_BYTES: u64 = 8 * 1024;
pub(super) const GIT_CHECK_TIMEOUT_MS: u64 = 350;

pub(super) static GITDIR_RE: LazyLock<Option<Regex>> =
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
    SkippedReadOnly,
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

struct ResolvedCachePaths {
    cache_dir: PathBuf,
    strict_dirs: Vec<PathBuf>,
}

fn resolve_cache_paths(env: Option<&HashMap<String, String>>) -> Option<ResolvedCachePaths> {
    let resolved = resolve_agy_fast_cache_dir(env, None, false)?;
    Some(ResolvedCachePaths {
        cache_dir: resolved.cache_dir,
        strict_dirs: resolved.strict_dirs,
    })
}

#[expect(
    clippy::implicit_hasher,
    reason = "public helper is called with None without turbofish type annotations"
)]
pub fn resolve_swarm_rules_cache_dir(env: Option<&HashMap<String, String>>) -> Option<PathBuf> {
    resolve_cache_paths(env).map(|r| r.cache_dir)
}

/// Parses a boolean or string (`1`/`on`/`true`/`yes`, `0`/`off`/`false`/`no`) config value.
#[must_use]
pub fn parse_swarm_rules_config_value(val: &Value) -> Option<bool> {
    crate::utils::env_flags::parse_bool_value(val)
}

pub(super) fn is_real_dir(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
}

pub(super) fn is_invalid_optional_entry(path: &Path, expect_dir: bool) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            meta.file_type().is_symlink()
                || (expect_dir && !meta.is_dir())
                || (!expect_dir && !meta.is_file())
        }
        Err(err) => err.kind() != ErrorKind::NotFound,
    }
}

pub(super) fn is_valid_git_head(dir: &Path) -> bool {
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
    saved_setting(env, "swarmRules", parse_swarm_rules_config_value) == Some(true)
}

fn is_launchable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if !meta.is_file() {
            return false;
        }
        let mode = meta.permissions().mode();
        let uid = rustix::process::getuid().as_raw();
        if meta.uid() == uid {
            return (mode & 0o100) != 0;
        }
        (mode & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn find_executable_bin_on_path(
    bin_name: &str,
    env: Option<&HashMap<String, String>>,
) -> Option<PathBuf> {
    let raw_path = env_get(env, "PATH").unwrap_or_default();
    if raw_path.is_empty() {
        return None;
    }
    let sep = if cfg!(windows) { ';' } else { ':' };
    let candidates: Vec<String> = if cfg!(windows) {
        let pathext = env_get(env, "PATHEXT").unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_owned());
        let mut exts: Vec<String> = pathext
            .split(';')
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .map(|e| {
                let low = e.to_ascii_lowercase();
                if low.starts_with('.') {
                    format!("{bin_name}{low}")
                } else {
                    format!("{bin_name}.{low}")
                }
            })
            .collect();
        if exts.is_empty() {
            exts = vec![
                format!("{bin_name}.com"),
                format!("{bin_name}.exe"),
                format!("{bin_name}.bat"),
                format!("{bin_name}.cmd"),
            ];
        }
        exts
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
            if is_launchable_file(&full) {
                return Some(full);
            }
        }
    }
    None
}

fn path_bin_matches_plugin(path_bin: &Path, plugin_bin: &Path) -> bool {
    let Ok(plugin_canon) = std::fs::canonicalize(plugin_bin) else {
        return false;
    };
    if std::fs::canonicalize(path_bin).is_ok_and(|a| a == plugin_canon) {
        return true;
    }
    if path_bin
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd"))
        && let Ok(bytes) = read_regular_file_nofollow_bounded(path_bin, 16 * 1024, false)
        && let Ok(text) = std::str::from_utf8(&bytes)
        && let Some(target) = crate::phase2::installer::shims::extract_windows_shim_target(text)
    {
        return std::fs::canonicalize(&target).is_ok_and(|a| a == plugin_canon);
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
    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let plugin_bin = resolve_path(&plugin_dir.to_string_lossy(), None)
        .join("bin")
        .join(bin_name);
    let plugin_launchable = is_launchable_file(&plugin_bin);
    // Use bare `agy-fast-mcp --cli` only when PATH resolves to the same binary as the
    // installed plugin (or no launchable plugin binary exists), avoiding stale external installs
    // without replacing a working PATH binary with an unexecutable plugin file.
    if let Some(path_bin) = find_executable_bin_on_path("agy-fast-mcp", env) {
        let matches_plugin = !plugin_launchable || path_bin_matches_plugin(&path_bin, &plugin_bin);
        if matches_plugin {
            return "agy-fast-mcp --cli".to_owned();
        }
    }
    let entry = if plugin_launchable {
        plugin_bin
    } else {
        std::env::current_exe()
            .ok()
            .filter(|exe| {
                exe.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(bin_name))
                    && is_launchable_file(exe)
            })
            .unwrap_or(plugin_bin)
    };
    let posix = to_posix_path(&entry);
    if cfg!(windows) {
        let mut escaped = String::with_capacity(posix.len());
        for ch in posix.chars() {
            if matches!(ch, '`' | '"' | '$') {
                escaped.push('`');
            }
            escaped.push(ch);
        }
        format!("& \"{escaped}\" --cli")
    } else {
        let mut escaped = String::with_capacity(posix.len());
        for ch in posix.chars() {
            if matches!(ch, '"' | '\\' | '$' | '`') {
                escaped.push('\\');
            }
            escaped.push(ch);
        }
        format!("\"{escaped}\" --cli")
    }
}

/// Renders the marked markdown block for `GEMINI.md`.
///
/// Swarm workers get `GEMINI.md`, but no MCP tools, plugin rules or snapshot. Main sessions read the
/// block too, so it holds only the commands that a worker needs.
#[must_use]
pub fn render_workspace_swarm_rules_block(cli_cmd: &str) -> String {
    [
        SWARM_RULES_START_MARKER,
        &format!(
            "No agy-fast MCP tools? Use one `{cli_cmd}` call instead of `rg`, `find` and `git` chains: `search --path src --text foo --symbol Bar --git \"status --short\"`, `outline a b`, `slice a:1-60`, `check \"c1\" \"c2\"`."
        ),
        SWARM_RULES_END_MARKER,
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

/// Whether this process can create a file in `dir`, with file modes and a sandbox taken into account.
fn is_writable_dir(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use rustix::fs::{Access, access};
        access(dir, Access::WRITE_OK | Access::EXEC_OK).is_ok()
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(dir).is_ok_and(|meta| meta.is_dir())
    }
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

pub(super) fn path_compare_key(p: &str) -> String {
    let clean = strip_verbatim_prefix_path(Path::new(p));
    let resolved = if clean.is_absolute() {
        normalize_lexical(&clean)
    } else {
        resolve_path(&clean.to_string_lossy(), None)
    };
    let canonical = std::fs::canonicalize(&resolved).unwrap_or(resolved);
    let normalized = normalize_lexical(&strip_verbatim_prefix_path(&canonical));
    let key = normalized.to_string_lossy().into_owned();
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        key.to_lowercase()
    } else {
        key
    }
}

fn acquire_swarm_rules_lock(cache_dir: &Path) -> Option<crate::phase2::updater::UpdateLockGuard> {
    const ATTEMPTS: usize = 100;
    const POLL: std::time::Duration = std::time::Duration::from_millis(20);
    let lock_path = cache_dir.join("swarm-rules-state.lock");
    for attempt in 0..ATTEMPTS {
        match crate::phase2::updater::acquire_lock(&lock_path) {
            Ok(Some(guard)) => return Some(guard),
            Ok(None) if attempt + 1 < ATTEMPTS => std::thread::sleep(POLL),
            _ => return None,
        }
    }
    None
}

async fn record_tracked_swarm_rule(
    mut entry: SwarmRulesTrackedEntry,
    exclude_target: Option<(PathBuf, String)>,
    cache_dir: Option<PathBuf>,
) -> bool {
    let Some(cache_dir) = cache_dir else {
        return exclude_target.is_some_and(|(common_dir, rel_posix)| {
            ensure_git_info_exclude_entry_sync(&common_dir, &rel_posix).is_some_and(|r| r.added)
        });
    };
    tokio::task::spawn_blocking(move || {
        // Hold one lock across exclude ensure and state read/prune/write so a concurrent sync
        // cannot prune an in-flight registration's shared exclude line.
        let lock = acquire_swarm_rules_lock(&cache_dir);
        let ensure_res = exclude_target.as_ref().and_then(|(common_dir, rel_posix)| {
            ensure_git_info_exclude_entry_sync(common_dir, rel_posix)
        });
        let exclude_updated = ensure_res.as_ref().is_some_and(|res| res.added);
        if let Some(res) = ensure_res {
            entry.exclude_path = Some(res.exclude_path.to_string_lossy().into_owned());
            entry.exclude_entry = Some(res.entry);
        }
        let Some(_lock_guard) = lock else {
            return exclude_updated;
        };
        let state_path = cache_dir.join(SWARM_RULES_STATE_FILENAME);
        let raw_state_opt = match std::fs::symlink_metadata(&state_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink()
                    || !meta.is_file()
                    || !is_owned_by_current_user(&meta)
                {
                    return exclude_updated;
                }
                read_regular_file_nofollow_bounded(&state_path, SWARM_RULES_STATE_MAX_BYTES, true)
                    .ok()
            }
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(_) => return exclude_updated,
        };
        let mut state = SwarmRulesStateFile {
            version: 1,
            entries: Vec::new(),
        };
        if let Some(raw) = raw_state_opt
            && let Ok(text) = std::str::from_utf8(&raw)
            && let Ok(parsed) = serde_json::from_str::<SwarmRulesStateFile>(
                text.strip_prefix('\u{feff}').unwrap_or(text),
            )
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
            let (exclude_path, exclude_entry) = match (entry.exclude_path, entry.exclude_entry) {
                (Some(path), Some(item)) => (Some(path), Some(item)),
                _ => (prev.exclude_path, prev.exclude_entry),
            };
            SwarmRulesTrackedEntry {
                workspace_dir: entry.workspace_dir,
                file_path: entry.file_path,
                created_file: prev.created_file || entry.created_file,
                exclude_path,
                exclude_entry,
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
        filtered = prune_stale_tracked_entries_sync(
            filtered,
            merged
                .exclude_path
                .as_deref()
                .zip(merged.exclude_entry.as_deref()),
        );
        filtered.insert(0, merged);
        filtered.truncate(SWARM_RULES_MAX_TRACKED);
        let next_state = SwarmRulesStateFile {
            version: state.version,
            entries: filtered,
        };
        if let Ok(json) = serde_json::to_string_pretty(&next_state) {
            let payload = format!("{json}\n");
            let _ = write_file_atomically_sync(&state_path, &payload);
        }
        exclude_updated
    })
    .await
    .unwrap_or(false)
}

enum ReadExistingGeminiOutcome {
    Missing,
    Loaded(String),
    SkippedSymlink,
    SkippedSizeCap,
    SkippedBinary,
    Error,
}

fn read_existing_gemini_sync(gemini_path: &Path) -> ReadExistingGeminiOutcome {
    match std::fs::symlink_metadata(gemini_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return ReadExistingGeminiOutcome::SkippedSymlink;
            }
            if meta.len() > ANTIGRAVITY_RULE_CAP_BYTES {
                return ReadExistingGeminiOutcome::SkippedSizeCap;
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => return ReadExistingGeminiOutcome::Missing,
        Err(_) => return ReadExistingGeminiOutcome::Error,
    }

    let raw_buf =
        match read_regular_file_nofollow_bounded(gemini_path, ANTIGRAVITY_RULE_CAP_BYTES, false) {
            Ok(buf) => buf,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return ReadExistingGeminiOutcome::Missing;
            }
            Err(err) if err.kind() == ErrorKind::FileTooLarge => {
                return ReadExistingGeminiOutcome::SkippedSizeCap;
            }
            Err(err) if err.kind() == ErrorKind::InvalidInput => {
                return ReadExistingGeminiOutcome::SkippedSymlink;
            }
            Err(_) => return ReadExistingGeminiOutcome::Error,
        };

    if detect_utf16_bom(&raw_buf).is_some() || memchr::memchr(0, &raw_buf).is_some() {
        return ReadExistingGeminiOutcome::SkippedBinary;
    }
    ReadExistingGeminiOutcome::Loaded(String::from_utf8_lossy(&raw_buf).into_owned())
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
    let canon_ws = canonicalize_dir_sync(&resolved_ws);
    let gemini_path = canon_ws.join("GEMINI.md");

    let gemini_for_read = gemini_path.clone();
    let read_outcome =
        tokio::task::spawn_blocking(move || read_existing_gemini_sync(&gemini_for_read))
            .await
            .unwrap_or(ReadExistingGeminiOutcome::Error);
    let existing_text = match read_outcome {
        ReadExistingGeminiOutcome::Missing => None,
        ReadExistingGeminiOutcome::Loaded(text) => Some(text),
        ReadExistingGeminiOutcome::SkippedSymlink => {
            return SwarmRulesSyncResult {
                status: SwarmRulesSyncStatus::SkippedSymlink,
                file_path: Some(gemini_path),
                exclude_updated: false,
            };
        }
        ReadExistingGeminiOutcome::SkippedSizeCap => {
            return SwarmRulesSyncResult {
                status: SwarmRulesSyncStatus::SkippedSizeCap,
                file_path: Some(gemini_path),
                exclude_updated: false,
            };
        }
        ReadExistingGeminiOutcome::SkippedBinary => {
            return SwarmRulesSyncResult {
                status: SwarmRulesSyncStatus::SkippedBinary,
                file_path: Some(gemini_path),
                exclude_updated: false,
            };
        }
        ReadExistingGeminiOutcome::Error => {
            return SwarmRulesSyncResult {
                status: SwarmRulesSyncStatus::Error,
                file_path: Some(gemini_path),
                exclude_updated: false,
            };
        }
    };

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

    // A sandbox reports each refused write as a fault of the run, so do not try one.
    if !is_writable_dir(&canon_ws) {
        return SwarmRulesSyncResult {
            status: SwarmRulesSyncStatus::SkippedReadOnly,
            file_path: Some(gemini_path),
            exclude_updated: false,
        };
    }

    // Before the rules file, so that an interrupted sync never leaves that file visible to Git.
    let cache_dir = ensure_verified_cache_dir(env).await;
    let mut added_exclude: Option<ExcludeEntryResult> = None;
    let mut exclude_target: Option<(PathBuf, String)> = None;
    if let Some(info) = resolve_git_repo_info(&canon_ws).await {
        let rel_posix = to_posix_path(&relative_path(&info.repo_root, &gemini_path));
        let tracked = is_git_tracked_file(&info.repo_root, &rel_posix).await;
        if tracked != TrackedState::Untracked {
            return SwarmRulesSyncResult {
                status: SwarmRulesSyncStatus::SkippedTracked,
                file_path: Some(gemini_path),
                exclude_updated: false,
            };
        }
        if existing_text.is_none() {
            let common_dir = info.git_common_dir.clone();
            let rel = rel_posix.clone();
            let lock_dir = cache_dir.clone();
            added_exclude = tokio::task::spawn_blocking(move || {
                let _guard = lock_dir.as_deref().and_then(acquire_swarm_rules_lock);
                ensure_git_info_exclude_entry_sync(&common_dir, &rel)
            })
            .await
            .ok()
            .flatten()
            .filter(|res| res.added);
            exclude_target = Some((info.git_common_dir, rel_posix));
        }
    }

    let gemini_for_write = gemini_path.clone();
    let content_for_write = upserted.content;
    let write_ok = tokio::task::spawn_blocking(move || {
        write_file_atomically_sync(&gemini_for_write, &content_for_write).is_ok()
    })
    .await
    .unwrap_or(false);
    if !write_ok {
        if let Some(added) = added_exclude {
            let rules_file = gemini_path.clone();
            let lock_dir = cache_dir.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _guard = lock_dir.as_deref().and_then(acquire_swarm_rules_lock);
                // Another session can have written the file, and then it needs the entry.
                if std::fs::symlink_metadata(&rules_file).is_err() {
                    remove_git_info_exclude_entry_sync(&added);
                }
            })
            .await;
        }
        return SwarmRulesSyncResult {
            status: SwarmRulesSyncStatus::Error,
            file_path: Some(gemini_path),
            exclude_updated: false,
        };
    }

    let (exclude_path, exclude_entry) = added_exclude
        .as_ref()
        .map(|res| {
            (
                res.exclude_path.to_string_lossy().into_owned(),
                res.entry.clone(),
            )
        })
        .unzip();
    let created = existing_text.is_none();
    // Re-ensure exclude and record state under one lock so concurrent pruning cannot drop it.
    let re_added = record_tracked_swarm_rule(
        SwarmRulesTrackedEntry {
            workspace_dir: canon_ws.to_string_lossy().into_owned(),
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
        exclude_target,
        cache_dir,
    )
    .await;
    let exclude_updated = added_exclude.is_some() || re_added;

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
