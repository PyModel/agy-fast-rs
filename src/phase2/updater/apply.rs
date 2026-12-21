use std::cmp::Ordering;
use std::fs;
#[cfg(unix)]
use std::fs::File;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
#[cfg(not(unix))]
use std::path::PathBuf;
#[cfg(not(unix))]
use std::time::UNIX_EPOCH;

#[cfg(not(unix))]
use serde_json::Value;

use crate::phase2::native_update;
use crate::utils::fs_utils::{is_native_rust_plugin_install, random_hex_bytes, resolve_path};

use super::checksum::{compare_semver, detect_tag_hijack, merge_known_tag_commits};
use super::http::{HttpClient, UreqHttpClient};
use super::remote::{
    build_github_compare_url, detect_install_kind, extract_github_slug,
    fetch_latest_remote_version, validate_repo_url,
};
#[cfg(not(unix))]
use super::state::read_json_object;
use super::state::{
    ensure_private_cache_dir, read_installed_version, read_update_state, resolve_updater_settings,
    write_update_state,
};
#[cfg(not(unix))]
use super::types::LOCK_STALE_MS;
use super::types::{
    AutoUpdateMode, InstallKind, NATIVE_RELEASES_URL, UpdateRunOptions, UpdateRunResult,
    UpdateRunStatus, UpdateStatePatch,
};
use super::{current_env, get_updater_paths, now_epoch_ms, now_iso};

pub(crate) struct UpdateLockGuard {
    #[cfg(not(unix))]
    lock_path: PathBuf,
    #[cfg(not(unix))]
    token: String,
    #[cfg(unix)]
    file: File,
}

#[cfg(unix)]
impl Drop for UpdateLockGuard {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.file, rustix::fs::FlockOperation::Unlock);
    }
}

#[cfg(not(unix))]
impl Drop for UpdateLockGuard {
    fn drop(&mut self) {
        if let Some(info) = read_json_object::<serde_json::Map<String, Value>>(&self.lock_path)
            && info.get("token").and_then(Value::as_str) == Some(self.token.as_str())
        {
            let _ = fs::remove_file(&self.lock_path);
        }
    }
}

/// `Ok(None)` means that another process holds the lock.
pub(crate) fn acquire_lock(lock_path: &Path) -> Result<Option<UpdateLockGuard>, String> {
    if let Some(parent) = lock_path.parent() {
        ensure_private_cache_dir(parent)?;
    }
    let pid = std::process::id();
    let token = format!("{pid}-{}-{}", now_epoch_ms(), random_hex_bytes(16));
    let body = serde_json::json!({"pid": pid, "token": token, "createdAt": now_iso()}).to_string();

    #[cfg(unix)]
    {
        use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
        let Ok(fd) = open(
            lock_path,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) else {
            return Ok(None);
        };
        let mut f = File::from(fd);
        if !f.metadata().is_ok_and(|m| m.is_file())
            || flock(&f, FlockOperation::NonBlockingLockExclusive).is_err()
        {
            return Ok(None);
        }
        if f.set_len(0)
            .and_then(|()| f.write_all(body.as_bytes()))
            .and_then(|()| f.flush())
            .is_err()
        {
            let _ = flock(&f, FlockOperation::Unlock);
            let _ = fs::remove_file(lock_path);
            return Ok(None);
        }
        Ok(Some(UpdateLockGuard { file: f }))
    }

    #[cfg(not(unix))]
    {
        for _ in 0..2 {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(lock_path)
            {
                Ok(mut f) => {
                    if f.write_all(body.as_bytes())
                        .and_then(|()| f.flush())
                        .is_err()
                    {
                        drop(f);
                        let _ = fs::remove_file(lock_path);
                        return Ok(None);
                    }
                    return Ok(Some(UpdateLockGuard {
                        lock_path: lock_path.to_path_buf(),
                        token,
                    }));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let Ok(m) = fs::symlink_metadata(lock_path) else {
                        continue;
                    };
                    if m.file_type().is_symlink() {
                        return Ok(None);
                    }
                    let mt = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                    let zero_pid = read_json_object::<serde_json::Map<String, Value>>(lock_path)
                        .and_then(|o| o.get("pid")?.as_u64())
                        == Some(0);
                    if now_epoch_ms().saturating_sub(mt) > LOCK_STALE_MS || zero_pid {
                        let _ = fs::remove_file(lock_path);
                        continue;
                    }
                    return Ok(None);
                }
                Err(_) => return Ok(None),
            }
        }
        Ok(None)
    }
}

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
    let lock_guard = match acquire_lock(&paths.lock_file) {
        Ok(Some(g)) => g,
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
        let newer = if channel == super::types::UpdateChannel::Main {
            remote.commit_sha.is_some() && remote.commit_sha != prev.last_applied_commit
        } else {
            remote
                .version
                .as_deref()
                .is_some_and(|v| compare_semver(v, &cur) == Ordering::Greater)
        };

        if !opts.force && !newer {
            let clear_skip = prev
                .skipped_version
                .as_deref()
                .is_some_and(|s| compare_semver(s, &cur) != Ordering::Greater);
            let latest = remote.version.clone().unwrap_or_else(|| cur.clone());
            write_update_state(
                UpdateStatePatch::for_check(
                    &ts,
                    Some(latest.clone()),
                    &remote,
                    tags,
                    None,
                    clear_skip,
                ),
                env,
                Some(&plugin_dir),
            )?;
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
        let notify_only = opts.check_only
            || skipped_bg
            || (opts.background && settings.mode == AutoUpdateMode::Notify)
            || matches!(
                kind,
                InstallKind::Symlink | InstallKind::GitDirty | InstallKind::DevSource
            );
        if notify_only {
            let reason = match kind {
                InstallKind::Symlink => Some("linked dev install"),
                InstallKind::GitDirty => Some("uncommitted local changes"),
                InstallKind::DevSource => Some("local source repo"),
                InstallKind::Copied | InstallKind::GitClone if skipped_bg => {
                    Some("skipped by user")
                }
                InstallKind::Copied | InstallKind::GitClone
                    if settings.mode == AutoUpdateMode::Notify =>
                {
                    Some("notify mode")
                }
                InstallKind::Copied | InstallKind::GitClone => None,
            };
            let clear_skip = prev.skipped_version.as_deref().is_some_and(|sk| {
                remote
                    .version
                    .as_deref()
                    .is_some_and(|rv| compare_semver(rv, sk) == Ordering::Greater)
                    || compare_semver(sk, &cur) != Ordering::Greater
            });
            write_update_state(
                UpdateStatePatch::for_check(
                    &ts,
                    remote.version.clone(),
                    &remote,
                    tags,
                    Some((kind, reason)),
                    clear_skip,
                ),
                env,
                Some(&plugin_dir),
            )?;
            let suf = reason.map_or_else(String::new, |r| format!(" ({r})"));
            let msg = remote.version.as_deref().map_or_else(
                || format!("Update available on branch '{}'{suf}.", remote.git_ref),
                |v| format!("Update available: v{cur} -> v{v}{suf}."),
            );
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

        if !is_native_rust_plugin_install(&plugin_dir) {
            return Err(format!(
                "Refusing to update non-native plugin directory '{}': missing native binary (reinstall via `agy-fast-mcp install --force`).",
                plugin_dir.display()
            ));
        }
        let safe_repo = validate_repo_url(repo_url)?;
        if kind == InstallKind::Copied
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
        Ok(UpdateRunResult::from_remote(
            UpdateRunStatus::ManualUpdateRequired,
            cur.clone(),
            remote.version.clone(),
            &remote,
            cmp_url,
            kind,
            format!(
                "Update available ({label}), but automatic updates for native installs require a published GitHub release tag on a copied install. Update via GitHub Releases ({NATIVE_RELEASES_URL}) or rebuild with `cargo build --release` and run `agy-fast-mcp install --force`."
            ),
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
    drop(lock_guard);
    result
}
