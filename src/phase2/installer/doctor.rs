//! `status` and `doctor` subcommands: plugin layout, manifest, config, and runtime checks.

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, mpsc};
use std::time::{Duration, Instant, UNIX_EPOCH};

use regex::Regex;
use serde_json::{Map, Value, json};

use super::{
    DEFAULT_REPO_URL, EXPECTED_MCP_TOOLS, INSTALLER_VERSION, LOCAL_RULE_OVERHEAD_WARN_BYTES,
    LOCAL_RULE_OVERHEAD_WARN_TOKENS, MAX_CONFIG_FILE_BYTES, MAX_INSPECTED_LOCAL_RULE_FILES,
    PLUGIN_NAME, SPILL_SCAN_MAX_ENTRIES, SPILL_TTL_MS, canonicalize_entry_compare_path,
    canonicalize_existing_path, compare_semver_simple, config, escape_posix_double_quoted,
    extract_semver_from_label, format_byte_size, has_command, is_dir_safe, is_executable_file,
    is_native_mcp_command, is_safe_owned_entry, lstat_safe, mcp_config, native_binary_path,
    now_epoch_ms, path_exists, read_file_nofollow_bounded_string, rules, to_compare_path,
    tool_profile_tools_or_default,
};
use crate::utils::fs_utils::{is_native_rust_plugin_install, resolve_path};
use crate::utils::rules_profile::detect_installed_rules_profile;

const MAX_DOCTOR_PIPE_BYTES: u64 = 512 * 1024;
const DOCTOR_LIVE_TIMEOUT: Duration = Duration::from_secs(5);
const DOCTOR_PIPE_RECV_TIMEOUT: Duration = Duration::from_millis(500);

static SPILL_FILENAME_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^spill-\d+-[a-z0-9_-]+-[0-9a-f]+\.txt$").ok());
static STAGING_DIR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^staging-\d+-\d+$").ok());
static HOST_OVERRIDE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:cli|desktop|app|antigravity|ide|unknown)(?:[@\-/\s]v?\d+\.\d+\.\d+(?:\.\d+)?(?:-[0-9A-Za-z.-]+)?)?$").ok()
});
static SAFE_TRIGGER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,24}$").ok());

/// Options controlling `doctor` / `status` checks and formatting.
#[derive(Debug, Clone)]
pub struct DoctorOptions {
    pub check_isolated: bool,
    pub allow_linked_isolated: bool,
    pub check_storage: bool,
    pub check_hygiene: bool,
    pub workspace_dir: PathBuf,
    pub bin_shim_dir: String,
    pub check_bin_shims: bool,
    pub skip_bin_shims: bool,
    pub json: bool,
}

impl Default for DoctorOptions {
    fn default() -> Self {
        Self {
            check_isolated: false,
            allow_linked_isolated: false,
            check_storage: false,
            check_hygiene: false,
            workspace_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            bin_shim_dir: String::new(),
            check_bin_shims: false,
            skip_bin_shims: false,
            json: false,
        }
    }
}

/// Structured result of running `doctor` / `status`.
#[derive(Debug, Clone)]
pub struct DoctorOutcome {
    pub ok: bool,
    pub report: Map<String, Value>,
}

/// An isolated Antigravity / T3 Code ACP / `GEMINI_HOME` plugin profile.
#[derive(Debug, Clone)]
pub struct IsolatedProfile {
    pub gemini_root: PathBuf,
    pub plugin_dir: PathBuf,
    pub label: String,
}

#[derive(Debug, Clone)]
struct AgyProbe {
    available: bool,
    version: Option<String>,
}

#[derive(Debug, Clone)]
struct McpSmokeResult {
    tools: Vec<String>,
    apply_edits_schema_type: String,
}

fn probe_agy_cli() -> AgyProbe {
    let Ok(out) = Command::new("agy")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
    else {
        return AgyProbe {
            available: false,
            version: None,
        };
    };
    if !out.status.success() {
        return AgyProbe {
            available: false,
            version: None,
        };
    }
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    AgyProbe {
        available: true,
        version: extract_semver_from_label(&text),
    }
}

fn spawn_bounded_pipe_reader<R: Read + Send + 'static>(pipe: R) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.take(MAX_DOCTOR_PIPE_BYTES).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    rx
}

fn expand_plugin_root_placeholder(raw: &str, target_dir: &Path) -> String {
    let target_str = target_dir.to_string_lossy();
    raw.replace("${PLUGIN_ROOT}", &target_str)
}

fn verify_mcp_binary_live(executable: &Path, args: &[String]) -> Result<McpSmokeResult, String> {
    let mut child = Command::new(executable)
        .args(args)
        .env_remove("AGY_FAST_TOOLS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn {}: {e}", executable.display()))?;

    let stdout_rx = child.stdout.take().map(spawn_bounded_pipe_reader);
    let stderr_rx = child.stderr.take().map(spawn_bounded_pipe_reader);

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
    }

    let deadline = Instant::now() + DOCTOR_LIVE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(String::from("MCP server smoke test timed out after 5s"));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Failed waiting for MCP server: {e}"));
            }
        }
    };

    let stdout_bytes = stdout_rx
        .and_then(|rx| rx.recv_timeout(DOCTOR_PIPE_RECV_TIMEOUT).ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_rx
        .and_then(|rx| rx.recv_timeout(DOCTOR_PIPE_RECV_TIMEOUT).ok())
        .unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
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
    let init_resp: Value = serde_json::from_str(lines.first().copied().unwrap_or(""))
        .map_err(|e| format!("Invalid MCP initialize JSON: {e}"))?;
    let list_resp: Value = serde_json::from_str(lines.get(1).copied().unwrap_or(""))
        .map_err(|e| format!("Invalid MCP tools/list JSON: {e}"))?;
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

fn verify_session_start_hook_live(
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

    let stdout_rx = child.stdout.take().map(spawn_bounded_pipe_reader);
    let stderr_rx = child.stderr.take().map(spawn_bounded_pipe_reader);

    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{{}}");
    }

    let deadline = Instant::now() + DOCTOR_LIVE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(String::from("SessionStart hook timed out after 5s"));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Failed waiting for SessionStart hook: {e}"));
            }
        }
    };

    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let stdout_bytes = stdout_rx
        .and_then(|rx| rx.recv_timeout(DOCTOR_PIPE_RECV_TIMEOUT).ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_rx
        .and_then(|rx| rx.recv_timeout(DOCTOR_PIPE_RECV_TIMEOUT).ok())
        .unwrap_or_default();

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
    let mcp_exists = path_exists(&native_binary_path(&isolated.plugin_dir));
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

pub fn inspect_spill_cache() -> Value {
    let paths = config::resolve_spill_cache_paths();
    let raw_env = std::env::var("AGY_FAST_SPILL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let custom_cache = std::env::var("AGY_FAST_CACHE_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let gemini_home = std::env::var("GEMINI_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut enabled = true;
    let mut source = "default";
    let mut env_value: Option<String> = None;
    let mut file_count: usize = 0;
    let mut total_bytes: u64 = 0;
    let mut expired_count: usize = 0;
    let mut orphaned_staging: usize = 0;
    let mut truncated_scan = false;
    let mut unsafe_path = false;

    let primary_check = match &paths {
        Some(p) => {
            let parent_strict = p
                .strict_dirs
                .get(..p.strict_dirs.len().saturating_sub(1))
                .unwrap_or(&[]);
            config::verify_safe_cache_dir(&p.cache_dir, parent_strict)
        }
        None => config::SafeCacheDirCheck {
            safe_dir: None,
            unsafe_path: false,
        },
    };
    if primary_check.unsafe_path {
        unsafe_path = true;
    }

    let updater_cache_dir = config::get_updater_cache_dir();
    let same_as_primary = paths
        .as_ref()
        .is_some_and(|p| to_compare_path(&updater_cache_dir) == to_compare_path(&p.cache_dir));
    let updater_check = if same_as_primary {
        primary_check.clone()
    } else {
        let owned = if custom_cache.is_some() {
            vec![updater_cache_dir.clone()]
        } else {
            let mut v = Vec::new();
            if let Some(p) = updater_cache_dir.parent() {
                v.push(p.to_path_buf());
            }
            v.push(updater_cache_dir.clone());
            v
        };
        let chk = config::verify_safe_cache_dir(&updater_cache_dir, &owned);
        if chk.unsafe_path {
            unsafe_path = true;
        }
        chk
    };

    if let Some(ref raw) = raw_env {
        enabled = !matches!(
            raw.to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        );
        source = "env";
        env_value = Some(raw.clone());
    } else {
        let primary_val = primary_check
            .safe_dir
            .as_deref()
            .and_then(|d| config::read_safe_cache_config_json(d, false).ok().flatten())
            .and_then(|c| c.get("spill").and_then(config::parse_spill_value));
        if let Some(val) = primary_val {
            enabled = val;
            source = "config";
        } else if custom_cache.is_none()
            && gemini_home.is_some()
            && let Some(ref udir) = updater_check.safe_dir
        {
            let same_real = primary_check
                .safe_dir
                .as_ref()
                .is_some_and(|pdir| to_compare_path(udir) == to_compare_path(pdir));
            if !same_real
                && let Some(val) = config::read_safe_cache_config_json(udir, false)
                    .ok()
                    .flatten()
                    .and_then(|c| c.get("spill").and_then(config::parse_spill_value))
            {
                enabled = val;
                source = "config";
            }
        }
    }

    let mut seen_staging = HashSet::new();
    for dir in [&updater_check.safe_dir, &primary_check.safe_dir]
        .into_iter()
        .flatten()
    {
        if !seen_staging.insert(to_compare_path(dir)) {
            continue;
        }
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten().take(SPILL_SCAN_MAX_ENTRIES) {
                let name = entry.file_name().to_string_lossy().into_owned();
                if STAGING_DIR_RE.as_ref().is_some_and(|re| re.is_match(&name))
                    && let Some(st) = lstat_safe(&dir.join(&name))
                    && is_safe_owned_entry(&st, "dir")
                {
                    orphaned_staging += 1;
                }
            }
        }
    }

    if let Some(ref safe_dir) = primary_check.safe_dir {
        let spill_dir_path = safe_dir.join("spills");
        if let Some(spill_st) = lstat_safe(&spill_dir_path) {
            if !is_safe_owned_entry(&spill_st, "dir") {
                unsafe_path = true;
            } else if let Ok(real_spill) = fs::canonicalize(&spill_dir_path) {
                let parent_ok = real_spill
                    .parent()
                    .is_some_and(|p| to_compare_path(p) == to_compare_path(safe_dir));
                let name_ok =
                    real_spill.file_name().and_then(std::ffi::OsStr::to_str) == Some("spills");
                if !parent_ok || !name_ok {
                    unsafe_path = true;
                } else if let Ok(entries_iter) = fs::read_dir(&real_spill) {
                    let entries: Vec<String> = entries_iter
                        .flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect();
                    if entries.len() > SPILL_SCAN_MAX_ENTRIES {
                        truncated_scan = true;
                    }
                    let now_ms = u64::try_from(now_epoch_ms()).unwrap_or(u64::MAX);
                    let cutoff_ms = now_ms.saturating_sub(SPILL_TTL_MS);
                    for name in entries.into_iter().take(SPILL_SCAN_MAX_ENTRIES) {
                        if !SPILL_FILENAME_RE
                            .as_ref()
                            .is_some_and(|re| re.is_match(&name))
                        {
                            continue;
                        }
                        let Some(st) = lstat_safe(&real_spill.join(&name)) else {
                            continue;
                        };
                        if st.file_type().is_symlink() || !st.is_file() {
                            continue;
                        }
                        file_count += 1;
                        total_bytes = total_bytes.saturating_add(st.len());
                        let mtime_ms = st
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                        if mtime_ms < cutoff_ms {
                            expired_count += 1;
                        }
                    }
                }
            }
        }
    }

    let mut out = Map::new();
    out.insert(String::from("enabled"), Value::Bool(enabled));
    out.insert(String::from("source"), Value::String(source.to_string()));
    out.insert(
        String::from("envValue"),
        env_value.map_or(Value::Null, Value::String),
    );
    if raw_env.is_some() {
        out.insert(
            String::from("envOverride"),
            Value::String(String::from("AGY_FAST_SPILL")),
        );
    }
    out.insert(
        String::from("cacheDir"),
        paths.as_ref().map_or(Value::Null, |p| {
            Value::String(p.cache_dir.to_string_lossy().into_owned())
        }),
    );
    out.insert(
        String::from("spillDir"),
        paths.as_ref().map_or(Value::Null, |p| {
            Value::String(p.spill_dir.to_string_lossy().into_owned())
        }),
    );
    out.insert(String::from("fileCount"), json!(file_count));
    out.insert(String::from("totalBytes"), json!(total_bytes));
    out.insert(String::from("expiredCount"), json!(expired_count));
    out.insert(
        String::from("orphanedStagingCount"),
        json!(orphaned_staging),
    );
    out.insert(String::from("truncatedScan"), Value::Bool(truncated_scan));
    out.insert(String::from("unsafePath"), Value::Bool(unsafe_path));
    Value::Object(out)
}

fn format_local_rule_status_tag(item: &Value) -> String {
    if item
        .get("hasAlwaysOnFrontmatter")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return String::new();
    }
    let has_fm = item
        .get("hasFrontmatter")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let trigger = item.get("trigger").and_then(Value::as_str);
    if !has_fm || trigger.is_none() {
        return String::from(", missing frontmatter");
    }
    let trig = trigger.unwrap_or("");
    let safe_trig = if SAFE_TRIGGER_RE.as_ref().is_some_and(|re| re.is_match(trig)) {
        trig
    } else {
        "non-always_on"
    };
    if item
        .get("hasInvalidTrigger")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        format!(", invalid trigger: {safe_trig}")
    } else {
        format!(", trigger: {safe_trig}")
    }
}

fn print_local_rules_summary(lr: &Value) {
    let files = lr.get("files").and_then(Value::as_array);
    let skipped = lr.get("skipped").and_then(Value::as_array);
    let file_len = files.map_or(0, Vec::len);
    let skip_len = skipped.map_or(0, Vec::len);
    if file_len == 0 && skip_len == 0 {
        return;
    }
    let skipped_list = skipped.map_or_else(String::new, |arr| {
        let head: Vec<String> = arr
            .iter()
            .take(3)
            .map(|s| {
                format!(
                    "rules/{}: {}",
                    s.get("name").and_then(Value::as_str).unwrap_or(""),
                    s.get("reason").and_then(Value::as_str).unwrap_or("")
                )
            })
            .collect();
        if arr.len() > 3 {
            format!("{}, +{} more", head.join(", "), arr.len() - 3)
        } else {
            head.join(", ")
        }
    });
    let skipped_part = if skip_len > 0 {
        format!("; {skip_len} skipped ({skipped_list})")
    } else {
        String::new()
    };
    let scan_cap_note = if lr
        .get("truncatedScan")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        format!("; scan cap {MAX_INSPECTED_LOCAL_RULE_FILES} reached")
    } else {
        String::new()
    };

    if file_len == 1
        && let Some(f) = files.and_then(|a| a.first())
    {
        let name = f.get("name").and_then(Value::as_str).unwrap_or("");
        let bytes = f.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        let tok = f
            .get("estimatedTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let tag = format_local_rule_status_tag(f);
        println!(
            "  - Local rules : 1 file (rules/{name}: {}, ~{tok} est. tokens/turn{tag}{skipped_part}{scan_cap_note})",
            format_byte_size(bytes)
        );
    } else if file_len > 1
        && let Some(arr) = files
    {
        let preview: Vec<String> = arr
            .iter()
            .take(4)
            .map(|f| {
                let name = f.get("name").and_then(Value::as_str).unwrap_or("");
                let bytes = f.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                let tok = f
                    .get("estimatedTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                format!(
                    "rules/{name} ({}, ~{tok} tok{})",
                    format_byte_size(bytes),
                    format_local_rule_status_tag(f)
                )
            })
            .collect();
        let more = if arr.len() > 4 {
            format!("; +{} more", arr.len() - 4)
        } else {
            String::new()
        };
        let total_b = lr.get("totalBytes").and_then(Value::as_u64).unwrap_or(0);
        let total_t = lr
            .get("totalEstimatedTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        println!(
            "  - Local rules : {file_len} files ({}, ~{total_t} est. tokens/turn: {}{more}{skipped_part}{scan_cap_note})",
            format_byte_size(total_b),
            preview.join("; ")
        );
    } else {
        println!(
            "  - Local rules : 0 readable ({skip_len} skipped: {skipped_list}{scan_cap_note})"
        );
    }

    if let Some(arr) = lr.get("missingFrontmatter").and_then(Value::as_array)
        && !arr.is_empty()
    {
        let names: Vec<String> = arr
            .iter()
            .take(4)
            .map(|f| {
                format!(
                    "rules/{}",
                    f.get("name").and_then(Value::as_str).unwrap_or("")
                )
            })
            .collect();
        println!(
            "      Warning: missing YAML frontmatter (`trigger: always_on`) in {}; Antigravity requires frontmatter to load and validate custom rules.",
            names.join(", ")
        );
    }
    if let Some(arr) = lr.get("invalidTrigger").and_then(Value::as_array)
        && !arr.is_empty()
    {
        let names: Vec<String> = arr
            .iter()
            .take(4)
            .map(|f| {
                let name = f.get("name").and_then(Value::as_str).unwrap_or("");
                let trig = f.get("trigger").and_then(Value::as_str).unwrap_or("");
                let safe = if SAFE_TRIGGER_RE.as_ref().is_some_and(|re| re.is_match(trig)) {
                    trig
                } else {
                    "invalid"
                };
                format!("rules/{name} ({safe})")
            })
            .collect();
        println!(
            "      Warning: invalid YAML frontmatter trigger in {} (expected: always_on | model_decision | glob | manual); Antigravity rejects invalid triggers.",
            names.join(", ")
        );
    }
    if let Some(arr) = lr.get("oversized").and_then(Value::as_array)
        && !arr.is_empty()
    {
        let items: Vec<String> = arr
            .iter()
            .take(4)
            .map(|f| {
                let name = f.get("name").and_then(Value::as_str).unwrap_or("");
                let b = f.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                let tb = f.get("truncatedBytes").and_then(Value::as_u64).unwrap_or(0);
                format!(
                    "rules/{name} ({}, -{} truncated)",
                    format_byte_size(b),
                    format_byte_size(tb)
                )
            })
            .collect();
        println!(
            "      Warning: >24,000 B silent truncation cap (Desktop v2.34-v2.36 / CLI v1.5.x): {}",
            items.join("; ")
        );
    } else if let Some(arr) = lr.get("nearCap").and_then(Value::as_array)
        && !arr.is_empty()
    {
        let items: Vec<String> = arr
            .iter()
            .take(4)
            .map(|f| {
                let name = f.get("name").and_then(Value::as_str).unwrap_or("");
                let b = f.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                format!("rules/{name} ({})", format_byte_size(b))
            })
            .collect();
        println!(
            "      Notice: near 24,000 B rule cap (Desktop v2.34-v2.36 / CLI v1.5.x): {}",
            items.join("; ")
        );
    }
    let active_b = lr.get("activeBytes").and_then(Value::as_u64).unwrap_or(0);
    let active_t = usize::try_from(
        lr.get("activeEstimatedTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    )
    .unwrap_or(usize::MAX);
    if active_b >= LOCAL_RULE_OVERHEAD_WARN_BYTES || active_t >= LOCAL_RULE_OVERHEAD_WARN_TOKENS {
        println!(
            "      Tip: active rules/*.local.md overrides add ~{active_t} est. tokens ({}) every turn on top of rules/AGENTS.md and persist across updates; periodically prune rules already covered by upstream rules/AGENTS.md.",
            format_byte_size(active_b)
        );
    }
}

pub(crate) fn run_doctor(
    target_dir: &Path,
    quiet: bool,
    opts: &DoctorOptions,
) -> Result<DoctorOutcome, String> {
    let emit_json = opts.json;
    let print_text = !quiet && !emit_json;
    let raw_env_path = std::env::var("PATH").unwrap_or_default();
    let empty_path_isolation = raw_env_path.trim().is_empty();
    let explicit_rg_raw = std::env::var("AGY_FAST_RG_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let explicit_rg =
        if !explicit_rg_raw.is_empty() && is_executable_file(Path::new(&explicit_rg_raw)) {
            Some(resolve_path(&explicit_rg_raw, None))
        } else {
            None
        };
    let has_path_rg =
        explicit_rg_raw.is_empty() && !empty_path_isolation && has_command("rg", &["--version"]);
    let has_rg = explicit_rg.is_some() || has_path_rg;
    let agy_probe = if empty_path_isolation {
        AgyProbe {
            available: false,
            version: None,
        }
    } else {
        probe_agy_cli()
    };
    let target_str = target_dir.to_string_lossy().into_owned();
    let dst_lstat = lstat_safe(target_dir);

    let mut report = Map::new();
    report.insert(String::from("ok"), Value::Bool(false));
    report.insert(
        String::from("nodeVersion"),
        Value::String(format!("rust-{INSTALLER_VERSION}")),
    );
    report.insert(String::from("ripgrep"), Value::Bool(has_rg));
    report.insert(String::from("agyCli"), Value::Bool(agy_probe.available));
    report.insert(
        String::from("agyCliVersion"),
        agy_probe.version.clone().map_or(Value::Null, Value::String),
    );
    report.insert(String::from("targetDir"), Value::String(target_str.clone()));
    report.insert(String::from("installed"), Value::Bool(dst_lstat.is_some()));
    report.insert(String::from("brokenSymlink"), Value::Bool(false));
    report.insert(String::from("notDirectory"), Value::Bool(false));
    report.insert(String::from("error"), Value::Null);
    report.insert(String::from("mcpError"), Value::Null);
    report.insert(String::from("hookError"), Value::Null);
    report.insert(String::from("version"), Value::Null);
    report.insert(String::from("nodeCommand"), Value::Null);
    report.insert(String::from("mcpTools"), Value::Array(Vec::new()));
    report.insert(String::from("hookLatencyMs"), Value::Null);
    report.insert(String::from("hookBytes"), Value::Null);
    report.insert(String::from("toolLoading"), Value::Null);
    report.insert(String::from("toolProfile"), Value::Null);
    report.insert(String::from("rulesProfile"), Value::Null);
    report.insert(String::from("hostCompat"), Value::Null);
    report.insert(String::from("updater"), Value::Null);
    report.insert(String::from("agyValidated"), Value::Null);
    report.insert(String::from("isolatedProfiles"), Value::Array(Vec::new()));
    report.insert(String::from("binShims"), Value::Array(Vec::new()));
    report.insert(String::from("spillCache"), Value::Null);
    report.insert(String::from("swarmRules"), Value::Null);
    report.insert(String::from("localStorage"), Value::Null);
    report.insert(String::from("hostHygiene"), Value::Null);
    report.insert(String::from("localRules"), Value::Null);

    let emit_if_json = |rep: &Map<String, Value>| -> Result<(), String> {
        if emit_json {
            let s = serde_json::to_string_pretty(&Value::Object(rep.clone()))
                .map_err(|e| format!("Failed to serialize doctor JSON: {e}"))?;
            println!("{s}");
        }
        Ok(())
    };

    let Some(lstat) = dst_lstat else {
        if emit_json {
            emit_if_json(&report)?;
        } else if print_text {
            println!("agy-fast is not installed at: {target_str}");
        }
        return Ok(DoctorOutcome { ok: false, report });
    };

    let dst_meta = match fs::metadata(target_dir) {
        Ok(m) => m,
        Err(err) => {
            let msg = if lstat.file_type().is_symlink() {
                report.insert(String::from("brokenSymlink"), Value::Bool(true));
                match fs::read_link(target_dir) {
                    Ok(link) => format!(
                        "Broken symlink at {target_str} -> {} ({})",
                        link.display(),
                        err
                    ),
                    Err(_) => format!("Broken symlink at {target_str} ({err})"),
                }
            } else {
                format!("Cannot access {target_str}: {err}")
            };
            report.insert(String::from("error"), Value::String(msg.clone()));
            if emit_json {
                emit_if_json(&report)?;
            } else if print_text {
                println!("agy-fast installation is broken at: {target_str}");
                println!("  - Error       : {msg}");
            }
            return Ok(DoctorOutcome { ok: false, report });
        }
    };

    if !dst_meta.is_dir() {
        let msg = format!("Plugin path is not a directory: {target_str}");
        report.insert(String::from("notDirectory"), Value::Bool(true));
        report.insert(String::from("error"), Value::String(msg.clone()));
        if emit_json {
            emit_if_json(&report)?;
        } else if print_text {
            println!("agy-fast installation is invalid at: {target_str}");
            println!("  - Error       : {msg}");
        }
        return Ok(DoctorOutcome { ok: false, report });
    }

    let native_bin = native_binary_path(target_dir);
    let installed_mcp_cfg = config::read_json_safe(&target_dir.join("mcp_config.json"));
    let installed_hooks_cfg = config::read_json_safe(&target_dir.join("hooks.json"));
    let configured_mcp_cmd = installed_mcp_cfg
        .as_ref()
        .and_then(|c| c.get("mcpServers"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("fast"))
        .and_then(Value::as_object)
        .and_then(|f| f.get("command"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let is_explicit_cmd = !configured_mcp_cmd.is_empty() && configured_mcp_cmd != "node";
    let is_native_install =
        is_native_rust_plugin_install(target_dir) || is_native_mcp_command(configured_mcp_cmd);
    let extracted = mcp_config::extract_configured_mcp_tools(installed_mcp_cfg.as_ref());
    let mut live_args: Vec<String> = extracted
        .mcp_raw_args
        .iter()
        .map(|a| expand_plugin_root_placeholder(a, target_dir))
        .collect();
    let has_tools_arg = extracted
        .mcp_raw_args
        .iter()
        .any(|a| a == "--tools" || a.starts_with("--tools="));
    if !has_tools_arg && !extracted.mcp_server_args.is_empty() {
        live_args.extend(extracted.mcp_server_args.iter().cloned());
    }
    let mcp_config_tools: Vec<String> = extracted.configured_tools.clone().unwrap_or_else(|| {
        EXPECTED_MCP_TOOLS
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    });
    let installed_profile =
        mcp_config::infer_tool_profile_from_list(extracted.configured_tools.as_deref());

    let mut mcp_error: Option<String> = None;
    let mut mcp_tools_found: Vec<String> = Vec::new();
    let mut edits_schema_type = String::from("unknown");
    let mut resolved_native_exe: Option<PathBuf> = None;
    if is_native_install {
        let candidate: std::borrow::Cow<'_, Path> = if is_explicit_cmd {
            let expanded = expand_plugin_root_placeholder(configured_mcp_cmd, target_dir);
            let p = PathBuf::from(&expanded);
            if !configured_mcp_cmd.contains(['/', '\\']) && is_executable_file(&native_bin) {
                std::borrow::Cow::Borrowed(native_bin.as_path())
            } else {
                std::borrow::Cow::Owned(p)
            }
        } else {
            std::borrow::Cow::Borrowed(native_bin.as_path())
        };
        if is_executable_file(&candidate) {
            if is_native_mcp_command(&candidate.to_string_lossy()) {
                resolved_native_exe = Some(candidate.as_ref().to_path_buf());
            }
            match verify_mcp_binary_live(&candidate, &live_args) {
                Ok(res) => {
                    mcp_tools_found = res.tools;
                    edits_schema_type = res.apply_edits_schema_type;
                }
                Err(e) => mcp_error = Some(e),
            }
        } else {
            mcp_error = Some(format!(
                "Configured MCP executable not found or not executable: {}",
                candidate.display()
            ));
        }
    } else if is_explicit_cmd {
        let expanded = expand_plugin_root_placeholder(configured_mcp_cmd, target_dir);
        let cmd_path = Path::new(&expanded);
        if is_executable_file(cmd_path) {
            match verify_mcp_binary_live(cmd_path, &live_args) {
                Ok(res) => {
                    mcp_tools_found = res.tools;
                    edits_schema_type = res.apply_edits_schema_type;
                }
                Err(e) => mcp_error = Some(e),
            }
        } else {
            mcp_error = Some(format!(
                "Configured MCP executable not found or not executable: {configured_mcp_cmd}"
            ));
        }
    } else if is_executable_file(&native_bin) {
        resolved_native_exe = Some(native_bin.clone());
        match verify_mcp_binary_live(&native_bin, &live_args) {
            Ok(res) => {
                mcp_tools_found = res.tools;
                edits_schema_type = res.apply_edits_schema_type;
            }
            Err(e) => mcp_error = Some(e),
        }
    } else if configured_mcp_cmd == "node"
        && live_args.first().is_some_and(|a| Path::new(a).is_file())
    {
        mcp_tools_found.clone_from(&mcp_config_tools);
        edits_schema_type = if mcp_tools_found.iter().any(|t| t == "apply_edits") {
            String::from("array")
        } else {
            String::from("disabled")
        };
    } else {
        mcp_error = Some(format!(
            "Missing MCP server executable: {}",
            native_bin.display()
        ));
    }

    let mut hook_error: Option<String> = None;
    let mut hook_node_missing = String::new();
    let mut hook_bytes: usize = 0;
    let mut hook_latency_ms: Option<u64> = None;
    let hook_cmd = installed_hooks_cfg
        .as_ref()
        .and_then(|c| c.get("agy-fast-snapshot"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("SessionStart"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_object)
        .and_then(|o| o.get("command"))
        .and_then(Value::as_str);
    let pinned_hook_node = hook_cmd.and_then(mcp_config::extract_pinned_hook_node_path);
    let native_hook_exe = resolved_native_exe
        .or_else(|| is_executable_file(&native_bin).then_some(native_bin.clone()));
    if let Some(ref hook_exe) = native_hook_exe {
        match verify_session_start_hook_live(hook_exe, target_dir, &opts.workspace_dir) {
            Ok((ms, bytes)) => {
                hook_latency_ms = Some(ms);
                hook_bytes = bytes;
            }
            Err(e) => hook_error = Some(e),
        }
    } else if let Some(cmd_str) = hook_cmd {
        if let Some(ref pinned) = pinned_hook_node
            && !is_executable_file(Path::new(pinned))
        {
            if cfg!(windows) {
                hook_error = Some(format!(
                    "Configured SessionStart executable not found or not executable: {pinned}"
                ));
            } else {
                hook_node_missing.clone_from(pinned);
                hook_bytes = cmd_str.len().max(1);
            }
        } else {
            hook_bytes = cmd_str.len().max(1);
        }
    } else {
        hook_error = Some(format!(
            "Missing SessionStart hook configuration or executable: {}",
            native_bin.display()
        ));
    }

    let mut agy_validated: Option<bool> = None;
    let mut agy_validate_output = String::new();
    if agy_probe.available {
        match Command::new("agy")
            .args(["plugin", "validate", "--strict", &target_str])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        {
            Ok(out) => {
                agy_validated = Some(out.status.success());
                let parts = [
                    String::from_utf8_lossy(&out.stdout).trim().to_string(),
                    String::from_utf8_lossy(&out.stderr).trim().to_string(),
                ];
                agy_validate_output = parts
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            Err(e) => {
                agy_validated = Some(false);
                agy_validate_output = e.to_string();
            }
        }
    }

    let manifest = config::read_json_safe(&target_dir.join("plugin.json"));
    let installed_version = manifest
        .as_ref()
        .and_then(|m| m.get("version"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let cache_dir = config::get_updater_cache_dir();
    let state_path = config::get_updater_state_path(Some(target_dir));
    let updater_cfg = config::read_json_safe(&cache_dir.join("config.json")).unwrap_or_default();
    let updater_state = config::read_json_safe(&state_path).unwrap_or_default();
    let cfg_res = config::resolve_effective_config(&updater_cfg);
    let eff = &cfg_res.effective;
    let saved = &cfg_res.saved;
    let env_ov = &cfg_res.env_overrides;

    let eff_auto = eff
        .get("autoUpdate")
        .and_then(Value::as_str)
        .unwrap_or("notify");
    let eff_channel = eff
        .get("channel")
        .and_then(Value::as_str)
        .unwrap_or("release");
    let eff_repo = eff
        .get("repoUrl")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_REPO_URL);
    let eff_edits = eff
        .get("editsFormat")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let eff_loading = eff
        .get("toolLoading")
        .and_then(Value::as_str)
        .unwrap_or("eager");
    let eff_profile = eff
        .get("toolProfile")
        .and_then(Value::as_str)
        .unwrap_or("full");
    let eff_rules = eff
        .get("rulesProfile")
        .and_then(Value::as_str)
        .unwrap_or("default");

    let installed_rules_content = read_file_nofollow_bounded_string(
        &target_dir.join("rules").join("AGENTS.md"),
        MAX_CONFIG_FILE_BYTES,
        false,
    )
    .ok();
    let installed_rules_profile =
        detect_installed_rules_profile(installed_rules_content.as_deref()).as_str();
    let installed_rules_bytes = installed_rules_content
        .as_ref()
        .map_or(0u64, |s| s.len() as u64);
    let installed_rules_tokens = installed_rules_content
        .as_deref()
        .map_or(0, rules::estimate_rule_tokens);
    let rules_mismatch = installed_rules_content.is_some() && installed_rules_profile != eff_rules;

    let eff_profile_tools = tool_profile_tools_or_default(eff_profile);
    let installed_tools_map = installed_mcp_cfg
        .as_ref()
        .and_then(|c| c.get("mcpServers"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("fast"))
        .and_then(Value::as_object)
        .and_then(|f| f.get("tools"))
        .and_then(Value::as_object);
    let is_eager = |name: &str| -> bool {
        installed_tools_map
            .and_then(|m| m.get(name))
            .and_then(Value::as_object)
            .and_then(|o| o.get("eager"))
            .and_then(Value::as_bool)
            == Some(true)
    };
    let eager_count = mcp_config_tools.iter().filter(|t| is_eager(t)).count();
    let extra_eager = EXPECTED_MCP_TOOLS
        .iter()
        .filter(|t| !mcp_config_tools.iter().any(|c| c == *t) && is_eager(t))
        .count();
    let total_eager = eager_count + extra_eager;
    let tool_loading_mismatch = (eff_loading == "lazy" && total_eager > 0)
        || (eff_loading == "eager" && eager_count < mcp_config_tools.len());
    let profile_mismatch = !mcp_config::same_tool_set(&mcp_config_tools, eff_profile_tools)
        || (mcp_error.is_none() && !mcp_config::same_tool_set(&mcp_tools_found, eff_profile_tools));

    let raw_host_override = std::env::var("AGY_FAST_HOST")
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let valid_host_override = if HOST_OVERRIDE_RE
        .as_ref()
        .is_some_and(|re| re.is_match(&raw_host_override))
    {
        raw_host_override.as_str()
    } else {
        ""
    };
    let raw_ls_version = std::env::var("ANTIGRAVITY_LS_VERSION")
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let host_env_label = if !valid_host_override.is_empty() {
        valid_host_override
    } else if !raw_ls_version.is_empty() {
        raw_ls_version.as_str()
    } else {
        "auto"
    };

    let isolated_profiles: Vec<Value> = if opts.check_isolated {
        discover_isolated_plugin_dirs(target_dir)
            .iter()
            .map(inspect_isolated_plugin_dir)
            .collect()
    } else {
        Vec::new()
    };

    let gemini_root_dir = std::env::var("GEMINI_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map_or_else(
            || config::get_home_dir().join(".gemini"),
            |gh| resolve_path(&gh, None),
        );
    let has_acp_surface = isolated_profiles.iter().any(|iso| {
        iso.get("label")
            .and_then(Value::as_str)
            .is_some_and(|l| l.to_ascii_lowercase().contains("acp"))
            || iso
                .get("pluginDir")
                .and_then(Value::as_str)
                .is_some_and(|p| p.to_ascii_lowercase().contains("antigravity-acp"))
    }) || std::env::var("ANTIGRAVITY_APP_DATA_DIR").is_ok_and(|v| {
        v.trim()
            .trim_end_matches(['/', '\\'])
            .to_ascii_lowercase()
            .ends_with("antigravity-acp")
    }) || host_env_label.to_ascii_lowercase().contains("acp")
        || (opts.check_isolated && is_dir_safe(&gemini_root_dir.join("antigravity-acp")));

    let detected_cli_semver = if valid_host_override.is_empty() {
        agy_probe.version.clone()
    } else {
        let lower = valid_host_override.to_ascii_lowercase();
        if lower.starts_with("cli") || lower.starts_with("acp") {
            extract_semver_from_label(valid_host_override)
        } else {
            None
        }
    };
    let acp_eager_risk = total_eager > 0
        && has_acp_surface
        && detected_cli_semver
            .as_deref()
            .is_none_or(|v| compare_semver_simple(v, "1.5.25").is_some_and(|c| c >= 0));

    let avail_ver = updater_state
        .get("availableVersion")
        .and_then(Value::as_str);
    let skip_ver = updater_state.get("skippedVersion").and_then(Value::as_str);
    let avail_cmp = avail_ver.and_then(|v| compare_semver_simple(v, installed_version));
    let has_fresh_semver = avail_ver.is_some() && avail_cmp.is_none_or(|c| c > 0);
    let skip_cmp = skip_ver.and_then(|v| compare_semver_simple(v, installed_version));
    let has_active_skip = skip_ver.is_some() && skip_cmp.is_none_or(|c| c > 0);
    let avail_commit = updater_state.get("availableCommit").and_then(Value::as_str);
    let last_commit = updater_state
        .get("lastAppliedCommit")
        .and_then(Value::as_str);
    let has_main_update =
        avail_ver.is_none() && avail_commit.is_some() && avail_commit != last_commit;
    let has_unskipped_semver = has_fresh_semver && (!has_active_skip || avail_ver != skip_ver);

    let mut updater_env_ov = Map::new();
    for k in ["autoUpdate", "checkIntervalHours", "channel", "repoUrl"] {
        if let Some(v) = env_ov.get(k) {
            updater_env_ov.insert(k.to_string(), v.clone());
        }
    }

    let spill_cache = inspect_spill_cache();
    let swarm_rules = rules::inspect_swarm_rules_status();
    let local_rules = if opts.check_hygiene {
        Some(rules::inspect_local_rule_files(target_dir))
    } else {
        None
    };

    let missing_tools: Vec<String> = mcp_config_tools
        .iter()
        .filter(|t| !mcp_tools_found.iter().any(|f| f == *t))
        .cloned()
        .collect();
    let unexpected_tools: Vec<String> = mcp_tools_found
        .iter()
        .filter(|t| !mcp_config_tools.iter().any(|c| c == *t))
        .cloned()
        .collect();
    let has_all_tools = missing_tools.is_empty() && unexpected_tools.is_empty();
    let has_broken_isolated = isolated_profiles.iter().any(|iso| {
        let st = iso.get("status").and_then(Value::as_str).unwrap_or("");
        st == "broken" || (st == "unsupported-link" && !opts.allow_linked_isolated)
    });
    let probe_errors: Vec<&str> = [mcp_error.as_deref(), hook_error.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    if !probe_errors.is_empty() {
        report.insert(
            String::from("error"),
            Value::String(probe_errors.join("; ")),
        );
    }
    let ok = mcp_error.is_none()
        && hook_error.is_none()
        && has_all_tools
        && hook_bytes > 0
        && !has_broken_isolated
        && agy_validated.is_none_or(|v| v);

    let mut tl_obj = json!({
        "effective": eff_loading,
        "saved": saved.get("toolLoading").cloned().unwrap_or(Value::Null),
        "eagerCount": eager_count,
        "expectedCount": mcp_config_tools.len(),
        "mismatch": tool_loading_mismatch,
        "acpEagerRisk": acp_eager_risk,
        "profile": eff_profile,
        "installedProfile": installed_profile,
        "profileMismatch": profile_mismatch,
    });
    if let Some(m) = tl_obj.as_object_mut() {
        if let Some(v) = env_ov.get("toolLoading") {
            m.insert(String::from("envOverride"), v.clone());
        }
        if let Some(v) = env_ov.get("toolProfile") {
            m.insert(String::from("profileEnvOverride"), v.clone());
        }
    }

    let mut tool_profile_obj = json!({
        "effective": eff_profile,
        "saved": saved.get("toolProfile").cloned().unwrap_or(Value::Null),
        "installed": installed_profile,
        "expectedTools": eff_profile_tools,
        "configuredTools": mcp_config_tools,
        "mismatch": profile_mismatch,
    });
    if let Some(m) = tool_profile_obj.as_object_mut()
        && let Some(v) = env_ov.get("toolProfile")
    {
        m.insert(String::from("envOverride"), v.clone());
    }

    let mut rp_obj = json!({
        "effective": eff_rules,
        "saved": saved.get("rulesProfile").cloned().unwrap_or(Value::Null),
        "installed": installed_rules_profile,
        "bytes": installed_rules_bytes,
        "estimatedTokens": installed_rules_tokens,
        "mismatch": rules_mismatch,
    });
    if let Some(m) = rp_obj.as_object_mut()
        && let Some(v) = env_ov.get("rulesProfile")
    {
        m.insert(String::from("envOverride"), v.clone());
    }

    let mut hc_obj = json!({
        "editsFormat": eff_edits,
        "activeEditsSchemaType": edits_schema_type,
        "host": host_env_label,
    });
    if let Some(m) = hc_obj.as_object_mut()
        && let Some(v) = env_ov.get("editsFormat")
    {
        m.insert(String::from("envOverride"), v.clone());
    }

    let mut upd_obj = json!({
        "mode": eff_auto,
        "intervalHours": eff.get("checkIntervalHours").cloned().unwrap_or_else(|| json!(4)),
        "channel": eff_channel,
        "repoUrl": eff_repo,
        "isCustomRepo": eff_repo != DEFAULT_REPO_URL,
        "envOverrides": updater_env_ov,
        "lastCheckAt": updater_state.get("lastCheckAt").cloned().unwrap_or(Value::Null),
        "availableVersion": if has_unskipped_semver { avail_ver.map_or(Value::Null, |s| json!(s)) } else { Value::Null },
        "availableRef": if has_main_update { updater_state.get("availableRef").cloned().unwrap_or_else(|| json!("main")) } else { Value::Null },
        "availableCommit": if has_main_update { avail_commit.map_or(Value::Null, |s| json!(s)) } else { Value::Null },
        "availableReleaseUrl": if has_unskipped_semver || has_main_update { updater_state.get("availableReleaseUrl").cloned().unwrap_or(Value::Null) } else { Value::Null },
        "skippedVersion": if has_active_skip { skip_ver.map_or(Value::Null, |s| json!(s)) } else { Value::Null },
        "lastError": updater_state.get("lastError").cloned().unwrap_or(Value::Null),
    });
    if let Some(m) = upd_obj.as_object_mut()
        && let Some(bad) = cfg_res
            .invalid_env_overrides
            .get("repoUrl")
            .and_then(|v| v.get("value"))
    {
        m.insert(String::from("invalidRepoEnv"), bad.clone());
    }

    report.insert(String::from("ok"), Value::Bool(ok));
    report.insert(
        String::from("mcpError"),
        mcp_error.clone().map_or(Value::Null, Value::String),
    );
    report.insert(
        String::from("hookError"),
        hook_error.clone().map_or(Value::Null, Value::String),
    );
    report.insert(
        String::from("version"),
        Value::String(installed_version.to_string()),
    );
    report.insert(
        String::from("nodeCommand"),
        if configured_mcp_cmd.is_empty() {
            Value::Null
        } else {
            Value::String(configured_mcp_cmd.to_string())
        },
    );
    report.insert(String::from("mcpTools"), json!(mcp_tools_found));
    report.insert(
        String::from("hookLatencyMs"),
        hook_latency_ms.map_or(Value::Null, |ms| json!(ms)),
    );
    report.insert(
        String::from("hookBytes"),
        if hook_error.is_some() {
            Value::Null
        } else {
            json!(hook_bytes)
        },
    );
    report.insert(String::from("toolLoading"), tl_obj);
    report.insert(String::from("toolProfile"), tool_profile_obj);
    report.insert(String::from("rulesProfile"), rp_obj);
    report.insert(String::from("hostCompat"), hc_obj);
    report.insert(String::from("updater"), upd_obj);
    report.insert(
        String::from("agyValidated"),
        agy_validated.map_or(Value::Null, Value::Bool),
    );
    if agy_probe.available {
        report.insert(
            String::from("agyValidateOutput"),
            Value::String(agy_validate_output),
        );
    }
    report.insert(
        String::from("isolatedProfiles"),
        Value::Array(isolated_profiles.clone()),
    );
    report.insert(String::from("spillCache"), spill_cache.clone());
    report.insert(String::from("swarmRules"), swarm_rules.clone());
    report.insert(
        String::from("localRules"),
        local_rules.clone().unwrap_or(Value::Null),
    );

    if emit_json {
        emit_if_json(&report)?;
        return Ok(DoctorOutcome { ok, report });
    }
    if !print_text {
        return Ok(DoctorOutcome { ok, report });
    }

    let is_symlink = lstat.file_type().is_symlink();
    let is_git = !is_symlink && path_exists(&target_dir.join(".git"));
    let install_kind = if is_symlink {
        "symlink"
    } else if is_git {
        "git-clone"
    } else {
        "copied"
    };
    let is_non_global = canonicalize_entry_compare_path(target_dir)
        != canonicalize_entry_compare_path(&config::get_global_plugin_dir());

    println!("agy-fast health check:");
    println!("  - Plugin path : {target_str}");
    println!("  - Version     : v{installed_version}");
    println!("  - Runtime     : rust v{INSTALLER_VERSION} (OK)");
    if !configured_mcp_cmd.is_empty() {
        let label = if configured_mcp_cmd == "node" {
            "bare \"node\" (PATH lookup)"
        } else {
            configured_mcp_cmd
        };
        println!("  - MCP command : {label}");
    }
    let rg_label = if let Some(ref p) = explicit_rg {
        format!("available via AGY_FAST_RG_PATH ({})", p.display())
    } else if has_path_rg {
        String::from("available (fast search active)")
    } else {
        String::from("not found (built-in Rust search active)")
    };
    println!("  - ripgrep (rg): {rg_label}");
    if let Some(ref err) = mcp_error {
        println!("  - MCP server  : FAILED ({err})");
    } else if has_all_tools {
        println!(
            "  - MCP server  : OK ({} tools: {})",
            mcp_tools_found.len(),
            mcp_tools_found.join(", ")
        );
    } else {
        let mut parts = Vec::new();
        if !missing_tools.is_empty() {
            parts.push(format!("missing: {}", missing_tools.join(", ")));
        }
        if !unexpected_tools.is_empty() {
            parts.push(format!("unexpected: {}", unexpected_tools.join(", ")));
        }
        parts.push(format!(
            "found: {}",
            if mcp_tools_found.is_empty() {
                String::from("none")
            } else {
                mcp_tools_found.join(", ")
            }
        ));
        println!("  - MCP server  : FAILED ({})", parts.join("; "));
    }
    println!(
        "  - Tool loading: {eff_loading} ({eager_count}/{} tools eager in mcp_config.json)",
        mcp_config_tools.len()
    );
    if tool_loading_mismatch {
        println!(
            "      Hint: toolLoading='{eff_loading}' differs from mcp_config.json ({install_kind} install)."
        );
    }
    if acp_eager_risk && !tool_loading_mismatch {
        println!(
            "      Warning: Antigravity ACP (1.5.25+) may fail to load eager MCP tools; switch to --tool-loading lazy if affected."
        );
    }
    let rules_mismatch_tag = if rules_mismatch {
        format!(" [configured: {eff_rules}]")
    } else {
        String::new()
    };
    let rules_env_tag = env_ov
        .get("rulesProfile")
        .and_then(Value::as_str)
        .map_or_else(String::new, |v| format!(" [env: {v}]"));
    println!(
        "  - Rules       : {installed_rules_profile} ({}, ~{installed_rules_tokens} est. tokens){rules_mismatch_tag}{rules_env_tag}",
        format_byte_size(installed_rules_bytes)
    );
    println!(
        "  - Host compat : editsFormat={eff_edits} (active edits schema: {edits_schema_type}; host={host_env_label})"
    );
    if let Some(ref err) = hook_error {
        println!("  - SessionStart: FAILED ({err})");
    } else {
        let latency_disp =
            hook_latency_ms.map_or_else(|| String::from("n/a"), |ms| format!("{ms}ms"));
        println!(
            "  - SessionStart: {} ({latency_disp}, {hook_bytes} bytes)",
            if hook_bytes > 0 {
                "OK"
            } else {
                "EMPTY (FAILED)"
            }
        );
    }
    if !hook_node_missing.is_empty() {
        println!(
            "      Hint: SessionStart hooks.json pins missing executable '{hook_node_missing}'."
        );
    }

    let sc_enabled = spill_cache
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let sc_count = spill_cache
        .get("fileCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let sc_bytes = spill_cache
        .get("totalBytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let sc_source = spill_cache
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let mut sc_parts = Vec::new();
    if sc_source == "config" && !sc_enabled {
        sc_parts.push(String::from("config.json"));
    }
    if sc_count > 0 {
        let word = if sc_count == 1 { "file" } else { "files" };
        sc_parts.push(format!("{sc_count} {word}, {}", format_byte_size(sc_bytes)));
    } else {
        sc_parts.push(String::from("0 files"));
    }
    if let Some(sd) = spill_cache.get("spillDir").and_then(Value::as_str)
        && (sc_enabled || sc_count > 0)
    {
        sc_parts.push(format!(
            "dir: {}",
            config::format_display_path(Path::new(sd))
        ));
    }
    let sc_env_tag = if sc_source == "env" {
        " [env: AGY_FAST_SPILL]"
    } else {
        ""
    };
    println!(
        "  - Spill cache : {} ({}){sc_env_tag}",
        if sc_enabled { "on" } else { "off" },
        sc_parts.join("; ")
    );

    let swarm_enabled = swarm_rules
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sr_active = swarm_rules
        .get("activeCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let swarm_env_tag = if swarm_rules.get("source").and_then(Value::as_str) == Some("env") {
        " [env: AGY_FAST_SWARM_RULES]"
    } else {
        ""
    };
    let sr_detail = if swarm_enabled {
        format!("workspace GEMINI.md via SessionStart; {sr_active} active workspace(s)")
    } else if sr_active > 0 {
        format!("{sr_active} workspace GEMINI.md still tracked")
    } else {
        String::from("opt-in via --swarm-rules on")
    };
    println!(
        "  - Swarm rules : {} ({sr_detail}){swarm_env_tag}",
        if swarm_enabled { "on" } else { "off" }
    );
    println!(
        "  - Auto-update : {eff_auto} (interval: {}h, channel: {eff_channel})",
        eff.get("checkIntervalHours")
            .map_or_else(|| String::from("4"), Value::to_string)
    );
    if agy_probe.available {
        println!(
            "  - agy validate: {}",
            if agy_validated == Some(true) {
                "PASSED (--strict)"
            } else {
                "FAILED"
            }
        );
        if agy_validated == Some(false) && rules::has_local_rule_files(target_dir) {
            println!(
                "      Hint: custom rules/*.local.md files require YAML frontmatter (`---\\ntrigger: always_on\\n---`)."
            );
        }
    }
    for iso in &isolated_profiles {
        let label = iso.get("label").and_then(Value::as_str).unwrap_or("");
        let status = iso
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("missing");
        let pdir = iso.get("pluginDir").and_then(Value::as_str).unwrap_or("");
        let desc = match status {
            "ok" => {
                if iso.get("mode").and_then(Value::as_str) == Some("symlink") {
                    format!(
                        "OK (linked -> {})",
                        iso.get("linkTarget").and_then(Value::as_str).unwrap_or("")
                    )
                } else {
                    format!(
                        "OK (installed v{})",
                        iso.get("version")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                    )
                }
            }
            "unsupported-link" => format!("UNSUPPORTED LINK ({pdir})"),
            "disabled" => String::from("DISABLED in profile config.json"),
            "broken" => format!("BROKEN ({pdir})"),
            _ => format!("MISSING ({pdir} — run 'install' to sync)"),
        };
        println!("  - {label}: {desc}");
    }
    if let Some(ref lr) = local_rules {
        print_local_rules_summary(lr);
    }
    if opts.check_storage {
        let target_posix = target_str.replace(std::path::MAIN_SEPARATOR, "/");
        let target_ref = if cfg!(windows) {
            target_posix
        } else {
            escape_posix_double_quoted(&target_posix)
        };
        let flag = if is_non_global {
            format!(" --target \"{target_ref}\"")
        } else {
            String::new()
        };
        println!("  - Swarm brief : agy-fast swarm-brief{flag}");
    }

    Ok(DoctorOutcome { ok, report })
}
