//! Flat `rules/*.local.md` preservation, fail-closed snapshotting, staged refresh, and restore.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use super::super::{MAX_LOCAL_RULE_BYTES, lstat_safe};
use crate::utils::fs_utils::{random_hex_bytes, read_regular_file_nofollow_bounded};

#[derive(Debug, Clone)]
pub struct PreservedLocalRule {
    pub name: String,
    pub content: Vec<u8>,
    pub mode: u32,
}

pub(crate) fn same_local_rules(a: &[PreservedLocalRule], b: &[PreservedLocalRule]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| x.name == y.name && x.content == y.content && x.mode == y.mode)
}

/// Merges a fresh local-rule snapshot onto previously preserved rules without dropping
/// entries that disappeared while an external installer (`agy plugin install`) touched `dst`.
pub(crate) fn merge_local_rules(
    existing: &[PreservedLocalRule],
    mut latest: Vec<PreservedLocalRule>,
) -> Vec<PreservedLocalRule> {
    for prev in existing {
        if !latest.iter().any(|cur| cur.name == prev.name) {
            latest.push(prev.clone());
        }
    }
    latest.sort_by(|a, b| a.name.cmp(&b.name));
    latest
}

#[derive(Debug, Clone)]
pub struct SkippedLocalRule {
    pub name: String,
    pub bytes: Option<u64>,
    pub reason: String,
}

fn is_valid_local_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name.to_ascii_lowercase().ends_with(".local.md")
        && name.len() > ".local.md".len()
        && !name.contains(['/', '\\', '\0'])
        && Path::new(name)
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            == Some(name)
}

/// Snapshots flat `rules/*.local.md` files and reports unreadable/oversized rules alongside
/// explicit errors when the `rules/` directory itself cannot be inspected or enumerated.
pub(crate) fn snapshot_local_rule_files_checked(
    plugin_dir: &Path,
) -> Result<(Vec<PreservedLocalRule>, Vec<SkippedLocalRule>), String> {
    let (mut preserved, mut skipped) = (Vec::new(), Vec::new());
    match fs::symlink_metadata(plugin_dir) {
        Ok(st) if !st.file_type().is_symlink() && st.is_dir() => {}
        Ok(_) => return Ok((preserved, skipped)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((preserved, skipped)),
        Err(e) => {
            return Err(format!(
                "Failed to inspect plugin directory {}: {e}",
                plugin_dir.display()
            ));
        }
    }
    let rules_dir = plugin_dir.join("rules");
    match fs::symlink_metadata(&rules_dir) {
        Ok(st) if st.file_type().is_symlink() => {
            return Err(format!(
                "Refusing to enumerate local rules in symlinked directory {}",
                rules_dir.display()
            ));
        }
        Ok(st) if st.is_dir() => {}
        Ok(_) => return Ok((preserved, skipped)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((preserved, skipped)),
        Err(e) => {
            return Err(format!(
                "Failed to inspect rules directory {}: {e}",
                rules_dir.display()
            ));
        }
    }
    let lim = format!("exceeds {}KB limit", MAX_LOCAL_RULE_BYTES / 1024);
    let entries = fs::read_dir(&rules_dir).map_err(|e| {
        format!(
            "Failed to read rules directory {}: {e}",
            rules_dir.display()
        )
    })?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| {
            format!(
                "Failed to list rules directory {}: {e}",
                rules_dir.display()
            )
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_valid_local_name(&name) {
            continue;
        }
        let full = rules_dir.join(&name);
        let st = match fs::symlink_metadata(&full) {
            Ok(st) => st,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                skipped.push(SkippedLocalRule {
                    name,
                    bytes: None,
                    reason: "unreadable".into(),
                });
                continue;
            }
        };
        if st.file_type().is_symlink() {
            skipped.push(SkippedLocalRule {
                name,
                bytes: None,
                reason: "symlink".into(),
            });
            continue;
        }
        if !st.is_file() {
            continue;
        }
        if st.len() > MAX_LOCAL_RULE_BYTES {
            skipped.push(SkippedLocalRule {
                name,
                bytes: Some(st.len()),
                reason: lim.clone(),
            });
            continue;
        }
        let content = match read_regular_file_nofollow_bounded(&full, MAX_LOCAL_RULE_BYTES, false) {
            Ok(c) if (c.len() as u64) <= MAX_LOCAL_RULE_BYTES => c,
            Ok(c) => {
                skipped.push(SkippedLocalRule {
                    name,
                    bytes: Some(c.len() as u64),
                    reason: lim.clone(),
                });
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => {
                skipped.push(SkippedLocalRule {
                    name,
                    bytes: None,
                    reason: lim.clone(),
                });
                continue;
            }
            Err(_) => {
                skipped.push(SkippedLocalRule {
                    name,
                    bytes: None,
                    reason: "unreadable".into(),
                });
                continue;
            }
        };
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            (st.permissions().mode() & 0o777) | 0o600
        };
        #[cfg(not(unix))]
        let mode = 0o644;
        preserved.push(PreservedLocalRule {
            name,
            content,
            mode,
        });
    }
    preserved.sort_by(|a, b| a.name.cmp(&b.name));
    skipped.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((preserved, skipped))
}

#[must_use]
pub fn snapshot_local_rule_files(
    plugin_dir: &Path,
) -> (Vec<PreservedLocalRule>, Vec<SkippedLocalRule>) {
    snapshot_local_rule_files_checked(plugin_dir).unwrap_or_default()
}

/// Fail-closed local-rule snapshot for destructive replace/conversion paths.
pub(crate) fn snapshot_local_rules_strict(
    dir: &Path,
    verb: &str,
) -> Result<Vec<PreservedLocalRule>, String> {
    let (preserved, skipped) = snapshot_local_rule_files_checked(dir).map_err(|err| {
        format!(
            "Refusing to {verb} {}, because local rules could not be read: {err}",
            dir.display()
        )
    })?;
    if skipped.is_empty() {
        return Ok(preserved);
    }
    let names: Vec<String> = skipped
        .iter()
        .map(|s| format!("rules/{} ({})", s.name, s.reason))
        .collect();
    Err(format!(
        "Refusing to {verb} {}, because this would delete local rules that cannot be copied: {}. Move them out of that directory, then run the command again.",
        dir.display(),
        names.join(", ")
    ))
}

#[cfg(unix)]
fn is_same_file_as_any<P: AsRef<Path>>(path: &Path, targets: &[P]) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(src) = lstat_safe(path) else {
        return false;
    };
    targets.iter().any(|target| {
        lstat_safe(target.as_ref())
            .is_some_and(|dst| dst.dev() == src.dev() && dst.ino() == src.ino())
    })
}

#[cfg(not(unix))]
fn is_same_file_as_any<P: AsRef<Path>>(path: &Path, targets: &[P]) -> bool {
    if lstat_safe(path).is_none_or(|st| st.file_type().is_symlink()) {
        return false;
    }
    let Ok(src_canon) = fs::canonicalize(path) else {
        return false;
    };
    targets.iter().any(|target| {
        let target_path = target.as_ref();
        lstat_safe(target_path).is_some_and(|st| !st.file_type().is_symlink())
            && fs::canonicalize(target_path).is_ok_and(|dst| dst == src_canon)
    })
}

enum Phase2Undo {
    Restore { backup: PathBuf, target: PathBuf },
    Remove(PathBuf),
}

fn rollback_phase2(undo: Vec<Phase2Undo>) {
    for step in undo.into_iter().rev() {
        match step {
            Phase2Undo::Remove(path) => {
                let _ = fs::remove_file(path);
            }
            Phase2Undo::Restore { backup, target } => {
                let _ = fs::rename(backup, target);
            }
        }
    }
}

fn backup_existing_rule_target(
    rules_dir: &Path,
    dst_path: &Path,
    dst_name: &str,
    existing_names: &[String],
) -> Result<(PathBuf, PathBuf), String> {
    let alias_candidates: Vec<PathBuf> = if existing_names.iter().any(|n| n == dst_name) {
        Vec::new()
    } else {
        existing_names
            .iter()
            .map(|n| rules_dir.join(n))
            .filter(|cand| {
                lstat_safe(cand).is_some_and(|st| !st.file_type().is_symlink())
                    && is_same_file_as_any(cand, &[dst_path])
            })
            .collect()
    };
    let backup = rules_dir.join(format!(
        ".agy-refresh-bak-{}-{}",
        std::process::id(),
        random_hex_bytes(8)
    ));
    fs::rename(dst_path, &backup).map_err(|e| {
        format!(
            "Failed to back up staged local rule {}: {e}",
            dst_path.display()
        )
    })?;
    let restore_target = alias_candidates
        .into_iter()
        .find(|cand| lstat_safe(cand).is_none())
        .unwrap_or_else(|| dst_path.to_path_buf());
    Ok((backup, restore_target))
}

fn commit_staged_rule_temps(
    rules_dir: &Path,
    staged: &[(PathBuf, PathBuf, String)],
    existing_names: &[String],
) -> Result<(Vec<String>, Vec<PathBuf>), String> {
    let mut restored = Vec::with_capacity(staged.len());
    let mut written_paths = Vec::with_capacity(staged.len());
    let mut undo: Vec<Phase2Undo> = Vec::with_capacity(staged.len());

    let cleanup_remaining = |from_idx: usize| {
        for (rem_tmp, _, _) in &staged[from_idx..] {
            let _ = fs::remove_file(rem_tmp);
        }
    };

    for (idx, (tmp_path, dst_path, name)) in staged.iter().enumerate() {
        let current_backup = match lstat_safe(dst_path) {
            Some(st) if st.file_type().is_symlink() => {
                cleanup_remaining(idx);
                rollback_phase2(undo);
                return Err(format!(
                    "Refusing to overwrite symlinked staged local rule {}",
                    dst_path.display()
                ));
            }
            Some(st) if st.is_file() => {
                match backup_existing_rule_target(rules_dir, dst_path, name, existing_names) {
                    Ok(pair) => Some(pair),
                    Err(err) => {
                        cleanup_remaining(idx);
                        rollback_phase2(undo);
                        return Err(err);
                    }
                }
            }
            _ => None,
        };

        if let Err(e) = fs::rename(tmp_path, dst_path) {
            cleanup_remaining(idx);
            if let Some((backup, target)) = current_backup {
                let _ = fs::rename(backup, target);
            }
            rollback_phase2(undo);
            return Err(format!(
                "Failed to replace staged local rule {}: {e}",
                dst_path.display()
            ));
        }

        if let Some((backup, target)) = current_backup {
            undo.push(Phase2Undo::Restore { backup, target });
        } else {
            undo.push(Phase2Undo::Remove(dst_path.clone()));
        }
        restored.push(name.clone());
        written_paths.push(dst_path.clone());
    }

    for step in undo {
        if let Phase2Undo::Restore { backup, .. } = step {
            let _ = fs::remove_file(backup);
        }
    }
    Ok((restored, written_paths))
}

fn write_staged_rule_temp(rules_dir: &Path, file: &PreservedLocalRule) -> Result<PathBuf, String> {
    let tmp_path = rules_dir.join(format!(
        ".agy-refresh-{}-{}",
        std::process::id(),
        random_hex_bytes(8)
    ));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(if file.mode == 0 {
            0o600
        } else {
            file.mode & 0o777
        });
    }
    let mut fh = opts.open(&tmp_path).map_err(|e| {
        format!(
            "Failed to stage local rule {}: {e}",
            rules_dir.join(&file.name).display()
        )
    })?;
    if let Err(e) = fh.write_all(&file.content) {
        drop(fh);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed to stage local rule {}: {e}",
            rules_dir.join(&file.name).display()
        ));
    }
    #[cfg(unix)]
    if file.mode != 0 {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = fh.set_permissions(fs::Permissions::from_mode(file.mode & 0o777)) {
            drop(fh);
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "Failed to set permissions on staged local rule {}: {e}",
                rules_dir.join(&file.name).display()
            ));
        }
    }
    Ok(tmp_path)
}

/// Replaces staged `rules/*.local.md` files with `latest` after a pre-swap refresh.
///
/// Writes every replacement rule to a hidden temporary file in `stage_dir/rules` before
/// transactionally moving files into place (rolling back earlier moves on rename failure) and
/// removing obsolete copies, so any validation, write, or rename failure leaves the previous
/// complete staged snapshot intact on disk.
pub(crate) fn refresh_staged_local_rules(
    stage_dir: &Path,
    latest: &[PreservedLocalRule],
) -> Result<Vec<String>, String> {
    let rules_dir = stage_dir.join("rules");
    if lstat_safe(&rules_dir).is_some_and(|st| st.file_type().is_symlink()) {
        return Err(format!(
            "Refusing to refresh local rules in symlinked directory {}",
            rules_dir.display()
        ));
    }
    for file in latest {
        if !is_valid_local_name(&file.name) {
            return Err(format!(
                "Refusing to restore local rule with unsafe filename: {}",
                file.name
            ));
        }
    }

    let mut existing_names = Vec::new();
    match fs::read_dir(&rules_dir) {
        Ok(entries) => {
            for entry_res in entries {
                let entry = entry_res.map_err(|e| {
                    format!(
                        "Failed to list staged rules dir {}: {e}",
                        rules_dir.display()
                    )
                })?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_valid_local_name(&name) {
                    existing_names.push(name);
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "Failed to read staged rules dir {}: {e}",
                rules_dir.display()
            ));
        }
    }

    if latest.is_empty() && existing_names.is_empty() {
        return Ok(Vec::new());
    }
    if !latest.is_empty() {
        fs::create_dir_all(&rules_dir)
            .map_err(|e| format!("Failed to create rules dir {}: {e}", rules_dir.display()))?;
    }

    // Phase 1: write all replacement rules to hidden temporary files before mutating any existing
    // staged copy.
    let mut staged: Vec<(PathBuf, PathBuf, String)> = Vec::with_capacity(latest.len());
    for file in latest {
        match write_staged_rule_temp(&rules_dir, file) {
            Ok(tmp_path) => staged.push((tmp_path, rules_dir.join(&file.name), file.name.clone())),
            Err(err) => {
                for (tmp, _, _) in staged {
                    let _ = fs::remove_file(tmp);
                }
                return Err(err);
            }
        }
    }

    // Phase 2: transactionally move each staged temporary file into its target filename, rolling
    // back already-replaced and newly created targets if any later rename fails.
    let (restored, written_paths) = commit_staged_rule_temps(&rules_dir, &staged, &existing_names)?;

    // Phase 3: remove previously staged `*.local.md` files that are no longer in `latest`.
    for old_name in existing_names {
        if latest.iter().any(|f| f.name == old_name) {
            continue;
        }
        let old_path = rules_dir.join(&old_name);
        // Every newly staged file was created with `create_new(true)`. Checking platform file
        // identity (`(dev, ino)` on Unix; canonical on-disk path via `GetFinalPathNameByHandleW`
        // on Windows) protects newly written rules on case-insensitive volumes while still
        // removing obsolete case-variant files on case-sensitive directories.
        if is_same_file_as_any(&old_path, &written_paths) {
            continue;
        }
        if let Err(e) = fs::remove_file(&old_path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!(
                "Failed to remove obsolete staged local rule {}: {e}",
                old_path.display()
            ));
        }
    }
    Ok(restored)
}

pub fn restore_local_rule_files(
    plugin_dir: &Path,
    preserved: &[PreservedLocalRule],
) -> Result<(Vec<String>, Vec<String>), String> {
    let (mut restored, mut kept) = (Vec::new(), Vec::new());
    if preserved.is_empty() {
        return Ok((restored, kept));
    }
    let rules_dir = plugin_dir.join("rules");
    if lstat_safe(&rules_dir).is_some_and(|st| st.file_type().is_symlink()) {
        return Err(format!(
            "Refusing to restore local rules into symlinked directory {}",
            rules_dir.display()
        ));
    }
    fs::create_dir_all(&rules_dir)
        .map_err(|e| format!("Failed to create rules dir {}: {e}", rules_dir.display()))?;
    for file in preserved {
        if !is_valid_local_name(&file.name) {
            return Err(format!(
                "Refusing to restore local rule with unsafe filename: {}",
                file.name
            ));
        }
        let dst = rules_dir.join(&file.name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(if file.mode == 0 {
                0o600
            } else {
                file.mode & 0o777
            });
        }
        let mut fh = match opts.open(&dst) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                kept.push(file.name.clone());
                continue;
            }
            Err(e) => {
                return Err(format!(
                    "Failed to restore local rule {}: {e}",
                    dst.display()
                ));
            }
        };
        if let Err(e) = fh.write_all(&file.content) {
            drop(fh);
            let _ = fs::remove_file(&dst);
            return Err(format!(
                "Failed to restore local rule {}: {e}",
                dst.display()
            ));
        }
        #[cfg(unix)]
        if file.mode != 0 {
            use std::os::unix::fs::PermissionsExt;
            let _ = fh.set_permissions(fs::Permissions::from_mode(file.mode & 0o777));
        }
        restored.push(file.name.clone());
    }
    Ok((restored, kept))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{PreservedLocalRule, refresh_staged_local_rules, restore_local_rule_files};

    fn rule(name: &str, body: &[u8]) -> PreservedLocalRule {
        PreservedLocalRule {
            name: name.to_owned(),
            content: body.to_vec(),
            mode: 0o644,
        }
    }

    #[test]
    fn refresh_staged_local_rules_keeps_existing_snapshot_when_refresh_fails()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let stage = tmp.path();
        let initial = vec![rule("A.local.md", b"# rule A v1\n")];
        let (restored, _) = restore_local_rule_files(stage, &initial)?;
        assert_eq!(restored, vec!["A.local.md"]);

        // Invalid filename fails before touching existing staged files.
        let invalid = vec![
            rule("A.local.md", b"# rule A v2\n"),
            rule("../escape.local.md", b"# bad\n"),
        ];
        assert!(refresh_staged_local_rules(stage, &invalid).is_err());
        assert_eq!(
            fs::read(stage.join("rules/A.local.md"))?,
            b"# rule A v1\n",
            "existing staged rule must remain untouched on validation failure"
        );

        // Obstructing target B.local.md with a directory forces a mid-Phase-2 rename failure;
        // earlier replacements (A.local.md) must roll back to their exact v1 bytes (even when an
        // earlier-sorting hard link shares A.local.md's inode), newly created files
        // (AA_NEW.local.md) must be removed, and no stray temp/backup files may remain.
        fs::hard_link(
            stage.join("rules/A.local.md"),
            stage.join("rules/0_alias.local.md"),
        )?;
        fs::create_dir_all(stage.join("rules/B.local.md"))?;
        let obstructed = vec![
            rule("A.local.md", b"# rule A v2\n"),
            rule("AA_NEW.local.md", b"# rule AA new\n"),
            rule("B.local.md", b"# rule B\n"),
        ];
        assert!(refresh_staged_local_rules(stage, &obstructed).is_err());
        assert_eq!(
            fs::read(stage.join("rules/A.local.md"))?,
            b"# rule A v1\n",
            "A.local.md must roll back to its original v1 bytes after a later rename failure"
        );
        assert_eq!(
            fs::read(stage.join("rules/0_alias.local.md"))?,
            b"# rule A v1\n",
            "hard-linked sibling must remain intact on rollback"
        );
        assert!(
            !stage.join("rules/AA_NEW.local.md").exists(),
            "newly created rule before the failed rename must be removed on rollback"
        );
        for entry in fs::read_dir(stage.join("rules"))? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            assert!(
                !name.contains(".agy-refresh-"),
                "failed refresh must clean up temp/backup file {name}"
            );
        }
        fs::remove_file(stage.join("rules/0_alias.local.md"))?;
        fs::remove_dir(stage.join("rules/B.local.md"))?;

        // Unix write-failure probe: read-only rules/ dir makes temp-file creation fail while
        // preserving the prior complete staged snapshot (`A.local.md`). Skip when running as root
        // because CAP_DAC_OVERRIDE bypasses `0o555` directory permissions.
        #[cfg(unix)]
        if !rustix::process::geteuid().is_root() {
            use std::os::unix::fs::PermissionsExt;
            let rules_dir = stage.join("rules");
            let prev_a = fs::read(rules_dir.join("A.local.md"))?;
            fs::set_permissions(&rules_dir, fs::Permissions::from_mode(0o555))?;
            let ro_res = refresh_staged_local_rules(
                stage,
                &[
                    rule("A.local.md", b"# rule A v3\n"),
                    rule("C.local.md", b"# rule C\n"),
                ],
            );
            fs::set_permissions(&rules_dir, fs::Permissions::from_mode(0o755))?;
            assert!(
                ro_res.is_err(),
                "read-only rules/ dir should fail staged refresh"
            );
            assert_eq!(
                fs::read(rules_dir.join("A.local.md"))?,
                prev_a,
                "previous staged A.local.md must remain intact after write failure"
            );
        }

        // Control: successful refresh replaces A, adds B, and removes obsolete C.
        fs::write(stage.join("rules/C.local.md"), b"# obsolete\n")?;
        let ok = refresh_staged_local_rules(
            stage,
            &[
                rule("A.local.md", b"# rule A final\n"),
                rule("B.local.md", b"# rule B final\n"),
            ],
        )?;
        assert_eq!(ok, vec!["A.local.md", "B.local.md"]);
        assert_eq!(
            fs::read(stage.join("rules/A.local.md"))?,
            b"# rule A final\n"
        );
        assert_eq!(
            fs::read(stage.join("rules/B.local.md"))?,
            b"# rule B final\n"
        );
        assert!(!stage.join("rules/C.local.md").exists());

        // Non-ASCII and ASCII case-variant replacements must preserve the newly staged rule on
        // case-insensitive volumes while removing obsolete distinct case-variant files on
        // case-sensitive directories.
        let case_stage = tempfile::TempDir::new()?;
        let case_rules = case_stage.path().join("rules");
        fs::create_dir_all(&case_rules)?;
        fs::write(case_rules.join(".case-probe"), b"probe")?;
        let case_sensitive = !case_rules.join(".CASE-PROBE").exists();
        fs::remove_file(case_rules.join(".case-probe"))?;

        let _ = restore_local_rule_files(
            case_stage.path(),
            &[
                rule("a.local.md", b"# lower ascii\n"),
                rule("caf\u{00e9}.local.md", b"# lower\n"),
            ],
        )?;
        let variant_ok = refresh_staged_local_rules(
            case_stage.path(),
            &[
                rule("A.local.md", b"# upper ascii\n"),
                rule("CAF\u{00c9}.local.md", b"# upper\n"),
            ],
        )?;
        assert_eq!(variant_ok, vec!["A.local.md", "CAF\u{00c9}.local.md"]);
        assert_eq!(
            fs::read(case_rules.join("A.local.md"))?,
            b"# upper ascii\n",
            "newly staged ASCII case-variant rule must survive obsolete cleanup"
        );
        assert_eq!(
            fs::read(case_rules.join("CAF\u{00c9}.local.md"))?,
            b"# upper\n",
            "newly staged non-ASCII case-variant rule must survive obsolete cleanup"
        );
        if case_sensitive {
            assert!(
                !case_rules.join("a.local.md").exists(),
                "obsolete ASCII case-variant file must be removed on case-sensitive dirs"
            );
            assert!(
                !case_rules.join("caf\u{00e9}.local.md").exists(),
                "obsolete non-ASCII case-variant file must be removed on case-sensitive dirs"
            );
        }
        Ok(())
    }
}
