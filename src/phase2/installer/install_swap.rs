//! Atomic stage-and-swap replacement, `agy plugin install` delegation, and post-rename
//! backup verification for `install`.

use std::fs;
use std::io::{self, Read};
use std::path::Path;

use super::super::updater;
use super::install::{
    assert_removable_target_with_mode, map_fs_err, remove_target_path, rules_to_keep,
    source_copy_error,
};
use super::{
    PLUGIN_NAME, agy_cli, bundle, config, doctor, is_executable_file, lstat_safe, mcp_config,
    native_binary_path, path_exists, rules,
};
use crate::phase2::swap_utils::{
    backup_path_for, is_locked_err, parent_or_dot, rename_with_lock_retry,
};

pub(super) struct StageReq<'a> {
    pub(super) source: &'a bundle::PluginSource,
    pub(super) dst: &'a Path,
    pub(super) prefs: &'a config::ResolvedInstallPrefs,
    pub(super) preserved: &'a [rules::PreservedLocalRule],
    pub(super) allow_clean_global_git_clone: bool,
    pub(super) in_place_fallback: bool,
    pub(super) prefer_agy: bool,
    pub(super) quiet: bool,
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

/// Verifies a renamed `backup` directory before committing `stage` into `req.dst`.
///
/// Because `backup` now sits at a unique hidden path rather than `req.dst`, git-clone cleanliness
/// is verified directly on `backup` when `req.allow_clean_global_git_clone` authorized replacing
/// the global plugin clone.
fn validate_renamed_backup(req: &StageReq<'_>, backup: &Path) -> Result<(), String> {
    let Some(st) = lstat_safe(backup) else {
        return Ok(());
    };
    if st.file_type().is_symlink() {
        return Ok(());
    }
    let has_dot_git = lstat_safe(&backup.join(".git")).is_some();
    let is_source_dir = path_exists(&backup.join("Cargo.toml")) && path_exists(&backup.join("src"));
    if has_dot_git || is_source_dir {
        if req.allow_clean_global_git_clone && updater::is_clean_plugin_git_clone(backup) {
            return Ok(());
        }
        return Err(source_copy_error("replace or delete", req.dst));
    }
    assert_removable_target_with_mode(backup, false)
}

fn preserve_staged_rules_on_agy_error(
    stage: tempfile::TempDir,
    agy_fallback: bool,
    restored: &[String],
    err: String,
) -> String {
    if agy_fallback && !restored.is_empty() {
        let kept = stage.keep();
        format!(
            "{err} (preserved local rules retained in {})",
            kept.join("rules").display()
        )
    } else {
        err
    }
}

fn read_chunk(file: &mut fs::File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

fn same_file_bytes(a: &Path, b: &Path) -> bool {
    const CHUNK_BYTES: usize = 8 * 1024;
    let (Ok(mut fa), Ok(mut fb)) = (fs::File::open(a), fs::File::open(b)) else {
        return false;
    };
    let (Ok(ma), Ok(mb)) = (fa.metadata(), fb.metadata()) else {
        return false;
    };
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return false;
    }
    let mut buf_a = [0u8; CHUNK_BYTES];
    let mut buf_b = [0u8; CHUNK_BYTES];
    loop {
        let Ok(n_a) = read_chunk(&mut fa, &mut buf_a) else {
            return false;
        };
        let Ok(n_b) = read_chunk(&mut fb, &mut buf_b) else {
            return false;
        };
        if n_a != n_b || buf_a[..n_a] != buf_b[..n_b] {
            return false;
        }
        if n_a == 0 {
            return true;
        }
    }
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

pub(super) fn stage_and_swap(
    req: &StageReq<'_>,
) -> Result<(Vec<String>, bool, bool, Option<String>), String> {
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

    if let Err(err) = refresh_target_before_replace(
        req,
        stage.path(),
        &mut preserved,
        &mut restored,
        agy_fallback.is_some(),
    ) {
        return Err(preserve_staged_rules_on_agy_error(
            stage,
            agy_fallback.is_some(),
            &restored,
            err,
        ));
    }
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
                let mapped = map_fs_err("sync files to", req.dst, &e);
                if msg.contains("rollback incomplete") {
                    if agy_fallback.is_some() && !restored.is_empty() {
                        return Err(preserve_staged_rules_on_agy_error(
                            stage, true, &restored, mapped,
                        ));
                    }
                    let _ = stage.keep();
                    return Err(mapped);
                }
                return Err(preserve_staged_rules_on_agy_error(
                    stage,
                    agy_fallback.is_some(),
                    &restored,
                    mapped,
                ));
            }
            return Ok((restored, true, false, agy_fallback));
        }
        return Err(preserve_staged_rules_on_agy_error(
            stage,
            agy_fallback.is_some(),
            &restored,
            map_fs_err("back up existing", req.dst, &err),
        ));
    }

    let rollback_backup =
        |stage: tempfile::TempDir, restored: &[String], reason: String| -> String {
            let msg = if has_existing && let Err(rb) = rename_with_lock_retry(&backup, req.dst) {
                format!(
                    "{reason}; failed to restore backup from {}: {rb}",
                    backup.display()
                )
            } else {
                reason
            };
            preserve_staged_rules_on_agy_error(stage, agy_fallback.is_some(), restored, msg)
        };

    // Post-rename TOCTOU check on the isolated backup before committing `stage` into `req.dst`:
    // catches concurrent saves that landed between the pre-rename check and `rename`.
    let mut post_rename_backup_rules = Vec::new();
    if has_existing {
        if let Err(err) = validate_renamed_backup(req, &backup) {
            return Err(rollback_backup(stage, &restored, err));
        }
        let latest = match rules_to_keep(&backup) {
            Ok(r) => r,
            Err(err) => return Err(rollback_backup(stage, &restored, err)),
        };
        let merged = if agy_fallback.is_some() {
            rules::merge_local_rules(&preserved, latest.clone())
        } else {
            latest.clone()
        };
        if !rules::same_local_rules(&merged, &preserved) {
            match rules::refresh_staged_local_rules(stage.path(), &merged) {
                Ok(next_restored) => restored = next_restored,
                Err(err) => return Err(rollback_backup(stage, &restored, err)),
            }
        }
        post_rename_backup_rules = latest;
    }

    if let Err(err) = rename_with_lock_retry(stage.path(), req.dst) {
        return Err(rollback_backup(
            stage,
            &restored,
            format!(
                "Failed to install staged directory into {}: {err}",
                req.dst.display()
            ),
        ));
    }
    let _ = stage.keep();

    if has_existing {
        // Final immutability check before deleting the backup: if an open handle wrote into
        // `backup` during the swap rename, retain the backup on disk and warn with its path.
        let backup_unchanged = validate_renamed_backup(req, &backup).is_ok()
            && rules_to_keep(&backup)
                .is_ok_and(|after| rules::same_local_rules(&after, &post_rename_backup_rules));
        if backup_unchanged {
            if let Err(e) = remove_target_path(&backup, req.quiet)
                && !req.quiet
            {
                eprintln!(
                    "Warning: installed {}, but failed to remove backup {}: {e}",
                    req.dst.display(),
                    backup.display()
                );
            }
        } else if !req.quiet {
            eprintln!(
                "Warning: installed {}, but retained backup {} because files changed after rename",
                req.dst.display(),
                backup.display()
            );
        }
    }
    Ok((restored, false, false, agy_fallback))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{StageReq, bundle, config, same_file_bytes, validate_renamed_backup};

    #[test]
    fn same_file_bytes_handles_chunked_equal_diff_len_and_dirs()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let a = tmp.path().join("a.bin");
        let b = tmp.path().join("b.bin");
        let c = tmp.path().join("c.bin");
        let d = tmp.path().join("d.bin");
        let sub = tmp.path().join("dir");
        fs::create_dir(&sub)?;

        // Empty files match.
        fs::write(&a, b"")?;
        fs::write(&b, b"")?;
        assert!(same_file_bytes(&a, &b));

        // Multi-chunk (> 8 KiB) identical files match; last-byte diff and len diff fail.
        let mut data = vec![0x5Au8; 20 * 1024 + 17];
        fs::write(&a, &data)?;
        fs::write(&b, &data)?;
        assert!(same_file_bytes(&a, &b));

        let last = data.len() - 1;
        data[last] ^= 0xFF;
        fs::write(&c, &data)?;
        assert!(!same_file_bytes(&a, &c));

        data.push(0x01);
        fs::write(&d, &data)?;
        assert!(!same_file_bytes(&a, &d));

        // Missing path and directories return false.
        assert!(!same_file_bytes(&a, &tmp.path().join("missing")));
        assert!(!same_file_bytes(&a, &sub));
        Ok(())
    }

    #[test]
    fn validate_renamed_backup_requires_clean_clone_for_dot_git_without_source_markers()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let dst = tmp.path().join("agy-fast");
        let backup = tmp.path().join(".agy-fast.agy-backup-test");
        fs::create_dir_all(backup.join(".git"))?;
        fs::write(backup.join("plugin.json"), r#"{"name":"agy-fast"}"#)?;

        let source = bundle::PluginSource::Embedded;
        let prefs = config::resolve_install_prefs("", "", "");
        let make_req = |allow_clean_global_git_clone| StageReq {
            source: &source,
            dst: &dst,
            prefs: &prefs,
            preserved: &[],
            allow_clean_global_git_clone,
            in_place_fallback: false,
            prefer_agy: false,
            quiet: true,
        };

        // Even without Cargo.toml/src and with valid plugin.json, `.git` must trigger clean-clone
        // validation and fail closed when the backup is not a provably clean clone.
        assert!(validate_renamed_backup(&make_req(true), &backup).is_err());
        assert!(validate_renamed_backup(&make_req(false), &backup).is_err());

        // Control: once `.git` is absent, a plain copied bundle backup with valid plugin.json passes.
        fs::remove_dir_all(backup.join(".git"))?;
        assert!(validate_renamed_backup(&make_req(false), &backup).is_ok());
        Ok(())
    }
}
