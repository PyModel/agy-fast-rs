//! Spill-cache inspection and concise text rendering for `doctor` / `status`.

use std::fs;
use std::path::Path;
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::phase2::benchmark::suggest::TuningRecommendation;

use super::super::updater::InstallKind;
use super::{
    INSTALLER_VERSION, SPILL_SCAN_MAX_ENTRIES, SPILL_TTL_MS, config, doctor::host_files,
    format_byte_size, is_safe_owned_entry, lstat_safe, now_epoch_ms,
};

static SPILL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^spill-\d+-[a-z0-9_-]+-[0-9a-f]+\.txt$").ok());

#[must_use]
#[optimize(size)]
pub fn inspect_spill_cache() -> Value {
    let probe = config::probe_safe_cache_bool_flag(
        "AGY_FAST_SPILL",
        "spill",
        true,
        |r| {
            Some(!matches!(
                r.to_ascii_lowercase().as_str(),
                "0" | "off" | "false" | "no"
            ))
        },
        config::parse_spill_value,
    );
    let now = u64::try_from(now_epoch_ms()).unwrap_or(u64::MAX);
    let (mut files, mut bytes, mut expired, mut truncated, mut unsafe_path) =
        (0usize, 0u64, 0usize, false, probe.unsafe_path);
    if let Some(ref sd) = probe.safe_dir {
        let dir = sd.join("spills");
        if let Some(st) = lstat_safe(&dir) {
            if !is_safe_owned_entry(&st, "dir") {
                unsafe_path = true;
            } else if let Ok(real) = fs::canonicalize(&dir)
                && let Ok(iter) = fs::read_dir(&real)
            {
                let names: Vec<String> = iter
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                truncated = names.len() > SPILL_SCAN_MAX_ENTRIES;
                let cutoff = now.saturating_sub(SPILL_TTL_MS);
                for name in names.into_iter().take(SPILL_SCAN_MAX_ENTRIES) {
                    if !SPILL_RE.as_ref().is_some_and(|re| re.is_match(&name)) {
                        continue;
                    }
                    let Some(fst) = lstat_safe(&real.join(&name))
                        .filter(|s| !s.file_type().is_symlink() && s.is_file())
                    else {
                        continue;
                    };
                    files += 1;
                    bytes = bytes.saturating_add(fst.len());
                    let mt = fst
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                    if mt < cutoff {
                        expired += 1;
                    }
                }
            }
        }
    }
    let mut out = json!({
        "enabled": probe.enabled, "source": probe.source, "envValue": probe.env_value,
        "cacheDir": probe.paths.as_ref().map(|p| p.cache_dir.to_string_lossy().into_owned()),
        "spillDir": probe.paths.as_ref().map(|p| p.spill_dir.to_string_lossy().into_owned()),
        "fileCount": files, "totalBytes": bytes, "expiredCount": expired,
        "orphanedStagingCount": 0, "truncatedScan": truncated, "unsafePath": unsafe_path,
    });
    if probe.has_raw_env
        && let Some(m) = out.as_object_mut()
    {
        m.insert("envOverride".into(), json!("AGY_FAST_SPILL"));
    }
    out
}

fn format_install_kind(kind: InstallKind, is_symlink: bool) -> &'static str {
    if is_symlink {
        InstallKind::Symlink.as_str()
    } else {
        kind.as_str()
    }
}

#[optimize(size)]
pub(crate) fn print_doctor_text_report(
    rep: &Map<String, Value>,
    scope: &str,
    (install_kind, is_symlink): (InstallKind, bool),
    explicit_rg: Option<&Path>,
    tool_diff: (&[String], &[String]),
    check_storage: bool,
    tuning: Option<&[TuningRecommendation]>,
) {
    let (missing, unexpected) = tool_diff;
    let s = |k: &str| rep.get(k).and_then(Value::as_str).unwrap_or("");
    let b = |k: &str| rep.get(k).and_then(Value::as_bool).unwrap_or(false);
    let sub = |o: &str, k: &str| rep.get(o).and_then(|v| v.get(k));
    let ss = |o: &str, k: &str| sub(o, k).and_then(Value::as_str).unwrap_or("");
    let su = |o: &str, k: &str| sub(o, k).and_then(Value::as_u64).unwrap_or(0);
    let sb = |o: &str, k: &str| sub(o, k).and_then(Value::as_bool).unwrap_or(false);
    let kind = format_install_kind(install_kind, is_symlink);
    let rg = explicit_rg.map_or_else(
        || {
            if b("ripgrep") {
                "pure-Rust (rg on PATH)".into()
            } else {
                "pure-Rust".into()
            }
        },
        |p| format!("pure-Rust (AGY_FAST_RG_PATH={})", p.display()),
    );
    let tools: Vec<&str> = rep
        .get("mcpTools")
        .and_then(Value::as_array)
        .map_or_default(|a| a.iter().filter_map(Value::as_str).collect());
    let mcp_line = if let Some(err) = rep.get("mcpError").and_then(Value::as_str) {
        format!("FAILED ({err})")
    } else if missing.is_empty() && unexpected.is_empty() {
        format!("OK ({} tools: {})", tools.len(), tools.join(", "))
    } else {
        format!(
            "FAILED (missing: {}; unexpected: {})",
            missing.join(", "),
            unexpected.join(", ")
        )
    };
    let hook_line = if let Some(err) = rep.get("hookError").and_then(Value::as_str) {
        format!("FAILED ({err})")
    } else {
        let hb = rep.get("hookBytes").and_then(Value::as_u64).unwrap_or(0);
        let ms = rep
            .get("hookLatencyMs")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        format!(
            "{} ({ms}ms, {hb} bytes)",
            if hb > 0 { "OK" } else { "EMPTY (FAILED)" }
        )
    };
    let on = |v| if v { "on" } else { "off" };
    println!(
        "agy-fast health check:\n  - Plugin path : {} (v{}, rust v{}, {kind}, search: {rg})",
        s("targetDir"),
        s("version"),
        sub("versions", "binary")
            .and_then(Value::as_str)
            .unwrap_or("unverified")
    );
    if !ss("versions", "remedy").is_empty() {
        println!(
            "  - Version     : {} {} (CLI v{INSTALLER_VERSION}, manifest v{}, MCP binary v{}); {}",
            if ss("versions", "status") == "stale-binary" {
                "FAILED"
            } else {
                "WARNING"
            },
            ss("versions", "status"),
            ss("versions", "manifest"),
            ss("versions", "binary"),
            ss("versions", "remedy")
        );
    }
    if !s("mcpCommand").is_empty() {
        println!("  - MCP command : {}", s("mcpCommand"));
    }
    for problem in rep
        .get("problems")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        println!("  - Plugin      : FAILED ({problem})");
    }
    println!("  - MCP server  : {mcp_line}");
    println!(
        "  - Tool loading: {} ({}/{} eager) | Rules: {} ({}, ~{} tok) | Host: {} ({})",
        ss("toolLoading", "effective"),
        su("toolLoading", "eagerCount"),
        su("toolLoading", "expectedCount"),
        ss("rulesProfile", "installed"),
        format_byte_size(su("rulesProfile", "bytes")),
        su("rulesProfile", "estimatedTokens"),
        ss("hostCompat", "editsFormat"),
        ss("hostCompat", "activeEditsSchemaType")
    );
    if sb("toolLoading", "acpEagerRisk") {
        println!(
            "      Warning: ACP (1.5.25+) may fail on eager MCP tools; use --tool-loading lazy."
        );
    }
    println!("  - SessionStart: {hook_line}");
    let old_rules = match su("swarmRules", "activeCount") {
        0 => String::new(),
        count => format!(" ({count} old GEMINI.md blocks)"),
    };
    println!(
        "  - Runtime opts: spill={} ({}f, {}) | swarmRules={}{old_rules} | routing={} | telemetry={} (24h: {} calls/{} err) | update={} ({}h, {})",
        on(sb("spillCache", "enabled")),
        su("spillCache", "fileCount"),
        format_byte_size(su("spillCache", "totalBytes")),
        on(sb("swarmRules", "enabled")),
        on(sb("routingReminders", "enabled")),
        on(sb("telemetry", "enabled")),
        su("telemetry", "calls"),
        su("telemetry", "recentErrors"),
        ss("updater", "mode"),
        sub("updater", "intervalHours").map_or_else(|| "4".into(), Value::to_string),
        ss("updater", "channel")
    );

    if (sb("routingReminders", "enabled") || sb("swarmRules", "enabled"))
        && !sb("routingReminders", "hookInstalled")
    {
        println!(
            "      Warning: hooks.json does not run the routing hook on every event; run '{}'.",
            host_files::repair_command(scope)
        );
    }

    for warning in rep
        .get("warnings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        println!("  - Warning     : {warning}");
    }

    if b("agyCli") {
        let val = match rep.get("agyValidated").and_then(Value::as_bool) {
            Some(true) => "PASSED (--strict)",
            Some(false) => "FAILED",
            None => "skipped",
        };
        let plug = rep
            .get("agyPluginEnabled")
            .and_then(Value::as_bool)
            .map_or_else(String::new, |en| {
                let src = rep
                    .get("agyPluginSource")
                    .and_then(Value::as_str)
                    .filter(|x| !x.is_empty())
                    .unwrap_or("unmanaged; run 'agy-fast install --force'");
                format!(
                    " | plugin={} (source: {src})",
                    if en { "enabled" } else { "DISABLED" }
                )
            });
        println!("  - agy CLI     : validate={val}{plug}");
    }
    if sb("workspaceShadow", "shadowsGlobal") {
        println!(
            "  - Workspace   : WARNING project plugin at {} shadows global install",
            ss("workspaceShadow", "projectPluginPath")
        );
    } else if sb("workspaceShadow", "repoRootUnloaded") {
        println!(
            "  - Workspace   : repo checkout root (Antigravity loads Plugins > Installed > agy-fast)"
        );
    }
    if let Some(shims) = rep
        .get("binShims")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let items: Vec<String> = shims
            .iter()
            .map(|x| {
                let (n, st) = (
                    x.get("name").and_then(Value::as_str).unwrap_or(""),
                    x.get("status").and_then(Value::as_str).unwrap_or(""),
                );
                if st == "external" {
                    format!(
                        "{n}=external ({})",
                        x.get("shimDir").and_then(Value::as_str).unwrap_or("")
                    )
                } else {
                    format!("{n}={st}")
                }
            })
            .collect();
        println!("  - Bin shims   : {}", items.join(", "));
    }
    for iso in rep
        .get("isolatedProfiles")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        println!(
            "  - {}: {} ({})",
            iso.get("label").and_then(Value::as_str).unwrap_or(""),
            iso.get("status").and_then(Value::as_str).unwrap_or(""),
            iso.get("pluginDir").and_then(Value::as_str).unwrap_or("")
        );
    }
    let tot = su("localStorage", "totalTrackedBytes");
    if tot > 0 || su("localStorage", "brainSessionDirs") > 0 {
        println!(
            "  - Local data  : {} ({} DBs, {} brain, {} >60d stale)",
            format_byte_size(tot),
            su("localStorage", "conversationDbFiles"),
            su("localStorage", "brainSessionDirs"),
            su("localStorage", "staleSessions60d")
        );
    }
    let ov = sub("hostHygiene", "oversizedRules")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let sm = sub("hostHygiene", "staleDisabledMcp")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if ov > 0 || sm > 0 {
        println!("  - Host hygiene: {ov} oversized rule(s) >24KB, {sm} stale disabled MCP dir(s)");
    }
    if let Some(skills) = sub("hostHygiene", "cliSkills")
        .filter(|v| v.get("mayHideMcpTools").and_then(Value::as_bool) == Some(true))
    {
        let n = |k: &str| skills.get(k).and_then(Value::as_u64).unwrap_or(0);
        println!(
            "  - CLI skills  : WARNING {} skill(s) with {} of descriptions in {} can hide all MCP tools from agy CLI sessions; keep them in config/skills only",
            n("skills"),
            format_byte_size(n("descriptionBytes")),
            skills.get("dir").and_then(Value::as_str).unwrap_or("")
        );
    }
    if let Some(plan) = sub("hostHygiene", "cliPlanMode") {
        let missing: Vec<String> = plan
            .get("missingRules")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(Value::to_string)
            .collect();
        if !missing.is_empty() {
            println!(
                "  - Plan mode   : a headless plan-mode run (agy -p --mode plan) ends without an answer at its first agy-fast call; to approve the read-only tools, add {} to permissions.allow in {}, and remove \"ask\" and \"deny\" rules that cover them",
                missing.join(", "),
                plan.get("settings").and_then(Value::as_str).unwrap_or("")
            );
        }
    }
    if check_storage {
        println!("  - Swarm brief : agy-fast swarm-brief{scope}");
    }
    if let Some(recs) = tuning {
        if recs.is_empty() {
            println!("  - Tuning      : OK (no config recommendations)");
        } else {
            for rec in recs {
                println!(
                    "  - Tuning [{}] : {} -> {} ({})",
                    rec.severity, rec.id, rec.command, rec.evidence
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::format_install_kind;
    use crate::phase2::updater::InstallKind;

    #[test]
    fn format_install_kind_uses_accurate_kind_and_preserves_symlink() {
        assert_eq!(format_install_kind(InstallKind::Copied, false), "copied");
        assert_eq!(
            format_install_kind(InstallKind::GitClone, false),
            "git-clone"
        );
        assert_eq!(
            format_install_kind(InstallKind::GitDirty, false),
            "git-dirty"
        );
        assert_eq!(format_install_kind(InstallKind::Symlink, false), "symlink");
        assert_eq!(
            format_install_kind(InstallKind::DevSource, false),
            "dev-source"
        );
        assert_eq!(format_install_kind(InstallKind::GitClone, true), "symlink");
        assert_eq!(format_install_kind(InstallKind::Copied, true), "symlink");
    }
}
