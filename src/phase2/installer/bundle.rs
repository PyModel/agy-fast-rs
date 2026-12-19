//! Embedded plugin bundle assets, source resolution, and OS-native
//! `mcp_config.json` / `hooks.json` path rendering for standalone installs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::{
    NATIVE_BIN_NAME, OPTIONAL_DOC_FILES, RUNTIME_FILES, config, escape_posix_single_quoted,
    has_control_chars, install, is_native_mcp_command, native_binary_path, path_exists,
    to_compare_path, write_file_atomically,
};
use crate::utils::fs_utils::resolve_path;

const EMBEDDED_PLUGIN_JSON: &[u8] = include_bytes!("../../../plugin.json");
const EMBEDDED_MCP_CONFIG_JSON: &[u8] = include_bytes!("../../../mcp_config.json");
const EMBEDDED_HOOKS_JSON: &[u8] = include_bytes!("../../../hooks.json");
const EMBEDDED_RULES_AGENTS_MD: &str = include_str!("../../../rules/AGENTS.md");
const EMBEDDED_LOGO_SVG: &[u8] = include_bytes!("../../../assets/logo.svg");
const EMBEDDED_LOGO_LIGHT_SVG: &[u8] = include_bytes!("../../../assets/logo-light.svg");
const EMBEDDED_LOGO_DARK_SVG: &[u8] = include_bytes!("../../../assets/logo-dark.svg");
const EMBEDDED_LICENSE: &[u8] = include_bytes!("../../../LICENSE");
const EMBEDDED_README_MD: &[u8] = include_bytes!("../../../README.md");

const EMBEDDED_REQUIRED_ASSETS: &[(&str, &[u8])] = &[
    ("plugin.json", EMBEDDED_PLUGIN_JSON),
    ("mcp_config.json", EMBEDDED_MCP_CONFIG_JSON),
    ("hooks.json", EMBEDDED_HOOKS_JSON),
    ("rules/AGENTS.md", EMBEDDED_RULES_AGENTS_MD.as_bytes()),
    ("assets/logo.svg", EMBEDDED_LOGO_SVG),
    ("LICENSE", EMBEDDED_LICENSE),
    ("README.md", EMBEDDED_README_MD),
];

const EMBEDDED_OPTIONAL_ASSETS: &[(&str, &[u8])] = &[
    ("assets/logo-light.svg", EMBEDDED_LOGO_LIGHT_SVG),
    ("assets/logo-dark.svg", EMBEDDED_LOGO_DARK_SVG),
];

/// Origin of plugin runtime files during installation or sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginSource {
    /// A local source repository or existing plugin directory containing all required files.
    Directory(PathBuf),
    /// Compile-time embedded bundle inside the standalone `agy-fast-mcp` binary.
    Embedded,
}

impl PluginSource {
    #[must_use]
    pub fn as_dir(&self) -> Option<&Path> {
        match self {
            Self::Directory(p) => Some(p.as_path()),
            Self::Embedded => None,
        }
    }

    #[must_use]
    pub fn display_label(&self) -> String {
        match self {
            Self::Directory(p) => p.display().to_string(),
            Self::Embedded => String::from("<embedded-bundle>"),
        }
    }
}

/// Returns the compile-time embedded default `rules/AGENTS.md` contents.
#[must_use]
pub const fn embedded_default_rules() -> &'static str {
    EMBEDDED_RULES_AGENTS_MD
}

/// Returns the compile-time embedded default `SessionStart` hook command from `hooks.json`.
#[must_use]
pub(crate) fn embedded_default_hook_command() -> Option<String> {
    let val: Value = serde_json::from_slice(EMBEDDED_HOOKS_JSON).ok()?;
    val.pointer("/agy-fast-snapshot/SessionStart/0/command")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Returns `true` when `dir` contains every required file in [`RUNTIME_FILES`].
#[must_use]
pub fn has_all_runtime_files(dir: &Path) -> bool {
    RUNTIME_FILES.iter().all(|rel| path_exists(&dir.join(rel)))
}

/// Resolve the plugin asset source: `AGY_FAST_PLUGIN_SOURCE=embedded` override,
/// explicit `PLUGIN_ROOT`/`AGY_PLUGIN_ROOT` env var, executable ancestor,
/// current directory, or compile-time [`PluginSource::Embedded`] fallback.
#[must_use]
pub fn resolve_plugin_source() -> PluginSource {
    if std::env::var("AGY_FAST_PLUGIN_SOURCE")
        .ok()
        .as_deref()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("embedded"))
    {
        return PluginSource::Embedded;
    }
    for var in ["PLUGIN_ROOT", "AGY_PLUGIN_ROOT"] {
        if let Ok(raw) = std::env::var(var) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !has_control_chars(trimmed) {
                let cand = resolve_path(trimmed, None);
                if has_all_runtime_files(&cand) {
                    return PluginSource::Directory(fs::canonicalize(&cand).unwrap_or(cand));
                }
            }
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Ok(real_exe) = fs::canonicalize(&exe)
    {
        let mut cur = real_exe.parent();
        for _ in 0..5 {
            let Some(dir) = cur else { break };
            if has_all_runtime_files(dir) {
                return PluginSource::Directory(dir.to_path_buf());
            }
            cur = dir.parent();
        }
    }
    if let Ok(cwd) = std::env::current_dir()
        && has_all_runtime_files(&cwd)
    {
        return PluginSource::Directory(fs::canonicalize(&cwd).unwrap_or(cwd));
    }
    PluginSource::Embedded
}

/// Materialize plugin runtime files from either a source directory or the embedded bundle,
/// plus the native `agy-fast-mcp` binary inside `dst_root/bin/`.
pub fn materialize_runtime_files(source: &PluginSource, dst_root: &Path) -> Result<(), String> {
    match source {
        PluginSource::Directory(src_root) => install::copy_runtime_files(src_root, dst_root),
        PluginSource::Embedded => {
            fs::create_dir_all(dst_root)
                .map_err(|e| format!("Failed to create target dir {}: {e}", dst_root.display()))?;
            for &(rel, bytes) in EMBEDDED_REQUIRED_ASSETS
                .iter()
                .chain(EMBEDDED_OPTIONAL_ASSETS.iter())
            {
                let dst = dst_root.join(rel);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("Failed to create dir {}: {e}", parent.display()))?;
                }
                fs::write(&dst, bytes).map_err(|e| {
                    format!("Failed to write embedded asset {}: {e}", dst.display())
                })?;
            }
            install_native_binary_atomically(None, dst_root).map_err(|e| {
                format!(
                    "Failed to install native binary into {}: {e}",
                    dst_root.display()
                )
            })
        }
    }
}

/// Atomically sync runtime files in-place from a [`PluginSource`], writing `plugin.json`
/// last so a partial failure never advances the version marker prematurely.
pub fn sync_runtime_files_from_source_atomically(
    source: &PluginSource,
    dst_root: &Path,
) -> io::Result<()> {
    match source {
        PluginSource::Directory(src_root) => {
            install::sync_runtime_files_atomically(src_root, dst_root)
        }
        PluginSource::Embedded => {
            fs::create_dir_all(dst_root)?;
            // Stage every runtime asset (including rendered launch configs) and validate live
            // destination layout before replacing any live file.
            let parent = dst_root
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let stage = tempfile::Builder::new()
                .prefix(".agy-fast-sync-")
                .tempdir_in(parent)?;
            for &(rel, bytes) in EMBEDDED_REQUIRED_ASSETS
                .iter()
                .chain(EMBEDDED_OPTIONAL_ASSETS.iter())
            {
                let dst = stage.path().join(rel);
                if let Some(dir) = dst.parent() {
                    fs::create_dir_all(dir)?;
                }
                fs::write(&dst, bytes)?;
            }
            apply_native_install_paths(stage.path(), dst_root, None).map_err(io::Error::other)?;

            let rels: Vec<&str> = EMBEDDED_REQUIRED_ASSETS
                .iter()
                .chain(EMBEDDED_OPTIONAL_ASSETS.iter())
                .map(|(rel, _)| *rel)
                .filter(|rel| {
                    *rel != "plugin.json" && *rel != "mcp_config.json" && *rel != "hooks.json"
                })
                .chain(["mcp_config.json", "hooks.json", "plugin.json"])
                .collect();
            validate_sync_destination_layout(dst_root, &rels)?;

            let guard = swap_native_binary_with_backup(None, dst_root)?;
            let pid = std::process::id();
            let mut seq = 0usize;
            for rel in rels {
                if let Err(write_err) =
                    write_staged_runtime_file(stage.path(), dst_root, rel, pid, &mut seq)
                {
                    return Err(combine_rollback_error(write_err, guard.rollback()));
                }
            }
            guard.commit();
            Ok(())
        }
    }
}

fn combine_rollback_error(primary: io::Error, rollback: io::Result<()>) -> io::Error {
    match rollback {
        Ok(()) => primary,
        Err(rollback_err) => io::Error::new(
            primary.kind(),
            format!("{primary}; additionally failed to restore previous binary: {rollback_err}"),
        ),
    }
}

/// Validate live parent/child layout for staged runtime files before touching any live file.
pub(crate) fn validate_sync_destination_layout(dst_root: &Path, rels: &[&str]) -> io::Result<()> {
    for rel in rels {
        let dst = dst_root.join(rel);
        if let Some(parent_rel) = Path::new(rel).parent() {
            let mut current = dst_root.to_path_buf();
            for comp in parent_rel.components() {
                current.push(comp);
                match fs::symlink_metadata(&current) {
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!(
                                "Cannot install {rel}: {} exists and is not a directory",
                                current.display()
                            ),
                        ));
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => break,
                    Err(err) => return Err(err),
                }
            }
        }
        if let Ok(meta) = fs::symlink_metadata(&dst)
            && meta.is_dir()
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "Cannot install {rel}: {} exists and is a directory",
                    dst.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Copy one staged runtime file into the live tree via temp-file + rename.
pub(crate) fn write_staged_runtime_file(
    stage_root: &Path,
    dst_root: &Path,
    rel: &str,
    pid: u32,
    seq: &mut usize,
) -> io::Result<()> {
    let src = stage_root.join(rel);
    let dst = dst_root.join(rel);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = PathBuf::from(format!("{}.agy-tmp.{pid}.{seq}", dst.display()));
    *seq += 1;
    if let Err(e) = fs::copy(&src, &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if fs::rename(&tmp, &dst).is_err() {
        let copy_res = fs::copy(&tmp, &dst);
        let _ = fs::remove_file(&tmp);
        copy_res?;
    }
    Ok(())
}

/// Concrete absolute path to the installed native `agy-fast-mcp` binary for `mcp_config.json`.
///
/// Antigravity does not expand `${PLUGIN_ROOT}` inside `mcp_config.json` `"command"`, and
/// macOS GUI launches inherit a minimal `launchd` `PATH`. Using the concrete installed binary
/// path avoids both failures and passes `agy plugin validate --strict`.
#[must_use]
pub fn render_installed_native_mcp_command(final_plugin_dir: &Path) -> String {
    native_binary_path(final_plugin_dir)
        .to_string_lossy()
        .into_owned()
}

/// Render an OS-native `SessionStart` hook command for `final_plugin_dir` (POSIX `sh` on Unix,
/// `cmd.exe` on Windows), with fail-open `{}` fallback.
pub fn render_installed_native_hook_command(final_plugin_dir: &Path) -> Result<String, String> {
    render_installed_native_hook_command_for_os(final_plugin_dir, cfg!(windows))
}

/// Platform-parameterized variant of [`render_installed_native_hook_command`] for cross-platform
/// testing.
pub fn render_installed_native_hook_command_for_os(
    final_plugin_dir: &Path,
    is_windows: bool,
) -> Result<String, String> {
    let bin_name = if is_windows {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let bin_path = final_plugin_dir.join("bin").join(bin_name);
    let raw = bin_path.to_string_lossy().into_owned();
    if has_control_chars(&raw) {
        return Err(format!(
            "Unsafe control character in installed binary path: {raw}"
        ));
    }
    if is_windows {
        if raw.contains('"') {
            return Err(format!(
                "Unsafe quote character in Windows installed binary path: {raw}"
            ));
        }
        if raw.contains('%') {
            return Err(format!(
                "Unsafe '%' character in Windows installed binary path: {raw}"
            ));
        }
        let win_path = raw.replace('/', "\\");
        let win_path = win_path.strip_prefix(r"\\?\").unwrap_or(&win_path);
        return Ok(format!(
            "if exist \"{win_path}\" (\"{win_path}\" session-start) else if exist \"bin\\agy-fast-mcp.exe\" (\"bin\\agy-fast-mcp.exe\" session-start) else (echo {{}})"
        ));
    }
    let unix_path = raw.replace('\\', "/");
    let quoted = format!("'{}'", escape_posix_single_quoted(&unix_path));
    Ok(format!(
        "B={quoted}; if [ -f \"$B\" ] && [ -x \"$B\" ]; then exec \"$B\" session-start; fi; for d in \".\" \"${{PLUGIN_ROOT:-}}\" \"${{AGY_PLUGIN_ROOT:-}}\"; do [ -n \"$d\" ] && [ -f \"$d/plugin.json\" ] && [ -f \"$d/bin/agy-fast-mcp\" ] && [ -x \"$d/bin/agy-fast-mcp\" ] && exec \"$d/bin/agy-fast-mcp\" session-start; done; printf '{{}}\\n'"
    ))
}

/// Write concrete installed native paths into `write_dir/mcp_config.json` and
/// `write_dir/hooks.json`, computing executable paths from `final_plugin_dir`.
///
/// Keeping `write_dir` (e.g. a temporary staging directory) separate from `final_plugin_dir`
/// guarantees staging paths never leak into installed configuration files.
pub fn apply_native_install_paths(
    write_dir: &Path,
    final_plugin_dir: &Path,
    custom_native_cmd: Option<&str>,
) -> Result<(), String> {
    let mcp_path = write_dir.join("mcp_config.json");
    let mut mcp_cfg = config::read_json_safe(&mcp_path).ok_or_else(|| {
        format!(
            "Cannot rewrite native MCP config: {} is missing, unreadable, or invalid JSON.",
            mcp_path.display()
        )
    })?;
    let fast = mcp_cfg
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .and_then(|s| s.get_mut("fast"))
        .and_then(Value::as_object_mut)
        .ok_or_else(|| {
            format!(
                "Cannot rewrite native MCP config: {} is missing mcpServers.fast.",
                mcp_path.display()
            )
        })?;
    let resolved_cmd = custom_native_cmd
        .map(str::trim)
        .filter(|c| !c.is_empty() && is_native_mcp_command(c))
        .map_or_else(
            || render_installed_native_mcp_command(final_plugin_dir),
            str::to_string,
        );
    fast.insert(String::from("command"), Value::String(resolved_cmd));
    if let Some(args) = fast.get("args").and_then(Value::as_array) {
        let cleaned: Vec<Value> = args
            .iter()
            .filter(|a| {
                !a.as_str().is_some_and(|s| {
                    Path::new(s)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("mjs"))
                        || s.ends_with("/mcp-server.js")
                        || s.ends_with("\\mcp-server.js")
                })
            })
            .cloned()
            .collect();
        fast.insert(String::from("args"), Value::Array(cleaned));
    }
    let serialized = serde_json::to_string_pretty(&Value::Object(mcp_cfg))
        .map_err(|e| format!("Failed to serialize mcp_config.json: {e}"))?;
    write_file_atomically(&mcp_path, &format!("{serialized}\n"), None)?;

    let hooks_path = write_dir.join("hooks.json");
    let mut hooks_cfg = config::read_json_safe(&hooks_path).ok_or_else(|| {
        format!(
            "Cannot rewrite native hooks config: {} is missing, unreadable, or invalid JSON.",
            hooks_path.display()
        )
    })?;
    let existing_timeout = hooks_cfg
        .get("agy-fast-snapshot")
        .and_then(Value::as_object)
        .and_then(|s| s.get("SessionStart"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_object)
        .and_then(|o| o.get("timeout"))
        .cloned()
        .filter(Value::is_number)
        .unwrap_or_else(|| json!(5));
    let hook_cmd = render_installed_native_hook_command(final_plugin_dir)?;
    let mut entry = Map::new();
    entry.insert(String::from("type"), Value::String(String::from("command")));
    entry.insert(String::from("command"), Value::String(hook_cmd));
    entry.insert(String::from("timeout"), existing_timeout);
    let mut snap = Map::new();
    snap.insert(
        String::from("SessionStart"),
        Value::Array(vec![Value::Object(entry)]),
    );
    hooks_cfg.insert(String::from("agy-fast-snapshot"), Value::Object(snap));
    let serialized = serde_json::to_string_pretty(&Value::Object(hooks_cfg))
        .map_err(|e| format!("Failed to serialize hooks.json: {e}"))?;
    write_file_atomically(&hooks_path, &format!("{serialized}\n"), None)?;

    let _ = OPTIONAL_DOC_FILES;
    Ok(())
}

fn resolve_native_binary_source(src_root: Option<&Path>) -> Result<PathBuf, String> {
    if let Ok(exe) = std::env::current_exe()
        && let Ok(real_exe) = fs::canonicalize(&exe)
        && real_exe.is_file()
    {
        return Ok(real_exe);
    }
    if let Some(root) = src_root {
        let release_bin = root.join("target").join("release").join(NATIVE_BIN_NAME);
        if release_bin.is_file() {
            return Ok(release_bin);
        }
        let bundled_bin = native_binary_path(root);
        if bundled_bin.is_file() {
            return Ok(bundled_bin);
        }
        return Err(format!(
            "Cannot locate native {NATIVE_BIN_NAME} binary (checked current executable and {}).",
            release_bin.display()
        ));
    }
    Err(format!(
        "Cannot locate native {NATIVE_BIN_NAME} binary from current executable."
    ))
}

pub(crate) struct NativeBinaryRollback {
    dst_bin: PathBuf,
    backup_bin: Option<PathBuf>,
    committed: bool,
}

impl NativeBinaryRollback {
    pub(crate) fn commit(mut self) {
        self.committed = true;
        if let Some(backup) = self.backup_bin.take() {
            let _ = fs::remove_file(backup);
        }
    }

    pub(crate) fn rollback(mut self) -> io::Result<()> {
        self.committed = true;
        if let Some(backup) = self.backup_bin.take() {
            #[cfg(windows)]
            let _ = fs::remove_file(&self.dst_bin);
            if let Err(err) = fs::rename(&backup, &self.dst_bin) {
                return Err(io::Error::new(
                    err.kind(),
                    format!(
                        "failed to restore previous binary from {} to {}: {err}; backup preserved at {}",
                        backup.display(),
                        self.dst_bin.display(),
                        backup.display()
                    ),
                ));
            }
        }
        Ok(())
    }
}

impl Drop for NativeBinaryRollback {
    fn drop(&mut self) {
        if !self.committed {
            self.committed = true;
            if let Some(backup) = self.backup_bin.take() {
                #[cfg(windows)]
                let _ = fs::remove_file(&self.dst_bin);
                let _ = fs::rename(backup, &self.dst_bin);
            }
        }
    }
}

/// Swap the native binary while keeping the previous executable aside for rollback.
pub(crate) fn swap_native_binary_with_backup(
    src_root: Option<&Path>,
    dst_root: &Path,
) -> io::Result<NativeBinaryRollback> {
    let src_bin = resolve_native_binary_source(src_root)
        .map_err(|msg| io::Error::new(io::ErrorKind::NotFound, msg))?;
    let bin_dir = dst_root.join("bin");
    fs::create_dir_all(&bin_dir)?;
    let dst_bin = bin_dir.join(NATIVE_BIN_NAME);
    let mut backup_bin: Option<PathBuf> = None;
    if to_compare_path(&src_bin) != to_compare_path(&dst_bin) {
        let mut tmp = tempfile::Builder::new()
            .prefix(".agy-fast-bin-")
            .tempfile_in(&bin_dir)?;
        let mut src_file = fs::File::open(&src_bin)?;
        io::copy(&mut src_file, tmp.as_file_mut())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o755))?;
        }
        tmp.as_file().sync_all()?;
        if fs::symlink_metadata(&dst_bin).is_ok() {
            let old_bin = bin_dir.join(format!(
                "{NATIVE_BIN_NAME}.old-{}",
                crate::utils::fs_utils::random_hex_bytes(6)
            ));
            let _ = fs::remove_file(&old_bin);
            fs::rename(&dst_bin, &old_bin)?;
            backup_bin = Some(old_bin);
        }
        if let Err(persist_err) = tmp.persist(&dst_bin) {
            let error = if let Some(backup_path) = backup_bin.take() {
                match fs::rename(&backup_path, &dst_bin) {
                    Ok(()) => persist_err.error,
                    Err(restore_err) => io::Error::new(
                        persist_err.error.kind(),
                        format!(
                            "failed to replace {}: {}; failed to restore previous binary from {}: {restore_err}; backup preserved at {}",
                            dst_bin.display(),
                            persist_err.error,
                            backup_path.display(),
                            backup_path.display()
                        ),
                    ),
                }
            } else {
                persist_err.error
            };
            return Err(error);
        }
    }
    #[cfg(unix)]
    {
        let alias_path = bin_dir.join(super::PLUGIN_NAME);
        let tmp_alias = bin_dir.join(format!(
            ".agy-fast-alias-{}",
            crate::utils::fs_utils::random_hex_bytes(8)
        ));
        let _ = fs::remove_file(&tmp_alias);
        let alias_res = std::os::unix::fs::symlink(NATIVE_BIN_NAME, &tmp_alias)
            .and_then(|()| fs::rename(&tmp_alias, &alias_path));
        if let Err(err) = alias_res {
            let _ = fs::remove_file(&tmp_alias);
            let guard = NativeBinaryRollback {
                dst_bin,
                backup_bin,
                committed: false,
            };
            return Err(match guard.rollback() {
                Ok(()) => err,
                Err(rollback_err) => io::Error::new(
                    err.kind(),
                    format!(
                        "{err}; additionally failed to restore previous binary: {rollback_err}"
                    ),
                ),
            });
        }
    }
    Ok(NativeBinaryRollback {
        dst_bin,
        backup_bin,
        committed: false,
    })
}

pub(crate) fn install_native_binary_atomically(
    src_root: Option<&Path>,
    dst_root: &Path,
) -> io::Result<()> {
    swap_native_binary_with_backup(src_root, dst_root)?.commit();
    Ok(())
}
