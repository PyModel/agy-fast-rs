//! Read-only `doctor` diagnostics for local Antigravity storage health
//! and host context hygiene (oversized rules vs 24,000 B cap, stale disabled MCP dirs, CLI
//! skills that hide the MCP tools, and CLI plan-mode approval).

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
use crate::utils::cli_skills::{
    CLI_APP_DIR, CLI_SKILLS_WARN_BYTES, agy_version_fixes_cli_skills, measure_cli_skills,
};
use crate::utils::fs_utils::{read_regular_file_nofollow_bounded, resolve_path};
use crate::utils::plan_mode::{CLI_SETTINGS_FILE, missing_plan_rules};

pub const STORAGE_SCAN_BUDGET_MS: u64 = 1_500;
pub const STORAGE_STALE_DAYS: u64 = 60;
pub const STORAGE_WARN_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const STORAGE_WARN_STALE_SESSIONS: usize = 50;
pub const HOST_HYGIENE_SCAN_BUDGET_MS: u64 = 1_000;

const MAX_RULES_PER_SUBDIR: usize = 16;
const MAX_RULE_DIR_ENTRIES: usize = 256;

fn mtime_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn push_unique(seen: &mut HashSet<String>, out: &mut Vec<PathBuf>, p: PathBuf) {
    if seen.insert(canonicalize_entry_compare_path(&p)) {
        out.push(p);
    }
}

fn read_dir_bounded(
    dir: &Path,
    deadline: Instant,
    partial: &mut bool,
) -> Option<Vec<fs::DirEntry>> {
    if Instant::now() >= deadline {
        *partial = true;
        return None;
    }
    let iter = match fs::read_dir(dir) {
        Ok(it) => it,
        Err(err) => {
            if err.kind() != io::ErrorKind::NotFound {
                *partial = true;
            }
            return None;
        }
    };
    let mut out = Vec::new();
    for res in iter {
        if Instant::now() >= deadline {
            *partial = true;
            break;
        }
        match res {
            Ok(e) => out.push(e),
            Err(_) => *partial = true,
        }
    }
    Some(out)
}

#[must_use]
#[optimize(size)]
pub fn inspect_local_antigravity_storage(
    home: &Path,
    gemini_override: Option<&str>,
    app_data_override: Option<&str>,
    now_ms: u64,
) -> Value {
    let deadline = Instant::now() + Duration::from_millis(STORAGE_SCAN_BUDGET_MS);
    let (mut partial, mut g_seen, mut g_roots, mut a_seen, mut app_dirs) = (
        false,
        HashSet::new(),
        Vec::new(),
        HashSet::new(),
        Vec::new(),
    );
    push_unique(&mut g_seen, &mut g_roots, home.join(".gemini"));
    if let Some(raw) = gemini_override.map(str::trim).filter(|s| !s.is_empty()) {
        push_unique(&mut g_seen, &mut g_roots, resolve_path(raw, None));
    }
    for root in &g_roots {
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
            push_unique(&mut a_seen, &mut app_dirs, root.join(sub));
        }
    }
    if !partial
        && let Some(entries) = read_dir_bounded(
            &home.join(".t3/userdata/providers/antigravity"),
            deadline,
            &mut partial,
        )
    {
        for e in entries {
            if e.file_type().is_ok_and(|ft| ft.is_dir()) {
                push_unique(&mut a_seen, &mut app_dirs, e.path().join("antigravity-acp"));
            }
        }
    }
    if !partial && let Some(raw) = app_data_override.map(str::trim).filter(|s| !s.is_empty()) {
        push_unique(&mut a_seen, &mut app_dirs, resolve_path(raw, None));
    }

    let cutoff = now_ms.saturating_sub(STORAGE_STALE_DAYS.saturating_mul(86_400_000));
    let (mut conv_b, mut conv_f, mut tr_b, mut brain_d, mut stale) =
        (0u64, 0usize, 0u64, 0usize, 0usize);
    let (mut seen_c, mut seen_b) = (HashSet::new(), HashSet::new());

    for app in &app_dirs {
        let conv_dir = app.join("conversations");
        if seen_c.insert(canonicalize_entry_compare_path(&conv_dir))
            && let Some(entries) = read_dir_bounded(&conv_dir, deadline, &mut partial)
        {
            for e in entries {
                if Instant::now() >= deadline {
                    partial = true;
                    break;
                }
                if !e.file_type().is_ok_and(|ft| ft.is_file()) {
                    continue;
                }
                match fs::metadata(e.path()) {
                    Ok(st) => {
                        conv_b = conv_b.saturating_add(st.len());
                        if e.path().extension().is_some_and(|x| {
                            x.eq_ignore_ascii_case("db") || x.eq_ignore_ascii_case("pb")
                        }) {
                            conv_f += 1;
                        }
                    }
                    Err(err) if err.kind() != io::ErrorKind::NotFound => partial = true,
                    Err(_) => {}
                }
            }
        }
        let brain_dir = app.join("brain");
        if seen_b.insert(canonicalize_entry_compare_path(&brain_dir))
            && let Some(entries) = read_dir_bounded(&brain_dir, deadline, &mut partial)
        {
            for e in entries {
                if Instant::now() >= deadline {
                    partial = true;
                    break;
                }
                if !e.file_type().is_ok_and(|ft| ft.is_dir()) {
                    continue;
                }
                let sess = e.path();
                let Ok(st) = fs::metadata(&sess) else {
                    continue;
                };
                brain_d += 1;
                let mut latest = mtime_ms(&st);
                let logs = sess.join(".system_generated/logs");
                for name in ["transcript.jsonl", "transcript_full.jsonl"] {
                    match fs::metadata(logs.join(name)) {
                        Ok(lst) => {
                            tr_b = tr_b.saturating_add(lst.len());
                            latest = latest.max(mtime_ms(&lst));
                        }
                        Err(err) if err.kind() != io::ErrorKind::NotFound => partial = true,
                        Err(_) => {}
                    }
                }
                if latest > 0 && latest < cutoff {
                    stale += 1;
                }
            }
        }
    }
    json!({
        "totalTrackedBytes": conv_b.saturating_add(tr_b), "conversationDbBytes": conv_b, "conversationDbFiles": conv_f,
        "transcriptBytes": tr_b, "brainSessionDirs": brain_d, "staleSessions60d": stale, "partial": partial,
    })
}

#[must_use]
pub fn inspect_host_context_hygiene(
    workspace_dir: Option<&Path>,
    home: &Path,
    gemini_override: Option<&str>,
) -> Value {
    inspect_host_context_hygiene_with_agy_version(workspace_dir, home, gemini_override, None)
}

#[must_use]
#[optimize(size)]
pub fn inspect_host_context_hygiene_with_agy_version(
    workspace_dir: Option<&Path>,
    home: &Path,
    gemini_override: Option<&str>,
    agy_version: Option<&str>,
) -> Value {
    let deadline = Instant::now() + Duration::from_millis(HOST_HYGIENE_SCAN_BUDGET_MS);
    let mut partial = false;
    let default_g = home.join(".gemini");
    let custom = gemini_override.map_or("", str::trim);
    let g_root = if custom.is_empty() {
        default_g.clone()
    } else {
        resolve_path(custom, None)
    };
    let prefix = if !custom.is_empty()
        && canonicalize_entry_compare_path(&g_root) != canonicalize_entry_compare_path(&default_g)
    {
        "$GEMINI_HOME"
    } else {
        "~/.gemini"
    };

    let mut cands = Vec::new();
    if let Some(ws) = workspace_dir
        && canonicalize_entry_compare_path(ws) != canonicalize_entry_compare_path(home)
    {
        for name in ["AGENTS.md", "GEMINI.md", "CLAUDE.md"] {
            cands.push((name.to_string(), ws.join(name)));
        }
        for rel in [".agent/rules", ".agents/rules", ".gemini/rules"] {
            if let Some(entries) = read_dir_bounded(&ws.join(rel), deadline, &mut partial) {
                let mut mds = Vec::new();
                for e in entries {
                    if !e.file_type().is_ok_and(|ft| ft.is_file()) {
                        continue;
                    }
                    let p = e.path();
                    if !p.extension().is_some_and(|x| x.eq_ignore_ascii_case("md")) {
                        continue;
                    }
                    if mds.len() >= MAX_RULE_DIR_ENTRIES {
                        partial = true;
                        break;
                    }
                    mds.push((format!("{rel}/{}", e.file_name().to_string_lossy()), p));
                }
                mds.sort_by(|a, b| a.0.cmp(&b.0));
                if mds.len() > MAX_RULES_PER_SUBDIR {
                    partial = true;
                }
                cands.extend(mds.into_iter().take(MAX_RULES_PER_SUBDIR));
            }
        }
    }
    for name in ["AGENTS.md", "GEMINI.md"] {
        cands.push((format!("{prefix}/{name}"), g_root.join(name)));
    }

    let (mut oversized, mut near_cap, mut seen) = (Vec::new(), Vec::new(), HashSet::new());
    for (label, path) in cands {
        if Instant::now() >= deadline {
            partial = true;
            break;
        }
        if !seen.insert(canonicalize_entry_compare_path(&path)) {
            continue;
        }
        match fs::metadata(&path) {
            Ok(st) if st.is_file() => {
                let sz = st.len();
                if sz > ANTIGRAVITY_RULE_CAP_BYTES {
                    oversized.push((label, sz, sz - ANTIGRAVITY_RULE_CAP_BYTES));
                } else if sz >= ANTIGRAVITY_RULE_NEAR_CAP_BYTES {
                    near_cap.push((label, sz));
                }
            }
            Err(err) if err.kind() != io::ErrorKind::NotFound => partial = true,
            _ => {}
        }
    }
    oversized.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    near_cap.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut disabled: Vec<String> = read_regular_file_nofollow_bounded(
        &g_root.join("config/config.json"),
        MAX_CONFIG_FILE_BYTES,
        true,
    )
    .ok()
    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    .and_then(|c| {
        c.get("plugins")?.as_object().map(|ps| {
            ps.iter()
                .filter(|(_, m)| m.get("enabled").and_then(Value::as_bool) == Some(false))
                .map(|(id, _)| id.to_ascii_lowercase())
                .collect()
        })
    })
    .unwrap_or_default();
    disabled.sort();
    disabled.dedup();

    let (mut surfaces, mut stale_mcp) = (Vec::new(), Vec::new());
    for (label, dir) in [
        ("Desktop", g_root.join("antigravity/mcp")),
        ("CLI", g_root.join("antigravity-cli/mcp")),
        ("ACP", g_root.join("antigravity-acp/mcp")),
    ] {
        let Some(srvs) = read_dir_bounded(&dir, deadline, &mut partial) else {
            continue;
        };
        let (mut cnt, mut tot_b) = (0usize, 0u64);
        for srv in srvs {
            if !srv.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            cnt += 1;
            let (mut sb, mut sf) = (0u64, 0usize);
            for f in read_dir_bounded(&srv.path(), deadline, &mut partial)
                .into_iter()
                .flatten()
            {
                if f.file_type().is_ok_and(|ft| ft.is_file())
                    && let Ok(st) = fs::metadata(f.path())
                {
                    sb = sb.saturating_add(st.len());
                    sf += 1;
                }
            }
            tot_b = tot_b.saturating_add(sb);
            if sb > 0 {
                let sname = srv.file_name().to_string_lossy().into_owned();
                let low = sname.to_ascii_lowercase();
                if let Some(id) = disabled
                    .iter()
                    .find(|id| low == **id || low.starts_with(&format!("{id}_")))
                {
                    stale_mcp.push(json!({"surface": label, "serverDir": sname, "pluginId": id, "bytes": sb, "files": sf}));
                }
            }
        }
        if cnt > 0 || tot_b > 0 {
            surfaces.push(json!({"label": label, "serverCount": cnt, "totalBytes": tot_b}));
        }
    }
    let cli_app = g_root.join(CLI_APP_DIR);
    let cli_skills = measure_cli_skills(&cli_app, deadline, None);
    let plan_rules = cli_app
        .is_dir()
        .then(|| missing_plan_rules(&cli_app))
        .flatten();
    partial |= cli_skills.as_ref().is_some_and(|s| s.partial);
    let agy_fixes_cli_skills = agy_version_fixes_cli_skills(agy_version);
    json!({
        "ruleCapBytes": ANTIGRAVITY_RULE_CAP_BYTES,
        "oversizedRules": oversized.into_iter().map(|(l, b, t)| json!({"label": l, "bytes": b, "truncatedBytes": t})).collect::<Vec<_>>(),
        "nearCapRules": near_cap.into_iter().map(|(l, b)| json!({"label": l, "bytes": b})).collect::<Vec<_>>(),
        "mcpSurfaces": surfaces, "staleDisabledMcp": stale_mcp,
        "cliSkills": cli_skills.map(|s| json!({
            "dir": s.dir.to_string_lossy(), "skills": s.skills, "descriptionBytes": s.description_bytes,
            "warnBytes": CLI_SKILLS_WARN_BYTES,
            "mayHideMcpTools": s.may_hide_mcp_tools() && !agy_fixes_cli_skills,
            "partial": s.partial,
        })),
        "cliPlanMode": plan_rules.map(|missing| json!({
            "settings": cli_app.join(CLI_SETTINGS_FILE).to_string_lossy(), "missingRules": missing,
        })),
        "partial": partial,
    })
}
