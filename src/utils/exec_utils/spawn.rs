//! Child-process spawning, bounded pipe draining, environment helpers, POSIX shell
//! resolution, ripgrep discovery, and active-child process-tree termination.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::utils::exec_utils::decode::decode_process_output;
use crate::utils::exec_utils::{DEFAULT_MAX_OUTPUT_BYTES, ExecOptions, ExecResult};
use crate::utils::fs_utils::{home_dir, normalize_lexical, resolve_path};

const DEFAULT_TIMEOUT_MS: u64 = 60_000;
const MIN_TIMEOUT_MS: u64 = 100;
#[cfg(unix)]
const SIGKILL_GRACE_MS: u64 = 400;
const SETTLE_FALLBACK_MS: u64 = 1500;
const CANCEL_POLL_MS: u64 = 20;

const TERMUX_DEFAULT_PREFIX: &str = "/data/data/com.termux/files/usr";
const TERMUX_DEFAULT_SH: &str = "/data/data/com.termux/files/usr/bin/sh";

static ANDROID_PREFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^/data/(?:data|user/\d+)/").ok());
static NON_POSIX_SHELL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|/)(?:fish|nu|nushell|csh|tcsh|pwsh)$").ok());

static ACTIVE_CHILD_TREES: LazyLock<Mutex<HashMap<u32, bool>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static ENRICHED_PATH_CACHE: LazyLock<Mutex<Option<(String, String)>>> =
    LazyLock::new(|| Mutex::new(None));

type RgBinaryCacheEntry = Option<(String, Option<String>)>;

static RG_BINARY_CACHE: LazyLock<Mutex<RgBinaryCacheEntry>> = LazyLock::new(|| Mutex::new(None));

static RG_AVAILABLE_CACHE: LazyLock<Mutex<Option<(String, bool)>>> =
    LazyLock::new(|| Mutex::new(None));

#[cfg(unix)]
pub(crate) fn send_unix_signal(pid: u32, detached: bool, sig: rustix::process::Signal) {
    let Ok(raw) = i32::try_from(pid) else {
        return;
    };
    if raw <= 0 {
        return;
    }
    let Some(rpid) = rustix::process::Pid::from_raw(raw) else {
        return;
    };
    if detached {
        // Guard against `Pid::INIT` (1), where `kill(-1, sig)` signals every permitted process.
        if raw > 1 {
            let _ = rustix::process::kill_process_group(rpid, sig);
        }
    } else {
        let _ = rustix::process::kill_process(rpid, sig);
    }
}

#[cfg(windows)]
fn spawn_windows_taskkill(pid: u32) -> bool {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let (taskkill_bin, cwd) =
        crate::utils::exec_utils::decode::get_windows_system32_binary("taskkill.exe");
    std::process::Command::new(taskkill_bin)
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .current_dir(cwd)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

struct ChildTreeGuard {
    pid: Option<u32>,
    detached: bool,
    armed: bool,
    stdout_abort: Option<tokio::task::AbortHandle>,
    stderr_abort: Option<tokio::task::AbortHandle>,
}

impl ChildTreeGuard {
    fn new(pid: Option<u32>, detached: bool) -> Self {
        Self {
            pid,
            detached,
            armed: true,
            stdout_abort: None,
            stderr_abort: None,
        }
    }

    fn remove_from_active(&self) {
        if let Some(p) = self.pid
            && let Ok(mut guard) = ACTIVE_CHILD_TREES.lock()
        {
            guard.remove(&p);
        }
    }

    fn kill_tree_force(&self) {
        if let Some(p) = self.pid {
            #[cfg(unix)]
            {
                send_unix_signal(p, self.detached, rustix::process::Signal::KILL);
            }
            #[cfg(windows)]
            {
                let _ = self.detached;
                let _ = spawn_windows_taskkill(p);
            }
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.remove_from_active();
        self.kill_tree_force();
        if let Some(ref handle) = self.stdout_abort {
            handle.abort();
        }
        if let Some(ref handle) = self.stderr_abort {
            handle.abort();
        }
    }
}

/// Drains the global active-child PID map and terminates every tracked child tree
/// (`SIGTERM` only on Unix, `taskkill /T /F` on Windows).
pub fn terminate_active_children() {
    let entries: Vec<(u32, bool)> = ACTIVE_CHILD_TREES
        .lock()
        .map(|mut guard| guard.drain().collect())
        .unwrap_or_default();

    for (pid, detached) in entries {
        #[cfg(windows)]
        {
            let _ = detached;
            let _ = spawn_windows_taskkill(pid);
        }
        #[cfg(unix)]
        {
            send_unix_signal(pid, detached, rustix::process::Signal::TERM);
        }
    }
}

fn current_process_env() -> HashMap<String, String> {
    std::env::vars().collect()
}

pub(crate) fn has_defined_env_key(env: &HashMap<String, String>, key: &str, windows: bool) -> bool {
    if env.contains_key(key) {
        return true;
    }
    if !windows {
        return false;
    }
    env.keys().any(|k| k.eq_ignore_ascii_case(key))
}

pub(crate) fn get_env_path_key_and_value<S: std::hash::BuildHasher>(
    env: &HashMap<String, String, S>,
    windows: bool,
) -> (String, String) {
    if !windows {
        return (
            "PATH".to_owned(),
            env.get("PATH").cloned().unwrap_or_default(),
        );
    }
    // Prefer exact "PATH" when present alongside "Path" so overrides win deterministically.
    if let Some(val) = env.get("PATH") {
        return ("PATH".to_owned(), val.clone());
    }
    for (k, v) in env {
        if k.eq_ignore_ascii_case("PATH") {
            return (k.clone(), v.clone());
        }
    }
    ("PATH".to_owned(), String::new())
}

fn get_home_dir_safe(env: &HashMap<String, String>) -> String {
    if cfg!(windows) {
        if let Some(up) = env.get("USERPROFILE").filter(|s| !s.is_empty()) {
            return up.clone();
        }
        if let (Some(drive), Some(hp)) = (env.get("HOMEDRIVE"), env.get("HOMEPATH")) {
            let combined = format!("{drive}{hp}");
            if !combined.is_empty() {
                return combined;
            }
        }
        if let Some(h) = env.get("HOME").filter(|s| !s.is_empty()) {
            return h.clone();
        }
    } else if let Some(h) = env
        .get("HOME")
        .or_else(|| env.get("USERPROFILE"))
        .filter(|s| !s.is_empty())
    {
        return h.clone();
    }
    home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn build_enriched_path(env: &HashMap<String, String>) -> String {
    let windows = cfg!(windows);
    let (_, raw_path) = get_env_path_key_and_value(env, windows);
    if raw_path.trim().is_empty() {
        return raw_path;
    }

    let home = get_home_dir_safe(env);
    let exe_path = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cache_key = format!("{}|{raw_path}|{home}|{exe_path}", std::env::consts::OS);

    if let Ok(guard) = ENRICHED_PATH_CACHE.lock()
        && let Some((cached_key, cached_val)) = guard.as_ref()
        && *cached_key == cache_key
    {
        return cached_val.clone();
    }

    let delim = if windows { ';' } else { ':' };
    let existing: Vec<String> = raw_path
        .split(delim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();

    let case_insensitive = cfg!(any(target_os = "windows", target_os = "macos"));
    let compare_norm = |p: &str| -> String {
        let cleaned = p.trim().trim_matches('"').trim();
        if cleaned.is_empty() {
            return String::new();
        }
        let resolved = normalize_lexical(&resolve_path(cleaned, None))
            .to_string_lossy()
            .into_owned();
        if case_insensitive {
            resolved.to_lowercase()
        } else {
            resolved
        }
    };

    let mut seen: HashSet<String> = existing
        .iter()
        .map(|s| compare_norm(s))
        .filter(|s| !s.is_empty())
        .collect();
    let mut result = existing;

    let mut add_dir = |dir: &str| {
        if dir.is_empty() {
            return;
        }
        let norm = compare_norm(dir);
        if norm.is_empty() || seen.contains(&norm) {
            return;
        }
        if !Path::new(dir).is_dir() {
            return;
        }
        seen.insert(norm);
        result.push(dir.to_owned());
    };

    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        add_dir(&parent.to_string_lossy());
    }

    if !windows {
        let mut std_dirs: Vec<String> = Vec::new();
        if !home.is_empty() {
            let hp = Path::new(&home);
            for sub in [".local/bin", ".cargo/bin", ".volta/bin", ".bun/bin"] {
                std_dirs.push(hp.join(sub).to_string_lossy().into_owned());
            }
        }
        std_dirs.push("/opt/homebrew/bin".to_owned());
        std_dirs.push("/opt/homebrew/sbin".to_owned());
        std_dirs.push("/usr/local/bin".to_owned());
        for dir in &std_dirs {
            add_dir(dir);
        }
    }

    let joined = result.join(&delim.to_string());
    if let Ok(mut guard) = ENRICHED_PATH_CACHE.lock() {
        *guard = Some((cache_key, joined.clone()));
    }
    joined
}

/// Builds a spawn environment with enriched `PATH` (preserving empty `PATH=""` and
/// deduplicating case-variant `PATH` keys on Windows).
#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn build_spawn_env(base: Option<&HashMap<String, String>>) -> HashMap<String, String> {
    let owned_env = match base {
        Some(map) => map.clone(),
        None => current_process_env(),
    };
    let windows = cfg!(windows);
    let (path_key, current) = get_env_path_key_and_value(&owned_env, windows);
    let path_keys: Vec<String> = if windows {
        owned_env
            .keys()
            .filter(|k| k.eq_ignore_ascii_case("PATH"))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let has_dups = path_keys.len() > 1;
    let enriched = if current.trim().is_empty() {
        current.clone()
    } else {
        build_enriched_path(&owned_env)
    };
    if !has_dups && enriched == current {
        return owned_env;
    }
    let mut next = owned_env;
    if windows {
        for k in path_keys {
            if k != path_key {
                next.remove(&k);
            }
        }
    }
    next.insert(path_key, enriched);
    next
}

/// Adds `GIT_TERMINAL_PROMPT=0` and `GCM_INTERACTIVE=never` when unset (case-insensitive
/// on Windows), enriching `PATH` via `build_spawn_env` when `base` is `None`.
#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn with_non_interactive_git_env(
    base: Option<&HashMap<String, String>>,
) -> HashMap<String, String> {
    let windows = cfg!(windows);
    let mut result = match base {
        Some(map) => map.clone(),
        None => build_spawn_env(None),
    };
    if !has_defined_env_key(&result, "GIT_TERMINAL_PROMPT", windows) {
        result.insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
    }
    if !has_defined_env_key(&result, "GCM_INTERACTIVE", windows) {
        result.insert("GCM_INTERACTIVE".to_owned(), "never".to_owned());
    }
    result
}

/// Sets `CI=1` only when `CI` is unset (preserving explicit `CI=""`, `CI="0"`, etc.,
/// case-insensitive on Windows), plus `GIT_TERMINAL_PROMPT=0` and `GCM_INTERACTIVE=never`
/// when unset. Enriches `PATH` via `build_spawn_env` when `base` is `None`.
#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn build_non_interactive_check_env(
    base: Option<&HashMap<String, String>>,
) -> HashMap<String, String> {
    let windows = cfg!(windows);
    let mut result = with_non_interactive_git_env(base);
    if !has_defined_env_key(&result, "CI", windows) {
        result.insert("CI".to_owned(), "1".to_owned());
    }
    result
}

pub(crate) fn is_executable_file_sync(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// Searches a `PATH`-formatted string for an executable binary.
#[must_use]
pub fn find_binary_in_path_sync(bin_name: &str, path_value: &str) -> Option<PathBuf> {
    if path_value.is_empty() {
        return None;
    }
    let windows = cfg!(windows);
    let exts: &[&str] = if windows {
        let lower = bin_name.to_ascii_lowercase();
        if Path::new(&lower)
            .extension()
            .is_some_and(|e| e == "exe" || e == "com")
        {
            &[""]
        } else {
            &[".exe", ".com"]
        }
    } else {
        &[""]
    };
    let delim = if windows { ';' } else { ':' };
    for raw_dir in path_value.split(delim) {
        let dir = raw_dir.trim().trim_matches('"').trim();
        if dir.is_empty() {
            continue;
        }
        for ext in exts {
            let candidate = Path::new(dir).join(format!("{bin_name}{ext}"));
            if is_executable_file_sync(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn bundled_ripgrep_candidates(env: &HashMap<String, String>, home: &str) -> Vec<PathBuf> {
    let rg_name = if cfg!(windows) { "rg.exe" } else { "rg" };
    let resource_dirs: &[&str] = if cfg!(target_os = "macos") {
        &["Resources", "resources"]
    } else {
        &["resources"]
    };
    let rel_suffixes = [
        PathBuf::from("app/node_modules/@vscode/ripgrep/bin").join(rg_name),
        PathBuf::from("app/node_modules.asar.unpacked/@vscode/ripgrep/bin").join(rg_name),
    ];

    let mut app_roots: Vec<PathBuf> = Vec::new();
    if let Some(ide_root) = env.get("AGY_FAST_IDE_ROOT").map(|s| s.trim())
        && !ide_root.is_empty()
    {
        app_roots.push(PathBuf::from(ide_root));
    }

    if cfg!(target_os = "macos") {
        let mut roots = vec![PathBuf::from("/Applications")];
        if !home.is_empty() {
            roots.push(PathBuf::from(home).join("Applications"));
        }
        for r in roots {
            for app in [
                "Antigravity IDE.app",
                "Antigravity.app",
                "Visual Studio Code.app",
                "Cursor.app",
            ] {
                app_roots.push(r.join(app).join("Contents"));
            }
        }
    } else if cfg!(windows) {
        let bases = [
            env.get("LOCALAPPDATA")
                .filter(|s| !s.is_empty())
                .map(|s| PathBuf::from(s).join("Programs")),
            env.get("ProgramFiles")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
            env.get("ProgramFiles(x86)")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
        ];
        for base in bases.into_iter().flatten() {
            for app in [
                "Antigravity IDE",
                "Antigravity",
                "Microsoft VS Code",
                "cursor",
            ] {
                app_roots.push(base.join(app));
            }
        }
    } else {
        for dir in [
            "/opt/antigravity-ide",
            "/usr/share/antigravity-ide",
            "/opt/Antigravity",
            "/usr/share/code",
            "/opt/visual-studio-code",
            "/usr/share/cursor",
        ] {
            app_roots.push(PathBuf::from(dir));
        }
    }

    let mut out = Vec::new();
    for root in &app_roots {
        for res_dir in resource_dirs {
            for rel in &rel_suffixes {
                out.push(root.join(res_dir).join(rel));
            }
        }
    }
    out
}

/// Resolves the `rg` executable (`AGY_FAST_RG_PATH` > enriched `PATH` > IDE-bundled).
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn resolve_ripgrep_binary(env: Option<&HashMap<String, String>>) -> Option<String> {
    let owned;
    let map = if let Some(m) = env {
        m
    } else {
        owned = current_process_env();
        &owned
    };
    let (_, raw_path) = get_env_path_key_and_value(map, cfg!(windows));
    let home = get_home_dir_safe(map);
    let cache_key = format!(
        "{}|{raw_path}|{home}|{}|{}|{}|{}|{}|{}",
        std::env::consts::OS,
        map.get("LOCALAPPDATA").map_or("", String::as_str),
        map.get("ProgramFiles").map_or("", String::as_str),
        map.get("ProgramFiles(x86)").map_or("", String::as_str),
        map.get("AGY_FAST_RG_PATH").map_or("", String::as_str),
        map.get("AGY_FAST_IDE_ROOT").map_or("", String::as_str),
        map.get("AGY_FAST_DISABLE_BUNDLED_RG")
            .map_or("", String::as_str),
    );
    if let Ok(guard) = RG_BINARY_CACHE.lock()
        && let Some((k, v)) = guard.as_ref()
        && *k == cache_key
    {
        return v.clone();
    }

    let explicit = map
        .get("AGY_FAST_RG_PATH")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let resolved = if let Some(exp) = explicit {
        let p = Path::new(exp);
        if is_executable_file_sync(p) {
            Some(resolve_path(exp, None).to_string_lossy().into_owned())
        } else {
            None
        }
    } else if raw_path.trim().is_empty() {
        None
    } else {
        let enriched = build_enriched_path(map);
        find_binary_in_path_sync("rg", &enriched)
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| {
                if map.get("AGY_FAST_DISABLE_BUNDLED_RG").map(String::as_str) == Some("1") {
                    return None;
                }
                bundled_ripgrep_candidates(map, &home)
                    .into_iter()
                    .find(|c| is_executable_file_sync(c))
                    .map(|p| p.to_string_lossy().into_owned())
            })
    };

    if let Ok(mut guard) = RG_BINARY_CACHE.lock() {
        *guard = Some((cache_key, resolved.clone()));
    }
    resolved
}

/// Checks (with caching) whether `rg --version` succeeds within 2 seconds.
pub async fn is_ripgrep_available() -> bool {
    let Some(rg_bin) = resolve_ripgrep_binary(None) else {
        return false;
    };
    if let Ok(guard) = RG_AVAILABLE_CACHE.lock()
        && let Some((bin, avail)) = guard.as_ref()
        && *bin == rg_bin
    {
        return *avail;
    }
    let opts = ExecOptions {
        cwd: Some(std::env::temp_dir()),
        timeout_ms: Some(2000),
        max_output_bytes: Some(4096),
        env: None,
        cancel: None,
    };
    let res = exec_binary_async(&rg_bin, &["--version".to_owned()], &opts).await;
    let available = res.error.is_none() && !res.timed_out && res.exit_code == Some(0);
    if !res.timed_out
        && let Ok(mut guard) = RG_AVAILABLE_CACHE.lock()
    {
        *guard = Some((rg_bin, available));
    }
    available
}

/// Resolves the POSIX `sh` executable path, handling custom Android/Termux `PREFIX`
/// and avoiding non-POSIX shells (`fish`, `nu`, `csh`, `tcsh`, `pwsh`).
pub fn resolve_posix_shell_option<S: std::hash::BuildHasher>(
    env: &HashMap<String, String, S>,
) -> String {
    let is_android = cfg!(target_os = "android");
    let raw_prefix = env.get("PREFIX").map_or("", |s| s.trim());
    let prefix = if raw_prefix.starts_with('/') {
        normalize_lexical(Path::new(raw_prefix))
            .to_string_lossy()
            .trim_end_matches('/')
            .to_owned()
    } else {
        String::new()
    };
    let has_android_prefix = !prefix.is_empty()
        && (is_android
            || env.get("TERMUX_VERSION").is_some_and(|s| !s.is_empty())
            || ANDROID_PREFIX_RE
                .as_ref()
                .is_some_and(|r| r.is_match(&prefix)));

    if !is_android && !has_android_prefix {
        if is_executable_file_sync(Path::new("/bin/sh")) {
            return "/bin/sh".to_owned();
        }
    } else if (prefix.is_empty() || prefix == TERMUX_DEFAULT_PREFIX)
        && is_executable_file_sync(Path::new(TERMUX_DEFAULT_SH))
    {
        return TERMUX_DEFAULT_SH.to_owned();
    }

    let mut candidates: Vec<String> = Vec::new();
    if !prefix.is_empty() {
        candidates.push(format!("{prefix}/bin/sh"));
    }
    let (_, raw_path) = get_env_path_key_and_value(env, false);
    for raw_dir in raw_path.split(':') {
        let dir = raw_dir.trim();
        if dir.starts_with('/') {
            candidates.push(format!("{}/sh", dir.trim_end_matches('/')));
        }
    }
    candidates.push("/bin/sh".to_owned());
    candidates.push("/system/bin/sh".to_owned());
    candidates.push(TERMUX_DEFAULT_SH.to_owned());

    let mut seen: HashSet<String> = HashSet::new();
    for cand in candidates {
        if !seen.insert(cand.clone()) {
            continue;
        }
        if is_executable_file_sync(Path::new(&cand)) {
            return cand;
        }
    }

    let env_shell = env.get("SHELL").map_or("", |s| s.trim());
    if env_shell.starts_with('/')
        && NON_POSIX_SHELL_RE
            .as_ref()
            .is_none_or(|r| !r.is_match(env_shell))
        && is_executable_file_sync(Path::new(env_shell))
    {
        return env_shell.to_owned();
    }

    "/bin/sh".to_owned()
}

#[derive(Debug, Default)]
struct StreamBuffer {
    bytes: Vec<u8>,
    truncated: bool,
}

fn spawn_drain_task<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    max_bytes: usize,
) -> (Arc<Mutex<StreamBuffer>>, tokio::task::JoinHandle<()>) {
    let shared = Arc::new(Mutex::new(StreamBuffer::default()));
    let shared_clone = Arc::clone(&shared);
    let handle = tokio::spawn(async move {
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let Some(data) = chunk.get(..n) else {
                        break;
                    };
                    if let Ok(mut guard) = shared_clone.lock() {
                        if guard.bytes.len() >= max_bytes {
                            guard.truncated = true;
                        } else {
                            let remaining = max_bytes - guard.bytes.len();
                            if data.len() > remaining {
                                if let Some(slice) = data.get(..remaining) {
                                    guard.bytes.extend_from_slice(slice);
                                }
                                guard.truncated = true;
                            } else {
                                guard.bytes.extend_from_slice(data);
                            }
                        }
                    }
                }
            }
        }
    });
    (shared, handle)
}

fn take_stream_buffer(shared: &Arc<Mutex<StreamBuffer>>) -> (Vec<u8>, bool) {
    shared
        .lock()
        .map(|mut guard| (std::mem::take(&mut guard.bytes), guard.truncated))
        .unwrap_or_default()
}

async fn wait_for_cancel(cancel: Option<&Arc<AtomicBool>>) {
    let Some(flag) = cancel else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if flag.load(Ordering::Acquire) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(CANCEL_POLL_MS)).await;
    }
}

#[cfg(unix)]
fn signal_name(sig: i32) -> String {
    match sig {
        1 => "SIGHUP".to_owned(),
        2 => "SIGINT".to_owned(),
        3 => "SIGQUIT".to_owned(),
        4 => "SIGILL".to_owned(),
        6 => "SIGABRT".to_owned(),
        8 => "SIGFPE".to_owned(),
        9 => "SIGKILL".to_owned(),
        11 => "SIGSEGV".to_owned(),
        13 => "SIGPIPE".to_owned(),
        14 => "SIGALRM".to_owned(),
        15 => "SIGTERM".to_owned(),
        other => format!("SIG{other}"),
    }
}

fn extract_status(status: std::process::ExitStatus) -> (Option<i32>, Option<String>) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        (status.code(), status.signal().map(signal_name))
    }
    #[cfg(not(unix))]
    {
        (status.code(), None)
    }
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn aborted_result() -> ExecResult {
    ExecResult {
        aborted: true,
        ..ExecResult::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShellMode {
    None,
    #[cfg_attr(
        windows,
        expect(dead_code, reason = "constructed only on non-Windows targets")
    )]
    PosixDefault,
    #[cfg(windows)]
    WindowsCmd,
}

pub(crate) async fn spawn_and_collect(
    command_or_bin: &str,
    args: &[String],
    shell_mode: ShellMode,
    opts: &ExecOptions,
) -> ExecResult {
    if opts
        .cancel
        .as_ref()
        .is_some_and(|c| c.load(Ordering::Acquire))
    {
        return aborted_result();
    }

    let start = Instant::now();
    let max_output_bytes = opts.max_output_bytes.unwrap_or(DEFAULT_MAX_OUTPUT_BYTES);
    let timeout_ms = opts
        .timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .max(MIN_TIMEOUT_MS);
    let detached = !cfg!(windows);

    let spawn_env = match opts.env.as_ref() {
        Some(map) => map.clone(),
        None => build_spawn_env(None),
    };

    let mut cmd = match shell_mode {
        ShellMode::None => {
            let mut c = Command::new(command_or_bin);
            c.args(args);
            c
        }
        ShellMode::PosixDefault => {
            let sh = resolve_posix_shell_option(&spawn_env);
            let mut c = Command::new(sh);
            c.arg("-c").arg(command_or_bin);
            c
        }
        #[cfg(windows)]
        ShellMode::WindowsCmd => {
            let cmd_exe = std::env::var("ComSpec")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    crate::utils::exec_utils::decode::get_windows_system32_binary("cmd.exe")
                        .0
                        .to_string_lossy()
                        .into_owned()
                });
            let mut c = Command::new(cmd_exe);
            c.args(["/d", "/s", "/c", command_or_bin]);
            c
        }
    };

    if let Some(cwd) = opts.cwd.as_ref() {
        cmd.current_dir(cwd);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear()
        .envs(&spawn_env);

    #[cfg(unix)]
    if detached {
        cmd.process_group(0);
    }

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return ExecResult {
                duration_ms: elapsed_ms(start),
                error: Some(err.to_string()),
                ..ExecResult::default()
            };
        }
    };

    let pid = child.id();
    if let Some(p) = pid
        && let Ok(mut guard) = ACTIVE_CHILD_TREES.lock()
    {
        guard.insert(p, detached);
    }
    let mut tree_guard = ChildTreeGuard::new(pid, detached);

    let stdout_pipe = child
        .stdout
        .take()
        .map(|r| spawn_drain_task(r, max_output_bytes));
    let stderr_pipe = child
        .stderr
        .take()
        .map(|r| spawn_drain_task(r, max_output_bytes));
    tree_guard.stdout_abort = stdout_pipe.as_ref().map(|(_, h)| h.abort_handle());
    tree_guard.stderr_abort = stderr_pipe.as_ref().map(|(_, h)| h.abort_handle());

    let sleep = tokio::time::sleep(Duration::from_millis(timeout_ms));
    tokio::pin!(sleep);

    let mut timed_out = false;
    let mut was_aborted = false;
    let mut exit_code = None;
    let mut signal = None;
    let mut error = None;
    let mut kill_triggered = false;

    tokio::select! {
        wait_res = child.wait() => {
            match wait_res {
                Ok(status) => {
                    let (c, s) = extract_status(status);
                    exit_code = c;
                    signal = s;
                }
                Err(err) => {
                    error = Some(err.to_string());
                }
            }
        }
        () = &mut sleep => {
            timed_out = true;
            kill_triggered = true;
        }
        () = wait_for_cancel(opts.cancel.as_ref()) => {
            was_aborted = true;
            kill_triggered = true;
        }
    }

    let settle_deadline = if kill_triggered {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(SETTLE_FALLBACK_MS);
        #[cfg(unix)]
        {
            if let Some(p) = pid {
                send_unix_signal(p, detached, rustix::process::Signal::TERM);
            }
            match tokio::time::timeout(Duration::from_millis(SIGKILL_GRACE_MS), child.wait()).await
            {
                Ok(Ok(status)) => {
                    let (c, s) = extract_status(status);
                    exit_code = c;
                    signal = s;
                    if let Some(p) = pid
                        && detached
                    {
                        send_unix_signal(p, true, rustix::process::Signal::KILL);
                    }
                }
                Ok(Err(err)) => {
                    error = Some(err.to_string());
                    if let Some(p) = pid
                        && detached
                    {
                        send_unix_signal(p, true, rustix::process::Signal::KILL);
                    }
                }
                Err(_) => {
                    if let Some(p) = pid {
                        send_unix_signal(p, detached, rustix::process::Signal::KILL);
                    }
                    match tokio::time::timeout_at(deadline, child.wait()).await {
                        Ok(Ok(status)) => {
                            let (c, s) = extract_status(status);
                            exit_code = c;
                            signal = s;
                        }
                        Ok(Err(err)) => {
                            error = Some(err.to_string());
                        }
                        Err(_) => {
                            // Settle fallback: child ignored SIGKILL (e.g. uninterruptible sleep).
                            exit_code = None;
                            signal = Some("SIGKILL".to_owned());
                        }
                    }
                }
            }
        }
        #[cfg(windows)]
        {
            if let Some(p) = pid
                && !spawn_windows_taskkill(p)
            {
                let _ = child.start_kill();
            }
            match tokio::time::timeout_at(deadline, child.wait()).await {
                Ok(Ok(status)) => {
                    let (c, s) = extract_status(status);
                    exit_code = c;
                    signal = s;
                }
                Ok(Err(err)) => {
                    error = Some(err.to_string());
                }
                Err(_) => {
                    let _ = child.start_kill();
                    // Settle fallback: grandchild may still hold pipes open or child ignored kill.
                    exit_code = None;
                    signal = Some("SIGKILL".to_owned());
                }
            }
        }
        Some(deadline)
    } else {
        None
    };

    let drain_deadline = settle_deadline
        .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_millis(SETTLE_FALLBACK_MS));
    let mut drain_timed_out = false;

    let (stdout_bytes, stdout_trunc) = match stdout_pipe {
        Some((buf, mut handle)) => {
            if tokio::time::timeout_at(drain_deadline, &mut handle)
                .await
                .is_err()
            {
                drain_timed_out = true;
                handle.abort();
            }
            take_stream_buffer(&buf)
        }
        None => (Vec::new(), false),
    };

    let (stderr_bytes, stderr_trunc) = match stderr_pipe {
        Some((buf, mut handle)) => {
            if tokio::time::timeout_at(drain_deadline, &mut handle)
                .await
                .is_err()
            {
                drain_timed_out = true;
                handle.abort();
            }
            take_stream_buffer(&buf)
        }
        None => (Vec::new(), false),
    };

    if drain_timed_out {
        // A background grandchild may still hold stdout/stderr open after the direct child exited.
        #[cfg(unix)]
        tree_guard.kill_tree_force();
        #[cfg(windows)]
        if let Some(p) = pid
            && !spawn_windows_taskkill(p)
        {
            let _ = child.start_kill();
        }
    }

    tree_guard.remove_from_active();
    tree_guard.disarm();

    ExecResult {
        stdout: decode_process_output(&stdout_bytes, stdout_trunc),
        stderr: decode_process_output(&stderr_bytes, stderr_trunc),
        exit_code,
        signal,
        timed_out,
        aborted: was_aborted,
        truncated: stdout_trunc || stderr_trunc,
        error,
        duration_ms: elapsed_ms(start),
    }
}

/// Executes a binary directly (no shell) and collects bounded stdout/stderr.
pub async fn exec_binary_async(bin: &str, args: &[String], opts: &ExecOptions) -> ExecResult {
    spawn_and_collect(bin, args, ShellMode::None, opts).await
}

/// Executes a shell command (POSIX `sh -c` on Unix, routed via `plan_windows_shell_route`
/// on Windows) with `GIT_TERMINAL_PROMPT=0` and `GCM_INTERACTIVE=never` injected when unset.
pub async fn run_shell_command_async(command: &str, opts: &ExecOptions) -> ExecResult {
    if opts
        .cancel
        .as_ref()
        .is_some_and(|c| c.load(Ordering::Acquire))
    {
        return aborted_result();
    }
    let effective_opts = ExecOptions {
        cwd: opts.cwd.clone(),
        timeout_ms: opts.timeout_ms,
        max_output_bytes: opts.max_output_bytes,
        env: Some(with_non_interactive_git_env(opts.env.as_ref())),
        cancel: opts.cancel.clone(),
    };
    #[cfg(windows)]
    {
        crate::utils::exec_utils::windows::run_windows_shell_command(command, &effective_opts).await
    }
    #[cfg(not(windows))]
    {
        spawn_and_collect(command, &[], ShellMode::PosixDefault, &effective_opts).await
    }
}
