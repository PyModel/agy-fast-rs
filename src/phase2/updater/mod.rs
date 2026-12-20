//! Port of `src/updater.ts` and `src/utils/updater-core.ts`.
//!
//! Pure-Rust plugin updater covering CLI argument parsing, update-channel/URL validation,
//! semver comparison, lock management, state/config persistence, tag-hijack detection,
//! `SHA256SUMS.txt` verification, offline-mockable GitHub API access, staged verification,
//! and atomic runtime file sync.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use sha2::{Digest, Sha256};

use crate::utils::fs_utils::{home_dir, resolve_path};

mod apply;
mod checksum;
mod cli;
mod http;
mod remote;
mod state;
#[cfg(test)]
mod tests;
mod types;

pub use apply::run_plugin_update;
pub use checksum::{
    compare_semver, detect_tag_hijack, normalize_commit_sha, parse_semver, parse_sha256_sums,
    pick_latest_semver_tag, verify_staged_checksums,
};
pub(crate) use checksum::{constant_time_eq, merge_known_tag_commits};
pub use cli::{run_updater_cli, spawn_background_update_check};
pub use http::{
    HttpBytesResponse, HttpClient, HttpResponse, UreqHttpClient, fetch_release_checksums_asset,
    validate_redirect_url,
};
pub use remote::{
    build_github_compare_url, build_github_release_url, detect_install_kind, extract_github_slug,
    fetch_latest_remote_version, is_valid_repo_url_format, sync_runtime_files_atomically,
    validate_repo_url, verify_staged_plugin,
};
pub(crate) use remote::{exec_binary_with_timeout, run_mcp_smoke_check};
pub use state::{
    apply_node_command_to_hooks_config, apply_tool_loading_to_mcp_config, clear_skipped_version,
    consume_snapshot_update_notice, parse_auto_update_mode, parse_tool_loading_mode,
    parse_tool_profile, parse_update_channel, read_installed_version, read_update_state,
    read_updater_config, resolve_updater_settings, should_trigger_background_check,
    skip_update_version, write_update_state, write_updater_config,
};
pub use types::{
    AutoUpdateMode, ChecksumVerifyResult, ChecksumsAssetResult, DEFAULT_CHECK_INTERVAL_HOURS,
    DEFAULT_GITHUB_SLUG, DEFAULT_REPO_URL, EAGER_MCP_TOOLS, EnvMap, InstallKind, LOCK_STALE_MS,
    ParsedSha256Sums, RemoteVersionInfo, RemoteVersionSource, ResolvedUpdaterSettings, SemverTag,
    SkipUpdateResult, StagedVerifyResult, ToolLoadingMode, ToolProfile, UPDATER_OPTIONAL_FILES,
    UPDATER_RUNTIME_FILES, UpdateChannel, UpdateRunOptions, UpdateRunResult, UpdateRunStatus,
    UpdateState, UpdateStatePatch, UpdaterConfig, UpdaterPaths,
};

#[must_use]
pub fn current_env() -> EnvMap {
    std::env::vars().collect()
}

pub(super) fn has_control_chars(value: &str) -> bool {
    value.contains('\0') || value.contains('\r') || value.contains('\n')
}

pub(super) fn get_env<'a>(env: &'a EnvMap, key: &str) -> Option<&'a str> {
    if let Some(val) = env.get(key) {
        return Some(val.as_str());
    }
    if cfg!(windows) {
        for (k, v) in env {
            if k.eq_ignore_ascii_case(key) {
                return Some(v.as_str());
            }
        }
    }
    None
}

pub(super) fn now_epoch_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    u64::try_from(millis).unwrap_or(u64::MAX)
}

pub(super) fn now_iso() -> String {
    let now = Timestamp::now();
    let ts = Timestamp::from_millisecond(now.as_millisecond()).unwrap_or(now);
    format!("{ts:.3}")
}

pub(crate) fn get_home_dir(env: &EnvMap) -> PathBuf {
    if cfg!(windows) {
        if let Some(profile) = get_env(env, "USERPROFILE").map(str::trim)
            && !profile.is_empty()
        {
            return PathBuf::from(profile);
        }
        if let (Some(drive), Some(path)) = (get_env(env, "HOMEDRIVE"), get_env(env, "HOMEPATH")) {
            let combined = format!("{drive}{path}");
            let trimmed = combined.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        if let Some(home) = get_env(env, "HOME").map(str::trim)
            && !home.is_empty()
        {
            return PathBuf::from(home);
        }
    } else {
        if let Some(home) = env.get("HOME").map(String::as_str).map(str::trim)
            && !home.is_empty()
        {
            return PathBuf::from(home);
        }
        if let Some(profile) = env.get("USERPROFILE").map(String::as_str).map(str::trim)
            && !profile.is_empty()
        {
            return PathBuf::from(profile);
        }
    }
    home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn canonicalize_path_for_state_key(target_path: &Path) -> String {
    let resolved = resolve_path(&target_path.to_string_lossy(), None);
    let mut tail: Vec<String> = Vec::new();
    let mut cur = resolved.as_path();
    let mut canonical = resolved.clone();

    loop {
        match fs::canonicalize(cur) {
            Ok(real) => {
                let mut joined = real;
                for part in tail.iter().rev() {
                    joined.push(part);
                }
                canonical = joined;
                break;
            }
            Err(err) => {
                let kind = err.kind();
                if kind != std::io::ErrorKind::NotFound && kind != std::io::ErrorKind::NotADirectory
                {
                    canonical.clone_from(&resolved);
                    break;
                }
                let Some(parent) = cur.parent() else {
                    canonical.clone_from(&resolved);
                    break;
                };
                if parent == cur {
                    canonical.clone_from(&resolved);
                    break;
                }
                if let Some(name) = cur.file_name() {
                    tail.push(name.to_string_lossy().into_owned());
                }
                cur = parent;
            }
        }
    }

    let normalized = resolve_path(&canonical.to_string_lossy(), None)
        .to_string_lossy()
        .into_owned();
    if cfg!(any(windows, target_os = "macos")) {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

pub(crate) fn get_updater_paths(env: &EnvMap, plugin_dir: Option<&Path>) -> UpdaterPaths {
    let custom = get_env(env, "AGY_FAST_CACHE_DIR")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cache_dir = if let Some(dir) = custom {
        resolve_path(dir, None)
    } else {
        get_home_dir(env)
            .join(".gemini")
            .join("cache")
            .join("agy-fast")
    };

    let mut state_dir = cache_dir.clone();
    if custom.is_none()
        && let Some(pdir) = plugin_dir
        && !pdir.to_string_lossy().trim().is_empty()
    {
        let default_global = get_home_dir(env)
            .join(".gemini")
            .join("config")
            .join("plugins")
            .join("agy-fast");
        let canon_plugin = canonicalize_path_for_state_key(pdir);
        let canon_default = canonicalize_path_for_state_key(&default_global);
        if canon_plugin != canon_default {
            let digest = hex::encode(Sha256::digest(canon_plugin.as_bytes()));
            let install_key = digest.get(..16).unwrap_or(&digest);
            state_dir = cache_dir.join("installs").join(install_key);
        }
    }

    UpdaterPaths {
        state_file: state_dir.join("update-state.json"),
        config_file: cache_dir.join("config.json"),
        lock_file: state_dir.join("update.lock"),
        cache_dir,
    }
}
