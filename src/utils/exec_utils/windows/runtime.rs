use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use tempfile::Builder as TempFileBuilder;

use crate::utils::exec_utils::decode::get_windows_system32_binary;
use crate::utils::exec_utils::spawn::{
    ShellMode, aborted_result, exec_binary_async, get_env_path_key_and_value,
    resolve_windows_comspec, spawn_and_collect,
};
use crate::utils::exec_utils::{ExecOptions, ExecResult};

use super::cmd_batch::build_windows_cmd_batch_script;
#[cfg(windows)]
use super::ps_format::{
    build_powershell_utf8_command, encode_powershell_command, format_powershell_command,
    wrap_multiline_powershell_fail_fast,
};
use super::ps_parse::has_ascii_ext;
#[cfg(windows)]
use super::ps_parse::merge_windows_powershell_flags;
#[cfg(windows)]
use super::{
    MAX_PS_ENCODED_COMMAND_CHARS, PS_UTF8_PREFIX, WindowsShellRoute,
    plan_windows_shell_route_with_options,
};
use super::{WindowsCommandResolutionOptions, WindowsPowerShellBin};

#[derive(Debug, Default)]
struct WindowsShellCache {
    path_key: String,
    preferred_probed: bool,
    preferred: Option<WindowsPowerShellBin>,
    preferred_exec_path: Option<String>,
    legacy_probed: bool,
    legacy_exec_path: Option<String>,
}

static WINDOWS_SHELL_CACHE: LazyLock<Mutex<WindowsShellCache>> =
    LazyLock::new(|| Mutex::new(WindowsShellCache::default()));

struct ProbeShellOutcome {
    path: Option<String>,
    timed_out: bool,
    cancelled: bool,
}

fn is_cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}

fn cache_path_key_for_env(env: Option<&HashMap<String, String>>) -> String {
    match env {
        Some(map) => get_env_path_key_and_value(map, true).1,
        None => std::env::var("PATH").unwrap_or_default(),
    }
}

async fn probe_shell_exec_path(
    bin: WindowsPowerShellBin,
    env: Option<&HashMap<String, String>>,
    cancel: Option<&Arc<AtomicBool>>,
) -> ProbeShellOutcome {
    if is_cancelled(cancel) {
        return ProbeShellOutcome {
            path: None,
            timed_out: false,
            cancelled: true,
        };
    }
    let (where_bin, cwd) = get_windows_system32_binary("where.exe");
    let exe_query = if bin.as_str().to_ascii_lowercase().ends_with(".exe") {
        bin.as_str().to_owned()
    } else {
        format!("{}.exe", bin.as_str())
    };
    let opts = ExecOptions {
        cwd: Some(cwd.clone()),
        timeout_ms: Some(2000),
        max_output_bytes: Some(4096),
        env: env.cloned(),
        cancel: cancel.cloned(),
    };
    let where_res = exec_binary_async(
        &where_bin.to_string_lossy(),
        std::slice::from_ref(&exe_query),
        &opts,
    )
    .await;
    if is_cancelled(cancel) {
        return ProbeShellOutcome {
            path: None,
            timed_out: false,
            cancelled: true,
        };
    }
    if where_res.error.is_none() && !where_res.timed_out {
        if where_res.exit_code != Some(0) {
            return ProbeShellOutcome {
                path: None,
                timed_out: false,
                cancelled: false,
            };
        }
        let found = where_res
            .stdout
            .lines()
            .map(str::trim)
            .find(|l| has_ascii_ext(l, &[".exe"]))
            .map(ToOwned::to_owned);
        return ProbeShellOutcome {
            path: found,
            timed_out: false,
            cancelled: false,
        };
    }
    if is_cancelled(cancel) {
        return ProbeShellOutcome {
            path: None,
            timed_out: false,
            cancelled: true,
        };
    }
    let probe_opts = ExecOptions {
        timeout_ms: Some(3000),
        ..opts
    };
    let args = vec![
        "-NoLogo".to_owned(),
        "-NoProfile".to_owned(),
        "-NonInteractive".to_owned(),
        "-Command".to_owned(),
        "exit 0".to_owned(),
    ];
    let res = exec_binary_async(&exe_query, &args, &probe_opts).await;
    if is_cancelled(cancel) {
        return ProbeShellOutcome {
            path: None,
            timed_out: false,
            cancelled: true,
        };
    }
    if res.error.is_none() && !res.timed_out && res.exit_code == Some(0) {
        ProbeShellOutcome {
            path: Some(exe_query),
            timed_out: false,
            cancelled: false,
        }
    } else {
        ProbeShellOutcome {
            path: None,
            timed_out: where_res.timed_out || res.timed_out,
            cancelled: false,
        }
    }
}

async fn resolve_windows_powershell_with_env(
    env: Option<&HashMap<String, String>>,
    cancel: Option<&Arc<AtomicBool>>,
) -> (Option<WindowsPowerShellBin>, Option<String>, bool) {
    let path_key = cache_path_key_for_env(env);
    if let Ok(guard) = WINDOWS_SHELL_CACHE.lock()
        && guard.path_key == path_key
        && guard.preferred_probed
    {
        return (guard.preferred, guard.preferred_exec_path.clone(), false);
    }
    let pwsh = probe_shell_exec_path(WindowsPowerShellBin::Pwsh, env, cancel).await;
    if pwsh.cancelled || is_cancelled(cancel) {
        return (None, None, true);
    }
    if let Some(path) = pwsh.path {
        if let Ok(mut guard) = WINDOWS_SHELL_CACHE.lock() {
            if guard.path_key != path_key {
                *guard = WindowsShellCache {
                    path_key,
                    ..WindowsShellCache::default()
                };
            }
            guard.preferred_probed = true;
            guard.preferred = Some(WindowsPowerShellBin::Pwsh);
            guard.preferred_exec_path = Some(path.clone());
        }
        return (Some(WindowsPowerShellBin::Pwsh), Some(path), false);
    }
    let legacy = probe_shell_exec_path(WindowsPowerShellBin::PowerShellExe, env, cancel).await;
    if legacy.cancelled || is_cancelled(cancel) {
        return (None, None, true);
    }
    let preferred = legacy
        .path
        .as_ref()
        .map(|_| WindowsPowerShellBin::PowerShellExe);
    if let Ok(mut guard) = WINDOWS_SHELL_CACHE.lock() {
        if guard.path_key != path_key {
            *guard = WindowsShellCache {
                path_key,
                ..WindowsShellCache::default()
            };
        }
        if !legacy.timed_out {
            guard.legacy_probed = true;
            guard.legacy_exec_path.clone_from(&legacy.path);
        }
        if !pwsh.timed_out && !legacy.timed_out {
            guard.preferred_probed = true;
            guard.preferred = preferred;
            guard.preferred_exec_path.clone_from(&legacy.path);
        }
    }
    (preferred, legacy.path, false)
}

async fn resolve_explicit_windows_powershell_exec_path_with_env(
    requested: WindowsPowerShellBin,
    env: Option<&HashMap<String, String>>,
    cancel: Option<&Arc<AtomicBool>>,
) -> (Option<String>, bool) {
    let path_key = cache_path_key_for_env(env);
    let (preferred, pref_path, cancelled) = resolve_windows_powershell_with_env(env, cancel).await;
    if cancelled {
        return (None, true);
    }
    if requested == WindowsPowerShellBin::Pwsh {
        return (
            if preferred == Some(WindowsPowerShellBin::Pwsh) {
                Some(pref_path.unwrap_or_else(|| "pwsh".to_owned()))
            } else {
                None
            },
            false,
        );
    }
    if preferred == Some(WindowsPowerShellBin::PowerShellExe) && pref_path.is_some() {
        return (pref_path, false);
    }
    if let Ok(guard) = WINDOWS_SHELL_CACHE.lock()
        && guard.path_key == path_key
        && guard.legacy_probed
    {
        return (guard.legacy_exec_path.clone(), false);
    }
    if is_cancelled(cancel) {
        return (None, true);
    }
    let resolved = probe_shell_exec_path(WindowsPowerShellBin::PowerShellExe, env, cancel).await;
    if resolved.cancelled || is_cancelled(cancel) {
        return (None, true);
    }
    if !resolved.timed_out
        && let Ok(mut guard) = WINDOWS_SHELL_CACHE.lock()
    {
        if guard.path_key != path_key {
            *guard = WindowsShellCache {
                path_key,
                ..WindowsShellCache::default()
            };
        }
        guard.legacy_probed = true;
        guard.legacy_exec_path.clone_from(&resolved.path);
    }
    (resolved.path, false)
}

/// Resolves and caches the preferred Windows PowerShell executable (`pwsh` then `powershell.exe`).
pub async fn resolve_windows_powershell() -> (Option<WindowsPowerShellBin>, Option<String>) {
    let (bin, path, _) = resolve_windows_powershell_with_env(None, None).await;
    (bin, path)
}

/// Resolves and caches the executable path for an explicit PowerShell binary request.
pub async fn resolve_explicit_windows_powershell_exec_path(
    requested: WindowsPowerShellBin,
) -> Option<String> {
    resolve_explicit_windows_powershell_exec_path_with_env(requested, None, None)
        .await
        .0
}

/// Runs a PowerShell script directly (`-Command`, `-EncodedCommand`, or temp UTF-8 BOM `.ps1`).
#[cfg(windows)]
pub(crate) async fn run_powershell_script(
    ps_executable: &str,
    extra_flags: &[String],
    full_script: &str,
    use_encoded: bool,
    opts: &ExecOptions,
) -> ExecResult {
    if opts
        .cancel
        .as_ref()
        .is_some_and(|c| c.load(Ordering::Relaxed))
    {
        return aborted_result();
    }
    let mut base_flags = merge_windows_powershell_flags(extra_flags);
    if !use_encoded {
        base_flags.push("-Command".to_owned());
        base_flags.push(full_script.to_owned());
        return spawn_and_collect(ps_executable, &base_flags, ShellMode::None, opts).await;
    }
    let encoded = encode_powershell_command(full_script);
    if encoded.len() <= MAX_PS_ENCODED_COMMAND_CHARS {
        base_flags.push("-EncodedCommand".to_owned());
        base_flags.push(encoded);
        return spawn_and_collect(ps_executable, &base_flags, ShellMode::None, opts).await;
    }

    let start = Instant::now();
    let temp_res = TempFileBuilder::new()
        .prefix("agy-fast-ps-")
        .suffix(".ps1")
        .tempfile()
        .and_then(|mut f| {
            let content = format!("\u{feff}{full_script}\r\n");
            f.write_all(content.as_bytes())?;
            Ok(f.into_temp_path())
        });
    let temp_path = match temp_res {
        Ok(tp) => tp,
        Err(err) => {
            let msg = format!("Failed to write temporary PowerShell script: {err}");
            return ExecResult {
                exit_code: Some(1),
                duration_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                stderr: msg.clone(),
                error: Some(msg),
                ..ExecResult::default()
            };
        }
    };
    if !base_flags.iter().any(|f| is_execution_policy_flag(f)) {
        base_flags.push("-ExecutionPolicy".to_owned());
        base_flags.push("Bypass".to_owned());
    }
    base_flags.push("-File".to_owned());
    base_flags.push(temp_path.to_string_lossy().into_owned());
    spawn_and_collect(ps_executable, &base_flags, ShellMode::None, opts).await
}

/// Runs a non-PowerShell multiline command via a fail-fast temporary `.cmd` batch file.
pub async fn run_windows_multiline_cmd_batch(command: &str, opts: &ExecOptions) -> ExecResult {
    if opts
        .cancel
        .as_ref()
        .is_some_and(|c| c.load(Ordering::Relaxed))
    {
        return aborted_result();
    }
    let start = Instant::now();
    let res_opts = WindowsCommandResolutionOptions {
        cwd: opts.cwd.clone(),
        env: opts.env.clone(),
        is_windows: Some(cfg!(windows)),
    };
    let script = build_windows_cmd_batch_script(command, Some(&res_opts));
    let temp_res = TempFileBuilder::new()
        .prefix("agy-fast-cmd-")
        .suffix(".cmd")
        .tempfile()
        .and_then(|mut f| {
            f.write_all(script.as_bytes())?;
            Ok(f.into_temp_path())
        });
    let temp_path = match temp_res {
        Ok(tp) => tp,
        Err(err) => {
            let msg = format!("Failed to write temporary Windows cmd script: {err}");
            return ExecResult {
                exit_code: Some(1),
                duration_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                stderr: msg.clone(),
                error: Some(msg),
                ..ExecResult::default()
            };
        }
    };
    let cmd_exe = resolve_windows_comspec(opts.env.as_ref());
    let args = vec![
        "/d".to_owned(),
        "/c".to_owned(),
        temp_path.to_string_lossy().into_owned(),
    ];
    spawn_and_collect(&cmd_exe, &args, ShellMode::None, opts).await
}

#[cfg(windows)]
pub(crate) async fn run_windows_shell_command(command: &str, opts: &ExecOptions) -> ExecResult {
    let res_opts = WindowsCommandResolutionOptions {
        cwd: opts.cwd.clone(),
        env: opts.env.clone(),
        is_windows: Some(true),
    };
    let route = plan_windows_shell_route_with_options(command, Some(&res_opts));
    match route {
        WindowsShellRoute::ExplicitPsSingle {
            requested_bin,
            script,
            effective_command,
        } => {
            let (exec_path, cancelled) = resolve_explicit_windows_powershell_exec_path_with_env(
                requested_bin,
                opts.env.as_ref(),
                opts.cancel.as_ref(),
            )
            .await;
            if cancelled {
                return aborted_result();
            }
            if let Some(exec_path) = exec_path {
                let utf8_cmd = build_powershell_utf8_command(&script);
                run_powershell_script(&exec_path, &[], &utf8_cmd, false, opts).await
            } else {
                spawn_and_collect(&effective_command, &[], ShellMode::WindowsCmd, opts).await
            }
        }
        WindowsShellRoute::ExplicitPsMultiline {
            requested_bin,
            bin,
            flags,
            script,
        } => {
            let (exec_path, cancelled) = resolve_explicit_windows_powershell_exec_path_with_env(
                requested_bin,
                opts.env.as_ref(),
                opts.cancel.as_ref(),
            )
            .await;
            if cancelled {
                return aborted_result();
            }
            let exec_path = exec_path.unwrap_or(bin);
            let body = build_powershell_utf8_command(&script);
            run_powershell_script(&exec_path, &flags, &body, true, opts).await
        }
        WindowsShellRoute::ExplicitPsMultilineError { error }
        | WindowsShellRoute::DirectMultilineError { error } => ExecResult {
            error: Some(error),
            ..ExecResult::default()
        },
        WindowsShellRoute::PowerShell {
            command: ps_cmd,
            is_multiline,
        } => {
            let (ps_bin, pref_path, cancelled) =
                resolve_windows_powershell_with_env(opts.env.as_ref(), opts.cancel.as_ref()).await;
            if cancelled
                || opts
                    .cancel
                    .as_ref()
                    .is_some_and(|c| c.load(Ordering::Relaxed))
            {
                return aborted_result();
            }
            if let Some(bin) = ps_bin {
                let exec_path = pref_path.unwrap_or_else(|| bin.as_str().to_owned());
                let utf8_cmd = build_powershell_utf8_command(&ps_cmd);
                run_powershell_script(&exec_path, &[], &utf8_cmd, is_multiline, opts).await
            } else if is_multiline {
                ExecResult {
                    error: Some("Multiline PowerShell command requires pwsh or powershell.exe on Windows, which was not found.".to_owned()),
                    ..ExecResult::default()
                }
            } else {
                spawn_and_collect(&ps_cmd, &[], ShellMode::WindowsCmd, opts).await
            }
        }
        WindowsShellRoute::DirectSingle { bin, args }
        | WindowsShellRoute::DirectMultiline { bin, args } => {
            spawn_and_collect(&bin, &args, ShellMode::None, opts).await
        }
        WindowsShellRoute::CmdMultilineBatch { command: cmd } => {
            run_windows_multiline_cmd_batch(&cmd, opts).await
        }
        WindowsShellRoute::CmdSingle { command: cmd } => {
            spawn_and_collect(&cmd, &[], ShellMode::WindowsCmd, opts).await
        }
    }
}
