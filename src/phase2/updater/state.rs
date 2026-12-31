use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jiff::Timestamp;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::phase2::installer::{is_safe_owned_entry, lstat_safe, write_bytes_atomically};
use crate::utils::fs_utils::{
    create_strict_dir_0700, is_native_rust_plugin_install, read_regular_file_nofollow_bounded,
};
use crate::utils::rules_profile::{RulesProfile, parse_rules_profile};

use super::checksum::{compare_semver, parse_semver};
use super::remote::{detect_install_kind, extract_github_slug};
use super::types::{
    AutoUpdateMode, DEFAULT_CHECK_INTERVAL_HOURS, DEFAULT_GITHUB_SLUG, DEFAULT_REPO_URL, EnvMap,
    InstallKind, NATIVE_RELEASES_URL, ResolvedUpdaterSettings, SkipUpdateResult, ToolLoadingMode,
    ToolProfile, UpdateChannel, UpdateState, UpdateStatePatch, UpdaterConfig,
};
use super::{
    UpdateLockGuard, UpdaterPaths, acquire_lock, acquire_lock_for_paths, get_env,
    get_updater_paths, homebrew, is_global_plugin_dir,
};

const MAX_UPDATER_JSON_BYTES: u64 = 1024 * 1024;
/// A shorter check interval also shortens the pause.
const MAX_ATTEMPT_PAUSE_MS: i64 = 5 * 60 * 1000;
/// Another process holds the state or config lock only while it replaces one small file, but a
/// busy disk can make that slow.
const STATE_LOCK_WAIT: Duration = Duration::from_secs(10);
/// The host ends a session start after 5 seconds, and the hook can write twice.
const HOOK_STATE_LOCK_WAIT: Duration = Duration::from_millis(500);
const LOCK_BACKOFF_MS: &[u64] = &[1, 2, 5, 10];
/// A turn is lost only when someone deletes the lock file during it, which does not go on for long.
const MAX_TURNS: usize = 5;

#[must_use]
pub fn parse_auto_update_mode(raw: &str) -> Option<AutoUpdateMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" | "on" | "1" | "true" => Some(AutoUpdateMode::Auto),
        "notify" | "check" => Some(AutoUpdateMode::Notify),
        "off" | "0" | "false" | "disabled" => Some(AutoUpdateMode::Off),
        _ => None,
    }
}

#[must_use]
pub fn parse_update_channel(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "release" | "stable" => Some("release"),
        "main" | "nightly" | "edge" => Some("main"),
        _ => None,
    }
}

#[must_use]
pub fn parse_tool_loading_mode(raw: &str) -> Option<ToolLoadingMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "eager" => Some(ToolLoadingMode::Eager),
        "lazy" => Some(ToolLoadingMode::Lazy),
        _ => None,
    }
}

#[must_use]
pub fn parse_tool_profile(raw: &str) -> Option<ToolProfile> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "full" => Some(ToolProfile::Full),
        "readonly" => Some(ToolProfile::Readonly),
        "minimal" => Some(ToolProfile::Minimal),
        _ => None,
    }
}

pub(crate) fn read_json_map(file_path: &Path, require_owner: bool) -> Option<Map<String, Value>> {
    let bytes =
        read_regular_file_nofollow_bounded(file_path, MAX_UPDATER_JSON_BYTES, require_owner)
            .ok()?;
    let raw = std::str::from_utf8(&bytes).ok()?;
    match serde_json::from_str::<Value>(raw.strip_prefix('\u{feff}').unwrap_or(raw)).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

pub(super) fn ensure_private_cache_dir(dir: &Path) -> Result<PathBuf, String> {
    create_strict_dir_0700(dir, &[dir.to_path_buf()]).ok_or_else(|| {
        format!(
            "Refusing to access unsafe or non-owned cache directory: {}",
            dir.display()
        )
    })
}

pub(super) fn ensure_updater_state_dir(
    paths: &UpdaterPaths,
    dir: &Path,
) -> Result<PathBuf, String> {
    if let Some(installs_dir) = paths.default_installs_parent() {
        // Tighten a pre-existing `installs/` parent too; `create_strict_dir_0700` only chmods its target.
        let parent_strict = [paths.cache_dir.clone(), installs_dir.to_path_buf()];
        create_strict_dir_0700(installs_dir, &parent_strict).ok_or_else(|| {
            format!(
                "Refusing to access unsafe or non-owned cache directory: {}",
                installs_dir.display()
            )
        })?;
        let state_strict = [
            paths.cache_dir.clone(),
            installs_dir.to_path_buf(),
            dir.to_path_buf(),
        ];
        return create_strict_dir_0700(dir, &state_strict).ok_or_else(|| {
            format!(
                "Refusing to access unsafe or non-owned cache directory: {}",
                dir.display()
            )
        });
    }
    ensure_private_cache_dir(dir)
}

fn write_private_json_with_dir<T: Serialize>(
    file_path: &Path,
    data: &T,
    ensure_dir: impl FnOnce(&Path) -> Result<PathBuf, String>,
) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(data).map_err(|e| e.to_string())?;
    text.push('\n');
    if u64::try_from(text.len()).unwrap_or(u64::MAX) > MAX_UPDATER_JSON_BYTES {
        return Err(format!(
            "Refusing to write {}: exceeds {MAX_UPDATER_JSON_BYTES} bytes",
            file_path.display()
        ));
    }
    let parent = file_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let _ = ensure_dir(parent)?;
    write_bytes_atomically(file_path, text.as_bytes(), 0o600, true)
}

fn write_private_json<T: Serialize>(file_path: &Path, data: &T) -> Result<(), String> {
    write_private_json_with_dir(file_path, data, ensure_private_cache_dir)
}

fn config_from_map(m: &Map<String, Value>) -> UpdaterConfig {
    let gs = |k: &str| m.get(k).and_then(Value::as_str).map(str::to_string);
    UpdaterConfig {
        auto_update: m.get("autoUpdate").cloned(),
        check_interval_hours: m.get("checkIntervalHours").and_then(Value::as_f64),
        channel: gs("channel"),
        repo_url: gs("repoUrl"),
        edits_format: gs("editsFormat"),
        tool_loading: gs("toolLoading"),
        tool_profile: gs("toolProfile"),
        rules_profile: gs("rulesProfile"),
    }
}

#[must_use]
pub fn read_updater_config(env: &EnvMap) -> UpdaterConfig {
    read_json_map(&get_updater_paths(env, None).config_file, true)
        .map_or_default(|m| config_from_map(&m))
}

pub(crate) fn write_updater_config_map(
    patch: &Map<String, Value>,
    delete_keys: &[&str],
    env: &EnvMap,
) -> Result<(PathBuf, Map<String, Value>), String> {
    let paths = get_updater_paths(env, None);
    let dir = &paths.cache_dir;
    let mut owned = vec![dir.clone()];
    if get_env(env, "AGY_FAST_CACHE_DIR").is_none_or(|s| s.trim().is_empty())
        && let Some(p) = dir.parent()
    {
        owned.insert(0, p.to_path_buf());
    }
    create_strict_dir_0700(dir, &owned)
        .ok_or_else(|| format!("Refusing to write unsafe cache dir: {}", dir.display()))?;
    let map = change_config_map(&paths, |map| {
        for (k, v) in patch {
            if v.is_null() {
                map.shift_remove(k);
            } else {
                map.insert(k.clone(), v.clone());
            }
        }
        for k in delete_keys {
            map.shift_remove(*k);
        }
    })?;
    Ok((paths.config_file, map))
}

fn read_config_for_change(cfg_file: &Path) -> Result<Map<String, Value>, String> {
    if let Some(st) = lstat_safe(cfg_file)
        && !is_safe_owned_entry(&st, "file")
    {
        return Err(format!(
            "Refusing to overwrite unsafe config file: {}",
            cfg_file.display()
        ));
    }
    match read_regular_file_nofollow_bounded(cfg_file, MAX_UPDATER_JSON_BYTES, true) {
        Ok(b) => Ok(std::str::from_utf8(&b)
            .ok()
            .and_then(|s| {
                serde_json::from_str::<Value>(s.strip_prefix('\u{feff}').unwrap_or(s)).ok()
            })
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!(
            "Refusing to read unsafe or oversized config {}: {e}",
            cfg_file.display()
        )),
    }
}

/// Reads, edits and writes `config.json` in one turn, and starts again when the lock file was
/// deleted meanwhile, because another process can then have a turn too.
///
/// `config.lock` is strictly a leaf lock (never held across `state.lock` or `update.lock`), so this
/// cannot deadlock.
fn change_config_map(
    paths: &UpdaterPaths,
    mut edit: impl FnMut(&mut Map<String, Value>),
) -> Result<Map<String, Value>, String> {
    for _ in 0..MAX_TURNS {
        let turn = lock_config(paths, STATE_LOCK_WAIT)?;
        let mut map = read_config_for_change(&paths.config_file)?;
        edit(&mut map);
        if turn.is_current() {
            write_private_json(&paths.config_file, &map)?;
            return Ok(map);
        }
    }
    Err(lost_turns(&paths.config_file))
}

fn lost_turns(file: &Path) -> String {
    format!(
        "The lock of {} was deleted again and again, so nothing was saved. Try again.",
        file.display()
    )
}

pub fn write_updater_config(
    patch: &Map<String, Value>,
    env: &EnvMap,
) -> Result<UpdaterConfig, String> {
    let (_, m) = write_updater_config_map(patch, &[], env)?;
    Ok(config_from_map(&m))
}

#[must_use]
pub fn read_update_state(env: &EnvMap, plugin_dir: Option<&Path>) -> UpdateState {
    read_state_file(&get_updater_paths(env, plugin_dir).state_file)
}

fn read_state_file(path: &Path) -> UpdateState {
    read_json_map(path, true).map_or_default(|m| UpdateState::from_json_map(&m))
}

fn acquire_file_lock_with_backoff(
    target_file: &Path,
    wait: Duration,
    mut try_lock: impl FnMut() -> Result<Option<UpdateLockGuard>, String>,
) -> Result<UpdateLockGuard, String> {
    let deadline = Instant::now() + wait;
    let mut step = 0usize;
    loop {
        if let Some(guard) = try_lock()? {
            return Ok(guard);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "Another agy-fast process still changes {}. Try again.",
                target_file.display()
            ));
        }
        let delay = Duration::from_millis(LOCK_BACKOFF_MS[step.min(LOCK_BACKOFF_MS.len() - 1)])
            .min(remaining);
        step = step.saturating_add(1);
        std::thread::sleep(delay);
    }
}

/// Waits for the turn of this process to change `config.json`.
///
/// # Errors
///
/// Fails when another process still holds `config.lock` after `wait`, or when the lock file is
/// not usable.
fn lock_config(paths: &UpdaterPaths, wait: Duration) -> Result<UpdateLockGuard, String> {
    let lock_path = paths.config_file.with_extension("lock");
    // Each attempt prepares the directory, because it can be deleted during the wait.
    acquire_file_lock_with_backoff(&paths.config_file, wait, || acquire_lock(&lock_path))
}

/// Waits for the turn of this process to change the state in `file`.
///
/// # Errors
///
/// Fails when another process still has the lock after `wait`, or when the lock file is not usable.
/// A write without a turn could lose the change of another process.
fn lock_state(paths: &UpdaterPaths, wait: Duration) -> Result<UpdateLockGuard, String> {
    let lock_path = paths.state_file.with_extension("lock");
    // Each attempt prepares the directory, because it can be deleted during the wait.
    acquire_file_lock_with_backoff(&paths.state_file, wait, || {
        acquire_lock_for_paths(paths, &lock_path)
    })
}

/// Returns the state, which no other process can change until the caller drops the guard.
pub(crate) fn hold_update_state(
    env: &EnvMap,
    plugin_dir: Option<&Path>,
) -> Result<(UpdateLockGuard, UpdateState), String> {
    let paths = get_updater_paths(env, plugin_dir);
    let turn = lock_state(&paths, STATE_LOCK_WAIT)?;
    Ok((turn, read_state_file(&paths.state_file)))
}

/// Changes the state file. Processes take turns, so that none writes back an old copy and loses
/// what another one has just saved, for example a release that the user skipped.
pub fn write_update_state(
    patch: UpdateStatePatch,
    env: &EnvMap,
    plugin_dir: Option<&Path>,
) -> Result<UpdateState, String> {
    write_state_within(STATE_LOCK_WAIT, patch, env, plugin_dir)
}

/// The same for a session start, which cannot wait long. A change that fails here comes back at the
/// next session start, so a notice can appear twice but does not get lost.
fn write_update_state_from_hook(
    patch: UpdateStatePatch,
    env: &EnvMap,
    plugin_dir: Option<&Path>,
) -> Result<UpdateState, String> {
    write_state_within(HOOK_STATE_LOCK_WAIT, patch, env, plugin_dir)
}

fn write_state_within(
    wait: Duration,
    patch: UpdateStatePatch,
    env: &EnvMap,
    plugin_dir: Option<&Path>,
) -> Result<UpdateState, String> {
    change_state_within(wait, env, plugin_dir, move |_| Some(patch.clone())).map(|(state, _)| state)
}

/// The same for a change that depends on what is saved. `decide` sees the state after this process
/// has its turn, so a choice that the user has just saved counts. It runs again when the turn is
/// lost.
pub(crate) fn change_update_state(
    env: &EnvMap,
    plugin_dir: Option<&Path>,
    decide: impl FnMut(&UpdateState) -> Option<UpdateStatePatch>,
) -> Result<(), String> {
    change_state_within(STATE_LOCK_WAIT, env, plugin_dir, decide).map(drop)
}

/// Returns the state and whether `decide` changed it.
fn change_state_within(
    wait: Duration,
    env: &EnvMap,
    plugin_dir: Option<&Path>,
    mut decide: impl FnMut(&UpdateState) -> Option<UpdateStatePatch>,
) -> Result<(UpdateState, bool), String> {
    let paths = get_updater_paths(env, plugin_dir);
    let deadline = Instant::now() + wait;
    for _ in 0..MAX_TURNS {
        let turn = lock_state(&paths, deadline.saturating_duration_since(Instant::now()))?;
        // A link in `plugin_dir` can change, so the path is resolved only once.
        let mut merged = read_state_file(&paths.state_file);
        let Some(patch) = decide(&merged) else {
            return Ok((merged, false));
        };
        patch.apply_to(&mut merged);
        // Another process can have a turn too when the lock file was deleted meanwhile.
        if turn.is_current() {
            write_private_json_with_dir(&paths.state_file, &merged, |dir| {
                ensure_updater_state_dir(&paths, dir)
            })?;
            return Ok((merged, true));
        }
    }
    Err(lost_turns(&paths.state_file))
}

pub fn skip_update_version(
    raw: &str,
    env: &EnvMap,
    pdir: Option<&Path>,
) -> Result<SkipUpdateResult, String> {
    let Some((a, b, c)) = parse_semver(raw) else {
        return Err(format!(
            "Invalid version '{raw}'. Expected semver like 0.3.1 or v0.3.1."
        ));
    };
    let version = format!("{a}.{b}.{c}");
    let p = UpdateStatePatch {
        skipped_version: Some(Some(version.clone())),
        notified_available_version: Some(Some(version.clone())),
        ..Default::default()
    };
    Ok(SkipUpdateResult {
        version,
        state: write_update_state(p, env, pdir)?,
    })
}

pub fn clear_skipped_version(env: &EnvMap, pdir: Option<&Path>) -> Result<UpdateState, String> {
    let p = UpdateStatePatch {
        skipped_version: Some(None),
        notified_available_version: Some(None),
        ..Default::default()
    };
    write_update_state(p, env, pdir)
}

pub fn resolve_updater_settings(env: &EnvMap) -> ResolvedUpdaterSettings {
    let cfg = read_updater_config(env);
    let cfg_mode = match cfg.auto_update.as_ref() {
        Some(Value::Bool(true)) => Some(AutoUpdateMode::Auto),
        Some(Value::Bool(false)) => Some(AutoUpdateMode::Off),
        Some(Value::String(s)) => parse_auto_update_mode(s),
        _ => None,
    };
    let hours = get_env(env, "AGY_FAST_UPDATE_INTERVAL_HOURS")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|h| h.is_finite() && *h >= 0.01)
        .or(cfg
            .check_interval_hours
            .filter(|h| h.is_finite() && *h >= 0.01))
        .unwrap_or(DEFAULT_CHECK_INTERVAL_HOURS)
        .clamp(0.01, 720.0);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to [0.01, 720.0]"
    )]
    let check_interval_ms = (hours * 3_600_000.0).round() as u64;
    let repo_url = get_env(env, "AGY_FAST_REPO")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            cfg.repo_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(DEFAULT_REPO_URL)
        .to_string();
    ResolvedUpdaterSettings {
        mode: get_env(env, "AGY_FAST_AUTO_UPDATE")
            .and_then(parse_auto_update_mode)
            .or(cfg_mode)
            .unwrap_or(AutoUpdateMode::Auto),
        check_interval_hours: hours,
        check_interval_ms,
        channel: get_env(env, "AGY_FAST_UPDATE_CHANNEL")
            .and_then(UpdateChannel::from_str_opt)
            .or_else(|| cfg.channel.as_deref().and_then(UpdateChannel::from_str_opt))
            .unwrap_or(UpdateChannel::Release),
        repo_url,
        tool_loading: get_env(env, "AGY_FAST_TOOL_LOADING")
            .and_then(parse_tool_loading_mode)
            .or_else(|| {
                cfg.tool_loading
                    .as_deref()
                    .and_then(parse_tool_loading_mode)
            })
            .unwrap_or(ToolLoadingMode::Eager),
        tool_profile: get_env(env, "AGY_FAST_PROFILE")
            .and_then(parse_tool_profile)
            .or_else(|| cfg.tool_profile.as_deref().and_then(parse_tool_profile))
            .unwrap_or(ToolProfile::Full),
        rules_profile: parse_rules_profile(get_env(env, "AGY_FAST_RULES_PROFILE"))
            .or_else(|| parse_rules_profile(cfg.rules_profile.as_deref()))
            .unwrap_or(RulesProfile::Default),
    }
}

#[must_use]
pub fn read_installed_version(plugin_dir: &Path) -> String {
    read_json_map(&plugin_dir.join("plugin.json"), false)
        .and_then(|m| {
            m.get("version")?
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "0.0.0".into())
}

/// Records an attempt when a session start must look for a release now. Only a session start that
/// gets `true` may start the updater.
///
/// Of several session starts at the same time, one gets `true`. Without the record, every session
/// start would try again, so a failed write gives `false`.
#[must_use]
pub fn claim_background_check(
    settings: &ResolvedUpdaterSettings,
    plugin_dir: &Path,
    current_version: &str,
    env: &EnvMap,
) -> bool {
    let decide = |state: &UpdateState| {
        let now = Timestamp::now();
        due_background_check(state, settings, plugin_dir, current_version, env, now)
    };
    // Most session starts have nothing to do and need no lock.
    decide(&read_update_state(env, Some(plugin_dir))).is_some()
        && change_state_within(HOOK_STATE_LOCK_WAIT, env, Some(plugin_dir), decide)
            .is_ok_and(|(_, claimed)| claimed)
}

/// Records that a check looks at the new Homebrew release, which ends its early check.
///
/// The updater does this when it starts to work. A session start cannot do it, because the updater
/// can fail to start or can find another one at work.
pub(super) fn record_homebrew_check(
    settings: &ResolvedUpdaterSettings,
    plugin_dir: &Path,
    current_version: &str,
    env: &EnvMap,
) -> Result<(), String> {
    change_update_state(env, Some(plugin_dir), |state| {
        new_homebrew_release(state, settings, plugin_dir, current_version, env).map(|version| {
            UpdateStatePatch {
                homebrew_checked_version: Some(Some(version)),
                ..UpdateStatePatch::default()
            }
        })
    })
}

/// Decides whether a session start must look for a release now, and returns what to record first.
///
/// A new Homebrew release ends the check interval early, but not the pause between two attempts.
#[must_use]
pub fn due_background_check(
    state: &UpdateState,
    settings: &ResolvedUpdaterSettings,
    plugin_dir: &Path,
    current_version: &str,
    env: &EnvMap,
    now: Timestamp,
) -> Option<UpdateStatePatch> {
    let now_ms = now.as_millisecond();
    let interval_ms = i64::try_from(settings.check_interval_ms).unwrap_or(i64::MAX);
    let within = |ts: Option<&str>, lim: i64| {
        ts.and_then(|s| s.trim().parse::<Timestamp>().ok())
            .is_some_and(|t| now_ms.saturating_sub(t.as_millisecond()) < lim)
    };
    if settings.mode == AutoUpdateMode::Off
        || within(
            state.last_check_attempt_at.as_deref(),
            interval_ms.min(MAX_ATTEMPT_PAUSE_MS),
        )
    {
        return None;
    }
    if within(state.last_check_at.as_deref(), interval_ms)
        && new_homebrew_release(state, settings, plugin_dir, current_version, env).is_none()
    {
        return None;
    }
    let at = Timestamp::from_millisecond(now_ms).unwrap_or(now);
    Some(UpdateStatePatch {
        last_check_attempt_at: Some(Some(format!("{at:.3}"))),
        ..UpdateStatePatch::default()
    })
}

/// The release that Homebrew has and that no check has looked at yet.
///
/// Each Homebrew release gets one early check. The result can be an update, a notice, a release
/// that the user skipped or an error. After that, the normal interval applies again, so sessions
/// do not use up the few requests that GitHub allows without a login.
fn new_homebrew_release(
    state: &UpdateState,
    settings: &ResolvedUpdaterSettings,
    plugin_dir: &Path,
    current_version: &str,
    env: &EnvMap,
) -> Option<String> {
    let is_our_release = settings.channel == UpdateChannel::Release
        && extract_github_slug(&settings.repo_url)
            .is_some_and(|slug| slug.eq_ignore_ascii_case(DEFAULT_GITHUB_SLUG));
    if !is_our_release {
        return None;
    }
    let version = homebrew::installed_version(env)?;
    let newer_than = |other: &str| compare_semver(&version, other) == Ordering::Greater;
    let is_new = newer_than(current_version)
        && state
            .homebrew_checked_version
            .as_deref()
            .is_none_or(newer_than)
        && !state
            .skipped_version
            .as_deref()
            .is_some_and(|s| ver_eq(s, &version));
    // The updater can replace copied native bundles and provably clean git clones.
    let replaceable = match detect_install_kind(plugin_dir, env) {
        InstallKind::Copied => is_native_rust_plugin_install(plugin_dir),
        InstallKind::GitClone => true,
        InstallKind::GitDirty | InstallKind::Symlink | InstallKind::DevSource => false,
    };
    (is_new && replaceable).then_some(version)
}

pub(crate) fn ver_eq(a: &str, b: &str) -> bool {
    a == b || compare_semver(a, b) == Ordering::Equal
}

fn manual_update_guidance(plugin_dir: &Path, kind: InstallKind, env: &EnvMap) -> String {
    let script = if cfg!(windows) {
        "scripts/install.ps1"
    } else {
        "scripts/install.sh"
    };
    match kind {
        InstallKind::GitDirty | InstallKind::DevSource => {
            let remove = if is_global_plugin_dir(plugin_dir, env) {
                format!(
                    "Move {} away or run `agy plugin uninstall agy-fast`",
                    plugin_dir.display()
                )
            } else {
                format!("Move {} away", plugin_dir.display())
            };
            format!(
                "{remove}, then reinstall via `{script}` or GitHub Releases ({NATIVE_RELEASES_URL})"
            )
        }
        InstallKind::Symlink => format!(
            "Update the linked checkout directly, or replace the symlink via `{script}` / GitHub Releases ({NATIVE_RELEASES_URL})"
        ),
        InstallKind::Copied | InstallKind::GitClone => format!(
            "Update via GitHub Releases ({NATIVE_RELEASES_URL}) or reinstall via `{script}`"
        ),
    }
}

pub fn consume_snapshot_update_notice(
    plugin_dir: &Path,
    cur_ver: &str,
    env: &EnvMap,
) -> Option<String> {
    let st = read_update_state(env, Some(plugin_dir));
    if let (Some(app), Some(from)) = (
        st.last_applied_version.as_deref(),
        st.last_applied_from.as_deref(),
    ) && ver_eq(app, cur_ver)
        && (from == "git-clone" || from.starts_with("git-clone:") || !ver_eq(from, cur_ver))
        && !st
            .notified_applied_version
            .as_deref()
            .is_some_and(|n| ver_eq(n, cur_ver))
    {
        let _ = write_update_state_from_hook(
            UpdateStatePatch {
                notified_applied_version: Some(Some(cur_ver.into())),
                ..Default::default()
            },
            env,
            Some(plugin_dir),
        );
        if from == "git-clone" {
            return Some(format!(
                "[agy-fast] Converted git clone to native bundle v{cur_ver} (rules/hooks active now; reload Desktop/IDE window if MCP was already running)."
            ));
        }
        if let Some(prev_ver) = from.strip_prefix("git-clone:") {
            return Some(format!(
                "[agy-fast] Auto-updated v{prev_ver} -> v{cur_ver} and converted git clone to native bundle (rules/hooks active now; reload Desktop/IDE window if MCP was already running)."
            ));
        }
        return Some(format!(
            "[agy-fast] Auto-updated v{from} -> v{cur_ver} (rules/hooks active now; reload Desktop/IDE window if MCP was already running)."
        ));
    }
    if let Some(ver) = st.available_version.as_deref() {
        let avail_kind = st
            .available_install_kind
            .unwrap_or_else(|| detect_install_kind(plugin_dir, env));
        let same_ver_clone_convert = avail_kind == InstallKind::GitClone
            && compare_semver(ver, cur_ver) == Ordering::Equal
            && !crate::phase2::installer::native_binary_path(plugin_dir).is_file()
            && detect_install_kind(plugin_dir, env) == InstallKind::GitClone;
        if (compare_semver(ver, cur_ver) != Ordering::Greater && !same_ver_clone_convert)
            || st
                .skipped_version
                .as_deref()
                .is_some_and(|s| ver_eq(s, ver))
            || st
                .notified_available_version
                .as_deref()
                .is_some_and(|n| ver_eq(n, ver))
        {
            return None;
        }
        let _ = write_update_state_from_hook(
            UpdateStatePatch {
                notified_available_version: Some(Some(ver.into())),
                ..Default::default()
            },
            env,
            Some(plugin_dir),
        );
        let auto_ok = match avail_kind {
            InstallKind::Copied => is_native_rust_plugin_install(plugin_dir),
            InstallKind::GitClone => is_global_plugin_dir(plugin_dir, env),
            InstallKind::GitDirty | InstallKind::DevSource | InstallKind::Symlink => false,
        } && !st.available_reason.as_deref().is_some_and(|r| {
            r.contains("manual update required")
                || r.contains("custom target git clone")
                || r.contains("project git clone")
                || r.contains("non-global git clone")
        });
        let reason = st
            .available_reason
            .as_deref()
            .filter(|r| !r.is_empty())
            .map_or_else(String::new, |r| format!(" ({r})"));
        let url = st
            .available_release_url
            .as_deref()
            .filter(|u| !u.is_empty())
            .map_or_else(String::new, |u| format!(" | {u}"));
        let header = if same_ver_clone_convert {
            format!("[agy-fast] Native bundle conversion available: v{ver}{reason}.")
        } else {
            format!("[agy-fast] Update available: v{cur_ver} -> v{ver}{reason}.")
        };
        return Some(if auto_ok {
            format!("{header} Run: agy-fast update --prompt (or --skip-version {ver}){url}")
        } else {
            format!(
                "{header} {}, or skip: agy-fast-mcp updater --skip-version {ver}{url}",
                manual_update_guidance(plugin_dir, avail_kind, env)
            )
        });
    }

    if let Some(commit) = st
        .available_commit
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        && st.last_applied_commit.as_deref() != Some(commit)
        && st.notified_available_commit.as_deref() != Some(commit)
    {
        let _ = write_update_state_from_hook(
            UpdateStatePatch {
                notified_available_commit: Some(Some(commit.into())),
                ..Default::default()
            },
            env,
            Some(plugin_dir),
        );
        let ref_label = st
            .available_ref
            .as_deref()
            .filter(|r| !r.is_empty())
            .unwrap_or("main");
        let short: String = commit.chars().take(7).collect();
        let reason = st
            .available_reason
            .as_deref()
            .filter(|r| !r.is_empty())
            .map_or_else(String::new, |r| format!(" ({r})"));
        let url = st
            .available_release_url
            .as_deref()
            .filter(|u| !u.is_empty())
            .map_or_else(String::new, |u| format!(" | {u}"));
        let commit_kind = st
            .available_install_kind
            .unwrap_or_else(|| detect_install_kind(plugin_dir, env));
        return Some(format!(
            "[agy-fast] Update available on {ref_label} ({short}){reason}. {}.{url}",
            manual_update_guidance(plugin_dir, commit_kind, env)
        ));
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_writer_without_its_turn_changes_nothing() -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let mut env = EnvMap::new();
        let text = home.path().to_string_lossy().into_owned();
        env.insert("HOME".into(), text.clone());
        env.insert("USERPROFILE".into(), text);
        skip_update_version("0.9.3", &env, None)?;
        let lock = get_updater_paths(&env, None)
            .state_file
            .with_extension("lock");
        let attempt = || UpdateStatePatch {
            last_check_attempt_at: Some(Some("now".into())),
            ..UpdateStatePatch::default()
        };
        let held = crate::phase2::updater::acquire_lock(&lock)?.ok_or("the lock is not free")?;
        let refused = write_state_within(Duration::from_millis(20), attempt(), &env, None);
        assert!(refused.is_err_and(|e| e.contains("Try again")));
        assert_eq!(read_update_state(&env, None).last_check_attempt_at, None);
        drop(held);
        let state = write_update_state(attempt(), &env, None)?;
        assert_eq!(state.last_check_attempt_at.as_deref(), Some("now"));
        assert_eq!(state.skipped_version.as_deref(), Some("0.9.3"));
        Ok(())
    }

    /// Someone deletes the cache during a turn, and another process saves something in a new turn.
    #[cfg(unix)]
    #[test]
    fn a_turn_whose_lock_file_was_deleted_does_not_overwrite_the_next_turn()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let mut env = EnvMap::new();
        let text = home.path().to_string_lossy().into_owned();
        env.insert("HOME".into(), text.clone());
        env.insert("USERPROFILE".into(), text);
        let paths = get_updater_paths(&env, None);
        let mut turns = 0;
        let mut other = Ok(());
        change_update_state(&env, None, |_| {
            turns += 1;
            if turns == 1 {
                other = std::fs::remove_dir_all(&paths.cache_dir)
                    .map_err(|e| e.to_string())
                    .and_then(|()| skip_update_version("0.9.3", &env, None).map(drop));
            }
            Some(UpdateStatePatch {
                last_check_at: Some(Some("now".into())),
                ..UpdateStatePatch::default()
            })
        })?;
        other?;
        let state = read_update_state(&env, None);
        assert_eq!(state.last_check_at.as_deref(), Some("now"));
        assert_eq!(state.skipped_version.as_deref(), Some("0.9.3"));
        assert_eq!(turns, 2);

        let mut turns = 0;
        let mut other = Ok(());
        change_config_map(&paths, |map| {
            turns += 1;
            if turns == 1 {
                let patch = Map::from_iter([("channel".to_owned(), Value::from("main"))]);
                other = std::fs::remove_dir_all(&paths.cache_dir)
                    .map_err(|e| e.to_string())
                    .and_then(|()| write_updater_config(&patch, &env).map(drop));
            }
            map.insert("toolProfile".into(), "full".into());
        })?;
        other?;
        let config = read_updater_config(&env);
        assert_eq!(config.channel.as_deref(), Some("main"));
        assert_eq!(config.tool_profile.as_deref(), Some("full"));
        assert_eq!(turns, 2);
        Ok(())
    }

    #[test]
    fn without_a_usable_lock_nothing_changes() -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let plugin = home.path().join(".gemini/config/plugins/agy-fast");
        let mut env = EnvMap::new();
        let text = home.path().to_string_lossy().into_owned();
        env.insert("HOME".into(), text.clone());
        env.insert("USERPROFILE".into(), text);
        env.insert("AGY_FAST_AUTO_UPDATE".into(), "auto".into());
        let settings = resolve_updater_settings(&env);
        let claim = || claim_background_check(&settings, &plugin, "0.9.2", &env);
        let lock = get_updater_paths(&env, Some(&plugin))
            .state_file
            .with_extension("lock");
        ensure_private_cache_dir(lock.parent().ok_or("no parent")?)?;
        std::fs::create_dir(&lock)?;
        assert!(!claim(), "every session start would check");
        let refused = skip_update_version("0.9.3", &env, Some(&plugin));
        assert!(refused.is_err_and(|e| e.contains("is not usable")));
        assert_eq!(
            read_update_state(&env, Some(&plugin)),
            UpdateState::default()
        );
        std::fs::remove_dir(&lock)?;
        assert!(claim(), "the check is due");
        assert!(!claim(), "one attempt was recorded");
        Ok(())
    }

    #[test]
    fn commit_only_update_notice_emits_once_per_commit() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().join("home");
        let plugin = home.join(".gemini/config/plugins/agy-fast");
        std::fs::create_dir_all(&plugin)?;
        let mut env = EnvMap::new();
        let home_str = home.to_string_lossy().into_owned();
        env.insert("HOME".into(), home_str.clone());
        env.insert("USERPROFILE".into(), home_str);

        let sha1 = "abcdef1234567890abcdef1234567890abcdef12";
        write_update_state(
            UpdateStatePatch {
                available_version: Some(None),
                available_ref: Some(Some("main".into())),
                available_commit: Some(Some(sha1.into())),
                ..Default::default()
            },
            &env,
            Some(&plugin),
        )?;
        let first = consume_snapshot_update_notice(&plugin, "0.7.0", &env);
        assert!(
            first
                .as_deref()
                .is_some_and(|m| m.contains("main (abcdef1)")),
            "expected main commit notice, got: {first:?}"
        );
        assert!(consume_snapshot_update_notice(&plugin, "0.7.0", &env).is_none());

        let sha2 = "1234567890abcdef1234567890abcdef12345678";
        write_update_state(
            UpdateStatePatch {
                available_commit: Some(Some(sha2.into())),
                ..Default::default()
            },
            &env,
            Some(&plugin),
        )?;
        let second = consume_snapshot_update_notice(&plugin, "0.7.0", &env);
        assert!(
            second
                .as_deref()
                .is_some_and(|m| m.contains("main (1234567)")),
            "expected updated commit notice, got: {second:?}"
        );
        Ok(())
    }
}
