//! `update` subcommand delegating to `super::super::updater` with interactive
//! prompting, native config path refresh, bin-shim sync, and post-update doctor verification.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use serde_json::Value;

use super::super::updater::{self, InstallKind, UpdateChannel, UpdateRunOptions, UpdateRunStatus};
use super::{
    DEFAULT_REPO_URL, InstallerOptions, agy_cli, bundle, config, doctor, install, mcp_config,
    path_exists, rules, shims,
};
use crate::utils::fs_utils::{is_native_rust_plugin_install, resolve_path};

fn prompt_yn_skip(q: &str) -> &'static str {
    print!("{q}");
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

fn is_skipped(s: UpdateRunStatus) -> bool {
    matches!(
        s,
        UpdateRunStatus::SkippedDisabled
            | UpdateRunStatus::SkippedLocked
            | UpdateRunStatus::ManualUpdateRequired
    )
}

fn refresh_native_paths(dst: &Path) {
    if is_native_rust_plugin_install(dst) && config::copied_plugin_skip_reason(dst).is_none() {
        let _ = bundle::apply_native_install_paths(dst, dst, None);
    }
}

fn handle_post_update_config_persist(
    opts: &InstallerOptions,
    status: UpdateRunStatus,
    persist_res: Result<bool, String>,
) -> Result<(), String> {
    match persist_res {
        Ok(_) => Ok(()),
        Err(err) if status == UpdateRunStatus::Updated => {
            if !opts.quiet {
                eprintln!(
                    "Warning: update completed, but failed to persist config overrides: {err}"
                );
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

pub fn run_update(opts: &InstallerOptions) -> Result<(), String> {
    let dst = resolve_path(&opts.target_dir.to_string_lossy(), None);
    if !path_exists(&dst) {
        return Err(format!(
            "agy-fast is not installed at {}. Run 'install' first.",
            dst.display()
        ));
    }
    if opts.dry_run {
        if !opts.quiet {
            println!(
                "[dry-run] Would run update for {} (checkOnly={}, force={})",
                dst.display(),
                opts.check_only,
                opts.force
            );
        }
        return Ok(());
    }
    let env = updater::current_env();
    let run_skip = |raw: &str| -> Result<(), String> {
        if matches!(raw.to_ascii_lowercase().as_str(), "none" | "clear") {
            let _ = updater::clear_skipped_version(&env, Some(&dst))?;
            if !opts.quiet {
                println!("Cleared skipped update version preference.");
            }
        } else {
            let r = updater::skip_update_version(raw, &env, Some(&dst))?;
            if !opts.quiet {
                println!("Skipped notifications for agy-fast v{}.", r.version);
            }
        }
        Ok(())
    };
    if !opts.skip_version.is_empty() {
        return run_skip(&opts.skip_version);
    }

    let ch = (!opts.channel.is_empty())
        .then(|| UpdateChannel::from_str_opt(&opts.channel))
        .flatten();
    let repo = if !opts.repo_url.is_empty() {
        Some(opts.repo_url.clone())
    } else if opts.clear_repo_url {
        Some(DEFAULT_REPO_URL.into())
    } else {
        None
    };
    let make = |check_only| UpdateRunOptions {
        plugin_dir: dst.clone(),
        check_only,
        force: opts.force,
        background: false,
        channel: ch,
        repo_url: repo.clone(),
        timeout_ms: Some(60_000),
        env: Some(&env),
        http_client: None,
        checksums_text: None,
    };

    let mut prefetched = None;
    if opts.prompt_update && !opts.check_only {
        let check = updater::run_plugin_update(&make(true));
        if check.status == UpdateRunStatus::Error {
            if !opts.quiet {
                println!("{}", check.message);
            }
            return Err(check.error.unwrap_or(check.message));
        }
        if check.status == UpdateRunStatus::Available {
            if !opts.quiet {
                println!("{}", check.message);
            }
            let managed = matches!(
                check.install_kind,
                InstallKind::Copied | InstallKind::GitClone
            );
            let label = check.latest_version.as_deref().map_or_else(
                || "latest".into(),
                |lv| format!("v{} -> v{lv}", check.current_version),
            );
            let q = if managed {
                format!("Update agy-fast {label} now? [y]es / [n]o / [s]kip (default: n): ")
            } else {
                format!(
                    "Manual update required ({}). Skip {label}? [s]kip / [n]o (default: n): ",
                    check.install_kind.as_str()
                )
            };
            match prompt_yn_skip(&q) {
                "skip" => {
                    if let Some(ref lv) = check.latest_version {
                        run_skip(lv)?;
                    }
                    return Ok(());
                }
                "yes" if managed => {}
                _ => {
                    if !opts.quiet {
                        println!("No changes made.");
                    }
                    return Ok(());
                }
            }
        } else {
            prefetched = Some(check);
        }
    }

    let res = prefetched.unwrap_or_else(|| updater::run_plugin_update(&make(opts.check_only)));
    if !opts.check_only && res.status != UpdateRunStatus::Error && !is_skipped(res.status) {
        handle_post_update_config_persist(
            opts,
            res.status,
            config::persist_config_patch_from_opts(opts, true),
        )?;
    }
    let prefs =
        config::resolve_install_prefs(&opts.tool_loading, &opts.tool_profile, &opts.rules_profile);
    let reapply = !opts.tool_loading.is_empty()
        || !opts.tool_profile.is_empty()
        || !opts.rules_profile.is_empty()
        || opts.force;
    if !opts.check_only
        && res.status != UpdateRunStatus::Error
        && !is_skipped(res.status)
        && (reapply || res.status == UpdateRunStatus::Updated)
    {
        refresh_native_paths(&dst);
        if reapply {
            let _ = mcp_config::apply_tool_loading_to_copied_plugin_dir(
                &dst,
                &prefs.tool_loading,
                &prefs.tool_profile,
                None,
            );
            let _ =
                rules::apply_rules_profile_to_copied_plugin_dir(&dst, &prefs.rules_profile, None);
        }
    }
    if !opts.quiet {
        println!("{}", res.message);
        if opts.check_only && res.status == UpdateRunStatus::Available {
            if let Some(ref u) = res.release_url {
                println!("  - Release notes: {u}");
            }
            println!("  - Update now   : agy-fast update");
        }
    }
    if res.status == UpdateRunStatus::Error {
        return Err(res.error.unwrap_or(res.message));
    }
    if opts.check_only {
        return Ok(());
    }
    settle(res.status, &dst, opts, &prefs)
}

/// Finishes an update, or proves that an earlier one is finished.
///
/// The updater records a release as applied when its files are in place. A later step can still
/// fail, and the next run then finds nothing to update, so it must check the installation again.
fn settle(
    status: UpdateRunStatus,
    dst: &Path,
    opts: &InstallerOptions,
    prefs: &config::ResolvedInstallPrefs,
) -> Result<(), String> {
    let sync_isolated = !opts.is_project && !opts.is_custom_target && !opts.skip_acp;
    let check_shims = opts.bin_shim
        || !opts.bin_shim_dir.is_empty()
        || shims::inspect_bin_shims(dst, &opts.bin_shim_dir)
            .iter()
            .any(|s| {
                matches!(
                    s.get("status").and_then(Value::as_str),
                    Some("ok" | "stale")
                )
            });
    let check = |quiet| {
        let doc = install::post_action_doctor_options(dst, opts, sync_isolated, check_shims);
        doctor::run_doctor(dst, quiet, &doc)
    };
    match status {
        UpdateRunStatus::Updated => {}
        UpdateRunStatus::UpToDate if check(true)?.ok => return Ok(()),
        UpdateRunStatus::UpToDate => {
            if !opts.quiet {
                println!("The installed release is not healthy. Finishing the update...");
            }
        }
        _ => return Ok(()),
    }
    if check_shims {
        let sd = shims::resolve_bin_shim_dir(&opts.bin_shim_dir);
        shims::sync_bin_shims(dst, &sd, opts.quiet).map_err(|e| {
            format!(
                "Plugin update completed, but failed to sync PATH bin shims in {}: {e}.",
                sd.display()
            )
        })?;
    }
    if sync_isolated && let Ok(lt) = fs::canonicalize(dst) {
        let src = bundle::PluginSource::Directory(lt.clone());
        for iso in agy_cli::discover_isolated_plugin_dirs(dst) {
            let _ = install::sync_isolated_profile_public(&src, &lt, prefs, opts.quiet, &iso);
        }
    }
    let outcome = check(opts.quiet)?;
    if !outcome.ok {
        return Err(format!(
            "Post-update health check failed: {}",
            outcome.failure_cause()
        ));
    }
    if !opts.quiet {
        println!(
            "\nUpdate complete. Start a new session (or reload Desktop/IDE window) to load the updated MCP server."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_update_config_error_warns_after_commit_and_fails_otherwise() {
        let opts = InstallerOptions {
            quiet: true,
            ..InstallerOptions::default()
        };
        assert!(
            handle_post_update_config_persist(
                &opts,
                UpdateRunStatus::Updated,
                Err("oversized config".into()),
            )
            .is_ok()
        );
        let err = handle_post_update_config_persist(
            &opts,
            UpdateRunStatus::UpToDate,
            Err("oversized config".into()),
        );
        assert_eq!(err.err().as_deref(), Some("oversized config"));
    }

    /// A release that is in place but does not work must fail again on the next run.
    #[test]
    fn a_retry_checks_an_applied_release() -> Result<(), Box<dyn std::error::Error>> {
        let plugin = tempfile::tempdir()?;
        fs::write(plugin.path().join("plugin.json"), r#"{"name":"agy-fast"}"#)?;
        let opts = InstallerOptions {
            quiet: true,
            is_custom_target: true,
            target_dir: plugin.path().to_path_buf(),
            ..InstallerOptions::default()
        };
        let prefs = config::resolve_install_prefs("", "", "");
        for status in [UpdateRunStatus::Updated, UpdateRunStatus::UpToDate] {
            let error = settle(status, plugin.path(), &opts, &prefs)
                .err()
                .ok_or("a broken installation passed")?;
            assert!(error.contains("mcp_config.json is missing"), "{error}");
            assert!(error.contains("--target"), "{error}");
        }
        assert!(settle(UpdateRunStatus::SkippedLocked, plugin.path(), &opts, &prefs).is_ok());
        Ok(())
    }
}
