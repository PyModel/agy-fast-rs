use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::super::{
    bundle, is_executable_file, is_native_mcp_command, is_owned_by_current_user,
    native_binary_path, to_compare_path,
};
use crate::runtime::{ParsedServerCliArgs, parse_mcp_server_cli_args};
use crate::utils::fs_utils::{relative_path, to_posix_path};

fn is_safe_system_bin_dir(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        matches!(
            dir.to_string_lossy().as_ref(),
            "/usr/local/bin"
                | "/opt/homebrew/bin"
                | "/usr/bin"
                | "/bin"
                | "/home/linuxbrew/.linuxbrew/bin"
                | "/opt/local/bin"
        )
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        false
    }
}

pub(crate) fn project_workspace_from_target(target_dir: &Path) -> Option<PathBuf> {
    target_dir
        .parent()?
        .parent()?
        .parent()
        .map(Path::to_path_buf)
}

fn is_project_local(target_dir: &Path, project_dir: Option<&Path>) -> bool {
    let ct = fs::canonicalize(target_dir).unwrap_or_else(|_| target_dir.to_path_buf());
    if to_posix_path(&ct).contains("/.agents/plugins/") {
        return true;
    }
    project_dir.is_some_and(|proj| {
        let cp = fs::canonicalize(proj).unwrap_or_else(|_| proj.to_path_buf());
        let rel = relative_path(&cp, &ct);
        let p = to_posix_path(&rel);
        !rel.is_absolute() && p != ".." && !p.starts_with("../")
    })
}

pub(crate) fn compute_regular_file_sha256_hex(path: &Path) -> Option<String> {
    let sm = fs::symlink_metadata(path).ok()?;
    if sm.file_type().is_symlink() || !sm.is_file() {
        return None;
    }
    let mut r = std::io::BufReader::new(fs::File::open(path).ok()?);
    let (mut h, mut buf) = (Sha256::new(), vec![0u8; 64 * 1024]);
    loop {
        let n = r.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Some(hex::encode(h.finalize()))
}

pub(crate) fn matches_running_exe(real: &Path) -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|e| fs::canonicalize(e).ok())
        .is_some_and(|cur| {
            cur == real
                || compute_regular_file_sha256_hex(&cur)
                    .zip(compute_regular_file_sha256_hex(real))
                    .is_some_and(|(a, b)| a == b)
        })
}

pub(super) fn is_trusted_native_mcp_executable_with_allow(
    cand: &Path,
    target_dir: &Path,
    project_dir: Option<&Path>,
    trusted_bin: Option<&Path>,
    trusted_sha: Option<&str>,
) -> bool {
    if !is_native_mcp_command(&cand.to_string_lossy()) || !is_executable_file(cand) {
        return false;
    }
    let (Ok(real), Ok(meta)) = (fs::canonicalize(cand), fs::metadata(cand)) else {
        return false;
    };
    if !is_native_mcp_command(&real.to_string_lossy()) || !meta.is_file() {
        return false;
    }
    let in_bin = |p: &Path| {
        fs::canonicalize(target_dir.join("bin")).is_ok_and(|rb| {
            p.parent()
                .is_some_and(|par| to_compare_path(par) == to_compare_path(&rb))
        })
    };
    if let Some(tb) = trusted_bin
        && fs::symlink_metadata(tb).is_ok_and(|s| !s.file_type().is_symlink() && s.is_file())
        && let Ok(rt) = fs::canonicalize(tb)
        && in_bin(&rt)
        && to_compare_path(&real) == to_compare_path(&rt)
        && is_owned_by_current_user(&meta)
        && trusted_sha.is_none_or(|exp| {
            compute_regular_file_sha256_hex(&real).is_some_and(|a| a.eq_ignore_ascii_case(exp))
        })
    {
        return true;
    }
    if matches_running_exe(&real) || real.parent().is_some_and(is_safe_system_bin_dir) {
        return true;
    }
    is_owned_by_current_user(&meta) && !is_project_local(target_dir, project_dir) && in_bin(&real)
}

pub(super) fn is_safe_mcp_server_args(args: &[String]) -> bool {
    matches!(
        parse_mcp_server_cli_args(args, Some(&HashMap::new())),
        Ok(ParsedServerCliArgs::Run { .. })
    )
}

fn parse_direct_hook_exe(trimmed: &str, target_dir: &Path) -> Option<PathBuf> {
    if trimmed.is_empty()
        || trimmed.contains([
            ';', '&', '|', '$', '`', '(', ')', '<', '>', '\n', '\r', '\0',
        ])
    {
        return None;
    }
    let prefix = trimmed.strip_suffix(" session-start")?.trim();
    let unq = prefix
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| prefix.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(prefix);
    if unq.is_empty() || unq.contains(['"', '\'']) {
        return None;
    }
    let (cand, exp) = (PathBuf::from(unq), native_binary_path(target_dir));
    let same = to_compare_path(&cand) == to_compare_path(&exp)
        || fs::canonicalize(&cand)
            .ok()
            .zip(fs::canonicalize(&exp).ok())
            .is_some_and(|(a, b)| to_compare_path(&a) == to_compare_path(&b));
    same.then_some(cand)
}

pub(super) fn resolve_trusted_hook_executable(
    cmd_str: &str,
    target_dir: &Path,
    native_bin: &Path,
    is_trusted: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    let untrusted = || {
        "Refusing to execute untrusted SessionStart hook command in read-only doctor; run 'agy-fast install --force' to restore the managed native hook.".to_string()
    };
    let trimmed = cmd_str.trim();
    let matches_inst = bundle::render_installed_native_hook_command(target_dir)
        .is_ok_and(|t| t == trimmed)
        || fs::canonicalize(target_dir).is_ok_and(|c| {
            bundle::render_installed_native_hook_command(&c).is_ok_and(|t| t == trimmed)
        });
    if matches_inst {
        if !is_executable_file(native_bin) {
            return Err(format!(
                "Missing SessionStart binary: {}",
                native_bin.display()
            ));
        }
        return if is_trusted(native_bin) {
            Ok(native_bin.to_path_buf())
        } else {
            Err(untrusted())
        };
    }
    if bundle::embedded_default_hook_command().as_deref() == Some(trimmed) {
        let mut dirs = vec![
            target_dir.to_path_buf(),
            target_dir.join(".agents/plugins/agy-fast"),
        ];
        if let Some(gh) = std::env::var_os("GEMINI_HOME").filter(|v| !v.is_empty()) {
            dirs.push(PathBuf::from(gh).join("config/plugins/agy-fast"));
        }
        if let Some(home) = crate::utils::fs_utils::home_dir() {
            dirs.push(home.join(".gemini/config/plugins/agy-fast"));
        }
        let mut found = dirs.into_iter().find_map(|d| {
            let b = native_binary_path(&d);
            (is_executable_file(&b) && d.join("plugin.json").is_file()).then_some(b)
        });
        if found.is_none() {
            let exe_name = if cfg!(windows) {
                "agy-fast-mcp.exe"
            } else {
                "agy-fast-mcp"
            };
            let mut bins = Vec::new();
            #[cfg(unix)]
            {
                bins.push(PathBuf::from("/opt/homebrew/bin/agy-fast-mcp"));
                bins.push(PathBuf::from("/usr/local/bin/agy-fast-mcp"));
            }
            if let Some(home) = crate::utils::fs_utils::home_dir() {
                bins.extend([
                    home.join(".local/bin").join(exe_name),
                    home.join(".cargo/bin").join(exe_name),
                ]);
            }
            found = bins.into_iter().find(|b| is_executable_file(b));
        }
        return match found {
            Some(exe) if is_trusted(&exe) => Ok(exe),
            Some(_) => Err(untrusted()),
            None => Err(format!(
                "Missing SessionStart binary: {}",
                native_bin.display()
            )),
        };
    }
    match parse_direct_hook_exe(trimmed, target_dir) {
        Some(exe) if is_trusted(&exe) => Ok(exe),
        _ => Err(untrusted()),
    }
}
