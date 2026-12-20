//! Cross-platform `PATH` bin-shim management (`--bin-shim` / `--bin-shim-dir`)
//! exposing `agy-fast-mcp` and `agy-fast` safely without clobbering unrelated binaries,
//! plus verified external `PATH` detection (e.g. Homebrew / Cargo installs).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use super::{
    PLUGIN_NAME, agy_cli, canonicalize_entry_compare_path, config, find_executable_on_path,
    lstat_safe, native_binary_path, to_compare_path, write_file_atomically,
};
use crate::utils::fs_utils::{read_regular_file_nofollow_bounded, resolve_path};

pub const WINDOWS_SHIM_MARKER: &str = "@rem agy-fast-managed-shim";
const MAX_SHIM_FILE_BYTES: u64 = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShimKind {
    UnixSymlink,
    WindowsCmd,
}

#[derive(Debug, Clone, Copy)]
struct ShimSpec {
    logical_name: &'static str,
    file_name: &'static str,
    invoke_as_installer: bool,
    kind: ShimKind,
}

const SHIM_SPECS: &[ShimSpec] = if cfg!(windows) {
    &[
        ShimSpec {
            logical_name: "agy-fast-mcp",
            file_name: "agy-fast-mcp.cmd",
            invoke_as_installer: false,
            kind: ShimKind::WindowsCmd,
        },
        ShimSpec {
            logical_name: PLUGIN_NAME,
            file_name: "agy-fast.cmd",
            invoke_as_installer: true,
            kind: ShimKind::WindowsCmd,
        },
    ]
} else {
    &[
        ShimSpec {
            logical_name: "agy-fast-mcp",
            file_name: "agy-fast-mcp",
            invoke_as_installer: false,
            kind: ShimKind::UnixSymlink,
        },
        ShimSpec {
            logical_name: PLUGIN_NAME,
            file_name: "agy-fast",
            invoke_as_installer: true,
            kind: ShimKind::UnixSymlink,
        },
    ]
};

#[must_use]
pub fn resolve_bin_shim_dir(explicit: &str) -> PathBuf {
    let t = explicit.trim();
    if !t.is_empty() {
        return resolve_path(t, None);
    }
    if cfg!(windows)
        && let Ok(la) = std::env::var("LOCALAPPDATA")
        && !la.trim().is_empty()
    {
        return PathBuf::from(la.trim())
            .join("Programs")
            .join(PLUGIN_NAME)
            .join("bin");
    }
    config::get_home_dir().join(".local/bin")
}

#[must_use]
pub fn is_dir_on_path(dir: &Path) -> bool {
    let target = canonicalize_entry_compare_path(dir);
    std::env::var_os("PATH").is_some_and(|raw| {
        std::env::split_paths(&raw)
            .any(|e| !e.as_os_str().is_empty() && canonicalize_entry_compare_path(&e) == target)
    })
}

fn is_trusted_external_bin_path(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let Ok(real) = fs::canonicalize(path) else {
        return false;
    };
    if let Ok(cwd) = std::env::current_dir()
        && let Ok(cwd_real) = fs::canonicalize(cwd)
        && real.starts_with(&cwd_real)
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = fs::metadata(&real) else {
            return false;
        };
        let uid = rustix::process::getuid().as_raw();
        let ok_m = |m: &fs::Metadata| (m.uid() == uid || m.uid() == 0) && (m.mode() & 0o002 == 0);
        if !meta.is_file() || !ok_m(&meta) {
            return false;
        }
        if let Some(p) = real.parent()
            && !fs::metadata(p).is_ok_and(|pm| pm.is_dir() && ok_m(&pm))
        {
            return false;
        }
    }
    true
}

fn is_agy_fast_executable(path: &Path) -> bool {
    if !is_trusted_external_bin_path(path) {
        return false;
    }
    let mut cmd = Command::new(path);
    cmd.arg("--help");
    agy_cli::spawn_and_capture(
        &mut cmd,
        None,
        Duration::from_secs(2),
        "external shim probe",
    )
    .is_ok_and(|c| {
        c.status.success()
            && (String::from_utf8_lossy(&c.stdout).contains("agy-fast")
                || String::from_utf8_lossy(&c.stderr).contains("agy-fast"))
    })
}

fn is_owned_target_path(cand: &Path, target_bin: &Path, plugin_dir: &Path) -> bool {
    let cc = canonicalize_entry_compare_path(cand);
    cc == canonicalize_entry_compare_path(target_bin)
        || to_compare_path(cand) == to_compare_path(target_bin)
        || Path::new(&cc).starts_with(Path::new(&canonicalize_entry_compare_path(plugin_dir)))
        || Path::new(&to_compare_path(cand)).starts_with(Path::new(&to_compare_path(plugin_dir)))
}

#[must_use]
pub fn extract_windows_shim_target(txt: &str) -> Option<PathBuf> {
    if !txt.contains(WINDOWS_SHIM_MARKER) {
        return None;
    }
    for line in txt.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix('"')
            && let Some(end) = rest.find('"')
            && rest[end + 1..].trim() == "%*"
        {
            let unesc = rest[..end].replace("%%", "%");
            if !unesc.is_empty() {
                return Some(PathBuf::from(unesc));
            }
        }
    }
    None
}

pub fn render_windows_cmd_shim(
    target_bin: &Path,
    invoke_as_installer: bool,
) -> Result<String, String> {
    let s = target_bin.to_string_lossy().replace('/', "\\");
    if s.contains('"') || super::has_control_chars(&s) {
        return Err(format!(
            "Unsafe character in target binary path for Windows shim: {s}"
        ));
    }
    let esc = s.replace('%', "%%");
    Ok(if invoke_as_installer {
        format!(
            "@echo off\r\n{WINDOWS_SHIM_MARKER}\r\nsetlocal\r\nset \"AGY_FAST_INVOKED_AS=agy-fast\"\r\n\"{esc}\" %*\r\n"
        )
    } else {
        format!("@echo off\r\n{WINDOWS_SHIM_MARKER}\r\n\"{esc}\" %*\r\n")
    })
}

fn read_managed_target(shim_path: &Path, kind: ShimKind) -> Option<PathBuf> {
    if kind == ShimKind::UnixSymlink {
        let raw = fs::read_link(shim_path).ok()?;
        return Some(if raw.is_absolute() {
            raw
        } else {
            shim_path
                .parent()
                .map_or_else(|| raw.clone(), |p| p.join(&raw))
        });
    }
    let txt = String::from_utf8(
        read_regular_file_nofollow_bounded(shim_path, MAX_SHIM_FILE_BYTES, false).ok()?,
    )
    .ok()?;
    extract_windows_shim_target(&txt)
}

fn entry_matches_kind(st: &fs::Metadata, kind: ShimKind) -> bool {
    if kind == ShimKind::UnixSymlink {
        st.file_type().is_symlink()
    } else {
        st.is_file() && !st.file_type().is_symlink()
    }
}

fn is_shim_owned_by_install(
    shim_path: &Path,
    kind: ShimKind,
    expected_bin: &Path,
    plugin_dir: &Path,
) -> bool {
    lstat_safe(shim_path).is_some_and(|st| entry_matches_kind(&st, kind))
        && read_managed_target(shim_path, kind)
            .is_some_and(|t| is_owned_target_path(&t, expected_bin, plugin_dir))
}

fn validate_shim_destination(
    shim_path: &Path,
    kind: ShimKind,
    target_bin: &Path,
    plugin_dir: &Path,
) -> Result<(), String> {
    let Some(st) = lstat_safe(shim_path) else {
        return Ok(());
    };
    if !entry_matches_kind(&st, kind) {
        return Err(format!(
            "Refusing to overwrite existing unmanaged entry at {}.",
            shim_path.display()
        ));
    }
    if !read_managed_target(shim_path, kind)
        .is_some_and(|t| is_owned_target_path(&t, target_bin, plugin_dir))
    {
        return Err(format!(
            "Refusing to overwrite unrelated or foreign-installation shim at {}.",
            shim_path.display()
        ));
    }
    Ok(())
}

pub fn sync_bin_shims(
    plugin_dir: &Path,
    shim_dir: &Path,
    quiet: bool,
) -> Result<Vec<PathBuf>, String> {
    let target_bin = native_binary_path(plugin_dir);
    if !target_bin.is_file() {
        return Err(format!(
            "Cannot create bin shims: native binary not found at {}",
            target_bin.display()
        ));
    }
    fs::create_dir_all(shim_dir)
        .map_err(|e| format!("Failed to create bin shim dir {}: {e}", shim_dir.display()))?;
    if !shim_dir.is_dir() {
        return Err(format!(
            "Bin shim path is not a directory: {}",
            shim_dir.display()
        ));
    }

    let mut planned = Vec::with_capacity(SHIM_SPECS.len());
    for spec in SHIM_SPECS {
        let path = shim_dir.join(spec.file_name);
        validate_shim_destination(&path, spec.kind, &target_bin, plugin_dir)?;
        let body = if spec.kind == ShimKind::WindowsCmd {
            Some(render_windows_cmd_shim(
                &target_bin,
                spec.invoke_as_installer,
            )?)
        } else {
            None
        };
        planned.push((spec, path, body));
    }

    let mut installed = Vec::with_capacity(planned.len());
    for (spec, shim_path, body) in planned {
        match spec.kind {
            ShimKind::WindowsCmd => {
                if let Some(txt) = body {
                    write_file_atomically(&shim_path, &txt, None)?;
                }
            }
            ShimKind::UnixSymlink => {
                #[cfg(unix)]
                {
                    let tmp = shim_dir.join(format!(
                        ".{}.agy-shim-{}",
                        spec.file_name,
                        crate::utils::fs_utils::random_hex_bytes(8)
                    ));
                    let _ = fs::remove_file(&tmp);
                    std::os::unix::fs::symlink(&target_bin, &tmp).map_err(|e| {
                        format!(
                            "Failed to create symlink {} -> {}: {e}",
                            tmp.display(),
                            target_bin.display()
                        )
                    })?;
                    if let Err(e) = fs::rename(&tmp, &shim_path) {
                        let _ = fs::remove_file(&tmp);
                        return Err(format!(
                            "Failed to place bin shim {}: {e}",
                            shim_path.display()
                        ));
                    }
                }
            }
        }
        installed.push(shim_path);
    }

    if !quiet {
        let names: Vec<String> = installed
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        println!(
            "Installed PATH bin shims in {}: {}",
            shim_dir.display(),
            names.join(", ")
        );
        if !is_dir_on_path(shim_dir) {
            println!(
                "Note: {} is not currently on PATH. Add it to your shell profile to invoke `agy-fast` and `agy-fast-mcp` directly.",
                shim_dir.display()
            );
        }
    }
    Ok(installed)
}

#[must_use]
pub fn inspect_bin_shims(plugin_dir: &Path, explicit_dir: &str) -> Vec<Value> {
    let shim_dir = resolve_bin_shim_dir(explicit_dir);
    let (default_on_path, expected_bin) =
        (is_dir_on_path(&shim_dir), native_binary_path(plugin_dir));
    let expected_cmp = canonicalize_entry_compare_path(&expected_bin);
    SHIM_SPECS
        .iter()
        .map(|spec| {
            let (mut path, mut dir, mut on_path) = (
                shim_dir.join(spec.file_name),
                shim_dir.clone(),
                default_on_path,
            );
            let (status, target) = match lstat_safe(&path) {
                None if explicit_dir.trim().is_empty() => {
                    if let Some(ext) = find_executable_on_path(spec.logical_name) {
                        if let Some(p) = ext.parent() {
                            dir = p.to_path_buf();
                        }
                        let resolved = fs::canonicalize(&ext).unwrap_or_else(|_| ext.clone());
                        let st = if is_agy_fast_executable(&ext) {
                            "external"
                        } else {
                            "unmanaged"
                        };
                        path = ext;
                        on_path = true;
                        (st, Some(resolved.to_string_lossy().into_owned()))
                    } else {
                        ("missing", None)
                    }
                }
                None => ("missing", None),
                Some(st) if entry_matches_kind(&st, spec.kind) => {
                    match read_managed_target(&path, spec.kind) {
                        None => ("unmanaged", None),
                        Some(t) => {
                            let ts = t.to_string_lossy().into_owned();
                            let exact = canonicalize_entry_compare_path(&t) == expected_cmp
                                || to_compare_path(&t) == to_compare_path(&expected_bin);
                            if exact && expected_bin.is_file() {
                                ("ok", Some(ts))
                            } else if is_owned_target_path(&t, &expected_bin, plugin_dir) {
                                ("stale", Some(ts))
                            } else {
                                ("unmanaged", Some(ts))
                            }
                        }
                    }
                }
                Some(_) => ("unmanaged", None),
            };
            json!({
                "name": spec.logical_name, "path": path.to_string_lossy(),
                "shimDir": dir.to_string_lossy(), "status": status, "target": target, "onPath": on_path,
            })
        })
        .collect()
}

#[cfg(windows)]
const LEGACY_PS1_MARKER: &str = "# agy-fast-managed-shim";

#[cfg(windows)]
fn is_legacy_owned_ps1(path: &Path, expected_bin: &Path, plugin_dir: &Path) -> bool {
    let Ok(bytes) = read_regular_file_nofollow_bounded(path, MAX_SHIM_FILE_BYTES, false) else {
        return false;
    };
    let Ok(txt) = String::from_utf8(bytes) else {
        return false;
    };
    if !txt.contains(LEGACY_PS1_MARKER) {
        return false;
    }
    let want_bin = to_compare_path(expected_bin);
    let want_dir = to_compare_path(plugin_dir);
    let low = txt.to_ascii_lowercase();
    low.contains(&want_bin) || low.contains(&want_dir)
}

#[must_use]
pub fn has_owned_bin_shims(plugin_dir: &Path, explicit_dir: &str) -> bool {
    let (shim_dir, expected_bin) = (
        resolve_bin_shim_dir(explicit_dir),
        native_binary_path(plugin_dir),
    );
    let active = SHIM_SPECS.iter().any(|s| {
        is_shim_owned_by_install(
            &shim_dir.join(s.file_name),
            s.kind,
            &expected_bin,
            plugin_dir,
        )
    });
    #[cfg(windows)]
    if !active {
        return ["agy-fast-mcp.ps1", "agy-fast.ps1"]
            .iter()
            .any(|n| is_legacy_owned_ps1(&shim_dir.join(n), &expected_bin, plugin_dir));
    }
    active
}

pub fn remove_bin_shims(
    plugin_dir: &Path,
    explicit_dir: &str,
    quiet: bool,
) -> Result<Vec<PathBuf>, String> {
    let (shim_dir, expected_bin, mut removed) = (
        resolve_bin_shim_dir(explicit_dir),
        native_binary_path(plugin_dir),
        Vec::new(),
    );
    for spec in SHIM_SPECS {
        let p = shim_dir.join(spec.file_name);
        if is_shim_owned_by_install(&p, spec.kind, &expected_bin, plugin_dir) {
            fs::remove_file(&p)
                .map_err(|e| format!("Failed to remove bin shim {}: {e}", p.display()))?;
            removed.push(p);
        }
    }
    #[cfg(windows)]
    for n in ["agy-fast-mcp.ps1", "agy-fast.ps1"] {
        let p = shim_dir.join(n);
        if is_legacy_owned_ps1(&p, &expected_bin, plugin_dir) {
            fs::remove_file(&p)
                .map_err(|e| format!("Failed to remove legacy shim {}: {e}", p.display()))?;
            removed.push(p);
        }
    }
    if !quiet && !removed.is_empty() {
        let names: Vec<String> = removed
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        println!(
            "Removed PATH bin shims from {}: {}",
            shim_dir.display(),
            names.join(", ")
        );
    }
    Ok(removed)
}
