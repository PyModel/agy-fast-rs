use std::cmp::Ordering;
use std::fs;
#[cfg(unix)]
use std::fs::File;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(not(unix))]
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::phase2::native_update;
use crate::utils::fs_utils::{is_native_rust_plugin_install, random_hex_bytes, resolve_path};
use crate::utils::rules_profile::{
    COMPACT_RULES_MARKER, RulesProfile, render_compact_plugin_rules,
};

use super::checksum::{
    compare_semver, detect_tag_hijack, is_checksums_required, merge_known_tag_commits,
    normalize_commit_sha, short_sha, verify_staged_checksums,
};
use super::http::{HttpClient, UreqHttpClient, fetch_release_checksums_asset};
use super::remote::{
    build_github_compare_url, detect_install_kind, exec_hardened_git_with_timeout,
    extract_github_slug, fetch_latest_remote_version, non_interactive_git_env,
    sync_runtime_files_atomically, validate_repo_url, verify_staged_plugin,
};
use super::state::{
    apply_node_command_to_hooks_config, apply_tool_loading_to_mcp_config, ensure_private_cache_dir,
    read_installed_version, read_json_object, read_update_state, resolve_node_command_for_plugin,
    resolve_updater_settings, write_text_atomically, write_update_state,
};
#[cfg(not(unix))]
use super::types::LOCK_STALE_MS;
use super::types::{
    AutoUpdateMode, ChecksumsAssetResult, EnvMap, InstallKind, NATIVE_RELEASES_URL,
    ResolvedUpdaterSettings, UpdateChannel, UpdateRunOptions, UpdateRunResult, UpdateRunStatus,
    UpdateStatePatch, UpdaterPaths,
};
use super::{current_env, get_updater_paths, now_epoch_ms, now_iso};

pub(super) struct UpdateLockGuard {
    #[cfg(not(unix))]
    lock_path: PathBuf,
    #[cfg(not(unix))]
    token: String,
    #[cfg(unix)]
    _file: File,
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

fn acquire_update_lock_checked(lock_path: &Path) -> Result<Option<UpdateLockGuard>, String> {
    if let Some(parent) = lock_path.parent() {
        ensure_private_cache_dir(parent)?;
    }
    Ok(acquire_update_lock_after_validation(lock_path))
}

#[cfg(test)]
pub(super) fn acquire_update_lock(lock_path: &Path) -> Option<UpdateLockGuard> {
    acquire_update_lock_checked(lock_path).ok().flatten()
}

fn acquire_update_lock_after_validation(lock_path: &Path) -> Option<UpdateLockGuard> {
    let pid = std::process::id();
    let token = format!("{pid}-{}-{}", now_epoch_ms(), random_hex_bytes(16));

    #[cfg(unix)]
    {
        use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};

        let fd = open(
            lock_path,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .ok()?;
        let mut file = File::from(fd);
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        flock(&file, FlockOperation::NonBlockingLockExclusive).ok()?;
        let payload = serde_json::json!({
            "pid": pid,
            "token": token,
            "createdAt": now_iso(),
        });
        let write_res = file
            .set_len(0)
            .and_then(|()| file.write_all(payload.to_string().as_bytes()))
            .and_then(|()| file.flush());
        if write_res.is_err() {
            let _ = fs::remove_file(lock_path);
            return None;
        }
        // Keep the locked `File` alive inside `UpdateLockGuard` so the OS releases
        // `flock` automatically on drop or process crash without an unlink race.
        Some(UpdateLockGuard { _file: file })
    }

    #[cfg(not(unix))]
    {
        for _ in 0..2 {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(lock_path)
            {
                Ok(mut file) => {
                    let payload = serde_json::json!({
                        "pid": pid,
                        "token": token,
                        "createdAt": now_iso(),
                    });
                    let write_ok = file
                        .write_all(payload.to_string().as_bytes())
                        .and_then(|()| file.flush())
                        .is_ok();
                    drop(file);
                    if !write_ok {
                        let _ = fs::remove_file(lock_path);
                        return None;
                    }
                    return Some(UpdateLockGuard {
                        lock_path: lock_path.to_path_buf(),
                        token,
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let Ok(meta) = fs::symlink_metadata(lock_path) else {
                        continue;
                    };
                    if meta.file_type().is_symlink() {
                        return None;
                    }
                    let mtime_ms = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                    let stale_by_age = now_epoch_ms().saturating_sub(mtime_ms) > LOCK_STALE_MS;
                    let stale_by_pid =
                        read_json_object::<serde_json::Map<String, Value>>(lock_path)
                            .and_then(|info| {
                                info.get("pid")
                                    .and_then(Value::as_u64)
                                    .and_then(|p| u32::try_from(p).ok())
                            })
                            .is_some_and(|lock_pid| lock_pid == 0);
                    if stale_by_age || stale_by_pid {
                        // Avoid renaming a potentially live lock file; remove stale lock and retry `create_new`.
                        let _ = fs::remove_file(lock_path);
                        continue;
                    }
                    return None;
                }
                Err(_) => return None,
            }
        }
        None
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
        .unwrap_or(&settings.repo_url)
        .to_string();
    let channel = opts.channel.unwrap_or(settings.channel);
    let timeout_ms = opts.timeout_ms.unwrap_or(12_000);

    let current_version = read_installed_version(&plugin_dir);
    let install_kind = detect_install_kind(&plugin_dir, env);

    if opts.background && settings.mode == AutoUpdateMode::Off {
        return UpdateRunResult {
            status: UpdateRunStatus::SkippedDisabled,
            current_version,
            latest_version: None,
            latest_ref: None,
            commit_sha: None,
            release_url: None,
            compare_url: None,
            checksum_verified: None,
            published_at: None,
            install_kind,
            message: "Auto-update is disabled.".to_string(),
            error: None,
        };
    }

    let lock_guard = match acquire_update_lock_checked(&paths.lock_file) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            return UpdateRunResult {
                status: UpdateRunStatus::SkippedLocked,
                current_version,
                latest_version: None,
                latest_ref: None,
                commit_sha: None,
                release_url: None,
                compare_url: None,
                checksum_verified: None,
                published_at: None,
                install_kind,
                message: "Another update check is already in progress.".to_string(),
                error: None,
            };
        }
        Err(err) => {
            return UpdateRunResult {
                status: UpdateRunStatus::Error,
                current_version,
                latest_version: None,
                latest_ref: None,
                commit_sha: None,
                release_url: None,
                compare_url: None,
                checksum_verified: None,
                published_at: None,
                install_kind,
                message: format!("Cannot acquire update lock: {err}"),
                error: Some(err),
            };
        }
    };

    let timestamp = now_iso();
    let mut staging_dir: Option<PathBuf> = None;

    let outcome = run_plugin_update_inner(
        opts,
        env,
        client,
        &plugin_dir,
        &paths,
        &settings,
        &repo_url,
        channel,
        timeout_ms,
        &current_version,
        install_kind,
        &timestamp,
        &mut staging_dir,
    );

    let preserve_staging = matches!(&outcome, Err(msg) if msg.contains("rollback incomplete"));
    if let Some(dir) = staging_dir
        && !preserve_staging
    {
        let _ = fs::remove_dir_all(dir);
    }

    let final_result = match outcome {
        Ok(res) => res,
        Err(err_msg) => {
            let truncated: String = err_msg.chars().take(300).collect();
            let _ = write_update_state(
                UpdateStatePatch {
                    last_check_at: Some(Some(timestamp)),
                    last_error: Some(Some(truncated)),
                    ..UpdateStatePatch::default()
                },
                env,
                Some(&plugin_dir),
            );
            UpdateRunResult {
                status: UpdateRunStatus::Error,
                current_version,
                latest_version: None,
                latest_ref: None,
                commit_sha: None,
                release_url: None,
                compare_url: None,
                checksum_verified: None,
                published_at: None,
                install_kind,
                message: format!("Update check failed: {err_msg}"),
                error: Some(err_msg),
            }
        }
    };
    drop(lock_guard);
    final_result
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper mirrors runPluginUpdate try-block context cleanly"
)]
fn run_plugin_update_inner(
    opts: &UpdateRunOptions<'_>,
    env: &EnvMap,
    client: &dyn HttpClient,
    plugin_dir: &Path,
    paths: &UpdaterPaths,
    settings: &ResolvedUpdaterSettings,
    repo_url: &str,
    channel: UpdateChannel,
    timeout_ms: u64,
    current_version: &str,
    install_kind: InstallKind,
    timestamp: &str,
    staging_dir_out: &mut Option<PathBuf>,
) -> Result<UpdateRunResult, String> {
    let remote = fetch_latest_remote_version(repo_url, channel, timeout_ms, env, Some(client))?;
    let prev_state = read_update_state(env, Some(plugin_dir));
    if let Some(hijack_err) = detect_tag_hijack(
        &prev_state,
        &remote.git_ref,
        remote.commit_sha.as_deref(),
        remote.tag_object_sha.as_deref(),
    ) {
        return Err(hijack_err);
    }

    let compare_url = build_github_compare_url(
        repo_url,
        current_version,
        Some(&remote.git_ref),
        remote.commit_sha.as_deref(),
    );
    let updated_known_tags = merge_known_tag_commits(
        prev_state.known_tag_commits.as_ref(),
        &remote.git_ref,
        remote.commit_sha.as_deref(),
    );

    let has_newer_semver = remote
        .version
        .as_deref()
        .is_some_and(|v| compare_semver(v, current_version) == Ordering::Greater);
    let has_newer_main = remote.version.is_none()
        && remote.commit_sha.as_deref().is_some_and(|sha| {
            !sha.is_empty() && prev_state.last_applied_commit.as_deref() != Some(sha)
        });

    if !opts.force && !has_newer_semver && !has_newer_main {
        let clear_stale_skip = prev_state
            .skipped_version
            .as_deref()
            .is_some_and(|s| compare_semver(s, current_version) != Ordering::Greater);
        let latest = remote
            .version
            .clone()
            .unwrap_or_else(|| current_version.to_string());
        write_update_state(
            UpdateStatePatch {
                last_check_at: Some(Some(timestamp.to_string())),
                latest_version: Some(Some(latest.clone())),
                latest_ref: Some(Some(remote.git_ref.clone())),
                available_version: Some(None),
                available_ref: Some(None),
                available_commit: Some(None),
                available_release_url: Some(None),
                available_install_kind: Some(None),
                available_reason: Some(None),
                known_tag_commits: Some(updated_known_tags),
                skipped_version: if clear_stale_skip { Some(None) } else { None },
                last_error: Some(None),
                ..UpdateStatePatch::default()
            },
            env,
            Some(plugin_dir),
        )?;
        return Ok(UpdateRunResult {
            status: UpdateRunStatus::UpToDate,
            current_version: current_version.to_string(),
            latest_version: Some(latest),
            latest_ref: Some(remote.git_ref),
            commit_sha: remote.commit_sha,
            release_url: remote.release_url,
            compare_url,
            checksum_verified: None,
            published_at: remote.published_at,
            install_kind,
            message: format!("agy-fast v{current_version} is already up to date."),
            error: None,
        });
    }

    let is_skipped_bg = opts.background
        && !opts.force
        && remote
            .version
            .as_deref()
            .is_some_and(|v| prev_state.skipped_version.as_deref() == Some(v));

    let effective_notify_only = opts.check_only
        || is_skipped_bg
        || (opts.background && settings.mode == AutoUpdateMode::Notify)
        || matches!(
            install_kind,
            InstallKind::Symlink | InstallKind::GitDirty | InstallKind::DevSource
        );

    if effective_notify_only {
        let reason = match install_kind {
            InstallKind::Symlink => Some("linked dev install"),
            InstallKind::GitDirty => Some("uncommitted local changes"),
            InstallKind::DevSource => Some("local source repo"),
            InstallKind::Copied | InstallKind::GitClone => {
                if is_skipped_bg {
                    Some("skipped by user")
                } else if settings.mode == AutoUpdateMode::Notify {
                    Some("notify mode")
                } else {
                    None
                }
            }
        };

        let should_clear_skip = prev_state.skipped_version.as_deref().is_some_and(|skip| {
            remote
                .version
                .as_deref()
                .is_some_and(|rv| compare_semver(rv, skip) == Ordering::Greater)
                || compare_semver(skip, current_version) != Ordering::Greater
        });

        write_update_state(
            UpdateStatePatch {
                last_check_at: Some(Some(timestamp.to_string())),
                latest_version: Some(remote.version.clone()),
                latest_ref: Some(Some(remote.git_ref.clone())),
                available_version: Some(remote.version.clone()),
                available_ref: Some(Some(remote.git_ref.clone())),
                available_commit: Some(remote.commit_sha.clone()),
                available_release_url: Some(remote.release_url.clone()),
                available_install_kind: Some(Some(install_kind)),
                available_reason: Some(reason.map(str::to_string)),
                known_tag_commits: Some(updated_known_tags),
                skipped_version: if should_clear_skip { Some(None) } else { None },
                last_error: Some(None),
                ..UpdateStatePatch::default()
            },
            env,
            Some(plugin_dir),
        )?;

        let reason_suffix = reason.map_or_else(String::new, |r| format!(" ({r})"));
        let message = if let Some(ver) = &remote.version {
            format!("Update available: v{current_version} -> v{ver}{reason_suffix}.")
        } else {
            format!(
                "Update available on branch '{}'{reason_suffix}.",
                remote.git_ref
            )
        };
        return Ok(UpdateRunResult {
            status: UpdateRunStatus::Available,
            current_version: current_version.to_string(),
            latest_version: remote.version,
            latest_ref: Some(remote.git_ref),
            commit_sha: remote.commit_sha,
            release_url: remote.release_url,
            compare_url,
            checksum_verified: None,
            published_at: remote.published_at,
            install_kind,
            message,
            error: None,
        });
    }

    if is_native_rust_plugin_install(plugin_dir) {
        let safe_repo_url = validate_repo_url(repo_url)?;
        if install_kind == InstallKind::Copied
            && remote.version.is_some()
            && let Some(slug) = extract_github_slug(&safe_repo_url)
            && !native_update::candidate_release_archive_names().is_empty()
        {
            let staging_dir = paths.cache_dir.join(format!(
                "staging-native-{}-{}",
                std::process::id(),
                now_epoch_ms()
            ));
            *staging_dir_out = Some(staging_dir.clone());
            return native_update::apply_native_release_update(
                &native_update::NativeUpdateContext {
                    plugin_dir,
                    staging_dir: &staging_dir,
                    slug: &slug,
                    remote: &remote,
                    current_version,
                    install_kind,
                    updated_known_tags,
                    compare_url,
                    explicit_checksums: opts.checksums_text.as_deref(),
                    timeout_ms,
                    timestamp,
                    env,
                    client,
                },
            );
        }

        let native_reason = "native Rust install; manual update required";
        write_update_state(
            UpdateStatePatch {
                last_check_at: Some(Some(timestamp.to_string())),
                latest_version: Some(remote.version.clone()),
                latest_ref: Some(Some(remote.git_ref.clone())),
                available_version: Some(remote.version.clone()),
                available_ref: Some(Some(remote.git_ref.clone())),
                available_commit: Some(remote.commit_sha.clone()),
                available_release_url: Some(remote.release_url.clone()),
                available_install_kind: Some(Some(install_kind)),
                available_reason: Some(Some(native_reason.to_string())),
                known_tag_commits: Some(updated_known_tags),
                last_error: Some(None),
                ..UpdateStatePatch::default()
            },
            env,
            Some(plugin_dir),
        )?;
        let version_label = remote.version.as_deref().map_or_else(
            || format!("branch '{}'", remote.git_ref),
            |ver| format!("v{current_version} -> v{ver}"),
        );
        let message = format!(
            "Update available ({version_label}), but automatic updates for native installs require a published GitHub release tag on a copied install. Update via GitHub Releases ({NATIVE_RELEASES_URL}) or rebuild with `cargo build --release` and re-run `./scripts/cutover.sh --yes`."
        );
        return Ok(UpdateRunResult {
            status: UpdateRunStatus::ManualUpdateRequired,
            current_version: current_version.to_string(),
            latest_version: remote.version,
            latest_ref: Some(remote.git_ref),
            commit_sha: remote.commit_sha,
            release_url: remote.release_url,
            compare_url,
            checksum_verified: None,
            published_at: remote.published_at,
            install_kind,
            message,
            error: None,
        });
    }

    let staging_dir =
        paths
            .cache_dir
            .join(format!("staging-{}-{}", std::process::id(), now_epoch_ms()));
    *staging_dir_out = Some(staging_dir.clone());
    let _ = ensure_private_cache_dir(&paths.cache_dir)?;
    let git_env = non_interactive_git_env(env);
    let safe_repo_url = validate_repo_url(repo_url)?;
    let staging_str = staging_dir.to_string_lossy().into_owned();

    let clone_args: Vec<&str> = if remote.git_ref == "HEAD" {
        vec![
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.eol=lf",
            "clone",
            "--depth",
            "1",
            "--",
            &safe_repo_url,
            &staging_str,
        ]
    } else {
        vec![
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.eol=lf",
            "clone",
            "--depth",
            "1",
            "--branch",
            &remote.git_ref,
            "--",
            &safe_repo_url,
            &staging_str,
        ]
    };

    let clone_res = exec_hardened_git_with_timeout(
        &clone_args,
        &paths.cache_dir,
        timeout_ms.max(30_000),
        &git_env,
    );
    if clone_res.error.is_some() || clone_res.timed_out || clone_res.exit_code != Some(0) {
        let stderr = clone_res.stderr.trim();
        return Err(if !stderr.is_empty() {
            stderr.to_string()
        } else if let Some(err) = clone_res.error {
            err
        } else {
            format!("git clone failed for {}", remote.git_ref)
        });
    }

    let head_rev =
        exec_hardened_git_with_timeout(&["rev-parse", "HEAD"], &staging_dir, 5_000, &git_env);
    let staged_commit_sha =
        if head_rev.error.is_none() && !head_rev.timed_out && head_rev.exit_code == Some(0) {
            normalize_commit_sha(Some(&head_rev.stdout))
        } else {
            None
        };
    let expected_commit_sha = normalize_commit_sha(remote.commit_sha.as_deref());
    if let Some(exp) = expected_commit_sha.as_deref()
        && staged_commit_sha.as_deref() != Some(exp)
    {
        return Err(if let Some(got) = staged_commit_sha.as_deref() {
            format!(
                "Security check failed: cloned '{}' resolved to commit {}, expected {} (possible tag hijack during fetch).",
                remote.git_ref,
                short_sha(got, 12),
                short_sha(exp, 12),
            )
        } else {
            format!(
                "Security check failed: unable to verify cloned HEAD commit for '{}' (expected {}).",
                remote.git_ref,
                short_sha(exp, 12),
            )
        });
    }
    if let Some(hijack_err) = detect_tag_hijack(
        &prev_state,
        &remote.git_ref,
        staged_commit_sha.as_deref(),
        remote.tag_object_sha.as_deref(),
    ) {
        return Err(hijack_err);
    }

    let effective_commit_sha = staged_commit_sha
        .or(expected_commit_sha)
        .or(remote.commit_sha.clone());
    let final_known_tags = merge_known_tag_commits(
        updated_known_tags.as_ref(),
        &remote.git_ref,
        effective_commit_sha.as_deref(),
    );

    let mut checksum_verified = false;
    let require_checksums = is_checksums_required(env);
    let mut checksums_text = opts.checksums_text.clone();
    if checksums_text.is_none() {
        if remote.version.is_none() {
            if require_checksums {
                return Err(format!(
                    "SHA256SUMS.txt verification required (set AGY_FAST_REQUIRE_CHECKSUMS=0 to explicitly allow unverified legacy updates), but ref '{}' has no release tag or SHA256SUMS.txt asset.",
                    remote.git_ref
                ));
            }
        } else if extract_github_slug(&safe_repo_url).is_some() {
            match fetch_release_checksums_asset(&safe_repo_url, &remote.git_ref, timeout_ms, client)
            {
                ChecksumsAssetResult::Found(text) => checksums_text = Some(text),
                ChecksumsAssetResult::Error { reason, fatal } if fatal || require_checksums => {
                    return Err(if require_checksums {
                        format!(
                            "SHA256SUMS.txt verification required (set AGY_FAST_REQUIRE_CHECKSUMS=0 to explicitly allow unverified legacy updates): {reason}"
                        )
                    } else {
                        format!("Security check failed: {reason}")
                    });
                }
                ChecksumsAssetResult::Missing | ChecksumsAssetResult::Error { .. }
                    if require_checksums =>
                {
                    return Err(format!(
                        "SHA256SUMS.txt verification required (set AGY_FAST_REQUIRE_CHECKSUMS=0 to explicitly allow unverified legacy updates), but release '{}' has no SHA256SUMS.txt asset.",
                        remote.git_ref
                    ));
                }
                ChecksumsAssetResult::Missing | ChecksumsAssetResult::Error { .. } => {}
            }
        } else if require_checksums {
            return Err(format!(
                "SHA256SUMS.txt verification required (set AGY_FAST_REQUIRE_CHECKSUMS=0 to explicitly allow unverified legacy updates), but update source '{safe_repo_url}' does not publish GitHub release checksums."
            ));
        }
    }

    if let Some(text) = checksums_text.as_deref() {
        let sum_check = verify_staged_checksums(
            &staging_dir,
            text,
            remote.version.as_ref().map(|_| remote.git_ref.as_str()),
            effective_commit_sha.as_deref(),
        );
        if !sum_check.ok {
            return Err(format!(
                "Security check failed: {}",
                sum_check
                    .reason
                    .unwrap_or_else(|| "SHA256SUMS.txt verification failed".to_string())
            ));
        }
        checksum_verified = true;
    }

    let staged_check = verify_staged_plugin(&staging_dir, env);
    if !staged_check.ok {
        return Err(staged_check
            .reason
            .unwrap_or_else(|| "Staged plugin validation failed".to_string()));
    }

    if !opts.force
        && remote.version.is_none()
        && (compare_semver(&staged_check.version, current_version) == Ordering::Less
            || (compare_semver(&staged_check.version, current_version) == Ordering::Equal
                && prev_state.last_applied_commit.is_none()))
    {
        write_update_state(
            UpdateStatePatch {
                last_check_at: Some(Some(timestamp.to_string())),
                latest_version: Some(Some(staged_check.version.clone())),
                latest_ref: Some(Some(remote.git_ref.clone())),
                available_version: Some(None),
                available_ref: Some(None),
                available_commit: Some(None),
                available_release_url: Some(None),
                available_install_kind: Some(None),
                available_reason: Some(None),
                last_applied_commit: Some(effective_commit_sha.clone()),
                known_tag_commits: Some(final_known_tags),
                last_error: Some(None),
                ..UpdateStatePatch::default()
            },
            env,
            Some(plugin_dir),
        )?;
        return Ok(UpdateRunResult {
            status: UpdateRunStatus::UpToDate,
            current_version: current_version.to_string(),
            latest_version: Some(staged_check.version),
            latest_ref: Some(remote.git_ref),
            commit_sha: effective_commit_sha,
            release_url: remote.release_url,
            compare_url,
            checksum_verified: Some(checksum_verified),
            published_at: remote.published_at,
            install_kind,
            message: format!("agy-fast v{current_version} is already up to date."),
            error: None,
        });
    }

    if install_kind == InstallKind::GitClone {
        let fetch_res = exec_hardened_git_with_timeout(
            &["fetch", "--depth", "1", &staging_str, "HEAD"],
            plugin_dir,
            timeout_ms.max(20_000),
            &git_env,
        );
        if fetch_res.error.is_some() || fetch_res.timed_out || fetch_res.exit_code != Some(0) {
            let stderr = fetch_res.stderr.trim();
            return Err(if !stderr.is_empty() {
                stderr.to_string()
            } else if let Some(err) = fetch_res.error {
                err
            } else if fetch_res.timed_out {
                "git fetch timed out in plugin clone".to_string()
            } else {
                "git fetch failed in plugin clone".to_string()
            });
        }
        let checkout_res = exec_hardened_git_with_timeout(
            &["checkout", "-q", "FETCH_HEAD"],
            plugin_dir,
            10_000,
            &git_env,
        );
        if checkout_res.error.is_some()
            || checkout_res.timed_out
            || checkout_res.exit_code != Some(0)
        {
            let stderr = checkout_res.stderr.trim();
            return Err(if !stderr.is_empty() {
                stderr.to_string()
            } else if let Some(err) = checkout_res.error {
                err
            } else if checkout_res.timed_out {
                "git checkout timed out in plugin clone".to_string()
            } else {
                "git checkout failed in plugin clone".to_string()
            });
        }
    } else {
        let existing_mcp =
            read_json_object::<serde_json::Map<String, Value>>(&plugin_dir.join("mcp_config.json"));
        let existing_cmd = existing_mcp
            .as_ref()
            .and_then(|m| m.get("mcpServers"))
            .and_then(|s| s.get("fast"))
            .and_then(|f| f.get("command"))
            .and_then(Value::as_str);
        let resolved_node = resolve_node_command_for_plugin(&settings.node_path, env, existing_cmd);
        apply_tool_loading_to_mcp_config(
            &staging_dir,
            settings.tool_loading,
            settings.tool_profile,
            Some(&resolved_node),
        )?;
        apply_node_command_to_hooks_config(&staging_dir, &resolved_node)?;

        let mut default_rules_backup: Option<String> = None;
        if settings.rules_profile == RulesProfile::Compact {
            let staged_rules_path = staging_dir.join("rules").join("AGENTS.md");
            if let Ok(staged_default) = fs::read_to_string(&staged_rules_path)
                && !staged_default.contains(COMPACT_RULES_MARKER)
            {
                default_rules_backup = Some(staged_default);
            }
            write_text_atomically(&staged_rules_path, &render_compact_plugin_rules())?;
        }
        sync_runtime_files_atomically(&staging_dir, plugin_dir)?;
        let backup_path = plugin_dir.join("scripts").join(".rules-default.md");
        if settings.rules_profile == RulesProfile::Compact
            && let Some(backup) = default_rules_backup
        {
            write_text_atomically(&backup_path, &backup)?;
        } else if settings.rules_profile == RulesProfile::Default {
            let _ = fs::remove_file(&backup_path);
        }
    }

    write_update_state(
        UpdateStatePatch {
            last_check_at: Some(Some(timestamp.to_string())),
            latest_version: Some(Some(staged_check.version.clone())),
            latest_ref: Some(Some(remote.git_ref.clone())),
            available_version: Some(None),
            available_ref: Some(None),
            available_commit: Some(None),
            available_release_url: Some(None),
            available_install_kind: Some(None),
            available_reason: Some(None),
            skipped_version: Some(None),
            last_applied_version: Some(Some(staged_check.version.clone())),
            last_applied_from: Some(Some(current_version.to_string())),
            last_applied_at: Some(Some(timestamp.to_string())),
            last_applied_commit: Some(effective_commit_sha.clone()),
            known_tag_commits: Some(final_known_tags),
            // Keep the SessionStart reload reminder pending; the direct updater command does
            // not deliver reload guidance on its own.
            notified_applied_version: Some(None),
            last_error: Some(None),
            ..UpdateStatePatch::default()
        },
        env,
        Some(plugin_dir),
    )?;

    let verified_suffix = if checksum_verified {
        ", SHA-256 verified"
    } else {
        ""
    };
    Ok(UpdateRunResult {
        status: UpdateRunStatus::Updated,
        current_version: current_version.to_string(),
        latest_version: Some(staged_check.version.clone()),
        latest_ref: Some(remote.git_ref),
        commit_sha: effective_commit_sha,
        release_url: remote.release_url,
        compare_url,
        checksum_verified: Some(checksum_verified),
        published_at: remote.published_at,
        install_kind,
        message: format!(
            "Updated agy-fast v{current_version} -> v{} ({}{verified_suffix}).",
            staged_check.version,
            install_kind.as_str(),
        ),
        error: None,
    })
}
