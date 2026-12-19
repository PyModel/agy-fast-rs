//! Spill-cache inspection and human-readable text rendering for `doctor` / `status`.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::{
    INSTALLER_VERSION, LOCAL_RULE_OVERHEAD_WARN_BYTES, LOCAL_RULE_OVERHEAD_WARN_TOKENS,
    MAX_INSPECTED_LOCAL_RULE_FILES, SPILL_SCAN_MAX_ENTRIES, SPILL_TTL_MS,
    canonicalize_entry_compare_path, config, escape_posix_double_quoted, format_byte_size,
    is_safe_owned_entry, lstat_safe, now_epoch_ms, path_exists, rules, to_compare_path,
};

static SPILL_FILENAME_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^spill-\d+-[a-z0-9_-]+-[0-9a-f]+\.txt$").ok());
static STAGING_DIR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^staging-(?:native-)?(\d+)-(\d+)$").ok());
static SAFE_TRIGGER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,24}$").ok());
const STAGING_ACTIVE_GRACE_MS: u64 = 30 * 60 * 1000;

#[cfg(unix)]
fn process_is_alive(pid: u32) -> Option<bool> {
    let raw = i32::try_from(pid).ok()?;
    if raw <= 0 {
        return Some(false);
    }
    let rpid = rustix::process::Pid::from_raw(raw)?;
    match rustix::process::test_kill_process(rpid) {
        Err(rustix::io::Errno::SRCH) => Some(false),
        Ok(()) | Err(_) => Some(true),
    }
}

#[cfg(windows)]
fn snapshot_windows_live_pids() -> Option<HashSet<u32>> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::agy_cli::{
        ChildWaitOutcome, recv_pipe_bounded, spawn_pipe_reader, wait_child_with_timeout,
    };

    let tasklist = std::env::var_os("SystemRoot")
        .map(|root| {
            std::path::PathBuf::from(root)
                .join("System32")
                .join("tasklist.exe")
        })
        .filter(|path| path.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("tasklist"));
    let mut child = Command::new(tasklist)
        .args(["/NH", "/FO", "CSV"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout_rx = child.stdout.take().map(spawn_pipe_reader);
    let ChildWaitOutcome::Exited(status) =
        wait_child_with_timeout(&mut child, Duration::from_secs(3))
    else {
        return None;
    };
    if !status.success() {
        return None;
    }
    let stdout_bytes = recv_pipe_bounded(
        stdout_rx,
        Instant::now() + Duration::from_millis(500),
        "tasklist stdout",
    )
    .ok()?;
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let mut pids = HashSet::new();
    for line in stdout.lines() {
        if let Some(pid) = line
            .split(',')
            .nth(1)
            .and_then(|field| field.trim().trim_matches('"').parse::<u32>().ok())
        {
            pids.insert(pid);
        }
    }
    Some(pids)
}

#[cfg(windows)]
enum LivePidCache {
    Unloaded,
    Loaded(Option<HashSet<u32>>),
}

#[cfg(not(windows))]
enum LivePidCache {
    Unloaded,
}

#[cfg(windows)]
fn process_is_alive(pid: u32, cached_pids: &mut LivePidCache) -> Option<bool> {
    if let LivePidCache::Unloaded = cached_pids {
        *cached_pids = LivePidCache::Loaded(snapshot_windows_live_pids());
    }
    match cached_pids {
        LivePidCache::Loaded(Some(pids)) => Some(pids.contains(&pid)),
        LivePidCache::Unloaded | LivePidCache::Loaded(None) => None,
    }
}

#[cfg(unix)]
fn process_is_alive_cached(pid: u32, _cached_pids: &mut LivePidCache) -> Option<bool> {
    process_is_alive(pid)
}

#[cfg(windows)]
fn process_is_alive_cached(pid: u32, cached_pids: &mut LivePidCache) -> Option<bool> {
    process_is_alive(pid, cached_pids)
}

#[cfg(not(any(unix, windows)))]
fn process_is_alive_cached(_pid: u32, _cached_pids: &mut LivePidCache) -> Option<bool> {
    None
}

fn staging_dir_is_active(pid: u32, created_ms: u64, cached_pids: &mut LivePidCache) -> bool {
    if let Some(alive) = process_is_alive_cached(pid, cached_pids) {
        return alive;
    }
    let now_ms = u64::try_from(now_epoch_ms()).unwrap_or(u64::MAX);
    now_ms.saturating_sub(created_ms) < STAGING_ACTIVE_GRACE_MS
}

/// Inspect the private spill-cache directory and report counts, size, and safety status.
#[must_use]
pub fn inspect_spill_cache() -> Value {
    inspect_spill_cache_with_cached_config(None)
}

pub(crate) fn inspect_spill_cache_with_cached_config(
    _cached_safe_cfg: Option<(&Path, Option<&Map<String, Value>>)>,
) -> Value {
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

    let read_cfg_for_safe_dir = |dir: &Path| {
        config::read_safe_cache_config_json(dir, false)
            .ok()
            .flatten()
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
            .and_then(&read_cfg_for_safe_dir)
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
                && let Some(val) = read_cfg_for_safe_dir(udir)
                    .and_then(|c| c.get("spill").and_then(config::parse_spill_value))
            {
                enabled = val;
                source = "config";
            }
        }
    }

    let mut seen_staging = HashSet::new();
    let mut cached_live_pids = LivePidCache::Unloaded;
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
                let Some(caps) = STAGING_DIR_RE.as_ref().and_then(|re| re.captures(&name)) else {
                    continue;
                };
                let pid = caps.get(1).and_then(|m| m.as_str().parse::<u32>().ok());
                let created_ms = caps.get(2).and_then(|m| m.as_str().parse::<u64>().ok());
                if let (Some(pid), Some(created_ms)) = (pid, created_ms)
                    && staging_dir_is_active(pid, created_ms, &mut cached_live_pids)
                {
                    continue;
                }
                if let Some(st) = lstat_safe(&dir.join(&name))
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

pub(crate) fn print_local_rules_summary(lr: &Value) {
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

pub(crate) struct DoctorTextContext<'a> {
    pub target_dir: &'a Path,
    pub target_str: &'a str,
    pub is_symlink: bool,
    pub installed_version: &'a str,
    pub configured_mcp_cmd: &'a str,
    pub explicit_rg: Option<&'a Path>,
    pub has_path_rg: bool,
    pub mcp_error: Option<&'a str>,
    pub has_all_tools: bool,
    pub mcp_tools_found: &'a [String],
    pub missing_tools: &'a [String],
    pub unexpected_tools: &'a [String],
    pub mcp_config_tools_len: usize,
    pub eff_loading: &'a str,
    pub eager_count: usize,
    pub tool_loading_mismatch: bool,
    pub acp_eager_risk: bool,
    pub eff_rules: &'a str,
    pub installed_rules_profile: &'a str,
    pub installed_rules_bytes: u64,
    pub installed_rules_tokens: usize,
    pub rules_mismatch: bool,
    pub rules_env_override: Option<&'a str>,
    pub eff_edits: &'a str,
    pub edits_schema_type: &'a str,
    pub host_env_label: &'a str,
    pub hook_error: Option<&'a str>,
    pub hook_latency_ms: Option<u64>,
    pub hook_bytes: usize,
    pub hook_probe_mode: Option<&'a str>,
    pub hook_node_missing: &'a str,
    pub spill_cache: &'a Value,
    pub swarm_rules: &'a Value,
    pub eff_auto: &'a str,
    pub eff_channel: &'a str,
    pub check_interval_display: &'a str,
    pub agy_available: bool,
    pub agy_validated: Option<bool>,
    pub agy_plugin_enabled: Option<bool>,
    pub isolated_profiles: &'a [Value],
    pub bin_shims: &'a [Value],
    pub local_rules: Option<&'a Value>,
    pub local_storage: Option<&'a Value>,
    pub context_hygiene: Option<&'a Value>,
    pub check_storage: bool,
    pub tuning_recommendations:
        Option<&'a [crate::phase2::benchmark::suggest::TuningRecommendation]>,
}

pub(crate) fn print_doctor_text_report(ctx: &DoctorTextContext<'_>) {
    let is_git = !ctx.is_symlink && path_exists(&ctx.target_dir.join(".git"));
    let install_kind = if ctx.is_symlink {
        "symlink"
    } else if is_git {
        "git-clone"
    } else {
        "copied"
    };
    let is_non_global = canonicalize_entry_compare_path(ctx.target_dir)
        != canonicalize_entry_compare_path(&config::get_global_plugin_dir());

    println!("agy-fast health check:");
    println!("  - Plugin path : {}", ctx.target_str);
    println!("  - Version     : v{}", ctx.installed_version);
    println!("  - Runtime     : rust v{INSTALLER_VERSION} (OK)");
    if !ctx.configured_mcp_cmd.is_empty() {
        let label = if ctx.configured_mcp_cmd == "node" {
            "bare \"node\" (PATH lookup)"
        } else {
            ctx.configured_mcp_cmd
        };
        println!("  - MCP command : {label}");
    }
    let search_label = if let Some(p) = ctx.explicit_rg {
        format!(
            "built-in pure-Rust engine (AGY_FAST_RG_PATH={} set)",
            p.display()
        )
    } else if ctx.has_path_rg {
        String::from("built-in pure-Rust engine (no rg subprocess needed; rg also on PATH)")
    } else {
        String::from("built-in pure-Rust engine (no rg subprocess needed)")
    };
    println!("  - Search      : {search_label}");
    if let Some(err) = ctx.mcp_error {
        println!("  - MCP server  : FAILED ({err})");
    } else if ctx.has_all_tools {
        println!(
            "  - MCP server  : OK ({} tools: {})",
            ctx.mcp_tools_found.len(),
            ctx.mcp_tools_found.join(", ")
        );
    } else {
        let mut parts = Vec::new();
        if !ctx.missing_tools.is_empty() {
            parts.push(format!("missing: {}", ctx.missing_tools.join(", ")));
        }
        if !ctx.unexpected_tools.is_empty() {
            parts.push(format!("unexpected: {}", ctx.unexpected_tools.join(", ")));
        }
        parts.push(format!(
            "found: {}",
            if ctx.mcp_tools_found.is_empty() {
                String::from("none")
            } else {
                ctx.mcp_tools_found.join(", ")
            }
        ));
        println!("  - MCP server  : FAILED ({})", parts.join("; "));
    }
    println!(
        "  - Tool loading: {} ({}/{} tools eager in mcp_config.json)",
        ctx.eff_loading, ctx.eager_count, ctx.mcp_config_tools_len
    );
    if ctx.tool_loading_mismatch {
        println!(
            "      Hint: toolLoading='{}' differs from mcp_config.json ({install_kind} install).",
            ctx.eff_loading
        );
    }
    if ctx.acp_eager_risk && !ctx.tool_loading_mismatch {
        println!(
            "      Warning: Antigravity ACP (1.5.25+) may fail to load eager MCP tools; switch to --tool-loading lazy if affected."
        );
    }
    let rules_mismatch_tag = if ctx.rules_mismatch {
        format!(" [configured: {}]", ctx.eff_rules)
    } else {
        String::new()
    };
    let rules_env_tag = ctx
        .rules_env_override
        .map_or_else(String::new, |v| format!(" [env: {v}]"));
    println!(
        "  - Rules       : {} ({}, ~{} est. tokens){rules_mismatch_tag}{rules_env_tag}",
        ctx.installed_rules_profile,
        format_byte_size(ctx.installed_rules_bytes),
        ctx.installed_rules_tokens
    );
    println!(
        "  - Host compat : editsFormat={} (active edits schema: {}; host={})",
        ctx.eff_edits, ctx.edits_schema_type, ctx.host_env_label
    );
    if let Some(err) = ctx.hook_error {
        println!("  - SessionStart: FAILED ({err})");
    } else {
        let latency_disp = ctx
            .hook_latency_ms
            .map_or_else(|| String::from("n/a"), |ms| format!("{ms}ms"));
        let mode_suffix = match ctx.hook_probe_mode {
            Some("executable") => ", executable only",
            _ => "",
        };
        println!(
            "  - SessionStart: {} ({latency_disp}, {} bytes{mode_suffix})",
            if ctx.hook_bytes > 0 {
                "OK"
            } else {
                "EMPTY (FAILED)"
            },
            ctx.hook_bytes
        );
    }
    if !ctx.hook_node_missing.is_empty() {
        println!(
            "      Hint: SessionStart hooks.json pins missing executable '{}'.",
            ctx.hook_node_missing
        );
    }

    let sc_enabled = ctx
        .spill_cache
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let sc_count = ctx
        .spill_cache
        .get("fileCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let sc_bytes = ctx
        .spill_cache
        .get("totalBytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let sc_source = ctx
        .spill_cache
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
    if let Some(sd) = ctx.spill_cache.get("spillDir").and_then(Value::as_str)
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

    let swarm_enabled = ctx
        .swarm_rules
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sr_active = ctx
        .swarm_rules
        .get("activeCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let swarm_env_tag = if ctx.swarm_rules.get("source").and_then(Value::as_str) == Some("env") {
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
        "  - Auto-update : {} (interval: {}h, channel: {})",
        ctx.eff_auto, ctx.check_interval_display, ctx.eff_channel
    );
    if ctx.agy_available {
        println!(
            "  - agy validate: {}",
            if ctx.agy_validated == Some(true) {
                "PASSED (--strict)"
            } else {
                "FAILED"
            }
        );
        if let Some(enabled) = ctx.agy_plugin_enabled {
            println!(
                "  - agy plugin  : {}",
                if enabled {
                    "enabled"
                } else {
                    "DISABLED (run 'agy plugin enable agy-fast')"
                }
            );
        }
        if ctx.agy_validated == Some(false) && rules::has_local_rule_files(ctx.target_dir) {
            println!(
                "      Hint: custom rules/*.local.md files require YAML frontmatter (`---\\ntrigger: always_on\\n---`)."
            );
        }
    }
    if !ctx.bin_shims.is_empty() {
        let items: Vec<String> = ctx
            .bin_shims
            .iter()
            .map(|s| {
                let name = s.get("name").and_then(Value::as_str).unwrap_or("");
                let st = s.get("status").and_then(Value::as_str).unwrap_or("unknown");
                format!("{name}={st}")
            })
            .collect();
        println!("  - Bin shims   : {}", items.join(", "));
    }
    for iso in ctx.isolated_profiles {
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
    if let Some(lr) = ctx.local_rules {
        print_local_rules_summary(lr);
    }
    if let Some(stg) = ctx.local_storage {
        let total = stg
            .get("totalTrackedBytes")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let conv_bytes = stg
            .get("conversationDbBytes")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let conv_files = stg
            .get("conversationDbFiles")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let brain_dirs = stg
            .get("brainSessionDirs")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let transcript_bytes = stg
            .get("transcriptBytes")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let stale_60d = stg
            .get("staleSessions60d")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let is_partial = stg.get("partial").and_then(Value::as_bool) == Some(true);
        let partial_tag = if is_partial { "; partial scan" } else { "" };
        if total > 0 || brain_dirs > 0 || conv_files > 0 || is_partial {
            println!(
                "  - Local data  : {} tracked (conversations: {}, {conv_files} DBs; brain: {brain_dirs} sessions, {}, {stale_60d} >60d stale{partial_tag})",
                format_byte_size(total),
                format_byte_size(conv_bytes),
                format_byte_size(transcript_bytes),
            );
            if total >= super::hygiene::STORAGE_WARN_BYTES
                || usize::try_from(stale_60d).unwrap_or(usize::MAX)
                    >= super::hygiene::STORAGE_WARN_STALE_SESSIONS
            {
                println!(
                    "      Tip: archive or prune old Antigravity sessions manually if disk usage or startup slows down (doctor is read-only)."
                );
            }
        }
    }
    if let Some(ch) = ctx.context_hygiene {
        if let Some(oversized) = ch.get("oversizedRules").and_then(Value::as_array)
            && !oversized.is_empty()
        {
            let items: Vec<String> = oversized
                .iter()
                .filter_map(|r| {
                    let lbl = r.get("label")?.as_str()?;
                    let bytes = r.get("bytes")?.as_u64()?;
                    let trunc = r.get("truncatedBytes")?.as_u64()?;
                    Some(format!(
                        "{lbl} ({}, -{} truncated)",
                        format_byte_size(bytes),
                        format_byte_size(trunc)
                    ))
                })
                .collect();
            if !items.is_empty() {
                println!(
                    "  - Host rules  : WARNING exceeds 24,000 B Antigravity cap: {}",
                    items.join(", ")
                );
            }
        }
        if let Some(stale) = ch.get("staleDisabledMcp").and_then(Value::as_array)
            && !stale.is_empty()
        {
            let items: Vec<String> = stale
                .iter()
                .filter_map(|s| {
                    let surf = s.get("surface")?.as_str()?;
                    let dir = s.get("serverDir")?.as_str()?;
                    let bytes = s.get("bytes")?.as_u64()?;
                    Some(format!("{surf}/{dir} ({})", format_byte_size(bytes)))
                })
                .collect();
            if !items.is_empty() {
                println!(
                    "  - Disabled MCP: WARNING stale schema dirs from disabled plugins: {}",
                    items.join(", ")
                );
            }
        }
        if ch.get("partial").and_then(Value::as_bool) == Some(true) {
            println!(
                "  - Host hygiene: partial scan (some rule or MCP entries were skipped due to scan limits/timeout)"
            );
        }
    }
    if ctx.check_storage {
        let target_posix = ctx.target_str.replace(std::path::MAIN_SEPARATOR, "/");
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
    if let Some(recs) = ctx.tuning_recommendations {
        if recs.is_empty() {
            println!("  - Tuning      : OK (no config recommendations)");
        } else {
            println!("  - Tuning      : {} recommendation(s):", recs.len());
            for rec in recs {
                println!(
                    "      [{}] {} -> {} ({})",
                    rec.severity, rec.id, rec.command, rec.evidence
                );
            }
        }
    }
}
