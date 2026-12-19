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

/// Marker comment embedded in managed Windows PowerShell `.ps1` companion shims.
pub const WINDOWS_PS1_SHIM_MARKER: &str = "# agy-fast-managed-shim";
const WINDOWS_PS1_TARGET_PREFIX: &str = "# agy-fast-target:";

const MAX_SHIM_FILE_BYTES: u64 = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShimKind {
    UnixSymlink,
    WindowsCmd,
    WindowsPs1,
}

#[derive(Debug, Clone, Copy)]
struct ShimSpec {
    logical_name: &'static str,
    file_name: &'static str,
    invoke_as_installer: bool,
    kind: ShimKind,
}

/// Result of probing whether Windows PowerShell `ExecutionPolicy` permits `.ps1` shims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ps1PolicyProbe {
    pub allowed: bool,
    pub policy: String,
    pub source: &'static str,
}

impl Ps1PolicyProbe {
    fn is_conclusive(&self) -> bool {
        matches!(self.source, "env" | "platform")
            || (self.source == "probe"
                && !self.policy.is_empty()
                && !self.policy.eq_ignore_ascii_case("unknown"))
    }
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

const WINDOWS_PS1_SHIM_SPECS: &[ShimSpec] = &[
    ShimSpec {
        logical_name: "agy-fast-mcp",
        file_name: "agy-fast-mcp.ps1",
        invoke_as_installer: false,
        kind: ShimKind::WindowsPs1,
    },
    ShimSpec {
        logical_name: PLUGIN_NAME,
        file_name: "agy-fast.ps1",
        invoke_as_installer: true,
        kind: ShimKind::WindowsPs1,
    },
];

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

/// Encode `raw` as an ASCII-safe PowerShell string expression so Windows PowerShell 5.1
/// OEM codepages never mangle non-ASCII paths (e.g. CJK usernames).
#[must_use]
pub fn to_windows_ps1_string_expr(raw: &str) -> String {
    if raw.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return format!("'{}'", raw.replace('\'', "''"));
    }
    let mut parts: Vec<String> = Vec::new();
    let mut ascii_buf = String::new();
    for unit in raw.encode_utf16() {
        if (0x20..=0x7e).contains(&unit) {
            if let Some(ch) = char::from_u32(u32::from(unit)) {
                ascii_buf.push(ch);
            }
        } else {
            if !ascii_buf.is_empty() {
                parts.push(format!("'{}'", ascii_buf.replace('\'', "''")));
                ascii_buf.clear();
            }
            parts.push(format!("[char]0x{unit:04x}"));
        }
    }
    if !ascii_buf.is_empty() {
        parts.push(format!("'{}'", ascii_buf.replace('\'', "''")));
    }
    if parts.is_empty() {
        return String::from("''");
    }
    if !parts[0].starts_with('\'') {
        parts.insert(0, String::from("''"));
    }
    format!("({})", parts.join(" + "))
}

/// Render a managed Windows PowerShell `.ps1` companion launcher for `target_bin`.
///
/// PowerShell executes `.ps1` directly without `cmd.exe`, preserving regex metacharacters
/// (`|`, `&`, `^`, `%`) passed to `--cli`.
pub fn render_windows_ps1_shim(
    target_bin: &Path,
    invoke_as_installer: bool,
) -> Result<String, String> {
    let target_str = target_bin.to_string_lossy().replace('/', "\\");
    if target_str.contains('\r') || target_str.contains('\n') || target_str.contains('\0') {
        return Err(format!(
            "Unsafe character in target binary path for Windows PowerShell shim: {target_str}"
        ));
    }
    let target_json = serde_json::to_string(&target_str)
        .map_err(|e| format!("Failed to encode PowerShell shim target: {e}"))?;
    let ps_expr = to_windows_ps1_string_expr(&target_str);
    let restore_env = |out: &mut Vec<String>, indent: &str| {
        if invoke_as_installer {
            out.push(format!("{indent}if ($null -eq $__agyPrevInvokedAs) {{"));
            out.push(format!(
                "{indent}  Remove-Item Env:AGY_FAST_INVOKED_AS -ErrorAction SilentlyContinue"
            ));
            out.push(format!("{indent}}} else {{"));
            out.push(format!(
                "{indent}  $env:AGY_FAST_INVOKED_AS = $__agyPrevInvokedAs"
            ));
            out.push(format!("{indent}}}"));
        }
    };
    let mut lines = vec![
        WINDOWS_PS1_SHIM_MARKER.to_string(),
        format!("{WINDOWS_PS1_TARGET_PREFIX} {target_json}"),
        "begin {".to_string(),
        format!("  $target = {ps_expr}"),
        "  $__agyArgs = $args".to_string(),
        "  $__agyPipe = $null".to_string(),
        "  $__agyFailed = $false".to_string(),
    ];
    if invoke_as_installer {
        lines.push("  $__agyPrevInvokedAs = $env:AGY_FAST_INVOKED_AS".to_string());
        lines.push("  $env:AGY_FAST_INVOKED_AS = 'agy-fast'".to_string());
    }
    lines.push("  if (-not (Test-Path -LiteralPath $target -PathType Leaf)) {".to_string());
    lines.push(
        "    [Console]::Error.WriteLine(\"agy-fast shim target not found: $target\")".to_string(),
    );
    lines.push("    $__agyFailed = $true".to_string());
    restore_env(&mut lines, "    ");
    lines.push("    exit 127".to_string());
    lines.push("  }".to_string());
    lines.push("  if ($MyInvocation.ExpectingInput) {".to_string());
    lines.push("    $OutputEncoding = [System.Text.UTF8Encoding]::new($false)".to_string());
    lines.push("    $global:LASTEXITCODE = $null".to_string());
    lines.push("    try {".to_string());
    lines.push(
        "      $__agyPipe = { & $target @__agyArgs }.GetSteppablePipeline($MyInvocation.CommandOrigin)"
            .to_string(),
    );
    lines.push("      $__agyPipe.Begin($true)".to_string());
    lines.push("    } catch {".to_string());
    lines.push("      [Console]::Error.WriteLine($_.Exception.Message)".to_string());
    lines.push("      $__agyFailed = $true".to_string());
    restore_env(&mut lines, "      ");
    lines.push("      exit 1".to_string());
    lines.push("    }".to_string());
    lines.push("  }".to_string());
    lines.push("}".to_string());
    lines.push("process {".to_string());
    lines.push("  if ($null -ne $__agyPipe) {".to_string());
    lines.push("    try {".to_string());
    lines.push("      $__agyPipe.Process($_)".to_string());
    lines.push("    } catch {".to_string());
    lines.push("      [Console]::Error.WriteLine($_.Exception.Message)".to_string());
    lines.push("      $__agyFailed = $true".to_string());
    restore_env(&mut lines, "      ");
    lines.push("      exit 1".to_string());
    lines.push("    }".to_string());
    lines.push("  }".to_string());
    lines.push("}".to_string());
    lines.push("end {".to_string());
    lines.push("  try {".to_string());
    lines.push("    if ($null -ne $__agyPipe) {".to_string());
    lines.push("      $__agyPipe.End()".to_string());
    lines.push("    } else {".to_string());
    lines.push("      $global:LASTEXITCODE = $null".to_string());
    lines.push("      & $target @__agyArgs".to_string());
    lines.push("    }".to_string());
    lines.push("  } catch {".to_string());
    lines.push("    [Console]::Error.WriteLine($_.Exception.Message)".to_string());
    lines.push("    $__agyFailed = $true".to_string());
    lines.push("  } finally {".to_string());
    restore_env(&mut lines, "    ");
    lines.push("  }".to_string());
    lines.push("  if ($__agyFailed) { exit 1 }".to_string());
    lines.push("  if ($null -eq $LASTEXITCODE) {".to_string());
    lines.push("    if (-not $?) { exit 1 }".to_string());
    lines.push("    exit 0".to_string());
    lines.push("  }".to_string());
    lines.push("  exit $LASTEXITCODE".to_string());
    lines.push("}".to_string());
    lines.push(String::new());
    Ok(lines.join("\r\n"))
}

/// Extract the target binary path from a managed Windows PowerShell `.ps1` shim.
#[must_use]
pub fn extract_windows_ps1_shim_target(txt: &str) -> Option<PathBuf> {
    let mut has_marker = false;
    let mut target: Option<PathBuf> = None;
    for raw_line in txt.lines() {
        let line = raw_line.trim();
        if line == WINDOWS_PS1_SHIM_MARKER {
            has_marker = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix(WINDOWS_PS1_TARGET_PREFIX) {
            let trimmed = rest.trim();
            if let Ok(parsed) = serde_json::from_str::<String>(trimmed)
                && !parsed.is_empty()
            {
                target = Some(PathBuf::from(parsed));
            }
        }
    }
    if has_marker { target } else { None }
}

/// Returns `true` when a PowerShell `ExecutionPolicy` permits running unsigned local `.ps1` shims.
#[must_use]
pub fn is_powershell_execution_policy_permissive(policy: &str) -> bool {
    matches!(
        policy.trim().to_ascii_lowercase().as_str(),
        "remotesigned" | "unrestricted" | "bypass"
    )
}

/// Probe whether Windows PowerShell `ExecutionPolicy` allows companion `.ps1` bin shims.
#[must_use]
pub fn probe_windows_powershell_execution_policy(env_override: Option<&str>) -> Ps1PolicyProbe {
    let raw_override = env_override
        .map(str::to_owned)
        .or_else(|| std::env::var("AGY_FAST_BIN_SHIM_PS1").ok())
        .unwrap_or_default();
    match raw_override.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" => {
            return Ps1PolicyProbe {
                allowed: true,
                policy: String::from("env-override"),
                source: "env",
            };
        }
        "0" | "false" | "off" => {
            return Ps1PolicyProbe {
                allowed: false,
                policy: String::from("env-disabled"),
                source: "env",
            };
        }
        _ => {}
    }
    #[cfg(not(windows))]
    {
        Ps1PolicyProbe {
            allowed: false,
            policy: String::from("non-windows"),
            source: "platform",
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        use super::agy_cli::{
            ChildWaitOutcome, recv_pipe_bounded, spawn_pipe_reader, wait_child_with_timeout,
        };

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const PS_POLICY_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
        const PS_PIPE_RECV_TIMEOUT: Duration = Duration::from_millis(250);

        let root = std::env::var("SystemRoot")
            .or_else(|_| std::env::var("WINDIR"))
            .unwrap_or_else(|_| String::from("C:\\Windows"));
        let candidate = PathBuf::from(root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        let ps_exe = if candidate.is_file() {
            candidate
        } else {
            PathBuf::from("powershell.exe")
        };
        let Ok(mut child) = Command::new(ps_exe)
            .args(["-NoProfile", "-Command", "Get-ExecutionPolicy"])
            .env_remove("PSExecutionPolicyPreference")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return Ps1PolicyProbe {
                allowed: false,
                policy: String::from("unknown"),
                source: "probe-error",
            };
        };
        let stdout_rx = child.stdout.take().map(spawn_pipe_reader);
        match wait_child_with_timeout(&mut child, PS_POLICY_PROBE_TIMEOUT) {
            ChildWaitOutcome::Exited(status) if status.success() => {
                let Ok(stdout_bytes) = recv_pipe_bounded(
                    stdout_rx,
                    Instant::now() + PS_PIPE_RECV_TIMEOUT,
                    "powershell stdout",
                ) else {
                    return Ps1PolicyProbe {
                        allowed: false,
                        policy: String::from("unknown"),
                        source: "probe-error",
                    };
                };
                let stdout = String::from_utf8_lossy(&stdout_bytes);
                let policy = stdout
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("")
                    .to_string();
                if policy.is_empty() {
                    return Ps1PolicyProbe {
                        allowed: false,
                        policy: String::from("unknown"),
                        source: "probe-error",
                    };
                }
                Ps1PolicyProbe {
                    allowed: is_powershell_execution_policy_permissive(&policy),
                    policy,
                    source: "probe",
                }
            }
            ChildWaitOutcome::TimedOut => Ps1PolicyProbe {
                allowed: false,
                policy: String::from("timeout"),
                source: "probe-timeout",
            },
            ChildWaitOutcome::Exited(_) | ChildWaitOutcome::Error(_) => Ps1PolicyProbe {
                allowed: false,
                policy: String::from("unknown"),
                source: "probe-error",
            },
        }
    }
}

fn extract_managed_windows_target(shim_path: &Path, kind: ShimKind) -> Option<PathBuf> {
    let txt = read_windows_shim_text(shim_path)?;
    match kind {
        ShimKind::WindowsCmd => extract_windows_shim_target(&txt),
        ShimKind::WindowsPs1 => extract_windows_ps1_shim_target(&txt),
        ShimKind::UnixSymlink => None,
    }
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
    match kind {
        ShimKind::WindowsCmd | ShimKind::WindowsPs1 => {
            if st.is_dir() || st.file_type().is_symlink() {
                return Err(format!(
                    "Refusing to overwrite non-regular entry at {}",
                    shim_path.display()
                ));
            }
            let owned = extract_managed_windows_target(shim_path, kind)
                .is_some_and(|t| is_owned_target_path(&t, target_bin, plugin_dir));
            if !owned {
                return Err(format!(
                    "Refusing to overwrite unmanaged or foreign-installation file at {}.",
                    shim_path.display()
                ));
            }
        }
        ShimKind::UnixSymlink => {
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

    let ps1_policy = if cfg!(windows) {
        probe_windows_powershell_execution_policy(None)
    } else {
        Ps1PolicyProbe {
            allowed: false,
            policy: String::from("non-windows"),
            source: "platform",
        }
    };

    let mut active_specs: Vec<&ShimSpec> = SHIM_SPECS.iter().collect();
    if cfg!(windows) && ps1_policy.allowed {
        active_specs.extend(WINDOWS_PS1_SHIM_SPECS.iter());
    }

    // Preflight all destinations and render all payloads before modifying PATH.
    let mut planned: Vec<(&ShimSpec, PathBuf, Option<String>)> =
        Vec::with_capacity(active_specs.len());
    for spec in active_specs {
        let shim_path = shim_dir.join(spec.file_name);
        validate_shim_destination(&shim_path, spec.kind, &target_bin, plugin_dir)?;
        let body = match spec.kind {
            ShimKind::WindowsCmd => Some(render_windows_cmd_shim(
                &target_bin,
                spec.invoke_as_installer,
            )?),
            ShimKind::WindowsPs1 => Some(render_windows_ps1_shim(
                &target_bin,
                spec.invoke_as_installer,
            )?),
            ShimKind::UnixSymlink => None,
        };
        planned.push((spec, shim_path, body));
    }

    let mut installed = Vec::with_capacity(planned.len());
    for (spec, shim_path, body) in planned {
        // Re-check destination ownership at write time.
        validate_shim_destination(&shim_path, spec.kind, &target_bin, plugin_dir)?;
        match spec.kind {
            ShimKind::WindowsCmd | ShimKind::WindowsPs1 => {
                let body_str = body.ok_or_else(|| {
                    format!("Missing rendered Windows shim body for {}", spec.file_name)
                })?;
                write_file_atomically(&shim_path, &body_str, None)?;
            }
            ShimKind::UnixSymlink => {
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
        }
        installed.push(shim_path);
    }

    if cfg!(windows) && !ps1_policy.allowed && ps1_policy.is_conclusive() {
        for spec in WINDOWS_PS1_SHIM_SPECS {
            let ps1_path = shim_dir.join(spec.file_name);
            if is_shim_owned_by_install(&ps1_path, shim_dir, spec.kind, &target_bin, plugin_dir)
                && let Err(err) = fs::remove_file(&ps1_path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return Err(format!(
                    "Failed to remove disabled PowerShell shim {}: {err}",
                    ps1_path.display()
                ));
            }
        }
        if !quiet && ps1_policy.source != "env" {
            println!(
                "Note: skipped PowerShell .ps1 shim(s) because ExecutionPolicy is {} (run 'Set-ExecutionPolicy RemoteSigned -Scope CurrentUser' to enable).",
                ps1_policy.policy
            );
        }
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

    let mut specs_to_inspect: Vec<&ShimSpec> = SHIM_SPECS.iter().collect();
    if cfg!(windows) {
        let ps1_allowed = probe_windows_powershell_execution_policy(None).allowed;
        for spec in WINDOWS_PS1_SHIM_SPECS {
            if ps1_allowed || lstat_safe(&shim_dir.join(spec.file_name)).is_some() {
                specs_to_inspect.push(spec);
            }
        }
    }

    let mut out = Vec::with_capacity(specs_to_inspect.len());
    for spec in specs_to_inspect {
        let shim_path = shim_dir.join(spec.file_name);
        let (status, target) = match lstat_safe(&shim_path) {
            None => ("missing", None),
            Some(st) if matches!(spec.kind, ShimKind::WindowsCmd | ShimKind::WindowsPs1) => {
                if !st.is_file() || st.file_type().is_symlink() {
                    ("unmanaged", None)
                } else if let Some(parsed_target) =
                    extract_managed_windows_target(&shim_path, spec.kind)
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
    kind: ShimKind,
    expected_bin: &Path,
    plugin_dir: &Path,
) -> bool {
    let Some(st) = lstat_safe(shim_path) else {
        return false;
    };
    match kind {
        ShimKind::WindowsCmd | ShimKind::WindowsPs1 => {
            st.is_file()
                && !st.file_type().is_symlink()
                && extract_managed_windows_target(shim_path, kind)
                    .is_some_and(|target| is_owned_target_path(&target, expected_bin, plugin_dir))
        }
        ShimKind::UnixSymlink => {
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
}

fn all_removable_specs() -> Vec<&'static ShimSpec> {
    let mut specs: Vec<&ShimSpec> = SHIM_SPECS.iter().collect();
    if cfg!(windows) {
        specs.extend(WINDOWS_PS1_SHIM_SPECS.iter());
    }
    specs
}

/// Returns `true` if `shim_dir` contains at least one managed shim owned by `plugin_dir`.
#[must_use]
pub fn has_owned_bin_shims(plugin_dir: &Path, explicit_dir: &str) -> bool {
    let shim_dir = resolve_bin_shim_dir(explicit_dir);
    let expected_bin = native_binary_path(plugin_dir);
    all_removable_specs().into_iter().any(|spec| {
        is_shim_owned_by_install(
            &shim_dir.join(spec.file_name),
            &shim_dir,
            spec.kind,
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

    for spec in all_removable_specs() {
        let shim_path = shim_dir.join(spec.file_name);
        if !is_shim_owned_by_install(&shim_path, &shim_dir, spec.kind, &expected_bin, plugin_dir) {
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
