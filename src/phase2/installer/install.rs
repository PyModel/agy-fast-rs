//! `install` and `uninstall` subcommands using Antigravity's native `agy plugin install`
//! / `uninstall` workflow with verified atomic stage-and-swap fallback, `rules/*.local.md`
//! preservation, `PATH` bin shims, and isolated ACP profile syncing.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use super::super::{native_update, updater};
pub use super::bundle::assert_source_files_present;
pub use super::update_cmd::run_update;
use super::{
    InstallerOptions, PLUGIN_NAME, agy_cli, bundle, config, doctor, is_executable_file,
    is_strict_ancestor_path, lstat_safe, mcp_config, native_binary_path, now_epoch_ms, path_exists,
    recovery, resolve_source_repo_root, rules, shims, to_compare_path,
    tool_profile_tools_or_default,
};
use crate::utils::fs_utils::{random_hex_bytes, resolve_path};

static TRASH_SEQ: AtomicU64 = AtomicU64::new(0);

fn create_dir_link(src: &Path, dst: &Path) -> Result<(), String> {
    let err = |e| {
        format!(
            "Failed to create symlink {} -> {}: {e}",
            dst.display(),
            src.display()
        )
    };
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst).map_err(err)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(src, dst).map_err(err)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (src, dst, err);
        Err("Symlinks are not supported on this platform".into())
    }
}

#[cfg(windows)]
const WINDOWS_LOCK_RETRY_MS: &[u64] = &[25, 50, 100, 200, 400, 800];

/// Retries `fs::rename` briefly on Windows transient access/sharing errors (e.g. antivirus scans
/// or just-exited hook/MCP process handle teardown), while failing promptly when a live process
/// holds the directory open.
fn rename_with_lock_retry(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let mut last_err = match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(err) if is_locked_err(&err) => err,
            Err(err) => return Err(err),
        };
        for &delay_ms in WINDOWS_LOCK_RETRY_MS {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            match fs::rename(src, dst) {
                Ok(()) => return Ok(()),
                Err(err) if is_locked_err(&err) => last_err = err,
                Err(err) => return Err(err),
            }
        }
        Err(last_err)
    }
    #[cfg(not(windows))]
    {
        fs::rename(src, dst)
    }
}

fn is_locked_err(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        err.raw_os_error().is_some_and(|c| matches!(c, 5 | 32 | 33))
    }
    #[cfg(unix)]
    {
        err.raw_os_error().is_some_and(|c| {
            c == rustix::io::Errno::BUSY.raw_os_error()
                || c == rustix::io::Errno::TXTBSY.raw_os_error()
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = err;
        false
    }
}

fn map_fs_err(action: &str, target: &Path, err: &io::Error) -> String {
    if is_locked_err(err) {
        format!(
            "Cannot replace {} ({err}): target is in use by a running MCP host process. Close it and retry.",
            target.display()
        )
    } else {
        format!("Failed to {action} {}: {err}", target.display())
    }
}

fn parent_or_dot(p: &Path) -> &Path {
    p.parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn backup_path_for(dst: &Path) -> PathBuf {
    let base = dst
        .file_name()
        .map_or_else(|| PLUGIN_NAME.into(), |n| n.to_string_lossy().into_owned());
    parent_or_dot(dst).join(format!(
        ".{base}.agy-backup-{}-{}",
        std::process::id(),
        random_hex_bytes(8)
    ))
}

/// A copy of the repository can hold work that exists nowhere else, so only the user removes it.
fn source_copy_error(verb: &str, target: &Path) -> String {
    // `agy` knows the global plugin only, so its command must not appear for another directory.
    let is_global = to_compare_path(target) == to_compare_path(&config::get_global_plugin_dir());
    let way_out = if is_global {
        format!(
            "If you changed files there, move it away. If not, run 'agy plugin uninstall {PLUGIN_NAME}'."
        )
    } else {
        "Move it away.".to_owned()
    };
    format!(
        "Refusing to {verb} {}: it is a copy of the source repository, not an installed bundle. {way_out} Then run the command again.",
        target.display()
    )
}

fn is_clean_global_git_clone(target: &Path) -> bool {
    to_compare_path(target) == to_compare_path(&config::get_global_plugin_dir())
        && updater::is_clean_plugin_git_clone(target)
}

fn assert_removable_target_with_mode(
    target: &Path,
    allow_clean_global_git_clone: bool,
) -> Result<(), String> {
    let Some(st) = lstat_safe(target) else {
        return Ok(());
    };
    if st.file_type().is_symlink() {
        return Ok(());
    }
    if !st.is_dir() {
        return Err(format!(
            "Refusing to delete {}: target exists and is not an {PLUGIN_NAME} directory or symlink. Move it away, then run the command again.",
            target.display()
        ));
    }
    if fs::read_dir(target)
        .map_err(|e| format!("Failed to read directory {}: {e}", target.display()))?
        .next()
        .is_none()
    {
        return Ok(());
    }
    if path_exists(&target.join("Cargo.toml")) && path_exists(&target.join("src")) {
        if allow_clean_global_git_clone && is_clean_global_git_clone(target) {
            return Ok(());
        }
        return Err(source_copy_error("replace or delete", target));
    }
    let name = config::read_json_safe(&target.join("plugin.json"))
        .and_then(|m| m.get("name")?.as_str().map(str::to_string));
    if name.as_deref() != Some(PLUGIN_NAME) && !recovery::is_damaged_bundle(target) {
        return Err(format!(
            "Refusing to delete non-empty directory {}: missing plugin.json with name \"{PLUGIN_NAME}\". Move the directory away, then run the command again.",
            target.display()
        ));
    }
    Ok(())
}

pub fn assert_removable_target(target: &Path) -> Result<(), String> {
    assert_removable_target_with_mode(target, false)
}

pub(crate) fn remove_target_path(target: &Path, quiet: bool) -> io::Result<()> {
    let Some(st) = lstat_safe(target) else {
        return Ok(());
    };
    if st.file_type().is_symlink() {
        #[cfg(windows)]
        {
            if fs::remove_file(target).is_err() {
                fs::remove_dir(target)?;
            }
            return Ok(());
        }
        #[cfg(not(windows))]
        return fs::remove_file(target);
    }
    if st.is_dir() {
        let base = target
            .file_name()
            .map_or_else(|| "dir".into(), |n| n.to_string_lossy().into_owned());
        let trash = parent_or_dot(target).join(format!(
            ".{base}.agy-trash-{}-{}-{}",
            std::process::id(),
            now_epoch_ms(),
            TRASH_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        #[cfg(not(windows))]
        let rename_res = rename_with_lock_retry(target, &trash);
        #[cfg(windows)]
        let rename_res = match fs::rename(target, &trash) {
            Ok(()) => Ok(()),
            Err(err) if is_locked_err(&err) => {
                // When self-uninstalling from `<target>/bin/agy-fast-mcp.exe` on Windows, park the
                // running executable before waiting through lock retries so uninstall does not
                // waste 1.5s retrying a self-held lock.
                let self_inside = std::env::current_exe().is_ok_and(|exe| {
                    let exe_c = fs::canonicalize(&exe).unwrap_or(exe);
                    let tgt_c = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
                    exe_c.starts_with(&tgt_c)
                });
                if self_inside && let Some(parked) = recovery::park_windows_binary(target) {
                    match rename_with_lock_retry(target, &trash) {
                        Ok(()) => Ok(()),
                        Err(retry_err) => {
                            if let Err(rb_err) =
                                rename_with_lock_retry(&parked, &native_binary_path(target))
                            {
                                Err(io::Error::new(
                                    retry_err.kind(),
                                    format!(
                                        "{retry_err} (rollback of parked binary {} also failed: {rb_err})",
                                        parked.display()
                                    ),
                                ))
                            } else {
                                Err(retry_err)
                            }
                        }
                    }
                } else {
                    rename_with_lock_retry(target, &trash)
                }
            }
            Err(err) => Err(err),
        };
        rename_res?;
        let del_res = recovery::delete_plugin_tree(&trash)
            .or_else(|_| native_update::remove_dir_all_clearing_readonly(&trash));
        if let Err(err) = del_res
            && !quiet
        {
            eprintln!(
                "Warning: removed {}, but failed to clean up {}: {err}",
                target.display(),
                trash.display()
            );
        }
        return Ok(());
    }
    fs::remove_file(target)
}

/// The local rules that the new files of the plugin at `dir` must have again.
///
/// # Errors
///
/// Fails when a local rule cannot be copied, because the replacement would delete it.
fn rules_to_keep(dir: &Path) -> Result<Vec<rules::PreservedLocalRule>, String> {
    rules::snapshot_local_rules_strict(dir, "replace")
}

struct StageReq<'a> {
    source: &'a bundle::PluginSource,
    dst: &'a Path,
    prefs: &'a config::ResolvedInstallPrefs,
    preserved: &'a [rules::PreservedLocalRule],
    allow_clean_global_git_clone: bool,
    in_place_fallback: bool,
    prefer_agy: bool,
    quiet: bool,
}

/// Re-validates the target and refreshes preserved `rules/*.local.md` inside `stage_dir`
/// immediately before a destructive replacement (`agy plugin install` or atomic backup rename).
///
/// When `retain_existing_preserved` is true (fallback after `agy plugin install` touched `dst`),
/// rules missing from post-`agy` `dst` are kept in `stage_dir` instead of being deleted.
fn refresh_target_before_replace(
    req: &StageReq<'_>,
    stage_dir: &Path,
    preserved: &mut Vec<rules::PreservedLocalRule>,
    restored: &mut Vec<String>,
    retain_existing_preserved: bool,
) -> Result<(), String> {
    assert_removable_target_with_mode(req.dst, req.allow_clean_global_git_clone)?;
    let latest = rules_to_keep(req.dst)?;
    let merged = if retain_existing_preserved {
        rules::merge_local_rules(preserved, latest)
    } else {
        latest
    };
    if !rules::same_local_rules(&merged, preserved) {
        *restored = rules::refresh_staged_local_rules(stage_dir, &merged)?;
        *preserved = merged;
    }
    Ok(())
}

fn same_file_bytes(a: &Path, b: &Path) -> bool {
    fs::read(a)
        .ok()
        .zip(fs::read(b).ok())
        .is_some_and(|(x, y)| x == y)
}

fn verify_agy_materialized(stage: &Path, dst: &Path, restored: &[String]) -> bool {
    let stage_bin = native_binary_path(stage);
    let dst_bin = native_binary_path(dst);
    let bin_ok = is_executable_file(&dst_bin)
        && doctor::regular_file_len(&stage_bin)
            .zip(doctor::regular_file_len(&dst_bin))
            .is_some_and(|(sl, dl)| {
                sl == dl
                    && doctor::compute_regular_file_sha256_hex(&stage_bin)
                        .zip(doctor::compute_regular_file_sha256_hex(&dst_bin))
                        .is_some_and(|(a, b)| a == b)
            });
    bin_ok
        && lstat_safe(&dst.join(".git")).is_none()
        && !(path_exists(&dst.join("Cargo.toml")) && path_exists(&dst.join("src")))
        && [
            "plugin.json",
            "mcp_config.json",
            "hooks.json",
            "rules/AGENTS.md",
            "README.md",
        ]
        .iter()
        .all(|r| same_file_bytes(&stage.join(r), &dst.join(r)))
        && restored
            .iter()
            .all(|n| same_file_bytes(&stage.join("rules").join(n), &dst.join("rules").join(n)))
}

fn stage_and_swap(req: &StageReq<'_>) -> Result<(Vec<String>, bool, bool, Option<String>), String> {
    let parent = parent_or_dot(req.dst);
    fs::create_dir_all(parent)
        .map_err(|e| format!("Failed to create parent dir {}: {e}", parent.display()))?;
    let dst_stat = lstat_safe(req.dst);
    let base = req.dst.file_name().unwrap_or_else(|| PLUGIN_NAME.as_ref());
    let stage = tempfile::Builder::new()
        .prefix(&format!(".{}.agy-stage-", base.to_string_lossy()))
        .tempdir_in(parent)
        .map_err(|e| {
            format!(
                "Failed to create staging directory in {}: {e}. Make that directory writable and free some disk space, then run the command again.",
                parent.display()
            )
        })?;

    bundle::materialize_runtime_files(req.source, stage.path())?;
    bundle::apply_native_install_paths(stage.path(), req.dst, None)?;
    let _ = mcp_config::apply_tool_loading_to_copied_plugin_dir(
        stage.path(),
        &req.prefs.tool_loading,
        &req.prefs.tool_profile,
        None,
    )?;
    let def_rules = req.source.as_dir().map(|d| d.join("rules/AGENTS.md"));
    let _ = rules::apply_rules_profile_to_copied_plugin_dir(
        stage.path(),
        &req.prefs.rules_profile,
        def_rules.as_deref(),
    )?;
    let mut preserved = req.preserved.to_vec();
    let (mut restored, _) = rules::restore_local_rule_files(stage.path(), &preserved)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = dst_stat
            .as_ref()
            .filter(|st| st.is_dir() && !st.file_type().is_symlink())
            .map_or(0o755, |st| (st.permissions().mode() & 0o777) | 0o700);
        let _ = fs::set_permissions(stage.path(), fs::Permissions::from_mode(mode));
    }

    let mut agy_fallback = None;
    if req.prefer_agy {
        refresh_target_before_replace(req, stage.path(), &mut preserved, &mut restored, false)?;
        match agy_cli::install_plugin_via_agy(stage.path()) {
            Ok(())
                if verify_agy_materialized(stage.path(), req.dst, &restored)
                    && agy_cli::query_agy_plugin_status(PLUGIN_NAME)
                        .is_ok_and(|entry| entry.is_some()) =>
            {
                return Ok((restored, false, true, None));
            }
            Ok(()) => {
                agy_fallback = Some("post-install verification failed".to_string());
            }
            Err(e) => agy_fallback = Some(e),
        }
    }

    refresh_target_before_replace(
        req,
        stage.path(),
        &mut preserved,
        &mut restored,
        agy_fallback.is_some(),
    )?;
    let backup = backup_path_for(req.dst);
    let has_existing = lstat_safe(req.dst).is_some();
    if has_existing && let Err(err) = rename_with_lock_retry(req.dst, &backup) {
        if req.in_place_fallback
            && lstat_safe(&req.dst.join(".git")).is_none()
            && dst_stat
                .as_ref()
                .is_some_and(|st| st.is_dir() && !st.file_type().is_symlink())
            && is_locked_err(&err)
        {
            let res = bundle::collect_staged_sync_rel_paths(stage.path()).and_then(|rels| {
                let refs: Vec<&str> = rels.iter().map(String::as_str).collect();
                bundle::sync_staged_dir_in_place_atomically(
                    stage.path(),
                    req.dst,
                    Some(&native_binary_path(stage.path())),
                    &refs,
                )
            });
            if let Err(e) = res {
                let msg = e.to_string();
                if msg.contains("rollback incomplete") {
                    let _ = stage.keep();
                }
                return Err(map_fs_err("sync files to", req.dst, &e));
            }
            return Ok((restored, true, false, agy_fallback));
        }
        return Err(map_fs_err("back up existing", req.dst, &err));
    }
    if let Err(err) = rename_with_lock_retry(stage.path(), req.dst) {
        if has_existing && let Err(rb) = rename_with_lock_retry(&backup, req.dst) {
            return Err(format!(
                "Failed to install staged directory into {}: {err}; failed to restore backup from {}: {rb}",
                req.dst.display(),
                backup.display()
            ));
        }
        return Err(format!(
            "Failed to install staged directory into {}: {err}",
            req.dst.display()
        ));
    }
    let _ = stage.keep();
    if has_existing
        && let Err(e) = remove_target_path(&backup, req.quiet)
        && !req.quiet
    {
        eprintln!(
            "Warning: installed {}, but failed to remove backup {}: {e}",
            req.dst.display(),
            backup.display()
        );
    }
    Ok((restored, false, false, agy_fallback))
}

/// Makes the plugin of an isolated profile equal to the one at `primary`.
///
/// `held` is the lock of `primary`. An install with the profile as its `--target` does not take
/// that one, so this function also takes the lock of the profile.
pub(super) fn sync_isolated(
    held: Option<&recovery::PluginLock>,
    source: &bundle::PluginSource,
    primary: &Path,
    prefs: &config::ResolvedInstallPrefs,
    quiet: bool,
    iso: &agy_cli::IsolatedProfile,
) -> Result<(), String> {
    let dir = &iso.plugin_dir;
    if to_compare_path(dir) == to_compare_path(primary) {
        return Ok(());
    }
    recovery::with_plugin_lock(held, dir, quiet, |lock| {
        if let Some(lock) = lock {
            recovery::clean_up_interrupted_install(lock, dir, quiet)?;
        }
        replace_isolated(source, primary, prefs, quiet, dir)
    })
}

fn replace_isolated(
    source: &bundle::PluginSource,
    primary: &Path,
    prefs: &config::ResolvedInstallPrefs,
    quiet: bool,
    dir: &Path,
) -> Result<(), String> {
    if let Some(p) = dir.parent() {
        fs::create_dir_all(p).map_err(|e| format!("Failed to create dir {}: {e}", p.display()))?;
    }
    assert_removable_target(dir)?;
    let preserved = rules_to_keep(dir)?;

    if !cfg!(windows) && preserved.is_empty() && path_exists(primary) {
        let (backup, had) = (backup_path_for(dir), lstat_safe(dir).is_some());
        if had && let Err(e) = fs::rename(dir, &backup) {
            return Err(map_fs_err("replace", dir, &e));
        }
        if create_dir_link(primary, dir).is_ok() {
            if had {
                let _ = remove_target_path(&backup, quiet);
            }
            return Ok(());
        }
        if had {
            let _ = fs::rename(&backup, dir);
        }
    }
    let _ = stage_and_swap(&StageReq {
        source,
        dst: dir,
        prefs,
        preserved: &preserved,
        allow_clean_global_git_clone: false,
        in_place_fallback: false,
        prefer_agy: false,
        quiet,
    })?;
    Ok(())
}

pub(crate) fn post_action_doctor_options(
    dst: &Path,
    opts: &InstallerOptions,
    check_isolated: bool,
    check_bin_shims: bool,
) -> doctor::DoctorOptions {
    let ws = opts
        .is_project
        .then(|| doctor::project_workspace_from_target(dst))
        .flatten();
    let bin = native_binary_path(dst);
    doctor::DoctorOptions {
        check_isolated,
        workspace_dir: ws
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| dst.to_path_buf())),
        project_dir: ws,
        is_custom_target: opts.is_custom_target,
        trusted_target_sha256: doctor::compute_regular_file_sha256_hex(&bin),
        trusted_target_bin: Some(bin),
        bin_shim_dir: opts.bin_shim_dir.clone(),
        check_bin_shims,
        skip_bin_shims: opts.is_project && opts.bin_shim_dir.is_empty(),
        ..doctor::DoctorOptions::default()
    }
}

/// The command that adds the missing PATH commands. It names the installed program, because
/// `agy-fast` itself is one of them.
fn shim_repair_command(dst: &Path, opts: &InstallerOptions, scope: &str) -> String {
    let call = if cfg!(windows) { "& " } else { "" };
    let program = doctor::quoted_path(&native_binary_path(dst));
    format!("{call}{program} install{scope}{}", shim_flag(opts))
}

/// The option that selects the same PATH commands again, with a leading space.
pub(super) fn shim_flag(opts: &InstallerOptions) -> String {
    if opts.bin_shim_dir.is_empty() {
        return " --bin-shim".to_owned();
    }
    let dir = shims::resolve_bin_shim_dir(&opts.bin_shim_dir);
    format!(" --bin-shim-dir {}", doctor::quoted_path(&dir))
}

fn guard_not_ancestor(target: &Path, repo: &Path, verb: &str) -> Result<bool, String> {
    if lstat_safe(target).is_none_or(|st| st.file_type().is_symlink()) {
        return Ok(false);
    }
    let (rc, dc) = (
        to_compare_path(repo),
        to_compare_path(&fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf())),
    );
    if is_strict_ancestor_path(&dc, &rc) {
        return Err(format!(
            "Refusing to {verb} {}: target is an ancestor directory of {}.",
            target.display(),
            repo.display()
        ));
    }
    Ok(dc == rc)
}

pub fn run_install(opts: &InstallerOptions) -> Result<(), String> {
    let source = bundle::resolve_plugin_source();
    let dst = resolve_path(&opts.target_dir.to_string_lossy(), None);
    let is_global = !opts.is_project && !opts.is_custom_target;
    let mut same_dir = false;
    let repo = resolve_source_repo_root();
    let repo_real = fs::canonicalize(&repo).unwrap_or(repo);
    if (path_exists(&repo_real.join("src")) || path_exists(&repo_real.join("Cargo.toml")))
        && guard_not_ancestor(&dst, &repo_real, "install into")?
        && !matches!(source, bundle::PluginSource::Directory(_))
        && !(is_global && is_clean_global_git_clone(&dst))
    {
        return Err(source_copy_error("overwrite", &dst));
    }
    if let bundle::PluginSource::Directory(ref src) = source {
        same_dir = guard_not_ancestor(&dst, src, "install into")?;
        assert_source_files_present(src)?;
    }

    let prefs =
        config::resolve_install_prefs(&opts.tool_loading, &opts.tool_profile, &opts.rules_profile);
    if opts.dry_run {
        if !opts.quiet {
            println!(
                "[dry-run] Would install agy-fast (copy) from {} to {}\n[dry-run] toolLoading={}, toolProfile={}, rulesProfile={}",
                source.display_label(),
                dst.display(),
                prefs.tool_loading,
                prefs.tool_profile,
                prefs.rules_profile
            );
            if opts.bin_shim || !opts.bin_shim_dir.is_empty() {
                println!(
                    "[dry-run] Would sync PATH bin shims in {}",
                    shims::resolve_bin_shim_dir(&opts.bin_shim_dir).display()
                );
            }
        }
        return Ok(());
    }

    let agy_probe = agy_cli::probe_agy_cli();
    let lock = recovery::lock_plugin(&dst, opts.quiet)?;
    #[cfg(windows)]
    recovery::delete_parked_programs();
    if same_dir {
        if !opts.quiet {
            println!(
                "Repository is already at target plugin directory: {}",
                dst.display()
            );
        }
    } else {
        if let Some(lock) = &lock {
            recovery::clean_up_interrupted_install(lock, &dst, opts.quiet)?;
        }
        assert_removable_target_with_mode(&dst, is_global)?;
        let preserved = rules_to_keep(&dst)?;
        let (restored, in_place, via_agy, agy_fallback) = stage_and_swap(&StageReq {
            source: &source,
            dst: &dst,
            prefs: &prefs,
            preserved: &preserved,
            allow_clean_global_git_clone: is_global,
            in_place_fallback: true,
            prefer_agy: is_global && !opts.skip_enable && agy_probe.available,
            quiet: opts.quiet,
        })?;
        if !opts.quiet {
            let via = if via_agy {
                " (via agy plugin install)"
            } else if agy_fallback.is_some() {
                " (filesystem fallback)"
            } else {
                ""
            };
            println!("Installed agy-fast to {}{via}", dst.display());
            if let Some(reason) = agy_fallback {
                eprintln!(
                    "Warning: native 'agy plugin install' registration did not complete ({reason}); installed via filesystem fallback. Run 'agy plugin list' to verify registration."
                );
            }
            if in_place {
                println!(
                    "Note: {} was locked; updated files atomically in-place. Reload your host window.",
                    dst.display()
                );
            }
            let active = tool_profile_tools_or_default(&prefs.tool_profile);
            if prefs.tool_loading == "lazy" {
                println!(
                    "Applied MCP tool loading mode: lazy ({} tools via call_mcp_tool).",
                    active.len()
                );
            }
            if prefs.tool_profile != "full" {
                println!(
                    "Applied MCP tool profile: {} ({}).",
                    prefs.tool_profile,
                    active.join(", ")
                );
            }
            if prefs.rules_profile != "default" {
                println!(
                    "Applied rules profile: {} (rules/AGENTS.md).",
                    prefs.rules_profile
                );
            }
            if !restored.is_empty() {
                let list: Vec<String> = restored.iter().map(|n| format!("rules/{n}")).collect();
                println!("Preserved local rule file(s): {}", list.join(", "));
            }
        }
    }

    let want_shims = opts.bin_shim || !opts.bin_shim_dir.is_empty();
    // The plugin works without its PATH commands, so a conflict there must not leave the install
    // half done. It is reported at the end.
    let shim_error = if want_shims {
        let dir = shims::resolve_bin_shim_dir(&opts.bin_shim_dir);
        shims::sync_bin_shims(&dst, &dir, opts.quiet).err()
    } else {
        None
    };
    let sync_iso = is_global && !opts.skip_acp;
    let iso_targets = if sync_iso {
        agy_cli::discover_isolated_plugin_dirs(&dst)
    } else {
        Vec::new()
    };
    for iso in &iso_targets {
        sync_isolated(lock.as_ref(), &source, &dst, &prefs, opts.quiet, iso)?;
    }
    if is_global && !opts.skip_enable && agy_probe.available {
        let enabled = agy_cli::enable_plugin_via_agy(PLUGIN_NAME);
        if !opts.quiet {
            if enabled {
                println!("Enabled plugin '{PLUGIN_NAME}' via agy CLI.");
            } else {
                println!(
                    "Note: could not auto-enable via 'agy plugin enable {PLUGIN_NAME}'. Enable in Plugins > Installed > agy-fast or '/plugin'."
                );
            }
        }
    }
    let config_result =
        config::persist_config_patch_from_opts(opts, true).and_then(|outcome| outcome.cleanup);

    let doc = post_action_doctor_options(&dst, opts, sync_iso, want_shims);
    let health = doctor::run_doctor_with_agy_probe(&dst, opts.quiet, &doc, Some(agy_probe));
    // The check reads the installed files, so a parallel install must not replace them before.
    drop(lock);
    let checks = health.and_then(|outcome| {
        if !outcome.ok {
            return Err(format!(
                "Post-install health check failed: {}",
                outcome.failure_cause()
            ));
        }
        if let Some(error) = shim_error {
            return Err(format!(
                "The plugin is installed and works, but its PATH commands are not: {error} Move that file away and run '{}', or choose another directory with --bin-shim-dir <dir>.",
                shim_repair_command(&dst, opts, &outcome.scope)
            ));
        }
        Ok(outcome)
    });
    let outcome = config::finish_action(checks, config_result)?;
    if !opts.quiet {
        println!(
            "\nInstallation complete. Next steps:\n  - Antigravity CLI (agy)    : Start a new `agy` session (check `/plugin` and `/mcp`).\n  - Antigravity Desktop / IDE: Open Plugins > Installed > agy-fast (MCP tab shows 'agy-fast_fast'; use Software Engineering layout in App Settings)."
        );
        if !iso_targets.is_empty() {
            println!(
                "  - T3 Code / ACP ({})        : Start a new thread (or reload provider) to activate agy-fast.",
                iso_targets.len()
            );
        }
        match outcome
            .report
            .get("updater")
            .and_then(|u| u.get("mode"))
            .and_then(Value::as_str)
        {
            Some("auto") => println!(
                "  - Updates (auto)           : Background auto-updates are enabled (opt out with `agy-fast config --auto-update notify` or `off`)."
            ),
            Some("notify") => println!(
                "  - Updates (manual/notify)  : Run `agy-fast update`, or `agy-fast config --auto-update auto`."
            ),
            _ => {}
        }
    }
    Ok(())
}

pub fn run_uninstall(opts: &InstallerOptions) -> Result<(), String> {
    #[cfg(windows)]
    if !opts.dry_run {
        recovery::delete_parked_programs();
    }
    let dst = resolve_path(&opts.target_dir.to_string_lossy(), None);
    let dst_stat = lstat_safe(&dst);
    let is_global = !opts.is_project && !opts.is_custom_target;
    let find_profiles = || -> Vec<agy_cli::IsolatedProfile> {
        if !is_global || opts.skip_acp {
            return Vec::new();
        }
        agy_cli::discover_isolated_plugin_dirs(&dst)
            .into_iter()
            .filter(|i| lstat_safe(&i.plugin_dir).is_some())
            .collect()
    };
    let existing_iso = find_profiles();
    let check_shims = opts.bin_shim || !opts.bin_shim_dir.is_empty() || is_global;
    let has_owned = check_shims && shims::has_owned_bin_shims(&dst, &opts.bin_shim_dir);
    let agy_avail = is_global && !opts.skip_enable && agy_cli::probe_agy_cli().available;
    let agy_query = agy_avail.then(|| agy_cli::query_agy_plugin_status(PLUGIN_NAME));
    let (agy_entry, agy_query_err) = match agy_query {
        Some(Ok(entry)) => (entry, None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };
    let agy_registered = agy_entry.is_some();
    let agy_entry_path = agy_entry
        .as_ref()
        .and_then(|e| e.path.as_deref())
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| resolve_path(p, None));
    if dst_stat.is_none()
        && existing_iso.is_empty()
        && !has_owned
        && !agy_registered
        && agy_query_err.is_none()
    {
        if !opts.quiet {
            println!("Nothing to remove ({} does not exist).", dst.display());
        }
        // Workspace rules outlive a plugin directory that was deleted by hand.
        if !opts.dry_run {
            clean_swarm_rules(opts)?;
        }
        return Ok(());
    }
    let src_real =
        fs::canonicalize(resolve_source_repo_root()).unwrap_or_else(|_| resolve_source_repo_root());
    let has_src = path_exists(&src_real.join("src"));
    let guard = |target: &Path| -> Result<(), String> {
        if guard_not_ancestor(target, &src_real, "delete")? && has_src {
            return Err(source_copy_error("delete", target));
        }
        assert_removable_target(target)
    };
    if dst_stat.is_some() {
        guard(&dst)?;
    }
    if let Some(ref reg_path) = agy_entry_path
        && lstat_safe(reg_path).is_some()
    {
        guard(reg_path)?;
    }
    for iso in &existing_iso {
        guard(&iso.plugin_dir)?;
    }

    if opts.dry_run {
        if !opts.quiet {
            for iso in &existing_iso {
                println!(
                    "[dry-run] Would remove agy-fast from {} ({})",
                    iso.plugin_dir.display(),
                    iso.label
                );
            }
            if dst_stat.is_some() {
                println!("[dry-run] Would remove agy-fast from {}", dst.display());
            } else if agy_registered {
                println!("[dry-run] Would unregister {PLUGIN_NAME} via agy plugin uninstall");
            } else if agy_query_err.is_some() {
                println!(
                    "[dry-run] Could not verify agy plugin registry; would attempt 'agy plugin uninstall {PLUGIN_NAME}'."
                );
            }
            if has_owned {
                println!(
                    "[dry-run] Would remove managed PATH bin shims from {}",
                    shims::resolve_bin_shim_dir(&opts.bin_shim_dir).display()
                );
            }
        }
        return Ok(());
    }
    let lock = recovery::lock_plugin(&dst, opts.quiet)?;
    // An install that this process waited for can have added a profile or the plugin itself.
    let (existing_iso, dst_stat) = (find_profiles(), lstat_safe(&dst));
    if dst_stat.is_some() {
        guard(&dst)?;
    }
    if check_shims {
        let _ = shims::remove_bin_shims(&dst, &opts.bin_shim_dir, opts.quiet)?;
    }
    for iso in &existing_iso {
        recovery::with_plugin_lock(lock.as_ref(), &iso.plugin_dir, opts.quiet, |lock| {
            guard(&iso.plugin_dir)?;
            remove_target_path(&iso.plugin_dir, opts.quiet)
                .map_err(|e| map_fs_err("remove", &iso.plugin_dir, &e))?;
            if let Some(lock) = lock {
                recovery::remove_leftovers(lock, &iso.plugin_dir);
            }
            Ok(())
        })?;
        if !opts.quiet {
            println!(
                "Removed agy-fast from {} ({})",
                iso.plugin_dir.display(),
                iso.label
            );
        }
    }
    if dst_stat.is_some() || agy_registered || agy_query_err.is_some() {
        let mut via_agy = false;
        if agy_avail {
            if agy_cli::uninstall_plugin_via_agy(PLUGIN_NAME)
                && lstat_safe(&dst).is_none()
                && agy_entry_path
                    .as_ref()
                    .is_none_or(|p| lstat_safe(p).is_none())
            {
                via_agy = true;
            } else {
                let _ = agy_cli::disable_plugin_via_agy(PLUGIN_NAME);
                if dst_stat.is_none()
                    && let Some(ref err) = agy_query_err
                {
                    return Err(format!(
                        "{} does not exist, but 'agy plugin list' failed ({err}) and 'agy plugin uninstall {PLUGIN_NAME}' could not confirm registry removal; rerun 'agy-fast uninstall' after agy recovers.",
                        dst.display()
                    ));
                }
                if agy_registered && !opts.quiet {
                    eprintln!(
                        "Warning: 'agy plugin uninstall {PLUGIN_NAME}' did not confirm registry removal; rerun 'agy-fast uninstall' after agy recovers."
                    );
                }
            }
        }
        if !via_agy && dst_stat.is_some() {
            remove_target_path(&dst, opts.quiet).map_err(|e| map_fs_err("remove", &dst, &e))?;
        }
        if !opts.quiet {
            if dst_stat.is_some() {
                let via = if via_agy {
                    " (via agy plugin uninstall)"
                } else {
                    ""
                };
                println!("Removed agy-fast from {}{via}", dst.display());
            } else if via_agy {
                println!("Removed agy-fast registration (via agy plugin uninstall).");
            }
        }
    }
    if let Some(lock) = &lock {
        recovery::remove_leftovers(lock, &dst);
    }
    drop(lock);
    clean_swarm_rules(opts)
}

fn clean_swarm_rules(opts: &InstallerOptions) -> Result<(), String> {
    let (c, result) = rules::cleanup_status(
        !opts.skip_acp && !opts.is_project && !opts.is_custom_target,
        // The command line can name another target, so do not spell out a command here.
        // An uninstall removes the `agy-fast` command before this cleanup runs.
        "repeat the command that you ran, with the same options. If 'agy-fast' is no longer on your PATH, run the 'agy-fast-mcp' binary of a release with the same arguments",
    );
    let tot = c.cleaned_files + c.deleted_files;
    if !opts.quiet && (tot > 0 || c.cleaned_excludes > 0) {
        println!(
            "Cleaned Swarm CLI rules from {tot} workspace GEMINI.md file(s) ({} deleted, {} stripped, {} git exclude(s) removed).",
            c.deleted_files, c.cleaned_files, c.cleaned_excludes
        );
    }
    result
}
