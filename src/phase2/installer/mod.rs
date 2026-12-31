//! Pure-Rust installer, config manager, health doctor, and Antigravity plugin lifecycle CLI.

pub mod agy_cli;
pub mod bundle;
pub mod cli_args;
pub mod config;
pub mod doctor;
pub mod doctor_report;
pub mod hygiene;
pub mod install;
mod install_swap;
pub mod mcp_config;
mod plugin_lock;
mod recovery;
pub mod rules;
pub mod shims;
pub mod update_cmd;

use std::fs::{self, Metadata};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::json;

pub use super::updater::{DEFAULT_CHECK_INTERVAL_HOURS, DEFAULT_REPO_URL};
use crate::utils::fs_utils::{relative_path, resolve_path};
pub use crate::utils::swarm_rules::{
    ANTIGRAVITY_RULE_CAP_BYTES, SWARM_RULES_END_MARKER, SWARM_RULES_EXCLUDE_END,
    SWARM_RULES_EXCLUDE_START, SWARM_RULES_START_MARKER, SWARM_RULES_STATE_FILENAME,
};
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
pub const TOOL_PROFILE_FULL: &[&str] = EXPECTED_MCP_TOOLS;
pub const TOOL_PROFILE_READONLY: &[&str] = &["batch_search", "quick_outline", "read_slices"];
pub const TOOL_PROFILE_MINIMAL: &[&str] = &["batch_search", "apply_edits", "run_checks"];

pub const MAX_LOCAL_RULE_BYTES: u64 = 256 * 1024;
pub const SPILL_TTL_MS: u64 = 24 * 60 * 60 * 1000;
pub const SPILL_SCAN_MAX_ENTRIES: usize = 200;
pub const SPILL_CONFIG_MAX_BYTES: u64 = 64 * 1024;
pub(crate) const MAX_CONFIG_FILE_BYTES: u64 = 1024 * 1024;
pub(crate) const NATIVE_BIN_NAME: &str = if cfg!(windows) {
    "agy-fast-mcp.exe"
} else {
    "agy-fast-mcp"
};
pub(crate) const NATIVE_MCP_COMMAND: &str = NATIVE_BIN_NAME;
pub const ANTIGRAVITY_RULE_NEAR_CAP_BYTES: u64 = 20_000;

pub const CONFIG_PREFERENCE_KEYS: &[&str] = &[
    "autoUpdate",
    "checkIntervalHours",
    "channel",
    "repoUrl",
    "editsFormat",
    "toolLoading",
    "toolProfile",
    "rulesProfile",
    "spill",
    "swarmRules",
    "routingReminders",
    "telemetry",
];
pub const KNOWN_COMMANDS: &[&str] = &[
    "install",
    "update",
    "config",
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

fn dispatch_inner(args: &[String], json_mode: &mut Option<bool>) -> Result<u8, String> {
    if args.first().map(String::as_str) == Some("mcp") {
        return Err("Invoke 'agy-fast-mcp' without the 'mcp' wrapper to start MCP stdio.".into());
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
    let cmd = opts.command.as_str();
    *json_mode = Some(opts.json && matches!(cmd, "doctor" | "status" | "config"));
    validate_command_options(&opts)?;
    if matches!(cmd, "install" | "update" | "config" | "uninstall")
        && !opts.is_project
        && !opts.is_custom_target
    {
        recovery::require_home()?;
    }
    match cmd {
        "install" => install::run_install(&opts).map(|()| 0),
        "update" => update_cmd::run_update(&opts).map(|()| 0),
        "config" => config::run_config_command(&opts, json_mode).map(|()| 0),
        "swarm-brief" => rules::run_swarm_brief(&opts).map(|()| 0),
        "uninstall" => install::run_uninstall(&opts).map(|()| 0),
        "status" | "doctor" => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let ws = if opts.is_project {
                doctor::project_workspace_from_target(&opts.target_dir).unwrap_or(cwd)
            } else {
                cwd
            };
            let doc = doctor::DoctorOptions {
                check_isolated: !opts.is_project && !opts.is_custom_target && !opts.skip_acp,
                check_storage: true,
                check_hygiene: true,
                project_dir: opts.is_project.then(|| ws.clone()),
                is_custom_target: opts.is_custom_target,
                workspace_dir: ws,
                bin_shim_dir: opts.bin_shim_dir.clone(),
                check_bin_shims: true,
                skip_bin_shims: opts.is_project && opts.bin_shim_dir.is_empty(),
                json: opts.json,
                tune: opts.tune,
                require_enabled: true,
                ..doctor::DoctorOptions::default()
            };
            Ok(u8::from(
                !doctor::run_doctor(&opts.target_dir, opts.quiet, &doc)?.ok,
            ))
        }
        other => Err(format!(
            "Unknown command: {other}. Run with --help for usage."
        )),
    }
}

#[must_use]
pub fn run_installer_cli(args: &[String]) -> u8 {
    let mut json_mode = None;
    match dispatch_inner(args, &mut json_mode) {
        Ok(code) => code,
        Err(msg) => {
            let want_json = json_mode.unwrap_or_else(|| {
                args.iter().any(|a| a == "--json")
                    && args
                        .iter()
                        .find(|a| KNOWN_COMMANDS.contains(&a.as_str()))
                        .is_some_and(|c| matches!(c.as_str(), "doctor" | "status" | "config"))
            });
            if want_json
                && let Ok(s) = serde_json::to_string_pretty(&json!({"ok": false, "error": msg}))
            {
                println!("{s}");
            }
            eprintln!("Error: {msg}");
            1
        }
    }
}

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
    !meta.file_type().is_symlink()
        && (if kind == "dir" {
            meta.is_dir()
        } else {
            meta.is_file()
        })
        && is_owned_by_current_user(meta)
}

#[must_use]
pub fn to_compare_path(p: &Path) -> String {
    let s = resolve_path(&p.to_string_lossy(), None)
        .to_string_lossy()
        .into_owned();
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        s.to_lowercase()
    } else {
        s
    }
}

#[must_use]
pub fn canonicalize_existing_path(p: &Path) -> PathBuf {
    let resolved = resolve_path(&p.to_string_lossy(), None);
    let (mut tail, mut cur) = (Vec::new(), resolved.clone());
    while let Err(err) = fs::canonicalize(&cur) {
        if !matches!(
            err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ) {
            return resolved;
        }
        let Some(par) = cur.parent().filter(|x| *x != cur) else {
            return resolved;
        };
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        cur = par.to_path_buf();
    }
    let Ok(mut real) = fs::canonicalize(&cur) else {
        return resolved;
    };
    for seg in tail.into_iter().rev() {
        real.push(seg);
    }
    real
}

#[must_use]
pub fn canonicalize_entry_compare_path(p: &Path) -> String {
    let resolved = resolve_path(&p.to_string_lossy(), None);
    if lstat_safe(&resolved).is_some_and(|st| !st.file_type().is_symlink()) {
        return to_compare_path(&canonicalize_existing_path(&resolved));
    }
    let Some(par) = resolved.parent().filter(|x| *x != resolved) else {
        return to_compare_path(&resolved);
    };
    let real_par = canonicalize_existing_path(par);
    to_compare_path(
        &resolved
            .file_name()
            .map_or(real_par.clone(), |n| real_par.join(n)),
    )
}

/// Whether both paths name the same directory entry. A link is another entry than its target.
///
/// One entry can have several real paths, for example on macOS below `/System/Volumes/Data` or
/// through a bind mount on Linux, so the text of the paths is not enough.
#[must_use]
pub(crate) fn is_same_entry(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    let has_same_id = {
        use std::os::unix::fs::MetadataExt;
        let id = |path: &Path| lstat_safe(path).map(|meta| (meta.dev(), meta.ino()));
        id(a).is_some_and(|a| Some(a) == id(b))
    };
    #[cfg(not(unix))]
    let has_same_id = false;
    has_same_id || canonicalize_entry_compare_path(a) == canonicalize_entry_compare_path(b)
}

/// Whether both paths lead to the same directory or file, through links or not.
#[must_use]
pub(crate) fn has_same_files(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    let has_same_id = {
        use std::os::unix::fs::MetadataExt;
        let id = |path: &Path| fs::metadata(path).ok().map(|meta| (meta.dev(), meta.ino()));
        id(a).is_some_and(|a| Some(a) == id(b))
    };
    #[cfg(not(unix))]
    let has_same_id = false;
    has_same_id || fs::canonicalize(a).is_ok_and(|a| fs::canonicalize(b).is_ok_and(|b| a == b))
}

#[must_use]
pub fn is_strict_ancestor_path(ancestor: &str, descendant: &str) -> bool {
    let rel = relative_path(Path::new(ancestor), Path::new(descendant));
    !rel.as_os_str().is_empty()
        && !rel.is_absolute()
        && !matches!(rel.components().next(), Some(Component::ParentDir))
}

#[must_use]
pub fn now_epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

pub(crate) fn write_bytes_atomically(
    file_path: &Path,
    bytes: &[u8],
    mode: u32,
    refuse_symlink: bool,
) -> Result<(), String> {
    if refuse_symlink && lstat_safe(file_path).is_some_and(|s| s.file_type().is_symlink()) {
        return Err(format!(
            "Refusing to overwrite symlinked file: {}",
            file_path.display()
        ));
    }
    let dir = file_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp = tempfile::Builder::new()
        .prefix(".agy-tmp-")
        .tempfile_in(dir)
        .map_err(|e| format!("Failed to create temp file in {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tmp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = mode;
    tmp.write_all(bytes)
        .and_then(|()| tmp.as_file().sync_all())
        .map_err(|e| format!("Failed to write temp file for {}: {e}", file_path.display()))?;
    if let Err(err) = tmp.persist(file_path) {
        let existing = lstat_safe(file_path);
        if !refuse_symlink
            && existing
                .as_ref()
                .is_some_and(|s| s.file_type().is_symlink())
        {
            let _ = fs::remove_file(file_path);
            if err.file.persist(file_path).is_ok() {
                return Ok(());
            }
        } else if cfg!(windows) && existing.as_ref().is_some_and(Metadata::is_file) {
            fs::copy(err.file.path(), file_path)
                .map_err(|e| format!("Failed to copy to {}: {e}", file_path.display()))?;
            return Ok(());
        }
        return Err(format!(
            "Failed to replace {}: {}",
            file_path.display(),
            err.error
        ));
    }
    Ok(())
}

pub fn write_file_atomically(
    file_path: &Path,
    content: &str,
    mode: Option<u32>,
) -> Result<(), String> {
    write_bytes_atomically(file_path, content.as_bytes(), mode.unwrap_or(0o644), false)
}

#[must_use]
pub fn format_byte_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    #[expect(clippy::cast_precision_loss, reason = "display formatting")]
    let bf = bytes as f64;
    if bytes < 1024 * 1024 {
        format!("{:.1} KB", bf / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bf / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bf / (1024.0 * 1024.0 * 1024.0))
    }
}

pub fn extract_semver_from_label(raw: &str) -> Option<String> {
    SEMVER_EXTRACT_RE
        .as_ref()?
        .captures(raw)?
        .get(1)
        .map(|m| m.as_str().into())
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

/// `text` as one argument of a command that a person copies into `PowerShell` or a POSIX shell.
pub(crate) fn quote_shell_arg(text: &str, is_windows: bool) -> String {
    if !is_windows {
        // Bash and zsh expand `!` at a prompt, also in double quotes, but not in single quotes.
        return format!(
            "\"{}\"",
            escape_posix_double_quoted(text).replace('!', "\"'!'\"")
        );
    }
    // PowerShell ends a single-quoted string at a typographic quote too, and doubling escapes each.
    let mut quoted = String::from("'");
    for ch in text.chars() {
        if matches!(ch, '\'' | '\u{2018}'..='\u{201b}') {
            quoted.push(ch);
        }
        quoted.push(ch);
    }
    quoted.push('\'');
    quoted
}

pub(crate) fn native_binary_path(plugin_dir: &Path) -> PathBuf {
    plugin_dir.join("bin").join(NATIVE_BIN_NAME)
}

pub(crate) fn is_native_mcp_command(cmd: &str) -> bool {
    matches!(
        cmd.trim()
            .rsplit(['/', '\\'])
            .next()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("agy-fast-mcp" | "agy-fast-mcp.exe" | "agy-fast" | "agy-fast.exe")
    )
}

pub(crate) fn find_executable_on_path(cmd: &str) -> Option<PathBuf> {
    if cmd.is_empty() || cmd.contains(['/', '\\']) {
        return None;
    }
    for dir in
        std::env::split_paths(&std::env::var_os("PATH")?).filter(|d| !d.as_os_str().is_empty())
    {
        let direct = dir.join(cmd);
        if is_executable_file(&direct) {
            return Some(direct);
        }
        if cfg!(windows) {
            for ext in std::env::var("PATHEXT")
                .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
                .split(';')
                .filter(|e| !e.is_empty())
            {
                let c = dir.join(format!("{cmd}{ext}"));
                if is_executable_file(&c) {
                    return Some(c);
                }
            }
        }
    }
    None
}

pub(crate) fn read_file_nofollow_bounded_string(
    path: &Path,
    max_bytes: u64,
    require_owner: bool,
) -> std::io::Result<String> {
    let b =
        crate::utils::fs_utils::read_regular_file_nofollow_bounded(path, max_bytes, require_owner)?;
    String::from_utf8(b).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[must_use]
pub fn is_executable_file(file_path: &Path) -> bool {
    let Ok(m) = fs::metadata(file_path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        m.is_file() && m.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    m.is_file()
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

#[must_use]
pub fn resolve_source_repo_root() -> PathBuf {
    match bundle::resolve_plugin_source() {
        bundle::PluginSource::Directory(d) => d,
        bundle::PluginSource::Embedded => config::resolve_plugin_root(),
    }
}

#[cfg(test)]
mod tests {
    use super::quote_shell_arg;

    #[test]
    fn a_quoted_argument_survives_an_interactive_shell() {
        assert_eq!(quote_shell_arg("a b!c", false), "\"a b\"'!'\"c\"");
        assert_eq!(quote_shell_arg("a $b", false), "\"a \\$b\"");
        assert_eq!(quote_shell_arg("it's $b!", true), "'it''s $b!'");
    }

    #[cfg(unix)]
    #[test]
    fn an_entry_is_the_same_under_every_path_but_not_through_its_own_link()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{has_same_files, is_same_entry};
        use std::fs;

        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let (plugin, link) = (root.join("agy-fast"), root.join("profile"));
        fs::create_dir(&plugin)?;
        std::os::unix::fs::symlink(&plugin, &link)?;
        assert!(is_same_entry(&plugin, &plugin));
        assert!(!is_same_entry(&plugin, &link), "a linked profile");
        assert!(has_same_files(&plugin, &link), "a linked profile");
        assert!(!has_same_files(&plugin, &root));
        assert!(!has_same_files(&root.join("a"), &root.join("a")), "missing");
        assert!(!is_same_entry(&plugin, &root));
        assert!(!is_same_entry(&root.join("a"), &root.join("b")), "missing");
        // A hard link stands for the second real path that a bind mount gives a directory.
        let (file, second) = (root.join("file"), root.join("second"));
        fs::write(&file, "x")?;
        fs::hard_link(&file, &second)?;
        assert!(is_same_entry(&file, &second));
        Ok(())
    }
}
