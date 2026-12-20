//! Pure-Rust port of `scripts/install.mjs` (zero dynamic `import()`, zero Node.js dependency).
//!
//! Preserves backward compatibility with `plugin.json`, `mcp_config.json`, `hooks.json`,
//! `config.json`, `rules/AGENTS.md`, `rules/AGENTS.local.md`, and `swarm-rules-state.json`
//! (`ADR-006`).

pub mod agy_cli;
pub mod bundle;
pub mod cli_args;
pub mod config;
pub mod doctor;
pub mod doctor_report;
pub mod hygiene;
pub mod install;
pub mod mcp_config;
pub mod rules;
pub mod shims;
pub mod update_cmd;

use std::fs::{self, Metadata, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::json;

use crate::utils::fs_utils::{relative_path, resolve_path};

pub use cli_args::{
    InstallerOptions, has_control_chars, parse_args, print_help, validate_command_options,
};

pub const PLUGIN_NAME: &str = "agy-fast";
pub const INSTALLER_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const EXPECTED_MCP_TOOLS: &[&str] = &[
    "batch_search",
    "apply_edits",
    "read_slices",
    "quick_outline",
    "run_checks",
];

pub const TOOL_PROFILE_FULL: &[&str] = &[
    "batch_search",
    "apply_edits",
    "read_slices",
    "quick_outline",
    "run_checks",
];
pub const TOOL_PROFILE_READONLY: &[&str] = &["batch_search", "quick_outline", "read_slices"];
pub const TOOL_PROFILE_MINIMAL: &[&str] = &["batch_search", "apply_edits", "run_checks"];

pub const SUPPORTED_MCP_CONFIG_HOSTS: &[&str] = &["mcp-only", "json", "generic", "antigravity"];

pub const MAX_LOCAL_RULE_BYTES: u64 = 256 * 1024;
pub const SPILL_TTL_MS: u64 = 24 * 60 * 60 * 1000;
pub const SPILL_SCAN_MAX_ENTRIES: usize = 200;
pub const SPILL_CONFIG_MAX_BYTES: u64 = 64 * 1024;

pub const SWARM_RULES_START_MARKER: &str = "<!-- agy-fast:swarm-cli:start -->";
pub const SWARM_RULES_END_MARKER: &str = "<!-- agy-fast:swarm-cli:end -->";
pub const SWARM_RULES_EXCLUDE_START: &str = "# agy-fast:swarm-cli:start";
pub const SWARM_RULES_EXCLUDE_END: &str = "# agy-fast:swarm-cli:end";
pub const SWARM_RULES_STATE_FILENAME: &str = "swarm-rules-state.json";

pub const DEFAULT_REPO_URL: &str = "https://github.com/PyModel/agy-fast-rs.git";
pub const DEFAULT_CHECK_INTERVAL_HOURS: f64 = 4.0;
pub(crate) const MAX_CONFIG_FILE_BYTES: u64 = 1024 * 1024;
pub(crate) const NATIVE_BIN_NAME: &str = if cfg!(windows) {
    "agy-fast-mcp.exe"
} else {
    "agy-fast-mcp"
};
pub(crate) const NATIVE_MCP_COMMAND: &str = if cfg!(windows) {
    "agy-fast-mcp.exe"
} else {
    "agy-fast-mcp"
};

pub const ANTIGRAVITY_RULE_CAP_BYTES: u64 = 24_000;
pub const ANTIGRAVITY_RULE_NEAR_CAP_BYTES: u64 = 20_000;
pub const LOCAL_RULE_OVERHEAD_WARN_BYTES: u64 = 4096;
pub const LOCAL_RULE_OVERHEAD_WARN_TOKENS: usize = 1000;
pub const MAX_INSPECTED_LOCAL_RULE_FILES: usize = 32;

pub const VALID_LOCAL_RULE_TRIGGERS: &[&str] = &["always_on", "model_decision", "glob", "manual"];

pub const CONFIG_PREFERENCE_KEYS: &[&str] = &[
    "autoUpdate",
    "checkIntervalHours",
    "channel",
    "repoUrl",
    "editsFormat",
    "toolLoading",
    "toolProfile",
    "rulesProfile",
    "nodePath",
    "spill",
    "swarmRules",
    "telemetry",
];

pub const KNOWN_COMMANDS: &[&str] = &[
    "install",
    "update",
    "config",
    "mcp-config",
    "swarm-brief",
    "uninstall",
    "status",
    "doctor",
];

pub const RUNTIME_FILES: &[&str] = &[
    "plugin.json",
    "mcp_config.json",
    "hooks.json",
    "rules/AGENTS.md",
    "assets/logo.svg",
    "LICENSE",
    "README.md",
];

pub const OPTIONAL_DOC_FILES: &[&str] = &[
    "assets/logo-light.svg",
    "assets/logo-dark.svg",
    "CHANGELOG.md",
    "CONTRIBUTING.md",
    "SECURITY.md",
    "docs/CLI_AND_CONFIG.md",
    "docs/INSTALL_AND_INTEGRATION.md",
    "docs/TROUBLESHOOTING.md",
];

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
static SEMVER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^v?(\d+)\.(\d+)\.(\d+)$").ok());
static SEMVER_EXTRACT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"v?(\d+\.\d+\.\d+)").ok());

#[must_use]
pub fn tool_profile_tools(profile: &str) -> Option<&'static [&'static str]> {
    match profile {
        "full" => Some(TOOL_PROFILE_FULL),
        "readonly" => Some(TOOL_PROFILE_READONLY),
        "minimal" => Some(TOOL_PROFILE_MINIMAL),
        _ => None,
    }
}

#[must_use]
pub fn tool_profile_tools_or_default(profile: &str) -> &'static [&'static str] {
    tool_profile_tools(profile).unwrap_or(EXPECTED_MCP_TOOLS)
}

fn wants_json_error_fallback(args: &[String], parsed_json_mode: Option<bool>) -> bool {
    if let Some(flag) = parsed_json_mode {
        return flag;
    }
    if !args.iter().any(|a| a == "--json") {
        return false;
    }
    args.iter()
        .find(|a| KNOWN_COMMANDS.contains(&a.as_str()))
        .is_some_and(|c| matches!(c.as_str(), "doctor" | "status" | "config"))
}

fn dispatch_inner(args: &[String], parsed_json_mode: &mut Option<bool>) -> Result<u8, String> {
    if args.first().map(String::as_str) == Some("mcp") {
        return Err(String::from(
            "Invoke 'agy-fast-mcp' (or the standalone binary without the 'mcp' installer wrapper) to start the MCP stdio server.",
        ));
    }

    let opts = parse_args(args)?;
    if opts.show_help {
        print_help();
        return Ok(0);
    }
    if opts.show_version {
        println!("{INSTALLER_VERSION}");
        return Ok(0);
    }

    *parsed_json_mode =
        Some(opts.json && matches!(opts.command.as_str(), "doctor" | "status" | "config"));
    validate_command_options(&opts)?;

    match opts.command.as_str() {
        "install" => {
            install::run_install(&opts)?;
            Ok(0)
        }
        "update" => {
            update_cmd::run_update(&opts)?;
            Ok(0)
        }
        "config" => {
            config::run_config(&opts)?;
            Ok(0)
        }
        "mcp-config" => {
            mcp_config::run_mcp_config(&opts)?;
            Ok(0)
        }
        "swarm-brief" => {
            rules::run_swarm_brief(&opts)?;
            Ok(0)
        }
        "uninstall" => {
            install::run_uninstall(&opts)?;
            Ok(0)
        }
        "status" | "doctor" => {
            let check_isolated = !opts.is_project && !opts.is_custom_target && !opts.skip_acp;
            let fallback_workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let workspace_dir = if opts.is_project {
                opts.target_dir
                    .parent()
                    .and_then(Path::parent)
                    .and_then(Path::parent)
                    .map_or(fallback_workspace, Path::to_path_buf)
            } else {
                fallback_workspace
            };
            let doc_opts = doctor::DoctorOptions {
                check_isolated,
                allow_linked_isolated: false,
                check_storage: true,
                check_hygiene: true,
                project_dir: opts.is_project.then(|| workspace_dir.clone()),
                trusted_target_bin: None,
                trusted_target_sha256: None,
                workspace_dir,
                bin_shim_dir: opts.bin_shim_dir.clone(),
                check_bin_shims: true,
                skip_bin_shims: opts.is_project && opts.bin_shim_dir.is_empty(),
                json: opts.json,
                tune: opts.tune,
            };
            let outcome = doctor::run_doctor(&opts.target_dir, opts.quiet, &doc_opts)?;
            Ok(u8::from(!outcome.ok))
        }
        other => Err(format!(
            "Unknown command: {other}. Run with --help for usage."
        )),
    }
}

/// Public entrypoint for the standalone `agy-fast` installer CLI.
#[must_use]
pub fn run_installer_cli(args: &[String]) -> u8 {
    let mut parsed_json_mode: Option<bool> = None;
    match dispatch_inner(args, &mut parsed_json_mode) {
        Ok(code) => code,
        Err(msg) => {
            if wants_json_error_fallback(args, parsed_json_mode)
                && let Ok(serialized) = serde_json::to_string_pretty(&json!({
                    "ok": false,
                    "error": msg,
                }))
            {
                println!("{serialized}");
            }
            eprintln!("Error: {msg}");
            1
        }
    }
}

// ---------------------------------------------------------------------------
// Shared filesystem, path, and formatting helpers
// ---------------------------------------------------------------------------

#[must_use]
pub fn lstat_safe(p: &Path) -> Option<Metadata> {
    fs::symlink_metadata(p).ok()
}

#[must_use]
pub fn path_exists(p: &Path) -> bool {
    fs::metadata(p).is_ok()
}

#[must_use]
pub fn is_dir_safe(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_dir())
}

#[must_use]
pub fn is_owned_by_current_user(meta: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.uid() == rustix::process::getuid().as_raw()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

#[must_use]
pub fn is_safe_owned_entry(meta: &Metadata, kind: &str) -> bool {
    if meta.file_type().is_symlink() {
        return false;
    }
    let right_type = if kind == "dir" {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    right_type && is_owned_by_current_user(meta)
}

#[must_use]
pub fn to_compare_path(p: &Path) -> String {
    let resolved = resolve_path(&p.to_string_lossy(), None);
    let s = resolved.to_string_lossy();
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        s.to_lowercase()
    } else {
        s.into_owned()
    }
}

#[must_use]
pub fn canonicalize_existing_path(p: &Path) -> PathBuf {
    let resolved = resolve_path(&p.to_string_lossy(), None);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = resolved.clone();
    loop {
        match fs::canonicalize(&cur) {
            Ok(mut real) => {
                for seg in tail.into_iter().rev() {
                    real.push(seg);
                }
                return real;
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                let Some(parent) = cur.parent() else {
                    return resolved;
                };
                if parent == cur {
                    return resolved;
                }
                if let Some(name) = cur.file_name() {
                    tail.push(name.to_os_string());
                }
                cur = parent.to_path_buf();
            }
            Err(_) => return resolved,
        }
    }
}

#[must_use]
pub fn canonicalize_entry_compare_path(p: &Path) -> String {
    let resolved = resolve_path(&p.to_string_lossy(), None);
    if let Some(st) = lstat_safe(&resolved)
        && !st.file_type().is_symlink()
    {
        return to_compare_path(&canonicalize_existing_path(&resolved));
    }
    let Some(parent) = resolved.parent() else {
        return to_compare_path(&resolved);
    };
    if parent == resolved {
        return to_compare_path(&resolved);
    }
    let real_parent = canonicalize_existing_path(parent);
    match resolved.file_name() {
        Some(name) => to_compare_path(&real_parent.join(name)),
        None => to_compare_path(&real_parent),
    }
}

#[must_use]
pub fn is_strict_ancestor_path(ancestor: &str, descendant: &str) -> bool {
    let rel = relative_path(Path::new(ancestor), Path::new(descendant));
    if rel.as_os_str().is_empty() || rel.is_absolute() {
        return false;
    }
    !matches!(rel.components().next(), Some(Component::ParentDir))
}

#[must_use]
pub fn now_epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

pub fn write_file_atomically(
    file_path: &Path,
    content: &str,
    mode: Option<u32>,
) -> Result<(), String> {
    let dir = file_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base = file_path.file_name().map_or_else(
        || String::from("file"),
        |n| n.to_string_lossy().into_owned(),
    );
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(
        ".{base}.agy-tmp-{}-{}-{seq}",
        std::process::id(),
        now_epoch_ms()
    ));

    let write_res = (|| -> Result<(), String> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode.unwrap_or(0o644));
        }
        #[cfg(not(unix))]
        let _ = mode;
        let mut fh = opts
            .open(&tmp_path)
            .map_err(|e| format!("Failed to create temp file {}: {e}", tmp_path.display()))?;
        fh.write_all(content.as_bytes())
            .map_err(|e| format!("Failed to write temp file {}: {e}", tmp_path.display()))?;
        drop(fh);
        #[cfg(unix)]
        if let Some(m) = mode {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(m));
        }
        if let Err(rename_err) = fs::rename(&tmp_path, file_path) {
            let existing_stat = lstat_safe(file_path);
            if existing_stat
                .as_ref()
                .is_some_and(|st| st.file_type().is_symlink())
            {
                if let Err(unlink_err) = fs::remove_file(file_path)
                    && unlink_err.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(format!(
                        "Failed to unlink symlink {}: {unlink_err}",
                        file_path.display()
                    ));
                }
                if fs::rename(&tmp_path, file_path).is_ok() {
                    return Ok(());
                }
                let mut excl = OpenOptions::new();
                excl.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    excl.mode(mode.unwrap_or(0o644));
                }
                let mut fh = excl
                    .open(file_path)
                    .map_err(|e| format!("Failed to write {}: {e}", file_path.display()))?;
                fh.write_all(content.as_bytes())
                    .map_err(|e| format!("Failed to write {}: {e}", file_path.display()))?;
                return Ok(());
            }
            if cfg!(windows) && existing_stat.as_ref().is_some_and(Metadata::is_file) {
                fs::copy(&tmp_path, file_path).map_err(|e| {
                    format!(
                        "Failed to copy {} to {}: {e}",
                        tmp_path.display(),
                        file_path.display()
                    )
                })?;
                return Ok(());
            }
            return Err(format!(
                "Failed to replace {}: {rename_err}",
                file_path.display()
            ));
        }
        Ok(())
    })();

    let _ = fs::remove_file(&tmp_path);
    write_res
}

#[must_use]
pub fn format_byte_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "display formatting for byte sizes"
    )]
    let bf = bytes as f64;
    if bytes < 1024 * 1024 {
        format!("{:.1} KB", bf / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bf / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bf / (1024.0 * 1024.0 * 1024.0))
    }
}

pub fn compare_semver_simple(a: &str, b: &str) -> Option<i8> {
    let re = SEMVER_RE.as_ref()?;
    let ca = re.captures(a.trim())?;
    let cb = re.captures(b.trim())?;
    for idx in 1..=3 {
        let na = ca.get(idx)?.as_str().parse::<u64>().ok()?;
        let nb = cb.get(idx)?.as_str().parse::<u64>().ok()?;
        if na != nb {
            return Some(if na > nb { 1 } else { -1 });
        }
    }
    Some(0)
}

pub fn extract_semver_from_label(raw: &str) -> Option<String> {
    let re = SEMVER_EXTRACT_RE.as_ref()?;
    let caps = re.captures(raw)?;
    Some(caps.get(1)?.as_str().to_string())
}

#[must_use]
pub fn escape_posix_single_quoted(s: &str) -> String {
    s.replace('\'', "'\\''")
}

#[must_use]
pub fn escape_posix_double_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '"' | '\\' | '$' | '`') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub(crate) fn native_binary_path(plugin_dir: &Path) -> PathBuf {
    plugin_dir.join("bin").join(NATIVE_BIN_NAME)
}

pub(crate) fn is_native_mcp_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }
    let file_name = trimmed
        .rsplit(['/', '\\'])
        .next()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    matches!(
        file_name.as_str(),
        "agy-fast-mcp" | "agy-fast-mcp.exe" | "agy-fast" | "agy-fast.exe"
    )
}

pub(crate) fn read_file_nofollow_bounded_string(
    path: &Path,
    max_bytes: u64,
    require_current_user: bool,
) -> std::io::Result<String> {
    let bytes = crate::utils::fs_utils::read_regular_file_nofollow_bounded(
        path,
        max_bytes,
        require_current_user,
    )?;
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[must_use]
pub fn is_executable_file(file_path: &Path) -> bool {
    let Ok(meta) = fs::metadata(file_path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

#[must_use]
pub fn has_command(bin: &str, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Resolve the source plugin root directory for `install` / `update` / `mcp-config`.
#[must_use]
pub fn resolve_source_repo_root() -> PathBuf {
    if let bundle::PluginSource::Directory(dir) = bundle::resolve_plugin_source() {
        return dir;
    }
    config::resolve_plugin_root()
}

pub(super) struct SafeCacheFlagProbe {
    pub(super) paths: Option<config::SpillCachePaths>,
    pub(super) primary_check: config::SafeCacheDirCheck,
    pub(super) updater_check: config::SafeCacheDirCheck,
    pub(super) enabled: bool,
    pub(super) source: &'static str,
    pub(super) env_value: Option<String>,
    pub(super) has_raw_env: bool,
    pub(super) unsafe_path: bool,
}

pub(super) fn probe_safe_cache_bool_flag(
    env_var: &str,
    json_key: &str,
    default_enabled: bool,
    parse_env: fn(&str) -> Option<bool>,
    parse_json: fn(&serde_json::Value) -> Option<bool>,
) -> SafeCacheFlagProbe {
    let trimmed_env = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let paths = config::resolve_spill_cache_paths();
    let raw_env = trimmed_env(env_var);
    let custom_cache = trimmed_env("AGY_FAST_CACHE_DIR");
    let gemini_home = trimmed_env("GEMINI_HOME");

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
    let mut unsafe_path = primary_check.unsafe_path;

    let updater_cache_dir = config::get_updater_cache_dir();
    let same_as_primary = paths
        .as_ref()
        .is_some_and(|p| to_compare_path(&updater_cache_dir) == to_compare_path(&p.cache_dir));
    let updater_check = if same_as_primary {
        primary_check.clone()
    } else {
        let mut owned = Vec::new();
        if custom_cache.is_none()
            && let Some(p) = updater_cache_dir.parent()
        {
            owned.push(p.to_path_buf());
        }
        owned.push(updater_cache_dir.clone());
        let chk = config::verify_safe_cache_dir(&updater_cache_dir, &owned);
        if chk.unsafe_path {
            unsafe_path = true;
        }
        chk
    };

    let read_val = |dir: &Path| {
        config::read_safe_cache_config_json(dir, false)
            .ok()
            .flatten()
            .and_then(|c| c.get(json_key).and_then(parse_json))
    };

    let mut enabled = default_enabled;
    let mut source = "default";
    let mut env_value = None;
    if let Some(ref raw) = raw_env
        && let Some(parsed) = parse_env(raw)
    {
        enabled = parsed;
        source = "env";
        env_value = Some(raw.clone());
    } else if let Some(val) = primary_check.safe_dir.as_deref().and_then(read_val) {
        enabled = val;
        source = "config";
    } else if custom_cache.is_none()
        && gemini_home.is_some()
        && let Some(ref udir) = updater_check.safe_dir
        && primary_check
            .safe_dir
            .as_ref()
            .is_none_or(|pdir| to_compare_path(udir) != to_compare_path(pdir))
        && let Some(val) = read_val(udir)
    {
        enabled = val;
        source = "config";
    }

    SafeCacheFlagProbe {
        paths,
        primary_check,
        updater_check,
        enabled,
        source,
        env_value,
        has_raw_env: raw_env.is_some(),
        unsafe_path,
    }
}
