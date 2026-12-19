//! Native pure-Rust release self-updater (`agy-fast update`).
//!
//! Downloads the platform release archive from GitHub Releases, enforces mandatory
//! constant-time SHA-256 verification against `sha256.sum` (or `<archive>.sha256`),
//! extracts safely into an isolated staging directory, runs a live MCP smoke check
//! against the new binary before touching the live plugin directory, and swaps files
//! atomically with backup/rollback (including Windows running-executable `.old` rename).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::installer::{NATIVE_BIN_NAME, bundle, rules};
use super::updater::{
    EnvMap, HttpClient, InstallKind, RemoteVersionInfo, UpdateRunResult, UpdateRunStatus,
    UpdateStatePatch, apply_tool_loading_to_mcp_config, constant_time_eq, exec_binary_with_timeout,
    merge_known_tag_commits, run_mcp_smoke_check, write_update_state,
};

/// Maximum native release archive size allowed during self-update (64 MiB).
pub const MAX_NATIVE_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum total uncompressed bytes permitted when extracting a release archive (256 MiB).
pub const MAX_NATIVE_EXTRACTED_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum member count permitted in a release archive.
pub const MAX_NATIVE_ARCHIVE_ENTRIES: usize = 256;

const RULES_DEFAULT_BACKUP_REL: &str = "scripts/.rules-default.md";

const RUNTIME_BUNDLE_FILES: &[&str] = &[
    "rules/AGENTS.md",
    "assets/logo.svg",
    "mcp_config.json",
    "hooks.json",
    "plugin.json",
];

/// Return candidate `cargo-dist` release archive filenames for a target `(os, arch)` pair.
#[must_use]
pub fn candidate_release_archive_names_for(os: &str, arch: &str) -> Vec<&'static str> {
    match (os, arch) {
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
        ("windows", "aarch64") => vec![
            "agy-fast-rs-aarch64-pc-windows-msvc.zip",
            "agy-fast-rs-x86_64-pc-windows-msvc.zip",
        ],
        ("windows", "x86_64") => vec!["agy-fast-rs-x86_64-pc-windows-msvc.zip"],
        _ => Vec::new(),
    }
}

/// Return candidate `cargo-dist` release archive filenames for the current host OS and arch.
#[must_use]
pub fn candidate_release_archive_names() -> Vec<&'static str> {
    candidate_release_archive_names_for(std::env::consts::OS, std::env::consts::ARCH)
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

fn is_date_like_token(tok: &str) -> bool {
    if tok.len() == 10
        && tok.as_bytes().get(4) == Some(&b'-')
        && tok.as_bytes().get(7) == Some(&b'-')
        && tok
            .bytes()
            .enumerate()
            .all(|(i, b)| matches!(i, 4 | 7) || b.is_ascii_digit())
    {
        return true;
    }
    matches!(
        tok,
        "Jan"
            | "Feb"
            | "Mar"
            | "Apr"
            | "May"
            | "Jun"
            | "Jul"
            | "Aug"
            | "Sep"
            | "Oct"
            | "Nov"
            | "Dec"
    )
}

fn has_unsafe_archive_member_path(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.contains('\0')
    {
        return true;
    }
    if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
        return true;
    }
    trimmed.split(['/', '\\']).any(|seg| seg == "..")
}

/// Validate a verbose `tar -tzvf` or `tar -tvf` listing against member-count,
/// uncompressed-byte, file-type, and path-traversal budgets before extraction.
pub fn validate_tar_verbose_listing_budget(listing: &str) -> Result<(usize, u64), String> {
    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    for raw_line in listing.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        entries += 1;
        if entries > MAX_NATIVE_ARCHIVE_ENTRIES {
            return Err(format!(
                "Security check failed: archive exceeds maximum entry count ({MAX_NATIVE_ARCHIVE_ENTRIES})."
            ));
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        let Some(&mode) = cols.first() else {
            continue;
        };
        // Strict entry-type allowlist: regular files ('-') and directories ('d') only.
        // Reject symlinks ('l'), hardlinks ('h'), FIFOs ('p'), sockets ('s'), block/char devices ('b', 'c'), etc.
        if !matches!(mode.as_bytes().first(), Some(b'-' | b'd')) {
            return Err(format!(
                "Security check failed: archive contains disallowed entry type ({mode})."
            ));
        }

        // Locate size and member path across both GNU tar (`mode user/group SIZE YYYY-MM-DD HH:MM path`)
        // and BSD tar (`mode links user group SIZE Mon DD HH:MM path`).
        let mut parsed_size: Option<u64> = None;
        let mut name_start_col: Option<usize> = None;
        if cols.get(1).is_some_and(|c| c.contains('/')) {
            if let Some(sz) = cols.get(2).and_then(|s| s.parse::<u64>().ok()) {
                parsed_size = Some(sz);
                name_start_col = Some(5);
            } else if mode.starts_with('d') && cols.len() >= 6 {
                name_start_col = Some(5);
            }
        } else {
            for idx in 2..cols.len().saturating_sub(1) {
                if is_date_like_token(cols[idx + 1]) {
                    if let Ok(sz) = cols[idx].parse::<u64>() {
                        parsed_size = Some(sz);
                        // BSD tar: Mon DD HH:MM|YYYY path (3 date tokens after size)
                        // GNU-like: YYYY-MM-DD HH:MM path (2 date tokens after size)
                        name_start_col = if cols[idx + 1].contains('-') {
                            Some(idx + 3)
                        } else {
                            Some(idx + 4)
                        };
                        break;
                    } else if mode.starts_with('d') {
                        name_start_col = if cols[idx + 1].contains('-') {
                            Some(idx + 3)
                        } else {
                            Some(idx + 4)
                        };
                        break;
                    }
                }
            }
        }

        let size = match parsed_size {
            Some(sz) => sz,
            None if mode.starts_with('d') => 0,
            None => {
                return Err(format!(
                    "Security check failed: could not determine uncompressed size for archive entry: {line}"
                ));
            }
        };
        let Some(start_col) = name_start_col.filter(|&col| col < cols.len()) else {
            return Err(format!(
                "Security check failed: could not determine member path for archive entry: {line}"
            ));
        };
        let member_path = cols[start_col..].join(" ");
        if has_unsafe_archive_member_path(&member_path) {
            return Err(format!(
                "Security check failed: unsafe archive member path '{member_path}'."
            ));
        }

        total_bytes = total_bytes.saturating_add(size);
        if total_bytes > MAX_NATIVE_EXTRACTED_BYTES {
            return Err(format!(
                "Security check failed: archive expanded size exceeds {} MiB budget.",
                MAX_NATIVE_EXTRACTED_BYTES / (1024 * 1024)
            ));
        }
    }
    Ok((entries, total_bytes))
}

fn c_locale_env(env: &EnvMap) -> EnvMap {
    let mut out = env.clone();
    out.insert(String::from("LC_ALL"), String::from("C"));
    out.insert(String::from("LANG"), String::from("C"));
    out.insert(String::from("LC_TIME"), String::from("C"));
    out
}

/// PowerShell script for safe `.zip` extraction on Windows.
///
/// Paths are passed strictly via `AGY_FAST_ZIP_SRC` / `AGY_FAST_ZIP_DST` environment variables
/// (zero string interpolation), entries are validated against drive-letter / NUL / `..` Zip-Slip
/// escapes and destination prefix containment, and bytes are streamed through a hard actual
/// decompressed byte cap rather than trusting zip header `.Length`.
const WINDOWS_SAFE_ZIP_EXTRACT_PS_SCRIPT: &str = "\
$ErrorActionPreference = 'Stop'; \
$ProgressPreference = 'SilentlyContinue'; \
Add-Type -AssemblyName System.IO.Compression.FileSystem; \
$src = $env:AGY_FAST_ZIP_SRC; \
$dst = $env:AGY_FAST_ZIP_DST; \
[int]$maxEntries = [int]$env:AGY_FAST_ZIP_MAX_ENTRIES; \
[int64]$maxBytes = [int64]$env:AGY_FAST_ZIP_MAX_BYTES; \
if ([string]::IsNullOrWhiteSpace($src) -or [string]::IsNullOrWhiteSpace($dst)) { throw 'Missing zip source or destination' }; \
$dstFull = [System.IO.Path]::GetFullPath($dst); \
if (-not $dstFull.EndsWith([System.IO.Path]::DirectorySeparatorChar)) { $dstFull = $dstFull + [System.IO.Path]::DirectorySeparatorChar }; \
[System.IO.Directory]::CreateDirectory($dstFull) | Out-Null; \
$zip = [System.IO.Compression.ZipFile]::OpenRead($src); \
try { \
  if ($zip.Entries.Count -gt $maxEntries) { throw 'Archive exceeds maximum entry count' }; \
  [int64]$total = 0; \
  $buf = New-Object byte[] 65536; \
  foreach ($e in $zip.Entries) { \
    $name = $e.FullName; \
    if ([string]::IsNullOrEmpty($name) -or $name.IndexOf([char]0) -ge 0 -or $name.StartsWith('/') -or $name.StartsWith('\\') -or ($name -match '^[A-Za-z]:') -or (($name -split '[/\\\\]') -contains '..')) { throw ('Unsafe zip entry path: ' + $name) }; \
    $rel = $name.Replace('/', '\\'); \
    $outPath = [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($dstFull, $rel)); \
    if (-not $outPath.StartsWith($dstFull, [System.StringComparison]::OrdinalIgnoreCase)) { throw ('Zip entry escapes destination: ' + $name) }; \
    if ($name.EndsWith('/') -or $name.EndsWith('\\')) { \
      [System.IO.Directory]::CreateDirectory($outPath) | Out-Null; \
      continue \
    }; \
    $parent = [System.IO.Path]::GetDirectoryName($outPath); \
    if (-not [string]::IsNullOrEmpty($parent)) { [System.IO.Directory]::CreateDirectory($parent) | Out-Null }; \
    $inStream = $e.Open(); \
    try { \
      $outStream = [System.IO.File]::Open($outPath, [System.IO.FileMode]::Create, [System.IO.FileAccess]::Write, [System.IO.FileShare]::None); \
      try { \
        while (($read = $inStream.Read($buf, 0, $buf.Length)) -gt 0) { \
          $total += [int64]$read; \
          if ($total -gt $maxBytes) { throw 'Archive exceeds expanded byte budget' }; \
          $outStream.Write($buf, 0, $read) \
        } \
      } finally { $outStream.Dispose() } \
    } finally { $inStream.Dispose() } \
  } \
} finally { $zip.Dispose() }";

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
    let tar_env = c_locale_env(env);
    if Path::new(archive_name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
    {
        if let Some(tar_bin) = resolve_windows_tar_bin() {
            let list_res = exec_binary_with_timeout(
                &tar_bin,
                &["-tvf", &archive_str],
                extract_dir,
                extract_timeout,
                &tar_env,
            );
            if list_res.error.is_none() && !list_res.timed_out && list_res.exit_code == Some(0) {
                validate_tar_verbose_listing_budget(&list_res.stdout)?;
                let tar_res = exec_binary_with_timeout(
                    &tar_bin,
                    &["-xf", &archive_str, "-C", &dest_str],
                    extract_dir,
                    extract_timeout,
                    &tar_env,
                );
                if tar_res.error.is_none() && !tar_res.timed_out && tar_res.exit_code == Some(0) {
                    return Ok(());
                }
                let _ = fs::remove_dir_all(extract_dir);
                fs::create_dir_all(extract_dir)
                    .map_err(|e| format!("Failed to recreate extract dir: {e}"))?;
            }
        }
        let ps_bin = resolve_windows_powershell_bin();
        let mut ps_env = env.clone();
        ps_env.insert(String::from("AGY_FAST_ZIP_SRC"), archive_str);
        ps_env.insert(String::from("AGY_FAST_ZIP_DST"), dest_str);
        ps_env.insert(
            String::from("AGY_FAST_ZIP_MAX_ENTRIES"),
            MAX_NATIVE_ARCHIVE_ENTRIES.to_string(),
        );
        ps_env.insert(
            String::from("AGY_FAST_ZIP_MAX_BYTES"),
            MAX_NATIVE_EXTRACTED_BYTES.to_string(),
        );
        let res = exec_binary_with_timeout(
            &ps_bin,
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                WINDOWS_SAFE_ZIP_EXTRACT_PS_SCRIPT,
            ],
            extract_dir,
            extract_timeout,
            &ps_env,
        );
        if res.error.is_some() || res.timed_out || res.exit_code != Some(0) {
            let fallback = if res.timed_out {
                "PowerShell zip extraction timed out"
            } else {
                "PowerShell zip extraction failed"
            };
            return Err(format!(
                "Failed to extract zip archive '{archive_name}': {}",
                first_non_empty(&res.stderr, res.error.as_deref(), fallback)
            ));
        }
        return Ok(());
    }
    let list_res = exec_binary_with_timeout(
        "tar",
        &["-tzvf", &archive_str],
        extract_dir,
        extract_timeout,
        &tar_env,
    );
    if list_res.error.is_some() || list_res.timed_out || list_res.exit_code != Some(0) {
        let fallback = if list_res.timed_out {
            "tar listing timed out"
        } else {
            "tar listing failed"
        };
        return Err(format!(
            "Failed to inspect tar.gz archive '{archive_name}': {}",
            first_non_empty(&list_res.stderr, list_res.error.as_deref(), fallback)
        ));
    }
    validate_tar_verbose_listing_budget(&list_res.stdout)?;
    let res = exec_binary_with_timeout(
        "tar",
        &["-xzf", &archive_str, "-C", &dest_str],
        extract_dir,
        extract_timeout,
        &tar_env,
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
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create backup dir {}: {e}", parent.display()))?;
        }
        fs::copy(live_bin, backup_bin)
            .map_err(|e| format!("Failed to back up existing binary: {e}"))?;
    }

    #[cfg(windows)]
    {
        let old_bin = PathBuf::from(format!(
            "{}.old-{}",
            live_bin.display(),
            crate::utils::fs_utils::random_hex_bytes(6)
        ));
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

    // Verify staged plugin.json version matches expected remote.version before touching live files.
    let staged_version = super::updater::read_installed_version(&staged_bundle);
    if let Some(expected_ver) = ctx.remote.version.as_deref()
        && super::updater::compare_semver(&staged_version, expected_ver)
            != std::cmp::Ordering::Equal
    {
        return Err(format!(
            "Security check failed: staged plugin.json version '{staged_version}' does not match expected release version '{expected_ver}'."
        ));
    }

    // Re-read current operator preferences under the update lock so concurrent
    // `agy-fast config` changes are never clobbered by a stale pre-lock snapshot.
    let live_settings = super::updater::resolve_updater_settings(ctx.env);

    // Rewrite staged launch configs for the live plugin_dir and apply user preferences.
    bundle::apply_native_install_paths(&staged_bundle, ctx.plugin_dir, None)?;
    let _ = apply_tool_loading_to_mcp_config(
        &staged_bundle,
        live_settings.tool_loading,
        live_settings.tool_profile,
        None,
    )?;
    let _ = rules::apply_rules_profile_to_copied_plugin_dir(
        &staged_bundle,
        live_settings.rules_profile.as_str(),
        None,
    )?;

    if !run_mcp_smoke_check(&staged_bin, true, ctx.env) {
        return Err(format!(
            "Staged native binary from release '{}' failed MCP smoke check (initialize + tools/list).",
            ctx.remote.git_ref
        ));
    }

    // Keep plugin.json last so the installed version marker only advances once all assets succeed.
    let mut managed_files: Vec<&str> = RUNTIME_BUNDLE_FILES
        .iter()
        .copied()
        .filter(|&rel| rel != "plugin.json")
        .collect();
    managed_files.push(RULES_DEFAULT_BACKUP_REL);
    managed_files.push("plugin.json");

    let backup_dir = ctx.staging_dir.join("backup");
    let live_bin = ctx.plugin_dir.join("bin").join(NATIVE_BIN_NAME);
    let backup_bin = backup_dir.join("bin").join(NATIVE_BIN_NAME);
    let mut existed_before: HashSet<&str> = HashSet::new();
    for &rel in &managed_files {
        let live_file = ctx.plugin_dir.join(rel);
        match fs::symlink_metadata(&live_file) {
            Ok(_) => {
                let bak = backup_dir.join(rel);
                if let Some(parent) = bak.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        format!(
                            "Failed to create backup directory {} before swap: {e}",
                            parent.display()
                        )
                    })?;
                }
                fs::copy(&live_file, &bak).map_err(|e| {
                    format!(
                        "Failed to back up live file {} before swap: {e}",
                        live_file.display()
                    )
                })?;
                existed_before.insert(rel);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!(
                    "Failed to inspect live file {} before swap: {err}",
                    live_file.display()
                ));
            }
        }
    }

    swap_native_binary_with_backup(&staged_bin, &live_bin, &backup_bin)?;

    let mut applied_files: Vec<&str> = Vec::new();
    for &rel in &managed_files {
        let src_file = staged_bundle.join(rel);
        let dst_file = ctx.plugin_dir.join(rel);
        let step_res = if src_file.is_file() {
            copy_file_atomically(&src_file, &dst_file)
        } else if rel == RULES_DEFAULT_BACKUP_REL && existed_before.contains(rel) {
            match fs::remove_file(&dst_file) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(format!(
                    "Failed to remove stale default-rules backup {}: {err}",
                    dst_file.display()
                )),
            }
        } else {
            continue;
        };
        if let Err(err) = step_res {
            let mut rollback_errors: Vec<String> = Vec::new();
            if backup_bin.is_file()
                && let Err(rb_err) = swap_native_binary_with_backup(
                    &backup_bin,
                    &live_bin,
                    &backup_dir.join("rollback.tmp"),
                )
            {
                rollback_errors.push(format!("binary rollback failed: {rb_err}"));
            }
            for prev_rel in applied_files.into_iter().rev() {
                let target_dst = ctx.plugin_dir.join(prev_rel);
                if existed_before.contains(prev_rel) {
                    let bak = backup_dir.join(prev_rel);
                    if let Err(rb_err) = copy_file_atomically(&bak, &target_dst) {
                        rollback_errors.push(format!("restore {prev_rel} failed: {rb_err}"));
                    }
                } else if let Err(rb_err) = fs::remove_file(&target_dst)
                    && rb_err.kind() != io::ErrorKind::NotFound
                {
                    rollback_errors.push(format!("remove new {prev_rel} failed: {rb_err}"));
                }
            }
            if rollback_errors.is_empty() {
                return Err(format!("Failed while updating {rel} (rolled back): {err}"));
            }
            return Err(format!(
                "Failed while updating {rel}: {err}; rollback incomplete (backup preserved at {}; manual reinstall recommended): {}",
                backup_dir.display(),
                rollback_errors.join("; ")
            ));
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

    let state_warning = match write_update_state(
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
            skipped_version: Some(None),
            last_applied_version: Some(Some(next_version.clone())),
            last_applied_from: Some(Some(ctx.current_version.to_string())),
            last_applied_at: Some(Some(ctx.timestamp.to_string())),
            last_applied_commit: Some(ctx.remote.commit_sha.clone()),
            // Keep the SessionStart reload reminder pending; the direct updater command does
            // not deliver reload guidance on its own.
            notified_applied_version: Some(None),
            notified_available_version: Some(None),
            notified_available_commit: Some(None),
            known_tag_commits: Some(final_known_tags),
            last_error: Some(None),
            ..UpdateStatePatch::default()
        },
        ctx.env,
        Some(ctx.plugin_dir),
    ) {
        Ok(_) => String::new(),
        Err(state_err) => format!(
            " (warning: failed to persist update receipt: {state_err}; reload Desktop/IDE manually if MCP was running)"
        ),
    };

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
            "Updated native agy-fast v{} -> v{} (SHA-256 verified: {archive_name}).{state_warning}",
            ctx.current_version, next_version
        ),
        error: None,
    })
}
