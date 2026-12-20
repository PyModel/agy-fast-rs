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

pub(super) fn expand_plugin_root_placeholder(raw: &str, target_dir: &Path) -> String {
    let target_str = target_dir.to_string_lossy();
    raw.replace("${PLUGIN_ROOT}", &target_str)
}

pub(super) fn resolve_command_on_path(cmd: &str) -> Option<PathBuf> {
    if cmd.is_empty() || cmd.contains(['/', '\\']) {
        return None;
    }
    let raw_path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&raw_path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let direct = dir.join(cmd);
        if is_executable_file(&direct) {
            return Some(direct);
        }
        if cfg!(windows) {
            let pathext =
                std::env::var("PATHEXT").unwrap_or_else(|_| String::from(".COM;.EXE;.BAT;.CMD"));
            for ext in pathext.split(';').filter(|e| !e.is_empty()) {
                let candidate = dir.join(format!("{cmd}{ext}"));
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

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

fn files_have_same_bytes(a: &Path, b: &Path) -> bool {
    let (Ok(meta_a), Ok(meta_b)) = (fs::metadata(a), fs::metadata(b)) else {
        return false;
    };
    if !meta_a.is_file() || !meta_b.is_file() || meta_a.len() != meta_b.len() {
        return false;
    }
    let (Ok(file_a), Ok(file_b)) = (fs::File::open(a), fs::File::open(b)) else {
        return false;
    };
    let mut reader_a = std::io::BufReader::new(file_a);
    let mut reader_b = std::io::BufReader::new(file_b);
    let mut buf_a = vec![0u8; 64 * 1024];
    let mut buf_b = vec![0u8; 64 * 1024];
    loop {
        let Ok(read_a) = reader_a.read(&mut buf_a) else {
            return false;
        };
        let Ok(read_b) = reader_b.read(&mut buf_b) else {
            return false;
        };
        if read_a != read_b || buf_a.get(..read_a) != buf_b.get(..read_b) {
            return false;
        }
        if read_a == 0 {
            return true;
        }
    }
}

fn matches_running_executable(real_candidate: &Path) -> bool {
    let Ok(current_exe) = std::env::current_exe() else {
        return false;
    };
    let Ok(real_current) = fs::canonicalize(&current_exe) else {
        return false;
    };
    real_current == real_candidate || files_have_same_bytes(&real_current, real_candidate)
}

fn path_is_inside(root: &Path, candidate: &Path) -> bool {
    let rel = relative_path(root, candidate);
    let posix = to_posix_path(&rel);
    !rel.is_absolute() && posix != ".." && !posix.starts_with("../")
}

pub(crate) fn project_workspace_from_target(target_dir: &Path) -> Option<PathBuf> {
    target_dir
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(Path::to_path_buf)
}

fn is_project_local_plugin_dir(target_dir: &Path, project_dir: Option<&Path>) -> bool {
    let canon_target = fs::canonicalize(target_dir).unwrap_or_else(|_| target_dir.to_path_buf());
    let posix = to_posix_path(&canon_target);
    if posix.contains("/.agents/plugins/") {
        return true;
    }
    if let Some(project) = project_dir {
        let canon_project = fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
        if path_is_inside(&canon_project, &canon_target) {
            return true;
        }
    }
    false
}

/// Computes the lowercase SHA-256 hex digest of a non-symlink regular file.
pub(crate) fn compute_regular_file_sha256_hex(path: &Path) -> Option<String> {
    let smeta = fs::symlink_metadata(path).ok()?;
    if smeta.file_type().is_symlink() || !smeta.is_file() {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(buf.get(..n).unwrap_or(&[]));
    }
    Some(hex::encode(hasher.finalize()))
}

/// Returns `true` only when `candidate` resolves to a trusted native `agy-fast-mcp` / `agy-fast`
/// executable: the running doctor executable, an owned binary in an independently installed
/// plugin directory, or a binary in a safe system bin directory. A project-controlled
/// executable is never trusted merely because the checkout owner owns the file.
pub(super) fn is_trusted_native_mcp_executable_with_allow(
    candidate: &Path,
    target_dir: &Path,
    project_dir: Option<&Path>,
    trusted_target_bin: Option<&Path>,
    trusted_target_sha256: Option<&str>,
) -> bool {
    if !is_native_mcp_command(&candidate.to_string_lossy()) || !is_executable_file(candidate) {
        return false;
    }
    let Ok(real_candidate) = fs::canonicalize(candidate) else {
        return false;
    };
    if !is_native_mcp_command(&real_candidate.to_string_lossy()) {
        return false;
    }
    let Ok(meta) = fs::metadata(&real_candidate) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if let Some(trusted) = trusted_target_bin
        && let Ok(trusted_smeta) = fs::symlink_metadata(trusted)
        && !trusted_smeta.file_type().is_symlink()
        && trusted_smeta.is_file()
        && let Ok(real_trusted) = fs::canonicalize(trusted)
        && let Ok(real_bin_dir) = fs::canonicalize(target_dir.join("bin"))
        && real_trusted
            .parent()
            .is_some_and(|p| to_compare_path(p) == to_compare_path(&real_bin_dir))
        && to_compare_path(&real_candidate) == to_compare_path(&real_trusted)
        && is_owned_by_current_user(&meta)
        && trusted_target_sha256.is_none_or(|expected| {
            compute_regular_file_sha256_hex(&real_candidate)
                .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
        })
    {
        return true;
    }
    if matches_running_executable(&real_candidate) {
        return true;
    }
    if real_candidate.parent().is_some_and(is_safe_system_bin_dir) {
        return true;
    }
    if is_owned_by_current_user(&meta)
        && !is_project_local_plugin_dir(target_dir, project_dir)
        && let Ok(real_bin_dir) = fs::canonicalize(target_dir.join("bin"))
        && real_candidate
            .parent()
            .is_some_and(|p| to_compare_path(p) == to_compare_path(&real_bin_dir))
    {
        return true;
    }
    false
}

pub(super) fn is_safe_mcp_server_args(args: &[String]) -> bool {
    let empty_env = HashMap::new();
    matches!(
        parse_mcp_server_cli_args(args, Some(&empty_env)),
        Ok(ParsedServerCliArgs::Run { .. })
    )
}

/// Returns `Some(path)` only when `cmd_str` is a direct, shell-injection-free
/// `<target_dir/bin/agy-fast-mcp> session-start` invocation.
pub(super) fn parse_direct_native_hook_executable(
    cmd_str: &str,
    target_dir: &Path,
) -> Option<PathBuf> {
    let trimmed = cmd_str.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| {
            matches!(
                c,
                ';' | '&' | '|' | '$' | '`' | '(' | ')' | '<' | '>' | '\n' | '\r' | '\0'
            )
        })
    {
        return None;
    }
    let prefix = trimmed.strip_suffix(" session-start")?;
    let unquoted = prefix
        .trim()
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            prefix
                .trim()
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })
        .unwrap_or_else(|| prefix.trim());
    if unquoted.is_empty() || unquoted.contains(['"', '\'']) {
        return None;
    }
    let cand = PathBuf::from(unquoted);
    let expected = native_binary_path(target_dir);
    let matches_target_bin = to_compare_path(&cand) == to_compare_path(&expected)
        || fs::canonicalize(&cand)
            .ok()
            .zip(fs::canonicalize(&expected).ok())
            .is_some_and(|(a, b)| to_compare_path(&a) == to_compare_path(&b));
    matches_target_bin.then_some(cand)
}

pub(super) fn is_trusted_native_hook_command_with_allow(
    cmd_str: &str,
    target_dir: &Path,
    project_dir: Option<&Path>,
    trusted_target_bin: Option<&Path>,
    trusted_target_sha256: Option<&str>,
) -> bool {
    let trimmed = cmd_str.trim();
    if trimmed.is_empty() {
        return false;
    }
    if bundle::render_installed_native_hook_command(target_dir)
        .ok()
        .as_deref()
        == Some(trimmed)
    {
        return true;
    }
    if let Ok(canon_target) = fs::canonicalize(target_dir)
        && bundle::render_installed_native_hook_command(&canon_target)
            .ok()
            .as_deref()
            == Some(trimmed)
    {
        return true;
    }
    if bundle::embedded_default_hook_command().as_deref() == Some(trimmed) {
        return true;
    }
    let Some(cand) = parse_direct_native_hook_executable(trimmed, target_dir) else {
        return false;
    };
    is_trusted_native_mcp_executable_with_allow(
        &cand,
        target_dir,
        project_dir,
        trusted_target_bin,
        trusted_target_sha256,
    )
}

pub(super) fn resolve_embedded_default_hook_executable(target_dir: &Path) -> Option<PathBuf> {
    let mut dirs = vec![target_dir.to_path_buf()];
    if let Some(gemini_home) = std::env::var_os("GEMINI_HOME")
        && !gemini_home.is_empty()
    {
        dirs.push(PathBuf::from(gemini_home).join("config/plugins/agy-fast"));
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        dirs.push(PathBuf::from(home).join(".gemini/config/plugins/agy-fast"));
    }
    dirs.push(target_dir.join(".agents/plugins/agy-fast"));
    for dir in dirs {
        let bin = dir.join("bin").join("agy-fast-mcp");
        if is_executable_file(&bin) && dir.join("plugin.json").is_file() {
            return Some(bin);
        }
    }
    None
}
