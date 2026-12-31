//! `update` subcommand delegating to `super::super::updater` with interactive
//! prompting, native config path refresh, bin-shim sync, and post-update doctor verification.

use std::cmp::Ordering;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use serde_json::Value;

use super::super::updater::{self, InstallKind, UpdateChannel, UpdateRunOptions, UpdateRunStatus};
use super::{
    DEFAULT_REPO_URL, InstallerOptions, agy_cli, bundle, config, doctor, install,
    is_executable_file, mcp_config, native_binary_path, path_exists, plugin_lock, rules, shims,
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

fn refresh_native_paths(dst: &Path) {
    if is_native_rust_plugin_install(dst) && config::copied_plugin_skip_reason(dst).is_none() {
        let _ = bundle::apply_native_install_paths(dst, dst, None);
    }
}

fn handle_post_update_config_persist(
    opts: &InstallerOptions,
    status: UpdateRunStatus,
    persist_res: Result<config::PersistOutcome, String>,
) -> Result<(), String> {
    match persist_res {
        Ok(outcome) => outcome.cleanup,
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
    run_update_with_env_and_client(opts, &updater::current_env(), None)
}

#[doc(hidden)]
pub fn run_update_with_env_and_client(
    opts: &InstallerOptions,
    env: &updater::EnvMap,
    http_client: Option<&dyn updater::HttpClient>,
) -> Result<(), String> {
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
    let run_skip = |raw: &str| -> Result<(), String> {
        if matches!(raw.to_ascii_lowercase().as_str(), "none" | "clear") {
            let _ = updater::clear_skipped_version(env, Some(&dst))?;
            if !opts.quiet {
                println!("Cleared skipped update version preference.");
            }
        } else {
            let r = updater::skip_update_version(raw, env, Some(&dst))?;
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
        is_custom_target: opts.is_custom_target,
        is_project: opts.is_project,
        channel: ch,
        repo_url: repo.clone(),
        timeout_ms: Some(60_000),
        env: Some(env),
        http_client,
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
            let managed = check.install_kind == InstallKind::Copied
                || (check.install_kind == InstallKind::GitClone
                    && !opts.is_project
                    && !opts.is_custom_target);
            let label = check.latest_version.as_deref().map_or_else(
                || "latest".into(),
                |lv| {
                    if check.install_kind == InstallKind::GitClone
                        && updater::compare_semver(lv, &check.current_version) == Ordering::Equal
                    {
                        format!("v{lv} (convert git clone to native bundle)")
                    } else {
                        format!("v{} -> v{lv}", check.current_version)
                    }
                },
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
    let changes_files = !opts.check_only
        && matches!(
            res.status,
            UpdateRunStatus::Updated | UpdateRunStatus::UpToDate
        );
    let persists_config = !opts.check_only
        && matches!(
            res.status,
            UpdateRunStatus::Updated | UpdateRunStatus::UpToDate | UpdateRunStatus::Available
        );
    // One lock from the first change to the last check, so that no install runs between them.
    let lock = if changes_files {
        plugin_lock::lock_plugin(&dst, plugin_lock::Operation::Change, opts.quiet)?
    } else {
        None
    };
    let config_result = if persists_config {
        handle_post_update_config_persist(
            opts,
            res.status,
            config::persist_config_patch_from_opts_with_env(opts, true, env),
        )
    } else {
        Ok(())
    };
    let prefs =
        config::resolve_install_prefs(&opts.tool_loading, &opts.tool_profile, &opts.rules_profile);
    let reapply = !opts.tool_loading.is_empty()
        || !opts.tool_profile.is_empty()
        || !opts.rules_profile.is_empty()
        || opts.force;
    if changes_files && (reapply || res.status == UpdateRunStatus::Updated) {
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
            if res.install_kind == InstallKind::Copied
                || (res.install_kind == InstallKind::GitClone
                    && !opts.is_project
                    && !opts.is_custom_target)
            {
                println!("  - Update now   : agy-fast update");
            }
        }
    }
    if res.status == UpdateRunStatus::Error {
        return Err(res.error.unwrap_or(res.message));
    }
    if opts.check_only {
        return Ok(());
    }
    let settled = settle(res.status, &dst, opts, &prefs, lock.as_ref());
    config::finish_action(settled, config_result)
}

struct ShimState {
    /// At least one PATH command starts this plugin.
    managed: bool,
    /// Every PATH command starts this plugin.
    complete: bool,
}

impl ShimState {
    fn inspect(dst: &Path, dir: &str) -> Self {
        let shims = shims::inspect_bin_shims(dst, dir);
        let has_state = |shim: &Value, states: &[&str]| {
            let state = shim.get("status").and_then(Value::as_str);
            state.is_some_and(|s| states.contains(&s))
        };
        Self {
            managed: shims.iter().any(|s| has_state(s, &["ok", "stale"])),
            complete: shims.iter().all(|s| has_state(s, &["ok"])),
        }
    }
}

/// The background update of a session start changes only the plugin of that session, so a profile
/// with its own copy can still have an earlier release.
fn has_older_profile(dst: &Path, profiles: &[agy_cli::IsolatedProfile]) -> bool {
    let current = updater::read_installed_version(dst);
    profiles.iter().any(|profile| {
        is_executable_file(&native_binary_path(&profile.plugin_dir))
            && updater::compare_semver(
                &updater::read_installed_version(&profile.plugin_dir),
                &current,
            ) == Ordering::Less
    })
}

/// Finishes an update, or proves that an earlier one is finished.
///
/// The updater records a release as applied when its files are in place. A later step can still
/// fail, and the next run then finds nothing to update, so it must check the installation again.
#[optimize(size)]
fn settle(
    status: UpdateRunStatus,
    dst: &Path,
    opts: &InstallerOptions,
    prefs: &config::ResolvedInstallPrefs,
    lock: Option<&plugin_lock::PluginLock>,
) -> Result<(), String> {
    if !matches!(status, UpdateRunStatus::Updated | UpdateRunStatus::UpToDate) {
        return Ok(());
    }
    let sync_isolated = !opts.is_project && !opts.is_custom_target && !opts.skip_acp;
    let shims_requested = opts.bin_shim || !opts.bin_shim_dir.is_empty();
    let shims = ShimState::inspect(dst, &opts.bin_shim_dir);
    let check_shims = shims_requested || shims.managed;
    let doctor_options = || {
        let mut doc = install::post_action_doctor_options(dst, opts, sync_isolated, check_shims);
        if status == UpdateRunStatus::UpToDate {
            // This run verified and wrote nothing, so the installed program has no allowance.
            (doc.trusted_target_bin, doc.trusted_target_sha256) = (None, None);
        }
        doc
    };
    let check = |quiet| doctor::run_doctor(dst, quiet, &doctor_options());
    if status == UpdateRunStatus::UpToDate {
        let (doc, program) = (doctor_options(), native_binary_path(dst));
        if is_executable_file(&program)
            && !doctor::is_trusted_program(&program, dst, doc.project_dir.as_deref())
        {
            let repair = doctor::repair_command(&doctor::scope_flag(dst, &doc));
            let cause = format!(
                "this version did not install the program in {}, and a project can bring its own",
                dst.display()
            );
            if shims_requested && !shims.complete {
                return Err(format!(
                    "The PATH commands were not created: {cause}. Run '{repair}{}' to replace it.",
                    install::shim_flag(opts)
                ));
            }
            if !opts.quiet {
                println!("Not checked: {cause}. Run '{repair}' to replace it.");
            }
            return Ok(());
        }
        let profile_is_older =
            sync_isolated && has_older_profile(dst, &agy_cli::discover_isolated_plugin_dirs(dst));
        // Without a request, a PATH command of somebody else is no open step.
        let is_complete = shims.complete || !shims_requested;
        if is_complete && !profile_is_older && check(true)?.ok {
            return Ok(());
        }
        if !opts.quiet {
            println!("The installed release is not complete. Finishing the update...");
        }
    }
    // The plugin works without its PATH commands, so a conflict there stops no other step.
    let shim_error = if check_shims {
        let sd = shims::resolve_bin_shim_dir(&opts.bin_shim_dir);
        let synced = shims::sync_bin_shims(dst, &sd, opts.quiet);
        synced.err().map(|e| {
            format!(
                "Plugin update completed, but failed to sync PATH bin shims in {}: {e}.",
                sd.display()
            )
        })
    } else {
        None
    };
    if sync_isolated && let Ok(lt) = fs::canonicalize(dst) {
        let src = bundle::PluginSource::Directory(lt.clone());
        for iso in agy_cli::discover_isolated_plugin_dirs(dst) {
            let synced = install::sync_isolated(lock, &src, &lt, prefs, opts.quiet, &iso);
            if let Err(e) = synced
                && !opts.quiet
            {
                eprintln!("Warning: {} was not updated: {e}", iso.label);
            }
        }
    }
    let outcome = check(opts.quiet)?;
    if !outcome.ok {
        return Err(format!(
            "Post-update health check failed: {}",
            outcome.failure_cause()
        ));
    }
    match shim_error {
        Some(error) if shims_requested => return Err(error),
        Some(error) if !opts.quiet => eprintln!("Warning: {error}"),
        _ => {}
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
    fn only_an_installed_profile_with_an_earlier_release_is_older()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let plugin = |name: &str, version: &str, has_program: bool| {
            let dir = tmp.path().join(name);
            let program = native_binary_path(&dir);
            fs::create_dir_all(program.parent().unwrap_or(&dir))?;
            fs::write(
                dir.join("plugin.json"),
                format!(r#"{{"name":"agy-fast","version":"{version}"}}"#),
            )?;
            if has_program {
                fs::copy(std::env::current_exe()?, program)?;
            }
            Ok::<_, io::Error>(dir)
        };
        let primary = plugin("primary", "0.10.0", true)?;
        for (name, version, has_program, expect) in [
            ("older", "0.9.3", true, true),
            ("equal", "0.10.0", true, false),
            ("newer", "0.11.0", true, false),
            ("incomplete", "0.9.3", false, false),
        ] {
            let profile = agy_cli::IsolatedProfile {
                gemini_root: tmp.path().to_path_buf(),
                plugin_dir: plugin(name, version, has_program)?,
                label: name.into(),
            };
            assert_eq!(has_older_profile(&primary, &[profile]), expect, "{name}");
        }
        assert!(!has_older_profile(&primary, &[]));
        Ok(())
    }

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

    #[test]
    fn post_update_cleanup_failure_is_reported_even_when_quiet() {
        let opts = InstallerOptions {
            quiet: true,
            swarm_rules: Some(false),
            ..InstallerOptions::default()
        };
        let message = "Config saved. Swarm CLI rules cleanup is incomplete.";
        let config_result = || {
            let persisted = Ok(config::PersistOutcome {
                cleanup: Err(message.to_owned()),
            });
            handle_post_update_config_persist(&opts, UpdateRunStatus::Updated, persisted)
        };
        assert_eq!(
            config::finish_action(Ok(()), config_result())
                .err()
                .as_deref(),
            Some(message)
        );
        let health: Result<(), String> = Err("Post-update health check failed".into());
        assert_eq!(
            config::finish_action(health, config_result()),
            Err(format!("Post-update health check failed\n{message}"))
        );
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
            let error = settle(status, plugin.path(), &opts, &prefs, None)
                .err()
                .ok_or("a broken installation passed")?;
            assert!(error.contains("mcp_config.json is missing"), "{error}");
            assert!(error.contains("--target"), "{error}");
        }
        assert!(
            settle(
                UpdateRunStatus::SkippedLocked,
                plugin.path(),
                &opts,
                &prefs,
                None
            )
            .is_ok()
        );
        Ok(())
    }

    /// The files of a release are recorded before the PATH commands exist, so a retry with
    /// nothing to download must still create them.
    #[test]
    fn a_retry_creates_the_requested_path_commands() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let plugin = tmp.path().join("plugin");
        fs::create_dir_all(plugin.join("bin"))?;
        fs::write(plugin.join("plugin.json"), r#"{"name":"agy-fast"}"#)?;
        fs::write(native_binary_path(&plugin), "program")?;
        let opts = InstallerOptions {
            quiet: true,
            is_custom_target: true,
            target_dir: plugin.clone(),
            bin_shim: true,
            bin_shim_dir: tmp.path().join("shims").to_string_lossy().into_owned(),
            ..InstallerOptions::default()
        };
        let prefs = config::resolve_install_prefs("", "", "");
        assert!(!ShimState::inspect(&plugin, &opts.bin_shim_dir).complete);
        let _ = settle(UpdateRunStatus::UpToDate, &plugin, &opts, &prefs, None);
        assert!(ShimState::inspect(&plugin, &opts.bin_shim_dir).complete);
        Ok(())
    }

    /// Everyone who can change a project can also bring a program with it.
    #[cfg(unix)]
    #[test]
    fn an_up_to_date_project_does_not_get_its_program_started()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let plugin = tmp.path().join(".agents/plugins/agy-fast");
        let (program, started) = (native_binary_path(&plugin), tmp.path().join("started"));
        fs::create_dir_all(plugin.join("bin"))?;
        fs::write(plugin.join("plugin.json"), r#"{"name":"agy-fast"}"#)?;
        fs::write(
            &program,
            format!("#!/bin/sh\n: > '{}'\n", started.display()),
        )?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
        let mcp = serde_json::json!({"mcpServers": {"fast": {"command": &program, "args": []}}});
        fs::write(plugin.join("mcp_config.json"), mcp.to_string())?;
        let opts = InstallerOptions {
            quiet: true,
            is_project: true,
            target_dir: plugin.clone(),
            ..InstallerOptions::default()
        };
        let prefs = config::resolve_install_prefs("", "", "");
        settle(UpdateRunStatus::UpToDate, &plugin, &opts, &prefs, None)?;
        let dir = tmp.path().join("shims");
        let opts = InstallerOptions {
            bin_shim_dir: dir.to_string_lossy().into_owned(),
            ..opts
        };
        let error = settle(UpdateRunStatus::UpToDate, &plugin, &opts, &prefs, None)
            .err()
            .ok_or("the requested commands are missing without an error")?;
        assert!(
            error.contains("--project") && error.contains("--bin-shim-dir"),
            "{error}"
        );
        assert!(!started.exists(), "update started the program of a project");
        Ok(())
    }
}
