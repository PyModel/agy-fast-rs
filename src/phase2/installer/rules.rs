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
    GitExcludeLockError, SWARM_RULES_END_MARKER, SWARM_RULES_EXCLUDE_END,
    SWARM_RULES_EXCLUDE_START, SWARM_RULES_START_MARKER, SWARM_RULES_STATE_FILENAME,
    SwarmRulesLockError, has_live_worktree_using_exclude_entry, is_safe_git_exclude_path,
    strip_exclude_entry, strip_marked_block, try_acquire_swarm_rules_lock, try_lock_git_exclude,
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

#[derive(Debug, Clone, Default)]
pub struct SwarmCleanupSummary {
    pub cleaned_files: usize,
    pub deleted_files: usize,
    pub cleaned_excludes: usize,
    /// Tracked entries that a later run has to clean.
    pub remaining_entries: usize,
    /// One line for each path that still has something in place, with the cause.
    pub problems: Vec<String>,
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

#[optimize(size)]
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
///
/// The error names every path that still has something in place and gives the cause. It ends
/// with `retry`, which says what to do next, when a later run can finish the cleanup.
#[optimize(size)]
pub(super) fn cleanup_status(
    every_home: bool,
    retry: &str,
) -> (SwarmCleanupSummary, Result<(), String>) {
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
    let mut failed_homes = 0;
    let mut seen = HashSet::new();
    for home in homes {
        if !seen.insert(home.cache_dir.clone()) {
            continue;
        }
        match cleanup_tracked_home(&home) {
            Ok(cleaned) => {
                total.cleaned_files += cleaned.cleaned_files;
                total.deleted_files += cleaned.deleted_files;
                total.cleaned_excludes += cleaned.cleaned_excludes;
                total.remaining_entries += cleaned.remaining_entries;
                total.problems.extend(cleaned.problems);
            }
            Err(error) => {
                failed_homes += 1;
                total.problems.push(error.to_string());
            }
        }
    }
    let retry = (failed_homes > 0 || total.remaining_entries > 0).then_some(retry);
    let status = cleanup_report(&total.problems, retry);
    (total, status)
}

fn cleanup_report(problems: &[String], retry: Option<&str>) -> Result<(), String> {
    if problems.is_empty() {
        return Ok(());
    }
    // Every problem is listed. Some are reported only once, so none may be cut.
    let mut lines = vec!["Swarm CLI rules cleanup is incomplete:".to_owned()];
    lines.extend(problems.iter().map(|problem| format!("  - {problem}")));
    if let Some(retry) = retry {
        lines.push(format!("Fix these, then {retry}."));
    }
    Err(lines.join("\n"))
}

fn cleanup_tracked_home(home: &ResolvedCacheDir) -> std::io::Result<SwarmCleanupSummary> {
    use std::io::{Error, ErrorKind};

    let mut s = SwarmCleanupSummary::default();
    let check = config::verify_safe_cache_dir(&home.cache_dir, &home.strict_dirs);
    let Some(safe) = check.safe_dir else {
        if !check.unsafe_path
            && fs::symlink_metadata(&home.cache_dir).is_err_and(|e| e.kind() == ErrorKind::NotFound)
        {
            return Ok(s);
        }
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "{}: not a private folder of this user, so agy-fast did not read the Swarm rules state in it. Check its owner and that no part of the path is a link.",
                home.cache_dir.display()
            ),
        ));
    };
    // Each home is locked and released separately, including across aliased profiles.
    let _guard = try_acquire_swarm_rules_lock(&safe).map_err(|miss| match miss {
        SwarmRulesLockError::Busy(lock) => Error::new(
            ErrorKind::WouldBlock,
            format!(
                "{}: held by another agy-fast process. Wait for it to finish.",
                lock.display()
            ),
        ),
        SwarmRulesLockError::Unusable(cause) => Error::other(cause),
    })?;
    let sp = safe.join(SWARM_RULES_STATE_FILENAME);
    let at_state =
        |kind: ErrorKind, cause: String| Error::new(kind, format!("{}: {cause}", sp.display()));
    let not_state = |detail: &dyn std::fmt::Display| {
        at_state(
            ErrorKind::InvalidData,
            format!(
                "not valid Swarm rules state ({detail}), so agy-fast cannot tell which workspaces it lists. Move the file away to start again."
            ),
        )
    };
    let raw = match read_file_nofollow_bounded_string(&sp, SPILL_CONFIG_MAX_BYTES * 4, true) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(s),
        Err(e) => return Err(at_state(e.kind(), format!("could not be read ({e})."))),
        Ok(raw) => raw,
    };
    let mut state: Value =
        serde_json::from_str(raw.trim_start_matches('\u{feff}')).map_err(|e| not_state(&e))?;
    match state.get("version") {
        None => {}
        Some(version) if *version == 1 => {}
        // A newer agy-fast owns this file. Its records must survive an older binary.
        Some(version) if version.as_u64().is_some_and(|v| v > 1) => {
            return Err(at_state(
                ErrorKind::InvalidData,
                format!(
                    "written by a newer agy-fast (state version {version}). Update agy-fast first."
                ),
            ));
        }
        Some(version) => return Err(not_state(&format_args!("version {version}"))),
    }
    let entries = state
        .get_mut("entries")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| not_state(&"no entries list"))?;
    // Clean the tracked workspaces first. One may be the last user of a detached exclusion.
    entries.sort_by_key(|entry| {
        entry
            .get("filePath")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    });
    let mut rem = Vec::new();
    for entry in entries.drain(..) {
        match clean_tracked_entry(&entry, &mut s) {
            Ok(left_in_place) => s.problems.extend(left_in_place),
            Err(pending) => {
                s.problems.push(pending);
                rem.push(entry);
            }
        }
    }
    s.remaining_entries = rem.len();
    if rem.is_empty() {
        fs::remove_file(&sp)
            .map_err(|e| at_state(e.kind(), format!("could not be deleted ({e}).")))?;
    } else {
        *entries = rem;
        let txt = serde_json::to_string(&state)?;
        write_file_atomically(&sp, &format!("{txt}\n"), Some(0o600))
            .map_err(|e| at_state(ErrorKind::Other, format!("could not be updated ({e}).")))?;
    }
    Ok(s)
}

/// Whether nothing is at the path that gave `error`: it is missing, or a folder on the way to
/// it is missing or became a file.
fn is_gone(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Cleans the workspace file and the Git exclusion of one tracked entry.
///
/// `Ok(_)` releases the entry. Its lines name what agy-fast left in place for good, because
/// no later run could clean it. `Err(_)` says why the entry stays for a later run.
fn clean_tracked_entry(entry: &Value, s: &mut SwarmCleanupSummary) -> Result<Vec<String>, String> {
    let text = |key: &str| entry.get(key).and_then(Value::as_str);
    let failed = |path: &Path, what: &str, cause: &dyn std::fmt::Display| {
        format!("{}: {what} ({cause}).", path.display())
    };
    let not_git_exclude = |path: &Path| {
        format!(
            "{}: not a regular file in a Git folder, so agy-fast did not change it.",
            path.display()
        )
    };
    let exclude = text("excludePath").map(Path::new);
    let repo_guard = match exclude {
        Some(path) if !fs::symlink_metadata(path).is_err_and(|e| is_gone(&e)) => {
            Some(try_lock_git_exclude(path).map_err(|miss| match miss {
                GitExcludeLockError::NotGitExclude => not_git_exclude(path),
                GitExcludeLockError::Busy => format!(
                    "{}: another agy-fast process is changing it. Wait for it to finish.",
                    path.display()
                ),
                GitExcludeLockError::Unusable(lock, e) => failed(&lock, "could not be opened", &e),
            })?)
        }
        _ => None,
    };
    // A detached exclusion belongs to a previous workspace at this path, and has no file.
    let file = text("filePath").filter(|fp| !fp.is_empty()).map(Path::new);
    // A Git folder that became a file or a link took its exclusions elsewhere. The record
    // does not say where, so no later run can reach them.
    let mut left_in_place: Vec<String> = exclude
        .filter(|_| repo_guard.is_none())
        .filter(|path| {
            path.parent()
                .and_then(Path::parent)
                .and_then(|git| fs::symlink_metadata(git).ok())
                .is_some_and(|git| !git.is_dir())
        })
        .map(|path| {
            format!(
                "{}: the Git folder moved, so agy-fast could not reach this file and no longer tracks it. If the '{}' line is still in the exclusions of that repository, delete it by hand.",
                path.display(),
                text("excludeEntry").map_or("", str::trim)
            )
        })
        .into_iter()
        .collect();
    // Whether the entry's own path still holds something, which its exclusion then covers.
    let mut occupied = false;
    if let Some(fp) = file {
        match fs::symlink_metadata(fp) {
            Ok(st) if st.is_file() => {
                occupied = true;
                let raw = read_file_nofollow_bounded_string(fp, MAX_CONFIG_FILE_BYTES, false)
                    .map_err(|e| failed(fp, "could not be read", &e))?;
                let res =
                    strip_marked_block(&raw, SWARM_RULES_START_MARKER, SWARM_RULES_END_MARKER);
                if res.removed {
                    let created = entry.get("createdFile").and_then(Value::as_bool);
                    if created == Some(true) && res.is_empty {
                        fs::remove_file(fp).map_err(|e| failed(fp, "could not be deleted", &e))?;
                        s.deleted_files += 1;
                    } else {
                        write_file_atomically(fp, &res.content, None)
                            .map_err(|e| failed(fp, "could not be changed", &e))?;
                        s.cleaned_files += 1;
                    }
                }
            }
            Err(e) if is_gone(&e) => {}
            // agy-fast does not write through a link, and no retry changes what this path is.
            Ok(st) => {
                let kind = if st.file_type().is_symlink() {
                    "symbolic link"
                } else if st.is_dir() {
                    "directory"
                } else {
                    "special file"
                };
                // Another worktree can still need the exclusion, and this path would count as
                // one. Leave the line and say where it is.
                let line = exclude.map_or_else(String::new, |ep| {
                    format!(
                        " The '{}' line in {} also stays.",
                        text("excludeEntry").map_or("", str::trim),
                        ep.display()
                    )
                });
                left_in_place.push(format!(
                    "{}: now a {kind}, so agy-fast left it alone and no longer tracks it. If the Swarm block is still in it, delete the lines from '{SWARM_RULES_START_MARKER}' to '{SWARM_RULES_END_MARKER}' by hand.{line}",
                    fp.display()
                ));
                return Ok(left_in_place);
            }
            Err(e) => return Err(failed(fp, "could not be inspected", &e)),
        }
    }
    if let (Some(ep), Some(_lock)) = (exclude, repo_guard) {
        if !is_safe_git_exclude_path(ep) {
            return Err(not_git_exclude(ep));
        }
        let ex = read_file_nofollow_bounded_string(ep, MAX_CONFIG_FILE_BYTES, false)
            .map_err(|e| failed(ep, "could not be read", &e))?;
        let item = text("excludeEntry").map_or("", str::trim);
        let (changed, next) = if item.is_empty() {
            let r = strip_marked_block(&ex, SWARM_RULES_EXCLUDE_START, SWARM_RULES_EXCLUDE_END);
            (r.removed, r.content)
        } else {
            strip_exclude_entry(&ex, item)
        };
        if changed {
            if !occupied && !item.is_empty() && has_live_worktree_using_exclude_entry(ep, item) {
                return Err(format!(
                    "{}: its '{item}' line still covers a file in that repository. agy-fast removes the line when that file is gone.",
                    ep.display()
                ));
            }
            if !is_safe_git_exclude_path(ep) {
                return Err(not_git_exclude(ep));
            }
            write_file_atomically(ep, &next, None)
                .map_err(|e| failed(ep, "could not be changed", &e))?;
            s.cleaned_excludes += 1;
        }
    }
    Ok(left_in_place)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swarm_rules_opt_out_keeps_detached_exclusion_for_live_sibling() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let home = ResolvedCacheDir {
            cache_dir: root.clone(),
            target_dir: root.clone(),
            strict_dirs: vec![root.clone()],
        };
        let state = root.join(SWARM_RULES_STATE_FILENAME);
        let sibling = root.join("GEMINI.md");
        let exclude = root.join(".git/info/exclude");
        fs::create_dir_all(root.join(".git/info"))?;
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n")?;
        fs::write(&sibling, "in use")?;
        fs::write(
            &exclude,
            format!("*.log\n{SWARM_RULES_EXCLUDE_START}\n/GEMINI.md\n{SWARM_RULES_EXCLUDE_END}\n"),
        )?;
        fs::write(
            &state,
            json!({
                "version": 1,
                "entries": [{
                    "workspaceDir": "", "filePath": "", "createdFile": false,
                    "excludePath": exclude, "excludeEntry": "/GEMINI.md"
                }]
            })
            .to_string(),
        )?;
        assert_eq!(cleanup_tracked_home(&home)?.remaining_entries, 1);
        assert!(fs::read_to_string(&exclude)?.contains("/GEMINI.md"));
        assert_eq!(fs::read_to_string(&sibling)?, "in use");
        fs::remove_file(sibling)?;
        assert_eq!(cleanup_tracked_home(&home)?.cleaned_excludes, 1);
        assert_eq!(fs::read_to_string(exclude)?.trim(), "*.log");
        assert!(!state.exists());
        Ok(())
    }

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
        assert_eq!(cleanup_tracked_home(&home)?.remaining_entries, 1);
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
            assert_eq!(cleanup_tracked_home(&home)?.remaining_entries, 1);
            assert!(fs::read_to_string(&exclude)?.contains("/GEMINI.md"));
            fs::remove_file(&info)?;
            fs::rename(outside, info)?;
        }
        assert_eq!(cleanup_tracked_home(&home)?.cleaned_excludes, 1);
        assert_eq!(fs::read_to_string(exclude)?.trim(), "");
        assert!(!sp.exists());
        Ok(())
    }

    #[test]
    fn cleanup_report_lists_every_problem_and_asks_for_a_retry_only_when_one_can_help() {
        assert_eq!(cleanup_report(&[], Some("repeat it")), Ok(()));
        let one = ["/w/GEMINI.md: now a directory".to_owned()];
        assert_eq!(
            cleanup_report(&one, None),
            Err(
                "Swarm CLI rules cleanup is incomplete:\n  - /w/GEMINI.md: now a directory"
                    .to_owned()
            )
        );
        let text = cleanup_report(&one, Some("repeat it"))
            .err()
            .unwrap_or_default();
        assert!(
            text.ends_with("directory\nFix these, then repeat it."),
            "{text}"
        );
        // A problem that is reported once must never be cut from the message.
        let many: Vec<String> = (1..=40).map(|n| format!("problem {n},")).collect();
        let text = cleanup_report(&many, None).err().unwrap_or_default();
        assert_eq!(text.lines().count(), 41, "{text}");
        assert!(text.ends_with("\n  - problem 40,"), "{text}");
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
