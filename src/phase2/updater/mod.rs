//! Pure-Rust plugin updater: internal CLI dispatch, semver/tag-hijack checks, lock & state
//! persistence, bounded GitHub API access, and native release archive self-update.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use sha2::{Digest, Sha256};

use crate::phase2::installer::{
    canonicalize_entry_compare_path, canonicalize_existing_path, has_control_chars, to_compare_path,
};
use crate::utils::exec_utils::busy_retry::CommandBusyRetry;
use crate::utils::fs_utils::{home_dir, resolve_path};

mod apply;
mod checksum;
mod homebrew;
mod http;
mod remote;
pub(crate) mod state;
mod types;

pub use apply::run_plugin_update;
pub(crate) use apply::{
    PROMPT_HOLD, SKIPPED_BY_USER, UpdateLockGuard, acquire_lock, acquire_lock_for_paths, lock_dir,
};
pub use checksum::{
    compare_semver, detect_tag_hijack, normalize_commit_sha, parse_archive_checksums, parse_semver,
};
pub(crate) use checksum::{constant_time_eq, merge_known_tag_commits};
pub(crate) use http::percent_encode_component;
pub use http::{
    HttpBytesResponse, HttpClient, HttpPageResponse, HttpResponse, UreqHttpClient,
    validate_redirect_url,
};
pub(crate) use remote::is_clean_plugin_git_clone_with_env;
pub use remote::{
    build_github_compare_url, build_github_release_url, detect_install_kind, extract_github_slug,
    fetch_latest_remote_version, is_clean_plugin_git_clone, is_valid_repo_url_format,
    validate_repo_url,
};
pub(crate) use state::{change_update_state, hold_update_state, ver_eq};
pub use state::{
    claim_background_check, clear_skipped_version, consume_snapshot_update_notice,
    due_background_check, parse_auto_update_mode, parse_tool_loading_mode, parse_tool_profile,
    parse_update_channel, read_installed_version, read_update_state, read_updater_config,
    resolve_updater_settings, skip_update_version, write_update_state, write_updater_config,
};
pub use types::{
    AutoUpdateMode, DEFAULT_CHECK_INTERVAL_HOURS, DEFAULT_GITHUB_SLUG, DEFAULT_REPO_URL,
    EAGER_MCP_TOOLS, EnvMap, InstallKind, RemoteVersionInfo, RemoteVersionSource,
    ResolvedUpdaterSettings, SkipUpdateResult, ToolLoadingMode, ToolProfile, UpdateChannel,
    UpdateRunOptions, UpdateRunResult, UpdateRunStatus, UpdateState, UpdateStatePatch,
    UpdaterConfig, UpdaterPaths,
};

#[must_use]
pub fn current_env() -> EnvMap {
    std::env::vars().collect()
}

pub(super) fn get_env<'a>(env: &'a EnvMap, key: &str) -> Option<&'a str> {
    env.get(key).map(String::as_str).or_else(|| {
        cfg!(windows)
            .then(|| {
                env.iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(key))
                    .map(|(_, v)| v.as_str())
            })
            .flatten()
    })
}

pub(super) fn now_epoch_ms() -> u64 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    u64::try_from(ms).unwrap_or(u64::MAX)
}

pub(super) fn now_iso() -> String {
    let now = Timestamp::now();
    format!(
        "{:.3}",
        Timestamp::from_millisecond(now.as_millisecond()).unwrap_or(now)
    )
}

pub(crate) fn get_home_dir(env: &EnvMap) -> PathBuf {
    let keys = if cfg!(windows) {
        ["USERPROFILE", "HOME"]
    } else {
        ["HOME", "USERPROFILE"]
    };
    let pick = |k| {
        get_env(env, k)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    };
    if let Some(p) = pick(keys[0]) {
        return p;
    }
    if cfg!(windows)
        && let (Some(d), Some(p)) = (get_env(env, "HOMEDRIVE"), get_env(env, "HOMEPATH"))
    {
        let j = format!("{d}{p}");
        if !j.trim().is_empty() {
            return PathBuf::from(j.trim());
        }
    }
    pick(keys[1])
        .or_else(home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The updater files of the plugin whose files are in `plugin_dir`, also when that is a link.
pub(crate) fn get_updater_paths(env: &EnvMap, plugin_dir: Option<&Path>) -> UpdaterPaths {
    let real = |dir: &Path| to_compare_path(&canonicalize_existing_path(dir));
    let plugin = plugin_dir.filter(|dir| !dir.to_string_lossy().trim().is_empty());
    updater_paths(env, plugin, real)
}

/// The directory to lock for the files of the plugin at `plugin_dir`, also when that is a link.
///
/// `None` when it is the cache directory of any home. Nobody can delete that one and keep the
/// plugin. The Swarm rules also lock it, so an install that cleans them would wait for itself.
pub(crate) fn plugins_dir_of(paths: &UpdaterPaths, plugin_dir: &Path) -> Option<PathBuf> {
    let files = canonicalize_existing_path(plugin_dir);
    other_than_cache_dir(paths, files.parent()?)
}

/// The same for the directory entry `plugin_dir`, which can be a link.
pub(crate) fn entry_plugins_dir_of(paths: &UpdaterPaths, plugin_dir: &Path) -> Option<PathBuf> {
    other_than_cache_dir(paths, &canonicalize_existing_path(plugin_dir.parent()?))
}

fn other_than_cache_dir(paths: &UpdaterPaths, dir: &Path) -> Option<PathBuf> {
    // `AGY_FAST_CACHE_DIR` can have any name. Without it, every home has its cache here, also that
    // of `GEMINI_HOME` or of another profile, and neither of the two directories can be a link.
    let is_cache_dir = dir.ends_with("cache/agy-fast")
        || to_compare_path(dir) == to_compare_path(&canonicalize_existing_path(&paths.cache_dir));
    (!is_cache_dir).then(|| dir.to_path_buf())
}

/// The lock of the directory entry `plugin_dir`, for operations that replace the entry.
///
/// An entry can be a directory now and a link later, and must keep its lock.
pub(crate) fn entry_updater_paths(env: &EnvMap, plugin_dir: &Path) -> UpdaterPaths {
    updater_paths(env, Some(plugin_dir), canonicalize_entry_compare_path)
}

fn updater_paths(
    env: &EnvMap,
    plugin_dir: Option<&Path>,
    name: impl Fn(&Path) -> String,
) -> UpdaterPaths {
    let custom = get_env(env, "AGY_FAST_CACHE_DIR")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cache_dir = custom.map_or_else(
        || get_home_dir(env).join(".gemini/cache/agy-fast"),
        |d| resolve_path(d, None),
    );
    let mut state_dir = cache_dir.clone();
    if custom.is_none()
        && let Some(pdir) = plugin_dir
    {
        let def = get_home_dir(env).join(".gemini/config/plugins/agy-fast");
        let canon = name(pdir);
        if canon != name(&def) {
            let dig = hex::encode(Sha256::digest(canon.as_bytes()));
            let installs_dir = cache_dir.join("installs");
            state_dir = installs_dir.join(dig.get(..16).unwrap_or(&dig));
        }
    }
    UpdaterPaths {
        state_file: state_dir.join("update-state.json"),
        config_file: cache_dir.join("config.json"),
        lock_file: state_dir.join("update.lock"),
        cache_dir,
    }
}

fn matches_non_symlinked_global_layout(resolved: &Path, root: &Path, suffix: &[&str]) -> bool {
    let mut cur = resolved;
    for expected in suffix.iter().rev() {
        if crate::phase2::installer::lstat_safe(cur).is_some_and(|st| st.file_type().is_symlink()) {
            return false;
        }
        let Some(name) = cur.file_name().and_then(std::ffi::OsStr::to_str) else {
            return false;
        };
        let matched = if cfg!(any(target_os = "windows", target_os = "macos")) {
            name.eq_ignore_ascii_case(expected)
        } else {
            name == *expected
        };
        if !matched {
            return false;
        }
        let Some(parent) = cur.parent().filter(|p| *p != cur) else {
            return false;
        };
        cur = parent;
    }
    to_compare_path(&canonicalize_existing_path(cur))
        == to_compare_path(&canonicalize_existing_path(root))
}

pub(crate) fn is_global_plugin_dir(plugin_dir: &Path, env: &EnvMap) -> bool {
    let resolved = resolve_path(&plugin_dir.to_string_lossy(), None);
    let home_root = get_home_dir(env);
    if home_root.is_absolute()
        && matches_non_symlinked_global_layout(
            &resolved,
            &home_root,
            &[".gemini", "config", "plugins", "agy-fast"],
        )
    {
        return true;
    }
    get_env(env, "GEMINI_HOME")
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .is_some_and(|gh| {
            let gemini_root = resolve_path(gh, None);
            !crate::phase2::installer::lstat_safe(&gemini_root)
                .is_some_and(|st| st.file_type().is_symlink())
                && matches_non_symlinked_global_layout(
                    &resolved,
                    &gemini_root,
                    &["config", "plugins", "agy-fast"],
                )
        })
}

#[must_use]
pub fn spawn_background_update_check(plugin_dir: &Path, env: &EnvMap) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut cmd = Command::new(exe);
    cmd.args(["updater", "--background", "--plugin-dir"])
        .arg(plugin_dir)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000 | 0x0000_0008);
    }
    cmd.spawn_busy_retry().is_ok()
}

#[must_use]
fn emit_cli_err(bg: bool, json: bool, msg: &str) -> u8 {
    if !bg {
        if json {
            let p = serde_json::json!({ "status": "error", "error": msg, "message": msg });
            if let Ok(s) = serde_json::to_string_pretty(&p) {
                println!("{s}");
            }
        } else {
            eprintln!("Error: {msg}");
        }
    }
    u8::from(!bg)
}

#[optimize(size)]
pub fn run_updater_cli(args: &[String]) -> u8 {
    let mut pdir = std::env::current_exe()
        .ok()
        .and_then(|e| {
            let p = e.parent()?;
            Some(
                if p.join("plugin.json").exists() {
                    p
                } else {
                    p.parent().unwrap_or(p)
                }
                .to_path_buf(),
            )
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let json = args.iter().any(|a| a == "--json");
    let bg = args.iter().any(|a| a == "--background");
    let (mut check, mut force, mut clear_skip, mut skip_ver) =
        (false, false, false, None::<String>);
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let (f, eq) = a.split_once('=').map_or((a, None), |(k, v)| (k, Some(v)));
        let next = |idx: &mut usize| -> Result<String, String> {
            let raw = eq
                .or_else(|| {
                    *idx += 1;
                    args.get(*idx).map(String::as_str)
                })
                .ok_or_else(|| format!("Missing value for {f}"))?;
            let t = raw.trim();
            if t.is_empty() || has_control_chars(raw) || (eq.is_none() && t.starts_with('-')) {
                return Err(format!("Invalid or missing value for {f}"));
            }
            Ok(t.to_string())
        };
        match f {
            "--background" | "--json" => {}
            "--check" => check = true,
            "--force" => force = true,
            "--clear-skip" => clear_skip = true,
            "--plugin-dir" => match next(&mut i) {
                Ok(v) => pdir = resolve_path(&v, None),
                Err(e) => return emit_cli_err(bg, json, &e),
            },
            "--skip-version" => match next(&mut i) {
                Ok(v) => skip_ver = Some(v),
                Err(e) => return emit_cli_err(bg, json, &e),
            },
            _ => return emit_cli_err(bg, json, &format!("Unknown updater option: {a}")),
        }
        i += 1;
    }
    let env = current_env();
    if clear_skip {
        return match clear_skipped_version(&env, Some(&pdir)) {
            Ok(_) => {
                if json {
                    println!(r#"{{"status":"ok","cleared":true}}"#);
                } else {
                    println!("Cleared skipped agy-fast version preference.");
                }
                0
            }
            Err(e) => emit_cli_err(bg, json, &e),
        };
    }
    if let Some(sv) = &skip_ver {
        return match skip_update_version(sv, &env, Some(&pdir)) {
            Ok(sk) => {
                if json {
                    if let Ok(s) = serde_json::to_string_pretty(&sk) {
                        println!("{s}");
                    }
                } else {
                    println!("Skipped agy-fast v{}.", sk.version);
                }
                0
            }
            Err(e) => emit_cli_err(bg, json, &e),
        };
    }
    let is_custom_target = !is_global_plugin_dir(&pdir, &env);
    let res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: pdir,
        background: bg,
        check_only: check,
        force,
        is_custom_target,
        env: Some(&env),
        ..UpdateRunOptions::default()
    });
    if bg {
        return 0;
    }
    if json {
        if let Ok(s) = serde_json::to_string_pretty(&res) {
            println!("{s}");
        }
    } else {
        println!("{}", res.message);
    }
    u8::from(res.status == UpdateRunStatus::Error)
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    use super::{EnvMap, is_global_plugin_dir};

    #[test]
    fn unix_is_global_plugin_dir_rejects_leaf_symlink_with_trailing_separator()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().join("home");
        let real_target = tmp.path().join("workspace/.agents/plugins/agy-fast");
        fs::create_dir_all(&real_target)?;
        let global_link = home.join(".gemini/config/plugins/agy-fast");
        fs::create_dir_all(global_link.parent().ok_or("missing global plugin parent")?)?;
        symlink(&real_target, &global_link)?;

        let mut env = EnvMap::new();
        env.insert("HOME".into(), home.to_string_lossy().into_owned());
        env.insert("USERPROFILE".into(), home.to_string_lossy().into_owned());

        let with_slash = PathBuf::from(format!("{}/", global_link.display()));
        let with_dot = global_link.join(".");
        assert!(!is_global_plugin_dir(&global_link, &env));
        assert!(!is_global_plugin_dir(&with_slash, &env));
        assert!(!is_global_plugin_dir(&with_dot, &env));
        Ok(())
    }

    #[test]
    fn unix_is_global_plugin_dir_rejects_symlinked_global_parent_and_project_target()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().join("home");
        let project_plugins = tmp.path().join("workspace/.agents/plugins");
        let project_plugin = project_plugins.join("agy-fast");
        fs::create_dir_all(&project_plugin)?;

        let global_plugins = home.join(".gemini/config/plugins");
        fs::create_dir_all(global_plugins.parent().ok_or("missing config dir")?)?;
        symlink(&project_plugins, &global_plugins)?;

        let mut env = EnvMap::new();
        env.insert("HOME".into(), home.to_string_lossy().into_owned());
        env.insert("USERPROFILE".into(), home.to_string_lossy().into_owned());

        // Neither the project path nor the path reached through the symlinked global parent
        // may qualify as the global plugin directory.
        assert!(!is_global_plugin_dir(&project_plugin, &env));
        assert!(!is_global_plugin_dir(
            &global_plugins.join("agy-fast"),
            &env
        ));

        // Control: a non-symlinked global layout under GEMINI_HOME still qualifies, even if the
        // outer OS temp path contains symlinks (such as `/var` -> `/private/var` on macOS).
        let alt_gemini = tmp.path().join("alt-gemini");
        let alt_global = alt_gemini.join("config/plugins/agy-fast");
        fs::create_dir_all(&alt_global)?;
        env.insert(
            "GEMINI_HOME".into(),
            alt_gemini.to_string_lossy().into_owned(),
        );
        assert!(is_global_plugin_dir(&alt_global, &env));
        assert!(is_global_plugin_dir(&fs::canonicalize(&alt_global)?, &env));
        Ok(())
    }
}
