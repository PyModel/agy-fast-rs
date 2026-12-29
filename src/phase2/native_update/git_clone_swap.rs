//! Atomic directory swap for converting a provably clean `agy-fast` git clone into a native
//! copied bundle without leaving `.git/`, `Cargo.toml`, or `src/` behind.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::phase2::installer::{NATIVE_BIN_NAME, PLUGIN_NAME, lstat_safe, rules};
use crate::phase2::updater::{
    SKIPPED_BY_USER, UpdateRunResult, hold_update_state, is_clean_plugin_git_clone_with_env, ver_eq,
};
use crate::utils::fs_utils::random_hex_bytes;

use super::{NativeUpdateContext, leave_available};

#[cfg(windows)]
const WINDOWS_LOCK_RETRY_MS: &[u64] = &[25, 50, 100, 200, 400, 800];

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
        let _ = is_locked_err;
        fs::rename(src, dst)
    }
}

fn clear_readonly_recursive(dir: &Path) {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.is_dir() {
            let mode = meta.permissions().mode() | 0o700;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode));
        } else {
            let mode = meta.permissions().mode() | 0o600;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode));
        }
    }
    #[cfg(not(unix))]
    {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[expect(
                clippy::permissions_set_readonly_false,
                reason = "Windows lacks Unix PermissionsExt; clearing FILE_ATTRIBUTE_READONLY is required to delete backed-up .git pack files"
            )]
            perms.set_readonly(false);
            let _ = fs::set_permissions(dir, perms);
        }
    }
    if meta.is_dir()
        && let Ok(entries) = fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            clear_readonly_recursive(&entry.path());
        }
    }
}

pub(crate) fn remove_dir_all_clearing_readonly(dir: &Path) -> io::Result<()> {
    if fs::remove_dir_all(dir).is_ok() {
        return Ok(());
    }
    clear_readonly_recursive(dir);
    #[cfg(windows)]
    {
        let mut last = fs::remove_dir_all(dir);
        for delay_ms in [25u64, 50, 100, 200] {
            if last.is_ok() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            clear_readonly_recursive(dir);
            last = fs::remove_dir_all(dir);
        }
        last
    }
    #[cfg(not(windows))]
    {
        fs::remove_dir_all(dir)
    }
}

fn copy_staged_tree(src_root: &Path, dst_root: &Path) -> Result<(), String> {
    fn walk(src_root: &Path, cur: &Path, dst_root: &Path) -> Result<(), String> {
        let mut entries: Vec<_> = fs::read_dir(cur)
            .map_err(|e| format!("Failed to read staged dir {}: {e}", cur.display()))?
            .collect::<io::Result<Vec<_>>>()
            .map_err(|e| format!("Failed to list staged dir {}: {e}", cur.display()))?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let src_path = entry.path();
            let meta = fs::symlink_metadata(&src_path)
                .map_err(|e| format!("Failed to inspect {}: {e}", src_path.display()))?;
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "Refusing to copy symlink from staged bundle: {}",
                    src_path.display()
                ));
            }
            let rel = src_path
                .strip_prefix(src_root)
                .map_err(|e| format!("Failed to resolve relative path: {e}"))?;
            let dst_path = dst_root.join(rel);
            if meta.is_dir() {
                fs::create_dir_all(&dst_path)
                    .map_err(|e| format!("Failed to create dir {}: {e}", dst_path.display()))?;
                walk(src_root, &src_path, dst_root)?;
            } else if meta.is_file() {
                if let Some(parent) = dst_path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("Failed to create dir {}: {e}", parent.display()))?;
                }
                fs::copy(&src_path, &dst_path).map_err(|e| {
                    format!(
                        "Failed to copy staged file {} -> {}: {e}",
                        src_path.display(),
                        dst_path.display()
                    )
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let is_native_bin = rel == Path::new("bin").join(NATIVE_BIN_NAME);
                    let mode = if is_native_bin { 0o755 } else { 0o644 };
                    let _ = fs::set_permissions(&dst_path, fs::Permissions::from_mode(mode));
                }
                #[cfg(not(unix))]
                let _ = NATIVE_BIN_NAME;
            }
        }
        Ok(())
    }
    walk(src_root, src_root, dst_root)
}

fn snapshot_local_rules_strict(dir: &Path) -> Result<Vec<rules::PreservedLocalRule>, String> {
    let (preserved, skipped) = rules::snapshot_local_rule_files(dir);
    if skipped.is_empty() {
        return Ok(preserved);
    }
    let names: Vec<String> = skipped
        .iter()
        .map(|s| format!("rules/{} ({})", s.name, s.reason))
        .collect();
    Err(format!(
        "Refusing to convert {}, because this would delete local rules that cannot be copied: {}. Move them out of that directory, then run the command again.",
        dir.display(),
        names.join(", ")
    ))
}

fn same_local_rules(a: &[rules::PreservedLocalRule], b: &[rules::PreservedLocalRule]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| x.name == y.name && x.content == y.content && x.mode == y.mode)
}

fn clear_local_rule_files(stage_dir: &Path) -> Result<(), String> {
    let rules_dir = stage_dir.join("rules");
    let Ok(entries) = fs::read_dir(&rules_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.to_ascii_lowercase().ends_with(".local.md") {
            fs::remove_file(entry.path()).map_err(|e| {
                format!(
                    "Failed to refresh staged local rule {}: {e}",
                    entry.path().display()
                )
            })?;
        }
    }
    Ok(())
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

pub(super) enum SwapOutcome {
    Swapped { post_warn: String },
    Skipped(UpdateRunResult),
}

/// Stages `stage` into a sibling temporary directory under `ctx.plugin_dir.parent()`, preserves
/// `rules/*.local.md`, re-verifies git clone cleanliness right before swapping (TOCTOU guard),
/// atomically swaps the directory in place with backup rollback, and deletes the old backup.
pub(super) fn swap_git_clone_bundle(
    stage: &Path,
    ctx: &NativeUpdateContext<'_>,
) -> Result<SwapOutcome, String> {
    let preserved = snapshot_local_rules_strict(ctx.plugin_dir)?;
    let parent = parent_or_dot(ctx.plugin_dir);
    let base = ctx.plugin_dir.file_name().map_or_else(
        || PLUGIN_NAME.to_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    let swap_stage = tempfile::Builder::new()
        .prefix(&format!(".{base}.agy-stage-"))
        .tempdir_in(parent)
        .map_err(|e| {
            format!(
                "Failed to create sibling staging directory in {}: {e}",
                parent.display()
            )
        })?;

    copy_staged_tree(stage, swap_stage.path())?;
    let _ = rules::restore_local_rule_files(swap_stage.path(), &preserved)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = lstat_safe(ctx.plugin_dir)
            .filter(|st| st.is_dir() && !st.file_type().is_symlink())
            .map_or(0o755, |st| (st.permissions().mode() & 0o777) | 0o700);
        let _ = fs::set_permissions(swap_stage.path(), fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = lstat_safe;

    // Respect skip-during-download while holding the state turn, without re-acquiring update.lock
    // (already held by `run_plugin_update`).
    let turn = if ctx.obey_skip {
        let (turn, saved) = hold_update_state(ctx.env, Some(ctx.plugin_dir))?;
        if let (Some(skipped), Some(version)) = (&saved.skipped_version, &ctx.remote.version)
            && ver_eq(skipped, version)
        {
            drop(turn);
            return Ok(SwapOutcome::Skipped(leave_available(
                ctx,
                version,
                SKIPPED_BY_USER,
            )?));
        }
        Some(turn)
    } else {
        None
    };

    // TOCTOU guard right before swapping: re-verify the clone is still provably clean and no
    // local rules changed or became uncopyable during the download.
    if !is_clean_plugin_git_clone_with_env(ctx.plugin_dir, ctx.env) {
        drop(turn);
        return Err(format!(
            "Refusing to convert {}: git clone is no longer clean before swap; leaving directory untouched.",
            ctx.plugin_dir.display()
        ));
    }
    let latest_rules = snapshot_local_rules_strict(ctx.plugin_dir)?;
    if !same_local_rules(&preserved, &latest_rules) {
        clear_local_rule_files(swap_stage.path())?;
        let _ = rules::restore_local_rule_files(swap_stage.path(), &latest_rules)?;
    }

    let backup = backup_path_for(ctx.plugin_dir);
    if let Err(err) = rename_with_lock_retry(ctx.plugin_dir, &backup) {
        drop(turn);
        return Err(format!(
            "Failed to back up git clone {} before native bundle swap: {err}",
            ctx.plugin_dir.display()
        ));
    }
    if let Err(err) = rename_with_lock_retry(swap_stage.path(), ctx.plugin_dir) {
        let rb_err = rename_with_lock_retry(&backup, ctx.plugin_dir).err();
        drop(turn);
        if let Some(rb) = rb_err {
            return Err(format!(
                "Failed to swap staged native bundle into {}: {err}; rollback incomplete: failed to restore backup from {}: {rb}",
                ctx.plugin_dir.display(),
                backup.display()
            ));
        }
        return Err(format!(
            "Failed to swap staged native bundle into {}: {err}",
            ctx.plugin_dir.display()
        ));
    }
    let _ = swap_stage.keep();
    drop(turn);

    let post_warn = match remove_dir_all_clearing_readonly(&backup) {
        Ok(()) => String::new(),
        Err(err) => format!(
            " (warning: converted to native bundle, but failed to remove backup {}: {err})",
            backup.display()
        ),
    };
    Ok(SwapOutcome::Swapped { post_warn })
}
