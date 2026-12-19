//! `update` subcommand delegating to `super::super::updater` with interactive
//! prompting, native config path refresh, bin-shim sync, and post-update doctor verification.

use std::fs;
use std::io::{self, Write};

use serde_json::{Map, Value, json};

use super::super::updater::{
    self, InstallKind, UpdateChannel, UpdateRunOptions, UpdateRunResult, UpdateRunStatus,
};
use super::{
    DEFAULT_REPO_URL, InstallerOptions, agy_cli, bundle, config, doctor, install,
    is_native_mcp_command, mcp_config, native_binary_path, path_exists, rules, shims,
};
use crate::utils::fs_utils::{is_native_rust_plugin_install, resolve_path};

fn prompt_update_decision(question: &str) -> &'static str {
    print!("{question}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_err() {
        return "no";
    }
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => "yes",
        "s" | "skip" => "skip",
        _ => "no",
    }
}

fn is_skipped_status(status: UpdateRunStatus) -> bool {
    matches!(
        status,
        UpdateRunStatus::SkippedDisabled
            | UpdateRunStatus::SkippedLocked
            | UpdateRunStatus::ManualUpdateRequired
    )
}

fn explicit_native_pin<'a>(
    opts: &InstallerOptions,
    resolved_node_path: &'a str,
) -> Option<&'a str> {
    if resolved_node_path == "auto" || resolved_node_path == "node" {
        return None;
    }
    let explicit = config::parse_node_path_value(&opts.node_path).is_some()
        || std::env::var("AGY_FAST_NODE_PATH")
            .is_ok_and(|raw| config::parse_node_path_value(&raw).is_some());
    (explicit && is_native_mcp_command(resolved_node_path)).then_some(resolved_node_path)
}

pub fn run_update(opts: &InstallerOptions) -> Result<(), String> {
    let resolved_dst = resolve_path(&opts.target_dir.to_string_lossy(), None);
    if !path_exists(&resolved_dst) {
        return Err(format!(
            "agy-fast is not installed at {}. Run 'install' first.",
            resolved_dst.display()
        ));
    }

    if opts.dry_run {
        if !opts.quiet {
            println!(
                "[dry-run] Would run update for {} (checkOnly={}, force={})",
                resolved_dst.display(),
                opts.check_only,
                opts.force
            );
        }
        return Ok(());
    }

    if !opts.check_only {
        let _ = config::persist_config_patch_from_opts(opts, false)?;
    }

    let env_map = updater::current_env();

    let run_skip = |raw_ver: &str| -> Result<(), String> {
        let lower = raw_ver.to_ascii_lowercase();
        if lower == "none" || lower == "clear" {
            let _ = updater::clear_skipped_version(&env_map, Some(&resolved_dst))?;
            if !opts.quiet {
                println!("Cleared skipped update version preference.");
            }
        } else {
            let res = updater::skip_update_version(raw_ver, &env_map, Some(&resolved_dst))?;
            if !opts.quiet {
                println!("Skipped notifications for agy-fast v{}.", res.version);
            }
        }
        Ok(())
    };

    if !opts.skip_version.is_empty() {
        return run_skip(&opts.skip_version);
    }

    let channel_opt = if opts.channel.is_empty() {
        None
    } else {
        UpdateChannel::from_str_opt(&opts.channel)
    };
    let repo_opt = if !opts.repo_url.is_empty() {
        Some(opts.repo_url.clone())
    } else if opts.clear_repo_url {
        Some(DEFAULT_REPO_URL.to_string())
    } else {
        None
    };

    let make_run_opts = |check_only: bool| UpdateRunOptions {
        plugin_dir: resolved_dst.clone(),
        check_only,
        force: opts.force,
        background: false,
        channel: channel_opt,
        repo_url: repo_opt.clone(),
        timeout_ms: Some(60_000),
        env: Some(&env_map),
        http_client: None,
        checksums_text: None,
    };

    let mut result: Option<UpdateRunResult> = None;

    if opts.prompt_update && !opts.check_only {
        let check_res = updater::run_plugin_update(&make_run_opts(true));
        if check_res.status == UpdateRunStatus::Error {
            if !opts.quiet {
                println!("{}", check_res.message);
            }
            return Err(check_res.error.unwrap_or(check_res.message));
        }
        if check_res.status == UpdateRunStatus::Available {
            if !opts.quiet {
                println!("{}", check_res.message);
                if let Some(ref sha) = check_res.commit_sha {
                    let short: String = sha.chars().take(12).collect();
                    println!("Commit       : {short}");
                }
                if let Some(ref url) = check_res.compare_url {
                    println!("Compare diff : {url}");
                }
                if let Some(ref url) = check_res.release_url {
                    println!("Release notes: {url}");
                }
                if let Some(ref ts) = check_res.published_at {
                    println!("Published at : {ts}");
                }
            }
            let target_label = match &check_res.latest_version {
                Some(lv) => format!("v{} -> v{lv}", check_res.current_version),
                None => format!(
                    "branch '{}'",
                    check_res.latest_ref.as_deref().unwrap_or("main")
                ),
            };
            let is_managed = matches!(
                check_res.install_kind,
                InstallKind::Copied | InstallKind::GitClone
            );
            let question = if is_managed {
                format!(
                    "Update agy-fast {target_label} now? [y]es / [n]o / [s]kip this version (default: n): "
                )
            } else {
                format!(
                    "This install ({}) requires manual git pull/build. Skip notifications for {target_label}? [s]kip / [n]o (default: n): ",
                    check_res.install_kind.as_str()
                )
            };
            match prompt_update_decision(&question) {
                "skip" => {
                    if let Some(ref lv) = check_res.latest_version {
                        run_skip(lv)?;
                    } else if !opts.quiet {
                        println!("Skipped for now (no semver version tag to persist).");
                    }
                    return Ok(());
                }
                "yes" if is_managed => {}
                _ => {
                    if !opts.quiet {
                        if is_managed {
                            println!(
                                "Update declined. Run `agy-fast update` whenever you are ready."
                            );
                        } else {
                            println!("No changes made.");
                        }
                    }
                    return Ok(());
                }
            }
        } else {
            result = Some(check_res);
        }
    }

    let final_res =
        result.unwrap_or_else(|| updater::run_plugin_update(&make_run_opts(opts.check_only)));

    if !opts.check_only
        && final_res.status != UpdateRunStatus::Error
        && !is_skipped_status(final_res.status)
        && (!opts.tool_loading.is_empty()
            || !opts.tool_profile.is_empty()
            || !opts.rules_profile.is_empty()
            || !opts.node_path.is_empty()
            || opts.force)
    {
        let prefs = config::resolve_install_prefs(
            &opts.tool_loading,
            &opts.tool_profile,
            &opts.rules_profile,
            &opts.node_path,
        );
        let eff_mode = prefs.tool_loading;
        let eff_profile = prefs.tool_profile;
        let eff_rules = prefs.rules_profile;
        let eff_node_bin = prefs.node_path;
        let cmd_opt = if eff_node_bin == "auto" {
            None
        } else {
            Some(eff_node_bin.as_str())
        };
        let is_native_target = is_native_rust_plugin_install(&resolved_dst);
        let native_pin = explicit_native_pin(opts, &eff_node_bin);
        if is_native_target && config::copied_plugin_skip_reason(&resolved_dst).is_none() {
            let _ = bundle::apply_native_install_paths(&resolved_dst, &resolved_dst, native_pin);
        }
        let loading_cmd_opt = if is_native_target {
            native_pin
        } else {
            cmd_opt
        };
        let _ = mcp_config::apply_tool_loading_to_copied_plugin_dir(
            &resolved_dst,
            &eff_mode,
            &eff_profile,
            loading_cmd_opt,
        );
        if !is_native_rust_plugin_install(&resolved_dst)
            && let Some(cmd) = cmd_opt
        {
            let _ = mcp_config::apply_command_to_copied_hooks(&resolved_dst, cmd);
        }
        let _ = rules::apply_rules_profile_to_copied_plugin_dir(&resolved_dst, &eff_rules, None);
    }

    if !opts.quiet {
        println!("{}", final_res.message);
        if opts.check_only && final_res.status == UpdateRunStatus::Available {
            if let Some(ref sha) = final_res.commit_sha {
                let short: String = sha.chars().take(12).collect();
                println!("Commit       : {short}");
            }
            if let Some(ref url) = final_res.compare_url {
                println!("Compare diff : {url}");
            }
            if let Some(ref url) = final_res.release_url {
                println!("Release notes: {url}");
            }
            println!("  - Update now : agy-fast update");
            if let Some(ref lv) = final_res.latest_version {
                println!("  - Skip v{lv}: agy-fast update --skip-version {lv}");
            }
            println!("  - Auto-update: agy-fast config --auto-update auto");
            println!("  - Turn off   : agy-fast config --auto-update off");
        }
    }

    if final_res.status == UpdateRunStatus::Error {
        return Err(final_res.error.unwrap_or(final_res.message));
    }

    if !opts.check_only
        && !is_skipped_status(final_res.status)
        && (!opts.channel.is_empty() || !opts.repo_url.is_empty() || opts.clear_repo_url)
    {
        let mut post_patch = Map::new();
        let mut post_delete = Vec::new();
        if !opts.channel.is_empty() {
            post_patch.insert(String::from("channel"), json!(opts.channel));
        }
        if !opts.repo_url.is_empty() {
            post_patch.insert(String::from("repoUrl"), json!(opts.repo_url));
        }
        if opts.clear_repo_url {
            post_delete.push("repoUrl");
        }
        let _ = config::write_updater_config_file(&post_patch, &post_delete)?;
    }

    if final_res.status == UpdateRunStatus::Updated {
        let post_prefs = config::resolve_install_prefs(
            &opts.tool_loading,
            &opts.tool_profile,
            &opts.rules_profile,
            &opts.node_path,
        );
        let post_cmd_opt = explicit_native_pin(opts, &post_prefs.node_path);
        if is_native_rust_plugin_install(&resolved_dst)
            && config::copied_plugin_skip_reason(&resolved_dst).is_none()
        {
            let _ = bundle::apply_native_install_paths(&resolved_dst, &resolved_dst, post_cmd_opt);
        }
        let existing_shims = shims::inspect_bin_shims(&resolved_dst, &opts.bin_shim_dir);
        let has_managed_shims = existing_shims.iter().any(|s| {
            matches!(
                s.get("status").and_then(Value::as_str),
                Some("ok" | "stale")
            )
        });
        let explicit_shim_req = opts.bin_shim || !opts.bin_shim_dir.is_empty();
        if explicit_shim_req || has_managed_shims {
            let shim_dir = shims::resolve_bin_shim_dir(&opts.bin_shim_dir);
            if let Err(err) = shims::sync_bin_shims(&resolved_dst, &shim_dir, opts.quiet) {
                return Err(format!(
                    "Plugin update already completed, but failed to sync PATH bin shims in {}: {err}. Re-run 'agy-fast install --bin-shim' to repair shims.",
                    shim_dir.display()
                ));
            }
        }

        let is_global = !opts.is_project && !opts.is_custom_target;
        let sync_isolated = is_global && !opts.skip_acp;
        if sync_isolated && let Ok(link_target) = fs::canonicalize(&resolved_dst) {
            let src = bundle::PluginSource::Directory(link_target.clone());
            for isolated in agy_cli::discover_isolated_plugin_dirs(&resolved_dst) {
                let _ = install::sync_isolated_profile_public(
                    &src,
                    &link_target,
                    &post_prefs.tool_loading,
                    &post_prefs.tool_profile,
                    &post_prefs.rules_profile,
                    opts.quiet,
                    &isolated,
                );
            }
        }
        let project_ws = if opts.is_project {
            doctor::project_workspace_from_target(&resolved_dst)
        } else {
            None
        };
        let managed_bin = native_binary_path(&resolved_dst);
        let managed_bin_sha256 = doctor::compute_regular_file_sha256_hex(&managed_bin);
        let doc_opts = doctor::DoctorOptions {
            check_isolated: sync_isolated,
            check_bin_shims: opts.bin_shim || !opts.bin_shim_dir.is_empty() || has_managed_shims,
            skip_bin_shims: opts.is_project && opts.bin_shim_dir.is_empty(),
            workspace_dir: project_ws.clone().unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| resolved_dst.clone())
            }),
            project_dir: project_ws,
            trusted_target_bin: Some(managed_bin),
            trusted_target_sha256: managed_bin_sha256,
            bin_shim_dir: opts.bin_shim_dir.clone(),
            ..doctor::DoctorOptions::default()
        };
        let outcome = doctor::run_doctor(&resolved_dst, opts.quiet, &doc_opts)?;
        if !outcome.ok {
            return Err(String::from("Post-update health check failed."));
        }
        if !opts.quiet {
            println!();
            println!(
                "Update complete. Start a new session (or reload Desktop/IDE window) to load the updated MCP server."
            );
        }
    }

    Ok(())
}
