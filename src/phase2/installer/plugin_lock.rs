//! The locks of a plugin directory, which keep installs, uninstalls and updates apart.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::super::updater::{self, UpdateLockGuard, UpdaterPaths};
use super::{config, is_owned_by_current_user, lstat_safe};

/// Longer than a live install can take, because each of its steps has a limit of its own. The
/// system releases the lock of a dead process, so only a stopped process uses up this time.
const LOCK_WAIT: Duration = Duration::from_secs(300);
const LOCK_POLL: Duration = Duration::from_millis(50);

/// The locks of a plugin directory.
///
/// An install replaces the directory entry and an update writes to the files behind it. For a link
/// these are two places, and each has its own lock file. With `AGY_FAST_CACHE_DIR` all places have
/// the same one.
///
/// The directory that contains the plugin is locked too, where the system can do that, so that the
/// operation stays alone when someone deletes the cache directory with the lock files.
pub(super) struct PluginLock {
    held: Vec<(PathBuf, UpdateLockGuard)>,
}

impl PluginLock {
    fn holds_file(&self, path: &Path) -> bool {
        self.held.iter().any(|(p, _)| p == path)
    }

    fn holds_dir(&self, dir: &Path) -> bool {
        self.held.iter().any(|(_, guard)| guard.is_lock_of_dir(dir))
    }
}

/// What an operation does with the plugin directory.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    /// Puts a plugin there. This also creates the directory that contains it, because a missing
    /// directory has no lock, and two first installs would run together.
    Install,
    /// Changes or removes a plugin that is there.
    Change,
}

struct LockTarget {
    paths: UpdaterPaths,
    plugins_dir: Option<PathBuf>,
    creates_plugins_dir: bool,
}

/// What to lock for `dst`, in the order in which every process does it.
///
/// The files behind a link come first. A global operation holds the lock of its own files when it
/// takes the one of a profile that links to them, so another order could block both.
fn lock_targets(dst: &Path, operation: Operation) -> Vec<LockTarget> {
    if !config::get_home_dir().is_absolute() {
        return Vec::new();
    }
    Vec::from(lock_targets_in(&updater::current_env(), dst, operation))
}

fn lock_targets_in(env: &updater::EnvMap, dst: &Path, operation: Operation) -> [LockTarget; 2] {
    let files = updater::get_updater_paths(env, Some(dst));
    let entry = updater::entry_updater_paths(env, dst);
    [
        LockTarget {
            plugins_dir: updater::plugins_dir_of(&files, dst),
            paths: files,
            creates_plugins_dir: false,
        },
        LockTarget {
            plugins_dir: updater::entry_plugins_dir_of(&entry, dst),
            paths: entry,
            creates_plugins_dir: operation == Operation::Install,
        },
    ]
}

/// Waits for other installs and updates of the plugin at `dst`.
///
/// `Ok(None)` means that no lock is available, for example on Windows because the cache directory is
/// not writable. The plugin does not need that directory, so the caller continues without the lock.
///
/// # Errors
///
/// Fails when another process still holds a lock after [`LOCK_WAIT`].
pub(super) fn lock_plugin(
    dst: &Path,
    operation: Operation,
    quiet: bool,
) -> Result<Option<PluginLock>, String> {
    wait_for_locks(&lock_targets(dst, operation), None, LOCK_WAIT, quiet)
}

/// Runs `change` on the plugin at `dst` when no other process installs or updates it now.
pub(super) fn with_free_plugin(dst: &Path, change: impl FnOnce()) {
    let targets = lock_targets(dst, Operation::Change);
    if let Ok(_lock) = wait_for_locks(&targets, None, Duration::ZERO, true) {
        change();
    }
}

/// Takes the locks of `targets` that `held` does not have. Returns `None` when it took no lock.
///
/// It takes all of them or none and holds nothing new while it waits, so two processes cannot
/// block each other.
fn wait_for_locks(
    targets: &[LockTarget],
    held: Option<&PluginLock>,
    wait: Duration,
    quiet: bool,
) -> Result<Option<PluginLock>, String> {
    let deadline = Instant::now() + wait;
    let mut told = quiet;
    loop {
        let busy = match try_locks(targets, held)? {
            Ok(new) => return Ok((!new.held.is_empty()).then_some(new)),
            Err(busy) => busy,
        };
        if Instant::now() >= deadline {
            return Err(format!(
                "Another agy-fast install or update still holds {} after {} seconds. End that process, then run the command again.",
                busy.display(),
                wait.as_secs()
            ));
        }
        if !told {
            eprintln!("Waiting for another agy-fast install or update to finish...");
            told = true;
        }
        std::thread::sleep(LOCK_POLL);
    }
}

/// The inner error is the path of a lock that another process holds.
fn try_locks(
    targets: &[LockTarget],
    held: Option<&PluginLock>,
) -> Result<Result<PluginLock, PathBuf>, String> {
    let mut new = PluginLock { held: Vec::new() };
    for LockTarget { paths, .. } in targets {
        let file = &paths.lock_file;
        if new.holds_file(file) || held.is_some_and(|lock| lock.holds_file(file)) {
            continue;
        }
        match updater::acquire_lock_for_paths(paths, file) {
            Ok(Some(guard)) => new.held.push((file.clone(), guard)),
            Ok(None) => return Ok(Err(file.clone())),
            Err(err) if has_unsafe_lock_ancestor(paths) => return Err(err),
            // The lock of the directory can still be available.
            Err(_) => {}
        }
    }
    for target in targets {
        let Some(dir) = &target.plugins_dir else {
            continue;
        };
        // After the lock files, so that a refused operation creates nothing. The install itself
        // reports a directory that cannot be created.
        if target.creates_plugins_dir {
            let _ = fs::create_dir_all(dir);
        }
        if new.holds_dir(dir) || held.is_some_and(|lock| lock.holds_dir(dir)) {
            continue;
        }
        match updater::lock_dir(dir) {
            Ok(Some(guard)) => new.held.push((dir.clone(), guard)),
            Ok(None) => return Ok(Err(dir.clone())),
            // The lock file is then the only protection.
            Err(_) => {}
        }
    }
    Ok(Ok(new))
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

/// Runs `change` on the plugin at `dst` under the locks of that directory.
///
/// `held` has the locks of the caller. A process that waits for its own lock would never
/// continue, so this function takes only the missing ones.
pub(super) fn with_plugin_lock<T>(
    held: Option<&PluginLock>,
    dst: &Path,
    operation: Operation,
    quiet: bool,
    change: impl FnOnce(Option<&PluginLock>) -> Result<T, String>,
) -> Result<T, String> {
    let targets = lock_targets(dst, operation);
    let new = wait_for_locks(&targets, held, LOCK_WAIT, quiet)?;
    // The last target is the directory entry `dst`. The lock of the files behind a link does not
    // protect what is beside the link.
    let is_covered = targets.last().is_some_and(|entry| {
        [new.as_ref(), held].into_iter().flatten().any(|lock| {
            lock.holds_file(&entry.paths.lock_file)
                || entry
                    .plugins_dir
                    .as_ref()
                    .is_some_and(|dir| lock.holds_dir(dir))
        })
    });
    change(new.as_ref().or(held).filter(|_| is_covered))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn test_updater_paths(dir: &Path) -> UpdaterPaths {
        let cache = dir.join("cache");
        UpdaterPaths {
            state_file: cache.join("update-state.json"),
            config_file: cache.join("config.json"),
            lock_file: cache.join("update.lock"),
            cache_dir: cache,
        }
    }

    fn wait_for_lock(
        paths: &UpdaterPaths,
        wait: Duration,
        quiet: bool,
    ) -> Result<Option<PluginLock>, String> {
        let target = LockTarget {
            paths: paths.clone(),
            plugins_dir: None,
            creates_plugins_dir: false,
        };
        wait_for_locks(&[target], None, wait, quiet)
    }

    /// The lock of a plugin in `dir`, for tests of what needs one.
    pub(in crate::phase2::installer) fn free_lock(
        dir: &Path,
    ) -> Result<PluginLock, Box<dyn std::error::Error>> {
        let paths = test_updater_paths(dir);
        Ok(wait_for_lock(&paths, Duration::ZERO, true)?.ok_or("a new lock file is free")?)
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
    fn targets_in(env: &updater::EnvMap, dst: &Path) -> [LockTarget; 2] {
        lock_targets_in(env, dst, Operation::Install)
    }

    /// An install that also cleans the Swarm rules must not wait for itself.
    #[test]
    fn a_plugin_in_the_cache_directory_leaves_the_swarm_lock_free() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let mut env = updater::EnvMap::new();
        let home = root.join("home").to_string_lossy().into_owned();
        env.insert("HOME".into(), home.clone());
        env.insert("USERPROFILE".into(), home);
        // The cache of `GEMINI_HOME`, which the updater does not use, and then a cache of any name.
        for (cache, is_custom) in [("gemini/cache/agy-fast", false), ("custom", true)] {
            let cache = root.join(cache);
            if is_custom {
                let text = cache.to_string_lossy().into_owned();
                env.insert("AGY_FAST_CACHE_DIR".into(), text);
            }
            let targets = lock_targets_in(&env, &cache.join("agy-fast"), Operation::Install);
            let held = wait_for_locks(&targets, None, Duration::ZERO, true)?;
            assert!(held.is_some());
            let swarm = crate::utils::swarm_rules::try_acquire_swarm_rules_lock(&cache);
            assert!(swarm.is_ok(), "{}", cache.display());
            let second = wait_for_locks(&targets, None, Duration::ZERO, true);
            assert!(second.is_err_and(|e| e.contains("still holds")));
        }
        Ok(())
    }

    /// Someone deletes the cache directory, with the lock files, while an install runs.
    #[cfg(unix)]
    #[test]
    fn an_install_stays_alone_after_the_cache_directory_is_deleted() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let home = fs::canonicalize(tmp.path())?;
        let mut env = updater::EnvMap::new();
        let text = home.to_string_lossy().into_owned();
        env.insert("HOME".into(), text.clone());
        env.insert("USERPROFILE".into(), text);
        let plugins = home.join(".gemini/config/plugins");
        let real = home.join("work/agy-fast");
        fs::create_dir_all(&real)?;
        fs::create_dir_all(&plugins)?;
        let link = plugins.join("agy-fast");
        std::os::unix::fs::symlink(&real, &link)?;

        let targets = targets_in(&env, &link);
        let wait = Duration::from_millis(120);
        let install = wait_for_locks(&targets, None, wait, true)?.ok_or("the locks are free")?;
        // A step inside the install does not wait for the locks of the install itself.
        assert!(wait_for_locks(&targets, Some(&install), Duration::ZERO, true)?.is_none());

        let update = || {
            updater::run_plugin_update(&updater::UpdateRunOptions {
                plugin_dir: link.clone(),
                check_only: true,
                env: Some(&env),
                repo_url: Some("https://github.com/PyModel/agy-fast-rs".into()),
                http_client: Some(&NoNetwork),
                ..updater::UpdateRunOptions::default()
            })
            .status
        };
        for deleted in [false, true] {
            if deleted {
                fs::remove_dir_all(home.join(".gemini/cache"))?;
            }
            let second = wait_for_locks(&targets, None, wait, true);
            assert!(
                second.is_err_and(|e| e.contains("still holds")),
                "deleted: {deleted}"
            );
            // The same plugin, addressed by its real directory.
            let direct = wait_for_locks(&targets_in(&env, &real), None, wait, true);
            assert!(
                direct.is_err_and(|e| e.contains("still holds")),
                "deleted: {deleted}"
            );
            assert_eq!(
                update(),
                updater::UpdateRunStatus::SkippedLocked,
                "deleted: {deleted}"
            );
        }
        // A cache path that cannot hold a lock file does not switch the other lock off.
        fs::remove_dir_all(home.join(".gemini/cache"))?;
        fs::write(home.join(".gemini/cache"), "a file")?;
        let second = wait_for_locks(&targets, None, wait, true);
        assert!(second.is_err_and(|e| e.contains("still holds")));
        fs::remove_file(home.join(".gemini/cache"))?;
        drop(install);
        assert_eq!(update(), updater::UpdateRunStatus::Error, "no network");
        assert!(wait_for_locks(&targets, None, wait, true)?.is_some());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_first_install_creates_and_locks_the_plugins_directory() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let home = fs::canonicalize(tmp.path())?;
        let mut env = updater::EnvMap::new();
        let text = home.to_string_lossy().into_owned();
        env.insert("HOME".into(), text.clone());
        env.insert("USERPROFILE".into(), text);
        let plugin = home.join(".gemini/config/plugins/agy-fast");
        let targets = targets_in(&env, &plugin);

        // A refused install creates nothing.
        let cache = home.join(".gemini/cache");
        fs::create_dir_all(&cache)?;
        std::os::unix::fs::symlink(&home, cache.join("agy-fast"))?;
        assert!(wait_for_locks(&targets, None, Duration::ZERO, true).is_err());
        assert!(!home.join(".gemini/config").exists());
        fs::remove_file(cache.join("agy-fast"))?;

        let first = wait_for_locks(&targets, None, Duration::ZERO, true)?;
        assert!(first.is_some());
        fs::remove_dir_all(&cache)?;
        let second = wait_for_locks(&targets, None, Duration::ZERO, true);
        assert!(second.is_err_and(|e| e.contains("still holds")));
        Ok(())
    }

    /// Two paths of one directory are one lock, and nobody waits for a lock that is free.
    #[cfg(unix)]
    #[test]
    fn a_directory_lock_works_through_a_link() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let (real, link) = (root.join("real"), root.join("link"));
        fs::create_dir(&real)?;
        std::os::unix::fs::symlink(&real, &link)?;
        let target = |name: &str, dir: &Path| LockTarget {
            paths: test_updater_paths(&root.join(name)),
            plugins_dir: Some(dir.to_path_buf()),
            creates_plugins_dir: true,
        };
        let held = wait_for_locks(&[target("a", &link)], None, Duration::ZERO, true)?
            .ok_or("the locks are free")?;
        assert_eq!(held.held.len(), 2, "the file and the directory");
        let nested = wait_for_locks(&[target("b", &real)], Some(&held), Duration::ZERO, true)?
            .ok_or("the lock file is free")?;
        assert_eq!(nested.held.len(), 1, "only the file");
        assert!(wait_for_locks(&[target("c", &real)], None, Duration::ZERO, true).is_err());
        Ok(())
    }

    #[cfg(unix)]
    struct NoNetwork;

    #[cfg(unix)]
    impl updater::HttpClient for NoNetwork {
        fn get(
            &self,
            _: &str,
            _: &[(&str, &str)],
            _: u64,
        ) -> Result<updater::HttpResponse, String> {
            Err("no network".into())
        }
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
}
