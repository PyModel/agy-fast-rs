//! Antigravity CLI (`agy`) lifecycle integration, strict plugin validation, registry
//! status queries, surface detection, and isolated ACP / `GEMINI_HOME` profile discovery.

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use super::super::updater::compare_semver;
use super::{
    PLUGIN_NAME, canonicalize_entry_compare_path, canonicalize_existing_path, config,
    extract_semver_from_label, is_dir_safe, is_executable_file, is_same_entry, lstat_safe,
    native_binary_path, recovery,
};
use crate::utils::exec_utils::busy_retry::CommandBusyRetry;
use crate::utils::fs_utils::resolve_path;

// A healthy program answers in milliseconds. The limits only bound a hang, so they leave room for
// a busy machine and for the first start of a new binary, which macOS scans.
const AGY_CMD_TIMEOUT: Duration = Duration::from_secs(15);
const AGY_INSTALL_TIMEOUT: Duration = Duration::from_secs(45);
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const AGY_PIPE_CAP_BYTES: u64 = 512 * 1024;
const AGY_PIPE_RECV_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub struct McpSmokeResult {
    pub tools: Vec<String>,
    pub apply_edits_schema_type: String,
    /// `serverInfo.version` of the probed binary, which may differ from the running CLI.
    pub server_version: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AgyProbe {
    pub available: bool,
    pub version: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AgyValidateResult {
    /// `None` when `agy` gave no verdict: it timed out, or it is too old for this check.
    pub verdict: Option<bool>,
    /// The first finding that concerns the bundle.
    pub cause: Option<String>,
    pub output: String,
    pub error_count: usize,
    pub warning_count: usize,
}

#[derive(Debug, Clone)]
pub struct AgyPluginEntry {
    pub name: String,
    pub enabled: bool,
    pub version: Option<String>,
    pub path: Option<String>,
    pub source: Option<String>,
}

#[derive(Debug, Clone)]
pub struct IsolatedProfile {
    pub gemini_root: PathBuf,
    pub plugin_dir: PathBuf,
    pub label: String,
}

pub(crate) struct CapturedOutput {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) stdout_truncated: bool,
    pub(crate) stderr_truncated: bool,
    pub(crate) elapsed_ms: u64,
}

/// Stops `child`, and with `group` every process in its process group.
fn stop_child(child: &mut Child, group: bool) {
    #[cfg(unix)]
    if group
        && let Some(pid) = i32::try_from(child.id())
            .ok()
            .filter(|&pid| pid > 1)
            .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    #[cfg(not(unix))]
    let _ = group;
    let _ = child.kill();
    let _ = child.wait();
}

fn wait_child_with_timeout(
    child: &mut Child,
    timeout: Duration,
    label: &str,
    group: bool,
) -> Result<ExitStatus, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Ok(st),
            Ok(None) if Instant::now() >= deadline => {
                stop_child(child, group);
                return Err(format!("{label} timed out after {}s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                stop_child(child, group);
                return Err(format!("Failed waiting for {label}: {e}"));
            }
        }
    }
}

pub(crate) fn spawn_and_capture(
    cmd: &mut Command,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    label: &str,
) -> Result<CapturedOutput, String> {
    capture(cmd, stdin_bytes, timeout, label, false)
}

/// [`spawn_and_capture`] for a program under test. It runs in its own process group, so a
/// timeout also stops the processes that it started.
fn spawn_probe_and_capture(
    cmd: &mut Command,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    label: &str,
) -> Result<CapturedOutput, String> {
    capture(cmd, stdin_bytes, timeout, label, cfg!(unix))
}

enum CaptureError {
    SpawnNotFound(String),
    Other(String),
}

impl CaptureError {
    fn into_message(self) -> String {
        match self {
            Self::SpawnNotFound(msg) | Self::Other(msg) => msg,
        }
    }
}

fn capture(
    cmd: &mut Command,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    label: &str,
    group: bool,
) -> Result<CapturedOutput, String> {
    capture_inner(cmd, stdin_bytes, timeout, label, group).map_err(CaptureError::into_message)
}

fn capture_inner(
    cmd: &mut Command,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    label: &str,
    group: bool,
) -> Result<CapturedOutput, CaptureError> {
    let started = Instant::now();
    #[cfg(unix)]
    if group {
        std::os::unix::process::CommandExt::process_group(cmd, 0);
    }
    cmd.stdin(if stdin_bytes.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn_busy_retry().map_err(|e| {
        let msg = format!("Failed to spawn {label}: {e}");
        if e.kind() == std::io::ErrorKind::NotFound {
            CaptureError::SpawnNotFound(msg)
        } else {
            CaptureError::Other(msg)
        }
    })?;
    let spawn_rd = |mut p: Box<dyn Read + Send>| {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let cap = usize::try_from(AGY_PIPE_CAP_BYTES).unwrap_or(512 * 1024);
            let mut buf = Vec::new();
            let _ = p
                .by_ref()
                .take(AGY_PIPE_CAP_BYTES + 1)
                .read_to_end(&mut buf);
            let truncated = buf.len() > cap;
            if truncated {
                buf.truncate(cap);
            }
            let _ = tx.send((buf, truncated));
        });
        rx
    };
    let stdout_rx = child.stdout.take().map(|p| spawn_rd(Box::new(p)));
    let stderr_rx = child.stderr.take().map(|p| spawn_rd(Box::new(p)));
    if let (Some(payload), Some(mut stdin)) = (stdin_bytes, child.stdin.take()) {
        let _ = stdin.write_all(payload);
    }
    let status =
        wait_child_with_timeout(&mut child, timeout, label, group).map_err(CaptureError::Other)?;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let deadline = Instant::now() + AGY_PIPE_RECV_TIMEOUT;
    let recv = |rx: Option<mpsc::Receiver<(Vec<u8>, bool)>>, stream: &str| {
        rx.map_or(Ok((Vec::new(), false)), |r| {
            r.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| {
                    CaptureError::Other(format!(
                        "{label} {stream} pipe remained open past deadline (incomplete capture)"
                    ))
                })
        })
    };
    let (stdout, stdout_truncated) = recv(stdout_rx, "stdout")?;
    let (stderr, stderr_truncated) = recv(stderr_rx, "stderr")?;
    Ok(CapturedOutput {
        status,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        elapsed_ms,
    })
}

fn run_agy_program(
    program: &std::ffi::OsStr,
    args: &[&str],
    timeout: Duration,
    group: bool,
) -> Result<CapturedOutput, CaptureError> {
    let mut cmd = Command::new(program);
    // Always target the primary profile; isolated GEMINI_HOME profiles are synced separately.
    cmd.env_remove("GEMINI_HOME").args(args);
    capture_inner(
        &mut cmd,
        None,
        timeout,
        &format!("agy {}", args.join(" ")),
        group,
    )
}

#[cfg(unix)]
fn unix_local_bin_agy_fallback() -> Option<PathBuf> {
    if std::env::var_os("PATH").is_some_and(|v| v.is_empty()) {
        return None;
    }
    // Reject unset or relative HOME so a misconfigured launcher cannot make the fallback
    // execute `./.local/bin/agy` from the current working directory.
    let raw_home = std::env::var_os("HOME")?;
    if !Path::new(&raw_home).is_absolute() {
        return None;
    }
    let home = config::get_home_dir();
    if !home.is_absolute() {
        return None;
    }
    let local_bin = home.join(".local").join("bin").join("agy");
    is_executable_file(&local_bin).then_some(local_bin)
}

fn run_agy(args: &[&str], timeout: Duration) -> Result<(bool, String, String), String> {
    // Preserve native OS PATH lookup first so non-executable-by-user candidates (e.g. mode 0610)
    // are skipped by execvp and empty PATH="" stays deterministic across doctor and installer.
    let cap = match run_agy_program(std::ffi::OsStr::new("agy"), args, timeout, false) {
        Ok(cap) => cap,
        Err(CaptureError::SpawnNotFound(primary_err)) => {
            #[cfg(unix)]
            if let Some(local_bin) = unix_local_bin_agy_fallback() {
                let cap = run_agy_program(local_bin.as_os_str(), args, timeout, false)
                    .map_err(CaptureError::into_message)?;
                return Ok((
                    cap.status.success(),
                    String::from_utf8_lossy(&cap.stdout).into_owned(),
                    String::from_utf8_lossy(&cap.stderr).into_owned(),
                ));
            }
            return Err(primary_err);
        }
        Err(CaptureError::Other(err)) => return Err(err),
    };
    Ok((
        cap.status.success(),
        String::from_utf8_lossy(&cap.stdout).into_owned(),
        String::from_utf8_lossy(&cap.stderr).into_owned(),
    ))
}

#[must_use]
pub fn probe_agy_cli() -> AgyProbe {
    let Ok((true, out, err)) = run_agy(&["--version"], AGY_CMD_TIMEOUT) else {
        return AgyProbe {
            available: false,
            version: None,
        };
    };
    AgyProbe {
        available: true,
        version: extract_semver_from_label(&format!("{out}\n{err}")),
    }
}

pub(crate) fn probe_agy_cli_version_at(bin: &Path, timeout: Duration) -> Option<String> {
    if timeout.is_zero() {
        return None;
    }
    let cap = run_agy_program(bin.as_os_str(), &["--version"], timeout, true).ok()?;
    if !cap.status.success() {
        return None;
    }
    let out = String::from_utf8_lossy(&cap.stdout);
    let err = String::from_utf8_lossy(&cap.stderr);
    crate::utils::host_compat::extract_host_semver(&format!("{out}\n{err}"))
}

pub fn install_plugin_via_agy(stage_dir: &Path) -> Result<(), String> {
    let s = stage_dir.to_string_lossy().into_owned();
    let (ok, out, err) = run_agy(&["plugin", "install", &s], AGY_INSTALL_TIMEOUT)?;
    if ok {
        return Ok(());
    }
    Err(format!(
        "agy plugin install failed: {}",
        if err.trim().is_empty() {
            out.trim()
        } else {
            err.trim()
        }
    ))
}

#[must_use]
pub fn uninstall_plugin_via_agy(name: &str) -> bool {
    run_agy(&["plugin", "uninstall", name], AGY_CMD_TIMEOUT).is_ok_and(|r| r.0)
}
#[must_use]
pub fn enable_plugin_via_agy(name: &str) -> bool {
    run_agy(&["plugin", "enable", name], AGY_CMD_TIMEOUT).is_ok_and(|r| r.0)
}
#[must_use]
pub fn disable_plugin_via_agy(name: &str) -> bool {
    run_agy(&["plugin", "disable", name], AGY_CMD_TIMEOUT).is_ok_and(|r| r.0)
}

pub fn query_agy_plugin_status(plugin_name: &str) -> Result<Option<AgyPluginEntry>, String> {
    let (ok, stdout, stderr) = run_agy(&["plugin", "list", "--json"], AGY_CMD_TIMEOUT)?;
    if !ok {
        return Err(format!("agy plugin list --json failed: {}", stderr.trim()));
    }
    let parsed: Value = serde_json::from_str(stdout.trim())
        .map_err(|e| format!("Invalid JSON from agy plugin list --json: {e}"))?;
    let list = parsed
        .as_array()
        .ok_or_else(|| "Expected JSON array from agy plugin list --json".to_string())?;
    let gs = |o: &Map<String, Value>, k: &str| o.get(k).and_then(Value::as_str).map(str::to_string);
    Ok(list.iter().filter_map(Value::as_object).find_map(|o| {
        (o.get("name").and_then(Value::as_str) == Some(plugin_name)).then(|| AgyPluginEntry {
            name: plugin_name.into(),
            enabled: o.get("enabled").and_then(Value::as_bool).unwrap_or(false),
            version: gs(o, "version"),
            path: gs(o, "path"),
            source: gs(o, "source"),
        })
    }))
}

#[must_use]
pub fn validate_plugin_with_agy(target_dir: &Path) -> AgyValidateResult {
    let s = target_dir.to_string_lossy().into_owned();
    let (ok, stdout, stderr) = match run_agy(
        &["plugin", "validate", "--strict", "--json", &s],
        AGY_CMD_TIMEOUT,
    ) {
        Ok(res) => res,
        Err(err) => {
            return AgyValidateResult {
                verdict: None,
                cause: None,
                output: err,
                error_count: 0,
                warning_count: 0,
            };
        }
    };
    let (mut error_count, mut warning_count) = (0usize, 0usize);
    let mut cause = None;
    let mut verdict = None;
    if let Ok(parsed) = serde_json::from_str::<Value>(stdout.trim())
        && let Some(findings) = parsed.get("findings").and_then(Value::as_array)
    {
        // Strict mode also rejects warnings. `agy plugin install <repository>` copies files that
        // are not part of the bundle, such as the root AGENTS.md, and `agy` warns that it never
        // loads them. The plugin works, so such a warning is not a rejection.
        let mut only_foreign_warnings = !findings.is_empty();
        for f in findings {
            let text = |key: &str| f.get(key).and_then(Value::as_str).unwrap_or_default();
            let (severity, file) = (text("severity"), text("file"));
            match severity {
                "error" => error_count += 1,
                "warning" => warning_count += 1,
                _ => {}
            }
            let is_foreign = severity == "warning"
                && file
                    .split(['/', '\\'])
                    .next()
                    .is_some_and(|top| !top.is_empty() && !recovery::is_bundle_entry(top));
            if !is_foreign {
                cause.get_or_insert_with(|| format!("{file}: {}", text("message")));
            }
            only_foreign_warnings &= is_foreign;
        }
        verdict = Some(ok || only_foreign_warnings);
    }
    let output = [stdout.trim(), stderr.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    AgyValidateResult {
        verdict,
        cause,
        output,
        error_count,
        warning_count,
    }
}

#[must_use]
pub fn detect_antigravity_surfaces(
    home: &Path,
    agy_probe: &AgyProbe,
    agy_query: Option<&Result<Option<AgyPluginEntry>, String>>,
    isolated: &[IsolatedProfile],
) -> Value {
    let gemini = home.join(".gemini");
    let app = is_dir_safe(&gemini.join("antigravity"))
        || (cfg!(target_os = "macos") && is_dir_safe(Path::new("/Applications/Antigravity.app")));
    let ide = is_dir_safe(&gemini.join("antigravity-ide"))
        || (cfg!(target_os = "macos")
            && is_dir_safe(Path::new("/Applications/Antigravity IDE.app")));
    let (reg, en, src) = match agy_query {
        Some(Ok(Some(e))) => (
            Value::Bool(true),
            Value::Bool(e.enabled),
            e.source.as_deref().map_or(Value::Null, |s| json!(s)),
        ),
        Some(Ok(None)) => (Value::Bool(false), Value::Null, Value::Null),
        None | Some(Err(_)) => (Value::Null, Value::Null, Value::Null),
    };
    json!({
        "antigravityApp": app, "antigravityIde": ide,
        "agyCli": { "available": agy_probe.available, "configDirPresent": is_dir_safe(&gemini.join("antigravity-cli")), "version": agy_probe.version, "pluginRegistered": reg, "pluginEnabled": en, "pluginSource": src },
        "acpProfiles": isolated.len(),
    })
}

#[must_use]
pub fn discover_isolated_plugin_dirs(primary_global_dir: &Path) -> Vec<IsolatedProfile> {
    let home = config::get_home_dir();
    let main_root = canonicalize_existing_path(&home.join(".gemini"));
    let mut seen = HashSet::from([canonicalize_entry_compare_path(primary_global_dir)]);
    let mut out = Vec::new();
    let mut add = |root: &Path, label: String| {
        let resolved = resolve_path(&root.to_string_lossy(), None);
        if is_same_entry(&canonicalize_existing_path(&resolved), &main_root) {
            return;
        }
        let plugin_dir = resolved.join("config/plugins").join(PLUGIN_NAME);
        if !is_same_entry(&plugin_dir, primary_global_dir)
            && seen.insert(canonicalize_entry_compare_path(&plugin_dir))
        {
            out.push(IsolatedProfile {
                gemini_root: resolved,
                plugin_dir,
                label,
            });
        }
    };
    let t3_root = home.join(".t3/userdata/providers/antigravity");
    if let Ok(entries) = fs::read_dir(&t3_root) {
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for name in names {
            let root = t3_root.join(&name);
            if is_dir_safe(&root.join("config")) || is_dir_safe(&root.join("antigravity-acp")) {
                add(
                    &root,
                    format!("T3 Code ACP ({})", name.chars().take(8).collect::<String>()),
                );
            }
        }
    }
    if let Ok(raw) = std::env::var("GEMINI_HOME")
        && !raw.trim().is_empty()
    {
        let r = resolve_path(raw.trim(), None);
        if is_dir_safe(&r)
            && (is_dir_safe(&r.join("config")) || is_dir_safe(&r.join("antigravity-acp")))
        {
            add(&r, "GEMINI_HOME".into());
        }
    }
    out
}

/// Antigravity ACP hosts from this version on can drop eagerly loaded MCP tools.
const ACP_EAGER_UNSAFE_SINCE: &str = "1.5.25";

/// Whether an ACP host runs on this machine. `gemini_root` also accepts the default
/// `antigravity-acp` data directory as evidence.
pub(crate) fn acp_host_present(
    isolated: &[IsolatedProfile],
    host_label: &str,
    gemini_root: Option<&Path>,
) -> bool {
    let names_acp = |s: &str| s.to_ascii_lowercase().contains("acp");
    isolated
        .iter()
        .any(|iso| names_acp(&iso.label) || names_acp(&iso.plugin_dir.to_string_lossy()))
        || std::env::var("ANTIGRAVITY_APP_DATA_DIR").is_ok_and(|v| {
            v.trim()
                .trim_end_matches(['/', '\\'])
                .to_ascii_lowercase()
                .ends_with("antigravity-acp")
        })
        || names_acp(host_label)
        || gemini_root.is_some_and(|root| is_dir_safe(&root.join("antigravity-acp")))
}

/// Whether eager tool loading would break an ACP host. An unknown version counts as affected.
pub(crate) fn acp_rejects_eager_tools(acp_present: bool, cli_version: Option<&str>) -> bool {
    acp_present
        && cli_version
            .is_none_or(|v| compare_semver(v, ACP_EAGER_UNSAFE_SINCE) != std::cmp::Ordering::Less)
}

#[must_use]
#[optimize(size)]
pub fn inspect_isolated_plugin_dir(iso: &IsolatedProfile) -> Value {
    let (mut status, mut mode, mut link, mut ver, mut reason) = ("missing", None, None, None, None);
    if let Some(st) = lstat_safe(&iso.plugin_dir) {
        let disabled =
            config::read_json_safe(&iso.gemini_root.join("config/config.json")).and_then(|c| {
                c.get("plugins")?
                    .get(PLUGIN_NAME)?
                    .get("enabled")?
                    .as_bool()
            }) == Some(false);
        let mf = config::read_json_safe(&iso.plugin_dir.join("plugin.json"));
        let valid = mf.as_ref().and_then(|m| m.get("name")?.as_str()) == Some(PLUGIN_NAME)
            && is_executable_file(&native_binary_path(&iso.plugin_dir));
        let is_link = st.file_type().is_symlink();
        mode = Some(if is_link { "symlink" } else { "copied" });
        if is_link {
            link = fs::read_link(&iso.plugin_dir)
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
        }
        if valid {
            ver = mf
                .as_ref()
                .and_then(|m| m.get("version")?.as_str())
                .map(str::to_string);
            if disabled {
                status = "disabled";
            } else if is_link && cfg!(windows) {
                status = "unsupported-link";
                reason = Some("windows-junction-skipped-by-agy");
            } else {
                status = "ok";
            }
        } else {
            status = "broken";
        }
    }
    let mut out = json!({
        "geminiRoot": iso.gemini_root.to_string_lossy(), "pluginDir": iso.plugin_dir.to_string_lossy(),
        "label": iso.label, "status": status, "mode": mode, "linkTarget": link, "version": ver,
    });
    if let (Some(m), Some(r)) = (out.as_object_mut(), reason) {
        m.insert("reason".into(), json!(r));
    }
    out
}

#[optimize(size)]
pub(crate) fn verify_mcp_binary_live(
    executable: &Path,
    args: &[String],
    probe_call_dir: Option<&Path>,
) -> Result<McpSmokeResult, String> {
    let mut payload = format!(
        "{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"agy-fast-doctor","version":"1.0"}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    );
    let sent_call = probe_call_dir.is_some_and(|d| d.join("plugin.json").is_file());
    if sent_call && let Some(dir) = probe_call_dir {
        let call = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"batch_search","arguments":{"cwd":dir.to_string_lossy(),"queries":[{"type":"glob","pattern":"plugin.json"}]}}});
        let _ = std::fmt::Write::write_fmt(&mut payload, format_args!("{call}\n"));
    }
    let mut cmd = Command::new(executable);
    cmd.args(args)
        .env("AGY_FAST_TELEMETRY", "0")
        .env_remove("AGY_FAST_TOOLS")
        .env_remove("AGY_FAST_INVOKED_AS");
    let cap = spawn_probe_and_capture(
        &mut cmd,
        Some(payload.as_bytes()),
        PROBE_TIMEOUT,
        "MCP server",
    )?;
    let (stdout, stderr) = (
        String::from_utf8_lossy(&cap.stdout),
        String::from_utf8_lossy(&cap.stderr),
    );
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if !cap.status.success() {
        return Err(format!(
            "MCP server exited with {:?}: {detail}",
            cap.status.code()
        ));
    }
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 2 {
        return Err(format!(
            "MCP server returned incomplete response (exit {:?}): {detail}",
            cap.status.code()
        ));
    }

    let (mut init_r, mut list_r, mut call_r, mut parse_err) = (None, None, None, None);
    for line in &lines {
        match serde_json::from_str::<Value>(line) {
            Ok(v) => match v.get("id").and_then(Value::as_i64) {
                Some(1) => init_r = Some(v),
                Some(2) => list_r = Some(v),
                Some(3) => call_r = Some(v),
                _ => {}
            },
            Err(e) if parse_err.is_none() => parse_err = Some(e.to_string()),
            Err(_) => {}
        }
    }
    let init_r = init_r.ok_or_else(|| {
        parse_err.as_deref().map_or_else(
            || "MCP server omitted initialize response (id=1)".into(),
            |e| format!("Invalid MCP initialize JSON: {e}"),
        )
    })?;
    let list_r = list_r.ok_or_else(|| {
        parse_err.as_deref().map_or_else(
            || "MCP server omitted tools/list response (id=2)".into(),
            |e| format!("Invalid MCP tools/list JSON: {e}"),
        )
    })?;
    let tools_arr = list_r
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .filter(|_| init_r.pointer("/result/serverInfo").is_some())
        .ok_or_else(|| "Invalid MCP JSON-RPC responses".to_string())?;
    let tools: Vec<String> = tools_arr
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    if sent_call && tools.iter().any(|t| t == "batch_search") {
        let call_r = call_r.ok_or_else(|| {
            "MCP server omitted expected tools/call smoke probe response".to_string()
        })?;
        if call_r.get("error").is_some()
            || call_r
                .pointer("/result/isError")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            || call_r
                .pointer("/result/content")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
        {
            return Err(format!("MCP tools/call smoke probe failed: {call_r}"));
        }
    }
    let schema = tools_arr
        .iter()
        .find(|t| t.get("name").and_then(Value::as_str) == Some("apply_edits"))
        .map_or_else(
            || "disabled".into(),
            |t| {
                t.pointer("/inputSchema/properties/edits/type")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .into()
            },
        );
    Ok(McpSmokeResult {
        tools,
        apply_edits_schema_type: schema,
        server_version: init_r
            .pointer("/result/serverInfo/version")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

pub(crate) fn verify_session_start_hook_live(
    executable: &Path,
    plugin_dir: &Path,
    workspace_dir: &Path,
) -> Result<(u64, usize), String> {
    let payload = if workspace_dir.is_dir() {
        format!("{}\n", json!({ "cwd": workspace_dir.to_string_lossy() }))
    } else {
        "{}\n".into()
    };
    let mut cmd = Command::new(executable);
    cmd.arg("session-start")
        .env("PLUGIN_ROOT", plugin_dir)
        .env("AGY_PLUGIN_ROOT", plugin_dir)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_SWARM_RULES", "off")
        .env("AGY_FAST_TELEMETRY", "0")
        .env_remove("AGY_FAST_INVOKED_AS");
    if workspace_dir.is_dir() {
        cmd.current_dir(workspace_dir);
    }
    let cap = spawn_probe_and_capture(
        &mut cmd,
        Some(payload.as_bytes()),
        PROBE_TIMEOUT,
        "SessionStart hook",
    )?;
    if !cap.status.success() {
        let d = String::from_utf8_lossy(&cap.stderr);
        return Err(format!(
            "SessionStart hook exited with {:?}: {}",
            cap.status.code(),
            d.trim()
        ));
    }
    if String::from_utf8_lossy(&cap.stdout).trim().is_empty() {
        return Err("SessionStart hook returned empty output".into());
    }
    Ok((cap.elapsed_ms, cap.stdout.len()))
}
