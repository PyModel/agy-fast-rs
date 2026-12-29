//! Flat `rules/*.local.md` preservation, fail-closed snapshotting, staged refresh, and restore.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use super::super::{MAX_LOCAL_RULE_BYTES, lstat_safe};
use crate::utils::fs_utils::read_regular_file_nofollow_bounded;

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

/// Replaces any staged `rules/*.local.md` files with `latest` after a pre-swap refresh.
pub(crate) fn refresh_staged_local_rules(
    stage_dir: &Path,
    latest: &[PreservedLocalRule],
) -> Result<Vec<String>, String> {
    let rules_dir = stage_dir.join("rules");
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
                    fs::remove_file(entry.path()).map_err(|e| {
                        format!(
                            "Failed to refresh staged local rule {}: {e}",
                            entry.path().display()
                        )
                    })?;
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
    let (restored, _) = restore_local_rule_files(stage_dir, latest)?;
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
