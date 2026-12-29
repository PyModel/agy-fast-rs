//! Recovery from interrupted, parallel and damaged installs.
//!
//! An install replaces the plugin directory with two renames, so a killed process can leave a
//! stage, a backup or no plugin at all. The update lock keeps installs, uninstalls and updates
//! apart, which also makes every leftover that is found under the lock an abandoned one.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use super::super::updater::{self, UpdateLockGuard, UpdaterPaths};
use super::install::assert_removable_target;
use super::{
    PLUGIN_NAME, RUNTIME_FILES, config, is_owned_by_current_user, lstat_safe, native_binary_path,
    rules,
};

/// Longer than a live install can take, because each of its steps has a limit of its own. The
/// system releases the lock of a dead process, so only a stopped process uses up this time.
const LOCK_WAIT: Duration = Duration::from_secs(300);
const LOCK_POLL: Duration = Duration::from_millis(50);

/// The locks of a plugin directory.
///
/// An install replaces the directory entry and an update writes to the files behind it. For a link
/// these are two places, and each has its own lock file. With `AGY_FAST_CACHE_DIR` all places have
/// the same one.
pub(super) struct PluginLock {
    held: Vec<(PathBuf, UpdateLockGuard)>,
}

/// The lock files for `dst`, in the order in which every process takes them.
///
/// The files behind a link come first. A global operation holds the lock of its own files when it
/// takes the one of a profile that links to them, so another order could block both.
fn lock_paths(dst: &Path) -> Vec<UpdaterPaths> {
    if !config::get_home_dir().is_absolute() {
        return Vec::new();
    }
    let env = updater::current_env();
    let files = updater::get_updater_paths(&env, Some(dst));
    let entry = updater::entry_updater_paths(&env, dst);
    if files.lock_file == entry.lock_file {
        vec![files]
    } else {
        vec![files, entry]
    }
}

/// Waits for other installs and updates of the plugin at `dst`.
///
/// `Ok(None)` means that no lock is available, for example because the cache directory is not
/// writable. The plugin does not need that directory, so the caller continues without the lock.
///
/// # Errors
///
/// Fails when another process still holds a lock after [`LOCK_WAIT`].
pub(super) fn lock_plugin(dst: &Path, quiet: bool) -> Result<Option<PluginLock>, String> {
    wait_for_locks(lock_paths(dst), LOCK_WAIT, quiet)
}

fn wait_for_locks(
    paths: Vec<UpdaterPaths>,
    wait: Duration,
    quiet: bool,
) -> Result<Option<PluginLock>, String> {
    let mut held = Vec::with_capacity(paths.len());
    for target in paths {
        if let Some(guard) = wait_for_lock(&target, wait, quiet)? {
            held.push((target.lock_file, guard));
        }
    }
    Ok((!held.is_empty()).then_some(PluginLock { held }))
}

fn has_unsafe_lock_ancestor(paths: &UpdaterPaths) -> bool {
    [
        Some(paths.cache_dir.as_path()),
        paths.default_installs_parent(),
        paths.lock_file.parent(),
    ]
    .into_iter()
    .flatten()
    .any(|dir| {
        lstat_safe(dir).is_some_and(|meta| {
            meta.file_type().is_symlink() || !meta.is_dir() || !is_owned_by_current_user(&meta)
        })
    })
}

fn wait_for_lock(
    paths: &UpdaterPaths,
    wait: Duration,
    quiet: bool,
) -> Result<Option<UpdateLockGuard>, String> {
    let deadline = Instant::now() + wait;
    let mut told = quiet;
    loop {
        match updater::acquire_lock_for_paths(paths, &paths.lock_file) {
            Ok(Some(guard)) => return Ok(Some(guard)),
            Err(err) if has_unsafe_lock_ancestor(paths) => return Err(err),
            Err(_) => return Ok(None),
            Ok(None) if Instant::now() >= deadline => {
                return Err(format!(
                    "Another agy-fast install or update still holds {} after {} seconds. End that process, then run the command again.",
                    paths.lock_file.display(),
                    wait.as_secs()
                ));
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

/// Runs `change` on the plugin at `dst` under the locks of that directory.
///
/// `held` has the locks of the caller. A process that waits for its own lock would never
/// continue, so this function takes only the missing ones.
pub(super) fn with_plugin_lock<T>(
    held: Option<&PluginLock>,
    dst: &Path,
    quiet: bool,
    change: impl FnOnce(Option<&PluginLock>) -> Result<T, String>,
) -> Result<T, String> {
    let is_held = |paths: &UpdaterPaths| {
        held.is_some_and(|lock| lock.held.iter().any(|(p, _)| p == &paths.lock_file))
    };
    let mut missing = lock_paths(dst);
    let all = missing.len();
    missing.retain(|path| !is_held(path));
    if missing.is_empty() && all > 0 {
        return change(held);
    }
    change(wait_for_locks(missing, LOCK_WAIT, quiet)?.as_ref())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeftoverKind {
    /// The previous plugin, complete, while its replacement moves into place.
    Backup,
    /// A replacement that is not in place yet, or a directory that is being deleted.
    Partial,
}

/// What an install left when `name` is one of the names that it gives to its own directories
/// beside the plugin directory `base`.
fn leftover_kind(name: &str, base: &str) -> Option<LeftoverKind> {
    let is_number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    // `tempfile` ends a name with six random characters.
    let is_stage = |id: &str| id.len() == 6 && id.bytes().all(|b| b.is_ascii_alphanumeric());
    // The process id and 8 random bytes.
    let is_backup = |id: &str| {
        id.split_once('-').is_some_and(|(pid, random)| {
            is_number(pid) && random.len() == 16 && random.bytes().all(|b| b.is_ascii_hexdigit())
        })
    };
    // The process id, the time and a counter.
    let is_trash = |id: &str| id.split('-').count() == 3 && id.split('-').all(is_number);
    let partial = |ok: bool| ok.then_some(LeftoverKind::Partial);

    if let Some(rest) = name.strip_prefix(&format!("..{base}.agy-backup-")) {
        let (backup, trash) = rest.split_once(".agy-trash-")?;
        return partial(is_backup(backup) && is_trash(trash));
    }
    // The stage name of releases up to v0.8.2.
    if base == PLUGIN_NAME
        && let Some(id) = name.strip_prefix(".agy-fast-stage-")
    {
        return partial(is_stage(id));
    }
    let rest = name.strip_prefix(&format!(".{base}.agy-"))?;
    match rest.split_once('-')? {
        ("backup", id) if is_backup(id) => Some(LeftoverKind::Backup),
        ("stage", id) => partial(is_stage(id)),
        ("trash", id) => partial(is_trash(id)),
        _ => None,
    }
}

struct Leftover {
    path: PathBuf,
    kind: LeftoverKind,
}

/// Directories beside `dst` that an interrupted install left there.
///
/// A name alone does not prove that, so a directory with any content of its own is not one.
fn leftovers(dst: &Path) -> Vec<Leftover> {
    let (Some(parent), Some(base)) = (dst.parent(), dst.file_name()) else {
        return Vec::new();
    };
    let base = base.to_string_lossy();
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let kind = leftover_kind(&e.file_name().to_string_lossy(), &base)?;
            let path = e.path();
            let meta = lstat_safe(&path)?;
            let is_own_dir =
                meta.is_dir() && !meta.file_type().is_symlink() && is_owned_by_current_user(&meta);
            let is_clone_backup =
                kind == LeftoverKind::Backup && updater::is_clean_plugin_git_clone(&path);
            let is_plugin = has_only_bundle_entries(&path)
                || assert_removable_target(&path).is_ok()
                || is_clone_backup;
            (is_own_dir && is_plugin).then_some(Leftover { path, kind })
        })
        .collect()
}

/// The local rules in `dir` that the plugin at `dst` does not have with the same content.
fn unsaved_rules(dir: &Path, dst: &Path) -> Vec<String> {
    let Ok((rules, unreadable)) = rules::snapshot_local_rule_files_checked(dir) else {
        return vec!["rules/ (unreadable)".to_owned()];
    };
    let is_saved = |rule: &rules::PreservedLocalRule| {
        fs::read(dst.join("rules").join(&rule.name)).is_ok_and(|bytes| bytes == rule.content)
    };
    let lost = rules.into_iter().filter(|rule| !is_saved(rule));
    lost.map(|rule| rule.name)
        .chain(unreadable.into_iter().map(|rule| rule.name))
        .collect()
}

/// Puts the newest backup back when an interrupted install left no plugin, so that its local
/// rules survive, and then removes the other leftovers, except one with the only copy of a rule.
///
/// Without the lock a leftover can belong to an install that still runs, hence the guard.
///
/// # Errors
///
/// Fails, and deletes nothing, when the backup does not move back.
pub(super) fn clean_up_interrupted_install(
    _lock: &PluginLock,
    dst: &Path,
    quiet: bool,
) -> Result<(), String> {
    let mut found = leftovers(dst);
    if lstat_safe(dst).is_none() {
        let modified = |p: &Path| {
            fs::metadata(p)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH)
        };
        let newest = (0..found.len())
            .filter(|&i| found[i].kind == LeftoverKind::Backup && is_plugin_bundle(&found[i].path))
            .max_by_key(|&i| modified(&found[i].path));
        if let Some(i) = newest {
            let backup = found.swap_remove(i).path;
            fs::rename(&backup, dst).map_err(|e| {
                format!(
                    "An interrupted install left your plugin in {}, and moving it back to {} failed: {e}. Nothing was deleted. Move it there yourself, or away if you do not need it, then run the command again.",
                    backup.display(),
                    dst.display()
                )
            })?;
            if !quiet {
                println!("Recovered the previous plugin after an interrupted install.");
            }
        }
    }
    for leftover in found {
        let unsaved = unsaved_rules(&leftover.path, dst);
        if unsaved.is_empty() {
            let _ = delete_plugin_tree(&leftover.path).or_else(|_| {
                super::super::native_update::remove_dir_all_clearing_readonly(&leftover.path)
            });
        } else if !quiet {
            eprintln!(
                "Warning: kept {} from an interrupted install, because the plugin does not have its local rules ({}). Copy what you need into the rules directory of the plugin, then delete it.",
                leftover.path.display(),
                unsaved.join(", ")
            );
        }
    }
    #[cfg(windows)]
    delete_parked_siblings(dst);
    Ok(())
}

/// Deletes a plugin directory that is out of use.
///
/// Windows does not delete a program that runs, and `uninstall` runs from the directory that it
/// removes. It does rename one, so the program moves to the temporary directory (or beside `dir`
/// when `%TEMP%` is on another volume). The next install or uninstall deletes it there.
#[cfg(windows)]
static PARKED_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
pub(super) fn park_windows_binary(dir: &Path) -> Option<PathBuf> {
    let bin = native_binary_path(dir);
    let name = format!(
        "{PARKED_PREFIX}{}-{}-{}.exe",
        std::process::id(),
        super::now_epoch_ms(),
        PARKED_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let temp_target = std::env::temp_dir().join(&name);
    match fs::rename(&bin, &temp_target) {
        Ok(()) => Some(temp_target),
        Err(err)
            if err.kind() == io::ErrorKind::CrossesDevices || err.raw_os_error() == Some(17) =>
        {
            // When the plugin lives on a different drive than %TEMP%, park beside `dir` on the
            // same volume so `dir` can still be renamed out of the way.
            let sibling = dir.parent()?.join(format!(".{name}"));
            fs::rename(&bin, &sibling).ok().map(|()| sibling)
        }
        Err(_) => None,
    }
}

#[cfg(windows)]
fn delete_parked_siblings(dst: &Path) {
    let Some(parent) = dst.parent() else {
        return;
    };
    let prefix = format!(".{PARKED_PREFIX}");
    for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(&prefix) || !name.ends_with(".exe") {
            continue;
        }
        let path = entry.path();
        if let Some(meta) = lstat_safe(&path)
            && meta.is_file()
            && !meta.file_type().is_symlink()
            && is_owned_by_current_user(&meta)
        {
            let _ = fs::remove_file(&path);
        }
    }
}

pub(super) fn delete_plugin_tree(dir: &Path) -> io::Result<()> {
    let result = fs::remove_dir_all(dir);
    #[cfg(windows)]
    if result.is_err() {
        let _ = park_windows_binary(dir);
        let mut last = fs::remove_dir_all(dir);
        for delay_ms in [25u64, 50, 100, 200] {
            if last.is_ok() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            last = fs::remove_dir_all(dir);
        }
        return last;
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
pub(super) fn remove_leftovers(_lock: &PluginLock, dst: &Path) {
    for leftover in leftovers(dst) {
        let _ = delete_plugin_tree(&leftover.path).or_else(|_| {
            super::super::native_update::remove_dir_all_clearing_readonly(&leftover.path)
        });
    }
    #[cfg(windows)]
    delete_parked_siblings(dst);
}

/// Whether an installed bundle can have a top-level entry with this name.
pub(super) fn is_bundle_entry(name: &str) -> bool {
    ["bin", "skills", "scripts", ".DS_Store"].contains(&name)
        || RUNTIME_FILES
            .iter()
            .any(|f| f.split('/').next() == Some(name))
}

fn has_only_bundle_entries(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .into_iter()
            .all(|e| e.is_ok_and(|e| is_bundle_entry(&e.file_name().to_string_lossy())))
    })
}

fn manifest_name(dir: &Path) -> Option<String> {
    let manifest = config::read_json_safe(&dir.join("plugin.json"))?;
    manifest.get("name")?.as_str().map(str::to_owned)
}

/// Whether `dir` is a plugin that an install made, complete or damaged.
fn is_plugin_bundle(dir: &Path) -> bool {
    manifest_name(dir).as_deref() == Some(PLUGIN_NAME) || is_damaged_bundle(dir)
}

/// Whether `dir` is a plugin bundle whose `plugin.json` was lost, cut or has no name, which every
/// repair must be able to replace. A manifest with a name belongs to the plugin that it names.
///
/// The directory must hold a plugin binary or hook file and nothing that a bundle does not have,
/// so a directory with foreign content never qualifies.
pub(super) fn is_damaged_bundle(dir: &Path) -> bool {
    if manifest_name(dir).is_some() || !has_only_bundle_entries(dir) {
        return false;
    }
    let has_binary = lstat_safe(&native_binary_path(dir)).is_some_and(|m| m.is_file());
    let has_hooks = config::read_json_safe(&dir.join("hooks.json"))
        .is_some_and(|h| h.contains_key("agy-fast-snapshot"));
    has_binary || has_hooks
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

    fn test_updater_paths(dir: &Path) -> UpdaterPaths {
        let cache = dir.join("cache");
        UpdaterPaths {
            state_file: cache.join("update-state.json"),
            config_file: cache.join("config.json"),
            lock_file: cache.join("update.lock"),
            cache_dir: cache,
        }
    }

    fn free_lock(dir: &Path) -> Result<PluginLock, Box<dyn std::error::Error>> {
        let paths = test_updater_paths(dir);
        Ok(wait_for_locks(vec![paths], Duration::ZERO, true)?.ok_or("a new lock file is free")?)
    }

    #[test]
    fn a_lock_that_stays_held_is_an_error_and_an_unusable_one_is_not() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let held = free_lock(tmp.path())?;
        let paths = test_updater_paths(tmp.path());
        let error = wait_for_lock(&paths, Duration::from_millis(120), true)
            .err()
            .ok_or("a held lock must stop the operation")?;
        assert!(error.contains("End that process"), "{error}");
        drop(held);
        assert!(wait_for_lock(&paths, Duration::ZERO, true)?.is_some());

        fs::remove_file(&paths.lock_file)?;
        fs::create_dir(&paths.lock_file)?;
        assert!(
            wait_for_lock(&paths, Duration::from_secs(600), true)?.is_none(),
            "a directory is no lock, so nothing can hold it"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn installer_lock_tightens_default_installs_parent_and_leaves_custom_cache_parent() -> TestResult
    {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let home = root.join("home");
        let plugin = root.join("custom-plugin");
        fs::create_dir_all(&plugin)?;

        let mut env = updater::EnvMap::new();
        let home_str = home.to_string_lossy().into_owned();
        env.insert("HOME".into(), home_str.clone());
        env.insert("USERPROFILE".into(), home_str);

        let default_paths = updater::get_updater_paths(&env, Some(&plugin));
        let default_entry = updater::entry_updater_paths(&env, &plugin);
        assert!(default_paths.default_installs_parent().is_some());
        assert!(default_entry.default_installs_parent().is_some());

        let installs = home.join(".gemini/cache/agy-fast/installs");
        fs::create_dir_all(&installs)?;
        fs::set_permissions(&installs, fs::Permissions::from_mode(0o755))?;
        let guard = wait_for_lock(&default_paths, Duration::ZERO, true)?
            .ok_or("default lock should acquire")?;
        drop(guard);
        assert_eq!(
            fs::symlink_metadata(&installs)?.permissions().mode() & 0o777,
            0o700
        );

        let custom_parent = root.join("shared/installs");
        let custom_cache = custom_parent.join("private");
        fs::create_dir_all(&custom_parent)?;
        fs::set_permissions(&custom_parent, fs::Permissions::from_mode(0o755))?;
        env.insert(
            "AGY_FAST_CACHE_DIR".into(),
            custom_cache.to_string_lossy().into_owned(),
        );
        let custom_paths = updater::get_updater_paths(&env, Some(&plugin));
        let custom_entry = updater::entry_updater_paths(&env, &plugin);
        assert!(custom_paths.default_installs_parent().is_none());
        assert!(custom_entry.default_installs_parent().is_none());

        let custom_guard = wait_for_lock(&custom_paths, Duration::ZERO, true)?
            .ok_or("custom lock should acquire")?;
        drop(custom_guard);
        assert_eq!(
            fs::symlink_metadata(&custom_parent)?.permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::symlink_metadata(&custom_cache)?.permissions().mode() & 0o777,
            0o700
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn installer_lock_rejects_symlinked_default_cache_and_installs_ancestors() -> TestResult {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let plugin = root.join("custom-plugin");
        let real_dir = root.join("real-target");
        fs::create_dir_all(&plugin)?;
        fs::create_dir_all(&real_dir)?;

        // Case 1: symlinked default cache dir (`~/.gemini/cache/agy-fast`).
        let cache_home = root.join("home-cache");
        let gemini_cache = cache_home.join(".gemini/cache");
        fs::create_dir_all(&gemini_cache)?;
        symlink(&real_dir, gemini_cache.join("agy-fast"))?;
        let mut cache_env = updater::EnvMap::new();
        let cache_home_str = cache_home.to_string_lossy().into_owned();
        cache_env.insert("HOME".into(), cache_home_str.clone());
        cache_env.insert("USERPROFILE".into(), cache_home_str);
        let cache_paths = updater::get_updater_paths(&cache_env, Some(&plugin));
        assert!(wait_for_lock(&cache_paths, Duration::ZERO, true).is_err());

        // Case 2: symlinked default `installs/` parent (`~/.gemini/cache/agy-fast/installs`).
        let installs_home = root.join("home-installs");
        let agy_cache = installs_home.join(".gemini/cache/agy-fast");
        fs::create_dir_all(&agy_cache)?;
        symlink(&real_dir, agy_cache.join("installs"))?;
        let mut installs_env = updater::EnvMap::new();
        let installs_home_str = installs_home.to_string_lossy().into_owned();
        installs_env.insert("HOME".into(), installs_home_str.clone());
        installs_env.insert("USERPROFILE".into(), installs_home_str);
        let installs_paths = updater::get_updater_paths(&installs_env, Some(&plugin));
        assert!(wait_for_lock(&installs_paths, Duration::ZERO, true).is_err());
        Ok(())
    }

    #[test]
    fn a_damaged_backup_keeps_its_local_rules() -> TestResult {
        for manifest in [None, Some(r#"{"name":"agy-f"#), Some("{}")] {
            let tmp = tempfile::tempdir()?;
            let dst = tmp.path().join("agy-fast");
            let backup = tmp.path().join(".agy-fast.agy-backup-1-00aa11bb22cc33dd");
            bundle(&backup)?;
            fs::write(backup.join("rules").join("mine.local.md"), "my rule")?;
            fs::remove_file(backup.join("plugin.json"))?;
            if let Some(text) = manifest {
                fs::write(backup.join("plugin.json"), text)?;
            }
            clean_up_interrupted_install(&free_lock(tmp.path())?, &dst, true)?;
            let rule = dst.join("rules").join("mine.local.md");
            assert_eq!(fs::read_to_string(rule)?, "my rule", "{manifest:?}");
        }
        Ok(())
    }

    #[test]
    fn a_backup_without_a_program_is_kept_while_there_is_no_plugin() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let dst = tmp.path().join("agy-fast");
        let rules = tmp
            .path()
            .join(".agy-fast.agy-backup-1-00aa11bb22cc33dd")
            .join("rules");
        fs::create_dir_all(&rules)?;
        fs::write(rules.join("mine.local.md"), "my rule")?;
        clean_up_interrupted_install(&free_lock(tmp.path())?, &dst, true)?;
        assert!(rules.join("mine.local.md").exists());
        assert!(!dst.exists());
        Ok(())
    }

    #[test]
    fn a_leftover_with_the_only_copy_of_a_rule_is_kept() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let dst = tmp.path().join("agy-fast");
        bundle(&dst)?;
        let rule = |dir: &Path| dir.join("rules").join("mine.local.md");
        let leftovers = [
            ".agy-fast.agy-backup-1-00aa11bb22cc33dd",
            ".agy-fast.agy-stage-xY2zz9",
        ]
        .map(|name| tmp.path().join(name));
        for dir in &leftovers {
            bundle(dir)?;
            fs::write(rule(dir), "my rule")?;
        }
        clean_up_interrupted_install(&free_lock(tmp.path())?, &dst, true)?;
        fs::write(rule(&dst), "another rule")?;
        clean_up_interrupted_install(&free_lock(tmp.path())?, &dst, true)?;
        for dir in &leftovers {
            assert_eq!(fs::read_to_string(rule(dir))?, "my rule");
        }
        fs::write(rule(&dst), "my rule")?;
        clean_up_interrupted_install(&free_lock(tmp.path())?, &dst, true)?;
        for dir in &leftovers {
            assert!(!dir.exists(), "{} has nothing of its own", dir.display());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_backup_that_does_not_move_back_stops_the_install() -> TestResult {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let plugins = tmp.path().join("plugins");
        let backup = plugins.join(".agy-fast.agy-backup-1-00aa11bb22cc33dd");
        bundle(&backup)?;
        fs::create_dir_all(plugins.join(".agy-fast.agy-stage-xY2zz9"))?;
        let lock = free_lock(tmp.path())?;
        fs::set_permissions(&plugins, fs::Permissions::from_mode(0o555))?;
        let result = clean_up_interrupted_install(&lock, &plugins.join("agy-fast"), true);
        fs::set_permissions(&plugins, fs::Permissions::from_mode(0o755))?;
        let Err(error) = result else {
            // Permissions do not stop the superuser.
            assert!(plugins.join("agy-fast").exists());
            return Ok(());
        };
        assert!(error.contains("Nothing was deleted"), "{error}");
        assert!(backup.join("plugin.json").exists());
        assert!(plugins.join(".agy-fast.agy-stage-xY2zz9").exists());
        Ok(())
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
        let backup = tmp.path().join(".agy-fast.agy-backup-1-00aa11bb22cc33dd");
        bundle(&backup)?;
        fs::write(backup.join("rules").join("mine.local.md"), "my rule")?;
        let gone = [
            ".agy-fast-stage-xY1zz9",
            ".agy-fast.agy-stage-xY2zz9",
            ".agy-fast.agy-trash-1-2-3",
            "..agy-fast.agy-backup-1-00aa11bb22cc33dd.agy-trash-1-2-3",
        ];
        let kept = [
            ".other.agy-backup-1-aa",
            ".agy-fast-notes",
            ".agy-fast.agy-notes",
            ".agy-fast.agy-stage-my notes",
            ".agy-fast.agy-stage-mine",
            ".agy-fast.agy-backup-old",
            ".agy-fast.agy-trash-2026-12",
            "other-plugin",
        ];
        for name in gone.iter().chain(&kept) {
            fs::create_dir_all(tmp.path().join(name).join("bin"))?;
        }
        // The name of a leftover with the content of a person.
        for name in [".agy-fast.agy-stage-xY3zz9", ".agy-fast.agy-trash-4-5-6"] {
            fs::create_dir_all(tmp.path().join(name).join("src"))?;
            fs::write(tmp.path().join(name).join("Cargo.toml"), "mine")?;
        }
        clean_up_interrupted_install(&free_lock(tmp.path())?, &dst, true)?;
        for name in [".agy-fast.agy-stage-xY3zz9", ".agy-fast.agy-trash-4-5-6"] {
            assert!(tmp.path().join(name).join("Cargo.toml").exists(), "{name}");
        }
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
