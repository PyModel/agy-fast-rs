//! Size of the skill descriptions that can hide every MCP tool from `agy` CLI sessions.
//!
//! `agy` 1.6.1 stops declaring `call_mcp_tool` when the skills in `<gemini>/antigravity-cli/skills`
//! have too much description text. The servers stay listed, so the model tries tools that it cannot
//! call. The text size decides, not the number of skills: 200 skills with 20 KB and 100 skills with
//! 45.6 KB kept the tools; 60 skills with 51.8 KB lost them, with or without other plugins and
//! servers. Skills in `<gemini>/config/skills` do not have this effect.
//!
//! `agy` 1.6.2+ enforces its own context budget on excess skills and keeps `call_mcp_tool`
//! declared even when `<gemini>/antigravity-cli/skills` exceeds 46 KB.

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::phase2::installer::agy_cli::probe_agy_cli_version_at;
use crate::utils::fs_utils::{
    create_strict_dir_0700, read_regular_file_nofollow_bounded, read_regular_file_nofollow_prefix,
    resolve_agy_fast_cache_dir, verify_real_dir_owned,
};
use crate::utils::host_compat::{compare_host_semver, parse_cli_ls_version, parse_host_semver};

/// App data directory of the `agy` CLI below the Gemini root.
pub(crate) const CLI_APP_DIR: &str = "antigravity-cli";
/// Descriptions of this size are a risk on `agy <= 1.6.1`. The real limit is between 45,560 and
/// 51,780 bytes.
pub(crate) const CLI_SKILLS_WARN_BYTES: u64 = 46_000;
/// First `agy` CLI version that clips excess skill descriptions while keeping `call_mcp_tool`.
pub(crate) const CLI_SKILLS_FIXED_AGY_VERSION_STR: &str = "1.6.2";

const MAX_SKILLS: usize = 5_000;
/// Front matter comes first in the file, so its head is enough.
const MAX_FRONT_MATTER_BYTES: u64 = 16 * 1024;
const VERSION_CACHE_FILE: &str = "agy-cli-version.json";
const VERSION_CACHE_MAX_BYTES: u64 = 4096;
/// Refresh cached version at least once per day in case `agy` is a version-manager shim.
const VERSION_CACHE_TTL_MS: u64 = 24 * 60 * 60 * 1000;
/// Dedicated cap for probing `agy --version` so a slow binary never starves `measure_cli_skills`.
const VERSION_PROBE_BUDGET: Duration = Duration::from_millis(250);

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedAgyVersion {
    path: String,
    len: u64,
    mtime_ns: u128,
    #[serde(default)]
    cached_at_ms: u64,
    version: String,
}

/// True when the reported `agy` CLI version keeps `call_mcp_tool` despite large CLI skill sets.
pub(crate) fn agy_version_fixes_cli_skills(version: Option<&str>) -> bool {
    version.is_some_and(|v| {
        parse_host_semver(v).is_some()
            && compare_host_semver(v, CLI_SKILLS_FIXED_AGY_VERSION_STR).is_ge()
    })
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(unix)]
fn is_trusted_unix_owner_and_mode(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let euid = rustix::process::geteuid().as_raw();
    let uid = meta.uid();
    // Reject both group-writable (0o020) and world-writable (0o002) executables/directories so
    // another local principal cannot tamper with the binary executed by the routing hook.
    let group_or_world_writable = meta.permissions().mode() & 0o022 != 0;
    !group_or_world_writable && (uid == euid || uid == 0)
}

#[cfg(unix)]
fn trusted_agy_candidate(dir: &Path, cand: &Path) -> Option<PathBuf> {
    if !dir.is_absolute() {
        return None;
    }
    let dir_meta = std::fs::metadata(dir).ok()?;
    if !dir_meta.is_dir() || !is_trusted_unix_owner_and_mode(&dir_meta) {
        return None;
    }
    if rustix::fs::access(cand, rustix::fs::Access::EXEC_OK).is_err() {
        return None;
    }
    let canon = std::fs::canonicalize(cand).ok()?;
    let canon_meta = std::fs::metadata(&canon).ok()?;
    if !canon_meta.is_file() || !is_trusted_unix_owner_and_mode(&canon_meta) {
        return None;
    }
    let parent = canon.parent()?;
    let parent_meta = std::fs::metadata(parent).ok()?;
    if !parent_meta.is_dir() || !is_trusted_unix_owner_and_mode(&parent_meta) {
        return None;
    }
    Some(canon)
}

#[cfg(not(unix))]
fn trusted_windows_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for key in [
        "LOCALAPPDATA",
        "APPDATA",
        "ProgramFiles",
        "ProgramFiles(x86)",
    ] {
        if let Some(val) = std::env::var_os(key) {
            let p = PathBuf::from(val);
            if p.is_absolute() {
                roots.push(std::fs::canonicalize(&p).unwrap_or(p));
            }
        }
    }
    // Restrict SystemRoot to System32 so user-writable subdirectories such as C:\Windows\Temp
    // are never treated as trusted executable roots.
    if let Some(sys_root) = std::env::var_os("SystemRoot") {
        let sys32 = PathBuf::from(sys_root).join("System32");
        if sys32.is_absolute() {
            roots.push(std::fs::canonicalize(&sys32).unwrap_or(sys32));
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let local_bin = PathBuf::from(home).join(".local").join("bin");
        if local_bin.is_absolute() {
            roots.push(std::fs::canonicalize(&local_bin).unwrap_or(local_bin));
        }
    }
    roots
}

#[cfg(not(unix))]
fn trusted_agy_candidate(dir: &Path, cand: &Path) -> Option<PathBuf> {
    if !dir.is_absolute() {
        return None;
    }
    if !std::fs::metadata(cand).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let canon = std::fs::canonicalize(cand).ok()?;
    let trusted_roots = trusted_windows_roots();
    if !trusted_roots.iter().any(|root| canon.starts_with(root)) {
        return None;
    }
    Some(canon)
}

fn locate_agy_binary() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH");
    if let Some(ref paths) = path_var {
        let names: &[&str] = if cfg!(windows) {
            &["agy.exe", "agy.cmd", "agy.bat"]
        } else {
            &["agy"]
        };
        for dir in std::env::split_paths(paths) {
            if !dir.is_absolute() {
                continue;
            }
            for name in names {
                let cand = dir.join(name);
                if let Some(canon) = trusted_agy_candidate(&dir, &cand) {
                    return Some(canon);
                }
            }
        }
    }
    #[cfg(unix)]
    {
        if path_var.as_ref().is_some_and(|v| v.is_empty()) {
            return None;
        }
        let raw_home = std::env::var_os("HOME")?;
        if !Path::new(&raw_home).is_absolute() {
            return None;
        }
        let local_dir = Path::new(&raw_home).join(".local").join("bin");
        let local_bin = local_dir.join("agy");
        if let Some(canon) = trusted_agy_candidate(&local_dir, &local_bin) {
            return Some(canon);
        }
    }
    None
}

fn session_env_agy_version() -> Option<String> {
    let raw = std::env::var("ANTIGRAVITY_LS_VERSION").ok()?;
    parse_cli_ls_version(&raw)
}

#[cfg(windows)]
fn execution_path_for_probe(canon: &Path) -> PathBuf {
    // Windows `cmd.exe` (used by `Command::new` for `.cmd`/`.bat` shims) rejects `\\?\` verbatim
    // drive prefixes produced by `fs::canonicalize`.
    if let Some(s) = canon.to_str()
        && let Some(rest) = s.strip_prefix(r"\\?\")
        && !rest.starts_with("UNC\\")
    {
        return PathBuf::from(rest);
    }
    canon.to_path_buf()
}

#[cfg(not(windows))]
fn execution_path_for_probe(canon: &Path) -> PathBuf {
    canon.to_path_buf()
}

fn version_cache_path(create: bool) -> Option<PathBuf> {
    let resolved = resolve_agy_fast_cache_dir::<std::hash::RandomState>(None, None, true)?;
    let dir = if create {
        create_strict_dir_0700(&resolved.target_dir, &resolved.strict_dirs)?
    } else {
        if !resolved
            .strict_dirs
            .iter()
            .all(|d| verify_real_dir_owned(d))
        {
            return None;
        }
        std::fs::canonicalize(&resolved.target_dir)
            .ok()
            .filter(|d| verify_real_dir_owned(d))?
    };
    Some(dir.join(VERSION_CACHE_FILE))
}

/// Resolves the installed `agy` CLI version, caching by binary path, size, mtime, and a 24 h TTL
/// so hot hooks avoid spawning the CLI binary on every invocation.
fn cached_agy_cli_version(timeout: Duration) -> Option<String> {
    let bin = locate_agy_binary()?;
    let canon = std::fs::canonicalize(&bin).unwrap_or(bin);
    let meta = std::fs::metadata(&canon).ok()?;
    let len = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let path_str = canon.to_string_lossy().into_owned();
    let now_ms = now_epoch_ms();

    if mtime_ns > 0
        && let Some(cache_file) = version_cache_path(false)
        && let Ok(bytes) =
            read_regular_file_nofollow_bounded(&cache_file, VERSION_CACHE_MAX_BYTES, true)
        && let Ok(entry) = serde_json::from_slice::<CachedAgyVersion>(&bytes)
        && entry.path == path_str
        && entry.len == len
        && entry.mtime_ns == mtime_ns
        && entry.cached_at_ms > 0
        && now_ms
            .checked_sub(entry.cached_at_ms)
            .is_some_and(|age| age < VERSION_CACHE_TTL_MS)
    {
        return Some(entry.version);
    }

    let exec_path = execution_path_for_probe(&canon);
    let version = probe_agy_cli_version_at(&exec_path, timeout)?;
    if mtime_ns > 0
        && now_ms > 0
        && let Some(cache_file) = version_cache_path(true)
        && let Ok(payload) = serde_json::to_vec(&CachedAgyVersion {
            path: path_str,
            len,
            mtime_ns,
            cached_at_ms: now_ms,
            version: version.clone(),
        })
    {
        let _ = write_version_cache_file(&cache_file, &payload);
    }
    Some(version)
}

fn write_version_cache_file(path: &Path, payload: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidInput, "missing parent"))?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".agy-cli-version.")
        .tempfile_in(parent)?;
    std::io::Write::write_all(&mut tmp, payload)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tmp
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    let _ = tmp.persist(path);
    Ok(())
}

/// Skills found in the CLI skills directory and the size of their descriptions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CliSkills {
    pub dir: PathBuf,
    pub skills: usize,
    pub description_bytes: u64,
    /// The scan stopped early or could not read some text, so the real numbers may be higher.
    pub partial: bool,
}

impl CliSkills {
    pub(crate) const fn may_hide_mcp_tools(&self) -> bool {
        self.description_bytes >= CLI_SKILLS_WARN_BYTES
    }
}

/// Bytes of the `description` value in the YAML front matter, with folded lines included, and
/// whether the front matter ends inside `head`.
fn description_bytes(head: &str) -> (usize, bool) {
    let mut lines = head.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return (0, true);
    }
    let mut total = 0usize;
    let mut in_description = false;
    for line in lines {
        if line.trim_end() == "---" {
            return (total, true);
        }
        if line.starts_with([' ', '\t']) || line.trim().is_empty() {
            if in_description {
                total += line.trim().len();
            }
            continue;
        }
        let value = line.strip_prefix("description:").map(str::trim);
        in_description = value.is_some();
        // A block marker such as `>-` is not text.
        total += value.map_or(0, |v| {
            if v.starts_with(['>', '|']) {
                0
            } else {
                v.len()
            }
        });
    }
    (total, false)
}

/// Whether a failed read of `SKILL.md` means only that the entry is not a skill.
fn is_not_a_skill(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::InvalidInput
    )
}

/// Measures `<app_dir>/skills`; `None` when the directory does not exist.
///
/// `stop_at` ends the scan once that many description bytes are found, for callers that only need
/// the verdict.
pub(crate) fn measure_cli_skills(
    app_dir: &Path,
    deadline: Instant,
    stop_at: Option<u64>,
) -> Option<CliSkills> {
    let dir = app_dir.join("skills");
    let entries = std::fs::read_dir(&dir);
    let mut found = CliSkills {
        dir,
        skills: 0,
        description_bytes: 0,
        partial: false,
    };
    let entries = match entries {
        Ok(entries) => entries,
        Err(err) if is_not_a_skill(err.kind()) => return None,
        Err(_) => {
            found.partial = true;
            return Some(found);
        }
    };
    for (seen, entry) in entries.enumerate() {
        if seen >= MAX_SKILLS
            || Instant::now() >= deadline
            || stop_at.is_some_and(|limit| found.description_bytes >= limit)
        {
            found.partial = true;
            break;
        }
        // Skill managers link each skill directory, so the entry type says nothing here.
        let head = match entry.and_then(|e| {
            read_regular_file_nofollow_prefix(&e.path().join("SKILL.md"), MAX_FRONT_MATTER_BYTES)
        }) {
            Ok(head) => head,
            Err(err) => {
                found.partial |= !is_not_a_skill(err.kind());
                continue;
            }
        };
        found.skills += 1;
        let (bytes, complete) = description_bytes(&String::from_utf8_lossy(&head));
        let cut = u64::try_from(head.len()).is_ok_and(|n| n >= MAX_FRONT_MATTER_BYTES);
        found.partial |= cut && !complete;
        found.description_bytes = found
            .description_bytes
            .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
    }
    Some(found)
}

/// `<gemini>/antigravity-cli` of the CLI session that writes `transcript`.
///
/// The transcript path names the Gemini root in use, which `HOME` does not when the host runs with
/// another one. Other hosts keep their transcripts elsewhere, so they give `None`.
pub(crate) fn cli_app_dir(transcript: &Path) -> Option<&Path> {
    transcript
        .ancestors()
        .find(|dir| dir.file_name() == Some(OsStr::new("brain")))
        .and_then(Path::parent)
        .filter(|app| app.is_absolute() && app.file_name() == Some(OsStr::new(CLI_APP_DIR)))
}

/// Whether the CLI session that writes `transcript` probably has no MCP tools.
///
/// When `agy` is known to be `>= 1.6.2`, CLI sessions retain MCP tools under large skill sets and
/// return `false` without scanning the skills directory.
pub(crate) fn cli_session_may_lack_mcp(transcript: &Path, deadline: Instant) -> bool {
    let Some(app) = cli_app_dir(transcript) else {
        return false;
    };
    let skills_budget = deadline.saturating_duration_since(Instant::now());
    // Prefer the running session's reported version when present so a newer `agy` on PATH
    // cannot suppress guidance for a still-running older session, and avoid spawning `agy`.
    let version =
        session_env_agy_version().or_else(|| cached_agy_cli_version(VERSION_PROBE_BUDGET));
    if agy_version_fixes_cli_skills(version.as_deref()) {
        return false;
    }
    // Give the skills scan its full requested budget even if a cold `agy --version` probe was slow.
    measure_cli_skills(
        app,
        Instant::now() + skills_budget,
        Some(CLI_SKILLS_WARN_BYTES),
    )
    .is_some_and(|skills| skills.may_hide_mcp_tools())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn description_bytes_reads_the_front_matter_only() {
        for (head, bytes, complete) in [
            ("---\ndescription: abc\n---\n", 3, true),
            ("---\r\ndescription: abc\r\n---\r\n", 3, true),
            (
                "---\ndescription: |\n  ab\n\n  cd\nname: x\n  y\n---\n",
                4,
                true,
            ),
            ("---\nname: abc\n---\ndescription: x\n", 0, true),
            ("---\ndescription: abc", 3, false),
            ("description: abc\n", 0, true),
            ("", 0, true),
        ] {
            assert_eq!(description_bytes(head), (bytes, complete), "{head:?}");
        }
    }

    #[test]
    fn only_a_transcript_of_the_cli_is_checked() {
        let soon = Instant::now();
        for path in [
            "relative/antigravity-cli/brain/x/transcript_full.jsonl",
            "/g/antigravity/brain/x/transcript_full.jsonl",
            "/g/antigravity-cli/transcript_full.jsonl",
            "",
        ] {
            assert!(!cli_session_may_lack_mcp(Path::new(path), soon), "{path}");
        }
    }

    #[test]
    fn agy_version_threshold_recognizes_1_6_2_fix() {
        assert!(!agy_version_fixes_cli_skills(None));
        assert!(!agy_version_fixes_cli_skills(Some("1.6.1")));
        assert!(!agy_version_fixes_cli_skills(Some("1.5.99")));
        assert!(!agy_version_fixes_cli_skills(Some("1.6.2-alpha.1")));
        assert!(agy_version_fixes_cli_skills(Some("1.6.2")));
        assert!(agy_version_fixes_cli_skills(Some("v1.6.2")));
        assert!(agy_version_fixes_cli_skills(Some("1.7.0")));
        assert!(agy_version_fixes_cli_skills(Some("2.0.0")));

        // Surface filtering and prerelease preservation for ANTIGRAVITY_LS_VERSION.
        assert_eq!(
            parse_cli_ls_version("cli-1.6.2-alpha.1").as_deref(),
            Some("1.6.2-alpha.1")
        );
        assert!(!agy_version_fixes_cli_skills(
            parse_cli_ls_version("cli-1.6.2-alpha.1").as_deref()
        ));
        assert_eq!(parse_cli_ls_version("desktop-1.23.0"), None);
        assert_eq!(parse_cli_ls_version("ide-1.23.0"), None);
        assert_eq!(parse_cli_ls_version("acp-1.23.0"), None);
        assert_eq!(parse_cli_ls_version("cli-1.6.2").as_deref(), Some("1.6.2"));
    }
}
