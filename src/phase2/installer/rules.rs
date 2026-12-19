//! `AGENTS.md` / `AGENTS.local.md` preservation, `--rules-profile default|compact`,
//! `swarm-brief` subcommand, and `swarm-rules-state.json` inspection/cleanup.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::{
    ANTIGRAVITY_RULE_NEAR_CAP_BYTES, EXPECTED_MCP_TOOLS, InstallerOptions, MAX_CONFIG_FILE_BYTES,
    MAX_INSPECTED_LOCAL_RULE_FILES, MAX_LOCAL_RULE_BYTES, SPILL_CONFIG_MAX_BYTES,
    VALID_LOCAL_RULE_TRIGGERS, config, escape_posix_double_quoted, is_native_mcp_command,
    lstat_safe, mcp_config, read_file_nofollow_bounded_string, to_compare_path, tool_profile_tools,
    write_file_atomically,
};
use crate::utils::fs_utils::read_regular_file_nofollow_bounded;
use crate::utils::rules_profile::{
    RulesProfile, detect_installed_rules_profile, parse_rules_profile, render_compact_plugin_rules,
};
use crate::utils::swarm_rules::{
    ANTIGRAVITY_RULE_CAP_BYTES, SWARM_RULES_END_MARKER, SWARM_RULES_EXCLUDE_END,
    SWARM_RULES_EXCLUDE_START, SWARM_RULES_START_MARKER, SWARM_RULES_STATE_FILENAME,
    strip_marked_block,
};
use crate::utils::utf16::utf16_len;

static OPEN_FM_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^---[ \t]*\r?\n").ok());
static CLOSE_FM_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^(?:---|\.\.\.)[ \t]*(?:\r?\n|$)").ok());
static TRIGGER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"(?m)^trigger[ \t]*:[ \t]*(?:"([^"\r\n]+)"|'([^'\r\n]+)'|([^#\r\n]+?))[ \t]*(?:#.*)?\r?$"#).ok()
});

/// Snapshot of a user-authored `rules/*.local.md` file preserved across reinstall/update.
#[derive(Debug, Clone)]
pub struct PreservedLocalRule {
    pub name: String,
    pub content: Vec<u8>,
    pub mode: u32,
}

/// Metadata describing a `rules/*.local.md` file skipped during snapshot or inspection.
#[derive(Debug, Clone)]
pub struct SkippedLocalRule {
    pub name: String,
    pub bytes: Option<u64>,
    pub reason: String,
}

/// Summary of removing managed Swarm CLI rules blocks from tracked workspaces.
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

fn is_valid_local_rule_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name.to_ascii_lowercase().ends_with(".local.md")
        && name.len() > ".local.md".len()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && Path::new(name)
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            == Some(name)
}

#[must_use]
pub fn snapshot_local_rule_files(
    plugin_dir: &Path,
) -> (Vec<PreservedLocalRule>, Vec<SkippedLocalRule>) {
    let mut preserved = Vec::new();
    let mut skipped = Vec::new();
    let Some(dir_st) = lstat_safe(plugin_dir) else {
        return (preserved, skipped);
    };
    if dir_st.file_type().is_symlink() || !dir_st.is_dir() {
        return (preserved, skipped);
    }
    let rules_dir = plugin_dir.join("rules");
    let Some(rules_st) = lstat_safe(&rules_dir) else {
        return (preserved, skipped);
    };
    if rules_st.file_type().is_symlink() || !rules_st.is_dir() {
        return (preserved, skipped);
    }
    let Ok(entries) = fs::read_dir(&rules_dir) else {
        return (preserved, skipped);
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_valid_local_rule_filename(&name) {
            continue;
        }
        let full_path = rules_dir.join(&name);
        let Some(st) = lstat_safe(&full_path) else {
            continue;
        };
        if st.file_type().is_symlink() {
            skipped.push(SkippedLocalRule {
                name,
                bytes: None,
                reason: String::from("symlink"),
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
                reason: format!("exceeds {}KB limit", MAX_LOCAL_RULE_BYTES / 1024),
            });
            continue;
        }
        let content =
            match read_regular_file_nofollow_bounded(&full_path, MAX_LOCAL_RULE_BYTES, false) {
                Ok(c) => c,
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    skipped.push(SkippedLocalRule {
                        name,
                        bytes: None,
                        reason: format!("exceeds {}KB limit", MAX_LOCAL_RULE_BYTES / 1024),
                    });
                    continue;
                }
                Err(_) => {
                    skipped.push(SkippedLocalRule {
                        name,
                        bytes: None,
                        reason: String::from("unreadable"),
                    });
                    continue;
                }
            };
        if content.len() as u64 > MAX_LOCAL_RULE_BYTES {
            skipped.push(SkippedLocalRule {
                name,
                bytes: Some(content.len() as u64),
                reason: format!("exceeds {}KB limit", MAX_LOCAL_RULE_BYTES / 1024),
            });
            continue;
        }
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
    preserved.sort_by(|a, b| a.name.cmp(&b.name));
    skipped.sort_by(|a, b| a.name.cmp(&b.name));
    (preserved, skipped)
}

pub fn restore_local_rule_files(
    plugin_dir: &Path,
    preserved: &[PreservedLocalRule],
) -> Result<(Vec<String>, Vec<String>), String> {
    let mut restored = Vec::new();
    let mut kept_existing = Vec::new();
    if preserved.is_empty() {
        return Ok((restored, kept_existing));
    }
    let rules_dir = plugin_dir.join("rules");
    if let Some(st) = lstat_safe(&rules_dir)
        && st.file_type().is_symlink()
    {
        return Err(format!(
            "Refusing to restore local rules into symlinked directory {}",
            rules_dir.display()
        ));
    }
    fs::create_dir_all(&rules_dir)
        .map_err(|e| format!("Failed to create rules dir {}: {e}", rules_dir.display()))?;
    for file in preserved {
        if !is_valid_local_rule_filename(&file.name) {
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
            let m = if file.mode == 0 {
                0o600
            } else {
                file.mode & 0o777
            };
            opts.mode(m);
        }
        let mut fh = match opts.open(&dst) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                kept_existing.push(file.name.clone());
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
    Ok((restored, kept_existing))
}

#[must_use]
pub fn has_local_rule_files(plugin_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(plugin_dir.join("rules")) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.file_name()
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(".local.md")
    })
}

pub fn parse_rule_frontmatter_trigger(text: &str) -> (bool, Option<String>) {
    let normalized = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(open_m) = OPEN_FM_RE.as_ref().and_then(|re| re.find(normalized)) else {
        return (false, None);
    };
    let rest = normalized.get(open_m.end()..).unwrap_or("");
    let Some(close_m) = CLOSE_FM_RE.as_ref().and_then(|re| re.find(rest)) else {
        return (false, None);
    };
    let frontmatter = rest.get(..close_m.start()).unwrap_or("");
    let Some(caps) = TRIGGER_RE.as_ref().and_then(|re| re.captures(frontmatter)) else {
        return (true, None);
    };
    let raw = caps
        .get(1)
        .or_else(|| caps.get(2))
        .or_else(|| caps.get(3))
        .map_or("", |m| m.as_str().trim());
    if raw.is_empty() {
        (true, None)
    } else {
        (true, Some(raw.to_string()))
    }
}

fn is_cjk_char(c: char) -> bool {
    let cp = u32::from(c);
    matches!(
        cp,
        0x3000..=0x303f | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff | 0xff00..=0xffef
    )
}

#[must_use]
pub fn estimate_rule_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let cjk_count = text.chars().filter(|&c| is_cjk_char(c)).count();
    let total_units = utf16_len(text);
    let non_cjk_count = total_units.saturating_sub(cjk_count);
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "heuristic token estimate matching JS Math.round(nonCjk / 4 + cjk * 1.5)"
    )]
    let est = (non_cjk_count as f64 / 4.0 + cjk_count as f64 * 1.5).round() as usize;
    est.max(1)
}

fn empty_local_rules_report() -> Value {
    json!({
        "files": [],
        "skipped": [],
        "totalBytes": 0,
        "totalEstimatedTokens": 0,
        "activeBytes": 0,
        "activeEstimatedTokens": 0,
        "missingFrontmatter": [],
        "invalidTrigger": [],
        "nonAlwaysOn": [],
        "oversized": [],
        "nearCap": [],
        "truncatedScan": false,
    })
}

#[must_use]
pub fn inspect_local_rule_files(plugin_dir: &Path) -> Value {
    if plugin_dir.as_os_str().is_empty() {
        return empty_local_rules_report();
    }
    let Ok(dir_st) = fs::metadata(plugin_dir) else {
        return empty_local_rules_report();
    };
    if !dir_st.is_dir() {
        return empty_local_rules_report();
    }
    let rules_dir = plugin_dir.join("rules");
    let Some(rules_st) = lstat_safe(&rules_dir) else {
        return empty_local_rules_report();
    };
    if rules_st.file_type().is_symlink() || !rules_st.is_dir() {
        return empty_local_rules_report();
    }
    let Ok(entries) = fs::read_dir(&rules_dir) else {
        return empty_local_rules_report();
    };
    let mut candidates: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| is_valid_local_rule_filename(name))
        .collect();
    candidates.sort();

    let truncated_scan = candidates.len() > MAX_INSPECTED_LOCAL_RULE_FILES;
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    let mut missing_fm = Vec::new();
    let mut invalid_trigger = Vec::new();
    let mut non_always_on = Vec::new();
    let mut oversized = Vec::new();
    let mut near_cap = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut total_tokens: usize = 0;
    let mut active_bytes: u64 = 0;
    let mut active_tokens: usize = 0;

    for name in candidates.into_iter().take(MAX_INSPECTED_LOCAL_RULE_FILES) {
        let full_path = rules_dir.join(&name);
        let Some(st) = lstat_safe(&full_path) else {
            continue;
        };
        if st.file_type().is_symlink() {
            skipped.push(json!({ "name": name, "reason": "symlink" }));
            continue;
        }
        if !st.is_file() {
            continue;
        }
        if st.len() > MAX_LOCAL_RULE_BYTES {
            skipped.push(json!({
                "name": name,
                "bytes": st.len(),
                "reason": format!("exceeds {}KB limit", MAX_LOCAL_RULE_BYTES / 1024),
            }));
            continue;
        }
        let content =
            match read_regular_file_nofollow_bounded(&full_path, MAX_LOCAL_RULE_BYTES, false) {
                Ok(c) => c,
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    skipped.push(json!({
                        "name": name,
                        "reason": format!("exceeds {}KB limit", MAX_LOCAL_RULE_BYTES / 1024),
                    }));
                    continue;
                }
                Err(_) => {
                    skipped.push(json!({ "name": name, "reason": "unreadable" }));
                    continue;
                }
            };
        if content.len() as u64 > MAX_LOCAL_RULE_BYTES {
            skipped.push(json!({
                "name": name,
                "bytes": content.len(),
                "reason": format!("exceeds {}KB limit", MAX_LOCAL_RULE_BYTES / 1024),
            }));
            continue;
        }
        let text = String::from_utf8_lossy(&content);
        let bytes = content.len() as u64;
        let est_tokens = estimate_rule_tokens(&text);
        let (has_fm, trigger) = parse_rule_frontmatter_trigger(&text);
        let always_on = has_fm && trigger.as_deref() == Some("always_on");
        let has_invalid = has_fm
            && trigger
                .as_deref()
                .is_some_and(|t| !VALID_LOCAL_RULE_TRIGGERS.contains(&t));
        let exceeds_cap = bytes > ANTIGRAVITY_RULE_CAP_BYTES;
        let is_near_cap = !exceeds_cap && bytes >= ANTIGRAVITY_RULE_NEAR_CAP_BYTES;
        let item = json!({
            "name": name,
            "bytes": bytes,
            "estimatedTokens": est_tokens,
            "hasFrontmatter": has_fm,
            "trigger": trigger,
            "hasAlwaysOnFrontmatter": always_on,
            "hasInvalidTrigger": has_invalid,
            "exceedsCap": exceeds_cap,
            "nearCap": is_near_cap,
            "truncatedBytes": if exceeds_cap { bytes - ANTIGRAVITY_RULE_CAP_BYTES } else { 0 },
        });
        total_bytes = total_bytes.saturating_add(bytes);
        total_tokens = total_tokens.saturating_add(est_tokens);
        if always_on {
            active_bytes = active_bytes.saturating_add(bytes);
            active_tokens = active_tokens.saturating_add(est_tokens);
        } else if !has_fm || trigger.is_none() {
            missing_fm.push(item.clone());
        } else if has_invalid {
            invalid_trigger.push(item.clone());
        } else {
            non_always_on.push(item.clone());
        }
        if exceeds_cap {
            oversized.push(item.clone());
        } else if is_near_cap {
            near_cap.push(item.clone());
        }
        files.push(item);
    }

    json!({
        "files": files,
        "skipped": skipped,
        "totalBytes": total_bytes,
        "totalEstimatedTokens": total_tokens,
        "activeBytes": active_bytes,
        "activeEstimatedTokens": active_tokens,
        "missingFrontmatter": missing_fm,
        "invalidTrigger": invalid_trigger,
        "nonAlwaysOn": non_always_on,
        "oversized": oversized,
        "nearCap": near_cap,
        "truncatedScan": truncated_scan,
    })
}

pub fn apply_rules_profile_to_copied_plugin_dir(
    plugin_dir: &Path,
    rules_profile: &str,
    default_source_path: Option<&Path>,
) -> Result<(bool, Option<&'static str>), String> {
    if let Some(reason) = config::copied_plugin_skip_reason(plugin_dir) {
        return Ok((false, Some(reason)));
    }
    for subdir in ["rules", "scripts"] {
        if lstat_safe(&plugin_dir.join(subdir)).is_some_and(|st| st.file_type().is_symlink()) {
            return Ok((false, Some("symlink")));
        }
    }
    let effective = parse_rules_profile_value(rules_profile).unwrap_or("default");
    let rules_path = plugin_dir.join("rules").join("AGENTS.md");
    let backup_path = plugin_dir.join("scripts").join(".rules-default.md");
    let source_backup_path: Option<PathBuf> = default_source_path.and_then(|dsp| {
        let parent = dsp.parent()?;
        if parent.file_name().and_then(std::ffi::OsStr::to_str) == Some("rules") {
            Some(parent.parent()?.join("scripts").join(".rules-default.md"))
        } else {
            None
        }
    });

    let current_content =
        read_file_nofollow_bounded_string(&rules_path, MAX_CONFIG_FILE_BYTES, false).ok();
    let mut default_content: Option<String> = None;
    let mut from_backup = false;
    let mut backup_read_err: Option<String> = None;

    let candidates: [Option<&Path>; 4] = [
        default_source_path,
        source_backup_path.as_deref(),
        Some(rules_path.as_path()),
        Some(backup_path.as_path()),
    ];
    for cand in candidates.into_iter().flatten() {
        let text = if cand == rules_path.as_path() {
            current_content.clone()
        } else if cand == backup_path.as_path() {
            match read_file_nofollow_bounded_string(cand, MAX_CONFIG_FILE_BYTES, false) {
                Ok(t) => Some(t),
                Err(err) => {
                    if lstat_safe(cand).is_some() {
                        backup_read_err = Some(err.to_string());
                    }
                    None
                }
            }
        } else {
            read_file_nofollow_bounded_string(cand, MAX_CONFIG_FILE_BYTES, false).ok()
        };
        if let Some(t) = text
            && detect_installed_rules_profile(Some(&t)) == RulesProfile::Default
        {
            default_content = Some(t);
            from_backup = cand == backup_path.as_path();
            break;
        }
    }

    if effective == "compact" {
        if let Some(ref def) = default_content
            && !from_backup
        {
            if let Some(bp) = backup_path.parent() {
                fs::create_dir_all(bp)
                    .map_err(|e| format!("Failed to create backup dir {}: {e}", bp.display()))?;
            }
            write_file_atomically(&backup_path, def, None)?;
        }
        if detect_installed_rules_profile(current_content.as_deref()) != RulesProfile::Compact {
            if let Some(rp) = rules_path.parent() {
                fs::create_dir_all(rp)
                    .map_err(|e| format!("Failed to create rules dir {}: {e}", rp.display()))?;
            }
            write_file_atomically(&rules_path, &render_compact_plugin_rules(), None)?;
        }
        return Ok((true, None));
    }

    if default_content.is_none() {
        if let Some(err) = backup_read_err {
            return Err(format!(
                "Failed to read saved default rules backup {}: {err}",
                backup_path.display()
            ));
        }
        if lstat_safe(&backup_path).is_some() {
            return Err(format!(
                "Saved default rules backup {} exists but does not contain a valid default rules profile.",
                backup_path.display()
            ));
        }
        default_content = Some(super::bundle::embedded_default_rules().to_string());
    }
    if let Some(ref def) = default_content {
        if current_content.as_deref() != Some(def.as_str()) {
            if let Some(rp) = rules_path.parent() {
                fs::create_dir_all(rp)
                    .map_err(|e| format!("Failed to create rules dir {}: {e}", rp.display()))?;
            }
            write_file_atomically(&rules_path, def, None)?;
        }
        let _ = fs::remove_file(&backup_path);
        return Ok((true, None));
    }
    Ok((false, Some("missing-default-source")))
}

// ---------------------------------------------------------------------------
// swarm-brief subcommand
// ---------------------------------------------------------------------------

pub fn render_swarm_brief(selected_tools: Option<&[String]>, mcp_entry_posix: &str) -> String {
    let enabled: HashSet<&str> = match selected_tools {
        Some(list) => list.iter().map(String::as_str).collect(),
        None => EXPECTED_MCP_TOOLS.iter().copied().collect(),
    };
    let cli_map = [
        ("batch_search", "search"),
        ("quick_outline", "outline"),
        ("read_slices", "slice"),
        ("apply_edits", "edit"),
        ("run_checks", "check"),
    ];
    let cli_subcmds: Vec<&str> = cli_map
        .into_iter()
        .filter(|(tool, _)| enabled.contains(tool))
        .map(|(_, sub)| sub)
        .collect();
    let entry_ref = if cfg!(windows) {
        mcp_entry_posix.to_string()
    } else {
        escape_posix_double_quoted(mcp_entry_posix)
    };
    let invoke_prefix = if is_native_mcp_command(mcp_entry_posix) {
        format!("\"{entry_ref}\"")
    } else {
        format!("node \"{entry_ref}\"")
    };
    let mut lines = vec![
        String::from("## Worker CLI Tooling (agy-fast --cli)"),
        String::from(
            "- When MCP tools/rules are not mounted in worker agents, read known ranges in parallel with native file reads and batch multi-op calls via:",
        ),
        format!("  `{invoke_prefix} --cli <{}> ...`", cli_subcmds.join("|")),
    ];
    if enabled.contains("batch_search") {
        lines.push(String::from(
            "- `search`: `--cli search --path src --text \"foo\" --git \"status --short\"` (per-query modifiers precede the query)",
        ));
    }
    if enabled.contains("quick_outline") {
        lines.push(String::from(
            "- `outline`: `--cli outline src/a.ts src/b.ts`",
        ));
    }
    if enabled.contains("read_slices") {
        lines.push(String::from(
            "- `slice`: `--cli slice src/a.ts:1-60,90-120` (positional `path:s-e`, NOT `--lineRanges`)",
        ));
    }
    if enabled.contains("apply_edits") {
        let json_hint = if cfg!(windows) {
            "inline `--path f --old a --new b`, or UTF-8 JSON via `--from-file` / `--json-b64`; omit `startLine`/`endLine` on unique blocks"
        } else {
            "inline `--path f --old a --new b`, or UTF-8 JSON via `--from-file` / `--json` / `--json-b64` / `--stdin`; omit `startLine`/`endLine` on unique blocks"
        };
        lines.push(format!(
            "- `edit`: `--cli edit --best-effort --from-file edits.json` ({json_hint})"
        ));
    }
    if enabled.contains("run_checks") {
        lines.push(String::from(
            "- `check`: `--cli check --compact \"cmd1\" \"cmd2\"` (default `--compact`; `--full` only for exit-0 stdout)",
        ));
    }
    format!("{}\n", lines.join("\n"))
}

pub fn run_swarm_brief(opts: &InstallerOptions) -> Result<(), String> {
    if !opts.tool_profile.is_empty() && opts.mcp_tools_raw.is_some() {
        return Err(String::from(
            "Cannot combine --profile and --tools; specify one or the other.",
        ));
    }
    let tools = if opts.tool_profile.is_empty() {
        mcp_config::parse_mcp_config_tools(opts.mcp_tools_raw.as_deref())?
    } else if opts.tool_profile == "full" {
        None
    } else {
        tool_profile_tools(&opts.tool_profile)
            .map(|slice| slice.iter().map(|s| (*s).to_string()).collect())
    };
    let (posix, exists) = mcp_config::resolve_mcp_entry_posix(opts);
    if !exists && !opts.quiet {
        eprintln!(
            "Warning: MCP server entrypoint not found at {posix} (run 'install' or build first)."
        );
    }
    print!("{}", render_swarm_brief(tools.as_deref(), &posix));
    Ok(())
}

// ---------------------------------------------------------------------------
// swarm-rules-state.json inspection & cleanup
// ---------------------------------------------------------------------------

fn find_marked_span(text: &str, start_marker: &str, end_marker: &str) -> Option<(usize, usize)> {
    let start = text.find(start_marker)?;
    let rest = text.get(start + start_marker.len()..)?;
    let rel_end = rest.find(end_marker)?;
    Some((
        start,
        start + start_marker.len() + rel_end + end_marker.len(),
    ))
}

#[must_use]
pub fn strip_marked_block_in_text(
    existing: &str,
    start_marker: &str,
    end_marker: &str,
) -> (String, bool, bool) {
    let res = strip_marked_block(existing, start_marker, end_marker);
    (res.content, res.removed, res.is_empty)
}

fn remove_managed_git_info_exclude_entry(exclude_path: &Path, entry: &str) -> bool {
    let Some(st) = lstat_safe(exclude_path) else {
        return false;
    };
    if st.file_type().is_symlink() || !st.is_file() {
        return false;
    }
    let Ok(existing) =
        read_file_nofollow_bounded_string(exclude_path, MAX_CONFIG_FILE_BYTES, false)
    else {
        return false;
    };
    let Some((start, end)) = find_marked_span(
        &existing,
        SWARM_RULES_EXCLUDE_START,
        SWARM_RULES_EXCLUDE_END,
    ) else {
        return false;
    };
    let body_start = start + SWARM_RULES_EXCLUDE_START.len();
    let body_end = end.saturating_sub(SWARM_RULES_EXCLUDE_END.len());
    let body = existing.get(body_start..body_end).unwrap_or("");
    let remaining: Vec<&str> = body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && *l != entry)
        .collect();
    if remaining.is_empty() {
        let (stripped, removed, _) = strip_marked_block_in_text(
            &existing,
            SWARM_RULES_EXCLUDE_START,
            SWARM_RULES_EXCLUDE_END,
        );
        if removed {
            return write_file_atomically(exclude_path, &stripped, None).is_ok();
        }
        return false;
    }
    let eol = if existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut block_lines = Vec::with_capacity(remaining.len() + 2);
    block_lines.push(SWARM_RULES_EXCLUDE_START);
    block_lines.extend(remaining);
    block_lines.push(SWARM_RULES_EXCLUDE_END);
    let next_block = block_lines.join(eol);
    let prefix = existing.get(..start).unwrap_or("");
    let suffix = existing.get(end..).unwrap_or("");
    let next = format!("{prefix}{next_block}{suffix}");
    if next != existing {
        return write_file_atomically(exclude_path, &next, None).is_ok();
    }
    false
}

pub fn inspect_swarm_rules_status() -> Value {
    inspect_swarm_rules_status_with_cached_config(None)
}

pub(crate) fn inspect_swarm_rules_status_with_cached_config(
    cached_safe_cfg: Option<(&Path, Option<&Map<String, Value>>)>,
) -> Value {
    let paths = config::resolve_spill_cache_paths();
    let raw_env = std::env::var("AGY_FAST_SWARM_RULES")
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

    let mut enabled = false;
    let mut source = "default";
    let mut env_value: Option<String> = None;
    let mut tracked_count: usize = 0;
    let mut active_count: usize = 0;
    let mut state_path: Option<PathBuf> = paths
        .as_ref()
        .map(|p| p.cache_dir.join(SWARM_RULES_STATE_FILENAME));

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
        config::verify_safe_cache_dir(&updater_cache_dir, &owned)
    };

    let read_cfg_for_safe_dir = |dir: &Path| {
        if let Some((cached_dir, cached_map)) = cached_safe_cfg
            && to_compare_path(dir) == to_compare_path(cached_dir)
        {
            return cached_map.cloned();
        }
        config::read_safe_cache_config_json(dir, false)
            .ok()
            .flatten()
    };

    if let Some(ref raw) = raw_env
        && let Some(parsed) = config::parse_swarm_rules_flag_value(raw)
    {
        enabled = parsed;
        source = "env";
        env_value = Some(raw.clone());
    } else {
        let primary_val = primary_check
            .safe_dir
            .as_deref()
            .and_then(&read_cfg_for_safe_dir)
            .and_then(|c| {
                c.get("swarmRules")
                    .and_then(config::parse_swarm_rules_value)
            });
        if let Some(val) = primary_val {
            enabled = val;
            source = "config";
        } else if custom_cache.is_none()
            && gemini_home.is_some()
            && let Some(val) = updater_check
                .safe_dir
                .as_deref()
                .and_then(&read_cfg_for_safe_dir)
                .and_then(|c| {
                    c.get("swarmRules")
                        .and_then(config::parse_swarm_rules_value)
                })
        {
            enabled = val;
            source = "config";
        }
    }

    if let Some(ref safe_dir) = primary_check.safe_dir {
        let sp = safe_dir.join(SWARM_RULES_STATE_FILENAME);
        state_path = Some(sp.clone());
        if let Ok(raw) = read_file_nofollow_bounded_string(&sp, SPILL_CONFIG_MAX_BYTES * 4, true)
            && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
            && let Some(entries) = parsed.get("entries").and_then(Value::as_array)
        {
            tracked_count = entries.len();
            for entry in entries {
                if let Some(fp) = entry.get("filePath").and_then(Value::as_str)
                    && let Some(fst) = lstat_safe(Path::new(fp))
                    && !fst.file_type().is_symlink()
                    && fst.is_file()
                {
                    active_count += 1;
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
            Value::String(String::from("AGY_FAST_SWARM_RULES")),
        );
    }
    out.insert(String::from("trackedCount"), json!(tracked_count));
    out.insert(String::from("activeCount"), json!(active_count));
    out.insert(
        String::from("statePath"),
        state_path.map_or(Value::Null, |p| {
            Value::String(p.to_string_lossy().into_owned())
        }),
    );
    Value::Object(out)
}

pub fn cleanup_tracked_swarm_rules_from_cache() -> SwarmCleanupSummary {
    let mut summary = SwarmCleanupSummary::default();
    let Some(paths) = config::resolve_spill_cache_paths() else {
        return summary;
    };
    let parent_strict = paths
        .strict_dirs
        .get(..paths.strict_dirs.len().saturating_sub(1))
        .unwrap_or(&[]);
    let primary_check = config::verify_safe_cache_dir(&paths.cache_dir, parent_strict);
    let Some(safe_dir) = primary_check.safe_dir else {
        return summary;
    };
    let state_path = safe_dir.join(SWARM_RULES_STATE_FILENAME);
    let Ok(raw_state) =
        read_file_nofollow_bounded_string(&state_path, SPILL_CONFIG_MAX_BYTES * 4, true)
    else {
        return summary;
    };
    let Ok(parsed_state) = serde_json::from_str::<Value>(&raw_state) else {
        return summary;
    };
    let Some(entries) = parsed_state.get("entries").and_then(Value::as_array) else {
        return summary;
    };

    let mut remaining: Vec<Value> = Vec::new();
    for entry in entries {
        let Some(fp_str) = entry.get("filePath").and_then(Value::as_str) else {
            continue;
        };
        let fp = Path::new(fp_str);
        let created_file = entry
            .get("createdFile")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let step_res: Result<(), ()> = (|| {
            if let Some(fst) = lstat_safe(fp)
                && !fst.file_type().is_symlink()
                && fst.is_file()
            {
                let raw = read_file_nofollow_bounded_string(fp, MAX_CONFIG_FILE_BYTES, false)
                    .map_err(|_| ())?;
                let (stripped, removed, is_empty) = strip_marked_block_in_text(
                    &raw,
                    SWARM_RULES_START_MARKER,
                    SWARM_RULES_END_MARKER,
                );
                if removed {
                    if created_file && is_empty {
                        fs::remove_file(fp).map_err(|_| ())?;
                        summary.deleted_files += 1;
                    } else {
                        write_file_atomically(fp, &stripped, None).map_err(|_| ())?;
                        summary.cleaned_files += 1;
                    }
                }
            }
            if let (Some(ex_path), Some(ex_entry)) = (
                entry.get("excludePath").and_then(Value::as_str),
                entry.get("excludeEntry").and_then(Value::as_str),
            ) && remove_managed_git_info_exclude_entry(Path::new(ex_path), ex_entry)
            {
                summary.cleaned_excludes += 1;
            }
            Ok(())
        })();
        if step_res.is_err() {
            remaining.push(entry.clone());
        }
    }

    summary.remaining_entries = remaining.len();
    if remaining.is_empty() {
        let _ = fs::remove_file(&state_path);
    } else if let Ok(serialized) = serde_json::to_string_pretty(&json!({
        "version": 1,
        "entries": remaining,
    })) {
        let _ = write_file_atomically(&state_path, &format!("{serialized}\n"), None);
    }
    summary
}
