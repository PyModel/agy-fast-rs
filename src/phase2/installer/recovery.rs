//! Recovery from interrupted, parallel and damaged installs.
//!
//! An install replaces the plugin directory with two renames, so a killed process can leave a
//! stage, a backup or no plugin at all. The update lock keeps installs, uninstalls and updates
//! apart, which also makes every leftover that is found under the lock an abandoned one.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use super::super::updater::{self, UpdateLockGuard};
use super::{
    PLUGIN_NAME, RUNTIME_FILES, config, is_owned_by_current_user, lstat_safe, native_binary_path,
};

/// Longer than a live install can take, because each of its steps has a limit of its own. The
/// system releases the lock of a dead process, so only a stopped process uses up this time.
const LOCK_WAIT: Duration = Duration::from_secs(300);
const LOCK_POLL: Duration = Duration::from_millis(50);

/// Waits for other installs and updates of the plugin at `dst`.
///
/// `None` means that no lock is available, for example because the cache directory is not
/// writable. The plugin does not need that directory, so the caller continues without the lock.
pub(super) fn lock_plugin(dst: &Path, quiet: bool) -> Option<UpdateLockGuard> {
    if !config::get_home_dir().is_absolute() {
        return None;
    }
    let path = updater::get_updater_paths(&updater::current_env(), Some(dst)).lock_file;
    let deadline = Instant::now() + LOCK_WAIT;
    let mut told = quiet;
    loop {
        match updater::acquire_lock(&path) {
            Ok(Some(guard)) => return Some(guard),
            Err(_) => return None,
            // An unusable lock file reads as a held lock, and only a file can be held.
            Ok(None) if !path.is_file() => return None,
            Ok(None) if Instant::now() >= deadline => {
                if !quiet {
                    eprintln!(
                        "Warning: another agy-fast install or update still holds {}; continuing without the lock.",
                        path.display()
                    );
                }
                return None;
            }
            Ok(None) => {
                if !told {
                    eprintln!("Waiting for another agy-fast install or update to finish...");
                    told = true;
                }
                std::thread::sleep(LOCK_POLL);
            }
        }
    }
}

/// Directories beside `dst` that an interrupted install left there.
fn leftovers(dst: &Path) -> Vec<PathBuf> {
    let (Some(parent), Some(base)) = (dst.parent(), dst.file_name()) else {
        return Vec::new();
    };
    let base = base.to_string_lossy();
    let mut prefixes = vec![format!(".{base}.agy-"), format!("..{base}.agy-")];
    if base == PLUGIN_NAME {
        // The stage name of releases up to v0.8.2.
        prefixes.push(".agy-fast-stage-".to_owned());
    }
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            prefixes.iter().any(|p| name.starts_with(p.as_str()))
        })
        .map(|e| e.path())
        .filter(|p| {
            lstat_safe(p).is_some_and(|m| {
                m.is_dir() && !m.file_type().is_symlink() && is_owned_by_current_user(&m)
            })
        })
        .collect()
}

/// Puts the newest backup back when an interrupted install left no plugin, so that its local
/// rules survive, and then removes the other leftovers.
///
/// Without the lock a leftover can belong to an install that still runs, hence the guard.
pub(super) fn clean_up_interrupted_install(_lock: &UpdateLockGuard, dst: &Path, quiet: bool) {
    let mut found = leftovers(dst);
    if lstat_safe(dst).is_none() {
        let is_plugin = |p: &Path| {
            p.to_string_lossy().contains(".agy-backup-")
                && config::read_json_safe(&p.join("plugin.json"))
                    .is_some_and(|m| m.get("name").and_then(|n| n.as_str()) == Some(PLUGIN_NAME))
        };
        let modified = |p: &Path| {
            fs::metadata(p)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH)
        };
        let newest_backup = (0..found.len())
            .filter(|&i| is_plugin(&found[i]))
            .max_by_key(|&i| modified(&found[i]));
        if let Some(i) = newest_backup
            && fs::rename(&found[i], dst).is_ok()
        {
            found.swap_remove(i);
            if !quiet {
                println!("Recovered the previous plugin after an interrupted install.");
            }
        }
    }
    for path in found {
        let _ = delete_plugin_tree(&path);
    }
}

/// Deletes a plugin directory that is out of use.
///
/// Windows does not delete a program that runs, and `uninstall` runs from the directory that it
/// removes. It does rename one, so the program moves to the temporary directory. The next install
/// or uninstall deletes it there.
pub(super) fn delete_plugin_tree(dir: &Path) -> io::Result<()> {
    let result = fs::remove_dir_all(dir);
    #[cfg(windows)]
    if result.is_err() {
        let parked = std::env::temp_dir().join(format!(
            "{PARKED_PREFIX}{}-{}.exe",
            std::process::id(),
            super::now_epoch_ms()
        ));
        if fs::rename(native_binary_path(dir), parked).is_ok() {
            return fs::remove_dir_all(dir);
        }
    }
    result
}

#[cfg(windows)]
const PARKED_PREFIX: &str = "agy-fast-removed-";

/// Deletes the programs that earlier removals moved to the temporary directory.
#[cfg(windows)]
pub(super) fn delete_parked_programs() {
    for entry in fs::read_dir(std::env::temp_dir())
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(PARKED_PREFIX) && name.ends_with(".exe") {
            // This fails while the program still runs, so a later call deletes it.
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Removes what interrupted installs left beside `dst`.
pub(super) fn remove_leftovers(_lock: &UpdateLockGuard, dst: &Path) {
    for path in leftovers(dst) {
        let _ = delete_plugin_tree(&path);
    }
}

/// Whether an installed bundle can have a top-level entry with this name.
pub(super) fn is_bundle_entry(name: &str) -> bool {
    ["bin", "skills", "scripts", ".DS_Store"].contains(&name)
        || RUNTIME_FILES
            .iter()
            .any(|f| f.split('/').next() == Some(name))
}

/// Whether `dir` is a plugin bundle whose `plugin.json` was lost, cut or has no name, which every
/// repair must be able to replace. A manifest with a name belongs to the plugin that it names.
///
/// The directory must hold a plugin binary or hook file and nothing that a bundle does not have,
/// so a directory with foreign content never qualifies.
pub(super) fn is_damaged_bundle(dir: &Path) -> bool {
    let manifest = config::read_json_safe(&dir.join("plugin.json"));
    if manifest.is_some_and(|m| m.get("name").is_some_and(Value::is_string)) {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let only_bundle_entries = entries
        .into_iter()
        .all(|e| e.is_ok_and(|e| is_bundle_entry(&e.file_name().to_string_lossy())));
    let has_binary = lstat_safe(&native_binary_path(dir)).is_some_and(|m| m.is_file());
    let has_hooks = config::read_json_safe(&dir.join("hooks.json"))
        .is_some_and(|h| h.contains_key("agy-fast-snapshot"));
    only_bundle_entries && (has_binary || has_hooks)
}

/// Refuses a global install, update or uninstall without a usable home directory, which would
/// otherwise act on `.gemini` in the current directory.
pub(super) fn require_home() -> Result<(), String> {
    let home = config::get_home_dir();
    if home.is_absolute() {
        return Ok(());
    }
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    Err(format!(
        "Cannot find your home directory: {name} is not set to an absolute path (found '{}'). Set {name} and run the command again, or use --project or --target.",
        home.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn bundle(dir: &Path) -> std::io::Result<()> {
        fs::create_dir_all(dir.join("bin"))?;
        fs::create_dir_all(dir.join("rules"))?;
        fs::write(native_binary_path(dir), "binary")?;
        fs::write(dir.join("plugin.json"), r#"{"name":"agy-fast"}"#)
    }

    #[test]
    fn only_a_pure_bundle_without_a_manifest_counts_as_damaged() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("agy-fast");
        bundle(&dir)?;
        assert!(
            !is_damaged_bundle(&dir),
            "a readable manifest decides alone"
        );
        fs::write(dir.join("plugin.json"), r#"{"name":"agy-f"#)?;
        assert!(is_damaged_bundle(&dir), "cut manifest");
        fs::remove_file(dir.join("plugin.json"))?;
        assert!(is_damaged_bundle(&dir), "missing manifest");
        fs::write(dir.join("notes.txt"), "mine")?;
        assert!(
            !is_damaged_bundle(&dir),
            "a foreign file protects the directory"
        );

        let foreign = tmp.path().join("foreign");
        fs::create_dir_all(foreign.join("rules"))?;
        fs::write(foreign.join("README.md"), "mine")?;
        assert!(!is_damaged_bundle(&foreign), "no plugin binary or hooks");
        Ok(())
    }

    #[test]
    fn cleanup_restores_the_plugin_and_removes_only_its_own_leftovers() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let dst = tmp.path().join("agy-fast");
        let backup = tmp.path().join(".agy-fast.agy-backup-1-aa");
        bundle(&backup)?;
        fs::write(backup.join("rules").join("mine.local.md"), "my rule")?;
        let gone = [
            ".agy-fast-stage-x1",
            ".agy-fast.agy-stage-x2",
            ".agy-fast.agy-trash-1-2-3",
            "..agy-fast.agy-backup-1-aa.agy-trash-1-2-3",
        ];
        let kept = [".other.agy-backup-1-aa", ".agy-fast-notes", "other-plugin"];
        for name in gone.iter().chain(&kept) {
            fs::create_dir_all(tmp.path().join(name).join("bin"))?;
        }
        let lock = updater::acquire_lock(&tmp.path().join("cache").join("update.lock"))?
            .ok_or("a new lock file is free")?;
        clean_up_interrupted_install(&lock, &dst, true);
        assert_eq!(
            fs::read_to_string(dst.join("rules").join("mine.local.md"))?,
            "my rule"
        );
        for name in gone {
            assert!(!tmp.path().join(name).exists(), "{name} must go");
        }
        for name in kept {
            assert!(tmp.path().join(name).exists(), "{name} is not ours");
        }
        Ok(())
    }
}
