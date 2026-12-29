//! `AGENTS.md` / `AGENTS.local.md` preservation, `--rules-profile default|compact`,
//! `swarm-brief` subcommand, and `swarm-rules-state.json` inspection/cleanup.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{
    EXPECTED_MCP_TOOLS, InstallerOptions, MAX_CONFIG_FILE_BYTES, MAX_LOCAL_RULE_BYTES,
    SPILL_CONFIG_MAX_BYTES, agy_cli, config, escape_posix_double_quoted, lstat_safe, mcp_config,
    read_file_nofollow_bounded_string, write_file_atomically,
};
use crate::utils::fs_utils::{
    ResolvedCacheDir, main_home_cache_dir, read_regular_file_nofollow_bounded,
    resolve_agy_fast_cache_dir,
};
use crate::utils::rules_profile::{
    RulesProfile, detect_installed_rules_profile, parse_rules_profile, render_compact_plugin_rules,
};
use crate::utils::swarm_rules::{
    SWARM_RULES_END_MARKER, SWARM_RULES_EXCLUDE_END, SWARM_RULES_EXCLUDE_START,
    SWARM_RULES_START_MARKER, SWARM_RULES_STATE_FILENAME, acquire_swarm_rules_lock,
    is_safe_git_exclude_path, strip_exclude_entry, strip_marked_block,
};

type GeminiHomeEnv = HashMap<String, String>;

#[derive(Debug, Clone)]
pub struct PreservedLocalRule {
    pub name: String,
    pub content: Vec<u8>,
    pub mode: u32,
}

#[derive(Debug, Clone)]
pub struct SkippedLocalRule {
    pub name: String,
    pub bytes: Option<u64>,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SwarmCleanupSummary {
    pub cleaned_files: usize,
    pub deleted_files: usize,
    pub cleaned_excludes: usize,
    pub remaining_entries: usize,
}

pub fn parse_rules_profile_value(raw: &str) -> Option<&'static str> {
    parse_rules_profile(Some(raw)).map(RulesProfile::as_str)
}

#[must_use]
pub const fn estimate_rule_tokens(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.len().div_ceil(4)
    }
}

fn is_valid_local_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name.to_ascii_lowercase().ends_with(".local.md")
        && name.len() > ".local.md".len()
        && !name.contains(['/', '\\', '\0'])
        && Path::new(name)
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            == Some(name)
}

#[must_use]
pub fn snapshot_local_rule_files(
    plugin_dir: &Path,
) -> (Vec<PreservedLocalRule>, Vec<SkippedLocalRule>) {
    let (mut preserved, mut skipped) = (Vec::new(), Vec::new());
    let rules_dir = plugin_dir.join("rules");
    if lstat_safe(plugin_dir).is_none_or(|st| st.file_type().is_symlink() || !st.is_dir())
        || lstat_safe(&rules_dir).is_none_or(|st| st.file_type().is_symlink() || !st.is_dir())
    {
        return (preserved, skipped);
    }
    let lim = format!("exceeds {}KB limit", MAX_LOCAL_RULE_BYTES / 1024);
    if let Ok(entries) = fs::read_dir(&rules_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_valid_local_name(&name) {
                continue;
            }
            let full = rules_dir.join(&name);
            let Some(st) = lstat_safe(&full) else {
                continue;
            };
            if st.file_type().is_symlink() {
                skipped.push(SkippedLocalRule {
                    name,
                    bytes: None,
                    reason: "symlink".into(),
                });
                continue;
            }
            if !st.is_file() {
                continue;
            }
            if st.len() > MAX_LOCAL_RULE_BYTES {
                skipped.push(SkippedLocalRule {
                    name,
                    bytes: Some(st.len()),
                    reason: lim.clone(),
                });
                continue;
            }
            let content =
                match read_regular_file_nofollow_bounded(&full, MAX_LOCAL_RULE_BYTES, false) {
                    Ok(c) if (c.len() as u64) <= MAX_LOCAL_RULE_BYTES => c,
                    Ok(c) => {
                        skipped.push(SkippedLocalRule {
                            name,
                            bytes: Some(c.len() as u64),
                            reason: lim.clone(),
                        });
                        continue;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => {
                        skipped.push(SkippedLocalRule {
                            name,
                            bytes: None,
                            reason: lim.clone(),
                        });
                        continue;
                    }
                    Err(_) => {
                        skipped.push(SkippedLocalRule {
                            name,
                            bytes: None,
                            reason: "unreadable".into(),
                        });
                        continue;
                    }
                };
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                (st.permissions().mode() & 0o777) | 0o600
            };
            #[cfg(not(unix))]
            let mode = 0o644;
            preserved.push(PreservedLocalRule {
                name,
                content,
                mode,
            });
        }
    }
    preserved.sort_by(|a, b| a.name.cmp(&b.name));
    skipped.sort_by(|a, b| a.name.cmp(&b.name));
    (preserved, skipped)
}

pub fn restore_local_rule_files(
    plugin_dir: &Path,
    preserved: &[PreservedLocalRule],
) -> Result<(Vec<String>, Vec<String>), String> {
    let (mut restored, mut kept) = (Vec::new(), Vec::new());
    if preserved.is_empty() {
        return Ok((restored, kept));
    }
    let rules_dir = plugin_dir.join("rules");
    if lstat_safe(&rules_dir).is_some_and(|st| st.file_type().is_symlink()) {
        return Err(format!(
            "Refusing to restore local rules into symlinked directory {}",
            rules_dir.display()
        ));
    }
    fs::create_dir_all(&rules_dir)
        .map_err(|e| format!("Failed to create rules dir {}: {e}", rules_dir.display()))?;
    for file in preserved {
        if !is_valid_local_name(&file.name) {
            return Err(format!(
                "Refusing to restore local rule with unsafe filename: {}",
                file.name
            ));
        }
        let dst = rules_dir.join(&file.name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(if file.mode == 0 {
                0o600
            } else {
                file.mode & 0o777
            });
        }
        let mut fh = match opts.open(&dst) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                kept.push(file.name.clone());
                continue;
            }
            Err(e) => {
                return Err(format!(
                    "Failed to restore local rule {}: {e}",
                    dst.display()
                ));
            }
        };
        if let Err(e) = fh.write_all(&file.content) {
            drop(fh);
            let _ = fs::remove_file(&dst);
            return Err(format!(
                "Failed to restore local rule {}: {e}",
                dst.display()
            ));
        }
        #[cfg(unix)]
        if file.mode != 0 {
            use std::os::unix::fs::PermissionsExt;
            let _ = fh.set_permissions(fs::Permissions::from_mode(file.mode & 0o777));
        }
        restored.push(file.name.clone());
    }
    Ok((restored, kept))
}

pub fn apply_rules_profile_to_copied_plugin_dir(
    plugin_dir: &Path,
    rules_profile: &str,
    default_source_path: Option<&Path>,
) -> Result<(bool, Option<&'static str>), String> {
    if let Some(r) = config::copied_plugin_skip_reason(plugin_dir) {
        return Ok((false, Some(r)));
    }
    if ["rules", "scripts"]
        .iter()
        .any(|d| lstat_safe(&plugin_dir.join(d)).is_some_and(|st| st.file_type().is_symlink()))
    {
        return Ok((false, Some("symlink")));
    }
    let eff = parse_rules_profile_value(rules_profile).unwrap_or("default");
    let (rules_path, backup_path) = (
        plugin_dir.join("rules/AGENTS.md"),
        plugin_dir.join("scripts/.rules-default.md"),
    );
    let current = read_file_nofollow_bounded_string(&rules_path, MAX_CONFIG_FILE_BYTES, false).ok();
    let (mut def_text, mut from_bak, mut bak_err) = (None, false, None);
    let src_bak = default_source_path.and_then(|dsp| {
        let p = dsp.parent()?;
        (p.file_name().and_then(std::ffi::OsStr::to_str) == Some("rules"))
            .then(|| p.parent().map(|r| r.join("scripts/.rules-default.md")))
            .flatten()
    });
    for cand in [
        default_source_path,
        src_bak.as_deref(),
        Some(rules_path.as_path()),
        Some(backup_path.as_path()),
    ]
    .into_iter()
    .flatten()
    {
        let txt = if cand == rules_path.as_path() {
            current.clone()
        } else if cand == backup_path.as_path() {
            match read_file_nofollow_bounded_string(cand, MAX_CONFIG_FILE_BYTES, false) {
                Ok(t) => Some(t),
                Err(e) => {
                    if lstat_safe(cand).is_some() {
                        bak_err = Some(e.to_string());
                    }
                    None
                }
            }
        } else {
            read_file_nofollow_bounded_string(cand, MAX_CONFIG_FILE_BYTES, false).ok()
        };
        if let Some(t) = txt
            && detect_installed_rules_profile(Some(&t)) == RulesProfile::Default
        {
            (def_text, from_bak) = (Some(t), cand == backup_path.as_path());
            break;
        }
    }
    let write_dir = |dst: &Path, body: &str| -> Result<(), String> {
        if let Some(p) = dst.parent() {
            fs::create_dir_all(p)
                .map_err(|e| format!("Failed to create dir {}: {e}", p.display()))?;
        }
        write_file_atomically(dst, body, Some(0o644))
    };
    if eff == "compact" {
        if let Some(ref d) = def_text
            && !from_bak
        {
            write_dir(&backup_path, d)?;
        }
        let compact = render_compact_plugin_rules();
        if current.as_deref() != Some(compact.as_str()) {
            write_dir(&rules_path, &compact)?;
        }
        return Ok((true, None));
    }
    let def_str = if let Some(d) = def_text {
        d
    } else if let Some(e) = bak_err {
        return Err(format!(
            "Failed to read saved default rules backup {}: {e}",
            backup_path.display()
        ));
    } else if lstat_safe(&backup_path).is_some() {
        return Err(format!(
            "Saved default rules backup {} does not contain a valid default rules profile.",
            backup_path.display()
        ));
    } else {
        super::bundle::embedded_default_rules().into()
    };
    if current.as_deref() != Some(def_str.as_str()) {
        write_dir(&rules_path, &def_str)?;
    }
    let _ = fs::remove_file(&backup_path);
    Ok((true, None))
}

pub fn render_swarm_brief(selected_tools: Option<&[String]>, mcp_entry_posix: &str) -> String {
    let en: HashSet<&str> = selected_tools.map_or_else(
        || EXPECTED_MCP_TOOLS.iter().copied().collect(),
        |l| l.iter().map(String::as_str).collect(),
    );
    let rows = [
        (
            "batch_search",
            "search",
            "- `search`: `--cli search --path src --text \"foo\" --git \"status --short\"`",
        ),
        (
            "quick_outline",
            "outline",
            "- `outline`: `--cli outline src/a.ts src/b.ts`",
        ),
        (
            "read_slices",
            "slice",
            "- `slice`: `--cli slice src/a.ts:1-60,90-120` (positional `path:s-e`)",
        ),
        (
            "apply_edits",
            "edit",
            "- `edit`: `--cli edit --best-effort --from-file edits.json` (omit bounds on unique blocks)",
        ),
        (
            "run_checks",
            "check",
            "- `check`: `--cli check --compact \"cmd1\" \"cmd2\"`",
        ),
    ];
    let sub: Vec<&str> = rows
        .iter()
        .filter_map(|&(t, s, _)| en.contains(t).then_some(s))
        .collect();
    let eref = if cfg!(windows) {
        mcp_entry_posix.to_string()
    } else {
        escape_posix_double_quoted(mcp_entry_posix)
    };
    let mut lines = vec![
        "## Worker CLI Tooling (agy-fast --cli)".into(),
        format!(
            "- When MCP tools/rules are not mounted, batch multi-op calls via `\"{eref}\" --cli <{}> ...`:",
            sub.join("|")
        ),
    ];
    for (t, _, l) in rows {
        if en.contains(t) {
            lines.push(l.into());
        }
    }
    format!("{}\n", lines.join("\n"))
}

pub fn run_swarm_brief(opts: &InstallerOptions) -> Result<(), String> {
    let tools: Option<Vec<String>> = (!opts.tool_profile.is_empty() && opts.tool_profile != "full")
        .then(|| super::tool_profile_tools(&opts.tool_profile))
        .flatten()
        .map(|s| s.iter().map(|t| (*t).to_string()).collect());
    let (posix, exists) = mcp_config::resolve_mcp_entry_posix(opts);
    if !exists && !opts.quiet {
        eprintln!(
            "Warning: MCP server entrypoint not found at {posix} (run 'install' or build first)."
        );
    }
    print!("{}", render_swarm_brief(tools.as_deref(), &posix));
    Ok(())
}

pub fn inspect_swarm_rules_status() -> Value {
    let probe = config::probe_safe_cache_bool_flag(
        "AGY_FAST_SWARM_RULES",
        "swarmRules",
        false,
        config::parse_swarm_rules_flag_value,
        config::parse_swarm_rules_value,
    );
    let (mut tracked, mut active) = (0usize, 0usize);
    let sp: Option<PathBuf> = probe
        .safe_dir
        .as_ref()
        .or_else(|| probe.paths.as_ref().map(|p| &p.cache_dir))
        .map(|d| d.join(SWARM_RULES_STATE_FILENAME));
    if let Some(ref p) = sp
        && probe.safe_dir.is_some()
        && let Ok(raw) = read_file_nofollow_bounded_string(p, SPILL_CONFIG_MAX_BYTES * 4, true)
        && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
        && let Some(es) = parsed.get("entries").and_then(Value::as_array)
    {
        tracked = es.len();
        active = es
            .iter()
            .filter(|e| {
                e.get("filePath")
                    .and_then(Value::as_str)
                    .and_then(|fp| lstat_safe(Path::new(fp)))
                    .is_some_and(|st| !st.file_type().is_symlink() && st.is_file())
            })
            .count();
    }
    let mut out = json!({
        "enabled": probe.enabled, "source": probe.source, "envValue": probe.env_value,
        "trackedCount": tracked, "activeCount": active, "statePath": sp.map(|p| p.to_string_lossy().into_owned()),
    });
    if probe.has_raw_env
        && let Some(m) = out.as_object_mut()
    {
        m.insert("envOverride".into(), json!("AGY_FAST_SWARM_RULES"));
    }
    out
}

/// Remove the Swarm CLI blocks that session starts wrote into workspaces.
///
/// Each Gemini home tracks the blocks it wrote. `every_home` also covers the homes that
/// follow the settings of this one: `~/.gemini` and the isolated ACP profiles.
pub fn cleanup_tracked_swarm_rules(every_home: bool) -> SwarmCleanupSummary {
    let mut homes = Vec::from_iter(resolve_agy_fast_cache_dir(
        None::<&GeminiHomeEnv>,
        None,
        true,
    ));
    if every_home && config::env_trimmed("AGY_FAST_CACHE_DIR").is_none() {
        homes.extend(main_home_cache_dir(None::<&GeminiHomeEnv>));
        let isolated = agy_cli::discover_isolated_plugin_dirs(&config::get_global_plugin_dir());
        homes.extend(isolated.iter().filter_map(|iso| {
            let root = iso.gemini_root.to_string_lossy().into_owned();
            let env = GeminiHomeEnv::from([("GEMINI_HOME".to_owned(), root)]);
            resolve_agy_fast_cache_dir(Some(&env), None, false)
        }));
    }
    let mut total = SwarmCleanupSummary::default();
    let mut seen = HashSet::new();
    for home in homes {
        if seen.insert(home.cache_dir.clone()) {
            let cleaned = cleanup_tracked_home(&home);
            total.cleaned_files += cleaned.cleaned_files;
            total.deleted_files += cleaned.deleted_files;
            total.cleaned_excludes += cleaned.cleaned_excludes;
            total.remaining_entries += cleaned.remaining_entries;
        }
    }
    total
}

fn cleanup_tracked_home(home: &ResolvedCacheDir) -> SwarmCleanupSummary {
    let mut s = SwarmCleanupSummary::default();
    let Some(safe) = config::verify_safe_cache_dir(&home.cache_dir, &home.strict_dirs).safe_dir
    else {
        return s;
    };
    // Each home is locked and released separately, including across aliased profiles.
    let Some(_guard) = acquire_swarm_rules_lock(&safe) else {
        eprintln!("Could not lock Swarm CLI rules for cleanup. Retry after other sessions finish.");
        return s;
    };
    let sp = safe.join(SWARM_RULES_STATE_FILENAME);
    let Some(entries) = read_file_nofollow_bounded_string(&sp, SPILL_CONFIG_MAX_BYTES * 4, true)
        .ok()
        .and_then(|r| serde_json::from_str::<Value>(&r).ok())
        .and_then(|v| v.get("entries").and_then(Value::as_array).cloned())
    else {
        return s;
    };
    let is_reg =
        |p: &Path| lstat_safe(p).is_some_and(|st| !st.file_type().is_symlink() && st.is_file());
    let mut rem = Vec::new();
    for entry in entries {
        let Some(fp_s) = entry.get("filePath").and_then(Value::as_str) else {
            continue;
        };
        let (fp, created) = (
            Path::new(fp_s),
            entry
                .get("createdFile")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        );
        let ok: Result<(), ()> = (|| {
            if is_reg(fp) {
                let raw = read_file_nofollow_bounded_string(fp, MAX_CONFIG_FILE_BYTES, false)
                    .map_err(|_| ())?;
                let res =
                    strip_marked_block(&raw, SWARM_RULES_START_MARKER, SWARM_RULES_END_MARKER);
                if res.removed {
                    if created && res.is_empty {
                        fs::remove_file(fp).map_err(|_| ())?;
                        s.deleted_files += 1;
                    } else {
                        write_file_atomically(fp, &res.content, None).map_err(|_| ())?;
                        s.cleaned_files += 1;
                    }
                }
            }
            if let Some(ep) = entry
                .get("excludePath")
                .and_then(Value::as_str)
                .map(Path::new)
            {
                if fs::symlink_metadata(ep).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    return Ok(());
                }
                if !is_safe_git_exclude_path(ep) {
                    return Err(());
                }
                let ex = read_file_nofollow_bounded_string(ep, MAX_CONFIG_FILE_BYTES, false)
                    .map_err(|_| ())?;
                let item = entry
                    .get("excludeEntry")
                    .and_then(Value::as_str)
                    .map_or("", str::trim);
                let (changed, next) = if item.is_empty() {
                    let r =
                        strip_marked_block(&ex, SWARM_RULES_EXCLUDE_START, SWARM_RULES_EXCLUDE_END);
                    (r.removed, r.content)
                } else {
                    strip_exclude_entry(&ex, item)
                };
                if changed {
                    if !is_safe_git_exclude_path(ep) {
                        return Err(());
                    }
                    write_file_atomically(ep, &next, None).map_err(|_| ())?;
                    s.cleaned_excludes += 1;
                }
            }
            Ok(())
        })();
        if ok.is_err() {
            rem.push(entry);
        }
    }
    s.remaining_entries = rem.len();
    if rem.is_empty() {
        let _ = fs::remove_file(&sp);
    } else if let Ok(txt) = serde_json::to_string_pretty(&json!({"version": 1, "entries": rem})) {
        let _ = write_file_atomically(&sp, &format!("{txt}\n"), Some(0o600));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swarm_rules_failed_opt_out_retries_exclude_cleanup() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = fs::canonicalize(tmp.path())?;
        let home = ResolvedCacheDir {
            cache_dir: cache.clone(),
            target_dir: cache.clone(),
            strict_dirs: vec![cache.clone()],
        };
        let sp = cache.join(SWARM_RULES_STATE_FILENAME);
        let path = cache.join("GEMINI.md");
        let exclude = cache.join(".git/info/exclude");
        fs::create_dir_all(cache.join(".git/info"))?;
        fs::write(cache.join(".git/HEAD"), "ref: refs/heads/main\n")?;
        fs::write(&exclude, [0xff])?;
        let state = json!({
            "version": 1,
            "entries": [{
                "filePath": path,
                "excludePath": exclude,
                "excludeEntry": "/GEMINI.md"
            }]
        });
        fs::write(&sp, state.to_string())?;
        assert_eq!(cleanup_tracked_home(&home).remaining_entries, 1);
        assert!(sp.is_file());
        fs::write(
            &exclude,
            format!("{SWARM_RULES_EXCLUDE_START}\n/GEMINI.md\n{SWARM_RULES_EXCLUDE_END}\n"),
        )?;
        #[cfg(unix)]
        {
            let info = cache.join(".git/info");
            let outside = cache.join("outside");
            fs::rename(&info, &outside)?;
            std::os::unix::fs::symlink(&outside, &info)?;
            assert_eq!(cleanup_tracked_home(&home).remaining_entries, 1);
            assert!(fs::read_to_string(&exclude)?.contains("/GEMINI.md"));
            fs::remove_file(&info)?;
            fs::rename(outside, info)?;
        }
        assert_eq!(cleanup_tracked_home(&home).cleaned_excludes, 1);
        assert_eq!(fs::read_to_string(exclude)?.trim(), "");
        assert!(!sp.exists());
        Ok(())
    }

    #[test]
    fn strip_exclude_entry_ignores_end_marker_before_start() {
        let with_sibling = format!(
            "{SWARM_RULES_EXCLUDE_END}\n{SWARM_RULES_EXCLUDE_START}\nGEMINI.md\nOTHER.md\n{SWARM_RULES_EXCLUDE_END}\n"
        );
        let (changed, next) = strip_exclude_entry(&with_sibling, "GEMINI.md");
        assert!(changed);
        assert!(next.starts_with(&format!("{SWARM_RULES_EXCLUDE_END}\n")));
        assert!(next.contains("OTHER.md"));
        assert!(!next.contains("GEMINI.md"));

        let sole_entry = format!(
            "{SWARM_RULES_EXCLUDE_END}\n{SWARM_RULES_EXCLUDE_START}\nGEMINI.md\n{SWARM_RULES_EXCLUDE_END}\n"
        );
        let (changed_sole, next_sole) = strip_exclude_entry(&sole_entry, "GEMINI.md");
        assert!(changed_sole);
        assert!(!next_sole.contains("GEMINI.md"));
        assert!(!next_sole.contains(SWARM_RULES_EXCLUDE_START));
        assert_eq!(next_sole.trim(), SWARM_RULES_EXCLUDE_END);
    }
}
