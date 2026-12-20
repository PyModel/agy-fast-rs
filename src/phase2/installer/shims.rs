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
    is_executable_file, lstat_safe, native_binary_path, to_compare_path, write_file_atomically,
};
use crate::utils::fs_utils::{read_regular_file_nofollow_bounded, resolve_path};

pub const WINDOWS_SHIM_MARKER: &str = "@rem agy-fast-managed-shim";
const MAX_SHIM_FILE_BYTES: u64 = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShimKind {
    UnixSymlink,
    WindowsCmd,
}

const SHIM_SPECS: &[(&str, &str, bool, ShimKind)] = if cfg!(windows) {
    &[
        (
            "agy-fast-mcp",
            "agy-fast-mcp.cmd",
            false,
            ShimKind::WindowsCmd,
        ),
        (PLUGIN_NAME, "agy-fast.cmd", true, ShimKind::WindowsCmd),
    ]
} else {
    &[
        ("agy-fast-mcp", "agy-fast-mcp", false, ShimKind::UnixSymlink),
        (PLUGIN_NAME, "agy-fast", true, ShimKind::UnixSymlink),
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

fn is_safe_external_file(real: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = fs::metadata(real) else {
            return false;
        };
        let uid = rustix::process::getuid().as_raw();
        let ok_m = |m: &fs::Metadata| (m.uid() == uid || m.uid() == 0) && (m.mode() & 0o002 == 0);
        if !meta.is_file() || !ok_m(&meta) {
            return false;
        }
        real.parent()
            .is_none_or(|p| fs::metadata(p).is_ok_and(|pm| pm.is_dir() && ok_m(&pm)))
    }
    #[cfg(not(unix))]
    {
        fs::metadata(real).is_ok_and(|m| m.is_file())
    }
}

fn has_project_marker(dir: &Path) -> bool {
    [".git", "Cargo.toml", "package.json", "plugin.json"]
        .iter()
        .any(|m| dir.join(m).exists())
}

#[cfg(unix)]
fn is_trusted_external_root(real: &Path, parent: &Path, home_real: &Path) -> bool {
    use std::path::Component::Normal;
    let flat_sys = [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/home/linuxbrew/.linuxbrew/bin",
        "/opt/local/bin",
        "/run/current-system/sw/bin",
        "/snap/bin",
    ];
    let cellar = [
        "/opt/homebrew/Cellar",
        "/usr/local/Cellar",
        "/home/linuxbrew/.linuxbrew/Cellar",
    ];
    if flat_sys.iter().any(|d| parent == Path::new(d))
        || [".cargo/bin", ".local/bin", ".nix-profile/bin"]
            .iter()
            .any(|r| parent == home_real.join(r))
    {
        return true;
    }
    if cellar.iter().any(|c| {
        real.strip_prefix(c).is_ok_and(|rel| {
            let cs: Vec<_> = rel.components().collect();
            matches!(cs.as_slice(), [Normal(p), Normal(v), Normal(b), Normal(_)]
                if *b == "bin" && !has_project_marker(&Path::new(c).join(p))
                    && !has_project_marker(&Path::new(c).join(p).join(v)))
        })
    }) {
        return true;
    }
    real.strip_prefix("/nix/store").is_ok_and(|rel| {
        let cs: Vec<_> = rel.components().collect();
        matches!(cs.as_slice(), [Normal(_), Normal(b), Normal(_)] if *b == "bin")
    })
}

#[cfg(not(unix))]
fn is_trusted_external_root(real: &Path, parent: &Path, home_real: &Path) -> bool {
    let (pc, rc) = (
        canonicalize_entry_compare_path(parent),
        canonicalize_entry_compare_path(real),
    );
    let eq_dir = |b: &Path| pc == canonicalize_entry_compare_path(b);
    let under_d = |b: &Path, max_d: usize| {
        Path::new(&rc)
            .strip_prefix(canonicalize_entry_compare_path(b))
            .is_ok_and(|rel| {
                let n = rel.components().count();
                (2..=max_d).contains(&n)
                    && real
                        .ancestors()
                        .skip(1)
                        .take(n - 1)
                        .all(|d| !has_project_marker(d))
            })
    };
    let env_p = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    [".cargo/bin", ".local/bin", "scoop/shims"]
        .iter()
        .any(|r| eq_dir(&home_real.join(r)))
        || [
            ("LOCALAPPDATA", "Microsoft\\WinGet\\Links"),
            ("LOCALAPPDATA", "Programs\\agy-fast\\bin"),
            ("ProgramData", "chocolatey\\bin"),
        ]
        .iter()
        .any(|&(k, s)| env_p(k).is_some_and(|p| eq_dir(&p.join(s))))
        || under_d(&home_real.join("scoop/apps"), 4)
        || ["ProgramFiles", "ProgramFiles(x86)"]
            .iter()
            .any(|k| env_p(k).is_some_and(|p| under_d(&p, 3)))
}

fn is_agy_fast_executable(path: &Path) -> bool {
    let Ok(real) = (if path.is_absolute() {
        fs::canonicalize(path)
    } else {
        return false;
    }) else {
        return false;
    };
    let Some(parent) = real.parent().filter(|_| is_safe_external_file(&real)) else {
        return false;
    };
    if super::doctor::matches_running_exe(&real) {
        return true;
    }
    let home = config::get_home_dir();
    let home_real = fs::canonicalize(&home).unwrap_or(home);
    if has_project_marker(parent) || !is_trusted_external_root(&real, parent, &home_real) {
        return false;
    }
    let mut cmd = Command::new(&real);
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
    let (cc, tc) = (canonicalize_entry_compare_path(cand), to_compare_path(cand));
    cc == canonicalize_entry_compare_path(target_bin)
        || tc == to_compare_path(target_bin)
        || Path::new(&cc).starts_with(canonicalize_entry_compare_path(plugin_dir))
        || Path::new(&tc).starts_with(to_compare_path(plugin_dir))
}

#[must_use]
pub fn extract_windows_shim_target(txt: &str) -> Option<PathBuf> {
    txt.contains(WINDOWS_SHIM_MARKER).then_some(())?;
    txt.lines().map(str::trim).find_map(|line| {
        let rest = line.strip_prefix('"')?;
        let end = rest.find('"')?;
        let unesc = rest[..end].replace("%%", "%");
        (rest[end + 1..].trim() == "%*" && !unesc.is_empty()).then(|| PathBuf::from(unesc))
    })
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
    let pre = if invoke_as_installer {
        "setlocal\r\nset \"AGY_FAST_INVOKED_AS=agy-fast\"\r\n"
    } else {
        ""
    };
    Ok(format!(
        "@echo off\r\n{WINDOWS_SHIM_MARKER}\r\n{pre}\"{esc}\" %*\r\n"
    ))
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
    let bytes = read_regular_file_nofollow_bounded(shim_path, MAX_SHIM_FILE_BYTES, false).ok()?;
    extract_windows_shim_target(std::str::from_utf8(&bytes).ok()?)
}

fn entry_matches_kind(st: &fs::Metadata, kind: ShimKind) -> bool {
    if kind == ShimKind::UnixSymlink {
        st.file_type().is_symlink()
    } else {
        st.is_file() && !st.file_type().is_symlink()
    }
}

fn is_shim_owned_by_install(p: &Path, kind: ShimKind, bin: &Path, pdir: &Path) -> bool {
    lstat_safe(p).is_some_and(|st| entry_matches_kind(&st, kind))
        && read_managed_target(p, kind).is_some_and(|t| is_owned_target_path(&t, bin, pdir))
}

fn validate_shim_destination(
    p: &Path,
    kind: ShimKind,
    bin: &Path,
    pdir: &Path,
) -> Result<(), String> {
    let Some(st) = lstat_safe(p) else {
        return Ok(());
    };
    if !entry_matches_kind(&st, kind) {
        return Err(format!(
            "Refusing to overwrite existing unmanaged entry at {}.",
            p.display()
        ));
    }
    if !read_managed_target(p, kind).is_some_and(|t| is_owned_target_path(&t, bin, pdir)) {
        return Err(format!(
            "Refusing to overwrite unrelated or foreign-installation shim at {}.",
            p.display()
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
    for &(_logical, file_name, invoke_as_installer, kind) in SHIM_SPECS {
        let path = shim_dir.join(file_name);
        validate_shim_destination(&path, kind, &target_bin, plugin_dir)?;
        let body = (kind == ShimKind::WindowsCmd)
            .then(|| render_windows_cmd_shim(&target_bin, invoke_as_installer))
            .transpose()?;
        planned.push((kind, path, body));
    }
    let mut installed = Vec::with_capacity(planned.len());
    for (kind, shim_path, body) in planned {
        match kind {
            ShimKind::WindowsCmd => {
                if let Some(txt) = body {
                    write_file_atomically(&shim_path, &txt, None)?;
                }
            }
            ShimKind::UnixSymlink => {
                #[cfg(unix)]
                {
                    let f = shim_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("shim");
                    let tmp = shim_dir.join(format!(
                        ".{f}.agy-shim-{}",
                        crate::utils::fs_utils::random_hex_bytes(8)
                    ));
                    let _ = fs::remove_file(&tmp);
                    std::os::unix::fs::symlink(&target_bin, &tmp).map_err(|e| {
                        format!(
                            "Failed to symlink {} -> {}: {e}",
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
        println!(
            "Installed PATH bin shims in {}: {}",
            shim_dir.display(),
            fmt_names(&installed)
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

fn fmt_names(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(", ")
}

#[must_use]
pub fn inspect_bin_shims(plugin_dir: &Path, explicit_dir: &str) -> Vec<Value> {
    let shim_dir = resolve_bin_shim_dir(explicit_dir);
    let is_default_dir = explicit_dir.trim().is_empty();
    let (default_on_path, expected_bin) =
        (is_dir_on_path(&shim_dir), native_binary_path(plugin_dir));
    let expected_cmp = canonicalize_entry_compare_path(&expected_bin);
    let check_ext = |p: &Path| {
        (is_default_dir && is_executable_file(p) && is_agy_fast_executable(p)).then(|| {
            let resolved = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            ("external", Some(resolved.to_string_lossy().into_owned()))
        })
    };
    SHIM_SPECS.iter().map(|&(logical_name, file_name, _, kind)| {
        let (mut path, mut dir, mut on_path) = (shim_dir.join(file_name), shim_dir.clone(), default_on_path);
        let (status, target) = match lstat_safe(&path) {
            None if is_default_dir => match find_executable_on_path(logical_name) {
                Some(ext) => {
                    if let Some(p) = ext.parent() { dir = p.to_path_buf(); }
                    let resolved = fs::canonicalize(&ext).unwrap_or_else(|_| ext.clone());
                    let st = if is_agy_fast_executable(&ext) { "external" } else { "unmanaged" };
                    (path, on_path) = (ext, true);
                    (st, Some(resolved.to_string_lossy().into_owned()))
                }
                None => ("missing", None),
            },
            None => ("missing", None),
            Some(st) if entry_matches_kind(&st, kind) => match read_managed_target(&path, kind) {
                None => check_ext(&path).unwrap_or(("unmanaged", None)),
                Some(t) => {
                    let exact = canonicalize_entry_compare_path(&t) == expected_cmp
                        || to_compare_path(&t) == to_compare_path(&expected_bin);
                    let st = if exact && expected_bin.is_file() {
                        "ok"
                    } else if is_owned_target_path(&t, &expected_bin, plugin_dir) {
                        "stale"
                    } else if is_default_dir && is_executable_file(&path) && is_agy_fast_executable(&path) {
                        "external"
                    } else {
                        "unmanaged"
                    };
                    (st, Some(t.to_string_lossy().into_owned()))
                }
            },
            Some(_) => check_ext(&path).unwrap_or(("unmanaged", None)),
        };
        json!({
            "name": logical_name, "path": path.to_string_lossy(),
            "shimDir": dir.to_string_lossy(), "status": status, "target": target, "onPath": on_path,
        })
    }).collect()
}

const LEGACY_PS1_MARKER: &str = "# agy-fast-managed-shim";
const LEGACY_PS1_TARGET_PREFIX: &str = "# agy-fast-target:";

#[must_use]
pub fn extract_legacy_ps1_shim_target(txt: &str) -> Option<PathBuf> {
    let (mut marked, mut target) = (false, None);
    for line in txt.lines().map(str::trim) {
        if line == LEGACY_PS1_MARKER {
            marked = true;
        } else if let Some(rest) = line.strip_prefix(LEGACY_PS1_TARGET_PREFIX)
            && let Ok(parsed) = serde_json::from_str::<String>(rest.trim())
            && !parsed.is_empty()
        {
            target = Some(PathBuf::from(parsed));
        }
    }
    marked.then_some(target).flatten()
}

#[must_use]
pub fn is_legacy_owned_ps1(path: &Path, expected_bin: &Path, plugin_dir: &Path) -> bool {
    read_regular_file_nofollow_bounded(path, MAX_SHIM_FILE_BYTES, false)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|txt| extract_legacy_ps1_shim_target(&txt))
        .is_some_and(|t| is_owned_target_path(&t, expected_bin, plugin_dir))
}

#[must_use]
pub fn has_owned_bin_shims(plugin_dir: &Path, explicit_dir: &str) -> bool {
    let (shim_dir, expected_bin) = (
        resolve_bin_shim_dir(explicit_dir),
        native_binary_path(plugin_dir),
    );
    let active = SHIM_SPECS.iter().any(|&(_, file_name, _, kind)| {
        is_shim_owned_by_install(&shim_dir.join(file_name), kind, &expected_bin, plugin_dir)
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
    for &(_, file_name, _, kind) in SHIM_SPECS {
        let p = shim_dir.join(file_name);
        if is_shim_owned_by_install(&p, kind, &expected_bin, plugin_dir) {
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
        println!(
            "Removed PATH bin shims from {}: {}",
            shim_dir.display(),
            fmt_names(&removed)
        );
    }
    Ok(removed)
}
