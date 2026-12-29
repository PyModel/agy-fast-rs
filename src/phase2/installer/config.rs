//! `config` subcommand, `config.json` read/write/validation, and environment/path resolution.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::super::updater;
pub use super::super::updater::{is_valid_repo_url_format, parse_update_channel};
use super::{
    CONFIG_PREFERENCE_KEYS, DEFAULT_CHECK_INTERVAL_HOURS, DEFAULT_REPO_URL, InstallerOptions,
    PLUGIN_NAME, doctor, has_control_chars, is_safe_owned_entry, lstat_safe, mcp_config,
    path_exists, rules,
};
use crate::utils::fs_utils::{main_home_cache_dir, resolve_agy_fast_cache_dir, resolve_path};
use crate::utils::saved_settings::main_home_setting;

#[derive(Debug, Clone)]
pub struct SpillCachePaths {
    pub cache_dir: PathBuf,
    pub spill_dir: PathBuf,
    pub strict_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct SafeCacheDirCheck {
    pub safe_dir: Option<PathBuf>,
    pub unsafe_path: bool,
}

#[derive(Debug, Clone)]
pub struct EffectiveConfigResolution {
    pub saved: Map<String, Value>,
    pub effective: Map<String, Value>,
    pub env_overrides: Map<String, Value>,
    pub invalid_env_overrides: Map<String, Value>,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedInstallPrefs {
    pub tool_loading: String,
    pub tool_profile: String,
    pub rules_profile: String,
}

pub(super) struct SafeCacheFlagProbe {
    pub(super) paths: Option<SpillCachePaths>,
    pub(super) safe_dir: Option<PathBuf>,
    pub(super) enabled: bool,
    pub(super) source: &'static str,
    pub(super) env_value: Option<String>,
    pub(super) has_raw_env: bool,
    pub(super) unsafe_path: bool,
}

pub(crate) fn env_trimmed(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}
pub(crate) fn get_home_dir() -> PathBuf {
    updater::get_home_dir(&updater::current_env())
}
pub(crate) fn get_global_plugin_dir() -> PathBuf {
    get_home_dir()
        .join(".gemini/config/plugins")
        .join(PLUGIN_NAME)
}
pub(crate) fn get_updater_cache_dir() -> PathBuf {
    updater::get_updater_paths(&updater::current_env(), None).cache_dir
}
pub(crate) fn get_updater_state_path(t: Option<&Path>) -> PathBuf {
    updater::get_updater_paths(&updater::current_env(), t).state_file
}

#[must_use]
pub fn resolve_plugin_root() -> PathBuf {
    for key in ["PLUGIN_ROOT", "AGY_PLUGIN_ROOT"] {
        if let Some(v) = env_trimmed(key)
            && !has_control_chars(&v)
        {
            return resolve_path(&v, None);
        }
    }
    if let Some(gh) = env_trimmed("GEMINI_HOME")
        && !has_control_chars(&gh)
    {
        return resolve_path(&gh, None)
            .join("config/plugins")
            .join(PLUGIN_NAME);
    }
    get_global_plugin_dir()
}

#[must_use]
pub fn resolve_spill_cache_paths() -> Option<SpillCachePaths> {
    let r = resolve_agy_fast_cache_dir::<std::collections::hash_map::RandomState>(
        None,
        Some("spills"),
        true,
    )?;
    Some(SpillCachePaths {
        cache_dir: r.cache_dir,
        spill_dir: r.target_dir,
        strict_dirs: r.strict_dirs,
    })
}

#[must_use]
pub fn read_json_safe(p: &Path) -> Option<Map<String, Value>> {
    updater::state::read_json_map(p, false)
}
#[must_use]
pub fn parse_auto_update_mode(raw: &str) -> Option<&'static str> {
    updater::parse_auto_update_mode(raw).map(updater::AutoUpdateMode::as_str)
}
#[must_use]
pub fn parse_tool_loading_value(raw: &str) -> Option<&'static str> {
    updater::parse_tool_loading_mode(raw).map(updater::ToolLoadingMode::as_str)
}
#[must_use]
pub fn parse_tool_profile_value(raw: &str) -> Option<&'static str> {
    updater::parse_tool_profile(raw).map(updater::ToolProfile::as_str)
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
pub fn parse_spill_flag_value(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some(true),
        "off" | "false" | "0" => Some(false),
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
pub fn parse_spill_value(val: &Value) -> Option<bool> {
    match val {
        Value::Bool(b) => Some(*b),
        Value::String(s) => parse_swarm_rules_flag_value(s),
        _ => None,
    }
}
#[must_use]
pub fn parse_swarm_rules_value(val: &Value) -> Option<bool> {
    parse_spill_value(val)
}

fn num_json(v: f64) -> Value {
    if (v - v.trunc()).abs() < f64::EPSILON && v >= 0.0 {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "exact integer in 0.01..=720"
        )]
        let u = v as u64;
        json!(u)
    } else {
        json!(v)
    }
}

#[must_use]
pub fn verify_safe_cache_dir(cache_dir: &Path, owned_dirs: &[PathBuf]) -> SafeCacheDirCheck {
    let bad = |u| SafeCacheDirCheck {
        safe_dir: None,
        unsafe_path: u,
    };
    let ds = cache_dir.to_string_lossy();
    if ds.is_empty() || has_control_chars(&ds) {
        return bad(false);
    }
    for dir in owned_dirs {
        let Some(st) = lstat_safe(dir) else {
            return bad(false);
        };
        if !is_safe_owned_entry(&st, "dir") {
            return bad(true);
        }
    }
    let Ok(real) = fs::canonicalize(cache_dir) else {
        return bad(false);
    };
    match lstat_safe(&real) {
        Some(st) if is_safe_owned_entry(&st, "dir") => SafeCacheDirCheck {
            safe_dir: Some(real),
            unsafe_path: false,
        },
        Some(_) => bad(true),
        None => bad(false),
    }
}

pub(super) fn probe_safe_cache_bool_flag(
    env_var: &str,
    json_key: &str,
    default_enabled: bool,
    parse_env: fn(&str) -> Option<bool>,
    parse_json: fn(&Value) -> Option<bool>,
) -> SafeCacheFlagProbe {
    let paths = resolve_spill_cache_paths();
    let raw_env = env_trimmed(env_var);
    let check = paths.as_ref().map_or(
        SafeCacheDirCheck {
            safe_dir: None,
            unsafe_path: false,
        },
        |p| {
            verify_safe_cache_dir(
                &p.cache_dir,
                &p.strict_dirs[..p.strict_dirs.len().saturating_sub(1)],
            )
        },
    );
    let (mut enabled, mut source, mut env_value) = (default_enabled, "default", None);
    if let Some(ref raw) = raw_env
        && let Some(p) = parse_env(raw)
    {
        (enabled, source, env_value) = (p, "env", Some(raw.clone()));
    } else if let Some(v) = check
        .safe_dir
        .as_deref()
        .and_then(|d| updater::state::read_json_map(&d.join("config.json"), true))
        .and_then(|m| m.get(json_key).and_then(parse_json))
        .or_else(|| main_home_setting(None, json_key, parse_json))
    {
        (enabled, source) = (v, "config");
    }
    SafeCacheFlagProbe {
        paths,
        safe_dir: check.safe_dir,
        unsafe_path: check.unsafe_path,
        enabled,
        source,
        env_value,
        has_raw_env: raw_env.is_some(),
    }
}

pub fn write_updater_config_file(
    patch: &Map<String, Value>,
    delete_keys: &[&str],
) -> Result<(PathBuf, Map<String, Value>), String> {
    updater::state::write_updater_config_map(patch, delete_keys, &updater::current_env())
}
pub(crate) fn load_updater_config_map() -> Map<String, Value> {
    read_json_safe(&get_updater_cache_dir().join("config.json")).unwrap_or_default()
}

type StrSpec = (
    &'static str,
    &'static str,
    fn(&str) -> Option<&'static str>,
    &'static str,
);
type BoolSpec = (
    &'static str,
    &'static str,
    fn(&str) -> Option<bool>,
    fn(&Value) -> Option<bool>,
    bool,
);

#[optimize(size)]
pub fn resolve_effective_config(cfg: &Map<String, Value>) -> EffectiveConfigResolution {
    let (mut saved, mut eff, mut overrides) = (Map::new(), Map::new(), Map::new());
    let mut put = |k: &str, ev: &str, sv: Option<Value>, fv: Option<Value>, def: Value| {
        saved.insert(k.into(), sv.clone().unwrap_or(Value::Null));
        if fv.is_some() {
            overrides.insert(k.into(), json!(ev));
        }
        eff.insert(k.into(), fv.or(sv).unwrap_or(def));
    };
    let str_specs: &[StrSpec] = &[
        (
            "autoUpdate",
            "AGY_FAST_AUTO_UPDATE",
            parse_auto_update_mode,
            "auto",
        ),
        (
            "channel",
            "AGY_FAST_UPDATE_CHANNEL",
            parse_update_channel,
            "release",
        ),
        (
            "editsFormat",
            "AGY_FAST_EDITS_FORMAT",
            parse_edits_format,
            "auto",
        ),
        (
            "toolLoading",
            "AGY_FAST_TOOL_LOADING",
            parse_tool_loading_value,
            "eager",
        ),
        (
            "toolProfile",
            "AGY_FAST_PROFILE",
            parse_tool_profile_value,
            "full",
        ),
        (
            "rulesProfile",
            "AGY_FAST_RULES_PROFILE",
            rules::parse_rules_profile_value,
            "default",
        ),
    ];
    for &(k, ev, parse, def) in str_specs {
        put(
            k,
            ev,
            cfg.get(k)
                .and_then(Value::as_str)
                .and_then(parse)
                .map(|v| json!(v)),
            env_trimmed(ev).as_deref().and_then(parse).map(|v| json!(v)),
            json!(def),
        );
    }
    let clamp_h = |v: f64| (v.is_finite() && v >= 0.01).then(|| num_json(v.clamp(0.01, 720.0)));
    put(
        "checkIntervalHours",
        "AGY_FAST_UPDATE_INTERVAL_HOURS",
        cfg.get("checkIntervalHours")
            .and_then(Value::as_f64)
            .and_then(clamp_h),
        env_trimmed("AGY_FAST_UPDATE_INTERVAL_HOURS")
            .and_then(|s| s.parse::<f64>().ok())
            .and_then(clamp_h),
        num_json(DEFAULT_CHECK_INTERVAL_HOURS),
    );
    let raw_repo = env_trimmed("AGY_FAST_REPO");
    let prepo =
        |s: &str| is_valid_repo_url_format(s.trim()).then(|| Value::String(s.trim().into()));
    let env_repo = raw_repo.as_deref().and_then(prepo);
    put(
        "repoUrl",
        "AGY_FAST_REPO",
        cfg.get("repoUrl").and_then(Value::as_str).and_then(prepo),
        env_repo.clone(),
        json!(DEFAULT_REPO_URL),
    );

    let ps_env = |s: &str| {
        Some(!matches!(
            s.to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        ))
    };
    let bool_specs: &[BoolSpec] = &[
        ("spill", "AGY_FAST_SPILL", ps_env, parse_spill_value, true),
        (
            "swarmRules",
            "AGY_FAST_SWARM_RULES",
            parse_swarm_rules_flag_value,
            parse_swarm_rules_value,
            false,
        ),
        (
            "routingReminders",
            crate::runtime::routing_hook::ROUTING_REMINDERS_ENV,
            parse_swarm_rules_flag_value,
            parse_swarm_rules_value,
            true,
        ),
        (
            "telemetry",
            "AGY_FAST_TELEMETRY",
            crate::utils::telemetry::parse_telemetry_flag_str,
            crate::utils::telemetry::parse_telemetry_bool_value,
            true,
        ),
    ];
    for &(k, ev, pe, pv, def) in bool_specs {
        put(
            k,
            ev,
            cfg.get(k).and_then(pv).map(Value::Bool),
            env_trimmed(ev).as_deref().and_then(pe).map(Value::Bool),
            Value::Bool(def),
        );
    }
    let mut invalid = Map::new();
    if let Some(raw) = raw_repo
        && env_repo.is_none()
    {
        invalid.insert(
            "repoUrl".into(),
            json!({ "envVar": "AGY_FAST_REPO", "value": raw }),
        );
    }
    EffectiveConfigResolution {
        saved,
        effective: eff,
        env_overrides: overrides,
        invalid_env_overrides: invalid,
    }
}

pub(crate) fn resolve_install_prefs(tl: &str, tp: &str, rp: &str) -> ResolvedInstallPrefs {
    let eff = resolve_effective_config(&load_updater_config_map()).effective;
    let pick = |exp: &str, parse: fn(&str) -> Option<&'static str>, k: &str, def: &str| {
        parse(exp).map_or_else(
            || eff.get(k).and_then(Value::as_str).unwrap_or(def).into(),
            str::to_string,
        )
    };
    ResolvedInstallPrefs {
        tool_loading: pick(tl, parse_tool_loading_value, "toolLoading", "eager"),
        tool_profile: pick(tp, parse_tool_profile_value, "toolProfile", "full"),
        rules_profile: pick(
            rp,
            rules::parse_rules_profile_value,
            "rulesProfile",
            "default",
        ),
    }
}

#[must_use]
pub fn copied_plugin_skip_reason(plugin_dir: &Path) -> Option<&'static str> {
    let Some(st) = lstat_safe(plugin_dir) else {
        return Some("missing");
    };
    if st.file_type().is_symlink() {
        return Some("symlink");
    }
    if !st.is_dir() {
        return Some("unmanaged");
    }
    if path_exists(&plugin_dir.join(".git")) {
        return Some("git-clone");
    }
    let mf = plugin_dir.join("plugin.json");
    let ok = lstat_safe(&mf).is_some_and(|m| m.is_file())
        && read_json_safe(&mf)
            .and_then(|m| m.get("name")?.as_str().map(str::to_string))
            .as_deref()
            == Some(PLUGIN_NAME);
    (!ok).then_some("unmanaged")
}

fn build_patch(
    opts: &InstallerOptions,
    include_repo: bool,
) -> (Map<String, Value>, Vec<&'static str>) {
    let (mut patch, mut dels) = (Map::new(), Vec::new());
    for (k, v) in [
        ("autoUpdate", &opts.auto_update),
        ("editsFormat", &opts.edits_format),
        ("toolLoading", &opts.tool_loading),
        ("toolProfile", &opts.tool_profile),
        ("rulesProfile", &opts.rules_profile),
    ] {
        if !v.is_empty() {
            patch.insert(k.into(), json!(v));
        }
    }
    if include_repo {
        if !opts.channel.is_empty() {
            patch.insert("channel".into(), json!(opts.channel));
        }
        if !opts.repo_url.is_empty() {
            patch.insert("repoUrl".into(), json!(opts.repo_url));
        }
        if opts.clear_repo_url {
            dels.push("repoUrl");
        }
    }
    if let Some(h) = opts.interval_hours {
        patch.insert("checkIntervalHours".into(), num_json(h));
    }
    for (k, v) in [
        ("spill", opts.spill),
        ("swarmRules", opts.swarm_rules),
        ("routingReminders", opts.routing_reminders),
        ("telemetry", opts.telemetry),
    ] {
        if let Some(b) = v {
            patch.insert(k.into(), Value::Bool(b));
        }
    }
    (patch, dels)
}

/// Purges cached spill files across every home governed by `config.json` (`~/.gemini`, the active
/// `GEMINI_HOME`, and optionally discovered isolated ACP profiles) unless an explicit spill/cache
/// dir override restricts the scope.
#[optimize(size)]
fn purge_all_spill_files(include_isolated_acp: bool) -> usize {
    if env_trimmed("AGY_FAST_SPILL_DIR").is_some() || env_trimmed("AGY_FAST_CACHE_DIR").is_some() {
        return crate::utils::spill::purge_spill_files(None);
    }
    let mut homes = Vec::from_iter(resolve_agy_fast_cache_dir(
        None::<&HashMap<String, String>>,
        None,
        true,
    ));
    homes.extend(main_home_cache_dir(None::<&HashMap<String, String>>));
    if include_isolated_acp {
        let isolated = doctor::discover_isolated_plugin_dirs(&get_global_plugin_dir());
        homes.extend(isolated.iter().filter_map(|iso| {
            let root = iso.gemini_root.to_string_lossy().into_owned();
            let env = HashMap::from([("GEMINI_HOME".to_owned(), root)]);
            resolve_agy_fast_cache_dir(Some(&env), None, false)
        }));
    }
    let mut seen = HashSet::new();
    let mut removed = 0usize;
    for home in homes {
        if seen.insert(home.cache_dir.clone()) {
            removed += crate::utils::spill::purge_spill_files_in_cache_dir(
                &home.cache_dir,
                &home.strict_dirs,
            );
        }
    }
    removed
}

/// Only a failed preference write is eligible for the post-update warning.
pub(super) struct PersistOutcome {
    pub(super) cleanup: Result<(), String>,
}

pub(super) fn persist_config_patch_from_opts_with_env(
    opts: &InstallerOptions,
    include_repo: bool,
    env: &updater::EnvMap,
) -> Result<PersistOutcome, String> {
    let (patch, dels) = build_patch(opts, include_repo);
    if patch.is_empty() && dels.is_empty() {
        return Ok(PersistOutcome { cleanup: Ok(()) });
    }
    let _ = updater::state::write_updater_config_map(&patch, &dels, env)?;
    if opts.spill == Some(false) {
        let include_isolated_acp = !opts.is_project && !opts.is_custom_target && !opts.skip_acp;
        let _ = purge_all_spill_files(include_isolated_acp);
    }
    let cleanup = if opts.swarm_rules == Some(false) {
        cleanup_after_config().1
    } else {
        Ok(())
    };
    Ok(PersistOutcome { cleanup })
}

pub(super) fn persist_config_patch_from_opts(
    opts: &InstallerOptions,
    include_repo: bool,
) -> Result<PersistOutcome, String> {
    persist_config_patch_from_opts_with_env(opts, include_repo, &updater::current_env())
}

/// Installation checks run even after a config error. Keep both diagnostics if both fail.
pub(super) fn finish_action<T>(
    action: Result<T, String>,
    config: Result<(), String>,
) -> Result<T, String> {
    match (action, config) {
        (result, Ok(())) => result,
        (Ok(_), Err(message)) => Err(message),
        (Err(error), Err(message)) => Err(format!("{error}\n{message}")),
    }
}

fn cleanup_after_config() -> (rules::SwarmCleanupSummary, Result<(), String>) {
    let (summary, result) =
        rules::cleanup_status(true, "run 'agy-fast config --swarm-rules off' again");
    (summary, result.map_err(|e| format!("Config saved. {e}")))
}

#[optimize(size)]
pub(super) fn run_config_command(
    opts: &InstallerOptions,
    json_mode: &mut Option<bool>,
) -> Result<(), String> {
    let (cfg_path, cfg) = if opts.reset {
        write_updater_config_file(&Map::new(), CONFIG_PREFERENCE_KEYS)?
    } else {
        let (patch, dels) = build_patch(opts, true);
        if !patch.is_empty() || !dels.is_empty() {
            write_updater_config_file(&patch, &dels)?
        } else {
            (
                get_updater_cache_dir().join("config.json"),
                load_updater_config_map(),
            )
        }
    };
    let res = resolve_effective_config(&cfg);
    let eff = &res.effective;
    let dst = resolve_path(&opts.target_dir.to_string_lossy(), None);
    let iso_dirs = if !opts.is_project && !opts.is_custom_target && !opts.skip_acp {
        doctor::discover_isolated_plugin_dirs(&dst)
    } else {
        Vec::new()
    };
    let verb = if opts.reset { "Reset" } else { "Saved" };
    let pick = |f: &str, k: &str, d: &str| {
        if f.is_empty() {
            eff.get(k).and_then(Value::as_str).unwrap_or(d).to_owned()
        } else {
            f.to_owned()
        }
    };
    let mut notes: Vec<(&str, String)> = Vec::new();

    if !opts.tool_loading.is_empty() || !opts.tool_profile.is_empty() || opts.reset {
        let (tl, tp) = (
            pick(&opts.tool_loading, "toolLoading", "eager"),
            pick(&opts.tool_profile, "toolProfile", "full"),
        );
        let ar = mcp_config::apply_tool_loading_to_copied_plugin_dir(&dst, &tl, &tp, None)?;
        let note = if ar.applied {
            for iso in &iso_dirs {
                let _ = mcp_config::apply_tool_loading_to_copied_plugin_dir(
                    &iso.plugin_dir,
                    &tl,
                    &tp,
                    None,
                );
            }
            format!(
                "Applied '{tl}' (profile='{tp}') to {}.",
                dst.join("mcp_config.json").display()
            )
        } else {
            format!(
                "{verb} toolLoading='{tl}', toolProfile='{tp}' in config.json (skipped mcp_config.json: {}).",
                ar.reason.unwrap_or("skipped")
            )
        };
        notes.push(("appliedToolLoadingNote", note));
    }
    if !opts.rules_profile.is_empty() || opts.reset {
        let tr = pick(&opts.rules_profile, "rulesProfile", "default");
        let (ok, reason) = rules::apply_rules_profile_to_copied_plugin_dir(&dst, &tr, None)?;
        let note = if ok {
            for iso in &iso_dirs {
                let _ = rules::apply_rules_profile_to_copied_plugin_dir(&iso.plugin_dir, &tr, None);
            }
            format!(
                "Applied rulesProfile='{tr}' to {}.",
                dst.join("rules/AGENTS.md").display()
            )
        } else {
            format!(
                "{verb} rulesProfile='{tr}' in config.json (skipped rules/AGENTS.md: {}).",
                reason.unwrap_or("skipped")
            )
        };
        notes.push(("appliedRulesProfileNote", note));
    }
    let mut cleanup = Ok(());
    if opts.swarm_rules == Some(false) || opts.reset {
        let (c, result) = cleanup_after_config();
        cleanup = result;
        if let Err(message) = &cleanup {
            if opts.json {
                notes.push(("swarmRulesCleanupNote", message.clone()));
            }
        } else if c.cleaned_files + c.deleted_files > 0 || c.cleaned_excludes > 0 {
            notes.push((
                "swarmRulesCleanupNote",
                format!(
                    "Cleaned Swarm CLI rules from {} workspace file(s) ({} exclude(s)).",
                    c.cleaned_files + c.deleted_files,
                    c.cleaned_excludes
                ),
            ));
        }
    }
    if opts.spill == Some(false) {
        let include_isolated_acp = !opts.is_project && !opts.is_custom_target && !opts.skip_acp;
        let removed = purge_all_spill_files(include_isolated_acp);
        if removed > 0 {
            notes.push((
                "spillCleanupNote",
                format!("Removed {removed} cached spill file(s)."),
            ));
        }
    }

    if opts.json {
        let mut p = json!({ "configPath": cfg_path.to_string_lossy(), "saved": cfg, "effective": res.effective, "envOverrides": res.env_overrides });
        if let Some(m) = p.as_object_mut() {
            if let Err(error) = &cleanup {
                m.insert("ok".into(), Value::Bool(false));
                m.insert("error".into(), Value::String(error.clone()));
            }
            if !res.invalid_env_overrides.is_empty() {
                m.insert(
                    "invalidEnvOverrides".into(),
                    Value::Object(res.invalid_env_overrides),
                );
            }
            for (k, v) in notes {
                m.insert(k.into(), Value::String(v));
            }
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&p).map_err(|e| format!("Serialize JSON: {e}"))?
        );
        // A partial failure already has its one JSON response, including the saved preferences.
        *json_mode = Some(false);
    } else if !opts.quiet {
        println!("agy-fast config ({}):", cfg_path.display());
        for k in CONFIG_PREFERENCE_KEYS {
            let val = match eff.get(*k) {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Bool(b)) => {
                    if *b {
                        "on".into()
                    } else {
                        "off".into()
                    }
                }
                Some(v) => v.to_string(),
                None => String::new(),
            };
            let ev = res
                .env_overrides
                .get(*k)
                .and_then(Value::as_str)
                .map_or_else(String::new, |v| format!(" (env: {v})"));
            println!("  - {k:<18}: {val}{ev}");
        }
        if opts.reset {
            println!("  Reset persisted preferences in config.json.");
        }
        for (_, note) in notes {
            println!("  {note}");
        }
    }
    cleanup
}
