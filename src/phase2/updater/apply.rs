use std::cmp::Ordering;
use std::fs;
use std::fs::File;
use std::io::{self, Seek, Write};
use std::path::{Path, PathBuf};

use jiff::Timestamp;

use crate::phase2::native_update;
use crate::utils::fs_utils::{is_native_rust_plugin_install, resolve_path};

use super::checksum::{compare_semver, detect_tag_hijack, merge_known_tag_commits};
use super::http::{HttpClient, UreqHttpClient};
use super::remote::{
    build_github_compare_url, detect_install_kind, extract_github_slug,
    fetch_latest_remote_version, validate_repo_url,
};
use super::state::{
    change_update_state, ensure_private_cache_dir, ensure_updater_state_dir,
    read_installed_version, read_update_state, record_homebrew_check, resolve_updater_settings,
    write_update_state,
};
use super::types::{
    AutoUpdateMode, InstallKind, NATIVE_RELEASES_URL, UpdateRunOptions, UpdateRunResult,
    UpdateRunStatus, UpdateState, UpdateStatePatch,
};
use super::{
    current_env, get_updater_paths, is_global_plugin_dir, now_epoch_ms, now_iso, plugins_dir_of,
};

pub(crate) const SKIPPED_BY_USER: &str = "skipped by user";
/// Why a release that changes the prompt waits. The next background check knows it by this text.
pub(crate) const PROMPT_HOLD: &str = "it changes the agent prompt, so it waits until a day after the last update to keep the prompt cache of open sessions";
const PROMPT_HOLD_MS: i64 = 24 * 60 * 60 * 1000;

/// Whether the last update is less than a day ago. Each update that changes the prompt makes all
/// open sessions send their whole context again, so background updates may do it once a day.
fn updated_recently(state: &UpdateState, now: Timestamp) -> bool {
    state
        .last_applied_at
        .as_deref()
        .and_then(|at| at.trim().parse::<Timestamp>().ok())
        .is_some_and(|at| {
            let age = now.as_millisecond().saturating_sub(at.as_millisecond());
            (0..PROMPT_HOLD_MS).contains(&age)
        })
}

fn manual_repo_migration_hint(plugin_dir: &Path, allow_global_hint: bool) -> String {
    let script = if cfg!(windows) {
        "scripts/install.ps1"
    } else {
        "scripts/install.sh"
    };
    let remove = if allow_global_hint {
        format!(
            "Move {} away or run `agy plugin uninstall agy-fast`",
            plugin_dir.display()
        )
    } else {
        format!("Move {} away", plugin_dir.display())
    };
    format!(
        "Automatic updates cannot replace a local repository copy. {remove}, then reinstall via `{script}`."
    )
}

/// Holds the lock file open. The system releases the lock when the process ends, also after a kill.
pub(crate) struct UpdateLockGuard {
    file: File,
    #[cfg(unix)]
    path: PathBuf,
}

impl UpdateLockGuard {
    /// Whether the path still names the locked file.
    ///
    /// After someone deletes the file or its directory, the next process creates and locks a new
    /// one, and then two processes hold "the" lock. Check this right before a change that needs the
    /// lock.
    #[cfg(unix)]
    pub(crate) fn is_current(&self) -> bool {
        fs::symlink_metadata(&self.path).is_ok_and(|named| self.is_file_of(&named))
    }

    #[cfg(unix)]
    fn is_file_of(&self, named: &fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        let id = |meta: &fs::Metadata| (meta.dev(), meta.ino());
        self.file
            .metadata()
            .is_ok_and(|held| id(&held) == id(named))
    }

    /// Whether this is the lock of the directory `dir`. One directory can have several paths, and a
    /// process that does not see that would wait for itself.
    #[cfg(unix)]
    pub(crate) fn is_lock_of_dir(&self, dir: &Path) -> bool {
        fs::metadata(dir).is_ok_and(|named| self.is_file_of(&named))
    }

    /// Windows has no such lock, see [`lock_dir`].
    #[cfg(not(unix))]
    #[expect(
        clippy::unused_self,
        reason = "the Unix version compares the file of this guard"
    )]
    pub(crate) const fn is_lock_of_dir(&self, _: &Path) -> bool {
        false
    }

    /// Windows deletes neither the file nor its directory while [`open_locked`] shares nothing.
    #[cfg(not(unix))]
    #[expect(
        clippy::unused_self,
        reason = "the Unix version compares the file of this guard"
    )]
    pub(crate) const fn is_current(&self) -> bool {
        true
    }
}

impl Drop for UpdateLockGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = rustix::fs::flock(&self.file, rustix::fs::FlockOperation::Unlock);
        // Releases up to v0.8.2 take an existing file for a held lock, unless its pid is 0.
        #[cfg(windows)]
        let _ = write_owner(&mut self.file, 0);
    }
}

fn write_owner(file: &mut File, pid: u32) -> io::Result<()> {
    let body = serde_json::json!({"pid": pid, "createdAt": now_iso()}).to_string();
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(body.as_bytes())
}

/// Opens and locks `path`. `Ok(None)` means that another process holds the lock, and an error means
/// that this file cannot be a lock.
#[cfg(unix)]
fn open_locked(path: &Path) -> io::Result<Option<File>> {
    use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
    use rustix::io::Errno;
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = File::from(open(path, flags, Mode::RUSR | Mode::WUSR)?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("it is not a regular file"));
    }
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(file)),
        Err(Errno::WOULDBLOCK) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Opens and locks `path`. `Ok(None)` means that another process holds the lock, and an error means
/// that this file cannot be a lock.
#[cfg(windows)]
fn open_locked(path: &Path) -> io::Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    // A virus scanner opens a new file for a moment, which looks like a held lock.
    const ATTEMPTS: u32 = 10;
    const PAUSE: std::time::Duration = std::time::Duration::from_millis(20);
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let mut attempt = 1;
    loop {
        match options.open(path) {
            Ok(mut file) => {
                if !file.metadata()?.file_type().is_file() {
                    return Err(io::Error::other("it is not a regular file"));
                }
                return Ok((!has_live_legacy_owner(&mut file)).then_some(file));
            }
            Err(_) if attempt < ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(PAUSE);
            }
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => return Ok(None),
            Err(e) => return Err(e),
        }
    }
}

/// Whether a release up to v0.8.2 holds this lock. Those write a token into the file and close it,
/// so only the process id in the file shows that the owner still runs.
#[cfg(windows)]
fn has_live_legacy_owner(file: &mut File) -> bool {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut text = String::new();
    let owner: serde_json::Value = match file.take(4096).read_to_string(&mut text) {
        Ok(_) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => return false,
    };
    let (Some(pid), Some(_)) = (owner["pid"].as_u64(), owner["token"].as_str()) else {
        return false;
    };
    let Some(tasklist) = native_update::win_sys32_bin("tasklist.exe") else {
        return false;
    };
    // Windows gives the id of a dead process to a new one, so the name must match too.
    std::process::Command::new(tasklist)
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .is_ok_and(|out| {
            String::from_utf8_lossy(&out.stdout)
                .to_ascii_lowercase()
                .contains("\"agy-fast")
        })
}

/// `Ok(None)` means that another process holds the lock.
///
/// # Errors
///
/// Fails when the cache directory or the lock file is not usable.
pub(crate) fn acquire_lock(lock_path: &Path) -> Result<Option<UpdateLockGuard>, String> {
    acquire_lock_with_dir(lock_path, ensure_private_cache_dir)
}

pub(crate) fn acquire_lock_for_paths(
    paths: &super::UpdaterPaths,
    lock_path: &Path,
) -> Result<Option<UpdateLockGuard>, String> {
    acquire_lock_with_dir(lock_path, |dir| ensure_updater_state_dir(paths, dir))
}

fn acquire_lock_with_dir(
    lock_path: &Path,
    ensure_dir: impl Fn(&Path) -> Result<PathBuf, String>,
) -> Result<Option<UpdateLockGuard>, String> {
    // Someone can delete the directory at any step. On Windows only a failure is left to repeat,
    // and `open_locked` already does that.
    const ATTEMPTS: u32 = if cfg!(unix) { 5 } else { 1 };
    let attempt = || {
        if let Some(parent) = lock_path.parent() {
            ensure_dir(parent)?;
        }
        open_locked(lock_path)
            .map_err(|e| format!("the lock file {} is not usable: {e}", lock_path.display()))
    };
    let mut failure = None;
    for _ in 0..ATTEMPTS {
        match attempt() {
            Ok(None) => return Ok(None),
            Ok(Some(mut file)) => {
                // The open file is the lock. Its text only names the owner, so a full disk does
                // not matter.
                let _ = write_owner(&mut file, std::process::id());
                let guard = UpdateLockGuard {
                    file,
                    #[cfg(unix)]
                    path: lock_path.to_path_buf(),
                };
                if guard.is_current() {
                    return Ok(Some(guard));
                }
                failure = None;
            }
            Err(e) => failure = Some(e),
        }
    }
    // Without an error, the file changed each time, so other processes are at work.
    failure.map_or(Ok(None), Err)
}

/// Locks the directory `dir` itself. `Ok(None)` means that another process holds that lock.
///
/// A user can delete a lock file while a process holds it. This second lock is on the directory of
/// what the lock file protects, so it lasts as long as that does. An install locks the directory
/// that contains the plugin. Two plugins in the same directory then wait for each other, which a
/// short operation can afford. The Swarm rules lock the cache directory with their state.
///
/// # Errors
///
/// Fails when the directory does not exist, when it belongs to another user, who could then block
/// this one, or when its file system has no such locks. The lock files are then the only
/// protection. That is always so on Windows, which does not delete a held lock file.
#[cfg(unix)]
pub(crate) fn lock_dir(dir: &Path) -> io::Result<Option<UpdateLockGuard>> {
    use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
    use rustix::io::Errno;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let file = File::from(open(dir, flags, Mode::empty())?);
    if !crate::utils::fs_utils::is_owned_by_current_user(&file.metadata()?) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {
            let path = dir.to_path_buf();
            let guard = UpdateLockGuard { file, path };
            // Something else can be at the path by now. The caller then tries again.
            Ok(guard.is_lock_of_dir(dir).then_some(guard))
        }
        Err(Errno::WOULDBLOCK) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(not(unix))]
pub(crate) fn lock_dir(_: &Path) -> io::Result<Option<UpdateLockGuard>> {
    Err(io::ErrorKind::Unsupported.into())
}

#[optimize(size)]
pub fn run_plugin_update(opts: &UpdateRunOptions<'_>) -> UpdateRunResult {
    let owned_env;
    let env = if let Some(e) = opts.env {
        e
    } else {
        owned_env = current_env();
        &owned_env
    };
    let default_client = UreqHttpClient;
    let client: &dyn HttpClient = opts.http_client.unwrap_or(&default_client);
    let plugin_dir = resolve_path(&opts.plugin_dir.to_string_lossy(), None);
    let paths = get_updater_paths(env, Some(&plugin_dir));
    let settings = resolve_updater_settings(env);
    let repo_url = opts
        .repo_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&settings.repo_url);
    let channel = opts.channel.unwrap_or(settings.channel);
    let timeout_ms = opts.timeout_ms.unwrap_or(12_000);
    let cur = read_installed_version(&plugin_dir);
    let kind = detect_install_kind(&plugin_dir, env);

    if opts.background && settings.mode == AutoUpdateMode::Off {
        return UpdateRunResult::simple(
            UpdateRunStatus::SkippedDisabled,
            cur,
            kind,
            "Auto-update is disabled.".into(),
            None,
        );
    }
    let locks = acquire_lock_for_paths(&paths, &paths.lock_file).map(|file_lock| {
        let file_lock = file_lock?;
        match plugins_dir_of(&paths, &plugin_dir).map(|dir| lock_dir(&dir)) {
            Some(Ok(dir_lock)) => Some((Some(dir_lock?), file_lock)),
            Some(Err(_)) | None => Some((None, file_lock)),
        }
    });
    let locks = match locks {
        Ok(Some(locks)) => locks,
        Ok(None) => {
            return UpdateRunResult::simple(
                UpdateRunStatus::SkippedLocked,
                cur,
                kind,
                "Another update check is already in progress.".into(),
                None,
            );
        }
        Err(e) => {
            return UpdateRunResult::simple(
                UpdateRunStatus::Error,
                cur,
                kind,
                format!("Cannot acquire update lock: {e}"),
                Some(e),
            );
        }
    };

    if opts.background {
        // The check itself does not depend on this record.
        let _ = record_homebrew_check(&settings, &plugin_dir, &cur, env);
    }

    let ts = now_iso();
    let mut stage_dir = None;
    let outcome: Result<UpdateRunResult, String> = (|| {
        let remote = fetch_latest_remote_version(repo_url, channel, timeout_ms, env, Some(client))?;
        let prev = read_update_state(env, Some(&plugin_dir));
        if let Some(err) = detect_tag_hijack(
            &prev,
            &remote.git_ref,
            remote.commit_sha.as_deref(),
            remote.tag_object_sha.as_deref(),
        ) {
            return Err(err);
        }
        let cmp_url = build_github_compare_url(
            repo_url,
            &cur,
            Some(&remote.git_ref),
            remote.commit_sha.as_deref(),
        );
        let tags = merge_known_tag_commits(
            prev.known_tag_commits.as_ref(),
            &remote.git_ref,
            remote.commit_sha.as_deref(),
        );
        let has_native_bin =
            fs::symlink_metadata(crate::phase2::installer::native_binary_path(&plugin_dir))
                .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file());
        let non_global_clone =
            opts.is_custom_target || opts.is_project || !is_global_plugin_dir(&plugin_dir, env);
        let allow_clone_convert = kind == InstallKind::GitClone && !non_global_clone;
        let conversion_incomplete = matches!(kind, InstallKind::GitClone | InstallKind::GitDirty);
        let convert_clone = allow_clone_convert
            && channel == super::types::UpdateChannel::Release
            && !has_native_bin
            && remote
                .version
                .as_deref()
                .is_some_and(|v| compare_semver(v, &cur) != Ordering::Less);
        let newer = if channel == super::types::UpdateChannel::Main {
            remote.commit_sha.is_some() && remote.commit_sha != prev.last_applied_commit
        } else {
            remote
                .version
                .as_deref()
                .is_some_and(|v| compare_semver(v, &cur) == Ordering::Greater)
        };

        if !opts.force && !newer && !convert_clone {
            let latest = remote.version.clone().unwrap_or_else(|| cur.clone());
            change_update_state(env, Some(&plugin_dir), |saved| {
                Some(UpdateStatePatch::for_check(
                    &ts,
                    Some(latest.clone()),
                    &remote,
                    tags.clone(),
                    None,
                    saved.skip_is_spent(&cur, conversion_incomplete),
                ))
            })?;
            return Ok(UpdateRunResult::from_remote(
                UpdateRunStatus::UpToDate,
                cur.clone(),
                Some(latest),
                &remote,
                cmp_url,
                kind,
                format!("agy-fast v{cur} is already up to date."),
            ));
        }

        let skipped_bg = opts.background
            && !opts.force
            && remote
                .version
                .as_deref()
                .is_some_and(|v| prev.skipped_version.as_deref() == Some(v));
        let unattended = opts.background && !opts.force;
        let is_hold_time = updated_recently(&prev, Timestamp::now());
        // An earlier check downloaded this release and found that it has to wait.
        let is_held = is_hold_time
            && prev.available_reason.as_deref() == Some(PROMPT_HOLD)
            && prev.available_version == remote.version;
        let custom_target_clone = kind == InstallKind::GitClone && non_global_clone;
        let notify_only = opts.check_only
            || skipped_bg
            || (unattended && is_held)
            || (opts.background && settings.mode == AutoUpdateMode::Notify)
            || (opts.background && custom_target_clone)
            || matches!(
                kind,
                InstallKind::Symlink | InstallKind::GitDirty | InstallKind::DevSource
            );
        if notify_only {
            let reason = match kind {
                InstallKind::Symlink => Some("linked dev install"),
                InstallKind::GitDirty => Some("git clone with local changes"),
                InstallKind::DevSource => Some("local source repo"),
                InstallKind::GitClone if opts.is_custom_target => Some("custom target git clone"),
                InstallKind::GitClone if opts.is_project => Some("project git clone"),
                InstallKind::GitClone if non_global_clone => Some("non-global git clone"),
                InstallKind::Copied | InstallKind::GitClone if skipped_bg => Some(SKIPPED_BY_USER),
                InstallKind::Copied | InstallKind::GitClone
                    if opts.background && settings.mode == AutoUpdateMode::Notify =>
                {
                    Some("notify mode")
                }
                InstallKind::Copied | InstallKind::GitClone if is_held => Some(PROMPT_HOLD),
                InstallKind::GitClone if convert_clone => {
                    Some("convert git clone to native bundle")
                }
                InstallKind::Copied | InstallKind::GitClone
                    if settings.mode == AutoUpdateMode::Notify =>
                {
                    Some("notify mode")
                }
                InstallKind::Copied | InstallKind::GitClone => None,
            };
            change_update_state(env, Some(&plugin_dir), |saved| {
                let is_outdated = saved.skipped_version.as_deref().is_some_and(|sk| {
                    remote
                        .version
                        .as_deref()
                        .is_some_and(|rv| compare_semver(rv, sk) == Ordering::Greater)
                });
                Some(UpdateStatePatch::for_check(
                    &ts,
                    remote.version.clone(),
                    &remote,
                    tags.clone(),
                    Some((kind, reason)),
                    is_outdated || saved.skip_is_spent(&cur, conversion_incomplete),
                ))
            })?;
            let suf = reason.map_or_else(String::new, |r| format!(" ({r})"));
            let mut msg = if convert_clone && !newer {
                let extra = reason
                    .filter(|&r| r != "convert git clone to native bundle")
                    .map_or_else(String::new, |r| format!("; {r}"));
                let v = remote.version.as_deref().unwrap_or(&cur);
                format!("Update available: v{v} (convert git clone to native bundle{extra}).")
            } else {
                remote.version.as_deref().map_or_else(
                    || format!("Update available on branch '{}'{suf}.", remote.git_ref),
                    |v| format!("Update available: v{cur} -> v{v}{suf}."),
                )
            };
            if matches!(kind, InstallKind::GitDirty | InstallKind::DevSource) {
                msg.push(' ');
                msg.push_str(&manual_repo_migration_hint(&plugin_dir, !non_global_clone));
            }
            return Ok(UpdateRunResult::from_remote(
                UpdateRunStatus::Available,
                cur.clone(),
                remote.version.clone(),
                &remote,
                cmp_url,
                kind,
                msg,
            ));
        }

        if kind == InstallKind::Copied && !is_native_rust_plugin_install(&plugin_dir) {
            return Err(format!(
                "Refusing to update non-native plugin directory '{}': missing native binary (reinstall via `agy-fast-mcp install --force`).",
                plugin_dir.display()
            ));
        }
        let safe_repo = validate_repo_url(repo_url)?;
        if (kind == InstallKind::Copied || allow_clone_convert)
            && remote.version.is_some()
            && let Some(slug) = extract_github_slug(&safe_repo)
            && !native_update::candidate_release_archive_names().is_empty()
        {
            let stage = paths.cache_dir.join(format!(
                "staging-native-{}-{}",
                std::process::id(),
                now_epoch_ms()
            ));
            stage_dir = Some(stage.clone());
            return native_update::apply_native_release_update(
                &native_update::NativeUpdateContext {
                    plugin_dir: &plugin_dir,
                    staging_dir: &stage,
                    slug: &slug,
                    remote: &remote,
                    current_version: &cur,
                    install_kind: kind,
                    updated_known_tags: tags,
                    compare_url: cmp_url,
                    explicit_checksums: opts.checksums_text.as_deref(),
                    obey_skip: unattended,
                    hold_prompt_changes: unattended && is_hold_time,
                    timeout_ms,
                    timestamp: &ts,
                    env,
                    client,
                },
            );
        }

        write_update_state(
            UpdateStatePatch::for_check(
                &ts,
                remote.version.clone(),
                &remote,
                tags,
                Some((kind, Some("native Rust install; manual update required"))),
                false,
            ),
            env,
            Some(&plugin_dir),
        )?;
        let label = remote.version.as_deref().map_or_else(
            || format!("branch '{}'", remote.git_ref),
            |v| format!("v{cur} -> v{v}"),
        );
        let manual_msg = if custom_target_clone {
            let scope_label = if opts.is_custom_target {
                "custom --target directories"
            } else if opts.is_project {
                "project plugin directories"
            } else {
                "non-global plugin directories"
            };
            format!(
                "Update available ({label}), but automatic git-clone conversion is disabled for {scope_label} ('{}'). Update the clone manually or reinstall into a clean bundle directory.",
                plugin_dir.display()
            )
        } else if kind == InstallKind::GitClone {
            format!(
                "Update available ({label}), but automatic conversion of a git clone requires a published GitHub release tag on the 'release' channel. Switch with `agy-fast config --channel release` or reinstall via GitHub Releases ({NATIVE_RELEASES_URL})."
            )
        } else {
            format!(
                "Update available ({label}), but automatic updates for native installs require a published GitHub release tag on a copied install. Update via GitHub Releases ({NATIVE_RELEASES_URL}) or rebuild with `cargo build --release` and run `agy-fast-mcp install --force`."
            )
        };
        Ok(UpdateRunResult::from_remote(
            UpdateRunStatus::ManualUpdateRequired,
            cur.clone(),
            remote.version.clone(),
            &remote,
            cmp_url,
            kind,
            manual_msg,
        ))
    })();

    if let Some(dir) = stage_dir
        && !matches!(&outcome, Err(m) if m.contains("rollback incomplete"))
    {
        let _ = fs::remove_dir_all(dir);
    }
    let result = match outcome {
        Ok(res) => res,
        Err(err) => {
            let p = UpdateStatePatch {
                last_check_at: Some(Some(ts)),
                last_error: Some(Some(err.chars().take(300).collect())),
                ..UpdateStatePatch::default()
            };
            let _ = write_update_state(p, env, Some(&plugin_dir));
            UpdateRunResult::simple(
                UpdateRunStatus::Error,
                cur,
                kind,
                format!("Update check failed: {err}"),
                Some(err),
            )
        }
    };
    drop(locks);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_lock_is_current_only_while_its_path_names_the_locked_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let lock = home.path().join("cache/state.lock");
        let held = acquire_lock(&lock)?.ok_or("the lock is not free")?;
        assert!(held.is_current());
        std::fs::remove_file(&lock)?;
        assert!(!held.is_current(), "deleted");
        let next = acquire_lock(&lock)?.ok_or("the new lock is not free")?;
        assert!(!held.is_current(), "replaced");
        assert!(next.is_current());
        Ok(())
    }

    /// The reason why only Unix needs `is_current`.
    #[cfg(windows)]
    #[test]
    fn windows_keeps_the_directory_of_a_held_lock() -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let dir = home.path().join("cache");
        let lock = dir.join("state.lock");
        let held = acquire_lock(&lock)?.ok_or("the lock is not free")?;
        assert!(std::fs::remove_file(&lock).is_err());
        assert!(std::fs::remove_dir_all(&dir).is_err());
        assert!(std::fs::rename(&dir, home.path().join("moved")).is_err());
        assert!(acquire_lock(&lock)?.is_none());
        drop(held);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
