//! Read-only `doctor` diagnostics for local Antigravity storage health (G3)
//! and host context hygiene — oversized workspace/global rules and stale disabled-plugin
//! MCP schema directories (G4).

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::{Value, json};

use super::{
    ANTIGRAVITY_RULE_CAP_BYTES, ANTIGRAVITY_RULE_NEAR_CAP_BYTES, MAX_CONFIG_FILE_BYTES,
    canonicalize_entry_compare_path,
};
use crate::utils::fs_utils::{read_regular_file_nofollow_bounded, resolve_path};

/// Maximum wall-clock budget for local Antigravity storage scan (1.5 s).
pub const STORAGE_SCAN_BUDGET_MS: u64 = 1_500;
/// Age threshold in days for counting stale brain sessions.
pub const STORAGE_STALE_DAYS: u64 = 60;
/// Advisory threshold for total tracked local storage (2 GiB).
pub const STORAGE_WARN_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Advisory threshold for stale (>60-day) brain session count.
pub const STORAGE_WARN_STALE_SESSIONS: usize = 50;
/// Maximum wall-clock budget for host context hygiene scan (1.0 s).
pub const HOST_HYGIENE_SCAN_BUDGET_MS: u64 = 1_000;

const MAX_RULES_PER_SUBDIR: usize = 16;
const MAX_RULE_DIR_ENTRIES: usize = 256;

fn is_not_found(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound
}

fn mtime_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn push_unique_dir(seen: &mut HashSet<String>, out: &mut Vec<PathBuf>, candidate: PathBuf) {
    let key = canonicalize_entry_compare_path(&candidate);
    if seen.insert(key) {
        out.push(candidate);
    }
}

/// Strictly read-only inspection of local Antigravity `conversations/` DBs and `brain/`
/// transcript storage across `~/.gemini/antigravity*`, `$GEMINI_HOME`, T3 Code ACP profiles,
/// and `$ANTIGRAVITY_APP_DATA_DIR`.
#[must_use]
pub fn inspect_local_antigravity_storage(
    home: &Path,
    gemini_home_override: Option<&str>,
    app_data_override: Option<&str>,
    now_ms: u64,
) -> Value {
    let deadline = Instant::now() + Duration::from_millis(STORAGE_SCAN_BUDGET_MS);
    let mut partial = false;

    let mut gemini_seen = HashSet::new();
    let mut gemini_roots = Vec::new();
    push_unique_dir(&mut gemini_seen, &mut gemini_roots, home.join(".gemini"));
    if let Some(raw) = gemini_home_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        push_unique_dir(&mut gemini_seen, &mut gemini_roots, resolve_path(raw, None));
    }

    let mut app_seen = HashSet::new();
    let mut app_dirs = Vec::new();
    for root in &gemini_roots {
        for sub in [
            "antigravity",
            "antigravity-cli",
            "antigravity-ide",
            "antigravity-acp",
        ] {
            if Instant::now() >= deadline {
                partial = true;
                break;
            }
            push_unique_dir(&mut app_seen, &mut app_dirs, root.join(sub));
        }
        if partial {
            break;
        }
    }

    if !partial {
        let t3_root = home
            .join(".t3")
            .join("userdata")
            .join("providers")
            .join("antigravity");
        match fs::read_dir(&t3_root) {
            Ok(entries) => {
                for entry_res in entries {
                    if Instant::now() >= deadline {
                        partial = true;
                        break;
                    }
                    let Ok(entry) = entry_res else {
                        partial = true;
                        continue;
                    };
                    match entry.file_type() {
                        Ok(ft) if ft.is_dir() => {
                            push_unique_dir(
                                &mut app_seen,
                                &mut app_dirs,
                                entry.path().join("antigravity-acp"),
                            );
                        }
                        Err(err) if !is_not_found(&err) => {
                            partial = true;
                        }
                        Ok(_) | Err(_) => {}
                    }
                }
            }
            Err(err) if !is_not_found(&err) => {
                partial = true;
            }
            Err(_) => {}
        }
    }

    if !partial && let Some(raw_app) = app_data_override.map(str::trim).filter(|s| !s.is_empty()) {
        push_unique_dir(&mut app_seen, &mut app_dirs, resolve_path(raw_app, None));
    }

    let stale_window_ms = STORAGE_STALE_DAYS.saturating_mul(24 * 60 * 60 * 1000);
    let stale_cutoff_ms = now_ms.saturating_sub(stale_window_ms);

    let mut conversation_db_bytes = 0u64;
    let mut conversation_db_files = 0usize;
    let mut transcript_bytes = 0u64;
    let mut brain_session_dirs = 0usize;
    let mut stale_sessions_60d = 0usize;

    let mut seen_conv = HashSet::new();
    let mut seen_brain = HashSet::new();

    for app_dir in &app_dirs {
        if Instant::now() >= deadline {
            partial = true;
            break;
        }

        let conv_dir = app_dir.join("conversations");
        if seen_conv.insert(canonicalize_entry_compare_path(&conv_dir)) {
            match fs::read_dir(&conv_dir) {
                Ok(entries) => {
                    for entry_res in entries {
                        if Instant::now() >= deadline {
                            partial = true;
                            break;
                        }
                        let Ok(entry) = entry_res else {
                            partial = true;
                            continue;
                        };
                        match entry.file_type() {
                            Ok(ft) if ft.is_file() => {}
                            Ok(_) => continue,
                            Err(err) => {
                                if !is_not_found(&err) {
                                    partial = true;
                                }
                                continue;
                            }
                        }
                        match fs::metadata(entry.path()) {
                            Ok(st) => {
                                conversation_db_bytes =
                                    conversation_db_bytes.saturating_add(st.len());
                                if entry.path().extension().is_some_and(|ext| {
                                    ext.eq_ignore_ascii_case("db") || ext.eq_ignore_ascii_case("pb")
                                }) {
                                    conversation_db_files += 1;
                                }
                            }
                            Err(err) if !is_not_found(&err) => {
                                partial = true;
                            }
                            Err(_) => {}
                        }
                    }
                }
                Err(err) if !is_not_found(&err) => {
                    partial = true;
                }
                Err(_) => {}
            }
        }

        if Instant::now() >= deadline {
            partial = true;
            break;
        }

        let brain_dir = app_dir.join("brain");
        if seen_brain.insert(canonicalize_entry_compare_path(&brain_dir)) {
            match fs::read_dir(&brain_dir) {
                Ok(entries) => {
                    for entry_res in entries {
                        if Instant::now() >= deadline {
                            partial = true;
                            break;
                        }
                        let Ok(entry) = entry_res else {
                            partial = true;
                            continue;
                        };
                        match entry.file_type() {
                            Ok(ft) if ft.is_dir() => {}
                            Ok(_) => continue,
                            Err(err) => {
                                if !is_not_found(&err) {
                                    partial = true;
                                }
                                continue;
                            }
                        }
                        let sess_dir = entry.path();
                        let dir_st = match fs::metadata(&sess_dir) {
                            Ok(st) => st,
                            Err(err) => {
                                if !is_not_found(&err) {
                                    partial = true;
                                }
                                continue;
                            }
                        };
                        brain_session_dirs += 1;
                        let mut latest_mtime = mtime_ms(&dir_st);
                        let logs_dir = sess_dir.join(".system_generated").join("logs");
                        for log_name in ["transcript.jsonl", "transcript_full.jsonl"] {
                            match fs::metadata(logs_dir.join(log_name)) {
                                Ok(st) => {
                                    transcript_bytes = transcript_bytes.saturating_add(st.len());
                                    latest_mtime = latest_mtime.max(mtime_ms(&st));
                                }
                                Err(err) if !is_not_found(&err) => {
                                    partial = true;
                                }
                                Err(_) => {}
                            }
                        }
                        if latest_mtime > 0 && latest_mtime < stale_cutoff_ms {
                            stale_sessions_60d += 1;
                        }
                    }
                }
                Err(err) if !is_not_found(&err) => {
                    partial = true;
                }
                Err(_) => {}
            }
        }
    }

    let total_tracked_bytes = conversation_db_bytes.saturating_add(transcript_bytes);
    json!({
        "totalTrackedBytes": total_tracked_bytes,
        "conversationDbBytes": conversation_db_bytes,
        "conversationDbFiles": conversation_db_files,
        "transcriptBytes": transcript_bytes,
        "brainSessionDirs": brain_session_dirs,
        "staleSessions60d": stale_sessions_60d,
        "partial": partial,
    })
}

/// Strictly read-only inspection of workspace/global rule files against Antigravity's
/// `24,000 B` silent truncation cap and disabled-plugin MCP schema residues across
/// Desktop, CLI, and ACP surfaces.
#[must_use]
pub fn inspect_host_context_hygiene(
    workspace_dir: Option<&Path>,
    home: &Path,
    gemini_home_override: Option<&str>,
) -> Value {
    let deadline = Instant::now() + Duration::from_millis(HOST_HYGIENE_SCAN_BUDGET_MS);
    let mut partial = false;
    let default_gemini = home.join(".gemini");
    let custom_raw = gemini_home_override.map_or("", str::trim);
    let gemini_root = if custom_raw.is_empty() {
        default_gemini.clone()
    } else {
        resolve_path(custom_raw, None)
    };
    let is_custom_gemini = !custom_raw.is_empty()
        && canonicalize_entry_compare_path(&gemini_root)
            != canonicalize_entry_compare_path(&default_gemini);
    let global_prefix = if is_custom_gemini {
        "$GEMINI_HOME"
    } else {
        "~/.gemini"
    };

    // 1. Workspace and global rule files vs 24,000 B Antigravity cap.
    let mut rule_candidates: Vec<(String, PathBuf)> = Vec::new();
    if let Some(ws) = workspace_dir
        && canonicalize_entry_compare_path(ws) != canonicalize_entry_compare_path(home)
    {
        for name in ["AGENTS.md", "GEMINI.md", "CLAUDE.md"] {
            rule_candidates.push((name.to_string(), ws.join(name)));
        }
        for (rel_label, rel_path) in [
            (".agent/rules", ws.join(".agent").join("rules")),
            (".agents/rules", ws.join(".agents").join("rules")),
            (".gemini/rules", ws.join(".gemini").join("rules")),
        ] {
            if Instant::now() >= deadline {
                partial = true;
                break;
            }
            match fs::read_dir(&rel_path) {
                Ok(entries) => {
                    let mut md_files: Vec<(String, PathBuf)> = Vec::new();
                    for entry_res in entries {
                        if Instant::now() >= deadline {
                            partial = true;
                            break;
                        }
                        let Ok(e) = entry_res else {
                            partial = true;
                            continue;
                        };
                        match e.file_type() {
                            Ok(ft) if ft.is_file() => {}
                            Ok(_) => continue,
                            Err(err) => {
                                if !is_not_found(&err) {
                                    partial = true;
                                }
                                continue;
                            }
                        }
                        let path = e.path();
                        if !path
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                        {
                            continue;
                        }
                        if md_files.len() >= MAX_RULE_DIR_ENTRIES {
                            partial = true;
                            break;
                        }
                        let fname = e.file_name().to_string_lossy().into_owned();
                        md_files.push((format!("{rel_label}/{fname}"), path));
                    }
                    md_files.sort_by(|a, b| a.0.cmp(&b.0));
                    if md_files.len() > MAX_RULES_PER_SUBDIR {
                        partial = true;
                    }
                    rule_candidates.extend(md_files.into_iter().take(MAX_RULES_PER_SUBDIR));
                }
                Err(err) if !is_not_found(&err) => {
                    partial = true;
                }
                Err(_) => {}
            }
        }
    }
    for global_name in ["AGENTS.md", "GEMINI.md"] {
        rule_candidates.push((
            format!("{global_prefix}/{global_name}"),
            gemini_root.join(global_name),
        ));
    }

    let mut oversized_rules: Vec<(String, u64, u64)> = Vec::new();
    let mut near_cap_rules: Vec<(String, u64)> = Vec::new();
    let mut seen_rule_paths = HashSet::new();
    for (label, path) in rule_candidates {
        if Instant::now() >= deadline {
            partial = true;
            break;
        }
        if !seen_rule_paths.insert(canonicalize_entry_compare_path(&path)) {
            continue;
        }
        let st = match fs::metadata(&path) {
            Ok(st) => st,
            Err(err) => {
                if !is_not_found(&err) {
                    partial = true;
                }
                continue;
            }
        };
        if !st.is_file() {
            continue;
        }
        let size = st.len();
        if size > ANTIGRAVITY_RULE_CAP_BYTES {
            oversized_rules.push((label, size, size - ANTIGRAVITY_RULE_CAP_BYTES));
        } else if size >= ANTIGRAVITY_RULE_NEAR_CAP_BYTES {
            near_cap_rules.push((label, size));
        }
    }
    oversized_rules.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    near_cap_rules.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    // 2. Disabled plugins' stale MCP schema directories across Desktop, CLI, and ACP.
    let mut disabled_plugins: Vec<String> = Vec::new();
    let host_cfg_path = gemini_root.join("config").join("config.json");
    if let Ok(bytes) =
        read_regular_file_nofollow_bounded(&host_cfg_path, MAX_CONFIG_FILE_BYTES, true)
        && let Ok(cfg) = serde_json::from_slice::<Value>(&bytes)
        && let Some(plugins) = cfg.get("plugins").and_then(Value::as_object)
    {
        for (plugin_id, meta) in plugins {
            if meta.get("enabled").and_then(Value::as_bool) == Some(false) {
                disabled_plugins.push(plugin_id.to_ascii_lowercase());
            }
        }
    }
    disabled_plugins.sort();
    disabled_plugins.dedup();

    let mut mcp_surfaces: Vec<Value> = Vec::new();
    let mut stale_disabled_mcp: Vec<Value> = Vec::new();
    for (label, dir) in [
        ("Desktop", gemini_root.join("antigravity").join("mcp")),
        ("CLI", gemini_root.join("antigravity-cli").join("mcp")),
        ("ACP", gemini_root.join("antigravity-acp").join("mcp")),
    ] {
        if Instant::now() >= deadline {
            partial = true;
            break;
        }
        let server_entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => {
                if !is_not_found(&err) {
                    partial = true;
                }
                continue;
            }
        };
        let mut server_count = 0usize;
        let mut total_bytes = 0u64;
        for srv_res in server_entries {
            if Instant::now() >= deadline {
                partial = true;
                break;
            }
            let Ok(srv) = srv_res else {
                partial = true;
                continue;
            };
            match srv.file_type() {
                Ok(ft) if ft.is_dir() => {}
                Ok(_) => continue,
                Err(err) => {
                    if !is_not_found(&err) {
                        partial = true;
                    }
                    continue;
                }
            }
            server_count += 1;
            let mut srv_bytes = 0u64;
            let mut srv_files = 0usize;
            match fs::read_dir(srv.path()) {
                Ok(files) => {
                    for f_res in files {
                        if Instant::now() >= deadline {
                            partial = true;
                            break;
                        }
                        let Ok(f) = f_res else {
                            partial = true;
                            continue;
                        };
                        match f.file_type() {
                            Ok(ft) if ft.is_file() => {}
                            Ok(_) => continue,
                            Err(err) => {
                                if !is_not_found(&err) {
                                    partial = true;
                                }
                                continue;
                            }
                        }
                        match fs::metadata(f.path()) {
                            Ok(st) => {
                                srv_bytes = srv_bytes.saturating_add(st.len());
                                srv_files += 1;
                            }
                            Err(err) if !is_not_found(&err) => {
                                partial = true;
                            }
                            Err(_) => {}
                        }
                    }
                }
                Err(err) if !is_not_found(&err) => {
                    partial = true;
                }
                Err(_) => {}
            }
            total_bytes = total_bytes.saturating_add(srv_bytes);
            if srv_bytes > 0 {
                let srv_name = srv.file_name().to_string_lossy().into_owned();
                let lower_srv = srv_name.to_ascii_lowercase();
                for disabled_id in &disabled_plugins {
                    if Instant::now() >= deadline {
                        partial = true;
                        break;
                    }
                    if lower_srv == *disabled_id
                        || lower_srv.starts_with(&format!("{disabled_id}_"))
                    {
                        stale_disabled_mcp.push(json!({
                            "surface": label,
                            "serverDir": srv_name,
                            "pluginId": disabled_id,
                            "bytes": srv_bytes,
                            "files": srv_files,
                        }));
                        break;
                    }
                }
            }
        }
        if server_count > 0 || total_bytes > 0 {
            mcp_surfaces.push(json!({
                "label": label,
                "serverCount": server_count,
                "totalBytes": total_bytes,
            }));
        }
    }

    let oversized_json: Vec<Value> = oversized_rules
        .into_iter()
        .map(|(label, bytes, truncated)| {
            json!({ "label": label, "bytes": bytes, "truncatedBytes": truncated })
        })
        .collect();
    let near_cap_json: Vec<Value> = near_cap_rules
        .into_iter()
        .map(|(label, bytes)| json!({ "label": label, "bytes": bytes }))
        .collect();

    json!({
        "ruleCapBytes": ANTIGRAVITY_RULE_CAP_BYTES,
        "oversizedRules": oversized_json,
        "nearCapRules": near_cap_json,
        "mcpSurfaces": mcp_surfaces,
        "staleDisabledMcp": stale_disabled_mcp,
        "partial": partial,
    })
}
