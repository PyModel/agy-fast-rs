use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::super::{
    EXPECTED_MCP_TOOLS, PLUGIN_NAME, agy_cli, bundle, has_command, is_executable_file,
    is_native_mcp_command, mcp_config, native_binary_path,
};
use super::DoctorOptions;
use super::trust::{
    expand_plugin_root_placeholder, is_safe_mcp_server_args,
    is_trusted_native_hook_command_with_allow, is_trusted_native_mcp_executable_with_allow,
    parse_direct_native_hook_executable, resolve_command_on_path,
    resolve_embedded_default_hook_executable,
};
use crate::utils::fs_utils::is_native_rust_plugin_install;

pub(super) enum McpProbePlan {
    Live {
        candidate: PathBuf,
        probe_dir: Option<PathBuf>,
    },
    StaticLegacyNode,
    Error(String),
}

pub(super) enum HookProbePlan {
    Executable(PathBuf),
    LegacyStatic { bytes: usize, missing_node: String },
    Error(String),
}

pub(super) struct PlannedProbes {
    pub(super) configured_mcp_cmd: String,
    pub(super) mcp_cmd_unexpanded_var: bool,
    pub(super) live_args: Vec<String>,
    pub(super) mcp_config_tools: Vec<String>,
    pub(super) installed_profile: String,
    pub(super) mcp_plan: McpProbePlan,
    pub(super) hook_plan: HookProbePlan,
}

pub(super) type HookLiveProbeOutcome = (&'static str, Result<(u64, usize), String>);

pub(super) struct LiveProbeResults {
    pub(super) has_path_rg: bool,
    pub(super) agy_probe: agy_cli::AgyProbe,
    pub(super) agy_val_res: Option<agy_cli::AgyValidateResult>,
    pub(super) agy_plugin_query: Option<Result<Option<agy_cli::AgyPluginEntry>, String>>,
    pub(super) mcp_live_res: Option<Result<agy_cli::McpSmokeResult, String>>,
    pub(super) hook_live_res: Option<HookLiveProbeOutcome>,
}

pub(super) fn resolve_probe_plans(
    target_dir: &Path,
    installed_mcp_cfg: Option<&Map<String, Value>>,
    installed_hooks_cfg: Option<&Map<String, Value>>,
    opts: &DoctorOptions,
) -> PlannedProbes {
    let native_bin = native_binary_path(target_dir);
    let configured_mcp_cmd = installed_mcp_cfg
        .and_then(|c| c.get("mcpServers"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("fast"))
        .and_then(Value::as_object)
        .and_then(|f| f.get("command"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let mcp_cmd_unexpanded_var = (configured_mcp_cmd.contains("${PLUGIN_ROOT}")
        || configured_mcp_cmd.contains("${PLUGIN_DATA}"))
        && !is_executable_file(Path::new(&configured_mcp_cmd));
    let is_explicit_cmd = !configured_mcp_cmd.is_empty() && configured_mcp_cmd != "node";
    let is_native_install =
        is_native_rust_plugin_install(target_dir) || is_native_mcp_command(&configured_mcp_cmd);
    let extracted = mcp_config::extract_configured_mcp_tools(installed_mcp_cfg);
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
        mcp_config::infer_tool_profile_from_list(extracted.configured_tools.as_deref()).to_string();

    let mut resolved_native_exe: Option<PathBuf> = None;
    let mcp_plan = if mcp_cmd_unexpanded_var {
        McpProbePlan::Error(format!(
            "mcp_config.json command '{configured_mcp_cmd}' uses unexpanded ${{PLUGIN_ROOT}}/${{PLUGIN_DATA}} (not expanded by Antigravity in 'command'); run 'agy-fast install' to heal."
        ))
    } else if is_native_install {
        let candidate: PathBuf = if is_explicit_cmd {
            if configured_mcp_cmd.contains(['/', '\\']) {
                PathBuf::from(&configured_mcp_cmd)
            } else if is_executable_file(&native_bin) {
                native_bin.clone()
            } else if let Some(path_bin) = resolve_command_on_path(&configured_mcp_cmd) {
                path_bin
            } else {
                PathBuf::from(&configured_mcp_cmd)
            }
        } else {
            native_bin.clone()
        };
        if !is_executable_file(&candidate) {
            McpProbePlan::Error(format!(
                "Configured MCP executable not found or not executable: {}",
                candidate.display()
            ))
        } else if !is_trusted_native_mcp_executable_with_allow(
            &candidate,
            target_dir,
            opts.project_dir.as_deref(),
            opts.trusted_target_bin.as_deref(),
            opts.trusted_target_sha256.as_deref(),
        ) {
            McpProbePlan::Error(format!(
                "Refusing to execute untrusted MCP command '{}' in read-only doctor; run 'agy-fast install --force' to restore the managed native binary.",
                candidate.display()
            ))
        } else if !is_safe_mcp_server_args(&live_args) {
            McpProbePlan::Error(String::from(
                "Refusing to execute MCP server with untrusted args in read-only doctor; run 'agy-fast install --force' to restore mcp_config.json.",
            ))
        } else {
            resolved_native_exe = Some(candidate.clone());
            McpProbePlan::Live {
                candidate,
                probe_dir: Some(target_dir.to_path_buf()),
            }
        }
    } else if is_explicit_cmd {
        let cmd_path = if configured_mcp_cmd.contains(['/', '\\']) {
            PathBuf::from(&configured_mcp_cmd)
        } else {
            resolve_command_on_path(&configured_mcp_cmd)
                .unwrap_or_else(|| PathBuf::from(&configured_mcp_cmd))
        };
        if !is_executable_file(&cmd_path) {
            McpProbePlan::Error(format!(
                "Configured MCP executable not found or not executable: {configured_mcp_cmd}"
            ))
        } else if !is_trusted_native_mcp_executable_with_allow(
            &cmd_path,
            target_dir,
            opts.project_dir.as_deref(),
            opts.trusted_target_bin.as_deref(),
            opts.trusted_target_sha256.as_deref(),
        ) {
            McpProbePlan::Error(format!(
                "Refusing to execute untrusted MCP command '{configured_mcp_cmd}' in read-only doctor; run 'agy-fast install --force' to restore the managed native binary."
            ))
        } else if !is_safe_mcp_server_args(&live_args) {
            McpProbePlan::Error(String::from(
                "Refusing to execute MCP server with untrusted args in read-only doctor; run 'agy-fast install --force' to restore mcp_config.json.",
            ))
        } else {
            resolved_native_exe = Some(cmd_path.clone());
            McpProbePlan::Live {
                candidate: cmd_path,
                probe_dir: Some(target_dir.to_path_buf()),
            }
        }
    } else if is_executable_file(&native_bin) {
        if !is_trusted_native_mcp_executable_with_allow(
            &native_bin,
            target_dir,
            opts.project_dir.as_deref(),
            opts.trusted_target_bin.as_deref(),
            opts.trusted_target_sha256.as_deref(),
        ) {
            McpProbePlan::Error(format!(
                "Refusing to execute untrusted MCP binary '{}' in read-only doctor.",
                native_bin.display()
            ))
        } else if !is_safe_mcp_server_args(&live_args) {
            McpProbePlan::Error(String::from(
                "Refusing to execute MCP server with untrusted args in read-only doctor.",
            ))
        } else {
            resolved_native_exe = Some(native_bin.clone());
            McpProbePlan::Live {
                candidate: native_bin.clone(),
                probe_dir: Some(target_dir.to_path_buf()),
            }
        }
    } else if configured_mcp_cmd == "node"
        && live_args.first().is_some_and(|a| Path::new(a).is_file())
    {
        McpProbePlan::StaticLegacyNode
    } else {
        McpProbePlan::Error(format!(
            "Missing MCP server executable: {}",
            native_bin.display()
        ))
    };

    let hook_cmd = installed_hooks_cfg
        .and_then(|c| c.get("agy-fast-snapshot"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("SessionStart"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_object)
        .and_then(|o| o.get("command"))
        .and_then(Value::as_str);
    let pinned_hook_node = hook_cmd.and_then(mcp_config::extract_pinned_hook_node_path);
    let native_hook_exe = resolved_native_exe.or_else(|| {
        is_trusted_native_mcp_executable_with_allow(
            &native_bin,
            target_dir,
            opts.project_dir.as_deref(),
            opts.trusted_target_bin.as_deref(),
            opts.trusted_target_sha256.as_deref(),
        )
        .then_some(native_bin.clone())
    });

    let untrusted_hook_error = || {
        HookProbePlan::Error(String::from(
            "Refusing to execute untrusted SessionStart hook command in read-only doctor; run 'agy-fast install --force' to restore the managed native hook.",
        ))
    };
    let hook_plan = if let Some(cmd_str) = hook_cmd {
        let trimmed_hook = cmd_str.trim();
        let matches_installed_template = bundle::render_installed_native_hook_command(target_dir)
            .is_ok_and(|template| template == trimmed_hook)
            || fs::canonicalize(target_dir).is_ok_and(|canon_target| {
                bundle::render_installed_native_hook_command(&canon_target)
                    .is_ok_and(|template| template == trimmed_hook)
            });
        let matches_embedded_template =
            bundle::embedded_default_hook_command().as_deref() == Some(trimmed_hook);
        if native_hook_exe.is_some() {
            if matches_installed_template {
                if is_executable_file(&native_bin) {
                    if is_trusted_native_mcp_executable_with_allow(
                        &native_bin,
                        target_dir,
                        opts.project_dir.as_deref(),
                        opts.trusted_target_bin.as_deref(),
                        opts.trusted_target_sha256.as_deref(),
                    ) {
                        HookProbePlan::Executable(native_bin)
                    } else {
                        untrusted_hook_error()
                    }
                } else {
                    HookProbePlan::LegacyStatic {
                        bytes: 3,
                        missing_node: String::new(),
                    }
                }
            } else if matches_embedded_template {
                match resolve_embedded_default_hook_executable(target_dir) {
                    Some(exe) => {
                        if is_trusted_native_mcp_executable_with_allow(
                            &exe,
                            target_dir,
                            opts.project_dir.as_deref(),
                            opts.trusted_target_bin.as_deref(),
                            opts.trusted_target_sha256.as_deref(),
                        ) {
                            HookProbePlan::Executable(exe)
                        } else {
                            untrusted_hook_error()
                        }
                    }
                    None => HookProbePlan::LegacyStatic {
                        bytes: 3,
                        missing_node: String::new(),
                    },
                }
            } else if is_trusted_native_hook_command_with_allow(
                cmd_str,
                target_dir,
                opts.project_dir.as_deref(),
                opts.trusted_target_bin.as_deref(),
                opts.trusted_target_sha256.as_deref(),
            ) {
                match parse_direct_native_hook_executable(trimmed_hook, target_dir) {
                    Some(exe)
                        if is_trusted_native_mcp_executable_with_allow(
                            &exe,
                            target_dir,
                            opts.project_dir.as_deref(),
                            opts.trusted_target_bin.as_deref(),
                            opts.trusted_target_sha256.as_deref(),
                        ) =>
                    {
                        HookProbePlan::Executable(exe)
                    }
                    _ => untrusted_hook_error(),
                }
            } else {
                untrusted_hook_error()
            }
        } else if let Some(ref pinned) = pinned_hook_node
            && !is_executable_file(Path::new(pinned))
        {
            if cfg!(windows) {
                HookProbePlan::Error(format!(
                    "Configured SessionStart executable not found or not executable: {pinned}"
                ))
            } else {
                HookProbePlan::LegacyStatic {
                    bytes: cmd_str.len().max(1),
                    missing_node: pinned.clone(),
                }
            }
        } else {
            HookProbePlan::LegacyStatic {
                bytes: cmd_str.len().max(1),
                missing_node: String::new(),
            }
        }
    } else if let Some(hook_exe) = native_hook_exe {
        HookProbePlan::Executable(hook_exe)
    } else {
        HookProbePlan::Error(format!(
            "Missing SessionStart hook configuration or executable: {}",
            native_bin.display()
        ))
    };

    PlannedProbes {
        configured_mcp_cmd,
        mcp_cmd_unexpanded_var,
        live_args,
        mcp_config_tools,
        installed_profile,
        mcp_plan,
        hook_plan,
    }
}

pub(super) fn execute_live_probes(
    target_dir: &Path,
    workspace_dir: &Path,
    need_rg_probe: bool,
    empty_path_isolation: bool,
    precomputed_agy_probe: Option<agy_cli::AgyProbe>,
    planned: &PlannedProbes,
) -> LiveProbeResults {
    std::thread::scope(|s| {
        let rg_handle = need_rg_probe.then(|| s.spawn(|| has_command("rg", &["--version"])));

        let agy_handle = s.spawn(|| {
            let probe = if let Some(p) = precomputed_agy_probe {
                p
            } else if empty_path_isolation {
                agy_cli::AgyProbe {
                    available: false,
                    version: None,
                }
            } else {
                agy_cli::probe_agy_cli()
            };
            if !probe.available {
                return (probe, None, None);
            }
            let (val_res, plugin_q) = std::thread::scope(|inner| {
                let v_handle = inner.spawn(|| agy_cli::validate_plugin_with_agy(target_dir));
                let p_res = agy_cli::query_agy_plugin_status(PLUGIN_NAME);
                let v_res = v_handle.join().ok();
                (v_res, p_res)
            });
            (probe, val_res, Some(plugin_q))
        });

        let mcp_handle = match &planned.mcp_plan {
            McpProbePlan::Live {
                candidate,
                probe_dir,
            } => {
                let cand = candidate.as_path();
                let pdir = probe_dir.as_deref();
                let args_slice = planned.live_args.as_slice();
                Some(s.spawn(move || agy_cli::verify_mcp_binary_live(cand, args_slice, pdir)))
            }
            McpProbePlan::StaticLegacyNode | McpProbePlan::Error(_) => None,
        };

        let hook_live_res = match &planned.hook_plan {
            HookProbePlan::Executable(hook_exe) => Some((
                "executable",
                agy_cli::verify_session_start_hook_live(hook_exe, target_dir, workspace_dir),
            )),
            HookProbePlan::LegacyStatic { .. } | HookProbePlan::Error(_) => None,
        };

        let mcp_live_res = mcp_handle.map(|h| {
            h.join()
                .unwrap_or(Err(String::from("MCP probe thread panicked")))
        });
        let (agy_probe, agy_val_res, agy_plugin_query) = agy_handle.join().unwrap_or((
            agy_cli::AgyProbe {
                available: false,
                version: None,
            },
            None,
            None,
        ));
        let has_path_rg = rg_handle.and_then(|h| h.join().ok()).unwrap_or(false);
        LiveProbeResults {
            has_path_rg,
            agy_probe,
            agy_val_res,
            agy_plugin_query,
            mcp_live_res,
            hook_live_res,
        }
    })
}
