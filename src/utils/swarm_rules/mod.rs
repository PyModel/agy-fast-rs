//! Port of `src/utils/swarm-rules.ts` — opt-in workspace `GEMINI.md` worker-CLI rule
//! injection, `.git/info/exclude` management, and tracked-rule cleanup.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

mod claims;
mod git;
mod state;
pub(crate) use claims::managed_exclusion_of;
use claims::{forget_created_file, has_rules_block, release_replaced_file};
pub use git::ensure_git_info_exclude_entry;
pub(crate) use git::{
    GitExcludeLockError, has_live_worktree_using_exclude_entry, is_needed_after_cleanup,
    is_safe_git_exclude_path, strip_exclude_entry, try_lock_git_exclude,
};
use git::{TrackedState, is_git_tracked_file, resolve_git_repo_info};
use state::acquire_swarm_rules_lock;
use state::{CommitOutcome, commit_swarm_rules_sync};
pub(crate) use state::{SwarmRulesLock, SwarmRulesLockError, try_acquire_swarm_rules_lock};

use crate::utils::fs_utils::{
    create_strict_dir_0700, detect_utf16_bom, normalize_lexical,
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

pub(super) use crate::utils::fs_utils::GITDIR_RE;

/// One persisted record of an injected/updated workspace `GEMINI.md` rule block.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SwarmRulesTrackedEntry {
    pub workspace_dir: String,
    pub file_path: String,
    pub created_file: bool,
    /// The user made this file, so an exclusion that hides it goes as soon as no other worktree
    /// needs it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub user_file: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_entry: Option<String>,
    pub updated_at: String,
}

impl SwarmRulesTrackedEntry {
    /// An outstanding Git exclusion with no workspace left to clean.
    fn is_exclude_only(&self) -> bool {
        self.workspace_dir.is_empty()
            && self.file_path.is_empty()
            && self.exclude_path.is_some()
            && self.exclude_entry.is_some()
    }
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
            "No MCP? Batch into 1 `{cli_cmd}` call (not `rg`/`find`/`git`): `search --path src --text foo --symbol Bar --bm25 \"q\" --git \"status --short\"`, `pack \"q\"`, `outline a b`, `slice a::sym`, `check \"c1\" \"c2\"`."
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

/// The first block. It begins at the last start marker before its end marker: one without an end
/// marker, such as after an edit by hand, has text of the user below it.
fn find_marked_span(text: &str, start_marker: &str, end_marker: &str) -> Option<(usize, usize)> {
    let search_from = text.find(start_marker)? + start_marker.len();
    let end = search_from + text.get(search_from..)?.find(end_marker)?;
    let start = text.get(..end)?.rfind(start_marker)?;
    Some((start, end + end_marker.len()))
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
    strip_span(existing, start, end)
}

/// Removes every rules block. The blocks are the ones in `existing`: a removal can leave a stray
/// start marker above a stray end marker, and the text between them is not a block. These markers
/// go too, because the next look at the file would take them for one.
#[must_use]
pub(crate) fn strip_rules_blocks(existing: &str) -> StripMarkedResult {
    let mut spans = Vec::new();
    let mut from = 0;
    while let Some((start, end)) = existing
        .get(from..)
        .and_then(|rest| find_marked_span(rest, SWARM_RULES_START_MARKER, SWARM_RULES_END_MARKER))
    {
        spans.push((from + start, from + end));
        from += end;
    }
    let mut result = StripMarkedResult {
        content: existing.to_owned(),
        removed: false,
        is_empty: existing.trim().is_empty(),
    };
    // From the last one, so that the positions of the others stay valid.
    for (start, end) in spans.into_iter().rev() {
        result = strip_span(&result.content, start, end);
    }
    let markers = [SWARM_RULES_START_MARKER, SWARM_RULES_END_MARKER];
    if result.removed && find_marked_span(&result.content, markers[0], markers[1]).is_some() {
        result.content = result
            .content
            .split_inclusive('\n')
            .filter(|line| !markers.contains(&line.trim()))
            .collect::<String>()
            .replace(markers[0], "")
            .replace(markers[1], "");
        result.is_empty = result.content.trim().is_empty();
    }
    result
}

fn strip_span(existing: &str, start: usize, end: usize) -> StripMarkedResult {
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
    // Canonicalize only the parent directory so directory aliases match without collapsing
    // symlinked rules files (e.g., B/GEMINI.md -> A/GEMINI.md) into a single tracking key.
    let canonical = match (resolved.parent(), resolved.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
            std::fs::canonicalize(parent).map_or_else(|_| resolved.clone(), |real| real.join(name))
        }
        _ => std::fs::canonicalize(&resolved).unwrap_or(resolved),
    };
    let normalized = normalize_lexical(&strip_verbatim_prefix_path(&canonical));
    let key = normalized.to_string_lossy().into_owned();
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        key.to_lowercase()
    } else {
        key
    }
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
    String::from_utf8(raw_buf).map_or(
        ReadExistingGeminiOutcome::SkippedBinary,
        ReadExistingGeminiOutcome::Loaded,
    )
}

/// Synchronizes the marked `agy-fast` worker-CLI block into `<workspace>/GEMINI.md`.
pub async fn sync_workspace_swarm_rules(options: &SwarmRulesSyncOptions) -> SwarmRulesSyncResult {
    const DISABLED: SwarmRulesSyncResult = SwarmRulesSyncResult {
        status: SwarmRulesSyncStatus::Disabled,
        file_path: None,
        exclude_updated: false,
    };
    let env = options.env.as_ref();
    if !options.force_enable && !is_swarm_rules_enabled(env) {
        return DISABLED;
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

    let failure = || SwarmRulesSyncResult {
        status: SwarmRulesSyncStatus::Error,
        file_path: Some(gemini_path.clone()),
        exclude_updated: false,
    };
    let Some(cache_dir) = ensure_verified_cache_dir(env).await else {
        return failure();
    };
    let lock_dir = cache_dir.clone();
    let Ok(Some(guard)) =
        tokio::task::spawn_blocking(move || acquire_swarm_rules_lock(&lock_dir)).await
    else {
        return failure();
    };
    // The setting, index and workspace file can all change while this session waits.
    if !options.force_enable && !is_swarm_rules_enabled(env) {
        return DISABLED;
    }
    let mut exclude_target = None;
    if let Some(info) = resolve_git_repo_info(&canon_ws).await {
        let rel_posix = to_posix_path(&relative_path(&info.repo_root, &gemini_path));
        if is_git_tracked_file(&info.repo_root, &rel_posix).await != TrackedState::Untracked {
            return SwarmRulesSyncResult {
                status: SwarmRulesSyncStatus::SkippedTracked,
                file_path: Some(gemini_path),
                exclude_updated: false,
            };
        }
        exclude_target = Some((info.git_common_dir, rel_posix));
    }
    let gemini_for_read = gemini_path.clone();
    let read_outcome =
        tokio::task::spawn_blocking(move || read_existing_gemini_sync(&gemini_for_read))
            .await
            .unwrap_or(ReadExistingGeminiOutcome::Error);
    let (existing_text, skipped) = match read_outcome {
        ReadExistingGeminiOutcome::Missing => (None, None),
        ReadExistingGeminiOutcome::Loaded(text) => (Some(text), None),
        ReadExistingGeminiOutcome::SkippedSymlink => {
            (None, Some(SwarmRulesSyncStatus::SkippedSymlink))
        }
        ReadExistingGeminiOutcome::SkippedSizeCap => {
            (None, Some(SwarmRulesSyncStatus::SkippedSizeCap))
        }
        ReadExistingGeminiOutcome::SkippedBinary => {
            (None, Some(SwarmRulesSyncStatus::SkippedBinary))
        }
        ReadExistingGeminiOutcome::Error => return failure(),
    };

    let cli_cmd = resolve_swarm_cli_command(&options.plugin_dir, env);
    let block = render_workspace_swarm_rules_block(&cli_cmd);
    let upserted = upsert_marked_block(
        existing_text.as_deref(),
        &block,
        SWARM_RULES_START_MARKER,
        SWARM_RULES_END_MARKER,
    );

    let is_too_large = (upserted.content.len() as u64) > ANTIGRAVITY_RULE_CAP_BYTES;
    if let Some(status) =
        skipped.or_else(|| is_too_large.then_some(SwarmRulesSyncStatus::SkippedSizeCap))
    {
        let target = gemini_path.clone();
        let exclude_target = exclude_target.filter(|_| is_writable_dir(&canon_ws));
        // When this fails, the next session finds the same file and tries again.
        let _ = tokio::task::spawn_blocking(move || {
            release_replaced_file(guard, &cache_dir, &target, exclude_target.as_ref())
        })
        .await;
        return SwarmRulesSyncResult {
            status,
            file_path: Some(gemini_path),
            exclude_updated: false,
        };
    }

    // A sandbox reports each refused write as a fault of the run, so do not try one.
    if upserted.changed && !is_writable_dir(&canon_ws) {
        if !existing_text.as_deref().is_some_and(has_rules_block) {
            let target = gemini_path.clone();
            // When this fails, the next session that finds no block tries again.
            let _ = tokio::task::spawn_blocking(move || {
                forget_created_file(guard, &cache_dir, &target)
            })
            .await;
        }
        return SwarmRulesSyncResult {
            status: SwarmRulesSyncStatus::SkippedReadOnly,
            file_path: Some(gemini_path),
            exclude_updated: false,
        };
    }

    let status = if !upserted.changed {
        SwarmRulesSyncStatus::Unchanged
    } else if existing_text.is_none() {
        SwarmRulesSyncStatus::Created
    } else {
        SwarmRulesSyncStatus::Updated
    };
    let target = gemini_path.clone();
    let force_enable = options.force_enable;
    let env = options.env.clone();
    let Ok(Ok(outcome)) = tokio::task::spawn_blocking(move || {
        commit_swarm_rules_sync(
            guard,
            &cache_dir,
            &target,
            existing_text.as_deref(),
            &upserted,
            exclude_target.as_ref(),
            || force_enable || is_swarm_rules_enabled(env.as_ref()),
        )
    })
    .await
    else {
        return failure();
    };
    match outcome {
        CommitOutcome::Disabled => DISABLED,
        CommitOutcome::Saved { exclude_updated } => SwarmRulesSyncResult {
            status,
            file_path: Some(gemini_path),
            exclude_updated,
        },
    }
}
