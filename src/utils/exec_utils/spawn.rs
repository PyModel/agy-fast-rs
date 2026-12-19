//! Child-process spawning, bounded pipe draining, environment helpers, POSIX shell
//! resolution, ripgrep discovery, and active-child process-tree termination.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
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
#[cfg(unix)]
const SHUTDOWN_SIGKILL_GRACE_MS: u64 = 200;
const SETTLE_FALLBACK_MS: u64 = 1500;
const CANCEL_POLL_MIN_MS: u64 = 2;
const CANCEL_POLL_MAX_MS: u64 = 10;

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

static CURRENT_EXE: OnceLock<Option<PathBuf>> = OnceLock::new();

fn cached_current_exe() -> Option<&'static Path> {
    CURRENT_EXE
        .get_or_init(|| std::env::current_exe().ok())
        .as_deref()
}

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
/// (`SIGTERM`, escalating to `SIGKILL` after a short grace period on Unix;
/// `taskkill /T /F` on Windows).
pub fn terminate_active_children() {
    let entries: Vec<(u32, bool)> = ACTIVE_CHILD_TREES
        .lock()
        .map(|mut guard| guard.drain().collect())
        .unwrap_or_default();
    if entries.is_empty() {
        return;
    }

    for &(pid, detached) in &entries {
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

    #[cfg(unix)]
    {
        let is_alive = |pid: u32, detached: bool| -> bool {
            let Ok(raw) = i32::try_from(pid) else {
                return false;
            };
            if raw <= 0 {
                return false;
            }
            let Some(rpid) = rustix::process::Pid::from_raw(raw) else {
                return false;
            };
            if detached && raw > 1 {
                rustix::process::test_kill_process_group(rpid).is_ok()
            } else {
                rustix::process::test_kill_process(rpid).is_ok()
            }
        };

        let deadline = Instant::now() + Duration::from_millis(SHUTDOWN_SIGKILL_GRACE_MS);
        while Instant::now() < deadline {
            if !entries
                .iter()
                .any(|&(pid, detached)| is_alive(pid, detached))
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        for &(pid, detached) in &entries {
            if is_alive(pid, detached) {
                send_unix_signal(pid, detached, rustix::process::Signal::KILL);
            }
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
    let exe_path = cached_current_exe()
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

    if let Some(exe) = cached_current_exe()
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

pub(crate) fn resolve_windows_comspec(env: Option<&HashMap<String, String>>) -> String {
    if let Some(map) = env {
        if let Some(val) = map.get("ComSpec").filter(|s| !s.trim().is_empty()) {
            return val.clone();
        }
        if let Some(val) = map
            .iter()
            .find(|(k, v)| k.eq_ignore_ascii_case("ComSpec") && !v.trim().is_empty())
            .map(|(_, v)| v)
        {
            return val.clone();
        }
    }
    std::env::var("ComSpec")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            crate::utils::exec_utils::decode::get_windows_system32_binary("cmd.exe")
                .0
                .to_string_lossy()
                .into_owned()
        })
}

pub(crate) fn is_executable_file_sync(path: &Path) -> bool {
    #[cfg(unix)]
    {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        meta.is_file() && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(path).is_ok_and(|m| m.is_file())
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

const TAIL_RING_CAPACITY: usize = 16 * 1024;
const TAIL_RING_MIN_MAX_BYTES: usize = 4 * 1024;

/// Fixed-capacity lazy circular buffer retaining the true tail of oversized command streams.
#[derive(Debug, Default)]
struct TailRing {
    capacity: usize,
    buffer: Vec<u8>,
    cursor: usize,
    len: usize,
    total_pushed: u64,
}

impl TailRing {
    const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            buffer: Vec::new(),
            cursor: 0,
            len: 0,
            total_pushed: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.total_pushed = self
            .total_pushed
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        if self.capacity == 0 {
            return;
        }
        if self.buffer.is_empty() {
            self.buffer = vec![0u8; self.capacity];
        }
        if bytes.len() >= self.capacity {
            if let Some(tail) = bytes.get(bytes.len() - self.capacity..)
                && let Some(dst) = self.buffer.get_mut(..self.capacity)
            {
                dst.copy_from_slice(tail);
            }
            self.cursor = 0;
            self.len = self.capacity;
            return;
        }
        let first = bytes.len().min(self.capacity - self.cursor);
        if let (Some(dst), Some(src)) = (
            self.buffer.get_mut(self.cursor..self.cursor + first),
            bytes.get(..first),
        ) {
            dst.copy_from_slice(src);
        }
        let rem = bytes.len() - first;
        if rem > 0
            && let (Some(dst), Some(src)) = (self.buffer.get_mut(..rem), bytes.get(first..))
        {
            dst.copy_from_slice(src);
        }
        self.cursor = (self.cursor + bytes.len()) % self.capacity;
        self.len = (self.len + bytes.len()).min(self.capacity);
    }

    fn take_tail(&self) -> Vec<u8> {
        if self.len == 0 {
            return Vec::new();
        }
        if self.len < self.capacity {
            return self.buffer.get(..self.len).unwrap_or(&[]).to_vec();
        }
        let mut out = Vec::with_capacity(self.capacity);
        out.extend_from_slice(self.buffer.get(self.cursor..self.capacity).unwrap_or(&[]));
        out.extend_from_slice(self.buffer.get(..self.cursor).unwrap_or(&[]));
        out
    }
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
    let tail_cap = if max_bytes >= TAIL_RING_MIN_MAX_BYTES {
        TAIL_RING_CAPACITY.min(max_bytes / 4)
    } else {
        0
    };
    let head_cap = max_bytes.saturating_sub(tail_cap.saturating_add(64));
    let handle = tokio::spawn(async move {
        let mut chunk = [0u8; 8192];
        let mut bytes_collected = 0usize;
        let mut marked_truncated = false;
        let mut tail_ring = TailRing::new(tail_cap);
        let cap_limit = if tail_cap > 0 { head_cap } else { max_bytes };
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let Some(data) = chunk.get(..n) else {
                        break;
                    };
                    if marked_truncated {
                        tail_ring.push(data);
                        continue;
                    }
                    if bytes_collected >= cap_limit {
                        marked_truncated = true;
                        tail_ring.push(data);
                        if let Ok(mut guard) = shared_clone.lock() {
                            guard.truncated = true;
                        }
                        continue;
                    }
                    let remaining = cap_limit - bytes_collected;
                    if let Ok(mut guard) = shared_clone.lock() {
                        if data.len() > remaining {
                            if let Some(slice) = data.get(..remaining) {
                                guard.bytes.extend_from_slice(slice);
                                bytes_collected += slice.len();
                            }
                            if let Some(overflow) = data.get(remaining..) {
                                tail_ring.push(overflow);
                            }
                            guard.truncated = true;
                            marked_truncated = true;
                        } else {
                            guard.bytes.extend_from_slice(data);
                            bytes_collected += data.len();
                        }
                    }
                }
            }
        }
        if marked_truncated && tail_ring.len > 0 {
            let tail = tail_ring.take_tail();
            let omitted = tail_ring
                .total_pushed
                .saturating_sub(u64::try_from(tail.len()).unwrap_or(u64::MAX));
            if let Ok(mut guard) = shared_clone.lock() {
                if omitted > 0 {
                    let notice = format!("\n... [truncated {omitted} middle bytes] ...\n");
                    guard.bytes.extend_from_slice(notice.as_bytes());
                }
                guard.bytes.extend_from_slice(&tail);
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
    let mut poll_ms = CANCEL_POLL_MIN_MS;
    loop {
        if flag.load(Ordering::Acquire) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(poll_ms)).await;
        poll_ms = (poll_ms * 2).min(CANCEL_POLL_MAX_MS);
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

async fn await_stream_drain(
    pipe: Option<(Arc<Mutex<StreamBuffer>>, tokio::task::JoinHandle<()>)>,
    deadline: tokio::time::Instant,
) -> (Vec<u8>, bool, bool) {
    match pipe {
        Some((buf, mut handle)) => {
            let timed_out = tokio::time::timeout_at(deadline, &mut handle)
                .await
                .is_err();
            if timed_out {
                handle.abort();
            }
            let (bytes, trunc) = take_stream_buffer(&buf);
            (bytes, trunc, timed_out)
        }
        None => (Vec::new(), false, false),
    }
}

pub(crate) async fn spawn_and_collect(
    command_or_bin: &str,
    args: &[String],
    shell_mode: ShellMode,
    opts: &ExecOptions,
) -> ExecResult {
    let spawn_env = match opts.env.as_ref() {
        Some(map) => Arc::new(map.clone()),
        None => Arc::new(build_spawn_env(None)),
    };
    spawn_and_collect_with_env(command_or_bin, args, shell_mode, opts, spawn_env).await
}

pub(crate) async fn spawn_and_collect_with_env(
    command_or_bin: &str,
    args: &[String],
    shell_mode: ShellMode,
    opts: &ExecOptions,
    spawn_env: Arc<HashMap<String, String>>,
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
            use std::os::windows::process::CommandExt;
            let cmd_exe = resolve_windows_comspec(Some(&spawn_env));
            let mut std_cmd = std::process::Command::new(cmd_exe);
            std_cmd.args(["/d", "/s", "/c"]);
            std_cmd.raw_arg(format!("\"{command_or_bin}\""));
            Command::from(std_cmd)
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
        .envs(spawn_env.as_ref());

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
    let (
        (stdout_bytes, stdout_trunc, stdout_drain_timed_out),
        (stderr_bytes, stderr_trunc, stderr_drain_timed_out),
    ) = tokio::join!(
        await_stream_drain(stdout_pipe, drain_deadline),
        await_stream_drain(stderr_pipe, drain_deadline),
    );
    let drain_timed_out = stdout_drain_timed_out || stderr_drain_timed_out;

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

#[cfg(not(windows))]
fn is_posix_shell_builtin_or_keyword(token: &str) -> bool {
    matches!(
        token,
        "." | ":"
            | "["
            | "alias"
            | "bg"
            | "break"
            | "builtin"
            | "case"
            | "cd"
            | "command"
            | "continue"
            | "declare"
            | "do"
            | "done"
            | "echo"
            | "elif"
            | "else"
            | "enable"
            | "esac"
            | "eval"
            | "exec"
            | "exit"
            | "export"
            | "false"
            | "fc"
            | "fg"
            | "fi"
            | "for"
            | "function"
            | "getopts"
            | "hash"
            | "help"
            | "if"
            | "in"
            | "jobs"
            | "kill"
            | "let"
            | "local"
            | "logout"
            | "mapfile"
            | "popd"
            | "printf"
            | "pushd"
            | "pwd"
            | "read"
            | "readarray"
            | "readonly"
            | "return"
            | "select"
            | "set"
            | "shift"
            | "shopt"
            | "source"
            | "suspend"
            | "test"
            | "then"
            | "time"
            | "times"
            | "trap"
            | "true"
            | "type"
            | "typeset"
            | "ulimit"
            | "umask"
            | "unalias"
            | "unset"
            | "until"
            | "wait"
            | "while"
    )
}

#[cfg(not(windows))]
fn try_parse_direct_unix_command(
    command: &str,
    env: &HashMap<String, String>,
    cwd: Option<&Path>,
) -> Option<(String, Vec<String>)> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }
    for b in trimmed.bytes() {
        if matches!(
            b,
            b'|' | b'&'
                | b';'
                | b'<'
                | b'>'
                | b'('
                | b')'
                | b'$'
                | b'`'
                | b'\''
                | b'"'
                | b'\n'
                | b'\r'
                | b'*'
                | b'?'
                | b'['
                | b']'
                | b'#'
                | b'~'
                | b'='
                | b'%'
                | b'!'
                | b'{'
                | b'}'
                | b'\\'
        ) || (b < 0x20 && b != b'\t')
            || b == 0x7f
        {
            return None;
        }
    }
    let mut parts = trimmed.split([' ', '\t']).filter(|s| !s.is_empty());
    let first = parts.next()?;
    if is_posix_shell_builtin_or_keyword(first) {
        return None;
    }
    let resolved_bin = if first.contains('/') {
        let cand = Path::new(first);
        let full = if cand.is_absolute() {
            cand.to_path_buf()
        } else {
            match cwd {
                Some(dir) => dir.join(cand),
                None => std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(cand),
            }
        };
        if !is_executable_file_sync(&full) {
            return None;
        }
        full.to_string_lossy().into_owned()
    } else {
        let (_, path_val) = get_env_path_key_and_value(env, false);
        let resolved_path = if let Some(dir) = cwd {
            let base_dir = if dir.is_absolute() {
                dir.to_path_buf()
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(dir)
            };
            path_val
                .split(':')
                .map(|entry| {
                    let raw = entry.trim().trim_matches('"').trim();
                    if raw.is_empty() || Path::new(raw).is_absolute() {
                        entry.to_string()
                    } else {
                        base_dir.join(raw).to_string_lossy().into_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join(":")
        } else {
            path_val
        };
        find_binary_in_path_sync(first, &resolved_path)?
            .to_string_lossy()
            .into_owned()
    };
    let args: Vec<String> = parts.map(ToOwned::to_owned).collect();
    Some((resolved_bin, args))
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
    let spawn_env = Arc::new(with_non_interactive_git_env(opts.env.as_ref()));
    #[cfg(windows)]
    {
        let effective_opts = ExecOptions {
            cwd: opts.cwd.clone(),
            timeout_ms: opts.timeout_ms,
            max_output_bytes: opts.max_output_bytes,
            env: Some(spawn_env.as_ref().clone()),
            cancel: opts.cancel.clone(),
        };
        crate::utils::exec_utils::windows::run_windows_shell_command(command, &effective_opts).await
    }
    #[cfg(not(windows))]
    {
        if let Some((bin, args)) =
            try_parse_direct_unix_command(command, &spawn_env, opts.cwd.as_deref())
        {
            let res = spawn_and_collect_with_env(
                &bin,
                &args,
                ShellMode::None,
                opts,
                Arc::clone(&spawn_env),
            )
            .await;
            // Fall back to POSIX shell if direct exec failed with ENOEXEC (e.g. shebang-less script).
            if res
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Exec format error") || e.contains("os error 8"))
            {
                return spawn_and_collect_with_env(
                    command,
                    &[],
                    ShellMode::PosixDefault,
                    opts,
                    spawn_env,
                )
                .await;
            }
            return res;
        }
        spawn_and_collect_with_env(command, &[], ShellMode::PosixDefault, opts, spawn_env).await
    }
}

#[cfg(test)]
mod tests {
    #[cfg(not(windows))]
    use super::*;

    #[cfg(not(windows))]
    #[test]
    fn direct_unix_command_fast_path_filters_shell_syntax_and_builtins() {
        let env = build_spawn_env(None);
        assert!(try_parse_direct_unix_command("echo hi", &env, None).is_none());
        assert!(try_parse_direct_unix_command("FOO=1 env", &env, None).is_none());
        assert!(try_parse_direct_unix_command("git status | head", &env, None).is_none());
        assert!(try_parse_direct_unix_command("git status --short", &env, None).is_some());
    }
}
