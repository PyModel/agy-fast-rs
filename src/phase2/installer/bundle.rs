//! Embedded plugin bundle assets, source resolution, atomic rollback sync,
//! and OS-native `mcp_config.json` / `hooks.json` path rendering.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::{
    NATIVE_BIN_NAME, RUNTIME_FILES, config, escape_posix_single_quoted, has_control_chars,
    is_native_mcp_command, lstat_safe, native_binary_path, path_exists, plugin_lock,
    to_compare_path, write_file_atomically,
};
use crate::utils::fs_utils::{open_regular_file_sync, random_hex_bytes, resolve_path};
use crate::utils::swarm_rules::{GitWait, is_tracked_by_git};

const EMBEDDED_RULES_AGENTS_MD: &str = include_str!("../../../rules/AGENTS.md");
const EMBEDDED_HOOKS_JSON: &[u8] = include_bytes!("../../../hooks.json");
pub(crate) const PLUGIN_README_SOURCE_REL: &str = "assets/plugin-readme.md";
const EMBEDDED_PLUGIN_README_MD: &[u8] = include_bytes!("../../../assets/plugin-readme.md");
pub(crate) const EMBEDDED_LOGO_SVG: &[u8] = include_bytes!("../../../assets/logo.svg");
pub(crate) const EXTRA_BUNDLE_ASSETS: &[&str] = &[
    "assets/logo-light.svg",
    "assets/logo-dark.svg",
    "skills/token-dashboard/SKILL.md",
];

const EMBEDDED_ASSETS: &[(&str, &[u8])] = &[
    ("plugin.json", include_bytes!("../../../plugin.json")),
    (
        "mcp_config.json",
        include_bytes!("../../../mcp_config.json"),
    ),
    ("hooks.json", EMBEDDED_HOOKS_JSON),
    ("rules/AGENTS.md", EMBEDDED_RULES_AGENTS_MD.as_bytes()),
    ("assets/logo.svg", EMBEDDED_LOGO_SVG),
    (
        "assets/logo-light.svg",
        include_bytes!("../../../assets/logo-light.svg"),
    ),
    (
        "assets/logo-dark.svg",
        include_bytes!("../../../assets/logo-dark.svg"),
    ),
    ("LICENSE", include_bytes!("../../../LICENSE")),
    ("README.md", EMBEDDED_PLUGIN_README_MD),
    (
        "skills/token-dashboard/SKILL.md",
        include_bytes!("../../../skills/token-dashboard/SKILL.md"),
    ),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginSource {
    Directory(PathBuf),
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
            Self::Embedded => "<embedded-bundle>".into(),
        }
    }
}

#[must_use]
pub const fn embedded_default_rules() -> &'static str {
    EMBEDDED_RULES_AGENTS_MD
}

/// The named hook that keeps long sessions on agy-fast (`routing-hook`).
pub const ROUTING_HOOK_NAME: &str = "agy-fast-routing";

/// `PostToolUse` counts shell searches, `PreInvocation` may inject one reminder, and `PreToolUse` adds
/// the CLI commands to the assignment of a swarm worker. All run on the critical path of a turn, so
/// they get a short timeout and fail open.
#[must_use]
pub fn routing_hook_spec(command: &str) -> Value {
    let handler = json!({ "type": "command", "command": command, "timeout": 2 });
    json!({
        "PostToolUse": [{ "matcher": "run_command|call_mcp_tool|mcp_tool|mcp_agy-fast_.*", "hooks": [handler] }],
        "PreInvocation": [handler],
        "PreToolUse": [{ "matcher": "swarm", "hooks": [handler] }],
    })
}

/// True when a `hooks.json` runs `routing-hook` on all of its events.
#[must_use]
pub fn has_routing_hook(hooks: &Map<String, Value>) -> bool {
    let Some(spec) = hooks.get(ROUTING_HOOK_NAME) else {
        return false;
    };
    let runs = |ptr: &str| {
        spec.pointer(ptr)
            .and_then(Value::as_str)
            .is_some_and(|cmd| cmd.contains("routing-hook"))
    };
    runs("/PostToolUse/0/hooks/0/command")
        && runs("/PreInvocation/0/command")
        && runs_before_swarm(spec)
}

/// The user can change the matcher of the hook or put other hooks beside it.
fn runs_before_swarm(spec: &Value) -> bool {
    let selects_swarm = |group: &Value| match group.get("matcher").and_then(Value::as_str) {
        None | Some("" | "*") => true,
        Some(matcher) => {
            regex::Regex::new(&format!("^(?:{matcher})$")).is_ok_and(|re| re.is_match("swarm"))
        }
    };
    let list = |value: &Value, key: &str| value.get(key).and_then(Value::as_array).cloned();
    list(spec, "PreToolUse")
        .into_iter()
        .flatten()
        .filter(selects_swarm)
        .filter_map(|group| list(&group, "hooks"))
        .flatten()
        .filter_map(|hook| Some(hook.get("command")?.as_str()?.contains("routing-hook")))
        .any(|is_ours| is_ours)
}

/// Adds the events that the `hooks.json` of an installed plugin does not run `routing-hook` on.
///
/// The process that installs an update is still the old version. It writes the events that it knows,
/// so the first session of the new version has to add the others. It leaves a file alone when Git
/// tracks it or gives no clear answer: a team can share the plugin in its repository.
pub(crate) fn add_missing_hook_events(plugin_dir: &Path) {
    let path = plugin_dir.join("hooks.json");
    let missing = || -> Option<Map<String, Value>> {
        let mut hooks = config::read_json_safe(&path)?;
        let spec = hooks.get_mut(ROUTING_HOOK_NAME)?.as_object_mut()?;
        let command = spec.get("PreInvocation")?.pointer("/0/command")?.as_str()?;
        let Value::Object(events) = routing_hook_spec(command) else {
            return None;
        };
        let known = spec.len();
        for (event, handlers) in events {
            spec.entry(event).or_insert(handlers);
        }
        (spec.len() > known).then_some(hooks)
    };
    if missing().is_none()
        || config::copied_plugin_skip_reason(plugin_dir).is_some()
        || !lstat_safe(&path).is_some_and(|meta| meta.is_file())
        || is_tracked_by_git(&path, GitWait::each(Duration::from_secs(1))) != Some(false)
    {
        return;
    }
    plugin_lock::with_free_plugin(plugin_dir, || {
        // An update can finish before this process has the lock, so read the file again.
        if let Some(hooks) = missing() {
            // When this fails, the next session tries again.
            let _ = write_pretty_json(&path, hooks);
        }
    });
}

#[must_use]
pub(crate) fn embedded_default_hook_command() -> Option<String> {
    serde_json::from_slice::<Value>(EMBEDDED_HOOKS_JSON)
        .ok()?
        .pointer("/agy-fast-snapshot/SessionStart/0/command")
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[must_use]
pub fn has_all_runtime_files(dir: &Path) -> bool {
    RUNTIME_FILES.iter().all(|rel| path_exists(&dir.join(rel)))
}

pub fn assert_source_files_present(src_root: &Path) -> Result<(), String> {
    for rel in RUNTIME_FILES {
        if !path_exists(&src_root.join(rel)) {
            return Err(format!(
                "Missing required file: {rel}. Ensure the pure-Rust repository files are intact before installing from source."
            ));
        }
    }
    Ok(())
}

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
            let t = raw.trim();
            if !t.is_empty() && !has_control_chars(t) {
                let cand = resolve_path(t, None);
                if has_all_runtime_files(&cand) {
                    return PluginSource::Directory(fs::canonicalize(&cand).unwrap_or(cand));
                }
            }
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Ok(real) = fs::canonicalize(&exe)
    {
        let mut cur = real.parent();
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

fn set_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
}

fn write_asset(dst: &Path, src: Result<&Path, &[u8]>) -> io::Result<()> {
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p)?;
    }
    match src {
        Ok(p) => {
            fs::copy(p, dst)?;
        }
        Err(bytes) => fs::write(dst, bytes)?,
    }
    set_mode(dst, 0o644);
    Ok(())
}

fn directory_readme(src: &Path) -> io::Result<PathBuf> {
    let overview = src.join(PLUGIN_README_SOURCE_REL);
    match fs::symlink_metadata(&overview) {
        Ok(meta) if meta.is_file() => Ok(overview),
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(src.join("README.md")),
    }
}

fn stage_runtime_assets(source: &PluginSource, dst_root: &Path) -> io::Result<()> {
    fs::create_dir_all(dst_root)?;
    match source {
        PluginSource::Directory(src) => {
            assert_source_files_present(src)
                .map_err(|m| io::Error::new(io::ErrorKind::NotFound, m))?;
            for rel in RUNTIME_FILES.iter().copied().chain(
                EXTRA_BUNDLE_ASSETS
                    .iter()
                    .copied()
                    .filter(|o| path_exists(&src.join(o))),
            ) {
                let src_path = if rel == "README.md" {
                    directory_readme(src)?
                } else {
                    src.join(rel)
                };
                write_asset(&dst_root.join(rel), Ok(&src_path))?;
            }
        }
        PluginSource::Embedded => {
            for &(rel, bytes) in EMBEDDED_ASSETS {
                write_asset(&dst_root.join(rel), Err(bytes))?;
            }
        }
    }
    Ok(())
}

fn resolve_native_binary_source(src: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = src.filter(|p| p.is_file()) {
        return Ok(p.to_path_buf());
    }
    if let Ok(exe) = std::env::current_exe()
        && let Ok(real) = fs::canonicalize(&exe)
        && real.is_file()
    {
        return Ok(real);
    }
    if let Some(root) = src {
        for cand in [
            native_binary_path(root),
            root.join("target/release").join(NATIVE_BIN_NAME),
        ] {
            if cand.is_file() {
                return Ok(cand);
            }
        }
        return Err(format!(
            "Cannot locate native {NATIVE_BIN_NAME} binary in {}.",
            root.display()
        ));
    }
    Err(format!(
        "Cannot locate native {NATIVE_BIN_NAME} binary from current executable."
    ))
}

fn swap_binary_with_backup(
    src: Option<&Path>,
    dst_root: &Path,
) -> io::Result<(PathBuf, Option<PathBuf>, bool)> {
    let src_bin = resolve_native_binary_source(src)
        .map_err(|m| io::Error::new(io::ErrorKind::NotFound, m))?;
    let bin_dir = dst_root.join("bin");
    fs::create_dir_all(&bin_dir)?;
    let dst_bin = bin_dir.join(NATIVE_BIN_NAME);
    let existing = match fs::symlink_metadata(&dst_bin) {
        Ok(m) => Some(m),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if existing.as_ref().is_some_and(|m| !m.file_type().is_file()) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "Cannot replace {}: existing path is not a regular file",
                dst_bin.display()
            ),
        ));
    }
    if to_compare_path(&src_bin) == to_compare_path(&dst_bin) {
        return Ok((dst_bin, None, false));
    }
    let mut tmp = tempfile::Builder::new()
        .prefix(".agy-fast-bin-")
        .tempfile_in(&bin_dir)?;
    io::copy(&mut fs::File::open(&src_bin)?, tmp.as_file_mut())?;
    set_mode(tmp.path(), 0o755);
    tmp.as_file().sync_all()?;
    let (mut backup, mut created) = (None, false);
    if existing.is_some() {
        let old = bin_dir.join(format!("{NATIVE_BIN_NAME}.old-{}", random_hex_bytes(6)));
        let _ = fs::remove_file(&old);
        #[cfg(unix)]
        if fs::hard_link(&dst_bin, &old).is_err() {
            let _ = fs::remove_file(&old);
            fs::copy(&dst_bin, &old)?;
        }
        #[cfg(not(unix))]
        fs::rename(&dst_bin, &old)?;
        backup = Some(old);
    } else {
        created = true;
    }
    if let Err(err) = tmp.persist(&dst_bin) {
        if let Some(b) = backup.take() {
            #[cfg(unix)]
            let _ = fs::remove_file(b);
            #[cfg(not(unix))]
            let _ = fs::rename(b, &dst_bin);
        }
        return Err(err.error);
    }
    Ok((dst_bin, backup, created))
}

pub fn materialize_runtime_files(source: &PluginSource, dst_root: &Path) -> Result<(), String> {
    let fail = |what: &str, e: io::Error| format!("Failed to {what} {}: {e}", dst_root.display());
    stage_runtime_assets(source, dst_root).map_err(|e| fail("stage runtime files into", e))?;
    let (_, backup, _) = swap_binary_with_backup(source.as_dir(), dst_root)
        .map_err(|e| fail("install native binary into", e))?;
    if let Some(b) = backup {
        let _ = fs::remove_file(b);
    }
    Ok(())
}

pub(crate) fn collect_staged_sync_rel_paths(stage_root: &Path) -> io::Result<Vec<String>> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) -> io::Result<()> {
        let mut es: Vec<_> = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
        es.sort_by_key(fs::DirEntry::file_name);
        for e in es {
            let p = e.path();
            let rel = p.strip_prefix(root).map_err(io::Error::other)?;
            let first = rel.components().next().and_then(|c| c.as_os_str().to_str());
            if matches!(first, Some("bin" | ".agy-fast-orig")) {
                continue;
            }
            let m = fs::symlink_metadata(&p)?;
            if m.file_type().is_symlink() {
                continue;
            }
            if m.is_dir() {
                walk(root, &p, out)?;
            } else if m.is_file() {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
        Ok(())
    }
    let mut all = Vec::new();
    walk(stage_root, stage_root, &mut all)?;
    let tail = ["mcp_config.json", "hooks.json", "plugin.json"];
    let mut out: Vec<_> = all
        .iter()
        .filter(|r| !tail.contains(&r.as_str()))
        .cloned()
        .collect();
    out.extend(
        tail.into_iter()
            .filter(|t| all.iter().any(|r| r == t))
            .map(Into::into),
    );
    Ok(out)
}

enum BackupOp {
    Remove(PathBuf),
    RestoreFile(PathBuf, PathBuf),
}

/// Unix file mode applied to all non-binary plugin bundle assets.
const EXPECTED_BUNDLE_FILE_MODE: u32 = 0o644;

fn read_full_or_eof(file: &mut fs::File, buf: &mut [u8]) -> io::Result<usize> {
    use io::Read as _;
    let mut filled = 0usize;
    while filled < buf.len() {
        let Some(slice) = buf.get_mut(filled..) else {
            break;
        };
        match file.read(slice) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn regular_file_matches(src: &Path, dst: &Path) -> io::Result<bool> {
    let (mut src_file, src_meta) = open_regular_file_sync(src, true)?;
    let (mut dst_file, dst_meta) = open_regular_file_sync(dst, true)?;
    if src_meta.len() != dst_meta.len() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if (dst_meta.permissions().mode() & 0o7777) != EXPECTED_BUNDLE_FILE_MODE {
            return Ok(false);
        }
    }
    let mut src_buf = [0u8; 8192];
    let mut dst_buf = [0u8; 8192];
    loop {
        let n_src = read_full_or_eof(&mut src_file, &mut src_buf)?;
        let n_dst = read_full_or_eof(&mut dst_file, &mut dst_buf)?;
        if n_src != n_dst {
            return Ok(false);
        }
        if n_src == 0 {
            return Ok(true);
        }
        if src_buf.get(..n_src) != dst_buf.get(..n_dst) {
            return Ok(false);
        }
    }
}

fn replace_file_atomically(src: &Path, dst: &Path) -> io::Result<()> {
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".agy-sync-")
        .tempfile_in(parent)?;
    io::copy(&mut fs::File::open(src)?, tmp.as_file_mut())?;
    set_mode(tmp.path(), EXPECTED_BUNDLE_FILE_MODE);
    tmp.as_file().sync_all()?;
    tmp.persist(dst).map(|_| ()).map_err(|e| e.error)
}

#[optimize(size)]
pub fn sync_staged_dir_in_place_atomically(
    stage_root: &Path,
    dst_root: &Path,
    binary_src: Option<&Path>,
    rels: &[&str],
) -> io::Result<()> {
    for rel in rels {
        let dst = dst_root.join(rel);
        if let Some(par) = Path::new(rel).parent() {
            let mut cur = dst_root.to_path_buf();
            for comp in par.components() {
                cur.push(comp);
                match fs::symlink_metadata(&cur) {
                    Ok(m) if !m.is_dir() => {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!("Cannot install {rel}: {} is not a directory", cur.display()),
                        ));
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                    Err(e) => return Err(e),
                    Ok(_) => {}
                }
            }
        }
        match fs::symlink_metadata(&dst) {
            Ok(m) if m.file_type().is_symlink() || !m.is_file() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Refusing to overwrite non-regular file {}", dst.display()),
                ));
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    let (dst_bin, bin_bak, bin_created) = swap_binary_with_backup(binary_src, dst_root)?;
    let bak_root = stage_root.join(".agy-fast-orig");
    let mut ops = Vec::new();
    let sync_res: io::Result<()> = (|| {
        for rel in rels {
            let (src, dst) = (stage_root.join(rel), dst_root.join(rel));
            match fs::symlink_metadata(&dst) {
                Ok(m) if !m.file_type().is_symlink() && m.is_file() => {
                    if regular_file_matches(&src, &dst)? {
                        continue;
                    }
                    let b = bak_root.join(rel);
                    if let Some(p) = b.parent() {
                        fs::create_dir_all(p)?;
                    }
                    fs::copy(&dst, &b)?;
                    ops.push(BackupOp::RestoreFile(dst.clone(), b));
                }
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "Cannot install {rel}: {} is not a regular file",
                            dst.display()
                        ),
                    ));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    ops.push(BackupOp::Remove(dst.clone()));
                }
                Err(e) => return Err(e),
            }
            replace_file_atomically(&src, &dst)?;
        }
        Ok(())
    })();
    if let Err(primary) = sync_res {
        let mut rb_errs = Vec::new();
        for op in ops.into_iter().rev() {
            match op {
                BackupOp::Remove(d) => {
                    if let Err(e) = fs::remove_file(&d)
                        && e.kind() != io::ErrorKind::NotFound
                    {
                        rb_errs.push(format!("remove {}: {e}", d.display()));
                    }
                }
                BackupOp::RestoreFile(d, b) => {
                    if let Err(e) = replace_file_atomically(&b, &d) {
                        rb_errs.push(format!("restore {}: {e}", d.display()));
                    }
                }
            }
        }
        if bin_created {
            if let Err(e) = fs::remove_file(&dst_bin)
                && e.kind() != io::ErrorKind::NotFound
            {
                rb_errs.push(format!("remove {}: {e}", dst_bin.display()));
            }
        } else if let Some(b) = bin_bak {
            #[cfg(windows)]
            let _ = fs::remove_file(&dst_bin);
            if let Err(e) = fs::rename(&b, &dst_bin) {
                rb_errs.push(format!("restore {}: {e}", dst_bin.display()));
            }
        }
        if !rb_errs.is_empty() {
            return Err(io::Error::other(format!(
                "{primary}; rollback incomplete ({}); backups preserved in {}",
                rb_errs.join("; "),
                bak_root.display()
            )));
        }
        return Err(primary);
    }
    if let Some(b) = bin_bak {
        let _ = fs::remove_file(b);
    }
    Ok(())
}

#[must_use]
pub fn render_installed_native_mcp_command(final_plugin_dir: &Path) -> String {
    native_binary_path(final_plugin_dir)
        .to_string_lossy()
        .into_owned()
}

pub fn render_installed_native_hook_command(final_plugin_dir: &Path) -> Result<String, String> {
    render_installed_native_hook_command_for_os(final_plugin_dir, cfg!(windows))
}

pub fn render_installed_native_hook_command_for_os(
    final_plugin_dir: &Path,
    is_windows: bool,
) -> Result<String, String> {
    render_installed_hook_command_for_os(final_plugin_dir, is_windows, "session-start")
}

/// The installed command that runs `agy-fast-mcp <subcommand>` as a hook, for POSIX `sh -c` or
/// Windows `cmd /c`, printing `{}` when the binary is gone.
pub fn render_installed_hook_command_for_os(
    final_plugin_dir: &Path,
    is_windows: bool,
    subcommand: &str,
) -> Result<String, String> {
    let bin = if is_windows {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let raw = final_plugin_dir
        .join("bin")
        .join(bin)
        .to_string_lossy()
        .into_owned();
    if has_control_chars(&raw) {
        return Err(format!(
            "Unsafe control character in installed binary path: {raw}"
        ));
    }
    if is_windows {
        if raw.contains('"') || raw.contains('%') {
            return Err(format!(
                "Unsafe quote or '%' character in Windows installed binary path: {raw}. Use a directory without these characters, which cmd.exe does not pass on unchanged."
            ));
        }
        let win = raw.replace('/', "\\");
        let win = win.strip_prefix(r"\\?\").unwrap_or(&win);
        return Ok(format!(
            "if exist \"{win}\" (\"{win}\" {subcommand}) else if exist \"bin\\agy-fast-mcp.exe\" (\"bin\\agy-fast-mcp.exe\" {subcommand}) else (echo {{}})"
        ));
    }
    let q = format!("'{}'", escape_posix_single_quoted(&raw.replace('\\', "/")));
    Ok(format!(
        "B={q}; if [ -f \"$B\" ] && [ -x \"$B\" ]; then exec \"$B\" {subcommand}; fi; for d in \".\" \"${{PLUGIN_ROOT:-}}\" \"${{AGY_PLUGIN_ROOT:-}}\"; do [ -n \"$d\" ] && [ -f \"$d/plugin.json\" ] && [ -f \"$d/bin/agy-fast-mcp\" ] && [ -x \"$d/bin/agy-fast-mcp\" ] && exec \"$d/bin/agy-fast-mcp\" {subcommand}; done; printf '{{}}\\n'"
    ))
}

pub(crate) fn write_pretty_json(
    path: &Path,
    obj: serde_json::Map<String, Value>,
) -> Result<(), String> {
    let out = serde_json::to_string_pretty(&Value::Object(obj))
        .map_err(|e| format!("Failed to serialize {}: {e}", path.display()))?;
    write_file_atomically(path, &format!("{out}\n"), Some(0o644))
}

pub fn apply_native_install_paths(
    write_dir: &Path,
    final_plugin_dir: &Path,
    custom_cmd: Option<&str>,
) -> Result<(), String> {
    let read_cfg = |name: &str, what: &str| {
        let p = write_dir.join(name);
        config::read_json_safe(&p)
            .map(|m| (p.clone(), m))
            .ok_or_else(|| {
                format!(
                    "Cannot rewrite {what}: {} is missing or invalid JSON.",
                    p.display()
                )
            })
    };
    let (mcp_path, mut mcp_cfg) = read_cfg("mcp_config.json", "native MCP config")?;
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
    let cmd = custom_cmd
        .map(str::trim)
        .filter(|c| !c.is_empty() && is_native_mcp_command(c))
        .map_or_else(
            || render_installed_native_mcp_command(final_plugin_dir),
            str::to_string,
        );
    fast.insert("command".into(), Value::String(cmd));
    write_pretty_json(&mcp_path, mcp_cfg)?;

    let (hooks_path, mut hooks_cfg) = read_cfg("hooks.json", "native hooks config")?;
    let timeout = hooks_cfg
        .get("agy-fast-snapshot")
        .and_then(|s| s.pointer("/SessionStart/0/timeout"))
        .cloned()
        .filter(Value::is_number)
        .unwrap_or_else(|| json!(5));
    hooks_cfg.insert("agy-fast-snapshot".into(), json!({
        "SessionStart": [{ "type": "command", "command": render_installed_native_hook_command(final_plugin_dir)?, "timeout": timeout }]
    }));
    let routing =
        render_installed_hook_command_for_os(final_plugin_dir, cfg!(windows), "routing-hook")?;
    hooks_cfg.insert(ROUTING_HOOK_NAME.into(), routing_hook_spec(&routing));
    write_pretty_json(&hooks_path, hooks_cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hook_counts_only_when_it_runs_before_a_swarm_call() {
        let is_complete = |groups: Value| {
            let mut spec = routing_hook_spec("agy-fast-mcp routing-hook");
            spec["PreToolUse"] = groups;
            has_routing_hook(&Map::from_iter([(ROUTING_HOOK_NAME.to_owned(), spec)]))
        };
        let group = |matcher: &str, command: &str| json!({ "matcher": matcher, "hooks": [{ "type": "command", "command": command }] });
        let ours = "agy-fast-mcp routing-hook";
        for matcher in ["swarm", "run_command|swarm", ".*", "*", ""] {
            assert!(is_complete(json!([group(matcher, ours)])), "{matcher:?}");
        }
        for matcher in ["run_command", "swarm_x", "("] {
            assert!(!is_complete(json!([group(matcher, ours)])), "{matcher:?}");
        }
        assert!(!is_complete(json!([group("swarm", "other")])));
        assert!(is_complete(json!([
            group("swarm", "other"),
            group("swarm", ours)
        ])));
        assert!(!is_complete(json!([])));
    }

    #[test]
    fn sync_staged_dir_rolls_back_atomically_without_stray_temp_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let stage = tmp.path().join("stage");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(&stage)?;
        fs::create_dir_all(&dst)?;
        let bin = stage.join(NATIVE_BIN_NAME);
        fs::write(&bin, b"binary")?;
        fs::write(stage.join("first.json"), b"{\"v\":2}")?;
        fs::write(dst.join("first.json"), b"{\"v\":1}")?;

        let res = sync_staged_dir_in_place_atomically(
            &stage,
            &dst,
            Some(&bin),
            &["first.json", "missing.json"],
        );
        assert!(res.is_err());
        assert_eq!(fs::read_to_string(dst.join("first.json"))?, "{\"v\":1}");
        let leftovers: Vec<_> = fs::read_dir(&dst)?
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".agy-sync-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
        Ok(())
    }

    #[test]
    fn s7_sync_staged_dir_skips_unchanged_regular_files_and_repairs_mode()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let stage = tmp.path().join("stage");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(&stage)?;
        fs::create_dir_all(&dst)?;
        let bin = stage.join(NATIVE_BIN_NAME);
        fs::write(&bin, b"binary-v1")?;
        fs::write(stage.join("mcp_config.json"), b"{\"mcpServers\":{}}\n")?;
        fs::write(stage.join("hooks.json"), b"{\"hooks\":{}}\n")?;
        fs::write(stage.join("plugin.json"), b"{\"version\":\"1.0.0\"}\n")?;

        let rels = ["mcp_config.json", "hooks.json", "plugin.json"];
        sync_staged_dir_in_place_atomically(&stage, &dst, Some(&bin), &rels)?;

        // Backdate mtimes so any redundant rewrite changes mtime on every platform.
        let past = std::time::SystemTime::now()
            .checked_sub(std::time::Duration::from_secs(120))
            .ok_or("past time")?;
        for rel in ["mcp_config.json", "hooks.json"] {
            let f = fs::OpenOptions::new().write(true).open(dst.join(rel))?;
            f.set_times(fs::FileTimes::new().set_modified(past))?;
        }
        let mcp_meta_before = fs::symlink_metadata(dst.join("mcp_config.json"))?;
        let mcp_mtime_before = mcp_meta_before.modified()?;
        #[cfg(unix)]
        let mcp_id_before = {
            use std::os::unix::fs::MetadataExt;
            (mcp_meta_before.dev(), mcp_meta_before.ino())
        };
        // Break permissions on hooks.json on Unix (including special bits like setgid 0o2644)
        // to prove any permission mismatch still rewrites and repairs it to 0o644.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dst.join("hooks.json"), fs::Permissions::from_mode(0o2644))?;
        }

        // Update only binary and plugin.json; keep mcp_config.json and hooks.json byte-identical.
        fs::write(&bin, b"binary-v2")?;
        fs::write(stage.join("plugin.json"), b"{\"version\":\"1.0.1\"}\n")?;
        sync_staged_dir_in_place_atomically(&stage, &dst, Some(&bin), &rels)?;

        assert_eq!(
            fs::read_to_string(dst.join("plugin.json"))?,
            "{\"version\":\"1.0.1\"}\n"
        );
        let mcp_meta_after = fs::symlink_metadata(dst.join("mcp_config.json"))?;
        assert_eq!(
            mcp_meta_after.modified()?,
            mcp_mtime_before,
            "unchanged mcp_config.json must not be rewritten"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            assert_eq!(
                (mcp_meta_after.dev(), mcp_meta_after.ino()),
                mcp_id_before,
                "unchanged mcp_config.json must keep its inode"
            );
            let hooks_mode = fs::symlink_metadata(dst.join("hooks.json"))?
                .permissions()
                .mode()
                & 0o7777;
            assert_eq!(hooks_mode, 0o644, "wrong mode must be repaired to 0o644");
        }
        Ok(())
    }

    #[test]
    fn embedded_plugin_readme_is_clean_markdown_for_antigravity_overview()
    -> Result<(), Box<dyn std::error::Error>> {
        let readme = std::str::from_utf8(EMBEDDED_PLUGIN_README_MD)?;
        assert!(
            readme.starts_with("# agy-fast-rs\n"),
            "plugin README must start with clean H1 heading"
        );
        for forbidden in [
            "<img",
            "<picture",
            "<p ",
            "<a ",
            "img.shields.io",
            "http://",
            "](assets/",
            "](docs/",
            "](site/",
            "](CONTRIBUTING.md",
            "](SECURITY.md",
            "](CHANGELOG.md",
            "](LICENSE)",
        ] {
            assert!(
                !readme.contains(forbidden),
                "plugin README must not contain {forbidden:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn stage_runtime_assets_prefers_plugin_readme_with_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;

        let src = tmp.path().join("src");
        stage_runtime_assets(&PluginSource::Embedded, &src)?;
        assert_eq!(fs::read(src.join("README.md"))?, EMBEDDED_PLUGIN_README_MD);

        fs::write(src.join("README.md"), "root README")?;
        let overview = src.join(PLUGIN_README_SOURCE_REL);
        let source = PluginSource::Directory(src);
        let check = |case: &str, expected: &str| -> io::Result<()> {
            let dst = tmp.path().join(case);
            stage_runtime_assets(&source, &dst)?;
            assert_eq!(
                fs::read_to_string(dst.join("README.md"))?,
                expected,
                "{case}"
            );
            Ok(())
        };

        check("absent", "root README")?;
        fs::write(&overview, "# Clean Plugin Overview\n")?;
        check("regular", "# Clean Plugin Overview\n")?;
        fs::remove_file(&overview)?;
        fs::create_dir(&overview)?;
        check("directory", "root README")?;
        #[cfg(unix)]
        {
            fs::remove_dir(&overview)?;
            std::os::unix::fs::symlink("../LICENSE", &overview)?;
            check("symlink", "root README")?;
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn directory_readme_propagates_lookup_errors() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        fs::write(tmp.path().join("assets"), "not a directory")?;
        assert!(matches!(
            directory_readme(tmp.path()),
            Err(err) if err.kind() == io::ErrorKind::NotADirectory
        ));
        Ok(())
    }
}
