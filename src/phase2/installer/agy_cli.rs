//! Antigravity CLI (`agy`) probing, strict plugin validation, plugin registry
//! status queries, surface detection, and isolated ACP / `GEMINI_HOME` profile discovery.

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use super::{
    PLUGIN_NAME, canonicalize_entry_compare_path, canonicalize_existing_path, config,
    extract_semver_from_label, is_dir_safe, is_executable_file, lstat_safe, native_binary_path,
    to_compare_path,
};
use crate::utils::fs_utils::resolve_path;

const AGY_CMD_TIMEOUT: Duration = Duration::from_secs(5);
const AGY_PIPE_CAP_BYTES: u64 = 512 * 1024;
const AGY_PIPE_RECV_TIMEOUT: Duration = Duration::from_millis(500);

/// Result of a live MCP stdio `initialize` + `tools/list` (+ optional `tools/call`) smoke probe.
#[derive(Debug, Clone)]
pub struct McpSmokeResult {
    pub tools: Vec<String>,
    pub apply_edits_schema_type: String,
}

/// Result of probing `agy --version`.
#[derive(Debug, Clone)]
pub struct AgyProbe {
    pub available: bool,
    pub version: Option<String>,
}

/// Structured result of `agy plugin validate --strict --json <target_dir>`.
#[derive(Debug, Clone)]
pub struct AgyValidateResult {
    pub ok: bool,
    pub output: String,
    pub error_count: usize,
    pub warning_count: usize,
}

/// Registered plugin entry returned by `agy plugin list --json`.
#[derive(Debug, Clone)]
pub struct AgyPluginEntry {
    pub name: String,
    pub enabled: bool,
    pub version: Option<String>,
    pub path: Option<String>,
}

/// An isolated Antigravity / T3 Code ACP / `GEMINI_HOME` plugin profile.
#[derive(Debug, Clone)]
pub struct IsolatedProfile {
    pub gemini_root: PathBuf,
    pub plugin_dir: PathBuf,
    pub label: String,
}

struct CmdOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

/// Outcome of waiting for a child process under a bounded timeout.
#[derive(Debug)]
pub(crate) enum ChildWaitOutcome {
    Exited(std::process::ExitStatus),
    TimedOut,
    Error(std::io::Error),
}

/// Waits for `child` up to `timeout`, killing it on timeout or wait error.
pub(crate) fn wait_child_with_timeout(child: &mut Child, timeout: Duration) -> ChildWaitOutcome {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return ChildWaitOutcome::Exited(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return ChildWaitOutcome::TimedOut;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return ChildWaitOutcome::Error(e);
            }
        }
    }
}

pub(crate) fn spawn_pipe_reader<R: Read + Send + 'static>(pipe: R) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.take(AGY_PIPE_CAP_BYTES).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    rx
}

pub(crate) fn recv_pipe_bounded(
    rx: Option<mpsc::Receiver<Vec<u8>>>,
    deadline: Instant,
    label: &str,
) -> Result<Vec<u8>, String> {
    let Some(receiver) = rx else {
        return Ok(Vec::new());
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    receiver
        .recv_timeout(remaining)
        .map_err(|_| format!("{label} pipe remained open past deadline (incomplete capture)"))
}

fn run_agy_command(args: &[&str], timeout: Duration) -> Result<CmdOutput, String> {
    let mut child = Command::new("agy")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;

    let stdout_rx = child.stdout.take().map(spawn_pipe_reader);
    let stderr_rx = child.stderr.take().map(spawn_pipe_reader);
    let deadline = Instant::now() + timeout;

    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("agy {} timed out", args.join(" ")));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.to_string());
            }
        }
    };

    let capture_deadline = Instant::now() + AGY_PIPE_RECV_TIMEOUT;
    let stdout_bytes = recv_pipe_bounded(stdout_rx, capture_deadline, "agy stdout")?;
    let stderr_bytes = recv_pipe_bounded(stderr_rx, capture_deadline, "agy stderr")?;

    Ok(CmdOutput {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
    })
}

/// Probe `agy --version` with a bounded timeout.
#[must_use]
pub fn probe_agy_cli() -> AgyProbe {
    let Ok(out) = run_agy_command(&["--version"], AGY_CMD_TIMEOUT) else {
        return AgyProbe {
            available: false,
            version: None,
        };
    };
    if !out.success {
        return AgyProbe {
            available: false,
            version: None,
        };
    }
    let text = format!("{}\n{}", out.stdout, out.stderr);
    AgyProbe {
        available: true,
        version: extract_semver_from_label(&text),
    }
}

/// Enable `plugin_name` via `agy plugin enable <name>`.
#[must_use]
pub fn enable_plugin_via_agy(plugin_name: &str) -> bool {
    run_agy_command(&["plugin", "enable", plugin_name], AGY_CMD_TIMEOUT)
        .is_ok_and(|out| out.success)
}

/// Disable `plugin_name` via `agy plugin disable <name>`.
#[must_use]
pub fn disable_plugin_via_agy(plugin_name: &str) -> bool {
    run_agy_command(&["plugin", "disable", plugin_name], AGY_CMD_TIMEOUT)
        .is_ok_and(|out| out.success)
}

/// Query `agy plugin list --json` for a specific plugin entry.
///
/// Returns `Ok(Some(entry))` when found, `Ok(None)` when the list succeeded without a match,
/// or `Err(msg)` when the CLI call or JSON parsing failed.
pub fn query_agy_plugin_status(plugin_name: &str) -> Result<Option<AgyPluginEntry>, String> {
    let out = run_agy_command(&["plugin", "list", "--json"], AGY_CMD_TIMEOUT)?;
    if !out.success {
        return Err(format!(
            "agy plugin list --json failed: {}",
            out.stderr.trim()
        ));
    }
    let parsed: Value = serde_json::from_str(out.stdout.trim())
        .map_err(|e| format!("Invalid JSON from agy plugin list --json: {e}"))?;
    let list = parsed
        .as_array()
        .ok_or_else(|| String::from("Expected JSON array from agy plugin list --json"))?;
    for item in list {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            continue;
        };
        if name == plugin_name {
            return Ok(Some(AgyPluginEntry {
                name: name.to_string(),
                enabled: obj.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                version: obj
                    .get("version")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                path: obj.get("path").and_then(Value::as_str).map(str::to_string),
            }));
        }
    }
    Ok(None)
}

/// Run `agy plugin validate --strict --json <target_dir>` with structured finding counts.
#[must_use]
pub fn validate_plugin_with_agy(target_dir: &Path) -> AgyValidateResult {
    let target_str = target_dir.to_string_lossy().into_owned();
    let res = run_agy_command(
        &["plugin", "validate", "--strict", "--json", &target_str],
        AGY_CMD_TIMEOUT,
    );
    let out = match res {
        Ok(o) => o,
        Err(err) => {
            return AgyValidateResult {
                ok: false,
                output: err,
                error_count: 1,
                warning_count: 0,
            };
        }
    };

    let mut error_count = 0usize;
    let mut warning_count = 0usize;
    if let Ok(parsed) = serde_json::from_str::<Value>(out.stdout.trim())
        && let Some(findings) = parsed.get("findings").and_then(Value::as_array)
    {
        for f in findings {
            match f.get("severity").and_then(Value::as_str) {
                Some("error") => error_count += 1,
                Some("warning") => warning_count += 1,
                _ => {}
            }
        }
    }

    let combined = [out.stdout.trim(), out.stderr.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    AgyValidateResult {
        ok: out.success,
        output: combined,
        error_count,
        warning_count,
    }
}

/// Detect installed Antigravity surfaces (Desktop App, IDE, `agy` CLI, and ACP profiles).
#[must_use]
pub fn detect_antigravity_surfaces(
    home: &Path,
    agy_probe: &AgyProbe,
    agy_query: Option<&Result<Option<AgyPluginEntry>, String>>,
    isolated: &[IsolatedProfile],
) -> Value {
    let gemini_dir = home.join(".gemini");
    let app_detected = is_dir_safe(&gemini_dir.join("antigravity"))
        || (cfg!(target_os = "macos") && is_dir_safe(Path::new("/Applications/Antigravity.app")));
    let ide_detected = is_dir_safe(&gemini_dir.join("antigravity-ide"));
    let cli_dir_detected = is_dir_safe(&gemini_dir.join("antigravity-cli"));
    let (plugin_registered, plugin_enabled) = match agy_query {
        Some(Ok(Some(entry))) => (Value::Bool(true), Value::Bool(entry.enabled)),
        Some(Ok(None)) => (Value::Bool(false), Value::Null),
        None | Some(Err(_)) => (Value::Null, Value::Null),
    };

    json!({
        "antigravityApp": app_detected,
        "antigravityIde": ide_detected,
        "agyCli": {
            "available": agy_probe.available,
            "configDirPresent": cli_dir_detected,
            "version": agy_probe.version,
            "pluginRegistered": plugin_registered,
            "pluginEnabled": plugin_enabled,
        },
        "acpProfiles": isolated.len(),
    })
}

/// Discover isolated Antigravity / T3 Code ACP / `GEMINI_HOME` plugin directories.
#[must_use]
pub fn discover_isolated_plugin_dirs(primary_global_dir: &Path) -> Vec<IsolatedProfile> {
    let home = config::get_home_dir();
    let primary_compare = canonicalize_entry_compare_path(primary_global_dir);
    let default_gemini_compare =
        to_compare_path(&canonicalize_existing_path(&home.join(".gemini")));
    let mut seen = HashSet::new();
    seen.insert(primary_compare);
    let mut results = Vec::new();

    let mut add_candidate = |gemini_root: &Path, label: String| {
        let resolved_root = resolve_path(&gemini_root.to_string_lossy(), None);
        let root_compare = to_compare_path(&canonicalize_existing_path(&resolved_root));
        if root_compare == default_gemini_compare {
            return;
        }
        let plugin_dir = resolved_root
            .join("config")
            .join("plugins")
            .join(PLUGIN_NAME);
        let key = canonicalize_entry_compare_path(&plugin_dir);
        if seen.insert(key) {
            results.push(IsolatedProfile {
                gemini_root: resolved_root,
                plugin_dir,
                label,
            });
        }
    };

    let t3_root = home
        .join(".t3")
        .join("userdata")
        .join("providers")
        .join("antigravity");
    if let Ok(entries) = fs::read_dir(&t3_root) {
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for name in names {
            let profile_root = t3_root.join(&name);
            if is_dir_safe(&profile_root.join("config"))
                || is_dir_safe(&profile_root.join("antigravity-acp"))
            {
                let short: String = name.chars().take(8).collect();
                add_candidate(&profile_root, format!("T3 Code ACP ({short})"));
            }
        }
    }

    if let Ok(raw_gh) = std::env::var("GEMINI_HOME") {
        let trimmed = raw_gh.trim();
        if !trimmed.is_empty() {
            let resolved_env = resolve_path(trimmed, None);
            if is_dir_safe(&resolved_env)
                && (is_dir_safe(&resolved_env.join("config"))
                    || is_dir_safe(&resolved_env.join("antigravity-acp")))
            {
                add_candidate(&resolved_env, String::from("GEMINI_HOME"));
            }
        }
    }

    results
}

/// Inspect an isolated profile's `agy-fast` plugin installation status.
#[must_use]
pub fn inspect_isolated_plugin_dir(isolated: &IsolatedProfile) -> Value {
    let base_fields = |status: &str,
                       mode: Option<&str>,
                       link_target: Option<String>,
                       version: Option<String>,
                       reason: Option<&str>| {
        let mut m = Map::new();
        m.insert(
            String::from("geminiRoot"),
            Value::String(isolated.gemini_root.to_string_lossy().into_owned()),
        );
        m.insert(
            String::from("pluginDir"),
            Value::String(isolated.plugin_dir.to_string_lossy().into_owned()),
        );
        m.insert(String::from("label"), Value::String(isolated.label.clone()));
        m.insert(String::from("status"), Value::String(status.to_string()));
        m.insert(
            String::from("mode"),
            mode.map_or(Value::Null, |s| Value::String(s.to_string())),
        );
        m.insert(
            String::from("linkTarget"),
            link_target.map_or(Value::Null, Value::String),
        );
        m.insert(
            String::from("version"),
            version.map_or(Value::Null, Value::String),
        );
        if let Some(r) = reason {
            m.insert(String::from("reason"), Value::String(r.to_string()));
        }
        Value::Object(m)
    };

    let Some(st) = lstat_safe(&isolated.plugin_dir) else {
        return base_fields("missing", None, None, None, None);
    };
    let cfg_json = config::read_json_safe(&isolated.gemini_root.join("config").join("config.json"));
    let disabled = cfg_json
        .as_ref()
        .and_then(|c| c.get("plugins"))
        .and_then(Value::as_object)
        .and_then(|p| p.get(PLUGIN_NAME))
        .and_then(Value::as_object)
        .and_then(|e| e.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false);
    let manifest = config::read_json_safe(&isolated.plugin_dir.join("plugin.json"));
    let mcp_exists = is_executable_file(&native_binary_path(&isolated.plugin_dir));
    let valid = manifest
        .as_ref()
        .and_then(|m| m.get("name"))
        .and_then(Value::as_str)
        == Some(PLUGIN_NAME)
        && mcp_exists;
    let version = manifest
        .as_ref()
        .and_then(|m| m.get("version"))
        .and_then(Value::as_str)
        .map(str::to_string);

    if st.file_type().is_symlink() {
        let link_target = fs::read_link(&isolated.plugin_dir)
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        if !valid {
            return base_fields("broken", Some("symlink"), link_target, None, None);
        }
        if disabled {
            return base_fields("disabled", Some("symlink"), link_target, version, None);
        }
        if cfg!(windows) {
            return base_fields(
                "unsupported-link",
                Some("symlink"),
                link_target,
                version,
                Some("windows-junction-skipped-by-agy"),
            );
        }
        return base_fields("ok", Some("symlink"), link_target, version, None);
    }

    if !valid {
        return base_fields("broken", Some("copied"), None, None, None);
    }
    base_fields(
        if disabled { "disabled" } else { "ok" },
        Some("copied"),
        None,
        version,
        None,
    )
}

/// Spawn `executable` as an MCP stdio server and verify `initialize`, `tools/list`,
/// and (when `probe_call_dir` is provided) a read-only `batch_search` `tools/call`.
pub(crate) fn verify_mcp_binary_live(
    executable: &Path,
    args: &[String],
    probe_call_dir: Option<&Path>,
) -> Result<McpSmokeResult, String> {
    let mut child = Command::new(executable)
        .args(args)
        .env_remove("AGY_FAST_TOOLS")
        .env_remove("AGY_FAST_INVOKED_AS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn {}: {e}", executable.display()))?;

    let stdout_rx = child.stdout.take().map(spawn_pipe_reader);
    let stderr_rx = child.stderr.take().map(spawn_pipe_reader);

    let mut sent_call = false;
    if let Some(mut stdin) = child.stdin.take() {
        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "agy-fast-doctor", "version": "1.0" }
            }
        });
        let notified = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
        let _ = writeln!(stdin, "{init}");
        let _ = writeln!(stdin, "{notified}");
        let _ = writeln!(stdin, "{list}");
        if let Some(dir) = probe_call_dir
            && dir.join("plugin.json").is_file()
        {
            let call = json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "batch_search",
                    "arguments": {
                        "cwd": dir.to_string_lossy(),
                        "queries": [{ "type": "glob", "pattern": "plugin.json" }]
                    }
                }
            });
            let _ = writeln!(stdin, "{call}");
            sent_call = true;
        }
    }

    let status = match wait_child_with_timeout(&mut child, AGY_CMD_TIMEOUT) {
        ChildWaitOutcome::Exited(st) => st,
        ChildWaitOutcome::TimedOut => {
            return Err(String::from("MCP server smoke test timed out after 5s"));
        }
        ChildWaitOutcome::Error(e) => {
            return Err(format!("Failed waiting for MCP server: {e}"));
        }
    };

    let capture_deadline = Instant::now() + AGY_PIPE_RECV_TIMEOUT;
    let stdout_bytes = recv_pipe_bounded(stdout_rx, capture_deadline, "MCP stdout")?;
    let stderr_bytes = recv_pipe_bounded(stderr_rx, capture_deadline, "MCP stderr")?;
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if !status.success() {
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(format!(
            "MCP server exited with {:?}{}",
            status.code(),
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        ));
    }
    if lines.len() < 2 {
        let detail = if stderr.is_empty() {
            stdout.as_ref()
        } else {
            stderr.as_ref()
        };
        return Err(format!(
            "MCP server returned incomplete response (exit {:?}): {detail}",
            status.code()
        ));
    }
    let mut init_resp: Option<Value> = None;
    let mut list_resp: Option<Value> = None;
    let mut call_resp: Option<Value> = None;
    let mut first_parse_err: Option<String> = None;
    for line in &lines {
        match serde_json::from_str::<Value>(line) {
            Ok(val) => match val.get("id").and_then(Value::as_i64) {
                Some(1) => init_resp = Some(val),
                Some(2) => list_resp = Some(val),
                Some(3) => call_resp = Some(val),
                _ => {}
            },
            Err(e) => {
                if first_parse_err.is_none() {
                    first_parse_err = Some(e.to_string());
                }
            }
        }
    }
    let init_resp = init_resp.ok_or_else(|| {
        first_parse_err.as_deref().map_or_else(
            || String::from("MCP server omitted initialize response (id=1)"),
            |e| format!("Invalid MCP initialize JSON: {e}"),
        )
    })?;
    let list_resp = list_resp.ok_or_else(|| {
        first_parse_err.as_deref().map_or_else(
            || String::from("MCP server omitted tools/list response (id=2)"),
            |e| format!("Invalid MCP tools/list JSON: {e}"),
        )
    })?;
    let tools_arr = list_resp
        .get("result")
        .and_then(|r| r.get("tools"))
        .and_then(Value::as_array)
        .filter(|_| {
            init_resp
                .get("result")
                .and_then(|r| r.get("serverInfo"))
                .is_some()
        })
        .ok_or_else(|| String::from("Invalid MCP JSON-RPC responses"))?;

    let tools: Vec<String> = tools_arr
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    if sent_call && tools.iter().any(|t| t == "batch_search") {
        let Some(call_resp) = call_resp else {
            return Err(String::from(
                "MCP server omitted expected tools/call smoke probe response",
            ));
        };
        let is_err = call_resp
            .get("result")
            .and_then(|r| r.get("isError"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_content = call_resp
            .get("result")
            .and_then(|r| r.get("content"))
            .and_then(Value::as_array)
            .is_some_and(|c| !c.is_empty());
        if call_resp.get("error").is_some() || is_err || !has_content {
            return Err(format!("MCP tools/call smoke probe failed: {call_resp}"));
        }
    }

    let schema_type = tools_arr
        .iter()
        .find(|t| t.get("name").and_then(Value::as_str) == Some("apply_edits"))
        .map_or_else(
            || String::from("disabled"),
            |t| {
                t.get("inputSchema")
                    .and_then(|s| s.get("properties"))
                    .and_then(|p| p.get("edits"))
                    .and_then(|e| e.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string()
            },
        );
    Ok(McpSmokeResult {
        tools,
        apply_edits_schema_type: schema_type,
    })
}

/// Spawn `executable session-start` and return `(latency_ms, output_bytes)`.
pub(crate) fn verify_session_start_hook_live(
    executable: &Path,
    plugin_dir: &Path,
    workspace_dir: &Path,
) -> Result<(u64, usize), String> {
    let started = Instant::now();
    let mut cmd = Command::new(executable);
    cmd.arg("session-start")
        .env("PLUGIN_ROOT", plugin_dir)
        .env("AGY_PLUGIN_ROOT", plugin_dir)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env_remove("AGY_FAST_INVOKED_AS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if workspace_dir.is_dir() {
        cmd.current_dir(workspace_dir);
    }
    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "Failed to spawn SessionStart hook {}: {e}",
            executable.display()
        )
    })?;

    let stdout_rx = child.stdout.take().map(spawn_pipe_reader);
    let stderr_rx = child.stderr.take().map(spawn_pipe_reader);

    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{{}}");
    }

    let status = match wait_child_with_timeout(&mut child, AGY_CMD_TIMEOUT) {
        ChildWaitOutcome::Exited(st) => st,
        ChildWaitOutcome::TimedOut => {
            return Err(String::from("SessionStart hook timed out after 5s"));
        }
        ChildWaitOutcome::Error(e) => {
            return Err(format!("Failed waiting for SessionStart hook: {e}"));
        }
    };

    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let capture_deadline = Instant::now() + AGY_PIPE_RECV_TIMEOUT;
    let stdout_bytes = recv_pipe_bounded(stdout_rx, capture_deadline, "SessionStart stdout")?;
    let stderr_bytes = recv_pipe_bounded(stderr_rx, capture_deadline, "SessionStart stderr")?;

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        let detail = stderr_text.trim();
        return Err(format!(
            "SessionStart hook exited with {:?}{}",
            status.code(),
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        ));
    }
    let stdout_text = String::from_utf8_lossy(&stdout_bytes);
    if stdout_text.trim().is_empty() {
        return Err(String::from("SessionStart hook returned empty output"));
    }
    Ok((latency_ms, stdout_bytes.len()))
}

/// Execute the installed `SessionStart` shell launcher command from `hooks.json` through the OS
/// shell (`sh -c` on Unix, `cmd /d /s /c` with raw args on Windows) and verify valid JSON output.
pub(crate) fn verify_session_start_hook_command_live(
    hook_cmd: &str,
    plugin_dir: &Path,
    workspace_dir: &Path,
) -> Result<(u64, usize), String> {
    let started = Instant::now();
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        c.args(["/d", "/s", "/c"])
            .raw_arg(format!("\"{hook_cmd}\""));
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new("sh");
        c.args(["-c", hook_cmd]);
        c
    };
    cmd.current_dir(plugin_dir)
        .env("PLUGIN_ROOT", plugin_dir)
        .env("AGY_PLUGIN_ROOT", plugin_dir)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env_remove("AGY_FAST_INVOKED_AS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn SessionStart launcher: {e}"))?;
    let stdout_rx = child.stdout.take().map(spawn_pipe_reader);
    let stderr_rx = child.stderr.take().map(spawn_pipe_reader);

    if let Some(mut stdin) = child.stdin.take() {
        let payload = if workspace_dir.is_dir() {
            json!({ "cwd": workspace_dir.to_string_lossy() }).to_string()
        } else {
            String::from("{}")
        };
        let _ = writeln!(stdin, "{payload}");
    }

    let status = match wait_child_with_timeout(&mut child, AGY_CMD_TIMEOUT) {
        ChildWaitOutcome::Exited(st) => st,
        ChildWaitOutcome::TimedOut => {
            return Err(String::from("SessionStart launcher timed out after 5s"));
        }
        ChildWaitOutcome::Error(e) => {
            return Err(format!("Failed waiting for SessionStart launcher: {e}"));
        }
    };

    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let capture_deadline = Instant::now() + AGY_PIPE_RECV_TIMEOUT;
    let stdout_bytes = recv_pipe_bounded(stdout_rx, capture_deadline, "SessionStart stdout")?;
    let stderr_bytes = recv_pipe_bounded(stderr_rx, capture_deadline, "SessionStart stderr")?;

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        let detail = stderr_text.trim();
        return Err(format!(
            "SessionStart launcher exited with {:?}{}",
            status.code(),
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        ));
    }
    let parsed: Value = serde_json::from_slice(&stdout_bytes)
        .map_err(|e| format!("SessionStart launcher emitted invalid JSON: {e}"))?;
    if !parsed.is_object() {
        return Err(String::from(
            "SessionStart launcher did not emit a JSON object",
        ));
    }
    Ok((latency_ms, stdout_bytes.len()))
}
