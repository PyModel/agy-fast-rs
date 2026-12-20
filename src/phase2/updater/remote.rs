use std::cmp::Ordering;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::utils::fs_utils::{
    HARDENED_GIT_CONFIG_ARGS, is_native_rust_plugin_install, read_regular_file_nofollow_bounded,
    resolve_path,
};

use super::checksum::{compare_semver, parse_semver, pick_latest_semver_tag};
use super::has_control_chars;
use super::http::{HttpClient, percent_encode_component};
use super::state::{read_json_object, resolve_node_command_for_plugin};
use super::types::{
    EnvMap, GITHUB_SLUG_RE, InstallKind, MAX_CHILD_PIPE_BYTES, MAX_STAGED_FILE_BYTES,
    PIPE_JOIN_TIMEOUT, REPO_FILE_RE, REPO_LOCAL_RE, REPO_SCHEME_RE, REPO_SCP_RE, RemoteVersionInfo,
    RemoteVersionSource, StagedVerifyResult, UPDATER_OPTIONAL_FILES, UPDATER_RUNTIME_FILES,
    UpdateChannel,
};

pub(crate) struct ExecResult {
    pub(crate) exit_code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) timed_out: bool,
    pub(crate) error: Option<String>,
}

pub(super) fn non_interactive_git_env(base: &EnvMap) -> EnvMap {
    let mut out = base.clone();
    out.insert("GIT_TERMINAL_PROMPT".to_string(), "0".to_string());
    out.insert("GIT_ASKPASS".to_string(), String::new());
    out.insert("SSH_ASKPASS".to_string(), String::new());
    out.insert(
        "GIT_SSH_COMMAND".to_string(),
        base.get("GIT_SSH_COMMAND")
            .cloned()
            .unwrap_or_else(|| "ssh -o BatchMode=yes".to_string()),
    );
    out
}

fn spawn_bounded_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(reader) = pipe {
            let _ = reader.take(MAX_CHILD_PIPE_BYTES).read_to_end(&mut buf);
        }
        let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    rx
}

pub(crate) fn exec_binary_with_timeout(
    bin: &str,
    args: &[&str],
    cwd: &Path,
    timeout_ms: u64,
    env: &EnvMap,
) -> ExecResult {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return ExecResult {
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
                error: Some(err.to_string()),
            };
        }
    };

    let stdout_rx = spawn_bounded_pipe_reader(child.stdout.take());
    let stderr_rx = spawn_bounded_pipe_reader(child.stderr.take());

    let mut timed_out = false;
    let exit_code = match crate::phase2::installer::agy_cli::wait_child_with_timeout(
        &mut child,
        Duration::from_millis(timeout_ms),
    ) {
        crate::phase2::installer::agy_cli::ChildWaitOutcome::Exited(status) => status.code(),
        crate::phase2::installer::agy_cli::ChildWaitOutcome::TimedOut => {
            timed_out = true;
            None
        }
        crate::phase2::installer::agy_cli::ChildWaitOutcome::Error(_) => None,
    };

    let join_deadline = Instant::now() + PIPE_JOIN_TIMEOUT;
    let stdout = stdout_rx
        .recv_timeout(join_deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_default();
    let stderr = stderr_rx
        .recv_timeout(join_deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_default();
    ExecResult {
        exit_code,
        stdout,
        stderr,
        timed_out,
        error: None,
    }
}

pub(super) fn exec_hardened_git_with_timeout(
    git_args: &[&str],
    cwd: &Path,
    timeout_ms: u64,
    env: &EnvMap,
) -> ExecResult {
    let mut full_args: Vec<&str> =
        Vec::with_capacity(HARDENED_GIT_CONFIG_ARGS.len() + 4 + git_args.len());
    full_args.extend_from_slice(HARDENED_GIT_CONFIG_ARGS);
    full_args.extend_from_slice(&[
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "protocol.ext.allow=never",
    ]);
    full_args.extend_from_slice(git_args);
    exec_binary_with_timeout("git", &full_args, cwd, timeout_ms, env)
}

#[must_use]
pub fn detect_install_kind(plugin_dir: &Path, env: &EnvMap) -> InstallKind {
    let resolved = resolve_path(&plugin_dir.to_string_lossy(), None);
    let Ok(lst) = fs::symlink_metadata(&resolved) else {
        return InstallKind::Copied;
    };
    if lst.file_type().is_symlink() {
        return InstallKind::Symlink;
    }

    let norm = resolved
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let is_plugin_install_dir =
        norm.ends_with("/plugins/agy-fast") || norm.contains("/plugins/agy-fast/");

    if resolved.join(".git").exists() {
        let git_env = non_interactive_git_env(env);
        let status_res =
            exec_hardened_git_with_timeout(&["status", "--porcelain"], &resolved, 4_000, &git_env);
        if status_res.error.is_some()
            || status_res.timed_out
            || status_res.exit_code != Some(0)
            || !status_res.stdout.trim().is_empty()
        {
            return InstallKind::GitDirty;
        }
        return if is_plugin_install_dir {
            InstallKind::GitClone
        } else {
            InstallKind::DevSource
        };
    }

    if !is_plugin_install_dir && resolved.join("src").exists() {
        return InstallKind::DevSource;
    }
    InstallKind::Copied
}

pub fn extract_github_slug(repo_url: &str) -> Option<String> {
    let caps = GITHUB_SLUG_RE.as_ref()?.captures(repo_url.trim())?;
    let slug = caps.get(1)?.as_str();
    if slug.contains("..") {
        return None;
    }
    Some(slug.to_string())
}

pub fn build_github_release_url(
    repo_url: &str,
    git_ref: Option<&str>,
    commit_sha: Option<&str>,
) -> Option<String> {
    let slug = extract_github_slug(repo_url)?;
    let trimmed_ref = git_ref.map(str::trim).filter(|s| !s.is_empty());
    if let Some(r) = trimmed_ref
        && parse_semver(r).is_some()
    {
        return Some(format!(
            "https://github.com/{slug}/releases/tag/{}",
            percent_encode_component(r)
        ));
    }
    if let Some(sha) = commit_sha.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(format!(
            "https://github.com/{slug}/commit/{}",
            percent_encode_component(sha)
        ));
    }
    if let Some(r) = trimmed_ref {
        return Some(format!(
            "https://github.com/{slug}/tree/{}",
            percent_encode_component(r)
        ));
    }
    Some(format!("https://github.com/{slug}/releases"))
}

pub fn build_github_compare_url(
    repo_url: &str,
    from_version: &str,
    to_ref: Option<&str>,
    to_commit_sha: Option<&str>,
) -> Option<String> {
    let slug = extract_github_slug(repo_url)?;
    let (maj, min, pat) = parse_semver(from_version)?;
    let from_tag = format!("v{maj}.{min}.{pat}");
    let trimmed_ref = to_ref.map(str::trim).filter(|s| !s.is_empty());
    let to_target = if let Some(r) = trimmed_ref
        && parse_semver(r).is_some()
    {
        Some(r)
    } else {
        to_commit_sha
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(trimmed_ref)
    }?;
    if to_target == from_tag {
        return None;
    }
    Some(format!(
        "https://github.com/{slug}/compare/{}...{}",
        percent_encode_component(&from_tag),
        percent_encode_component(to_target)
    ))
}

fn sanitize_github_html_url(raw: Option<&str>, fallback: Option<String>) -> Option<String> {
    if let Some(s) = raw {
        let trimmed = s.trim();
        if trimmed
            .get(..19)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://github.com/"))
        {
            return Some(trimmed.to_string());
        }
    }
    fallback
}

pub fn is_valid_repo_url_format(trimmed: &str) -> bool {
    if trimmed.is_empty() || trimmed.starts_with('-') || has_control_chars(trimmed) {
        return false;
    }
    REPO_SCHEME_RE
        .as_ref()
        .is_some_and(|re| re.is_match(trimmed))
        || REPO_FILE_RE.as_ref().is_some_and(|re| re.is_match(trimmed))
        || REPO_SCP_RE.as_ref().is_some_and(|re| re.is_match(trimmed))
        || REPO_LOCAL_RE
            .as_ref()
            .is_some_and(|re| re.is_match(trimmed))
}

pub fn validate_repo_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if !is_valid_repo_url_format(trimmed) {
        return Err(format!("Invalid update repository URL: {raw}"));
    }
    Ok(trimmed.to_string())
}

pub fn fetch_latest_remote_version(
    repo_url: &str,
    channel: UpdateChannel,
    timeout_ms: u64,
    env: &EnvMap,
    client: Option<&dyn HttpClient>,
) -> Result<RemoteVersionInfo, String> {
    let safe_repo_url = validate_repo_url(repo_url)?;
    let git_env = non_interactive_git_env(env);
    let slug = extract_github_slug(&safe_repo_url);
    let gh_headers = [
        ("Accept", "application/vnd.github+json"),
        ("User-Agent", "agy-fast-updater"),
    ];
    let tmp_dir = std::env::temp_dir();
    let mut git_unavailable_or_failed = false;

    if channel == UpdateChannel::Release {
        let mut confirmed_untagged = false;
        let tags_res = exec_hardened_git_with_timeout(
            &["ls-remote", "--tags", "--", &safe_repo_url],
            &tmp_dir,
            timeout_ms,
            &git_env,
        );
        if tags_res.error.is_none() && !tags_res.timed_out && tags_res.exit_code == Some(0) {
            if let Some(latest) = pick_latest_semver_tag(&tags_res.stdout) {
                let release_url = build_github_release_url(
                    &safe_repo_url,
                    Some(&latest.tag),
                    Some(&latest.commit_sha),
                );
                return Ok(RemoteVersionInfo {
                    git_ref: latest.tag,
                    version: Some(latest.version),
                    commit_sha: Some(latest.commit_sha),
                    tag_object_sha: latest.tag_object_sha,
                    release_url,
                    published_at: None,
                    source: RemoteVersionSource::GitTags,
                });
            }
            confirmed_untagged = true;
        } else {
            git_unavailable_or_failed = true;
            let (Some(slug_str), Some(http)) = (slug.as_deref(), client) else {
                let stderr = tags_res.stderr.trim();
                let msg = if !stderr.is_empty() {
                    stderr.to_string()
                } else if let Some(err) = tags_res.error {
                    err
                } else if tags_res.timed_out {
                    format!("Timed out checking releases from: {safe_repo_url}")
                } else {
                    format!("Unable to reach update source: {safe_repo_url}")
                };
                return Err(msg);
            };

            let rel_url = format!("https://api.github.com/repos/{slug_str}/releases/latest");
            let rel_res = http.get(&rel_url, &gh_headers, timeout_ms)?;
            let check_tags_api = if (200..300).contains(&rel_res.status) {
                let json: Value =
                    serde_json::from_str(&rel_res.body).map_err(|err| err.to_string())?;
                if let Some(tag_name) = json.get("tag_name").and_then(Value::as_str)
                    && let Some((maj, min, pat)) = parse_semver(tag_name)
                {
                    let tag = tag_name.trim().to_string();
                    let fallback = build_github_release_url(&safe_repo_url, Some(&tag), None);
                    return Ok(RemoteVersionInfo {
                        git_ref: tag,
                        version: Some(format!("{maj}.{min}.{pat}")),
                        commit_sha: None,
                        tag_object_sha: None,
                        release_url: sanitize_github_html_url(
                            json.get("html_url").and_then(Value::as_str),
                            fallback,
                        ),
                        published_at: json
                            .get("published_at")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        source: RemoteVersionSource::GithubApi,
                    });
                }
                true
            } else if rel_res.status == 404 {
                true
            } else {
                return Err(format!(
                    "GitHub releases API returned HTTP {} for {slug_str}",
                    rel_res.status
                ));
            };

            if check_tags_api {
                let tags_url = format!("https://api.github.com/repos/{slug_str}/tags?per_page=30");
                let tags_api_res = http.get(&tags_url, &gh_headers, timeout_ms)?;
                if !(200..300).contains(&tags_api_res.status) {
                    return Err(format!(
                        "GitHub tags API returned HTTP {} for {slug_str}",
                        tags_api_res.status
                    ));
                }
                let raw_tags: Value =
                    serde_json::from_str(&tags_api_res.body).map_err(|err| err.to_string())?;
                let Some(arr) = raw_tags.as_array() else {
                    return Err(format!("Invalid GitHub tags API response for {slug_str}"));
                };
                let mut best: Option<(String, String, Option<String>)> = None;
                for item in arr {
                    let Some(name) = item.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some((maj, min, pat)) = parse_semver(name) else {
                        continue;
                    };
                    let version = format!("{maj}.{min}.{pat}");
                    let is_newer = best
                        .as_ref()
                        .is_none_or(|b| compare_semver(&version, &b.1) == Ordering::Greater);
                    if is_newer {
                        let sha = item
                            .get("commit")
                            .and_then(|c| c.get("sha"))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        best = Some((name.trim().to_string(), version, sha));
                    }
                }
                if let Some((tag, version, commit_sha)) = best {
                    let release_url =
                        build_github_release_url(&safe_repo_url, Some(&tag), commit_sha.as_deref());
                    return Ok(RemoteVersionInfo {
                        git_ref: tag,
                        version: Some(version),
                        commit_sha,
                        tag_object_sha: None,
                        release_url,
                        published_at: None,
                        source: RemoteVersionSource::GithubApi,
                    });
                }
                confirmed_untagged = true;
            }
        }

        if !confirmed_untagged {
            return Err(format!(
                "Unable to determine release version from: {safe_repo_url}"
            ));
        }
    }

    let mut head_err = String::new();
    if !git_unavailable_or_failed {
        let head_res = exec_hardened_git_with_timeout(
            &["ls-remote", "--", &safe_repo_url, "refs/heads/main", "HEAD"],
            &tmp_dir,
            timeout_ms,
            &git_env,
        );
        if head_res.error.is_none() && !head_res.timed_out && head_res.exit_code == Some(0) {
            let mut entries: Vec<(&str, &str)> = Vec::new();
            for line in head_res.stdout.lines() {
                let mut parts = line.split_whitespace();
                if let (Some(sha), Some(r)) = (parts.next(), parts.next())
                    && !sha.is_empty()
                {
                    entries.push((sha, r));
                }
            }
            let main_entry = entries
                .iter()
                .find(|&&(_, r)| r == "refs/heads/main")
                .copied();
            if let Some((sha, _)) = main_entry.or_else(|| entries.first().copied()) {
                let git_ref = if main_entry.is_some() { "main" } else { "HEAD" };
                return Ok(RemoteVersionInfo {
                    git_ref: git_ref.to_string(),
                    version: None,
                    commit_sha: Some(sha.to_string()),
                    tag_object_sha: None,
                    release_url: build_github_release_url(&safe_repo_url, Some(git_ref), Some(sha)),
                    published_at: None,
                    source: RemoteVersionSource::GitMain,
                });
            }
        }
        let stderr = head_res.stderr.trim();
        if !stderr.is_empty() {
            head_err = stderr.to_string();
        } else if let Some(err) = head_res.error {
            head_err = err;
        } else if head_res.timed_out {
            head_err = format!("Timed out checking main branch from: {safe_repo_url}");
        }
    }

    if let (Some(slug_str), Some(http)) = (slug.as_deref(), client) {
        let url = format!("https://api.github.com/repos/{slug_str}/commits/main");
        let commit_res = http.get(&url, &gh_headers, timeout_ms)?;
        if !(200..300).contains(&commit_res.status) {
            return Err(format!(
                "GitHub commits API returned HTTP {} for {slug_str}",
                commit_res.status
            ));
        }
        let json: Value = serde_json::from_str(&commit_res.body).map_err(|err| err.to_string())?;
        if let Some(sha) = json
            .get("sha")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let published_at = json
                .pointer("/commit/committer/date")
                .or_else(|| json.pointer("/commit/author/date"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let fallback = build_github_release_url(&safe_repo_url, Some("main"), Some(sha));
            return Ok(RemoteVersionInfo {
                git_ref: "main".to_string(),
                version: None,
                commit_sha: Some(sha.to_string()),
                tag_object_sha: None,
                release_url: sanitize_github_html_url(
                    json.get("html_url").and_then(Value::as_str),
                    fallback,
                ),
                published_at,
                source: RemoteVersionSource::GithubApi,
            });
        }
    }

    Err(if head_err.is_empty() {
        format!("Unable to reach update source: {safe_repo_url}")
    } else {
        head_err
    })
}

pub(crate) fn run_mcp_smoke_check(
    target_path: &Path,
    is_native_binary: bool,
    env: &EnvMap,
) -> bool {
    let mut clean_env = env.clone();
    if cfg!(windows) {
        clean_env.retain(|k, _| {
            !k.eq_ignore_ascii_case("AGY_FAST_TOOLS")
                && !k.eq_ignore_ascii_case("AGY_FAST_TELEMETRY")
        });
    } else {
        clean_env.remove("AGY_FAST_TOOLS");
    }
    clean_env.insert(String::from("AGY_FAST_TELEMETRY"), String::from("0"));

    let mut cmd = if is_native_binary {
        Command::new(target_path)
    } else {
        let node_bin = resolve_node_command_for_plugin("auto", &clean_env, None);
        let mut c = Command::new(node_bin);
        c.arg(target_path);
        c
    };
    cmd.env_clear()
        .envs(&clean_env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let Ok(mut child) = cmd.spawn() else {
        return false;
    };

    if let Some(mut stdin) = child.stdin.take() {
        let init_msg = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"updater","version":"1"}}}"#;
        let list_msg = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
        let _ = writeln!(stdin, "{init_msg}\n{list_msg}");
    }

    let stdout_rx = spawn_bounded_pipe_reader(child.stdout.take());

    let ok_exit = matches!(
        crate::phase2::installer::agy_cli::wait_child_with_timeout(&mut child, Duration::from_secs(6)),
        crate::phase2::installer::agy_cli::ChildWaitOutcome::Exited(status) if status.success()
    );

    let stdout = stdout_rx
        .recv_timeout(PIPE_JOIN_TIMEOUT)
        .unwrap_or_default();
    if !ok_exit {
        return false;
    }

    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val.get("id").and_then(Value::as_i64) == Some(2)
            && let Some(tools) = val.pointer("/result/tools").and_then(Value::as_array)
        {
            return tools.len() >= 4;
        }
    }
    false
}

pub fn verify_staged_plugin(staging_dir: &Path, env: &EnvMap) -> StagedVerifyResult {
    for &rel in UPDATER_RUNTIME_FILES {
        if !staging_dir.join(rel).exists() {
            return StagedVerifyResult {
                ok: false,
                version: "0.0.0".to_string(),
                reason: Some(format!("Missing required file: {rel}")),
            };
        }
    }

    let manifest =
        read_json_object::<serde_json::Map<String, Value>>(&staging_dir.join("plugin.json"));
    let Some(m) = manifest else {
        return StagedVerifyResult {
            ok: false,
            version: "0.0.0".to_string(),
            reason: Some("Invalid staged plugin.json manifest".to_string()),
        };
    };
    let name_ok = m.get("name").and_then(Value::as_str) == Some("agy-fast");
    let version = m
        .get("version")
        .and_then(Value::as_str)
        .filter(|v| parse_semver(v).is_some())
        .map(str::to_string);
    let (true, Some(ver)) = (name_ok, version) else {
        return StagedVerifyResult {
            ok: false,
            version: "0.0.0".to_string(),
            reason: Some("Invalid staged plugin.json manifest".to_string()),
        };
    };

    let native_bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let native_bin_path = staging_dir.join("bin").join(native_bin_name);
    let has_native_bin = fs::symlink_metadata(&native_bin_path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file());
    let (smoke_ok, smoke_reason) = if has_native_bin {
        (
            run_mcp_smoke_check(&native_bin_path, true, env),
            "Staged native MCP server smoke check failed",
        )
    } else if is_native_rust_plugin_install(staging_dir) {
        (false, "Missing native MCP server binary in staged plugin")
    } else {
        let legacy_entry = staging_dir
            .join("dist")
            .join("mcp-server")
            .with_extension("mjs");
        if legacy_entry.is_file() {
            (
                run_mcp_smoke_check(&legacy_entry, false, env),
                "Staged MCP server smoke check failed",
            )
        } else {
            (false, "Missing MCP server entrypoint in staged plugin")
        }
    };
    if !smoke_ok {
        return StagedVerifyResult {
            ok: false,
            version: ver,
            reason: Some(smoke_reason.to_string()),
        };
    }

    StagedVerifyResult {
        ok: true,
        version: ver,
        reason: None,
    }
}

fn rollback_synced_files(applied: Vec<(PathBuf, Option<PathBuf>)>) {
    for (prev_dst, prev_backup) in applied.into_iter().rev() {
        if let Some(backup) = prev_backup {
            #[cfg(windows)]
            let _ = fs::remove_file(&prev_dst);
            let _ = fs::rename(&backup, &prev_dst);
        } else {
            let _ = fs::remove_file(&prev_dst);
        }
    }
}

pub fn sync_runtime_files_atomically(src_root: &Path, dst_root: &Path) -> Result<(), String> {
    fs::create_dir_all(dst_root).map_err(|err| err.to_string())?;
    let mut to_copy: Vec<&str> = UPDATER_RUNTIME_FILES
        .iter()
        .copied()
        .filter(|&rel| rel != "plugin.json")
        .collect();
    for &opt in UPDATER_OPTIONAL_FILES {
        if fs::symlink_metadata(src_root.join(opt)).is_ok() {
            to_copy.push(opt);
        }
    }
    to_copy.push("plugin.json");

    let backup_dir = tempfile::Builder::new()
        .prefix(".agy-backup-")
        .tempdir_in(dst_root)
        .map_err(|err| err.to_string())?;
    let mut applied: Vec<(PathBuf, Option<PathBuf>)> = Vec::with_capacity(to_copy.len());

    let sync_result: Result<(), String> = (|| {
        for (seq, rel) in to_copy.into_iter().enumerate() {
            let src = src_root.join(rel);
            let dst = dst_root.join(rel);
            let bytes = read_regular_file_nofollow_bounded(&src, MAX_STAGED_FILE_BYTES, false)
                .map_err(|err| format!("Failed reading staged file {rel}: {err}"))?;
            let parent = dst
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(dst_root);
            fs::create_dir_all(parent).map_err(|err| err.to_string())?;

            let mut tmp = tempfile::Builder::new()
                .prefix(".agy-tmp-")
                .tempfile_in(parent)
                .map_err(|err| err.to_string())?;
            tmp.write_all(&bytes).map_err(|err| err.to_string())?;
            tmp.flush().map_err(|err| err.to_string())?;

            let backup = if fs::symlink_metadata(&dst).is_ok() {
                let backup_path = backup_dir.path().join(seq.to_string());
                fs::rename(&dst, &backup_path).map_err(|err| err.to_string())?;
                Some(backup_path)
            } else {
                None
            };

            if let Err(persist_err) = tmp.persist(&dst) {
                if let Some(backup_path) = backup {
                    let _ = fs::rename(&backup_path, &dst);
                }
                return Err(persist_err.error.to_string());
            }
            applied.push((dst, backup));
        }
        Ok(())
    })();

    if let Err(err) = sync_result {
        rollback_synced_files(applied);
        return Err(err);
    }
    drop(backup_dir);
    Ok(())
}
