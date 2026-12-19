//! `config` subcommand, `config.json` read/write/validation, and environment/path resolution.

use std::fs::{self, Metadata, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{
    CONFIG_PREFERENCE_KEYS, DEFAULT_CHECK_INTERVAL_HOURS, DEFAULT_REPO_URL, InstallerOptions,
    MAX_CONFIG_FILE_BYTES, PLUGIN_NAME, SPILL_CONFIG_MAX_BYTES, canonicalize_existing_path, doctor,
    has_control_chars, is_native_mcp_command, is_owned_by_current_user, is_safe_owned_entry,
    lstat_safe, mcp_config, now_epoch_ms, path_exists, read_file_nofollow_bounded_string, rules,
    to_compare_path,
};
use crate::utils::fs_utils::{
    expand_home, is_native_rust_plugin_install, normalize_lexical,
    read_regular_file_nofollow_bounded, resolve_path,
};

static CONFIG_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
static REPO_SCHEME_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:https?|ssh|git)://\S+$").ok());
static REPO_FILE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^file://.+$").ok());
static REPO_SCP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[^@\s/:]+@[^:\s/]+:\S+$").ok());
static REPO_LOCAL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:/|\.\.?[\\/]|~[\\/]|[A-Za-z]:[\\/]|\\\\)").ok());

/// Resolved spill cache directory hierarchy and directories that must be user-owned real dirs.
#[derive(Debug, Clone)]
pub struct SpillCachePaths {
    pub cache_dir: PathBuf,
    pub spill_dir: PathBuf,
    pub strict_dirs: Vec<PathBuf>,
}

/// Result of checking whether a cache directory chain is safe to read/write.
#[derive(Debug, Clone)]
pub struct SafeCacheDirCheck {
    pub safe_dir: Option<PathBuf>,
    pub unsafe_path: bool,
}

/// Resolved saved, effective, and environment-overridden configuration values.
#[derive(Debug, Clone)]
pub struct EffectiveConfigResolution {
    pub saved: Map<String, Value>,
    pub effective: Map<String, Value>,
    pub env_overrides: Map<String, Value>,
    pub invalid_env_overrides: Map<String, Value>,
}

fn env_trimmed(key: &str) -> Option<String> {
    let raw = std::env::var(key).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[must_use]
pub(crate) fn get_home_dir() -> PathBuf {
    if cfg!(windows) {
        if let Some(p) = env_trimmed("USERPROFILE") {
            return PathBuf::from(p);
        }
        if let (Ok(drive), Ok(path)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
            let combined = format!("{drive}{path}");
            if !combined.trim().is_empty() {
                return PathBuf::from(combined);
            }
        }
        if let Some(p) = env_trimmed("HOME") {
            return PathBuf::from(p);
        }
    } else {
        if let Some(p) = env_trimmed("HOME") {
            return PathBuf::from(p);
        }
        if let Some(p) = env_trimmed("USERPROFILE") {
            return PathBuf::from(p);
        }
    }
    crate::utils::fs_utils::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

#[must_use]
pub(crate) fn get_global_plugin_dir() -> PathBuf {
    get_home_dir()
        .join(".gemini")
        .join("config")
        .join("plugins")
        .join(PLUGIN_NAME)
}

/// Resolve the active plugin root checking `PLUGIN_ROOT`, `AGY_PLUGIN_ROOT`, `GEMINI_HOME`, then default.
#[must_use]
pub fn resolve_plugin_root() -> PathBuf {
    for key in ["PLUGIN_ROOT", "AGY_PLUGIN_ROOT"] {
        if let Some(val) = env_trimmed(key)
            && !has_control_chars(&val)
        {
            return resolve_path(&val, None);
        }
    }
    if let Some(gemini_home) = env_trimmed("GEMINI_HOME")
        && !has_control_chars(&gemini_home)
    {
        return resolve_path(&gemini_home, None)
            .join("config")
            .join("plugins")
            .join(PLUGIN_NAME);
    }
    get_global_plugin_dir()
}

#[must_use]
pub(crate) fn get_updater_cache_dir() -> PathBuf {
    if let Some(custom) = env_trimmed("AGY_FAST_CACHE_DIR") {
        return resolve_path(&custom, None);
    }
    get_home_dir()
        .join(".gemini")
        .join("cache")
        .join(PLUGIN_NAME)
}

#[must_use]
pub(crate) fn get_updater_state_path(target_dir: Option<&Path>) -> PathBuf {
    let cache_dir = get_updater_cache_dir();
    if env_trimmed("AGY_FAST_CACHE_DIR").is_some() {
        return cache_dir.join("update-state.json");
    }
    let Some(target) = target_dir.filter(|p| !p.as_os_str().is_empty()) else {
        return cache_dir.join("update-state.json");
    };
    let canon_target = to_compare_path(&canonicalize_existing_path(target));
    let canon_default = to_compare_path(&canonicalize_existing_path(&get_global_plugin_dir()));
    if canon_target == canon_default {
        return cache_dir.join("update-state.json");
    }
    let mut hasher = Sha256::new();
    hasher.update(canon_target.as_bytes());
    let digest = hex::encode(hasher.finalize());
    let install_key = digest.get(..16).unwrap_or(&digest);
    cache_dir
        .join("installs")
        .join(install_key)
        .join("update-state.json")
}

#[must_use]
pub fn resolve_spill_cache_paths() -> Option<SpillCachePaths> {
    if let Some(custom) = env_trimmed("AGY_FAST_CACHE_DIR") {
        if has_control_chars(&custom) {
            return None;
        }
        let cache_dir = resolve_path(&custom, None);
        let spill_dir = cache_dir.join("spills");
        return Some(SpillCachePaths {
            strict_dirs: vec![cache_dir.clone(), spill_dir.clone()],
            cache_dir,
            spill_dir,
        });
    }
    if let Some(gemini_home) = env_trimmed("GEMINI_HOME") {
        if has_control_chars(&gemini_home) {
            return None;
        }
        let base = resolve_path(&gemini_home, None);
        let cache_parent = base.join("cache");
        let cache_dir = cache_parent.join(PLUGIN_NAME);
        let spill_dir = cache_dir.join("spills");
        return Some(SpillCachePaths {
            strict_dirs: vec![base, cache_parent, cache_dir.clone(), spill_dir.clone()],
            cache_dir,
            spill_dir,
        });
    }
    let home = get_home_dir().to_string_lossy().trim().to_string();
    if home.is_empty() || has_control_chars(&home) {
        return None;
    }
    let base = resolve_path(&home, None).join(".gemini");
    let cache_parent = base.join("cache");
    let cache_dir = cache_parent.join(PLUGIN_NAME);
    let spill_dir = cache_dir.join("spills");
    Some(SpillCachePaths {
        strict_dirs: vec![cache_parent, cache_dir.clone(), spill_dir.clone()],
        cache_dir,
        spill_dir,
    })
}

#[must_use]
pub fn format_display_path(raw_path: &Path) -> String {
    let home = get_home_dir();
    let home_str = home.to_string_lossy();
    if home_str.trim().is_empty() {
        return raw_path.to_string_lossy().into_owned();
    }
    let resolved_home = resolve_path(home_str.trim(), None);
    let resolved_path = resolve_path(&raw_path.to_string_lossy(), None);
    if to_compare_path(&resolved_path) == to_compare_path(&resolved_home) {
        return String::from("~");
    }
    let home_disp = resolved_home.to_string_lossy();
    let sep = std::path::MAIN_SEPARATOR;
    let prefix = if home_disp.ends_with(sep) {
        home_disp.into_owned()
    } else {
        format!("{home_disp}{sep}")
    };
    let path_disp = resolved_path.to_string_lossy();
    let prefix_cmp = if cfg!(any(target_os = "windows", target_os = "macos")) {
        prefix.to_lowercase()
    } else {
        prefix.clone()
    };
    if to_compare_path(&resolved_path).starts_with(&prefix_cmp)
        && let Some(rest) = path_disp.get(prefix.len()..)
    {
        return format!("~{sep}{rest}");
    }
    path_disp.into_owned()
}

#[must_use]
pub fn read_json_safe(file_path: &Path) -> Option<Map<String, Value>> {
    let raw = read_file_nofollow_bounded_string(file_path, MAX_CONFIG_FILE_BYTES, false).ok()?;
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    match serde_json::from_str::<Value>(stripped).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Config value parsers
// ---------------------------------------------------------------------------

#[must_use]
pub fn parse_auto_update_mode(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" | "on" | "1" | "true" => Some("auto"),
        "notify" | "check" => Some("notify"),
        "off" | "0" | "false" | "disabled" => Some("off"),
        _ => None,
    }
}

#[must_use]
pub(crate) fn parse_interval_hours(raw: &Value, allow_string: bool) -> Option<f64> {
    let val = match raw {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) if allow_string => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed.parse::<f64>().ok()?
        }
        _ => return None,
    };
    if !val.is_finite() || val < 0.01 {
        return None;
    }
    Some(val.clamp(0.01, 24.0 * 30.0))
}

#[must_use]
pub fn parse_update_channel(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "release" | "stable" => Some("release"),
        "main" | "nightly" | "edge" => Some("main"),
        _ => None,
    }
}

pub fn is_valid_repo_url_format(trimmed: &str) -> bool {
    if trimmed.is_empty() || trimmed.starts_with('-') || has_control_chars(trimmed) {
        return false;
    }
    REPO_SCHEME_RE
        .as_ref()
        .is_some_and(|re| re.is_match(trimmed))
        || REPO_FILE_RE.as_ref().is_some_and(|re| re.is_match(trimmed))
        || REPO_SCP_RE.as_ref().is_some_and(|re| re.is_match(trimmed))
        || REPO_LOCAL_RE
            .as_ref()
            .is_some_and(|re| re.is_match(trimmed))
}

#[must_use]
pub fn parse_repo_url_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if is_valid_repo_url_format(trimmed) {
        Some(trimmed.to_string())
    } else {
        None
    }
}

#[must_use]
pub fn parse_edits_format(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Some("auto"),
        "array" => Some("array"),
        "string" => Some("string"),
        _ => None,
    }
}

#[must_use]
pub fn parse_tool_loading_value(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "eager" => Some("eager"),
        "lazy" => Some("lazy"),
        _ => None,
    }
}

#[must_use]
pub fn parse_tool_profile_value(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "full" => Some("full"),
        "readonly" => Some("readonly"),
        "minimal" => Some("minimal"),
        _ => None,
    }
}

#[must_use]
pub fn parse_spill_flag_value(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some(true),
        "off" | "false" | "0" => Some(false),
        _ => None,
    }
}

#[must_use]
pub fn parse_spill_value(val: &Value) -> Option<bool> {
    match val {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "0" | "off" | "false" | "no" => Some(false),
            "1" | "on" | "true" | "yes" => Some(true),
            _ => None,
        },
        _ => None,
    }
}

#[must_use]
pub fn parse_swarm_rules_flag_value(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Some(true),
        "off" | "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

#[must_use]
pub fn parse_swarm_rules_value(val: &Value) -> Option<bool> {
    parse_spill_value(val)
}

#[must_use]
pub fn parse_node_path_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || has_control_chars(trimmed) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "auto" {
        return Some(String::from("auto"));
    }
    if lower == "node" || lower == "bare" {
        return Some(String::from("node"));
    }
    let expanded = expand_home(trimmed);
    let expanded_str = expanded.to_string_lossy();
    if expanded_str.is_empty() || has_control_chars(&expanded_str) || !expanded.is_absolute() {
        return None;
    }
    Some(normalize_lexical(&expanded).to_string_lossy().into_owned())
}

// ---------------------------------------------------------------------------
// Safe cache directory verification & config.json persistence
// ---------------------------------------------------------------------------

pub fn assert_safe_config_entry(
    meta: &Metadata,
    target_path: &Path,
    kind: &str,
) -> Result<(), String> {
    if meta.file_type().is_symlink() {
        return Err(if kind == "dir" {
            format!(
                "Refusing to write config inside symlinked cache directory: {}",
                target_path.display()
            )
        } else {
            format!(
                "Refusing to overwrite symlinked config file: {}",
                target_path.display()
            )
        });
    }
    let right_type = if kind == "dir" {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    if !right_type {
        return Err(if kind == "dir" {
            format!(
                "Refusing to write config: cache path is not a directory: {}",
                target_path.display()
            )
        } else {
            format!(
                "Refusing to overwrite non-file config path: {}",
                target_path.display()
            )
        });
    }
    if !is_owned_by_current_user(meta) {
        return Err(format!(
            "Refusing to write agy-fast config: {} is not owned by the current user.",
            target_path.display()
        ));
    }
    Ok(())
}

#[must_use]
pub fn verify_safe_cache_dir(cache_dir: &Path, owned_dirs: &[PathBuf]) -> SafeCacheDirCheck {
    let dir_str = cache_dir.to_string_lossy();
    if dir_str.is_empty() || has_control_chars(&dir_str) {
        return SafeCacheDirCheck {
            safe_dir: None,
            unsafe_path: false,
        };
    }
    for dir in owned_dirs {
        let Some(st) = lstat_safe(dir) else {
            return SafeCacheDirCheck {
                safe_dir: None,
                unsafe_path: false,
            };
        };
        if !is_safe_owned_entry(&st, "dir") {
            return SafeCacheDirCheck {
                safe_dir: None,
                unsafe_path: true,
            };
        }
    }
    let Ok(real_cache) = fs::canonicalize(cache_dir) else {
        return SafeCacheDirCheck {
            safe_dir: None,
            unsafe_path: false,
        };
    };
    let Some(real_st) = lstat_safe(&real_cache) else {
        return SafeCacheDirCheck {
            safe_dir: None,
            unsafe_path: false,
        };
    };
    if is_safe_owned_entry(&real_st, "dir") {
        SafeCacheDirCheck {
            safe_dir: Some(real_cache),
            unsafe_path: false,
        }
    } else {
        SafeCacheDirCheck {
            safe_dir: None,
            unsafe_path: true,
        }
    }
}

pub(crate) fn read_safe_cache_config_json(
    safe_cache_dir: &Path,
    strict: bool,
) -> Result<Option<Map<String, Value>>, String> {
    let config_path = safe_cache_dir.join("config.json");
    let bytes = match read_regular_file_nofollow_bounded(&config_path, SPILL_CONFIG_MAX_BYTES, true)
    {
        Ok(b) => b,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
            ) =>
        {
            return Ok(None);
        }
        Err(e) => {
            if strict {
                if let Some(st) = lstat_safe(&config_path)
                    && !is_safe_owned_entry(&st, "file")
                {
                    assert_safe_config_entry(&st, &config_path, "file")?;
                }
                return Err(format!("Failed to read {}: {e}", config_path.display()));
            }
            return Ok(None);
        }
    };
    let Ok(raw) = std::str::from_utf8(&bytes) else {
        return Ok(None);
    };
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    match serde_json::from_str::<Value>(stripped) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        _ => Ok(None),
    }
}

pub fn write_updater_config_file(
    patch: &Map<String, Value>,
    delete_keys: &[&str],
) -> Result<(PathBuf, Map<String, Value>), String> {
    let cache_dir = get_updater_cache_dir();
    if env_trimmed("AGY_FAST_CACHE_DIR").is_none()
        && let Some(cache_parent) = cache_dir.parent()
        && let Some(parent_st) = lstat_safe(cache_parent)
    {
        assert_safe_config_entry(&parent_st, cache_parent, "dir")?;
    }
    if let Some(cache_st) = lstat_safe(&cache_dir) {
        assert_safe_config_entry(&cache_st, &cache_dir, "dir")?;
    } else {
        fs::create_dir_all(&cache_dir).map_err(|e| {
            format!(
                "Failed to create cache directory {}: {e}",
                cache_dir.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o700));
        }
        let Some(created_st) = lstat_safe(&cache_dir) else {
            return Err(format!(
                "Refusing to write config inside unsafe cache directory: {}",
                cache_dir.display()
            ));
        };
        assert_safe_config_entry(&created_st, &cache_dir, "dir")?;
    }

    let cfg_path = cache_dir.join("config.json");
    let mut merged = read_safe_cache_config_json(&cache_dir, true)?.unwrap_or_default();
    for (k, v) in patch {
        merged.insert(k.clone(), v.clone());
    }
    for key in delete_keys {
        merged.shift_remove(*key);
    }

    let seq = CONFIG_WRITE_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let tmp_path = PathBuf::from(format!(
        "{}.tmp.{}.{}.{seq}",
        cfg_path.display(),
        std::process::id(),
        now_epoch_ms()
    ));
    let serialized = serde_json::to_string_pretty(&Value::Object(merged.clone()))
        .map_err(|e| format!("Failed to serialize config.json: {e}"))?;
    let payload = format!("{serialized}\n");

    let write_res = (|| -> Result<(), String> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut fh = opts
            .open(&tmp_path)
            .map_err(|e| format!("Failed to create temp config {}: {e}", tmp_path.display()))?;
        fh.write_all(payload.as_bytes())
            .map_err(|e| format!("Failed to write temp config {}: {e}", tmp_path.display()))?;
        drop(fh);
        if let Err(rename_err) = fs::rename(&tmp_path, &cfg_path) {
            let retry_st = lstat_safe(&cfg_path);
            if let Some(ref st) = retry_st {
                assert_safe_config_entry(st, &cfg_path, "file")?;
            }
            if cfg!(windows) && retry_st.as_ref().is_some_and(Metadata::is_file) {
                fs::copy(&tmp_path, &cfg_path)
                    .map_err(|e| format!("Failed to write config {}: {e}", cfg_path.display()))?;
                return Ok(());
            }
            return Err(format!(
                "Failed to replace config {}: {rename_err}",
                cfg_path.display()
            ));
        }
        Ok(())
    })();

    let _ = fs::remove_file(&tmp_path);
    write_res?;
    Ok((cfg_path, merged))
}

fn opt_str_val(v: Option<&str>) -> Value {
    match v {
        Some(s) => Value::String(s.to_string()),
        None => Value::Null,
    }
}

fn number_or_int_json(v: f64) -> Value {
    if (v - v.trunc()).abs() < f64::EPSILON && v >= 0.0 {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "checked non-negative exact integer f64 within 0.01..=720"
        )]
        let u = v as u64;
        json!(u)
    } else {
        json!(v)
    }
}

pub fn resolve_effective_config(cfg: &Map<String, Value>) -> EffectiveConfigResolution {
    let saved_auto = cfg
        .get("autoUpdate")
        .and_then(Value::as_str)
        .and_then(parse_auto_update_mode);
    let saved_interval = cfg
        .get("checkIntervalHours")
        .and_then(|v| parse_interval_hours(v, false));
    let saved_channel = cfg
        .get("channel")
        .and_then(Value::as_str)
        .and_then(parse_update_channel);
    let saved_repo = cfg
        .get("repoUrl")
        .and_then(Value::as_str)
        .and_then(parse_repo_url_value);
    let saved_edits = cfg
        .get("editsFormat")
        .and_then(Value::as_str)
        .and_then(parse_edits_format);
    let saved_loading = cfg
        .get("toolLoading")
        .and_then(Value::as_str)
        .and_then(parse_tool_loading_value);
    let saved_profile = cfg
        .get("toolProfile")
        .and_then(Value::as_str)
        .and_then(parse_tool_profile_value);
    let saved_rules = cfg
        .get("rulesProfile")
        .and_then(Value::as_str)
        .and_then(rules::parse_rules_profile_value);
    let saved_node = cfg
        .get("nodePath")
        .and_then(Value::as_str)
        .and_then(parse_node_path_value);
    let saved_spill = cfg.get("spill").and_then(parse_spill_value);
    let saved_swarm = cfg.get("swarmRules").and_then(parse_swarm_rules_value);

    let env_auto = env_trimmed("AGY_FAST_AUTO_UPDATE")
        .as_deref()
        .and_then(parse_auto_update_mode);
    let env_interval = env_trimmed("AGY_FAST_UPDATE_INTERVAL_HOURS")
        .and_then(|s| parse_interval_hours(&Value::String(s), true));
    let env_channel = env_trimmed("AGY_FAST_UPDATE_CHANNEL")
        .as_deref()
        .and_then(parse_update_channel);
    let raw_env_repo = env_trimmed("AGY_FAST_REPO");
    let env_repo = raw_env_repo.as_deref().and_then(parse_repo_url_value);
    let env_edits = env_trimmed("AGY_FAST_EDITS_FORMAT")
        .as_deref()
        .and_then(parse_edits_format);
    let env_loading = env_trimmed("AGY_FAST_TOOL_LOADING")
        .as_deref()
        .and_then(parse_tool_loading_value);
    let env_profile = env_trimmed("AGY_FAST_PROFILE")
        .as_deref()
        .and_then(parse_tool_profile_value);
    let env_rules = env_trimmed("AGY_FAST_RULES_PROFILE")
        .as_deref()
        .and_then(rules::parse_rules_profile_value);
    let raw_env_node = env_trimmed("AGY_FAST_NODE_PATH");
    let env_node = raw_env_node.as_deref().and_then(parse_node_path_value);
    let env_spill = env_trimmed("AGY_FAST_SPILL").map(|s| {
        !matches!(
            s.to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    });
    let env_swarm = env_trimmed("AGY_FAST_SWARM_RULES")
        .as_deref()
        .and_then(parse_swarm_rules_flag_value);

    let mut saved = Map::new();
    saved.insert(String::from("autoUpdate"), opt_str_val(saved_auto));
    saved.insert(
        String::from("checkIntervalHours"),
        saved_interval.map_or(Value::Null, number_or_int_json),
    );
    saved.insert(String::from("channel"), opt_str_val(saved_channel));
    saved.insert(String::from("repoUrl"), opt_str_val(saved_repo.as_deref()));
    saved.insert(String::from("editsFormat"), opt_str_val(saved_edits));
    saved.insert(String::from("toolLoading"), opt_str_val(saved_loading));
    saved.insert(String::from("toolProfile"), opt_str_val(saved_profile));
    saved.insert(String::from("rulesProfile"), opt_str_val(saved_rules));
    if let Some(ref np) = saved_node {
        saved.insert(String::from("nodePath"), Value::String(np.clone()));
    }
    saved.insert(
        String::from("spill"),
        saved_spill.map_or(Value::Null, Value::Bool),
    );
    saved.insert(
        String::from("swarmRules"),
        saved_swarm.map_or(Value::Null, Value::Bool),
    );

    let eff_interval = env_interval
        .or(saved_interval)
        .unwrap_or(DEFAULT_CHECK_INTERVAL_HOURS);
    let mut effective = Map::new();
    effective.insert(
        String::from("autoUpdate"),
        Value::String(env_auto.or(saved_auto).unwrap_or("notify").to_string()),
    );
    effective.insert(
        String::from("checkIntervalHours"),
        number_or_int_json(eff_interval),
    );
    effective.insert(
        String::from("channel"),
        Value::String(
            env_channel
                .or(saved_channel)
                .unwrap_or("release")
                .to_string(),
        ),
    );
    effective.insert(
        String::from("repoUrl"),
        Value::String(
            env_repo
                .clone()
                .or(saved_repo)
                .unwrap_or_else(|| DEFAULT_REPO_URL.to_string()),
        ),
    );
    effective.insert(
        String::from("editsFormat"),
        Value::String(env_edits.or(saved_edits).unwrap_or("auto").to_string()),
    );
    effective.insert(
        String::from("toolLoading"),
        Value::String(env_loading.or(saved_loading).unwrap_or("eager").to_string()),
    );
    effective.insert(
        String::from("toolProfile"),
        Value::String(env_profile.or(saved_profile).unwrap_or("full").to_string()),
    );
    effective.insert(
        String::from("rulesProfile"),
        Value::String(env_rules.or(saved_rules).unwrap_or("default").to_string()),
    );
    if let Some(np) = env_node.clone().or(saved_node) {
        effective.insert(String::from("nodePath"), Value::String(np));
    }
    effective.insert(
        String::from("spill"),
        Value::Bool(env_spill.or(saved_spill).unwrap_or(true)),
    );
    effective.insert(
        String::from("swarmRules"),
        Value::Bool(env_swarm.or(saved_swarm).unwrap_or(false)),
    );

    let mut env_overrides = Map::new();
    if env_auto.is_some() {
        env_overrides.insert(String::from("autoUpdate"), json!("AGY_FAST_AUTO_UPDATE"));
    }
    if env_interval.is_some() {
        env_overrides.insert(
            String::from("checkIntervalHours"),
            json!("AGY_FAST_UPDATE_INTERVAL_HOURS"),
        );
    }
    if env_channel.is_some() {
        env_overrides.insert(String::from("channel"), json!("AGY_FAST_UPDATE_CHANNEL"));
    }
    if env_repo.is_some() {
        env_overrides.insert(String::from("repoUrl"), json!("AGY_FAST_REPO"));
    }
    if env_edits.is_some() {
        env_overrides.insert(String::from("editsFormat"), json!("AGY_FAST_EDITS_FORMAT"));
    }
    if env_loading.is_some() {
        env_overrides.insert(String::from("toolLoading"), json!("AGY_FAST_TOOL_LOADING"));
    }
    if env_profile.is_some() {
        env_overrides.insert(String::from("toolProfile"), json!("AGY_FAST_PROFILE"));
    }
    if env_rules.is_some() {
        env_overrides.insert(
            String::from("rulesProfile"),
            json!("AGY_FAST_RULES_PROFILE"),
        );
    }
    if env_node.is_some() {
        env_overrides.insert(String::from("nodePath"), json!("AGY_FAST_NODE_PATH"));
    }
    if env_spill.is_some() {
        env_overrides.insert(String::from("spill"), json!("AGY_FAST_SPILL"));
    }
    if env_swarm.is_some() {
        env_overrides.insert(String::from("swarmRules"), json!("AGY_FAST_SWARM_RULES"));
    }

    let mut invalid_env_overrides = Map::new();
    if let Some(raw) = raw_env_repo
        && env_repo.is_none()
    {
        invalid_env_overrides.insert(
            String::from("repoUrl"),
            json!({ "envVar": "AGY_FAST_REPO", "value": raw }),
        );
    }
    if let Some(raw) = raw_env_node
        && env_node.is_none()
    {
        invalid_env_overrides.insert(
            String::from("nodePath"),
            json!({ "envVar": "AGY_FAST_NODE_PATH", "value": raw }),
        );
    }

    EffectiveConfigResolution {
        saved,
        effective,
        env_overrides,
        invalid_env_overrides,
    }
}

/// Resolved install/update preferences loaded from a single `config.json` read.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedInstallPrefs {
    pub tool_loading: String,
    pub tool_profile: String,
    pub rules_profile: String,
    pub node_path: String,
}

#[must_use]
pub(crate) fn load_updater_config_map() -> Map<String, Value> {
    read_json_safe(&get_updater_cache_dir().join("config.json")).unwrap_or_default()
}

fn resolve_rules_profile_with_cfg(explicit: &str, cfg: Option<&Map<String, Value>>) -> String {
    if let Some(v) = rules::parse_rules_profile_value(explicit) {
        return v.to_string();
    }
    if let Some(v) = env_trimmed("AGY_FAST_RULES_PROFILE")
        .as_deref()
        .and_then(rules::parse_rules_profile_value)
    {
        return v.to_string();
    }
    cfg.and_then(|c| {
        c.get("rulesProfile")
            .and_then(Value::as_str)
            .and_then(rules::parse_rules_profile_value)
    })
    .unwrap_or("default")
    .to_string()
}

fn resolve_tool_loading_with_cfg(explicit: &str, cfg: Option<&Map<String, Value>>) -> String {
    if let Some(v) = parse_tool_loading_value(explicit) {
        return v.to_string();
    }
    if let Some(v) = env_trimmed("AGY_FAST_TOOL_LOADING")
        .as_deref()
        .and_then(parse_tool_loading_value)
    {
        return v.to_string();
    }
    cfg.and_then(|c| {
        c.get("toolLoading")
            .and_then(Value::as_str)
            .and_then(parse_tool_loading_value)
    })
    .unwrap_or("eager")
    .to_string()
}

fn resolve_tool_profile_with_cfg(explicit: &str, cfg: Option<&Map<String, Value>>) -> String {
    if let Some(v) = parse_tool_profile_value(explicit) {
        return v.to_string();
    }
    if let Some(v) = env_trimmed("AGY_FAST_PROFILE")
        .as_deref()
        .and_then(parse_tool_profile_value)
    {
        return v.to_string();
    }
    cfg.and_then(|c| {
        c.get("toolProfile")
            .and_then(Value::as_str)
            .and_then(parse_tool_profile_value)
    })
    .unwrap_or("full")
    .to_string()
}

fn resolve_node_path_with_cfg(explicit: &str, cfg: Option<&Map<String, Value>>) -> String {
    if let Some(v) = parse_node_path_value(explicit) {
        return v;
    }
    if let Some(v) = env_trimmed("AGY_FAST_NODE_PATH")
        .as_deref()
        .and_then(parse_node_path_value)
    {
        return v;
    }
    cfg.and_then(|c| {
        c.get("nodePath")
            .and_then(Value::as_str)
            .and_then(parse_node_path_value)
    })
    .unwrap_or_else(|| String::from("auto"))
}

/// Resolve tool loading, tool profile, rules profile, and node path with at most one `config.json` read.
#[must_use]
pub(crate) fn resolve_install_prefs(
    explicit_tool_loading: &str,
    explicit_tool_profile: &str,
    explicit_rules_profile: &str,
    explicit_node_path: &str,
) -> ResolvedInstallPrefs {
    let cfg = read_json_safe(&get_updater_cache_dir().join("config.json"));
    ResolvedInstallPrefs {
        tool_loading: resolve_tool_loading_with_cfg(explicit_tool_loading, cfg.as_ref()),
        tool_profile: resolve_tool_profile_with_cfg(explicit_tool_profile, cfg.as_ref()),
        rules_profile: resolve_rules_profile_with_cfg(explicit_rules_profile, cfg.as_ref()),
        node_path: resolve_node_path_with_cfg(explicit_node_path, cfg.as_ref()),
    }
}

pub fn resolve_effective_rules_profile(explicit: &str) -> String {
    if let Some(v) = rules::parse_rules_profile_value(explicit) {
        return v.to_string();
    }
    if let Some(v) = env_trimmed("AGY_FAST_RULES_PROFILE")
        .as_deref()
        .and_then(rules::parse_rules_profile_value)
    {
        return v.to_string();
    }
    let cfg = read_json_safe(&get_updater_cache_dir().join("config.json"));
    resolve_rules_profile_with_cfg(explicit, cfg.as_ref())
}

pub fn resolve_effective_tool_loading(explicit: &str) -> String {
    if let Some(v) = parse_tool_loading_value(explicit) {
        return v.to_string();
    }
    if let Some(v) = env_trimmed("AGY_FAST_TOOL_LOADING")
        .as_deref()
        .and_then(parse_tool_loading_value)
    {
        return v.to_string();
    }
    let cfg = read_json_safe(&get_updater_cache_dir().join("config.json"));
    resolve_tool_loading_with_cfg(explicit, cfg.as_ref())
}

pub fn resolve_effective_tool_profile(explicit: &str) -> String {
    if let Some(v) = parse_tool_profile_value(explicit) {
        return v.to_string();
    }
    if let Some(v) = env_trimmed("AGY_FAST_PROFILE")
        .as_deref()
        .and_then(parse_tool_profile_value)
    {
        return v.to_string();
    }
    let cfg = read_json_safe(&get_updater_cache_dir().join("config.json"));
    resolve_tool_profile_with_cfg(explicit, cfg.as_ref())
}

pub fn resolve_effective_node_path(explicit: &str) -> String {
    if let Some(v) = parse_node_path_value(explicit) {
        return v;
    }
    if let Some(v) = env_trimmed("AGY_FAST_NODE_PATH")
        .as_deref()
        .and_then(parse_node_path_value)
    {
        return v;
    }
    let cfg = read_json_safe(&get_updater_cache_dir().join("config.json"));
    resolve_node_path_with_cfg(explicit, cfg.as_ref())
}

/// Only rewrite runtime files in a copied install identified by its own `plugin.json`.
#[must_use]
pub fn copied_plugin_skip_reason(plugin_dir: &Path) -> Option<&'static str> {
    let Some(dir_stat) = lstat_safe(plugin_dir) else {
        return Some("missing");
    };
    if dir_stat.file_type().is_symlink() {
        return Some("symlink");
    }
    if !dir_stat.is_dir() {
        return Some("unmanaged");
    }
    if path_exists(&plugin_dir.join(".git")) {
        return Some("git-clone");
    }
    let manifest_path = plugin_dir.join("plugin.json");
    let is_file = lstat_safe(&manifest_path).is_some_and(|m| m.is_file());
    let name_matches = read_json_safe(&manifest_path)
        .and_then(|m| m.get("name").and_then(Value::as_str).map(str::to_string))
        .is_some_and(|n| n == PLUGIN_NAME);
    if !is_file || !name_matches {
        return Some("unmanaged");
    }
    None
}

fn build_patch_from_opts(
    opts: &InstallerOptions,
    include_repo_and_channel: bool,
) -> (Map<String, Value>, Vec<&'static str>) {
    let mut patch = Map::new();
    let mut delete_keys = Vec::new();
    if !opts.auto_update.is_empty() {
        patch.insert(String::from("autoUpdate"), json!(opts.auto_update));
    }
    if let Some(hours) = opts.interval_hours {
        patch.insert(
            String::from("checkIntervalHours"),
            number_or_int_json(hours),
        );
    }
    if include_repo_and_channel {
        if !opts.channel.is_empty() {
            patch.insert(String::from("channel"), json!(opts.channel));
        }
        if !opts.repo_url.is_empty() {
            patch.insert(String::from("repoUrl"), json!(opts.repo_url));
        }
        if opts.clear_repo_url {
            delete_keys.push("repoUrl");
        }
    }
    if !opts.edits_format.is_empty() {
        patch.insert(String::from("editsFormat"), json!(opts.edits_format));
    }
    if !opts.tool_loading.is_empty() {
        patch.insert(String::from("toolLoading"), json!(opts.tool_loading));
    }
    if !opts.tool_profile.is_empty() {
        patch.insert(String::from("toolProfile"), json!(opts.tool_profile));
    }
    if !opts.rules_profile.is_empty() {
        patch.insert(String::from("rulesProfile"), json!(opts.rules_profile));
    }
    if opts.node_path == "auto" {
        delete_keys.push("nodePath");
    } else if !opts.node_path.is_empty() {
        patch.insert(String::from("nodePath"), json!(opts.node_path));
    }
    if let Some(spill) = opts.spill {
        patch.insert(String::from("spill"), Value::Bool(spill));
    }
    if let Some(swarm) = opts.swarm_rules {
        patch.insert(String::from("swarmRules"), Value::Bool(swarm));
    }
    (patch, delete_keys)
}

pub(crate) fn persist_config_patch_from_opts(
    opts: &InstallerOptions,
    include_repo_and_channel: bool,
) -> Result<bool, String> {
    let (patch, delete_keys) = build_patch_from_opts(opts, include_repo_and_channel);
    if patch.is_empty() && delete_keys.is_empty() {
        return Ok(false);
    }
    let _ = write_updater_config_file(&patch, &delete_keys)?;
    if opts.swarm_rules == Some(false) {
        let _ = rules::cleanup_tracked_swarm_rules_from_cache();
    }
    Ok(true)
}

pub fn run_config(opts: &InstallerOptions) -> Result<(), String> {
    let updater_cache_dir = get_updater_cache_dir();
    let owned_dirs = if env_trimmed("AGY_FAST_CACHE_DIR").is_some() {
        vec![updater_cache_dir.clone()]
    } else {
        let mut dirs = Vec::new();
        if let Some(p) = updater_cache_dir.parent() {
            dirs.push(p.to_path_buf());
        }
        dirs.push(updater_cache_dir.clone());
        dirs
    };
    let safe_check = verify_safe_cache_dir(&updater_cache_dir, &owned_dirs);
    let prev_cfg = safe_check
        .safe_dir
        .as_deref()
        .and_then(|d| read_safe_cache_config_json(d, false).ok().flatten())
        .unwrap_or_default();
    let prev_repo_url = prev_cfg
        .get("repoUrl")
        .and_then(Value::as_str)
        .and_then(parse_repo_url_value);
    let prev_tool_profile = prev_cfg
        .get("toolProfile")
        .and_then(Value::as_str)
        .and_then(parse_tool_profile_value);
    let cleared_custom_repo = prev_repo_url
        .as_deref()
        .is_some_and(|r| r != DEFAULT_REPO_URL)
        && (opts.reset || opts.clear_repo_url);

    let (cfg_path, cfg) = if opts.reset {
        write_updater_config_file(&Map::new(), CONFIG_PREFERENCE_KEYS)?
    } else {
        let (patch, delete_keys) = build_patch_from_opts(opts, true);
        if !patch.is_empty() || !delete_keys.is_empty() {
            write_updater_config_file(&patch, &delete_keys)?
        } else {
            (updater_cache_dir.join("config.json"), prev_cfg)
        }
    };

    let res = resolve_effective_config(&cfg);
    let eff = &res.effective;
    let resolved_dst = resolve_path(&opts.target_dir.to_string_lossy(), None);
    let is_global_target = !opts.is_project && !opts.is_custom_target;

    let mut applied_tool_loading_note = String::new();
    let should_sync_mcp = !opts.tool_loading.is_empty()
        || !opts.tool_profile.is_empty()
        || !opts.node_path.is_empty()
        || opts.reset;
    if should_sync_mcp {
        let target_loading = if opts.tool_loading.is_empty() {
            eff.get("toolLoading")
                .and_then(Value::as_str)
                .unwrap_or("eager")
        } else {
            opts.tool_loading.as_str()
        };
        let target_profile = if opts.tool_profile.is_empty() {
            eff.get("toolProfile")
                .and_then(Value::as_str)
                .unwrap_or("full")
        } else {
            opts.tool_profile.as_str()
        };
        let target_node_path = if opts.node_path.is_empty() {
            eff.get("nodePath")
                .and_then(Value::as_str)
                .unwrap_or("auto")
        } else {
            opts.node_path.as_str()
        };
        let is_native_target = is_native_rust_plugin_install(&resolved_dst);
        let explicit_node_override = parse_node_path_value(&opts.node_path).is_some()
            || env_trimmed("AGY_FAST_NODE_PATH")
                .as_deref()
                .and_then(parse_node_path_value)
                .is_some();
        let effective_cmd = if target_node_path == "auto" {
            if is_native_target {
                None
            } else if !opts.node_path.is_empty() || opts.reset {
                Some("node")
            } else {
                None
            }
        } else if is_native_target {
            if explicit_node_override && is_native_mcp_command(target_node_path) {
                Some(target_node_path)
            } else {
                None
            }
        } else {
            Some(target_node_path)
        };
        let apply_res = mcp_config::apply_tool_loading_to_copied_plugin_dir(
            &resolved_dst,
            target_loading,
            target_profile,
            effective_cmd,
        )?;
        if apply_res.applied
            && !is_native_target
            && let Some(cmd) = effective_cmd
        {
            let _ = mcp_config::apply_command_to_copied_hooks(&resolved_dst, cmd);
        }
        let has_tool_pref_change =
            !opts.tool_loading.is_empty() || !opts.tool_profile.is_empty() || opts.reset;
        let pref_desc = if has_tool_pref_change {
            if opts.reset {
                if prev_tool_profile.is_some() || target_profile != "full" {
                    format!("toolLoading='{target_loading}', toolProfile='{target_profile}'")
                } else {
                    format!("toolLoading to '{target_loading}'")
                }
            } else if !opts.tool_loading.is_empty() && !opts.tool_profile.is_empty() {
                format!("toolLoading='{target_loading}', toolProfile='{target_profile}'")
            } else if !opts.tool_profile.is_empty() {
                format!("toolProfile='{target_profile}'")
            } else {
                format!("toolLoading='{target_loading}'")
            }
        } else {
            format!("nodePath='{target_node_path}'")
        };
        let verb = if opts.reset { "Reset" } else { "Saved" };
        if apply_res.applied {
            if is_global_target && !opts.skip_acp {
                for iso in doctor::discover_isolated_plugin_dirs(&resolved_dst) {
                    let iso_native = is_native_rust_plugin_install(&iso.plugin_dir);
                    let iso_cmd = if iso_native { None } else { effective_cmd };
                    let _ = mcp_config::apply_tool_loading_to_copied_plugin_dir(
                        &iso.plugin_dir,
                        target_loading,
                        target_profile,
                        iso_cmd,
                    );
                    if !iso_native && let Some(cmd) = iso_cmd {
                        let _ = mcp_config::apply_command_to_copied_hooks(&iso.plugin_dir, cmd);
                    }
                }
            }
            if has_tool_pref_change {
                let profile_part = if !opts.tool_profile.is_empty()
                    || target_profile != "full"
                    || (opts.reset && prev_tool_profile.is_some_and(|p| p != "full"))
                {
                    format!(" (profile='{target_profile}')")
                } else {
                    String::new()
                };
                applied_tool_loading_note = format!(
                    "Applied '{target_loading}' mode{profile_part} to {} (start a new session to take effect).",
                    resolved_dst.join("mcp_config.json").display()
                );
            } else if is_native_target {
                applied_tool_loading_note = format!(
                    "Preserved native binary command in {} and hooks.json (pure-Rust install ignores nodePath='{target_node_path}').",
                    resolved_dst.join("mcp_config.json").display()
                );
            } else {
                let cmd_disp = effective_cmd.unwrap_or("node");
                applied_tool_loading_note = format!(
                    "Applied nodePath='{target_node_path}' ({cmd_disp}) to {} and hooks.json (start a new session to take effect).",
                    resolved_dst.join("mcp_config.json").display()
                );
            }
        } else {
            match apply_res.reason {
                Some(reason @ ("symlink" | "git-clone")) => {
                    applied_tool_loading_note = format!(
                        "{verb} {pref_desc} in config.json (skipped rewriting {}/mcp_config.json because it is a {reason}; edit manually or reinstall as a copied install).",
                        resolved_dst.display()
                    );
                }
                Some("missing") => {
                    applied_tool_loading_note = format!(
                        "{verb} {pref_desc} in config.json (plugin not yet installed at {}; will apply on next install/update).",
                        resolved_dst.display()
                    );
                }
                Some("unmanaged") => {
                    applied_tool_loading_note = format!(
                        "Skipped rewriting {}/mcp_config.json because the target has no valid {PLUGIN_NAME} plugin.json.",
                        resolved_dst.display()
                    );
                }
                Some("invalid-mcp-config") => {
                    applied_tool_loading_note = format!(
                        "{verb} {pref_desc} in config.json (skipped rewriting {}/mcp_config.json because it is missing or invalid).",
                        resolved_dst.display()
                    );
                }
                _ => {}
            }
        }
    }

    let mut applied_rules_profile_note = String::new();
    if !opts.rules_profile.is_empty() || opts.reset {
        let target_rules = if opts.rules_profile.is_empty() {
            eff.get("rulesProfile")
                .and_then(Value::as_str)
                .unwrap_or("default")
        } else {
            opts.rules_profile.as_str()
        };
        let (applied, reason) =
            rules::apply_rules_profile_to_copied_plugin_dir(&resolved_dst, target_rules, None)?;
        let verb = if opts.reset { "Reset" } else { "Saved" };
        if applied {
            if is_global_target && !opts.skip_acp {
                for iso in doctor::discover_isolated_plugin_dirs(&resolved_dst) {
                    let _ = rules::apply_rules_profile_to_copied_plugin_dir(
                        &iso.plugin_dir,
                        target_rules,
                        None,
                    );
                }
            }
            applied_rules_profile_note = format!(
                "Applied rulesProfile='{target_rules}' to {} (start a new session to take effect).",
                resolved_dst.join("rules").join("AGENTS.md").display()
            );
        } else {
            match reason {
                Some(r @ ("symlink" | "git-clone")) => {
                    applied_rules_profile_note = format!(
                        "{verb} rulesProfile='{target_rules}' in config.json (skipped rewriting {}/rules/AGENTS.md because it is a {r}; reinstall as a copied install to switch bundled rules).",
                        resolved_dst.display()
                    );
                }
                Some("missing") => {
                    applied_rules_profile_note = format!(
                        "{verb} rulesProfile='{target_rules}' in config.json (plugin not yet installed at {}; will apply on next install/update).",
                        resolved_dst.display()
                    );
                }
                Some("unmanaged") => {
                    applied_rules_profile_note = format!(
                        "{verb} rulesProfile='{target_rules}' in config.json (skipped rewriting rules because {} has no valid {PLUGIN_NAME} plugin.json).",
                        resolved_dst.display()
                    );
                }
                Some("missing-default-source") => {
                    applied_rules_profile_note = format!(
                        "{verb} rulesProfile='{target_rules}' in config.json (could not find default rules backup; run 'install' or 'update --force' to restore default rules/AGENTS.md)."
                    );
                }
                _ => {}
            }
        }
    }

    let mut swarm_rules_cleanup_note = String::new();
    if opts.swarm_rules == Some(false) || opts.reset {
        let cleaned = rules::cleanup_tracked_swarm_rules_from_cache();
        let total = cleaned.cleaned_files + cleaned.deleted_files;
        if total > 0 || cleaned.cleaned_excludes > 0 {
            swarm_rules_cleanup_note = format!(
                "Cleaned Swarm CLI rules from {total} workspace GEMINI.md file(s) ({} deleted, {} stripped, {} git exclude(s) removed).",
                cleaned.deleted_files, cleaned.cleaned_files, cleaned.cleaned_excludes
            );
        }
    }

    let mut tag_pin_note = String::new();
    if cleared_custom_repo {
        let state_path = get_updater_state_path(Some(&resolved_dst));
        if let Some(state) = read_json_safe(&state_path)
            && let Some(pins) = state.get("knownTagCommits").and_then(Value::as_object)
            && !pins.is_empty()
        {
            tag_pin_note = format!(
                "Note: {} existing tag pin(s) remain in {}; remove or edit that file if switching between repositories with diverged release tags.",
                pins.len(),
                state_path.display()
            );
        }
    }

    if opts.json {
        let mut payload = Map::new();
        payload.insert(
            String::from("configPath"),
            Value::String(cfg_path.to_string_lossy().into_owned()),
        );
        payload.insert(String::from("saved"), Value::Object(cfg));
        payload.insert(String::from("effective"), Value::Object(res.effective));
        payload.insert(
            String::from("envOverrides"),
            Value::Object(res.env_overrides),
        );
        if !res.invalid_env_overrides.is_empty() {
            payload.insert(
                String::from("invalidEnvOverrides"),
                Value::Object(res.invalid_env_overrides),
            );
        }
        if !applied_tool_loading_note.is_empty() {
            payload.insert(
                String::from("appliedToolLoadingNote"),
                Value::String(applied_tool_loading_note),
            );
        }
        if !applied_rules_profile_note.is_empty() {
            payload.insert(
                String::from("appliedRulesProfileNote"),
                Value::String(applied_rules_profile_note),
            );
        }
        if !swarm_rules_cleanup_note.is_empty() {
            payload.insert(
                String::from("swarmRulesCleanupNote"),
                Value::String(swarm_rules_cleanup_note),
            );
        }
        if !tag_pin_note.is_empty() {
            payload.insert(String::from("tagPinNote"), Value::String(tag_pin_note));
        }
        let serialized = serde_json::to_string_pretty(&Value::Object(payload))
            .map_err(|e| format!("Failed to serialize JSON output: {e}"))?;
        println!("{serialized}");
    } else if !opts.quiet {
        let env_note = |key: &str| -> String {
            res.env_overrides
                .get(key)
                .and_then(Value::as_str)
                .map_or_else(String::new, |v| format!(" (overridden by {v} env)"))
        };
        let get_s = |key: &str, default: &str| -> String {
            eff.get(key)
                .and_then(Value::as_str)
                .unwrap_or(default)
                .to_owned()
        };
        println!("agy-fast config ({}):", cfg_path.display());
        println!(
            "  - autoUpdate        : {}{}",
            get_s("autoUpdate", "notify"),
            env_note("autoUpdate")
        );
        println!(
            "  - checkIntervalHours: {}{}",
            eff.get("checkIntervalHours")
                .map_or_else(|| String::from("4"), Value::to_string),
            env_note("checkIntervalHours")
        );
        println!(
            "  - channel           : {}{}",
            get_s("channel", "release"),
            env_note("channel")
        );
        println!(
            "  - repoUrl           : {}{}",
            get_s("repoUrl", DEFAULT_REPO_URL),
            env_note("repoUrl")
        );
        println!(
            "  - editsFormat       : {}{}",
            get_s("editsFormat", "auto"),
            env_note("editsFormat")
        );
        println!(
            "  - toolLoading       : {}{}",
            get_s("toolLoading", "eager"),
            env_note("toolLoading")
        );
        println!(
            "  - toolProfile       : {}{}",
            get_s("toolProfile", "full"),
            env_note("toolProfile")
        );
        println!(
            "  - rulesProfile      : {}{}",
            get_s("rulesProfile", "default"),
            env_note("rulesProfile")
        );
        println!(
            "  - nodePath          : {}{}",
            get_s("nodePath", "auto"),
            env_note("nodePath")
        );
        let spill_on = eff.get("spill").and_then(Value::as_bool).unwrap_or(true);
        println!(
            "  - spill             : {}{}",
            if spill_on {
                "on (save >8.8 KB tool outputs to private cache)"
            } else {
                "off"
            },
            env_note("spill")
        );
        let swarm_on = eff
            .get("swarmRules")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        println!(
            "  - swarmRules        : {}{}",
            if swarm_on {
                "on (inject workspace GEMINI.md via SessionStart)"
            } else {
                "off"
            },
            env_note("swarmRules")
        );
        if let Some(bad) = res
            .invalid_env_overrides
            .get("repoUrl")
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
        {
            let compact: String = bad
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(80)
                .collect();
            println!(
                "  Warning: AGY_FAST_REPO=\"{compact}\" is invalid (updater checks will fail until unset or fixed)."
            );
        }
        if let Some(bad) = res
            .invalid_env_overrides
            .get("nodePath")
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
        {
            let compact: String = bad
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(80)
                .collect();
            println!(
                "  Warning: AGY_FAST_NODE_PATH=\"{compact}\" is invalid (expected: auto | node | absolute path)."
            );
        }
        if opts.reset {
            println!("  Reset persisted preferences in config.json.");
        }
        for note in [
            applied_tool_loading_note,
            applied_rules_profile_note,
            swarm_rules_cleanup_note,
            tag_pin_note,
        ] {
            if !note.is_empty() {
                println!("  {note}");
            }
        }
    }

    Ok(())
}
