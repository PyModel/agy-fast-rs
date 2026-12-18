//! Native pure-Rust release self-updater (`agy-fast update`).
//!
//! Downloads the platform release archive from GitHub Releases, enforces mandatory
//! constant-time SHA-256 verification against `sha256.sum` (or `<archive>.sha256`),
//! extracts safely into an isolated staging directory, runs a live MCP smoke check
//! against the new binary before touching the live plugin directory, and swaps files
//! atomically with backup/rollback (including Windows running-executable `.old` rename).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::installer::{NATIVE_BIN_NAME, bundle, rules};
use super::updater::{
    EnvMap, HttpClient, InstallKind, RemoteVersionInfo, ResolvedUpdaterSettings, UpdateRunResult,
    UpdateRunStatus, UpdateStatePatch, apply_tool_loading_to_mcp_config, constant_time_eq,
    exec_binary_with_timeout, merge_known_tag_commits, run_mcp_smoke_check, write_update_state,
};

/// Maximum native release archive size allowed during self-update (64 MiB).
pub const MAX_NATIVE_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;

const RUNTIME_BUNDLE_FILES: &[&str] = &[
    "rules/AGENTS.md",
    "assets/logo.svg",
    "mcp_config.json",
    "hooks.json",
    "plugin.json",
];

/// Return candidate `cargo-dist` release archive filenames for the current host OS and arch.
#[must_use]
pub fn candidate_release_archive_names() -> Vec<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => vec!["agy-fast-rs-aarch64-apple-darwin.tar.gz"],
        ("macos", "x86_64") => vec!["agy-fast-rs-x86_64-apple-darwin.tar.gz"],
        ("linux", "aarch64") => vec![
            "agy-fast-rs-aarch64-unknown-linux-musl.tar.gz",
            "agy-fast-rs-aarch64-unknown-linux-gnu.tar.gz",
        ],
        ("linux", "x86_64") => vec![
            "agy-fast-rs-x86_64-unknown-linux-musl.tar.gz",
            "agy-fast-rs-x86_64-unknown-linux-gnu.tar.gz",
        ],
        ("windows", "x86_64") => vec!["agy-fast-rs-x86_64-pc-windows-msvc.zip"],
        _ => Vec::new(),
    }
}

/// Parse a `sha256.sum` or `<archive>.sha256` manifest strictly into `filename -> lowercase_hex`.
pub fn parse_archive_checksums(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut entries = BTreeMap::new();
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(digest) = parts.next() else {
            continue;
        };
        let rest = line
            .get(digest.len()..)
            .unwrap_or("")
            .trim_start_matches([' ', '\t']);
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "Invalid SHA-256 digest on checksum line {}",
                idx + 1
            ));
        }
        let mut name = rest.strip_prefix('*').unwrap_or(rest).trim();
        if let Some(stripped) = name.strip_prefix("./") {
            name = stripped;
        }
        if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains('\0') {
            return Err(format!(
                "Invalid archive filename on checksum line {}",
                idx + 1
            ));
        }
        let digest_lower = digest.to_ascii_lowercase();
        if let Some(prev) = entries.get(name)
            && prev != &digest_lower
        {
            return Err(format!("Conflicting SHA-256 entries for archive '{name}'"));
        }
        entries.insert(name.to_string(), digest_lower);
    }
    Ok(entries)
}

/// Select the first host-compatible archive name present in `checksums`.
#[must_use]
pub fn select_archive_and_digest(
    checksums: &BTreeMap<String, String>,
    candidates: &[&str],
) -> Option<(String, String)> {
    for &cand in candidates {
        if let Some(digest) = checksums.get(cand) {
            return Some((cand.to_string(), digest.clone()));
        }
    }
    None
}

fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn fetch_native_checksums(
    slug: &str,
    tag: &str,
    candidates: &[&str],
    explicit_checksums: Option<&str>,
    timeout_ms: u64,
    client: &dyn HttpClient,
) -> Result<BTreeMap<String, String>, String> {
    if let Some(text) = explicit_checksums {
        return parse_archive_checksums(text);
    }
    let headers = [
        ("Accept", "application/octet-stream, text/plain;q=0.9"),
        ("User-Agent", "agy-fast-updater"),
    ];
    let sum_url = format!("https://github.com/{slug}/releases/download/{tag}/sha256.sum");
    if let Ok(res) = client.get(&sum_url, &headers, timeout_ms)
        && (200..300).contains(&res.status)
    {
        let parsed = parse_archive_checksums(&res.body)?;
        if select_archive_and_digest(&parsed, candidates).is_some() {
            return Ok(parsed);
        }
    }
    for &cand in candidates {
        let single_url = format!("https://github.com/{slug}/releases/download/{tag}/{cand}.sha256");
        if let Ok(res) = client.get(&single_url, &headers, timeout_ms)
            && (200..300).contains(&res.status)
        {
            let trimmed = res.body.trim();
            // Handle both `<hex>  <name>` and bare `<hex>` single-file `.sha256` formats.
            if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                let mut map = BTreeMap::new();
                map.insert(cand.to_string(), trimmed.to_ascii_lowercase());
                return Ok(map);
            }
            let parsed = parse_archive_checksums(trimmed)?;
            if select_archive_and_digest(&parsed, &[cand]).is_some() {
                return Ok(parsed);
            }
        }
    }
    Err(format!(
        "Security check failed: could not fetch SHA-256 checksums (sha256.sum) for release '{tag}'."
    ))
}

fn extract_archive(
    archive_path: &Path,
    archive_name: &str,
    extract_dir: &Path,
    timeout_ms: u64,
    env: &EnvMap,
) -> Result<(), String> {
    fs::create_dir_all(extract_dir).map_err(|e| format!("Failed to create extract dir: {e}"))?;
    let extract_timeout = timeout_ms.max(90_000);
    let archive_str = archive_path.to_string_lossy().into_owned();
    let dest_str = extract_dir.to_string_lossy().into_owned();
    if Path::new(archive_name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
    {
        if let Some(tar_bin) = resolve_windows_tar_bin() {
            let tar_res = exec_binary_with_timeout(
                &tar_bin,
                &["-xf", &archive_str, "-C", &dest_str],
                extract_dir,
                extract_timeout,
                env,
            );
            if tar_res.error.is_none() && !tar_res.timed_out && tar_res.exit_code == Some(0) {
                return Ok(());
            }
            let _ = fs::remove_dir_all(extract_dir);
            fs::create_dir_all(extract_dir)
                .map_err(|e| format!("Failed to recreate extract dir: {e}"))?;
        }
        let ps_bin = resolve_windows_powershell_bin();
        let archive_ps = archive_path.to_string_lossy().replace('\'', "''");
        let dest_ps = extract_dir.to_string_lossy().replace('\'', "''");
        let cmd_str = format!(
            "$ProgressPreference = 'SilentlyContinue'; Expand-Archive -LiteralPath '{archive_ps}' -DestinationPath '{dest_ps}' -Force"
        );
        let res = exec_binary_with_timeout(
            &ps_bin,
            &["-NoProfile", "-NonInteractive", "-Command", &cmd_str],
            extract_dir,
            extract_timeout,
            env,
        );
        if res.error.is_some() || res.timed_out || res.exit_code != Some(0) {
            let fallback = if res.timed_out {
                "Expand-Archive timed out"
            } else {
                "Expand-Archive failed"
            };
            return Err(format!(
                "Failed to extract zip archive '{archive_name}': {}",
                first_non_empty(&res.stderr, res.error.as_deref(), fallback)
            ));
        }
        return Ok(());
    }
    let res = exec_binary_with_timeout(
        "tar",
        &["-xzf", &archive_str, "-C", &dest_str],
        extract_dir,
        extract_timeout,
        env,
    );
    if res.error.is_some() || res.timed_out || res.exit_code != Some(0) {
        let fallback = if res.timed_out {
            "tar extraction timed out"
        } else {
            "tar extraction failed"
        };
        return Err(format!(
            "Failed to extract tar.gz archive '{archive_name}': {}",
            first_non_empty(&res.stderr, res.error.as_deref(), fallback)
        ));
    }
    Ok(())
}

fn first_non_empty<'a>(a: &'a str, b: Option<&'a str>, fallback: &'a str) -> &'a str {
    let at = a.trim();
    if !at.is_empty() {
        return at;
    }
    if let Some(bt) = b.map(str::trim)
        && !bt.is_empty()
    {
        return bt;
    }
    fallback
}

fn resolve_windows_tar_bin() -> Option<String> {
    #[cfg(windows)]
    {
        let root = std::env::var("SystemRoot")
            .or_else(|_| std::env::var("WINDIR"))
            .unwrap_or_else(|_| "C:\\Windows".to_string());
        let candidate = PathBuf::from(root).join("System32").join("tar.exe");
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn resolve_windows_powershell_bin() -> String {
    #[cfg(windows)]
    {
        let root = std::env::var("SystemRoot")
            .or_else(|_| std::env::var("WINDIR"))
            .unwrap_or_else(|_| "C:\\Windows".to_string());
        let candidate = PathBuf::from(root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    String::from("powershell.exe")
}

/// Locate a regular non-symlink file named `target_name` inside `root` (depth <= 2),
/// verifying its canonical path stays strictly within `canon_root`.
fn find_safe_extracted_file(
    root: &Path,
    canon_root: &Path,
    target_name: &str,
    depth: usize,
) -> Option<PathBuf> {
    if depth > 2 {
        return None;
    }
    let entries = fs::read_dir(root).ok()?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file()
            && entry.file_name().to_string_lossy() == target_name
            && fs::canonicalize(&path).is_ok_and(|c| c.starts_with(canon_root))
        {
            return Some(path);
        }
        if meta.is_dir() {
            subdirs.push(path);
        }
    }
    subdirs.sort();
    for dir in subdirs {
        if let Some(found) = find_safe_extracted_file(&dir, canon_root, target_name, depth + 1) {
            return Some(found);
        }
    }
    None
}

fn copy_file_atomically(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create dir {}: {e}", parent.display()))?;
    }
    let tmp = PathBuf::from(format!(
        "{}.agy-upd-{}",
        dst.display(),
        crate::utils::fs_utils::random_hex_bytes(8)
    ));
    if let Err(e) = fs::copy(src, &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "Failed to copy {} -> {}: {e}",
            src.display(),
            dst.display()
        ));
    }
    #[cfg(unix)]
    if src
        .file_name()
        .is_some_and(|n| n.to_string_lossy() == NATIVE_BIN_NAME)
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
    }
    if let Err(e) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed to replace {}: {e}", dst.display()));
    }
    Ok(())
}

fn swap_native_binary_with_backup(
    staged_bin: &Path,
    live_bin: &Path,
    backup_bin: &Path,
) -> Result<(), String> {
    if let Some(parent) = live_bin.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create bin dir {}: {e}", parent.display()))?;
    }
    if live_bin.is_file() {
        if let Some(parent) = backup_bin.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::copy(live_bin, backup_bin)
            .map_err(|e| format!("Failed to back up existing binary: {e}"))?;
    }

    #[cfg(windows)]
    {
        let old_bin = PathBuf::from(format!("{}.old", live_bin.display()));
        let _ = fs::remove_file(&old_bin);
        let moved_live = if live_bin.is_file() {
            fs::rename(live_bin, &old_bin)
                .map_err(|e| format!("Failed to move running binary aside: {e}"))?;
            true
        } else {
            false
        };
        if let Err(e) = fs::copy(staged_bin, live_bin) {
            if moved_live {
                let _ = fs::rename(&old_bin, live_bin);
            }
            return Err(format!("Failed to install new Windows binary: {e}"));
        }
        let _ = fs::remove_file(&old_bin);
        Ok(())
    }
    #[cfg(not(windows))]
    {
        copy_file_atomically(staged_bin, live_bin)
    }
}

pub(crate) struct NativeUpdateContext<'a> {
    pub plugin_dir: &'a Path,
    pub staging_dir: &'a Path,
    pub slug: &'a str,
    pub remote: &'a RemoteVersionInfo,
    pub current_version: &'a str,
    pub install_kind: InstallKind,
    pub settings: &'a ResolvedUpdaterSettings,
    pub updated_known_tags: Option<BTreeMap<String, String>>,
    pub compare_url: Option<String>,
    pub explicit_checksums: Option<&'a str>,
    pub timeout_ms: u64,
    pub timestamp: &'a str,
    pub env: &'a EnvMap,
    pub client: &'a dyn HttpClient,
}

/// Download, SHA-256 verify, smoke-test, and atomically apply a native pure-Rust release.
pub(crate) fn apply_native_release_update(
    ctx: &NativeUpdateContext<'_>,
) -> Result<UpdateRunResult, String> {
    let candidates = candidate_release_archive_names();
    if candidates.is_empty() {
        return Err(format!(
            "No prebuilt native release archive available for {}/{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    }

    let checksums = fetch_native_checksums(
        ctx.slug,
        &ctx.remote.git_ref,
        &candidates,
        ctx.explicit_checksums,
        ctx.timeout_ms,
        ctx.client,
    )?;
    let Some((archive_name, expected_sha)) = select_archive_and_digest(&checksums, &candidates)
    else {
        return Err(format!(
            "Security check failed: release '{}' checksum manifest does not contain an entry for this platform ({}).",
            ctx.remote.git_ref,
            candidates.join(", ")
        ));
    };

    let archive_url = format!(
        "https://github.com/{}/releases/download/{}/{}",
        ctx.slug, ctx.remote.git_ref, archive_name
    );
    let headers = [
        ("Accept", "application/octet-stream"),
        ("User-Agent", "agy-fast-updater"),
    ];
    let dl = ctx.client.get_bytes(
        &archive_url,
        &headers,
        ctx.timeout_ms.max(60_000),
        MAX_NATIVE_ARCHIVE_BYTES,
    )?;
    if !(200..300).contains(&dl.status) {
        return Err(format!(
            "Failed to download native release archive '{}' (HTTP {})",
            archive_name, dl.status
        ));
    }

    let actual_sha = sha256_hex_bytes(&dl.body);
    if !constant_time_eq(actual_sha.as_bytes(), expected_sha.as_bytes()) {
        return Err(format!(
            "Security check failed: SHA-256 mismatch for '{archive_name}' (expected {expected_sha}, got {actual_sha})."
        ));
    }

    fs::create_dir_all(ctx.staging_dir)
        .map_err(|e| format!("Failed to create staging dir: {e}"))?;
    let archive_path = ctx.staging_dir.join(&archive_name);
    fs::write(&archive_path, &dl.body)
        .map_err(|e| format!("Failed to write staged archive: {e}"))?;

    let extract_dir = ctx.staging_dir.join("extracted");
    extract_archive(
        &archive_path,
        &archive_name,
        &extract_dir,
        ctx.timeout_ms,
        ctx.env,
    )?;
    let canon_extract = fs::canonicalize(&extract_dir)
        .map_err(|e| format!("Failed to canonicalize extract dir: {e}"))?;

    let Some(extracted_bin) =
        find_safe_extracted_file(&extract_dir, &canon_extract, NATIVE_BIN_NAME, 0)
    else {
        return Err(format!(
            "Release archive '{archive_name}' does not contain native binary '{NATIVE_BIN_NAME}'."
        ));
    };

    let staged_bundle = ctx.staging_dir.join("bundle");
    bundle::materialize_runtime_files(&bundle::PluginSource::Embedded, &staged_bundle)?;
    let staged_bin = staged_bundle.join("bin").join(NATIVE_BIN_NAME);
    copy_file_atomically(&extracted_bin, &staged_bin)?;

    // Overlay extracted runtime assets when present in the archive (flat or nested layout).
    let asset_map: &[(&str, &str)] = &[
        ("plugin.json", "plugin.json"),
        ("mcp_config.json", "mcp_config.json"),
        ("hooks.json", "hooks.json"),
        ("AGENTS.md", "rules/AGENTS.md"),
        ("logo.svg", "assets/logo.svg"),
    ];
    for &(file_name, rel_dst) in asset_map {
        if let Some(found) = find_safe_extracted_file(&extract_dir, &canon_extract, file_name, 0) {
            copy_file_atomically(&found, &staged_bundle.join(rel_dst))?;
        }
    }

    // Rewrite staged launch configs for the live plugin_dir and apply user preferences.
    bundle::apply_native_install_paths(&staged_bundle, ctx.plugin_dir, None)?;
    let _ = apply_tool_loading_to_mcp_config(
        &staged_bundle,
        ctx.settings.tool_loading,
        ctx.settings.tool_profile,
        None,
    )?;
    let _ = rules::apply_rules_profile_to_copied_plugin_dir(
        &staged_bundle,
        ctx.settings.rules_profile.as_str(),
        None,
    );

    if !run_mcp_smoke_check(&staged_bin, true, ctx.env) {
        return Err(format!(
            "Staged native binary from release '{}' failed MCP smoke check (initialize + tools/list).",
            ctx.remote.git_ref
        ));
    }

    let backup_dir = ctx.staging_dir.join("backup");
    let live_bin = ctx.plugin_dir.join("bin").join(NATIVE_BIN_NAME);
    let backup_bin = backup_dir.join("bin").join(NATIVE_BIN_NAME);
    for &rel in RUNTIME_BUNDLE_FILES {
        let live_file = ctx.plugin_dir.join(rel);
        if live_file.is_file() {
            let bak = backup_dir.join(rel);
            if let Some(parent) = bak.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::copy(&live_file, &bak);
        }
    }

    swap_native_binary_with_backup(&staged_bin, &live_bin, &backup_bin)?;

    let mut applied_files = Vec::new();
    for &rel in RUNTIME_BUNDLE_FILES {
        let src_file = staged_bundle.join(rel);
        if !src_file.is_file() {
            continue;
        }
        let dst_file = ctx.plugin_dir.join(rel);
        if let Err(err) = copy_file_atomically(&src_file, &dst_file) {
            // Roll back already-updated files and binary on any swap failure.
            if backup_bin.is_file() {
                let _ = swap_native_binary_with_backup(
                    &backup_bin,
                    &live_bin,
                    &backup_dir.join("rollback.tmp"),
                );
            }
            for prev_rel in applied_files {
                let bak = backup_dir.join(prev_rel);
                if bak.is_file() {
                    let _ = copy_file_atomically(&bak, &ctx.plugin_dir.join(prev_rel));
                }
            }
            return Err(format!("Failed while updating {rel} (rolled back): {err}"));
        }
        applied_files.push(rel);
    }

    let next_version = ctx
        .remote
        .version
        .clone()
        .unwrap_or_else(|| ctx.current_version.to_string());
    let final_known_tags = merge_known_tag_commits(
        ctx.updated_known_tags.as_ref(),
        &ctx.remote.git_ref,
        ctx.remote.commit_sha.as_deref(),
    );

    let _ = write_update_state(
        UpdateStatePatch {
            last_check_at: Some(Some(ctx.timestamp.to_string())),
            latest_version: Some(Some(next_version.clone())),
            latest_ref: Some(Some(ctx.remote.git_ref.clone())),
            available_version: Some(None),
            available_ref: Some(None),
            available_commit: Some(None),
            available_release_url: Some(None),
            available_install_kind: Some(None),
            available_reason: Some(None),
            last_applied_version: Some(Some(next_version.clone())),
            last_applied_from: Some(Some(ctx.current_version.to_string())),
            last_applied_at: Some(Some(ctx.timestamp.to_string())),
            last_applied_commit: Some(ctx.remote.commit_sha.clone()),
            notified_applied_version: Some(None),
            notified_available_version: Some(None),
            notified_available_commit: Some(None),
            known_tag_commits: Some(final_known_tags),
            last_error: Some(None),
            ..UpdateStatePatch::default()
        },
        ctx.env,
        Some(ctx.plugin_dir),
    );

    Ok(UpdateRunResult {
        status: UpdateRunStatus::Updated,
        current_version: next_version.clone(),
        latest_version: Some(next_version.clone()),
        latest_ref: Some(ctx.remote.git_ref.clone()),
        commit_sha: ctx.remote.commit_sha.clone(),
        release_url: ctx.remote.release_url.clone(),
        compare_url: ctx.compare_url.clone(),
        checksum_verified: Some(true),
        published_at: ctx.remote.published_at.clone(),
        install_kind: ctx.install_kind,
        message: format!(
            "Updated native agy-fast v{} -> v{} (SHA-256 verified: {archive_name}).",
            ctx.current_version, next_version
        ),
        error: None,
    })
}
