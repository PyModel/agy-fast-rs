use super::{
    ANDROID_PREFIX_RE, Command, ENRICHED_PATH_CACHE, HashMap, HashSet, NON_POSIX_SHELL_RE, Path,
    PathBuf, TERMUX_DEFAULT_PREFIX, TERMUX_DEFAULT_SH, cached_current_exe, home_dir,
    normalize_lexical, resolve_path,
};

pub(super) fn current_process_env() -> HashMap<String, String> {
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

/// A command for `program` that does not fork this process, and whether `program` was looked up.
///
/// With a replaced environment, `std` can use `posix_spawn` only for a program path. For a bare
/// name it forks, and a fork costs more the more memory this process holds. So look the name up
/// here, the way `execvp` does. A relative `PATH` entry depends on the directory of the child and
/// ends the lookup.
pub(super) fn program_command(program: &str, env: &HashMap<String, String>) -> (Command, bool) {
    #[cfg(unix)]
    if !program.contains('/')
        && let Some(dirs) = env.get("PATH")
        && let Some(path) = dirs
            .split(':')
            .map(Path::new)
            .take_while(|dir| dir.is_absolute())
            .map(|dir| dir.join(program))
            .find(|candidate| is_executable_file_sync(candidate))
    {
        let mut command = Command::new(path);
        command.arg0(program);
        return (command, true);
    }
    #[cfg(not(unix))]
    let _ = env;
    (Command::new(program), false)
}

/// Whether `execvp` would not stop at a found program that failed to start with `err`.
pub(super) fn execvp_would_go_on(err: &std::io::Error) -> bool {
    const ENOEXEC: i32 = 8;
    err.kind() == std::io::ErrorKind::NotFound || err.raw_os_error() == Some(ENOEXEC)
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
