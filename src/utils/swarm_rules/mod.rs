//! The `swarmRules` setting and the `--cli` command for swarm workers.
//!
//! The `routing-hook` command adds the commands to the assignment of each new worker. Versions up to
//! 0.18 wrote them into the workspace `GEMINI.md` instead, and hid that file through
//! `.git/info/exclude`. What remains of that here finds and removes those blocks.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

mod git;
mod lock;
#[cfg(test)]
pub(crate) use git::run_git_in;
pub(crate) use git::{
    GitExcludeLockError, GitWait, has_live_worktree_using_exclude_entry, is_deleted_dir,
    is_needed_after_cleanup, is_safe_git_exclude_path, is_tracked_by_git, managed_exclusion_of,
    strip_exclude_entry, try_lock_git_exclude,
};
pub(crate) use lock::{SwarmRulesLock, SwarmRulesLockError, try_acquire_swarm_rules_lock};

use crate::utils::fs_utils::{
    normalize_lexical, read_regular_file_nofollow_bounded, resolve_agy_fast_cache_dir,
    resolve_path, to_posix_path,
};
use crate::utils::saved_settings::saved_setting;
use crate::utils::session_workspace::strip_verbatim_prefix_path;

pub const SWARM_RULES_START_MARKER: &str = "<!-- agy-fast:swarm-cli:start -->";
pub const SWARM_RULES_END_MARKER: &str = "<!-- agy-fast:swarm-cli:end -->";
pub const SWARM_RULES_EXCLUDE_START: &str = "# agy-fast:swarm-cli:start";
pub const SWARM_RULES_EXCLUDE_END: &str = "# agy-fast:swarm-cli:end";
pub const SWARM_RULES_STATE_FILENAME: &str = "swarm-rules-state.json";
pub const ANTIGRAVITY_RULE_CAP_BYTES: u64 = 24_000;

const SWARM_RULES_GIT_META_MAX_BYTES: u64 = 8 * 1024;

/// Result of [`strip_marked_block`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripMarkedResult {
    pub content: String,
    pub removed: bool,
    pub is_empty: bool,
}

/// A managed line of `.git/info/exclude`.
pub(crate) struct ManagedExclusion {
    pub(crate) exclude_path: PathBuf,
    pub(crate) entry: String,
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

#[expect(
    clippy::implicit_hasher,
    reason = "public helper is called with None without turbofish type annotations"
)]
pub fn resolve_swarm_rules_cache_dir(env: Option<&HashMap<String, String>>) -> Option<PathBuf> {
    resolve_agy_fast_cache_dir(env, None, false).map(|r| r.cache_dir)
}

/// Parses a boolean or string (`1`/`on`/`true`/`yes`, `0`/`off`/`false`/`no`) config value.
#[must_use]
pub fn parse_swarm_rules_config_value(val: &Value) -> Option<bool> {
    crate::utils::env_flags::parse_bool_value(val)
}

pub(super) fn is_real_dir(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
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
    saved_setting(env, "swarmRules", parse_swarm_rules_config_value).unwrap_or(true)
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

/// Returns the command that runs the agy-fast CLI, for a text that tells an agent to call it.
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
pub(crate) fn is_writable_dir(dir: &Path) -> bool {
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

pub(crate) fn path_compare_key(p: &str) -> String {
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
