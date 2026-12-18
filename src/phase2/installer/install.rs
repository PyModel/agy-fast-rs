//! `install`, `update`, and `uninstall` subcommands with atomic file syncing,
//! `rules/*.local.md` preservation, `--dry-run`, isolated profile sync, and
//! direct delegation to `super::super::updater`.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value, json};

use super::super::updater::{
    self, InstallKind, UpdateChannel, UpdateRunOptions, UpdateRunResult, UpdateRunStatus,
};
use super::{
    DEFAULT_REPO_URL, InstallerOptions, MAX_LOCAL_RULE_BYTES, NATIVE_BIN_NAME, OPTIONAL_DOC_FILES,
    PLUGIN_NAME, RUNTIME_FILES, config, doctor, has_command, is_strict_ancestor_path, lstat_safe,
    mcp_config, native_binary_path, now_epoch_ms, path_exists, resolve_source_repo_root, rules,
    to_compare_path, tool_profile_tools_or_default,
};
use crate::utils::fs_utils::{
    is_native_rust_plugin_install, random_hex_bytes, read_regular_file_nofollow_bounded,
    resolve_path,
};

static TRASH_SEQ: AtomicU64 = AtomicU64::new(0);

fn create_dir_link(src: &Path, dst: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst).map_err(|e| {
            format!(
                "Failed to create symlink {} -> {}: {e}",
                dst.display(),
                src.display()
            )
        })
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(src, dst).map_err(|e| {
            format!(
                "Failed to create directory symlink {} -> {}: {e}",
                dst.display(),
                src.display()
            )
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (src, dst);
        Err(String::from("Symlinks are not supported on this platform"))
    }
}

fn is_locked_error(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::PermissionDenied)
        || err
            .raw_os_error()
            .is_some_and(|code| code == 16 || code == 1 || code == 5 || code == 32)
}

fn format_locked_target_error(target_path: &Path, err: &io::Error) -> String {
    format!(
        "Cannot replace {} ({err}): target is in use by a running MCP host process. Close the running host/MCP process and retry.",
        target_path.display()
    )
}

pub fn assert_removable_target(target_path: &Path) -> Result<(), String> {
    let Some(st) = lstat_safe(target_path) else {
        return Ok(());
    };
    if st.file_type().is_symlink() {
        return Ok(());
    }
    if !st.is_dir() {
        return Err(format!(
            "Refusing to delete {}: target exists and is not an {PLUGIN_NAME} directory or symlink.",
            target_path.display()
        ));
    }
    let mut entries = fs::read_dir(target_path)
        .map_err(|e| format!("Failed to read directory {}: {e}", target_path.display()))?;
    if entries.next().is_none() {
        return Ok(());
    }
    let manifest_name = config::read_json_safe(&target_path.join("plugin.json"))
        .and_then(|m| m.get("name").and_then(Value::as_str).map(str::to_string));
    if manifest_name.as_deref() != Some(PLUGIN_NAME) {
        return Err(format!(
            "Refusing to delete non-empty directory {}: missing plugin.json with name \"{PLUGIN_NAME}\".",
            target_path.display()
        ));
    }
    Ok(())
}

/// Remove a target file, symlink, or directory. Directories are evacuated first via an
/// atomic same-parent rename so a lock error fails before deleting any file.
pub(crate) fn remove_target_path(target_path: &Path, quiet: bool) -> io::Result<()> {
    let Some(st) = lstat_safe(target_path) else {
        return Ok(());
    };
    if st.file_type().is_symlink() {
        #[cfg(windows)]
        {
            if fs::remove_file(target_path).is_err() {
                fs::remove_dir(target_path)?;
            }
            return Ok(());
        }
        #[cfg(not(windows))]
        {
            return fs::remove_file(target_path);
        }
    }
    if st.is_dir() {
        let parent = target_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let base = target_path
            .file_name()
            .map_or_else(|| String::from("dir"), |n| n.to_string_lossy().into_owned());
        let seq = TRASH_SEQ.fetch_add(1, Ordering::Relaxed);
        let trash_path = parent.join(format!(
            ".{base}.agy-trash-{}-{}-{seq}",
            std::process::id(),
            now_epoch_ms()
        ));
        fs::rename(target_path, &trash_path)?;
        if let Err(rm_err) = fs::remove_dir_all(&trash_path)
            && !quiet
        {
            eprintln!(
                "Warning: removed {}, but failed to clean up temporary staging directory {}: {rm_err}",
                target_path.display(),
                trash_path.display()
            );
        }
        return Ok(());
    }
    fs::remove_file(target_path)
}

pub fn assert_source_files_present(src_root: &Path) -> Result<(), String> {
    for rel in RUNTIME_FILES {
        if !path_exists(&src_root.join(rel)) {
            return Err(format!(
                "Missing required file: {rel}. Ensure the pure-Rust repository files are intact before installing from source."
            ));
        }
    }
    Ok(())
}

fn resolve_native_binary_source(src_root: &Path) -> Result<PathBuf, String> {
    if let Ok(exe) = std::env::current_exe()
        && let Ok(real_exe) = fs::canonicalize(&exe)
        && real_exe.is_file()
    {
        return Ok(real_exe);
    }
    let release_bin = src_root
        .join("target")
        .join("release")
        .join(NATIVE_BIN_NAME);
    if release_bin.is_file() {
        return Ok(release_bin);
    }
    let bundled_bin = native_binary_path(src_root);
    if bundled_bin.is_file() {
        return Ok(bundled_bin);
    }
    Err(format!(
        "Cannot locate native {NATIVE_BIN_NAME} binary (checked current executable and {}).",
        release_bin.display()
    ))
}

fn install_native_binary_atomically(src_root: &Path, dst_root: &Path) -> io::Result<()> {
    let src_bin = resolve_native_binary_source(src_root)
        .map_err(|msg| io::Error::new(io::ErrorKind::NotFound, msg))?;
    let bin_dir = dst_root.join("bin");
    fs::create_dir_all(&bin_dir)?;
    let dst_bin = bin_dir.join(NATIVE_BIN_NAME);
    if to_compare_path(&src_bin) != to_compare_path(&dst_bin) {
        let mut tmp = tempfile::Builder::new()
            .prefix(".agy-fast-bin-")
            .tempfile_in(&bin_dir)?;
        let mut src_file = fs::File::open(&src_bin)?;
        io::copy(&mut src_file, tmp.as_file_mut())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o755))?;
        }
        tmp.as_file().sync_all()?;
        if let Err(persist_err) = tmp.persist(&dst_bin) {
            if cfg!(windows) {
                fs::copy(persist_err.file.path(), &dst_bin)?;
            } else {
                return Err(persist_err.error);
            }
        }
    }
    #[cfg(unix)]
    {
        let alias_path = bin_dir.join(PLUGIN_NAME);
        let tmp_alias = bin_dir.join(format!(".agy-fast-alias-{}", random_hex_bytes(8)));
        let _ = fs::remove_file(&tmp_alias);
        std::os::unix::fs::symlink(NATIVE_BIN_NAME, &tmp_alias)?;
        if let Err(e) = fs::rename(&tmp_alias, &alias_path) {
            let _ = fs::remove_file(&tmp_alias);
            return Err(e);
        }
    }
    Ok(())
}

pub fn copy_runtime_files(src_root: &Path, dst_root: &Path) -> Result<(), String> {
    assert_source_files_present(src_root)?;
    fs::create_dir_all(dst_root)
        .map_err(|e| format!("Failed to create target dir {}: {e}", dst_root.display()))?;
    let mut to_copy: Vec<&str> = RUNTIME_FILES.to_vec();
    for opt in OPTIONAL_DOC_FILES {
        if path_exists(&src_root.join(opt)) {
            to_copy.push(opt);
        }
    }
    for rel in to_copy {
        let src = src_root.join(rel);
        let dst = dst_root.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create dir {}: {e}", parent.display()))?;
        }
        fs::copy(&src, &dst)
            .map_err(|e| format!("Failed to copy {} to {}: {e}", src.display(), dst.display()))?;
    }
    install_native_binary_atomically(src_root, dst_root).map_err(|e| {
        format!(
            "Failed to install native binary into {}: {e}",
            dst_root.display()
        )
    })?;
    Ok(())
}

/// Atomically sync runtime files in-place, writing `plugin.json` LAST so a partial failure
/// never advances the installed version marker prematurely.
pub fn sync_runtime_files_atomically(src_root: &Path, dst_root: &Path) -> io::Result<()> {
    if let Err(msg) = assert_source_files_present(src_root) {
        return Err(io::Error::new(io::ErrorKind::NotFound, msg));
    }
    fs::create_dir_all(dst_root)?;
    let mut to_copy: Vec<&str> = RUNTIME_FILES
        .iter()
        .copied()
        .filter(|rel| *rel != "plugin.json")
        .collect();
    for opt in OPTIONAL_DOC_FILES {
        if path_exists(&src_root.join(opt)) {
            to_copy.push(opt);
        }
    }
    to_copy.push("plugin.json");

    let pid = std::process::id();
    for (seq, rel) in to_copy.into_iter().enumerate() {
        if rel == "plugin.json" {
            install_native_binary_atomically(src_root, dst_root)?;
        }
        let src = src_root.join(rel);
        let dst = dst_root.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = std::path::PathBuf::from(format!("{}.agy-tmp.{pid}.{seq}", dst.display()));
        if let Err(e) = fs::copy(&src, &tmp) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if fs::rename(&tmp, &dst).is_err() {
            let copy_res = fs::copy(&tmp, &dst);
            let _ = fs::remove_file(&tmp);
            copy_res?;
        }
    }
    Ok(())
}

struct IsolatedSyncSpec<'a> {
    resolved_src: &'a Path,
    primary_global_dir: &'a Path,
    use_link: bool,
    tool_loading: &'a str,
    tool_profile: &'a str,
    rules_profile: &'a str,
    effective_cmd: Option<&'a str>,
    quiet: bool,
}

struct StageCopyRequest<'a> {
    resolved_src: &'a Path,
    resolved_dst: &'a Path,
    tool_loading: &'a str,
    tool_profile: &'a str,
    rules_profile: &'a str,
    effective_cmd: Option<&'a str>,
    preserved_local: &'a [rules::PreservedLocalRule],
    allow_in_place_fallback: bool,
    quiet: bool,
}

fn apply_copied_plugin_settings(
    plugin_dir: &Path,
    resolved_src: &Path,
    tool_loading: &str,
    tool_profile: &str,
    rules_profile: &str,
    effective_cmd: Option<&str>,
) -> Result<(), String> {
    let _ = mcp_config::apply_tool_loading_to_copied_plugin_dir(
        plugin_dir,
        tool_loading,
        tool_profile,
        effective_cmd,
    )?;
    if !is_native_rust_plugin_install(plugin_dir)
        && let Some(cmd) = effective_cmd
    {
        let _ = mcp_config::apply_command_to_copied_hooks(plugin_dir, cmd)?;
    }
    let default_rules_src = resolved_src.join("rules").join("AGENTS.md");
    let _ = rules::apply_rules_profile_to_copied_plugin_dir(
        plugin_dir,
        rules_profile,
        Some(&default_rules_src),
    )?;
    Ok(())
}

/// Stage a full copy install in a sibling temp directory, then swap atomically with rollback.
fn stage_and_swap_copy(req: &StageCopyRequest<'_>) -> Result<(Vec<String>, bool), String> {
    let parent = req
        .resolved_dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("Failed to create parent dir {}: {e}", parent.display()))?;

    let dst_stat = lstat_safe(req.resolved_dst);
    let stage_dir = tempfile::Builder::new()
        .prefix(".agy-fast-stage-")
        .tempdir_in(parent)
        .map_err(|e| {
            format!(
                "Failed to create staging directory in {}: {e}",
                parent.display()
            )
        })?;

    copy_runtime_files(req.resolved_src, stage_dir.path())?;
    apply_copied_plugin_settings(
        stage_dir.path(),
        req.resolved_src,
        req.tool_loading,
        req.tool_profile,
        req.rules_profile,
        req.effective_cmd,
    )?;
    let (restored, _) = rules::restore_local_rule_files(stage_dir.path(), req.preserved_local)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = dst_stat
            .as_ref()
            .filter(|st| st.is_dir() && !st.file_type().is_symlink())
            .map_or(0o755, |st| (st.permissions().mode() & 0o777) | 0o700);
        let _ = fs::set_permissions(stage_dir.path(), fs::Permissions::from_mode(dir_mode));
    }

    let base = req.resolved_dst.file_name().map_or_else(
        || String::from(PLUGIN_NAME),
        |n| n.to_string_lossy().into_owned(),
    );
    let backup_path = parent.join(format!(
        ".{base}.agy-backup-{}-{}",
        std::process::id(),
        random_hex_bytes(8)
    ));
    let has_existing = lstat_safe(req.resolved_dst).is_some();

    if has_existing && let Err(rename_err) = fs::rename(req.resolved_dst, &backup_path) {
        if req.allow_in_place_fallback
            && dst_stat
                .as_ref()
                .is_some_and(|st| st.is_dir() && !st.file_type().is_symlink())
            && is_locked_error(&rename_err)
        {
            if let Err(sync_err) = sync_runtime_files_atomically(req.resolved_src, req.resolved_dst)
            {
                if is_locked_error(&sync_err) {
                    return Err(format_locked_target_error(req.resolved_dst, &sync_err));
                }
                return Err(format!(
                    "Failed to sync files to {}: {sync_err}",
                    req.resolved_dst.display()
                ));
            }
            apply_copied_plugin_settings(
                req.resolved_dst,
                req.resolved_src,
                req.tool_loading,
                req.tool_profile,
                req.rules_profile,
                req.effective_cmd,
            )?;
            let (in_place_restored, _) =
                rules::restore_local_rule_files(req.resolved_dst, req.preserved_local)?;
            return Ok((in_place_restored, true));
        }
        if is_locked_error(&rename_err) {
            return Err(format_locked_target_error(req.resolved_dst, &rename_err));
        }
        return Err(format!(
            "Failed to back up existing {} before swap: {rename_err}",
            req.resolved_dst.display()
        ));
    }

    if let Err(swap_err) = fs::rename(stage_dir.path(), req.resolved_dst) {
        if has_existing && let Err(restore_err) = fs::rename(&backup_path, req.resolved_dst) {
            return Err(format!(
                "Failed to install staged directory into {}: {swap_err}; failed to restore backup from {}: {restore_err}",
                req.resolved_dst.display(),
                backup_path.display()
            ));
        }
        return Err(format!(
            "Failed to install staged directory into {}: {swap_err}",
            req.resolved_dst.display()
        ));
    }

    let _ = stage_dir.keep();
    if has_existing
        && let Err(rm_err) = remove_target_path(&backup_path, req.quiet)
        && !req.quiet
    {
        eprintln!(
            "Warning: installed {}, but failed to remove backup {}: {rm_err}",
            req.resolved_dst.display(),
            backup_path.display()
        );
    }
    Ok((restored, false))
}

fn sync_isolated_profile(
    spec: &IsolatedSyncSpec<'_>,
    isolated: &doctor::IsolatedProfile,
) -> Result<(), String> {
    let iso_dir = &isolated.plugin_dir;
    if to_compare_path(iso_dir) == to_compare_path(spec.primary_global_dir) {
        return Ok(());
    }
    if let Some(parent) = iso_dir.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create dir {}: {e}", parent.display()))?;
    }
    let (preserved, _) = rules::snapshot_local_rule_files(iso_dir);
    assert_removable_target(iso_dir)?;

    let want_link = !cfg!(windows) && (spec.use_link || path_exists(spec.primary_global_dir));
    let mut allow_link = want_link;
    if want_link && !preserved.is_empty() {
        let names: Vec<String> = preserved
            .iter()
            .map(|f| format!("rules/{}", f.name))
            .collect();
        if spec.use_link {
            allow_link = false;
            if !spec.quiet {
                eprintln!(
                    "Warning: keeping {} as a copied install instead of symlinking to preserve local rule file(s): {}",
                    iso_dir.display(),
                    names.join(", ")
                );
            }
        } else {
            let target_rules = spec.primary_global_dir.join("rules");
            let has_conflict = preserved.iter().any(|f| {
                let existing_path = target_rules.join(&f.name);
                lstat_safe(&existing_path).is_some()
                    && read_regular_file_nofollow_bounded(
                        &existing_path,
                        MAX_LOCAL_RULE_BYTES,
                        false,
                    )
                    .ok()
                    .as_deref()
                        != Some(f.content.as_slice())
            });
            if has_conflict {
                allow_link = false;
                if !spec.quiet {
                    eprintln!(
                        "Warning: keeping {} as a copied install because local rule file(s) differ from {}: {}",
                        iso_dir.display(),
                        spec.primary_global_dir.display(),
                        names.join(", ")
                    );
                }
            } else {
                let (migrated, _) =
                    rules::restore_local_rule_files(spec.primary_global_dir, &preserved)?;
                if !migrated.is_empty() && !spec.quiet {
                    let migrated_names: Vec<String> =
                        migrated.iter().map(|n| format!("rules/{n}")).collect();
                    eprintln!(
                        "Note: migrated local rule file(s) from {} to {}: {}",
                        iso_dir.display(),
                        spec.primary_global_dir.display(),
                        migrated_names.join(", ")
                    );
                }
            }
        }
    }

    if allow_link {
        let link_target = if spec.use_link {
            spec.resolved_src
        } else {
            spec.primary_global_dir
        };
        let parent = iso_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let base = iso_dir.file_name().map_or_else(
            || String::from(PLUGIN_NAME),
            |n| n.to_string_lossy().into_owned(),
        );
        let backup_path = parent.join(format!(
            ".{base}.agy-backup-{}-{}",
            std::process::id(),
            random_hex_bytes(8)
        ));
        let had_existing = lstat_safe(iso_dir).is_some();
        if had_existing && let Err(e) = fs::rename(iso_dir, &backup_path) {
            if is_locked_error(&e) {
                return Err(format_locked_target_error(iso_dir, &e));
            }
            return Err(format!("Failed to replace {}: {e}", iso_dir.display()));
        }
        if create_dir_link(link_target, iso_dir).is_ok() {
            if had_existing {
                let _ = remove_target_path(&backup_path, spec.quiet);
            }
            return Ok(());
        }
        if had_existing {
            let _ = fs::rename(&backup_path, iso_dir);
        }
    }

    let _ = stage_and_swap_copy(&StageCopyRequest {
        resolved_src: spec.resolved_src,
        resolved_dst: iso_dir,
        tool_loading: spec.tool_loading,
        tool_profile: spec.tool_profile,
        rules_profile: spec.rules_profile,
        effective_cmd: spec.effective_cmd,
        preserved_local: &preserved,
        allow_in_place_fallback: false,
        quiet: spec.quiet,
    })?;
    Ok(())
}

pub fn run_install(opts: &InstallerOptions) -> Result<(), String> {
    let raw_src = resolve_source_repo_root();
    let resolved_src = fs::canonicalize(&raw_src).map_err(|e| {
        format!(
            "Cannot resolve source plugin directory {}: {e}",
            raw_src.display()
        )
    })?;
    let resolved_dst = resolve_path(&opts.target_dir.to_string_lossy(), None);
    let dst_stat = lstat_safe(&resolved_dst);

    let mut same_directory = false;
    if let Some(ref st) = dst_stat
        && !st.file_type().is_symlink()
    {
        let src_cmp = to_compare_path(&resolved_src);
        let dst_real = fs::canonicalize(&resolved_dst).unwrap_or_else(|_| resolved_dst.clone());
        let dst_cmp = to_compare_path(&dst_real);
        same_directory = src_cmp == dst_cmp;
        if is_strict_ancestor_path(&dst_cmp, &src_cmp) {
            return Err(format!(
                "Refusing to install into {}: target is an ancestor directory of {}.",
                resolved_dst.display(),
                resolved_src.display()
            ));
        }
    }

    assert_source_files_present(&resolved_src)?;
    let eff_tool_loading = config::resolve_effective_tool_loading(&opts.tool_loading);
    let eff_tool_profile = config::resolve_effective_tool_profile(&opts.tool_profile);
    let eff_rules_profile = config::resolve_effective_rules_profile(&opts.rules_profile);
    let eff_node_path = config::resolve_effective_node_path(&opts.node_path);
    let effective_cmd: Option<&str> = if eff_node_path == "auto" {
        None
    } else {
        Some(eff_node_path.as_str())
    };

    if opts.dry_run {
        if !opts.quiet {
            let mode = if opts.use_link { "link" } else { "copy" };
            println!(
                "[dry-run] Would install agy-fast ({mode}) from {} to {}",
                resolved_src.display(),
                resolved_dst.display()
            );
            println!(
                "[dry-run] toolLoading={eff_tool_loading}, toolProfile={eff_tool_profile}, rulesProfile={eff_rules_profile}"
            );
        }
        return Ok(());
    }

    if same_directory {
        if !opts.quiet {
            println!(
                "Repository is already at target plugin directory: {}",
                resolved_dst.display()
            );
        }
    } else if opts.use_link {
        assert_removable_target(&resolved_dst)?;
        let (replaced_local, _) = rules::snapshot_local_rule_files(&resolved_dst);
        if let Some(parent) = resolved_dst.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create parent dir {}: {e}", parent.display()))?;
        }
        if let Err(e) = remove_target_path(&resolved_dst, opts.quiet) {
            if is_locked_error(&e) {
                return Err(format_locked_target_error(&resolved_dst, &e));
            }
            return Err(format!("Failed to remove {}: {e}", resolved_dst.display()));
        }
        create_dir_link(&resolved_src, &resolved_dst)?;
        if !opts.quiet {
            println!(
                "Linked {} -> {}",
                resolved_dst.display(),
                resolved_src.display()
            );
            if !replaced_local.is_empty() {
                let names: Vec<String> = replaced_local
                    .iter()
                    .map(|f| format!("rules/{}", f.name))
                    .collect();
                println!(
                    "Note: --link replaced {}; local rule file(s) were not copied into dev checkout: {}",
                    resolved_dst.display(),
                    names.join(", ")
                );
            }
        }
    } else {
        assert_removable_target(&resolved_dst)?;
        let (preserved_local, skipped_local) = rules::snapshot_local_rule_files(&resolved_dst);
        let (restored, in_place_synced) = stage_and_swap_copy(&StageCopyRequest {
            resolved_src: &resolved_src,
            resolved_dst: &resolved_dst,
            tool_loading: &eff_tool_loading,
            tool_profile: &eff_tool_profile,
            rules_profile: &eff_rules_profile,
            effective_cmd,
            preserved_local: &preserved_local,
            allow_in_place_fallback: true,
            quiet: opts.quiet,
        })?;
        if !opts.quiet {
            println!("Installed agy-fast to {}", resolved_dst.display());
            if in_place_synced {
                println!(
                    "Note: {} was locked by a running process; updated files atomically in-place. Reload your host window to load the new MCP server.",
                    resolved_dst.display()
                );
            }
            let active_tools = tool_profile_tools_or_default(&eff_tool_profile);
            if eff_tool_loading == "lazy" {
                println!(
                    "Applied MCP tool loading mode: lazy (all {} tools via call_mcp_tool).",
                    active_tools.len()
                );
            }
            if eff_tool_profile != "full" {
                println!(
                    "Applied MCP tool profile: {eff_tool_profile} ({}).",
                    active_tools.join(", ")
                );
            }
            if eff_rules_profile != "default" {
                println!("Applied rules profile: {eff_rules_profile} (rules/AGENTS.md).");
            }
            if !restored.is_empty() {
                let names: Vec<String> = restored.iter().map(|n| format!("rules/{n}")).collect();
                println!("Preserved local rule file(s): {}", names.join(", "));
            }
            if !skipped_local.is_empty() {
                let names: Vec<String> = skipped_local
                    .iter()
                    .map(|s| format!("rules/{} ({})", s.name, s.reason))
                    .collect();
                println!(
                    "Skipped unsafe/oversized local rule file(s): {}",
                    names.join(", ")
                );
            }
        }
    }

    let is_global_target = !opts.is_project && !opts.is_custom_target;
    let sync_isolated = is_global_target && !opts.skip_acp;
    let isolated_targets = if sync_isolated {
        doctor::discover_isolated_plugin_dirs(&resolved_dst)
    } else {
        Vec::new()
    };
    let iso_spec = IsolatedSyncSpec {
        resolved_src: &resolved_src,
        primary_global_dir: &resolved_dst,
        use_link: opts.use_link,
        tool_loading: &eff_tool_loading,
        tool_profile: &eff_tool_profile,
        rules_profile: &eff_rules_profile,
        effective_cmd,
        quiet: opts.quiet,
    };
    for isolated in &isolated_targets {
        sync_isolated_profile(&iso_spec, isolated)?;
    }

    if is_global_target && !opts.skip_enable && has_command("agy", &["--version"]) {
        let status = Command::new("agy")
            .args(["plugin", "enable", PLUGIN_NAME])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !opts.quiet {
            if status.is_ok_and(|s| s.success()) {
                println!("Enabled plugin '{PLUGIN_NAME}' via agy CLI.");
            } else {
                println!(
                    "Note: could not auto-enable via 'agy plugin enable {PLUGIN_NAME}'. Enable it in Antigravity Customizations UI."
                );
            }
        }
    }

    let _ = config::persist_config_patch_from_opts(opts, true)?;

    let doc_opts = doctor::DoctorOptions {
        check_isolated: sync_isolated,
        allow_linked_isolated: opts.use_link,
        check_storage: false,
        check_hygiene: false,
        workspace_dir: std::env::current_dir().unwrap_or_else(|_| resolved_dst.clone()),
        bin_shim_dir: opts.bin_shim_dir.clone(),
        check_bin_shims: false,
        skip_bin_shims: opts.is_project && opts.bin_shim_dir.is_empty(),
        json: false,
    };
    let outcome = doctor::run_doctor(&resolved_dst, opts.quiet, &doc_opts)?;
    if !outcome.ok {
        return Err(String::from("Post-install health check failed."));
    }

    if !opts.quiet {
        println!();
        println!("Installation complete. Next steps:");
        println!("  - Antigravity CLI (agy)    : Start a new session to activate agy-fast.");
        println!(
            "  - Antigravity Desktop / IDE: Open Customizations -> Installed and ensure 'agy-fast' is enabled."
        );
        if !isolated_targets.is_empty() {
            println!(
                "  - T3 Code / ACP ({})        : Start a new thread (or reload provider) to activate agy-fast.",
                isolated_targets.len()
            );
        }
        let eff_mode = outcome
            .report
            .get("updater")
            .and_then(|u| u.get("mode"))
            .and_then(Value::as_str)
            .unwrap_or("notify");
        if eff_mode == "notify" {
            println!(
                "  - Updates (manual/notify)  : Run `agy-fast update` to update manually, or enable auto-update with `agy-fast config --auto-update auto`."
            );
        }
    }

    Ok(())
}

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
        let eff_mode = config::resolve_effective_tool_loading(&opts.tool_loading);
        let eff_profile = config::resolve_effective_tool_profile(&opts.tool_profile);
        let eff_rules = config::resolve_effective_rules_profile(&opts.rules_profile);
        let eff_node_bin = config::resolve_effective_node_path(&opts.node_path);
        let cmd_opt = if eff_node_bin == "auto" {
            None
        } else {
            Some(eff_node_bin.as_str())
        };
        let _ = mcp_config::apply_tool_loading_to_copied_plugin_dir(
            &resolved_dst,
            &eff_mode,
            &eff_profile,
            cmd_opt,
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
        let is_global = !opts.is_project && !opts.is_custom_target;
        let sync_isolated = is_global && !opts.skip_acp;
        if sync_isolated && let Ok(link_target) = fs::canonicalize(&resolved_dst) {
            let eff_mode = config::resolve_effective_tool_loading(&opts.tool_loading);
            let eff_profile = config::resolve_effective_tool_profile(&opts.tool_profile);
            let eff_rules = config::resolve_effective_rules_profile(&opts.rules_profile);
            let iso_spec = IsolatedSyncSpec {
                resolved_src: &link_target,
                primary_global_dir: &link_target,
                use_link: false,
                tool_loading: &eff_mode,
                tool_profile: &eff_profile,
                rules_profile: &eff_rules,
                effective_cmd: None,
                quiet: opts.quiet,
            };
            for isolated in doctor::discover_isolated_plugin_dirs(&resolved_dst) {
                let _ = sync_isolated_profile(&iso_spec, &isolated);
            }
        }
        let doc_opts = doctor::DoctorOptions {
            check_isolated: sync_isolated,
            skip_bin_shims: opts.is_project && opts.bin_shim_dir.is_empty(),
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

pub fn run_uninstall(opts: &InstallerOptions) -> Result<(), String> {
    let resolved_dst = resolve_path(&opts.target_dir.to_string_lossy(), None);
    let dst_stat = lstat_safe(&resolved_dst);
    let is_global_target = !opts.is_project && !opts.is_custom_target;
    let sync_isolated = is_global_target && !opts.skip_acp;
    let existing_isolated: Vec<doctor::IsolatedProfile> = if sync_isolated {
        doctor::discover_isolated_plugin_dirs(&resolved_dst)
            .into_iter()
            .filter(|iso| lstat_safe(&iso.plugin_dir).is_some())
            .collect()
    } else {
        Vec::new()
    };

    if dst_stat.is_none() && existing_isolated.is_empty() {
        if !opts.quiet {
            println!(
                "Nothing to remove ({} does not exist).",
                resolved_dst.display()
            );
        }
        return Ok(());
    }

    let resolved_src = resolve_source_repo_root();
    let src_real = fs::canonicalize(&resolved_src).unwrap_or(resolved_src);
    let src_cmp = to_compare_path(&src_real);
    let has_src_dir = path_exists(&src_real.join("src"));

    let guard_target = |target_path: &Path| -> Result<(), String> {
        if let Some(st) = lstat_safe(target_path)
            && !st.file_type().is_symlink()
        {
            let target_real =
                fs::canonicalize(target_path).unwrap_or_else(|_| target_path.to_path_buf());
            let target_cmp = to_compare_path(&target_real);
            if src_cmp == target_cmp && has_src_dir {
                return Err(format!(
                    "Refusing to delete the active source repository at {}. Remove it manually if desired.",
                    target_path.display()
                ));
            }
            if is_strict_ancestor_path(&target_cmp, &src_cmp) {
                return Err(format!(
                    "Refusing to delete {}: target is an ancestor directory of {}.",
                    target_path.display(),
                    src_real.display()
                ));
            }
        }
        assert_removable_target(target_path)
    };

    if dst_stat.is_some() {
        guard_target(&resolved_dst)?;
    }
    for iso in &existing_isolated {
        guard_target(&iso.plugin_dir)?;
    }

    if opts.dry_run {
        if !opts.quiet {
            for iso in &existing_isolated {
                println!(
                    "[dry-run] Would remove agy-fast from {} ({})",
                    iso.plugin_dir.display(),
                    iso.label
                );
            }
            if dst_stat.is_some() {
                println!(
                    "[dry-run] Would remove agy-fast from {}",
                    resolved_dst.display()
                );
            }
        }
        return Ok(());
    }

    if dst_stat.is_some()
        && is_global_target
        && !opts.skip_enable
        && has_command("agy", &["--version"])
    {
        let _ = Command::new("agy")
            .args(["plugin", "disable", PLUGIN_NAME])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    for iso in &existing_isolated {
        if let Err(e) = remove_target_path(&iso.plugin_dir, opts.quiet) {
            if is_locked_error(&e) {
                return Err(format_locked_target_error(&iso.plugin_dir, &e));
            }
            return Err(format!(
                "Failed to remove {}: {e}",
                iso.plugin_dir.display()
            ));
        }
        if !opts.quiet {
            println!(
                "Removed agy-fast from {} ({})",
                iso.plugin_dir.display(),
                iso.label
            );
        }
    }

    if dst_stat.is_some() {
        if let Err(e) = remove_target_path(&resolved_dst, opts.quiet) {
            if is_locked_error(&e) {
                return Err(format_locked_target_error(&resolved_dst, &e));
            }
            return Err(format!("Failed to remove {}: {e}", resolved_dst.display()));
        }
        if !opts.quiet {
            println!("Removed agy-fast from {}", resolved_dst.display());
        }
    }

    let cleanup = rules::cleanup_tracked_swarm_rules_from_cache();
    let total = cleanup.cleaned_files + cleanup.deleted_files;
    if !opts.quiet && (total > 0 || cleanup.cleaned_excludes > 0) {
        println!(
            "Cleaned Swarm CLI rules from {total} workspace GEMINI.md file(s) ({} deleted, {} stripped, {} git exclude(s) removed).",
            cleanup.deleted_files, cleanup.cleaned_files, cleanup.cleaned_excludes
        );
    }

    Ok(())
}
