use serde_json::{Map, Value, json};

use super::super::{DEFAULT_CHECK_INTERVAL_HOURS, DEFAULT_REPO_URL, rules};
use super::{
    EffectiveConfigResolution, env_trimmed, get_updater_cache_dir, parse_auto_update_mode,
    parse_edits_format, parse_interval_hours, parse_node_path_value, parse_repo_url_value,
    parse_spill_value, parse_swarm_rules_flag_value, parse_swarm_rules_value,
    parse_tool_loading_value, parse_tool_profile_value, parse_update_channel, read_json_safe,
};

fn opt_str_val(v: Option<&str>) -> Value {
    match v {
        Some(s) => Value::String(s.to_string()),
        None => Value::Null,
    }
}

pub(super) fn number_or_int_json(v: f64) -> Value {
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
    let saved_telemetry = cfg
        .get("telemetry")
        .and_then(crate::utils::telemetry::parse_telemetry_bool_value);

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
    let env_telemetry = env_trimmed("AGY_FAST_TELEMETRY")
        .as_deref()
        .and_then(crate::utils::telemetry::parse_telemetry_flag_str);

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
    saved.insert(
        String::from("telemetry"),
        saved_telemetry.map_or(Value::Null, Value::Bool),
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
    effective.insert(
        String::from("telemetry"),
        Value::Bool(env_telemetry.or(saved_telemetry).unwrap_or(true)),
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
    if env_telemetry.is_some() {
        env_overrides.insert(String::from("telemetry"), json!("AGY_FAST_TELEMETRY"));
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
