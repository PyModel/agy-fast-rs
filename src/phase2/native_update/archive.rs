use std::fs;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use crate::phase2::installer::agy_cli::spawn_and_capture;

use super::{EnvMap, MAX_NATIVE_ARCHIVE_ENTRIES, MAX_NATIVE_EXTRACTED_BYTES};

fn is_date_tok(tok: &str) -> bool {
    let b = tok.as_bytes();
    (b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 4 | 7) || c.is_ascii_digit()))
        || matches!(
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

fn unsafe_member(path: &str) -> bool {
    let t = path.trim();
    t.is_empty()
        || t.starts_with(['/', '\\'])
        || t.contains('\0')
        || (t.len() >= 2 && t.as_bytes()[1] == b':')
        || t.split(['/', '\\']).any(|s| s == "..")
}

pub fn validate_tar_verbose_listing_budget(listing: &str) -> Result<(usize, u64), String> {
    let (mut entries, mut total) = (0usize, 0u64);
    for line in listing.lines().map(str::trim).filter(|l| !l.is_empty()) {
        entries += 1;
        if entries > MAX_NATIVE_ARCHIVE_ENTRIES {
            return Err(format!(
                "Security check failed: archive exceeds maximum entry count ({MAX_NATIVE_ARCHIVE_ENTRIES})."
            ));
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        let Some(&mode) = cols.first() else { continue };
        if !matches!(mode.as_bytes().first(), Some(b'-' | b'd')) {
            return Err(format!(
                "Security check failed: archive contains disallowed entry type ({mode})."
            ));
        }
        let (mut parsed_sz, mut start_col) = (None, None);
        if cols.get(1).is_some_and(|c| c.contains('/')) {
            if let Some(sz) = cols.get(2).and_then(|s| s.parse::<u64>().ok()) {
                (parsed_sz, start_col) = (Some(sz), Some(5));
            } else if mode.starts_with('d') && cols.len() >= 6 {
                start_col = Some(5);
            }
        } else {
            for idx in 2..cols.len().saturating_sub(1) {
                if is_date_tok(cols[idx + 1]) {
                    let off = if cols[idx + 1].contains('-') { 3 } else { 4 };
                    if let Ok(sz) = cols[idx].parse::<u64>() {
                        (parsed_sz, start_col) = (Some(sz), Some(idx + off));
                        break;
                    } else if mode.starts_with('d') {
                        start_col = Some(idx + off);
                        break;
                    }
                }
            }
        }
        let size = match parsed_sz {
            Some(sz) => sz,
            None if mode.starts_with('d') => 0,
            None => {
                return Err(format!(
                    "Security check failed: could not determine uncompressed size for archive entry: {line}"
                ));
            }
        };
        let Some(start) = start_col.filter(|&c| c < cols.len()) else {
            return Err(format!(
                "Security check failed: could not determine member path for archive entry: {line}"
            ));
        };
        let member = cols[start..].join(" ");
        if unsafe_member(&member) {
            return Err(format!(
                "Security check failed: unsafe archive member path '{member}'."
            ));
        }
        total = total.saturating_add(size);
        if total > MAX_NATIVE_EXTRACTED_BYTES {
            return Err(format!(
                "Security check failed: archive expanded size exceeds {} MiB budget.",
                MAX_NATIVE_EXTRACTED_BYTES / (1024 * 1024)
            ));
        }
    }
    Ok((entries, total))
}

const WIN_ZIP_PS: &str = "\
$ErrorActionPreference='Stop';$ProgressPreference='SilentlyContinue';\
Add-Type -AssemblyName System.IO.Compression.FileSystem;\
$src=$env:AGY_FAST_ZIP_SRC;$dst=$env:AGY_FAST_ZIP_DST;\
[int]$maxE=[int]$env:AGY_FAST_ZIP_MAX_ENTRIES;[int64]$maxB=[int64]$env:AGY_FAST_ZIP_MAX_BYTES;\
if([string]::IsNullOrWhiteSpace($src) -or [string]::IsNullOrWhiteSpace($dst)){throw 'Missing zip source or destination'};\
$df=[System.IO.Path]::GetFullPath($dst);\
if(-not $df.EndsWith([System.IO.Path]::DirectorySeparatorChar)){$df+=[System.IO.Path]::DirectorySeparatorChar};\
[System.IO.Directory]::CreateDirectory($df)|Out-Null;\
$z=[System.IO.Compression.ZipFile]::OpenRead($src);\
try{if($z.Entries.Count -gt $maxE){throw 'Archive exceeds maximum entry count'};\
[int64]$tot=0;$buf=New-Object byte[] 65536;\
foreach($e in $z.Entries){$n=$e.FullName;\
if([string]::IsNullOrEmpty($n) -or $n.IndexOf([char]0) -ge 0 -or $n.StartsWith('/') -or $n.StartsWith('\\') -or ($n -match '^[A-Za-z]:') -or (($n -split '[/\\\\]') -contains '..')){throw ('Unsafe zip entry path: '+$n)};\
$op=[System.IO.Path]::GetFullPath([System.IO.Path]::Combine($df,$n.Replace('/','\\')));\
if(-not $op.StartsWith($df,[System.StringComparison]::OrdinalIgnoreCase)){throw ('Zip entry escapes destination: '+$n)};\
if($n.EndsWith('/') -or $n.EndsWith('\\')){[System.IO.Directory]::CreateDirectory($op)|Out-Null;continue};\
$par=[System.IO.Path]::GetDirectoryName($op);if(-not [string]::IsNullOrEmpty($par)){[System.IO.Directory]::CreateDirectory($par)|Out-Null};\
$ins=$e.Open();try{$os=[System.IO.File]::Open($op,[System.IO.FileMode]::Create,[System.IO.FileAccess]::Write,[System.IO.FileShare]::None);\
try{while(($r=$ins.Read($buf,0,$buf.Length)) -gt 0){$tot+=[int64]$r;if($tot -gt $maxB){throw 'Archive exceeds expanded byte budget'};$os.Write($buf,0,$r)}}\
finally{$os.Dispose()}}finally{$ins.Dispose()}}}finally{$z.Dispose()}";

fn run_checked(
    bin: &str,
    args: &[&str],
    cwd: &Path,
    to_ms: u64,
    env: &EnvMap,
    act: &str,
    arc: &str,
) -> Result<String, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args).current_dir(cwd).env_clear().envs(env);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let cap = spawn_and_capture(&mut cmd, None, Duration::from_millis(to_ms), bin)
        .map_err(|e| format!("Failed to {act} '{arc}': {e}"))?;
    if cap.status.success() {
        return Ok(String::from_utf8_lossy(&cap.stdout).into_owned());
    }
    let err = String::from_utf8_lossy(&cap.stderr);
    let d = if err.trim().is_empty() {
        "failed"
    } else {
        err.trim()
    };
    Err(format!("Failed to {act} '{arc}': {d}"))
}

pub(super) fn extract_archive(
    arc_path: &Path,
    arc_name: &str,
    ext_dir: &Path,
    timeout_ms: u64,
    env: &EnvMap,
) -> Result<(), String> {
    fs::create_dir_all(ext_dir).map_err(|e| format!("Failed to create extract dir: {e}"))?;
    let to = timeout_ms.max(90_000);
    let (arc_s, dst_s) = (
        arc_path.to_string_lossy().into_owned(),
        ext_dir.to_string_lossy().into_owned(),
    );
    let mut tar_env = env.clone();
    for k in ["LC_ALL", "LANG", "LC_TIME"] {
        tar_env.insert(k.into(), "C".into());
    }
    if Path::new(arc_name)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
    {
        if let Some(tar) = win_sys32_bin("tar.exe")
            && let Ok(list) = run_checked(
                &tar,
                &["-tvf", &arc_s],
                ext_dir,
                to,
                &tar_env,
                "inspect zip",
                arc_name,
            )
        {
            validate_tar_verbose_listing_budget(&list)?;
            if run_checked(
                &tar,
                &["-xf", &arc_s, "-C", &dst_s],
                ext_dir,
                to,
                &tar_env,
                "extract zip",
                arc_name,
            )
            .is_ok()
            {
                return Ok(());
            }
            let _ = fs::remove_dir_all(ext_dir);
            fs::create_dir_all(ext_dir)
                .map_err(|e| format!("Failed to recreate extract dir: {e}"))?;
        }
        let mut ps_env = env.clone();
        ps_env.extend([
            ("AGY_FAST_ZIP_SRC".into(), arc_s),
            ("AGY_FAST_ZIP_DST".into(), dst_s),
            (
                "AGY_FAST_ZIP_MAX_ENTRIES".into(),
                MAX_NATIVE_ARCHIVE_ENTRIES.to_string(),
            ),
            (
                "AGY_FAST_ZIP_MAX_BYTES".into(),
                MAX_NATIVE_EXTRACTED_BYTES.to_string(),
            ),
        ]);
        let ps = win_sys32_bin("WindowsPowerShell\\v1.0\\powershell.exe")
            .unwrap_or_else(|| "powershell.exe".into());
        run_checked(
            &ps,
            &["-NoProfile", "-NonInteractive", "-Command", WIN_ZIP_PS],
            ext_dir,
            to,
            &ps_env,
            "extract zip archive",
            arc_name,
        )?;
        return Ok(());
    }
    let list = run_checked(
        "tar",
        &["-tzvf", &arc_s],
        ext_dir,
        to,
        &tar_env,
        "inspect tar.gz archive",
        arc_name,
    )?;
    validate_tar_verbose_listing_budget(&list)?;
    run_checked(
        "tar",
        &["-xzf", &arc_s, "-C", &dst_s],
        ext_dir,
        to,
        &tar_env,
        "extract tar.gz archive",
        arc_name,
    )?;
    Ok(())
}

/// The path of a program in the Windows system directory, without a search on `PATH`.
pub(in crate::phase2) fn win_sys32_bin(rel: &str) -> Option<String> {
    #[cfg(windows)]
    {
        let root = std::env::var("SystemRoot")
            .or_else(|_| std::env::var("WINDIR"))
            .unwrap_or_else(|_| "C:\\Windows".into());
        let c = PathBuf::from(root).join("System32").join(rel);
        c.is_file().then(|| c.to_string_lossy().into_owned())
    }
    #[cfg(not(windows))]
    {
        let _ = rel;
        None
    }
}
