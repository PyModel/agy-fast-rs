//! Cross-platform `PATH` bin-shim management (`--bin-shim` / `--bin-shim-dir`)
//! exposing `agy-fast-mcp` and `agy-fast` safely without clobbering unrelated binaries.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::{
    PLUGIN_NAME, canonicalize_entry_compare_path, config, lstat_safe, native_binary_path,
    to_compare_path, write_file_atomically,
};
use crate::utils::fs_utils::{read_regular_file_nofollow_bounded, resolve_path};

/// Marker comment embedded in managed Windows `.cmd` shims so we never overwrite
/// or delete an unrelated user script.
pub const WINDOWS_SHIM_MARKER: &str = "@rem agy-fast-managed-shim";

const MAX_SHIM_FILE_BYTES: u64 = 16 * 1024;

#[derive(Debug, Clone, Copy)]
struct ShimSpec {
    logical_name: &'static str,
    file_name: &'static str,
    invoke_as_installer: bool,
}

const SHIM_SPECS: &[ShimSpec] = if cfg!(windows) {
    &[
        ShimSpec {
            logical_name: "agy-fast-mcp",
            file_name: "agy-fast-mcp.cmd",
            invoke_as_installer: false,
        },
        ShimSpec {
            logical_name: PLUGIN_NAME,
            file_name: "agy-fast.cmd",
            invoke_as_installer: true,
        },
    ]
} else {
    &[
        ShimSpec {
            logical_name: "agy-fast-mcp",
            file_name: "agy-fast-mcp",
            invoke_as_installer: false,
        },
        ShimSpec {
            logical_name: PLUGIN_NAME,
            file_name: "agy-fast",
            invoke_as_installer: true,
        },
    ]
};

/// Resolve the target bin-shim directory from `--bin-shim-dir` or platform defaults.
#[must_use]
pub fn resolve_bin_shim_dir(explicit: &str) -> PathBuf {
    let trimmed = explicit.trim();
    if !trimmed.is_empty() {
        return resolve_path(trimmed, None);
    }
    if cfg!(windows)
        && let Ok(local_app_data) = std::env::var("LOCALAPPDATA")
    {
        let trimmed_la = local_app_data.trim();
        if !trimmed_la.is_empty() {
            return PathBuf::from(trimmed_la)
                .join("Programs")
                .join(PLUGIN_NAME)
                .join("bin");
        }
    }
    config::get_home_dir().join(".local").join("bin")
}

/// Returns `true` if `dir` appears on the current process `PATH`.
#[must_use]
pub fn is_dir_on_path(dir: &Path) -> bool {
    let target_cmp = canonicalize_entry_compare_path(dir);
    let Some(raw_path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&raw_path).any(|entry| {
        !entry.as_os_str().is_empty() && canonicalize_entry_compare_path(&entry) == target_cmp
    })
}

fn is_owned_target_path(candidate: &Path, target_bin: &Path, plugin_dir: &Path) -> bool {
    let cand_canon = canonicalize_entry_compare_path(candidate);
    let target_canon = canonicalize_entry_compare_path(target_bin);
    if cand_canon == target_canon || to_compare_path(candidate) == to_compare_path(target_bin) {
        return true;
    }
    let plugin_canon = canonicalize_entry_compare_path(plugin_dir);
    let plugin_lex = to_compare_path(plugin_dir);
    Path::new(&cand_canon).starts_with(Path::new(&plugin_canon))
        || Path::new(&to_compare_path(candidate)).starts_with(Path::new(&plugin_lex))
}

fn is_managed_unix_symlink(shim_path: &Path, target_bin: &Path, plugin_dir: &Path) -> bool {
    let Ok(link_target) = fs::read_link(shim_path) else {
        return false;
    };
    let resolved_link = if link_target.is_absolute() {
        link_target
    } else {
        shim_path
            .parent()
            .map_or_else(|| link_target.clone(), |p| p.join(&link_target))
    };
    is_owned_target_path(&resolved_link, target_bin, plugin_dir)
}

fn read_windows_shim_text(shim_path: &Path) -> Option<String> {
    let bytes = read_regular_file_nofollow_bounded(shim_path, MAX_SHIM_FILE_BYTES, false).ok()?;
    String::from_utf8(bytes).ok()
}

/// Extract the unescaped target binary path from a managed Windows `.cmd` shim.
#[must_use]
pub fn extract_windows_shim_target(txt: &str) -> Option<PathBuf> {
    if !txt.contains(WINDOWS_SHIM_MARKER) {
        return None;
    }
    for line in txt.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix('"')
            && let Some(end_quote) = rest.find('"')
            && rest[end_quote + 1..].trim() == "%*"
        {
            let raw_target = &rest[..end_quote];
            let unescaped = raw_target.replace("%%", "%");
            if !unescaped.is_empty() {
                return Some(PathBuf::from(unescaped));
            }
        }
    }
    None
}

/// Render a managed Windows `.cmd` launcher for `target_bin`, escaping literal `%` as `%%`.
pub fn render_windows_cmd_shim(
    target_bin: &Path,
    invoke_as_installer: bool,
) -> Result<String, String> {
    let target_str = target_bin.to_string_lossy().replace('/', "\\");
    if target_str.contains('"') || super::has_control_chars(&target_str) {
        return Err(format!(
            "Unsafe character in target binary path for Windows shim: {target_str}"
        ));
    }
    let escaped = target_str.replace('%', "%%");
    if invoke_as_installer {
        Ok(format!(
            "@echo off\r\n{WINDOWS_SHIM_MARKER}\r\nsetlocal\r\nset \"AGY_FAST_INVOKED_AS=agy-fast\"\r\n\"{escaped}\" %*\r\n"
        ))
    } else {
        Ok(format!(
            "@echo off\r\n{WINDOWS_SHIM_MARKER}\r\n\"{escaped}\" %*\r\n"
        ))
    }
}

fn validate_shim_destination(
    shim_path: &Path,
    target_bin: &Path,
    plugin_dir: &Path,
) -> Result<(), String> {
    let Some(st) = lstat_safe(shim_path) else {
        return Ok(());
    };
    if cfg!(windows) {
        if st.is_dir() || st.file_type().is_symlink() {
            return Err(format!(
                "Refusing to overwrite non-regular entry at {}",
                shim_path.display()
            ));
        }
        let owned = read_windows_shim_text(shim_path)
            .and_then(|txt| extract_windows_shim_target(&txt))
            .is_some_and(|t| is_owned_target_path(&t, target_bin, plugin_dir));
        if !owned {
            return Err(format!(
                "Refusing to overwrite unmanaged or foreign-installation file at {}.",
                shim_path.display()
            ));
        }
    } else {
        if !st.file_type().is_symlink() {
            return Err(format!(
                "Refusing to overwrite existing non-symlink file at {}.",
                shim_path.display()
            ));
        }
        if !is_managed_unix_symlink(shim_path, target_bin, plugin_dir) {
            return Err(format!(
                "Refusing to overwrite unrelated or foreign-installation symlink at {}.",
                shim_path.display()
            ));
        }
    }
    Ok(())
}

/// Create or update `agy-fast-mcp` and `agy-fast` shims in `shim_dir` pointing to `plugin_dir`.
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

    // Preflight both destinations and render all payloads before modifying PATH.
    let mut planned: Vec<(&ShimSpec, PathBuf, Option<String>)> =
        Vec::with_capacity(SHIM_SPECS.len());
    for spec in SHIM_SPECS {
        let shim_path = shim_dir.join(spec.file_name);
        validate_shim_destination(&shim_path, &target_bin, plugin_dir)?;
        let body = if cfg!(windows) {
            Some(render_windows_cmd_shim(
                &target_bin,
                spec.invoke_as_installer,
            )?)
        } else {
            None
        };
        planned.push((spec, shim_path, body));
    }

    let mut installed = Vec::with_capacity(planned.len());
    for (spec, shim_path, body) in planned {
        // Re-check destination ownership at write time.
        validate_shim_destination(&shim_path, &target_bin, plugin_dir)?;
        if cfg!(windows) {
            let body_str = body.ok_or_else(|| {
                format!("Missing rendered Windows shim body for {}", spec.file_name)
            })?;
            write_file_atomically(&shim_path, &body_str, None)?;
        } else {
            #[cfg(unix)]
            {
                let tmp_link = shim_dir.join(format!(
                    ".{}.agy-shim-{}",
                    spec.file_name,
                    crate::utils::fs_utils::random_hex_bytes(8)
                ));
                let _ = fs::remove_file(&tmp_link);
                std::os::unix::fs::symlink(&target_bin, &tmp_link).map_err(|e| {
                    format!(
                        "Failed to create symlink {} -> {}: {e}",
                        tmp_link.display(),
                        target_bin.display()
                    )
                })?;
                if let Err(e) = fs::rename(&tmp_link, &shim_path) {
                    let _ = fs::remove_file(&tmp_link);
                    return Err(format!(
                        "Failed to place bin shim {}: {e}",
                        shim_path.display()
                    ));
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

/// Inspect `agy-fast-mcp` and `agy-fast` shims for `doctor` / `status` reporting.
#[must_use]
pub fn inspect_bin_shims(plugin_dir: &Path, explicit_dir: &str) -> Vec<Value> {
    let shim_dir = resolve_bin_shim_dir(explicit_dir);
    let on_path = is_dir_on_path(&shim_dir);
    let expected_bin = native_binary_path(plugin_dir);
    let expected_cmp = canonicalize_entry_compare_path(&expected_bin);

    let mut out = Vec::with_capacity(SHIM_SPECS.len());
    for spec in SHIM_SPECS {
        let shim_path = shim_dir.join(spec.file_name);
        let (status, target) = match lstat_safe(&shim_path) {
            None => ("missing", None),
            Some(st) if cfg!(windows) => {
                if !st.is_file() || st.file_type().is_symlink() {
                    ("unmanaged", None)
                } else if let Some(parsed_target) =
                    read_windows_shim_text(&shim_path).and_then(|t| extract_windows_shim_target(&t))
                {
                    let target_str = parsed_target.to_string_lossy().into_owned();
                    let exact_match = canonicalize_entry_compare_path(&parsed_target)
                        == expected_cmp
                        || to_compare_path(&parsed_target) == to_compare_path(&expected_bin);
                    if exact_match && expected_bin.is_file() {
                        ("ok", Some(target_str))
                    } else if is_owned_target_path(&parsed_target, &expected_bin, plugin_dir) {
                        ("stale", Some(target_str))
                    } else {
                        ("unmanaged", Some(target_str))
                    }
                } else {
                    ("unmanaged", None)
                }
            }
            Some(st) => {
                if !st.file_type().is_symlink() {
                    ("unmanaged", None)
                } else if let Ok(raw_target) = fs::read_link(&shim_path) {
                    let resolved = if raw_target.is_absolute() {
                        raw_target
                    } else {
                        shim_dir.join(&raw_target)
                    };
                    let target_str = resolved.to_string_lossy().into_owned();
                    let matches = canonicalize_entry_compare_path(&resolved) == expected_cmp
                        || to_compare_path(&resolved) == to_compare_path(&expected_bin);
                    if matches && expected_bin.is_file() {
                        ("ok", Some(target_str))
                    } else if is_owned_target_path(&resolved, &expected_bin, plugin_dir) {
                        ("stale", Some(target_str))
                    } else {
                        ("unmanaged", Some(target_str))
                    }
                } else {
                    ("unmanaged", None)
                }
            }
        };

        let mut item = Map::new();
        item.insert(
            String::from("name"),
            Value::String(spec.logical_name.to_string()),
        );
        item.insert(
            String::from("path"),
            Value::String(shim_path.to_string_lossy().into_owned()),
        );
        item.insert(
            String::from("shimDir"),
            Value::String(shim_dir.to_string_lossy().into_owned()),
        );
        item.insert(String::from("status"), Value::String(status.to_string()));
        item.insert(
            String::from("target"),
            target.map_or(Value::Null, Value::String),
        );
        item.insert(String::from("onPath"), Value::Bool(on_path));
        out.push(Value::Object(item));
    }
    out
}

fn is_shim_owned_by_install(
    shim_path: &Path,
    shim_dir: &Path,
    expected_bin: &Path,
    plugin_dir: &Path,
) -> bool {
    let Some(st) = lstat_safe(shim_path) else {
        return false;
    };
    if cfg!(windows) {
        st.is_file()
            && !st.file_type().is_symlink()
            && read_windows_shim_text(shim_path)
                .and_then(|txt| extract_windows_shim_target(&txt))
                .is_some_and(|target| is_owned_target_path(&target, expected_bin, plugin_dir))
    } else {
        st.file_type().is_symlink()
            && fs::read_link(shim_path).is_ok_and(|raw_target| {
                let resolved = if raw_target.is_absolute() {
                    raw_target
                } else {
                    shim_dir.join(&raw_target)
                };
                is_owned_target_path(&resolved, expected_bin, plugin_dir)
            })
    }
}

/// Returns `true` if `shim_dir` contains at least one managed shim owned by `plugin_dir`.
#[must_use]
pub fn has_owned_bin_shims(plugin_dir: &Path, explicit_dir: &str) -> bool {
    let shim_dir = resolve_bin_shim_dir(explicit_dir);
    let expected_bin = native_binary_path(plugin_dir);
    SHIM_SPECS.iter().any(|spec| {
        is_shim_owned_by_install(
            &shim_dir.join(spec.file_name),
            &shim_dir,
            &expected_bin,
            plugin_dir,
        )
    })
}

/// Remove only shims in `shim_dir` confirmed to belong to `plugin_dir`.
pub fn remove_bin_shims(
    plugin_dir: &Path,
    explicit_dir: &str,
    quiet: bool,
) -> Result<Vec<PathBuf>, String> {
    let shim_dir = resolve_bin_shim_dir(explicit_dir);
    let expected_bin = native_binary_path(plugin_dir);
    let mut removed = Vec::new();

    for spec in SHIM_SPECS {
        let shim_path = shim_dir.join(spec.file_name);
        if !is_shim_owned_by_install(&shim_path, &shim_dir, &expected_bin, plugin_dir) {
            continue;
        }
        fs::remove_file(&shim_path)
            .map_err(|e| format!("Failed to remove bin shim {}: {e}", shim_path.display()))?;
        removed.push(shim_path);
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
