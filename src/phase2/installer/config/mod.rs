//! `config` subcommand, `config.json` read/write/validation, and environment/path resolution.

mod resolve;
mod run;

pub(crate) use resolve::{load_updater_config_map, resolve_install_prefs};
pub use resolve::{
    resolve_effective_config, resolve_effective_node_path, resolve_effective_rules_profile,
    resolve_effective_tool_loading, resolve_effective_tool_profile,
};
pub(crate) use run::persist_config_patch_from_opts;
pub use run::{copied_plugin_skip_reason, run_config};

use std::fs::{self, Metadata, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::{
    MAX_CONFIG_FILE_BYTES, PLUGIN_NAME, SPILL_CONFIG_MAX_BYTES, canonicalize_existing_path,
    has_control_chars, is_owned_by_current_user, is_safe_owned_entry, lstat_safe, now_epoch_ms,
    read_file_nofollow_bounded_string, to_compare_path,
};
use crate::utils::fs_utils::{
    expand_home, normalize_lexical, read_regular_file_nofollow_bounded, resolve_path,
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

pub(super) fn env_trimmed(key: &str) -> Option<String> {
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
