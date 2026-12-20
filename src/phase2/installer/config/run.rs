use std::path::Path;

use serde_json::{Map, Value, json};

use crate::utils::fs_utils::{is_native_rust_plugin_install, resolve_path};

use super::super::{
    CONFIG_PREFERENCE_KEYS, DEFAULT_REPO_URL, InstallerOptions, PLUGIN_NAME, doctor,
    is_native_mcp_command, lstat_safe, mcp_config, path_exists, rules,
};
use super::resolve::{number_or_int_json, resolve_effective_config};
use super::{
    env_trimmed, get_updater_cache_dir, get_updater_state_path, parse_node_path_value,
    parse_repo_url_value, parse_tool_profile_value, read_json_safe, read_safe_cache_config_json,
    verify_safe_cache_dir, write_updater_config_file,
};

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
    if let Some(telemetry) = opts.telemetry {
        patch.insert(String::from("telemetry"), Value::Bool(telemetry));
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
        let telemetry_on = eff
            .get("telemetry")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        println!(
            "  - telemetry         : {}{}",
            if telemetry_on {
                "on (local-only speed, token savings, and error flight recorder)"
            } else {
                "off"
            },
            env_note("telemetry")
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
