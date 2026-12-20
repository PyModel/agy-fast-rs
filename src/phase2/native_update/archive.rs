use std::fs;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;

use super::{
    EnvMap, MAX_NATIVE_ARCHIVE_ENTRIES, MAX_NATIVE_EXTRACTED_BYTES, exec_binary_with_timeout,
};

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

pub(super) fn extract_archive(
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
