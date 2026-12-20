use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::utils::fs_utils::{
    create_strict_dir_0700, is_native_rust_plugin_install, read_regular_file_nofollow_bounded,
};
use crate::utils::rules_profile::{RulesProfile, parse_rules_profile};

use super::checksum::{compare_semver, parse_semver, short_sha};
use super::remote::detect_install_kind;
use super::types::{
    AutoUpdateMode, DEFAULT_CHECK_INTERVAL_HOURS, DEFAULT_REPO_URL, EnvMap, InstallKind,
    MAX_STAGED_FILE_BYTES, NATIVE_RELEASES_URL, POSIX_HOOK_END_SUFFIX, POSIX_HOOK_TAIL_MARKER,
    ResolvedUpdaterSettings, SkipUpdateResult, ToolLoadingMode, ToolProfile, UpdateChannel,
    UpdateState, UpdateStatePatch, UpdaterConfig,
};
use super::{get_env, get_home_dir, get_updater_paths, has_control_chars};

#[must_use]
pub fn parse_auto_update_mode(raw: &str) -> Option<AutoUpdateMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" | "on" | "1" | "true" => Some(AutoUpdateMode::Auto),
        "notify" | "check" => Some(AutoUpdateMode::Notify),
        "off" | "0" | "false" | "disabled" => Some(AutoUpdateMode::Off),
        _ => None,
    }
}

fn parse_auto_update_mode_value(raw: Option<&Value>) -> Option<AutoUpdateMode> {
    match raw? {
        Value::Bool(b) => Some(if *b {
            AutoUpdateMode::Auto
        } else {
            AutoUpdateMode::Off
        }),
        Value::String(s) => parse_auto_update_mode(s),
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

const MAX_UPDATER_JSON_BYTES: u64 = 1024 * 1024;

fn read_json_map_nofollow(
    file_path: &Path,
    require_current_user: bool,
) -> Option<serde_json::Map<String, Value>> {
    let bytes =
        read_regular_file_nofollow_bounded(file_path, MAX_UPDATER_JSON_BYTES, require_current_user)
            .ok()?;
    let raw = std::str::from_utf8(&bytes).ok()?;
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    match serde_json::from_str::<Value>(stripped).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

pub(super) fn read_json_object<T: for<'de> Deserialize<'de>>(file_path: &Path) -> Option<T> {
    let map = read_json_map_nofollow(file_path, false)?;
    serde_json::from_value(Value::Object(map)).ok()
}

pub(super) fn read_staged_json_map(
    file_path: &Path,
) -> Result<serde_json::Map<String, Value>, String> {
    let bytes = read_regular_file_nofollow_bounded(file_path, MAX_STAGED_FILE_BYTES, false)
        .map_err(|err| format!("Failed to read {}: {err}", file_path.display()))?;
    let raw = std::str::from_utf8(&bytes)
        .map_err(|err| format!("Invalid UTF-8 in {}: {err}", file_path.display()))?;
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    match serde_json::from_str::<Value>(stripped)
        .map_err(|err| format!("Invalid JSON in {}: {err}", file_path.display()))?
    {
        Value::Object(map) => Ok(map),
        _ => Err(format!(
            "{} must contain a JSON object",
            file_path.display()
        )),
    }
}

fn parse_updater_config_per_key(map: &serde_json::Map<String, Value>) -> UpdaterConfig {
    let opt_str = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_string);
    UpdaterConfig {
        auto_update: map
            .get("autoUpdate")
            .filter(|v| v.is_string() || v.is_boolean())
            .cloned(),
        check_interval_hours: map
            .get("checkIntervalHours")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite()),
        channel: opt_str("channel"),
        repo_url: opt_str("repoUrl"),
        edits_format: opt_str("editsFormat"),
        tool_loading: opt_str("toolLoading"),
        tool_profile: opt_str("toolProfile"),
        rules_profile: opt_str("rulesProfile"),
        node_path: opt_str("nodePath"),
    }
}

fn parse_update_state_per_key(map: &serde_json::Map<String, Value>) -> UpdateState {
    let opt_str = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_string);
    let available_install_kind = map
        .get("availableInstallKind")
        .and_then(|v| serde_json::from_value::<InstallKind>(v.clone()).ok());
    let known_tag_commits = map
        .get("knownTagCommits")
        .and_then(Value::as_object)
        .map(|obj| {
            let mut out = BTreeMap::new();
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    out.insert(k.clone(), s.to_string());
                }
            }
            out
        });
    UpdateState {
        last_check_at: opt_str("lastCheckAt"),
        last_check_attempt_at: opt_str("lastCheckAttemptAt"),
        latest_version: opt_str("latestVersion"),
        latest_ref: opt_str("latestRef"),
        available_version: opt_str("availableVersion"),
        available_ref: opt_str("availableRef"),
        available_commit: opt_str("availableCommit"),
        available_release_url: opt_str("availableReleaseUrl"),
        available_install_kind,
        available_reason: opt_str("availableReason"),
        skipped_version: opt_str("skippedVersion"),
        last_applied_version: opt_str("lastAppliedVersion"),
        last_applied_from: opt_str("lastAppliedFrom"),
        last_applied_at: opt_str("lastAppliedAt"),
        last_applied_commit: opt_str("lastAppliedCommit"),
        notified_applied_version: opt_str("notifiedAppliedVersion"),
        notified_available_version: opt_str("notifiedAvailableVersion"),
        notified_available_commit: opt_str("notifiedAvailableCommit"),
        known_tag_commits,
        last_error: opt_str("lastError"),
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

fn write_bytes_atomically_inner(
    file_path: &Path,
    bytes: &[u8],
    private_cache: bool,
) -> Result<(), String> {
    let parent = file_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if private_cache {
        let _ = ensure_private_cache_dir(parent)?;
    } else {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    if let Ok(meta) = fs::symlink_metadata(file_path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "Refusing to overwrite symlinked file: {}",
            file_path.display()
        ));
    }
    let mut tmp = tempfile::Builder::new()
        .prefix(".agy-tmp-")
        .tempfile_in(parent)
        .map_err(|err| err.to_string())?;
    #[cfg(unix)]
    if private_cache {
        use std::os::unix::fs::PermissionsExt;
        let _ = tmp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600));
    }
    tmp.write_all(bytes).map_err(|err| err.to_string())?;
    tmp.flush().map_err(|err| err.to_string())?;
    tmp.persist(file_path)
        .map_err(|err| err.error.to_string())?;
    Ok(())
}

pub(super) fn write_bytes_atomically(file_path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_bytes_atomically_inner(file_path, bytes, false)
}

pub(super) fn write_text_atomically(file_path: &Path, content: &str) -> Result<(), String> {
    write_bytes_atomically(file_path, content.as_bytes())
}

fn write_json_atomically<T: Serialize>(file_path: &Path, data: &T) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(data).map_err(|err| err.to_string())?;
    text.push('\n');
    write_text_atomically(file_path, &text)
}

fn write_private_json_atomically<T: Serialize>(file_path: &Path, data: &T) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(data).map_err(|err| err.to_string())?;
    text.push('\n');
    if u64::try_from(text.len()).unwrap_or(u64::MAX) > MAX_UPDATER_JSON_BYTES {
        return Err(format!(
            "Refusing to write {}: serialized JSON exceeds {MAX_UPDATER_JSON_BYTES} bytes",
            file_path.display()
        ));
    }
    write_bytes_atomically_inner(file_path, text.as_bytes(), true)
}

#[must_use]
pub fn read_updater_config(env: &EnvMap) -> UpdaterConfig {
    let paths = get_updater_paths(env, None);
    read_json_map_nofollow(&paths.config_file, true)
        .map(|m| parse_updater_config_per_key(&m))
        .unwrap_or_default()
}

pub fn write_updater_config(
    patch: &serde_json::Map<String, Value>,
    env: &EnvMap,
) -> Result<UpdaterConfig, String> {
    let paths = get_updater_paths(env, None);
    let mut existing: serde_json::Map<String, Value> =
        read_json_map_nofollow(&paths.config_file, true).unwrap_or_default();
    for (k, v) in patch {
        if v.is_null() {
            existing.remove(k);
        } else {
            existing.insert(k.clone(), v.clone());
        }
    }
    write_private_json_atomically(&paths.config_file, &existing)?;
    Ok(parse_updater_config_per_key(&existing))
}

#[must_use]
pub fn read_update_state(env: &EnvMap, plugin_dir: Option<&Path>) -> UpdateState {
    let paths = get_updater_paths(env, plugin_dir);
    read_json_map_nofollow(&paths.state_file, true)
        .map(|m| parse_update_state_per_key(&m))
        .unwrap_or_default()
}

pub fn write_update_state(
    patch: UpdateStatePatch,
    env: &EnvMap,
    plugin_dir: Option<&Path>,
) -> Result<UpdateState, String> {
    let paths = get_updater_paths(env, plugin_dir);
    let mut merged = read_json_map_nofollow(&paths.state_file, true)
        .map(|m| parse_update_state_per_key(&m))
        .unwrap_or_default();
    patch.apply_to(&mut merged);
    write_private_json_atomically(&paths.state_file, &merged)?;
    Ok(merged)
}

pub fn skip_update_version(
    raw_version: &str,
    env: &EnvMap,
    plugin_dir: Option<&Path>,
) -> Result<SkipUpdateResult, String> {
    let Some((maj, min, pat)) = parse_semver(raw_version) else {
        return Err(format!(
            "Invalid version '{raw_version}'. Expected semver like 0.3.1 or v0.3.1."
        ));
    };
    let version = format!("{maj}.{min}.{pat}");
    let state = write_update_state(
        UpdateStatePatch {
            skipped_version: Some(Some(version.clone())),
            notified_available_version: Some(Some(version.clone())),
            ..UpdateStatePatch::default()
        },
        env,
        plugin_dir,
    )?;
    Ok(SkipUpdateResult { version, state })
}

pub fn clear_skipped_version(
    env: &EnvMap,
    plugin_dir: Option<&Path>,
) -> Result<UpdateState, String> {
    write_update_state(
        UpdateStatePatch {
            skipped_version: Some(None),
            notified_available_version: Some(None),
            ..UpdateStatePatch::default()
        },
        env,
        plugin_dir,
    )
}

fn parse_node_path_preference(raw: Option<&str>, env: &EnvMap) -> String {
    let Some(s) = raw else {
        return String::new();
    };
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || has_control_chars(trimmed) {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "auto" {
        return "auto".to_string();
    }
    if lower == "node" || lower == "bare" {
        return "node".to_string();
    }
    let expanded = if trimmed == "~" {
        get_home_dir(env)
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        get_home_dir(env).join(rest)
    } else if cfg!(windows)
        && let Some(rest) = trimmed.strip_prefix("~\\")
    {
        get_home_dir(env).join(rest)
    } else {
        PathBuf::from(trimmed)
    };
    let exp_str = expanded.to_string_lossy();
    if exp_str.is_empty() || has_control_chars(&exp_str) || !expanded.is_absolute() {
        return String::new();
    }
    crate::utils::fs_utils::normalize_lexical(&expanded)
        .to_string_lossy()
        .into_owned()
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

pub(super) fn resolve_node_command_for_plugin(
    mode_or_path: &str,
    env: &EnvMap,
    existing_command: Option<&str>,
) -> String {
    let parsed = parse_node_path_preference(Some(mode_or_path), env);
    let mode = if parsed.is_empty() {
        "auto"
    } else {
        parsed.as_str()
    };
    if mode == "node" {
        return "node".to_string();
    }
    if mode != "auto" && is_executable_file(Path::new(mode)) {
        return mode.to_string();
    }
    if let Some(existing) = existing_command.map(str::trim)
        && !existing.is_empty()
        && existing != "node"
        && !is_agy_fast_native_binary(Path::new(existing))
        && is_executable_file(Path::new(existing))
    {
        return existing.to_string();
    }
    "node".to_string()
}

pub(super) fn is_agy_fast_native_binary(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let Some(file_name) = raw.rsplit(['/', '\\']).find(|seg| !seg.is_empty()) else {
        return false;
    };
    let lower = file_name.to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".bat"))
        .unwrap_or(&lower);
    stem == "agy-fast-mcp" || stem == "agy-fast"
}

fn extract_session_start_node_args(command: &str) -> Option<String> {
    let trimmed = command.trim();
    if let Some(rest) = trimmed.strip_prefix("node")
        && rest.starts_with(char::is_whitespace)
    {
        let args = rest.trim_start();
        if !args.is_empty() {
            return Some(args.to_string());
        }
    }
    if let Some(rest) = trimmed.strip_prefix("call")
        && rest.starts_with(char::is_whitespace)
    {
        let after_call = rest.trim_start();
        if let Some(after_quote) = after_call.strip_prefix('"')
            && let Some(end_quote) = after_quote.find('"')
        {
            let tail = after_quote.get(end_quote + 1..).unwrap_or("").trim_start();
            if !tail.is_empty() {
                return Some(tail.to_string());
            }
        }
    }
    if let Some(marker_idx) = trimmed.find(POSIX_HOOK_TAIL_MARKER)
        && trimmed.ends_with(POSIX_HOOK_END_SUFFIX)
    {
        let start = marker_idx + POSIX_HOOK_TAIL_MARKER.len();
        let end = trimmed.len().saturating_sub(POSIX_HOOK_END_SUFFIX.len());
        if end > start {
            return Some(trimmed.get(start..end).unwrap_or("").to_string());
        }
    }
    None
}

fn render_session_start_hook_command(
    node_args: &str,
    node_command: &str,
) -> Result<String, String> {
    if node_command == "node" {
        return Ok(format!("node {node_args}"));
    }
    if has_control_chars(node_command) {
        return Err(format!(
            "Unsafe control character in Node executable path: {node_command}"
        ));
    }
    if cfg!(windows) {
        if node_command.contains('"') {
            return Err(format!(
                "Unsafe quote character in Windows Node executable path: {node_command}"
            ));
        }
        return Ok(format!("call \"{node_command}\" {node_args}"));
    }
    let quoted = format!("'{}'", node_command.replace('\'', "'\\''"));
    Ok(format!(
        "N={quoted}; \
         [ -f \"$N\" ] && [ -x \"$N\" ] || {{ \
         N=''; \
         for c in \"$(command -v node 2>/dev/null || true)\" /opt/homebrew/bin/node /usr/local/bin/node /home/linuxbrew/.linuxbrew/bin/node /opt/local/bin/node /usr/bin/node \"${{HOME:+$HOME/.local/bin/node}}\" \"${{HOME:+$HOME/.volta/bin/node}}\" \"${{HOME:+$HOME/.local/share/fnm/aliases/default/bin/node}}\" \"${{HOME:+$HOME/.nvm/current/bin/node}}\" \"${{ANTIGRAVITY_NODE_PATH:-}}\" \"${{HOME:+$HOME/Library/Application Support/Antigravity/bin/agy-node}}\"; do \
         [ -n \"$c\" ] && [ -f \"$c\" ] && [ -x \"$c\" ] && N=\"$c\" && break; \
         done; :; }}; \
         [ -n \"$N\" ] && exec \"$N\" {node_args}{POSIX_HOOK_END_SUFFIX}"
    ))
}

pub fn apply_tool_loading_to_mcp_config(
    plugin_dir: &Path,
    mode: ToolLoadingMode,
    profile: ToolProfile,
    node_command: Option<&str>,
) -> Result<bool, String> {
    let mcp_path = plugin_dir.join("mcp_config.json");
    let mut cfg = read_staged_json_map(&mcp_path)?;
    let Some(servers) = cfg.get_mut("mcpServers").and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    let Some(fast_obj) = servers.get_mut("fast").and_then(Value::as_object_mut) else {
        return Ok(false);
    };

    let enabled_tools = profile.tools();
    if !is_native_rust_plugin_install(plugin_dir)
        && let Some(cmd) = node_command.map(str::trim)
        && !cmd.is_empty()
    {
        fast_obj.insert("command".to_string(), Value::String(cmd.to_string()));
    }

    if let Some(args) = fast_obj.get("args").and_then(Value::as_array) {
        let mut cleaned: Vec<Value> = Vec::with_capacity(args.len() + 2);
        let mut i = 0usize;
        while i < args.len() {
            let arg = args.get(i);
            if arg.and_then(Value::as_str) == Some("--tools") {
                i += 2;
                continue;
            }
            if arg
                .and_then(Value::as_str)
                .is_some_and(|s| s.starts_with("--tools="))
            {
                i += 1;
                continue;
            }
            if let Some(v) = arg {
                cleaned.push(v.clone());
            }
            i += 1;
        }
        if profile != ToolProfile::Full {
            cleaned.push(Value::String("--tools".to_string()));
            cleaned.push(Value::String(enabled_tools.join(",")));
        }
        fast_obj.insert("args".to_string(), Value::Array(cleaned));
    }

    if mode == ToolLoadingMode::Lazy {
        fast_obj.remove("tools");
    } else {
        let mut tools_map = serde_json::Map::new();
        for &tool in enabled_tools {
            let mut entry = serde_json::Map::new();
            entry.insert("eager".to_string(), Value::Bool(true));
            tools_map.insert(tool.to_string(), Value::Object(entry));
        }
        fast_obj.insert("tools".to_string(), Value::Object(tools_map));
    }

    write_json_atomically(&mcp_path, &cfg)?;
    Ok(true)
}

pub fn apply_node_command_to_hooks_config(
    plugin_dir: &Path,
    node_command: &str,
) -> Result<bool, String> {
    if is_native_rust_plugin_install(plugin_dir) {
        return Ok(false);
    }
    let hooks_path = plugin_dir.join("hooks.json");
    let mut cfg = read_staged_json_map(&hooks_path)?;
    let Some(snapshot) = cfg
        .get_mut("agy-fast-snapshot")
        .and_then(Value::as_object_mut)
    else {
        return Ok(false);
    };
    let Some(session_start) = snapshot
        .get_mut("SessionStart")
        .and_then(Value::as_array_mut)
    else {
        return Ok(false);
    };
    if session_start.is_empty() {
        return Ok(false);
    }

    let mut changed = false;
    for entry in session_start.iter_mut() {
        let Some(obj) = entry.as_object_mut() else {
            continue;
        };
        let Some(cmd) = obj.get("command").and_then(Value::as_str) else {
            continue;
        };
        let Some(node_args) = extract_session_start_node_args(cmd) else {
            continue;
        };
        let next_cmd = render_session_start_hook_command(&node_args, node_command)?;
        if next_cmd != cmd {
            obj.insert("command".to_string(), Value::String(next_cmd));
            changed = true;
        }
    }
    if changed {
        write_json_atomically(&hooks_path, &cfg)?;
    }
    Ok(true)
}

pub fn resolve_updater_settings(env: &EnvMap) -> ResolvedUpdaterSettings {
    let cfg = read_updater_config(env);
    let env_mode = get_env(env, "AGY_FAST_AUTO_UPDATE").and_then(parse_auto_update_mode);
    let cfg_mode = parse_auto_update_mode_value(cfg.auto_update.as_ref());
    let mode = env_mode.or(cfg_mode).unwrap_or(AutoUpdateMode::Notify);

    let env_hours = get_env(env, "AGY_FAST_UPDATE_INTERVAL_HOURS")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|h| h.is_finite() && *h >= 0.01);
    let cfg_hours = cfg
        .check_interval_hours
        .filter(|h| h.is_finite() && *h >= 0.01);
    let raw_hours = env_hours
        .or(cfg_hours)
        .unwrap_or(DEFAULT_CHECK_INTERVAL_HOURS);
    let check_interval_hours = raw_hours.clamp(0.01, 24.0 * 30.0);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "check_interval_hours is clamped to [0.01, 720.0], so ms fits well within u64"
    )]
    let check_interval_ms = (check_interval_hours * 3_600_000.0).round() as u64;

    let env_chan = get_env(env, "AGY_FAST_UPDATE_CHANNEL").and_then(UpdateChannel::from_str_opt);
    let cfg_chan = cfg.channel.as_deref().and_then(UpdateChannel::from_str_opt);
    let channel = env_chan.or(cfg_chan).unwrap_or(UpdateChannel::Release);

    let env_loading = get_env(env, "AGY_FAST_TOOL_LOADING").and_then(parse_tool_loading_mode);
    let cfg_loading = cfg
        .tool_loading
        .as_deref()
        .and_then(parse_tool_loading_mode);
    let tool_loading = env_loading
        .or(cfg_loading)
        .unwrap_or(ToolLoadingMode::Eager);

    let env_profile = get_env(env, "AGY_FAST_PROFILE").and_then(parse_tool_profile);
    let cfg_profile = cfg.tool_profile.as_deref().and_then(parse_tool_profile);
    let tool_profile = env_profile.or(cfg_profile).unwrap_or(ToolProfile::Full);

    let env_rules = parse_rules_profile(get_env(env, "AGY_FAST_RULES_PROFILE"));
    let cfg_rules = parse_rules_profile(cfg.rules_profile.as_deref());
    let rules_profile = env_rules.or(cfg_rules).unwrap_or(RulesProfile::Default);

    let env_node_bin = parse_node_path_preference(get_env(env, "AGY_FAST_NODE_PATH"), env);
    let cfg_node_bin = parse_node_path_preference(cfg.node_path.as_deref(), env);
    let node_path = if !env_node_bin.is_empty() {
        env_node_bin
    } else if !cfg_node_bin.is_empty() {
        cfg_node_bin
    } else {
        "auto".to_string()
    };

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
        mode,
        check_interval_hours,
        check_interval_ms,
        channel,
        repo_url,
        tool_loading,
        tool_profile,
        rules_profile,
        node_path,
    }
}

#[must_use]
pub fn read_installed_version(plugin_dir: &Path) -> String {
    let manifest =
        read_json_object::<serde_json::Map<String, Value>>(&plugin_dir.join("plugin.json"));
    manifest
        .and_then(|m| {
            m.get("version")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_string)
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "0.0.0".to_string())
}

pub(super) fn parse_iso_ms(raw: Option<&str>) -> Option<i64> {
    raw?.trim()
        .parse::<Timestamp>()
        .ok()
        .map(Timestamp::as_millisecond)
}

#[must_use]
pub fn should_trigger_background_check(state: &UpdateState, now_ms: i64, interval_ms: i64) -> bool {
    if let Some(last_completed) = parse_iso_ms(state.last_check_at.as_deref())
        && now_ms.saturating_sub(last_completed) < interval_ms
    {
        return false;
    }
    if let Some(last_attempt) = parse_iso_ms(state.last_check_attempt_at.as_deref())
        && now_ms.saturating_sub(last_attempt) < interval_ms.min(5 * 60 * 1000)
    {
        return false;
    }
    true
}

pub(super) fn versions_equivalent(a: &str, b: &str) -> bool {
    a == b || compare_semver(a, b) == Ordering::Equal
}

pub fn consume_snapshot_update_notice(
    plugin_dir: &Path,
    current_version: &str,
    env: &EnvMap,
) -> Option<String> {
    let state = read_update_state(env, Some(plugin_dir));

    if let (Some(applied), Some(from)) = (
        state.last_applied_version.as_deref(),
        state.last_applied_from.as_deref(),
    ) && versions_equivalent(applied, current_version)
        && !versions_equivalent(from, current_version)
        && !state
            .notified_applied_version
            .as_deref()
            .is_some_and(|notified| versions_equivalent(notified, current_version))
    {
        let _ = write_update_state(
            UpdateStatePatch {
                notified_applied_version: Some(Some(current_version.to_string())),
                ..UpdateStatePatch::default()
            },
            env,
            Some(plugin_dir),
        );
        return Some(format!(
            "[agy-fast] Auto-updated v{from} -> v{current_version} (rules/hooks active now; reload Desktop/IDE window if MCP was already running)."
        ));
    }

    let is_native = is_native_rust_plugin_install(plugin_dir);
    let installer_path = plugin_dir.join("scripts").join("install.mjs");
    let installer_str = installer_path.to_string_lossy();
    let is_manual = matches!(
        state.available_install_kind,
        Some(InstallKind::Symlink | InstallKind::DevSource | InstallKind::GitDirty)
    );
    let effective_native_kind = state
        .available_install_kind
        .unwrap_or_else(|| detect_install_kind(plugin_dir, env));
    let is_native_auto_eligible = is_native
        && effective_native_kind == InstallKind::Copied
        && !state
            .available_reason
            .as_deref()
            .is_some_and(|r| r.contains("manual update required"));

    if let Some(ver) = state.available_version.as_deref()
        && compare_semver(ver, current_version) == Ordering::Greater
    {
        if state
            .skipped_version
            .as_deref()
            .is_some_and(|skipped| versions_equivalent(skipped, ver))
            || state
                .notified_available_version
                .as_deref()
                .is_some_and(|notified| versions_equivalent(notified, ver))
        {
            return None;
        }
        let _ = write_update_state(
            UpdateStatePatch {
                notified_available_version: Some(Some(ver.to_string())),
                ..UpdateStatePatch::default()
            },
            env,
            Some(plugin_dir),
        );
        let reason = state
            .available_reason
            .as_deref()
            .filter(|r| !r.is_empty())
            .map_or_else(String::new, |r| format!(" ({r})"));
        let url_suffix = state
            .available_release_url
            .as_deref()
            .filter(|u| !u.is_empty())
            .map_or_else(String::new, |u| format!(" | {u}"));
        if is_native_auto_eligible {
            return Some(format!(
                "[agy-fast] Update available: v{current_version} -> v{ver}{reason}. Run: agy-fast update --prompt (or --skip-version {ver}){url_suffix}"
            ));
        }
        if is_native {
            return Some(format!(
                "[agy-fast] Update available: v{current_version} -> v{ver}{reason}. Update via GitHub Releases ({NATIVE_RELEASES_URL}) or rebuild with `cargo build --release`, or skip: agy-fast-mcp updater --skip-version {ver}{url_suffix}"
            ));
        }
        if is_manual {
            return Some(format!(
                "[agy-fast] Update available: v{current_version} -> v{ver}{reason}. Pull & build in repo, or skip: node \"{installer_str}\" update --skip-version {ver}{url_suffix}"
            ));
        }
        return Some(format!(
            "[agy-fast] Update available: v{current_version} -> v{ver}{reason}. Run: node \"{installer_str}\" update --prompt (or --skip-version {ver}){url_suffix}"
        ));
    }

    if state.available_version.is_none()
        && let Some(commit) = state.available_commit.as_deref()
        && !commit.is_empty()
        && state.last_applied_commit.as_deref() != Some(commit)
        && state.notified_available_commit.as_deref() != Some(commit)
    {
        let _ = write_update_state(
            UpdateStatePatch {
                notified_available_commit: Some(Some(commit.to_string())),
                ..UpdateStatePatch::default()
            },
            env,
            Some(plugin_dir),
        );
        let ref_label = state
            .available_ref
            .as_deref()
            .filter(|r| !r.is_empty())
            .unwrap_or("main");
        let short = short_sha(commit, 7);
        let reason = state
            .available_reason
            .as_deref()
            .filter(|r| !r.is_empty())
            .map_or_else(String::new, |r| format!(" ({r})"));
        let url_suffix = state
            .available_release_url
            .as_deref()
            .filter(|u| !u.is_empty())
            .map_or_else(String::new, |u| format!(" | {u}"));
        if is_native {
            return Some(format!(
                "[agy-fast] Update available on {ref_label} ({short}){reason}. Update via GitHub Releases ({NATIVE_RELEASES_URL}) or rebuild with `cargo build --release` and re-run `./scripts/cutover.sh --yes`.{url_suffix}"
            ));
        }
        if is_manual {
            return Some(format!(
                "[agy-fast] Update available on {ref_label} ({short}){reason}. Pull & build in repo.{url_suffix}"
            ));
        }
        return Some(format!(
            "[agy-fast] Update available on {ref_label} ({short}){reason}. Run: node \"{installer_str}\" update --prompt{url_suffix}"
        ));
    }

    None
}
