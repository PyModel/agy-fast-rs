//! `status` and `doctor` subcommands: plugin layout, manifest, config, `agy` CLI,
//! bin shims, and live MCP / `SessionStart` runtime checks.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

pub use super::agy_cli::{
    IsolatedProfile, discover_isolated_plugin_dirs, inspect_isolated_plugin_dir,
};
pub use super::doctor_report::inspect_spill_cache;
use super::{
    DEFAULT_REPO_URL, EXPECTED_MCP_TOOLS, INSTALLER_VERSION, MAX_CONFIG_FILE_BYTES, PLUGIN_NAME,
    agy_cli, compare_semver_simple, config, doctor_report, extract_semver_from_label, has_command,
    hygiene, is_dir_safe, is_executable_file, is_native_mcp_command, lstat_safe, mcp_config,
    native_binary_path, now_epoch_ms, read_file_nofollow_bounded_string, rules, shims,
    tool_profile_tools_or_default,
};
use crate::utils::fs_utils::{is_native_rust_plugin_install, resolve_path};
use crate::utils::rules_profile::detect_installed_rules_profile;

static HOST_OVERRIDE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:cli|desktop|app|antigravity|ide|unknown)(?:[@\-/\s]v?\d+\.\d+\.\d+(?:\.\d+)?(?:-[0-9A-Za-z.-]+)?)?$").ok()
});

/// Options controlling `doctor` / `status` checks and formatting.
#[derive(Debug, Clone)]
pub struct DoctorOptions {
    pub check_isolated: bool,
    pub allow_linked_isolated: bool,
    pub check_storage: bool,
    pub check_hygiene: bool,
    pub workspace_dir: PathBuf,
    pub bin_shim_dir: String,
    pub check_bin_shims: bool,
    pub skip_bin_shims: bool,
    pub json: bool,
    pub tune: bool,
}

impl Default for DoctorOptions {
    fn default() -> Self {
        Self {
            check_isolated: false,
            allow_linked_isolated: false,
            check_storage: false,
            check_hygiene: false,
            workspace_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            bin_shim_dir: String::new(),
            check_bin_shims: false,
            skip_bin_shims: false,
            json: false,
            tune: false,
        }
    }
}

/// Structured result of running `doctor` / `status`.
#[derive(Debug, Clone)]
pub struct DoctorOutcome {
    pub ok: bool,
    pub report: Map<String, Value>,
}

fn expand_plugin_root_placeholder(raw: &str, target_dir: &Path) -> String {
    let target_str = target_dir.to_string_lossy();
    raw.replace("${PLUGIN_ROOT}", &target_str)
}

fn resolve_command_on_path(cmd: &str) -> Option<PathBuf> {
    if cmd.is_empty() || cmd.contains(['/', '\\']) {
        return None;
    }
    let raw_path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&raw_path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let direct = dir.join(cmd);
        if is_executable_file(&direct) {
            return Some(direct);
        }
        if cfg!(windows) {
            let pathext =
                std::env::var("PATHEXT").unwrap_or_else(|_| String::from(".COM;.EXE;.BAT;.CMD"));
            for ext in pathext.split(';').filter(|e| !e.is_empty()) {
                let candidate = dir.join(format!("{cmd}{ext}"));
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

pub(crate) fn run_doctor(
    target_dir: &Path,
    quiet: bool,
    opts: &DoctorOptions,
) -> Result<DoctorOutcome, String> {
    let emit_json = opts.json;
    let print_text = !quiet && !emit_json;
    let raw_env_path = std::env::var("PATH").unwrap_or_default();
    let empty_path_isolation = raw_env_path.trim().is_empty();
    let explicit_rg_raw = std::env::var("AGY_FAST_RG_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let explicit_rg =
        if !explicit_rg_raw.is_empty() && is_executable_file(Path::new(&explicit_rg_raw)) {
            Some(resolve_path(&explicit_rg_raw, None))
        } else {
            None
        };
    let has_path_rg =
        explicit_rg_raw.is_empty() && !empty_path_isolation && has_command("rg", &["--version"]);
    let has_rg = explicit_rg.is_some() || has_path_rg;
    let agy_probe = if empty_path_isolation {
        agy_cli::AgyProbe {
            available: false,
            version: None,
        }
    } else {
        agy_cli::probe_agy_cli()
    };
    let target_str = target_dir.to_string_lossy().into_owned();
    let dst_lstat = lstat_safe(target_dir);

    let mut report = Map::new();
    report.insert(String::from("ok"), Value::Bool(false));
    report.insert(
        String::from("nodeVersion"),
        Value::String(format!("rust-{INSTALLER_VERSION}")),
    );
    report.insert(String::from("ripgrep"), Value::Bool(has_rg));
    report.insert(String::from("agyCli"), Value::Bool(agy_probe.available));
    report.insert(
        String::from("agyCliVersion"),
        agy_probe.version.clone().map_or(Value::Null, Value::String),
    );
    report.insert(String::from("targetDir"), Value::String(target_str.clone()));
    report.insert(String::from("installed"), Value::Bool(dst_lstat.is_some()));
    report.insert(String::from("brokenSymlink"), Value::Bool(false));
    report.insert(String::from("notDirectory"), Value::Bool(false));
    report.insert(String::from("error"), Value::Null);
    report.insert(String::from("mcpError"), Value::Null);
    report.insert(String::from("hookError"), Value::Null);
    report.insert(String::from("version"), Value::Null);
    report.insert(String::from("nodeCommand"), Value::Null);
    report.insert(String::from("mcpCommandUnexpandedVar"), Value::Bool(false));
    report.insert(String::from("mcpTools"), Value::Array(Vec::new()));
    report.insert(String::from("hookLatencyMs"), Value::Null);
    report.insert(String::from("hookBytes"), Value::Null);
    report.insert(String::from("toolLoading"), Value::Null);
    report.insert(String::from("toolProfile"), Value::Null);
    report.insert(String::from("rulesProfile"), Value::Null);
    report.insert(String::from("hostCompat"), Value::Null);
    report.insert(String::from("updater"), Value::Null);
    report.insert(String::from("agyValidated"), Value::Null);
    report.insert(String::from("agyPluginEnabled"), Value::Null);
    report.insert(String::from("surfaces"), Value::Null);
    report.insert(String::from("isolatedProfiles"), Value::Array(Vec::new()));
    report.insert(String::from("binShims"), Value::Array(Vec::new()));
    report.insert(String::from("spillCache"), Value::Null);
    report.insert(String::from("swarmRules"), Value::Null);
    report.insert(String::from("localStorage"), Value::Null);
    report.insert(String::from("hostHygiene"), Value::Null);
    report.insert(String::from("localRules"), Value::Null);

    let emit_if_json = |rep: &Map<String, Value>| -> Result<(), String> {
        if emit_json {
            let s = serde_json::to_string_pretty(&Value::Object(rep.clone()))
                .map_err(|e| format!("Failed to serialize doctor JSON: {e}"))?;
            println!("{s}");
        }
        Ok(())
    };

    let Some(lstat) = dst_lstat else {
        if emit_json {
            emit_if_json(&report)?;
        } else if print_text {
            println!("agy-fast is not installed at: {target_str}");
        }
        return Ok(DoctorOutcome { ok: false, report });
    };

    let dst_meta = match fs::metadata(target_dir) {
        Ok(m) => m,
        Err(err) => {
            let msg = if lstat.file_type().is_symlink() {
                report.insert(String::from("brokenSymlink"), Value::Bool(true));
                match fs::read_link(target_dir) {
                    Ok(link) => format!(
                        "Broken symlink at {target_str} -> {} ({})",
                        link.display(),
                        err
                    ),
                    Err(_) => format!("Broken symlink at {target_str} ({err})"),
                }
            } else {
                format!("Cannot access {target_str}: {err}")
            };
            report.insert(String::from("error"), Value::String(msg.clone()));
            if emit_json {
                emit_if_json(&report)?;
            } else if print_text {
                println!("agy-fast installation is broken at: {target_str}");
                println!("  - Error       : {msg}");
            }
            return Ok(DoctorOutcome { ok: false, report });
        }
    };

    if !dst_meta.is_dir() {
        let msg = format!("Plugin path is not a directory: {target_str}");
        report.insert(String::from("notDirectory"), Value::Bool(true));
        report.insert(String::from("error"), Value::String(msg.clone()));
        if emit_json {
            emit_if_json(&report)?;
        } else if print_text {
            println!("agy-fast installation is invalid at: {target_str}");
            println!("  - Error       : {msg}");
        }
        return Ok(DoctorOutcome { ok: false, report });
    }

    let native_bin = native_binary_path(target_dir);
    let installed_mcp_cfg = config::read_json_safe(&target_dir.join("mcp_config.json"));
    let installed_hooks_cfg = config::read_json_safe(&target_dir.join("hooks.json"));
    let configured_mcp_cmd = installed_mcp_cfg
        .as_ref()
        .and_then(|c| c.get("mcpServers"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("fast"))
        .and_then(Value::as_object)
        .and_then(|f| f.get("command"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let mcp_cmd_unexpanded_var = (configured_mcp_cmd.contains("${PLUGIN_ROOT}")
        || configured_mcp_cmd.contains("${PLUGIN_DATA}"))
        && !is_executable_file(Path::new(configured_mcp_cmd));
    let is_explicit_cmd = !configured_mcp_cmd.is_empty() && configured_mcp_cmd != "node";
    let is_native_install =
        is_native_rust_plugin_install(target_dir) || is_native_mcp_command(configured_mcp_cmd);
    let extracted = mcp_config::extract_configured_mcp_tools(installed_mcp_cfg.as_ref());
    let mut live_args: Vec<String> = extracted
        .mcp_raw_args
        .iter()
        .map(|a| expand_plugin_root_placeholder(a, target_dir))
        .collect();
    let has_tools_arg = extracted
        .mcp_raw_args
        .iter()
        .any(|a| a == "--tools" || a.starts_with("--tools="));
    if !has_tools_arg && !extracted.mcp_server_args.is_empty() {
        live_args.extend(extracted.mcp_server_args.iter().cloned());
    }
    let mcp_config_tools: Vec<String> = extracted.configured_tools.clone().unwrap_or_else(|| {
        EXPECTED_MCP_TOOLS
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    });
    let installed_profile =
        mcp_config::infer_tool_profile_from_list(extracted.configured_tools.as_deref());

    let mut mcp_error: Option<String> = None;
    let mut mcp_tools_found: Vec<String> = Vec::new();
    let mut edits_schema_type = String::from("unknown");
    let mut resolved_native_exe: Option<PathBuf> = None;
    if mcp_cmd_unexpanded_var {
        mcp_error = Some(format!(
            "mcp_config.json command '{configured_mcp_cmd}' uses unexpanded ${{PLUGIN_ROOT}}/${{PLUGIN_DATA}} (not expanded by Antigravity in 'command'); run 'agy-fast install' to heal."
        ));
    } else if is_native_install {
        let candidate: std::borrow::Cow<'_, Path> = if is_explicit_cmd {
            if configured_mcp_cmd.contains(['/', '\\']) {
                std::borrow::Cow::Owned(PathBuf::from(configured_mcp_cmd))
            } else if is_executable_file(&native_bin) {
                std::borrow::Cow::Borrowed(native_bin.as_path())
            } else if let Some(path_bin) = resolve_command_on_path(configured_mcp_cmd) {
                std::borrow::Cow::Owned(path_bin)
            } else {
                std::borrow::Cow::Owned(PathBuf::from(configured_mcp_cmd))
            }
        } else {
            std::borrow::Cow::Borrowed(native_bin.as_path())
        };
        if is_executable_file(&candidate) {
            let is_native_exe = is_native_mcp_command(&candidate.to_string_lossy());
            if is_native_exe {
                resolved_native_exe = Some(candidate.as_ref().to_path_buf());
            }
            let probe_dir = is_native_exe.then_some(target_dir);
            match agy_cli::verify_mcp_binary_live(&candidate, &live_args, probe_dir) {
                Ok(res) => {
                    mcp_tools_found = res.tools;
                    edits_schema_type = res.apply_edits_schema_type;
                }
                Err(e) => mcp_error = Some(e),
            }
        } else {
            mcp_error = Some(format!(
                "Configured MCP executable not found or not executable: {}",
                candidate.display()
            ));
        }
    } else if is_explicit_cmd {
        let cmd_path = if configured_mcp_cmd.contains(['/', '\\']) {
            PathBuf::from(configured_mcp_cmd)
        } else {
            resolve_command_on_path(configured_mcp_cmd)
                .unwrap_or_else(|| PathBuf::from(configured_mcp_cmd))
        };
        if is_executable_file(&cmd_path) {
            match agy_cli::verify_mcp_binary_live(&cmd_path, &live_args, None) {
                Ok(res) => {
                    mcp_tools_found = res.tools;
                    edits_schema_type = res.apply_edits_schema_type;
                }
                Err(e) => mcp_error = Some(e),
            }
        } else {
            mcp_error = Some(format!(
                "Configured MCP executable not found or not executable: {configured_mcp_cmd}"
            ));
        }
    } else if is_executable_file(&native_bin) {
        resolved_native_exe = Some(native_bin.clone());
        match agy_cli::verify_mcp_binary_live(&native_bin, &live_args, Some(target_dir)) {
            Ok(res) => {
                mcp_tools_found = res.tools;
                edits_schema_type = res.apply_edits_schema_type;
            }
            Err(e) => mcp_error = Some(e),
        }
    } else if configured_mcp_cmd == "node"
        && live_args.first().is_some_and(|a| Path::new(a).is_file())
    {
        mcp_tools_found.clone_from(&mcp_config_tools);
        edits_schema_type = if mcp_tools_found.iter().any(|t| t == "apply_edits") {
            String::from("array")
        } else {
            String::from("disabled")
        };
    } else {
        mcp_error = Some(format!(
            "Missing MCP server executable: {}",
            native_bin.display()
        ));
    }

    let mut hook_error: Option<String> = None;
    let mut hook_node_missing = String::new();
    let mut hook_bytes: usize = 0;
    let mut hook_latency_ms: Option<u64> = None;
    let mut hook_probe_mode: Option<&str> = None;
    let hook_cmd = installed_hooks_cfg
        .as_ref()
        .and_then(|c| c.get("agy-fast-snapshot"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("SessionStart"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_object)
        .and_then(|o| o.get("command"))
        .and_then(Value::as_str);
    let pinned_hook_node = hook_cmd.and_then(mcp_config::extract_pinned_hook_node_path);
    let native_hook_exe = resolved_native_exe
        .or_else(|| is_executable_file(&native_bin).then_some(native_bin.clone()));
    if let Some(cmd_str) = hook_cmd
        && cmd_str.contains("session-start")
        && native_hook_exe.is_some()
    {
        hook_probe_mode = Some("launcher");
        match agy_cli::verify_session_start_hook_command_live(
            cmd_str,
            target_dir,
            &opts.workspace_dir,
        ) {
            Ok((ms, bytes)) => {
                hook_latency_ms = Some(ms);
                hook_bytes = bytes;
            }
            Err(e) => hook_error = Some(e),
        }
    } else if let Some(ref hook_exe) = native_hook_exe {
        hook_probe_mode = Some("executable");
        match agy_cli::verify_session_start_hook_live(hook_exe, target_dir, &opts.workspace_dir) {
            Ok((ms, bytes)) => {
                hook_latency_ms = Some(ms);
                hook_bytes = bytes;
            }
            Err(e) => hook_error = Some(e),
        }
    } else if let Some(cmd_str) = hook_cmd {
        if let Some(ref pinned) = pinned_hook_node
            && !is_executable_file(Path::new(pinned))
        {
            if cfg!(windows) {
                hook_error = Some(format!(
                    "Configured SessionStart executable not found or not executable: {pinned}"
                ));
            } else {
                hook_node_missing.clone_from(pinned);
                hook_bytes = cmd_str.len().max(1);
            }
        } else {
            hook_bytes = cmd_str.len().max(1);
        }
    } else {
        hook_error = Some(format!(
            "Missing SessionStart hook configuration or executable: {}",
            native_bin.display()
        ));
    }

    let mut agy_validated: Option<bool> = None;
    let mut agy_validate_output = String::new();
    let mut agy_plugin_query: Option<Result<Option<agy_cli::AgyPluginEntry>, String>> = None;
    if agy_probe.available {
        let val_res = agy_cli::validate_plugin_with_agy(target_dir);
        agy_validated = Some(val_res.ok);
        agy_validate_output = val_res.output;
        agy_plugin_query = Some(agy_cli::query_agy_plugin_status(PLUGIN_NAME));
    }
    let agy_plugin_entry = agy_plugin_query
        .as_ref()
        .and_then(|r| r.as_ref().ok())
        .and_then(Option::as_ref);

    let manifest = config::read_json_safe(&target_dir.join("plugin.json"));
    let installed_version = manifest
        .as_ref()
        .and_then(|m| m.get("version"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let cache_dir = config::get_updater_cache_dir();
    let state_path = config::get_updater_state_path(Some(target_dir));
    let updater_cfg = config::read_json_safe(&cache_dir.join("config.json")).unwrap_or_default();
    let updater_state = config::read_json_safe(&state_path).unwrap_or_default();
    let cfg_res = config::resolve_effective_config(&updater_cfg);
    let eff = &cfg_res.effective;
    let saved = &cfg_res.saved;
    let env_ov = &cfg_res.env_overrides;

    let eff_auto = eff
        .get("autoUpdate")
        .and_then(Value::as_str)
        .unwrap_or("notify");
    let eff_channel = eff
        .get("channel")
        .and_then(Value::as_str)
        .unwrap_or("release");
    let eff_repo = eff
        .get("repoUrl")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_REPO_URL);
    let eff_edits = eff
        .get("editsFormat")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let eff_loading = eff
        .get("toolLoading")
        .and_then(Value::as_str)
        .unwrap_or("eager");
    let eff_profile = eff
        .get("toolProfile")
        .and_then(Value::as_str)
        .unwrap_or("full");
    let eff_rules = eff
        .get("rulesProfile")
        .and_then(Value::as_str)
        .unwrap_or("default");

    let installed_rules_content = read_file_nofollow_bounded_string(
        &target_dir.join("rules").join("AGENTS.md"),
        MAX_CONFIG_FILE_BYTES,
        false,
    )
    .ok();
    let installed_rules_profile =
        detect_installed_rules_profile(installed_rules_content.as_deref()).as_str();
    let installed_rules_bytes = installed_rules_content
        .as_ref()
        .map_or(0u64, |s| s.len() as u64);
    let installed_rules_tokens = installed_rules_content
        .as_deref()
        .map_or(0, rules::estimate_rule_tokens);
    let rules_mismatch = installed_rules_content.is_some() && installed_rules_profile != eff_rules;

    let eff_profile_tools = tool_profile_tools_or_default(eff_profile);
    let installed_tools_map = installed_mcp_cfg
        .as_ref()
        .and_then(|c| c.get("mcpServers"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("fast"))
        .and_then(Value::as_object)
        .and_then(|f| f.get("tools"))
        .and_then(Value::as_object);
    let is_eager = |name: &str| -> bool {
        installed_tools_map
            .and_then(|m| m.get(name))
            .and_then(Value::as_object)
            .and_then(|o| o.get("eager"))
            .and_then(Value::as_bool)
            == Some(true)
    };
    let eager_count = mcp_config_tools.iter().filter(|t| is_eager(t)).count();
    let extra_eager = EXPECTED_MCP_TOOLS
        .iter()
        .filter(|t| !mcp_config_tools.iter().any(|c| c == *t) && is_eager(t))
        .count();
    let total_eager = eager_count + extra_eager;
    let tool_loading_mismatch = (eff_loading == "lazy" && total_eager > 0)
        || (eff_loading == "eager" && eager_count < mcp_config_tools.len());
    let profile_mismatch = !mcp_config::same_tool_set(&mcp_config_tools, eff_profile_tools)
        || (mcp_error.is_none() && !mcp_config::same_tool_set(&mcp_tools_found, eff_profile_tools));

    let raw_host_override = std::env::var("AGY_FAST_HOST")
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let valid_host_override = if HOST_OVERRIDE_RE
        .as_ref()
        .is_some_and(|re| re.is_match(&raw_host_override))
    {
        raw_host_override.as_str()
    } else {
        ""
    };
    let raw_ls_version = std::env::var("ANTIGRAVITY_LS_VERSION")
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let host_env_label = if !valid_host_override.is_empty() {
        valid_host_override
    } else if !raw_ls_version.is_empty() {
        raw_ls_version.as_str()
    } else {
        "auto"
    };

    let discovered_isolated = if opts.check_isolated {
        discover_isolated_plugin_dirs(target_dir)
    } else {
        Vec::new()
    };
    let isolated_profiles: Vec<Value> = discovered_isolated
        .iter()
        .map(inspect_isolated_plugin_dir)
        .collect();
    let bin_shims: Vec<Value> = if opts.check_bin_shims && !opts.skip_bin_shims {
        shims::inspect_bin_shims(target_dir, &opts.bin_shim_dir)
    } else {
        Vec::new()
    };
    let surfaces = agy_cli::detect_antigravity_surfaces(
        &config::get_home_dir(),
        &agy_probe,
        agy_plugin_query.as_ref(),
        &discovered_isolated,
    );

    let gemini_root_dir = std::env::var("GEMINI_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map_or_else(
            || config::get_home_dir().join(".gemini"),
            |gh| resolve_path(&gh, None),
        );
    let has_acp_surface = isolated_profiles.iter().any(|iso| {
        iso.get("label")
            .and_then(Value::as_str)
            .is_some_and(|l| l.to_ascii_lowercase().contains("acp"))
            || iso
                .get("pluginDir")
                .and_then(Value::as_str)
                .is_some_and(|p| p.to_ascii_lowercase().contains("antigravity-acp"))
    }) || std::env::var("ANTIGRAVITY_APP_DATA_DIR").is_ok_and(|v| {
        v.trim()
            .trim_end_matches(['/', '\\'])
            .to_ascii_lowercase()
            .ends_with("antigravity-acp")
    }) || host_env_label.to_ascii_lowercase().contains("acp")
        || (opts.check_isolated && is_dir_safe(&gemini_root_dir.join("antigravity-acp")));

    let detected_cli_semver = if valid_host_override.is_empty() {
        agy_probe.version.clone()
    } else {
        let lower = valid_host_override.to_ascii_lowercase();
        if lower.starts_with("cli") || lower.starts_with("acp") {
            extract_semver_from_label(valid_host_override)
        } else {
            None
        }
    };
    let acp_eager_risk = total_eager > 0
        && has_acp_surface
        && detected_cli_semver
            .as_deref()
            .is_none_or(|v| compare_semver_simple(v, "1.5.25").is_some_and(|c| c >= 0));

    let avail_ver = updater_state
        .get("availableVersion")
        .and_then(Value::as_str);
    let skip_ver = updater_state.get("skippedVersion").and_then(Value::as_str);
    let avail_cmp = avail_ver.and_then(|v| compare_semver_simple(v, installed_version));
    let has_fresh_semver = avail_ver.is_some() && avail_cmp.is_none_or(|c| c > 0);
    let skip_cmp = skip_ver.and_then(|v| compare_semver_simple(v, installed_version));
    let has_active_skip = skip_ver.is_some() && skip_cmp.is_none_or(|c| c > 0);
    let avail_commit = updater_state.get("availableCommit").and_then(Value::as_str);
    let last_commit = updater_state
        .get("lastAppliedCommit")
        .and_then(Value::as_str);
    let has_main_update =
        avail_ver.is_none() && avail_commit.is_some() && avail_commit != last_commit;
    let has_unskipped_semver = has_fresh_semver && (!has_active_skip || avail_ver != skip_ver);

    let mut updater_env_ov = Map::new();
    for k in ["autoUpdate", "checkIntervalHours", "channel", "repoUrl"] {
        if let Some(v) = env_ov.get(k) {
            updater_env_ov.insert(k.to_string(), v.clone());
        }
    }

    let spill_cache = inspect_spill_cache();
    let swarm_rules = rules::inspect_swarm_rules_status();
    let local_rules = if opts.check_hygiene {
        Some(rules::inspect_local_rule_files(target_dir))
    } else {
        None
    };
    let gemini_home_env = std::env::var("GEMINI_HOME").ok();
    let app_data_env = std::env::var("ANTIGRAVITY_APP_DATA_DIR").ok();
    let home_dir = config::get_home_dir();
    let local_storage = if opts.check_storage {
        Some(hygiene::inspect_local_antigravity_storage(
            &home_dir,
            gemini_home_env.as_deref(),
            app_data_env.as_deref(),
            u64::try_from(now_epoch_ms()).unwrap_or(u64::MAX),
        ))
    } else {
        None
    };
    let host_hygiene = if opts.check_hygiene {
        let cwd = std::env::current_dir().ok();
        Some(hygiene::inspect_host_context_hygiene(
            cwd.as_deref(),
            &home_dir,
            gemini_home_env.as_deref(),
        ))
    } else {
        None
    };

    let missing_tools: Vec<String> = mcp_config_tools
        .iter()
        .filter(|t| !mcp_tools_found.iter().any(|f| f == *t))
        .cloned()
        .collect();
    let unexpected_tools: Vec<String> = mcp_tools_found
        .iter()
        .filter(|t| !mcp_config_tools.iter().any(|c| c == *t))
        .cloned()
        .collect();
    let has_all_tools = missing_tools.is_empty() && unexpected_tools.is_empty();
    let has_broken_isolated = isolated_profiles.iter().any(|iso| {
        let st = iso.get("status").and_then(Value::as_str).unwrap_or("");
        st == "broken" || (st == "unsupported-link" && !opts.allow_linked_isolated)
    });
    let probe_errors: Vec<&str> = [mcp_error.as_deref(), hook_error.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    if !probe_errors.is_empty() {
        report.insert(
            String::from("error"),
            Value::String(probe_errors.join("; ")),
        );
    }
    let ok = mcp_error.is_none()
        && hook_error.is_none()
        && has_all_tools
        && hook_bytes > 0
        && !has_broken_isolated
        && agy_validated.is_none_or(|v| v);

    let mut tl_obj = json!({
        "effective": eff_loading,
        "saved": saved.get("toolLoading").cloned().unwrap_or(Value::Null),
        "eagerCount": eager_count,
        "expectedCount": mcp_config_tools.len(),
        "mismatch": tool_loading_mismatch,
        "acpEagerRisk": acp_eager_risk,
        "profile": eff_profile,
        "installedProfile": installed_profile,
        "profileMismatch": profile_mismatch,
    });
    if let Some(m) = tl_obj.as_object_mut() {
        if let Some(v) = env_ov.get("toolLoading") {
            m.insert(String::from("envOverride"), v.clone());
        }
        if let Some(v) = env_ov.get("toolProfile") {
            m.insert(String::from("profileEnvOverride"), v.clone());
        }
    }

    let mut tool_profile_obj = json!({
        "effective": eff_profile,
        "saved": saved.get("toolProfile").cloned().unwrap_or(Value::Null),
        "installed": installed_profile,
        "expectedTools": eff_profile_tools,
        "configuredTools": mcp_config_tools,
        "mismatch": profile_mismatch,
    });
    if let Some(m) = tool_profile_obj.as_object_mut()
        && let Some(v) = env_ov.get("toolProfile")
    {
        m.insert(String::from("envOverride"), v.clone());
    }

    let mut rp_obj = json!({
        "effective": eff_rules,
        "saved": saved.get("rulesProfile").cloned().unwrap_or(Value::Null),
        "installed": installed_rules_profile,
        "bytes": installed_rules_bytes,
        "estimatedTokens": installed_rules_tokens,
        "mismatch": rules_mismatch,
    });
    if let Some(m) = rp_obj.as_object_mut()
        && let Some(v) = env_ov.get("rulesProfile")
    {
        m.insert(String::from("envOverride"), v.clone());
    }

    let mut hc_obj = json!({
        "editsFormat": eff_edits,
        "activeEditsSchemaType": edits_schema_type,
        "host": host_env_label,
    });
    if let Some(m) = hc_obj.as_object_mut()
        && let Some(v) = env_ov.get("editsFormat")
    {
        m.insert(String::from("envOverride"), v.clone());
    }

    let mut upd_obj = json!({
        "mode": eff_auto,
        "intervalHours": eff.get("checkIntervalHours").cloned().unwrap_or_else(|| json!(4)),
        "channel": eff_channel,
        "repoUrl": eff_repo,
        "isCustomRepo": eff_repo != DEFAULT_REPO_URL,
        "envOverrides": updater_env_ov,
        "lastCheckAt": updater_state.get("lastCheckAt").cloned().unwrap_or(Value::Null),
        "availableVersion": if has_unskipped_semver { avail_ver.map_or(Value::Null, |s| json!(s)) } else { Value::Null },
        "availableRef": if has_main_update { updater_state.get("availableRef").cloned().unwrap_or_else(|| json!("main")) } else { Value::Null },
        "availableCommit": if has_main_update { avail_commit.map_or(Value::Null, |s| json!(s)) } else { Value::Null },
        "availableReleaseUrl": if has_unskipped_semver || has_main_update { updater_state.get("availableReleaseUrl").cloned().unwrap_or(Value::Null) } else { Value::Null },
        "skippedVersion": if has_active_skip { skip_ver.map_or(Value::Null, |s| json!(s)) } else { Value::Null },
        "lastError": updater_state.get("lastError").cloned().unwrap_or(Value::Null),
    });
    if let Some(m) = upd_obj.as_object_mut()
        && let Some(bad) = cfg_res
            .invalid_env_overrides
            .get("repoUrl")
            .and_then(|v| v.get("value"))
    {
        m.insert(String::from("invalidRepoEnv"), bad.clone());
    }

    report.insert(String::from("ok"), Value::Bool(ok));
    report.insert(
        String::from("mcpError"),
        mcp_error.clone().map_or(Value::Null, Value::String),
    );
    report.insert(
        String::from("hookError"),
        hook_error.clone().map_or(Value::Null, Value::String),
    );
    report.insert(
        String::from("version"),
        Value::String(installed_version.to_string()),
    );
    report.insert(
        String::from("nodeCommand"),
        if configured_mcp_cmd.is_empty() {
            Value::Null
        } else {
            Value::String(configured_mcp_cmd.to_string())
        },
    );
    report.insert(
        String::from("mcpCommandUnexpandedVar"),
        Value::Bool(mcp_cmd_unexpanded_var),
    );
    report.insert(String::from("mcpTools"), json!(mcp_tools_found));
    report.insert(
        String::from("hookLatencyMs"),
        hook_latency_ms.map_or(Value::Null, |ms| json!(ms)),
    );
    report.insert(
        String::from("hookBytes"),
        if hook_error.is_some() {
            Value::Null
        } else {
            json!(hook_bytes)
        },
    );
    report.insert(
        String::from("hookProbeMode"),
        hook_probe_mode.map_or(Value::Null, |m| Value::String(m.to_string())),
    );
    report.insert(String::from("toolLoading"), tl_obj);
    report.insert(String::from("toolProfile"), tool_profile_obj);
    report.insert(String::from("rulesProfile"), rp_obj);
    report.insert(String::from("hostCompat"), hc_obj);
    report.insert(String::from("updater"), upd_obj);
    report.insert(
        String::from("agyValidated"),
        agy_validated.map_or(Value::Null, Value::Bool),
    );
    report.insert(
        String::from("agyPluginEnabled"),
        agy_plugin_entry.map_or(Value::Null, |e| Value::Bool(e.enabled)),
    );
    report.insert(String::from("surfaces"), surfaces);
    if agy_probe.available {
        report.insert(
            String::from("agyValidateOutput"),
            Value::String(agy_validate_output),
        );
    }
    report.insert(
        String::from("isolatedProfiles"),
        Value::Array(isolated_profiles.clone()),
    );
    report.insert(String::from("binShims"), Value::Array(bin_shims.clone()));
    report.insert(String::from("spillCache"), spill_cache.clone());
    report.insert(String::from("swarmRules"), swarm_rules.clone());
    report.insert(
        String::from("localStorage"),
        local_storage.clone().unwrap_or(Value::Null),
    );
    report.insert(
        String::from("hostHygiene"),
        host_hygiene.clone().unwrap_or(Value::Null),
    );
    report.insert(
        String::from("localRules"),
        local_rules.clone().unwrap_or(Value::Null),
    );

    let tuning_recommendations = if opts.tune {
        let report_val = Value::Object(report.clone());
        let recs = crate::phase2::benchmark::suggest::generate_tuning_recommendations(
            None,
            Some(&report_val),
        );
        let recs_json = serde_json::to_value(&recs).unwrap_or_else(|_| Value::Array(Vec::new()));
        report.insert(String::from("tuningRecommendations"), recs_json);
        Some(recs)
    } else {
        None
    };

    if emit_json {
        emit_if_json(&report)?;
        return Ok(DoctorOutcome { ok, report });
    }
    if !print_text {
        return Ok(DoctorOutcome { ok, report });
    }

    let check_interval_display = eff
        .get("checkIntervalHours")
        .map_or_else(|| String::from("4"), Value::to_string);
    doctor_report::print_doctor_text_report(&doctor_report::DoctorTextContext {
        target_dir,
        target_str: &target_str,
        is_symlink: lstat.file_type().is_symlink(),
        installed_version,
        configured_mcp_cmd,
        explicit_rg: explicit_rg.as_deref(),
        has_path_rg,
        mcp_error: mcp_error.as_deref(),
        has_all_tools,
        mcp_tools_found: &mcp_tools_found,
        missing_tools: &missing_tools,
        unexpected_tools: &unexpected_tools,
        mcp_config_tools_len: mcp_config_tools.len(),
        eff_loading,
        eager_count,
        tool_loading_mismatch,
        acp_eager_risk,
        eff_rules,
        installed_rules_profile,
        installed_rules_bytes,
        installed_rules_tokens,
        rules_mismatch,
        rules_env_override: env_ov.get("rulesProfile").and_then(Value::as_str),
        eff_edits,
        edits_schema_type: &edits_schema_type,
        host_env_label,
        hook_error: hook_error.as_deref(),
        hook_latency_ms,
        hook_bytes,
        hook_probe_mode,
        hook_node_missing: &hook_node_missing,
        spill_cache: &spill_cache,
        swarm_rules: &swarm_rules,
        eff_auto,
        eff_channel,
        check_interval_display: &check_interval_display,
        agy_available: agy_probe.available,
        agy_validated,
        agy_plugin_enabled: agy_plugin_entry.map(|e| e.enabled),
        isolated_profiles: &isolated_profiles,
        bin_shims: &bin_shims,
        local_rules: local_rules.as_ref(),
        local_storage: local_storage.as_ref(),
        context_hygiene: host_hygiene.as_ref(),
        check_storage: opts.check_storage,
        tuning_recommendations: tuning_recommendations.as_deref(),
    });

    Ok(DoctorOutcome { ok, report })
}
