//! Port of `src/utils/session-workspace.ts`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::utils::fs_utils::{home_dir, normalize_lexical, relative_path, resolve_path};

static INSTALLED_PLUGIN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|/)(?:\.gemini/(?:config/|antigravity[^/]*/)?plugins|\.agents/plugins)/[^/]+(?:/|$)",
    )
    .ok()
});

fn env_get(env: Option<&HashMap<String, String>>, key: &str) -> Option<String> {
    match env {
        Some(map) => map.get(key).cloned(),
        None => std::env::var(key).ok(),
    }
}

#[must_use]
pub fn is_subagent_session(payload: &Value) -> bool {
    let read_id = |a: &str, b: &str| -> Option<String> {
        for k in [a, b] {
            if let Some(s) = payload.get(k).and_then(Value::as_str) {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
        None
    };
    let Some(conv_id) = read_id("conversationId", "conversation_id") else {
        return false;
    };
    let root_id = read_id("rootConversationId", "root_conversation_id");
    let parent_id = read_id("parentConversationId", "parent_conversation_id");
    root_id.is_some_and(|r| r != conv_id) || parent_id.is_some_and(|p| p != conv_id)
}

pub fn is_full_absolute_path(dir_path: &str) -> bool {
    if cfg!(windows) {
        let bytes = dir_path.as_bytes();
        let drive = bytes.len() >= 3
            && bytes.first().is_some_and(u8::is_ascii_alphabetic)
            && bytes.get(1).copied() == Some(b':')
            && matches!(bytes.get(2).copied(), Some(b'\\' | b'/'));
        let unc = bytes.len() >= 3
            && bytes.get(..2) == Some(b"\\\\")
            && bytes.get(2).copied() != Some(b'\\');
        drive || unc
    } else {
        Path::new(dir_path).is_absolute()
    }
}

#[must_use]
pub fn canonicalize_dir_sync(dir_path: &Path) -> PathBuf {
    let resolved = resolve_path(&dir_path.to_string_lossy(), None);
    std::fs::canonicalize(&resolved).unwrap_or(resolved)
}

pub(crate) fn strip_verbatim_prefix_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\unc\"))
    {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

#[must_use]
pub fn is_same_or_subdir(candidate: &Path, root: &Path) -> bool {
    let case_insensitive = cfg!(any(target_os = "windows", target_os = "macos"));
    let cand_clean = strip_verbatim_prefix_path(candidate);
    let root_clean = strip_verbatim_prefix_path(root);
    let cand_str = normalize_lexical(&cand_clean)
        .to_string_lossy()
        .into_owned();
    let root_str = normalize_lexical(&root_clean)
        .to_string_lossy()
        .into_owned();
    let (nc, nr) = if case_insensitive {
        (cand_str.to_lowercase(), root_str.to_lowercase())
    } else {
        (cand_str, root_str)
    };
    let rel = relative_path(Path::new(&nr), Path::new(&nc));
    let rel_str = rel.to_string_lossy();
    if rel_str.is_empty() {
        return true;
    }
    let sep = std::path::MAIN_SEPARATOR;
    rel_str != ".." && !rel_str.starts_with(&format!("..{sep}")) && !rel.is_absolute()
}

pub fn is_installed_plugin_path(dir_path: &Path) -> bool {
    let posix = dir_path.to_string_lossy().replace('\\', "/");
    INSTALLED_PLUGIN_RE
        .as_ref()
        .is_some_and(|r| r.is_match(&posix))
}

#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn resolve_home_from_env(env: Option<&HashMap<String, String>>) -> Option<PathBuf> {
    let candidates = if cfg!(windows) {
        [env_get(env, "USERPROFILE"), env_get(env, "HOME")]
    } else {
        [env_get(env, "HOME"), env_get(env, "USERPROFILE")]
    };
    for cand in candidates.into_iter().flatten() {
        let t = cand.trim();
        if !t.is_empty() && is_full_absolute_path(t) {
            return Some(resolve_path(t, None));
        }
    }
    home_dir().filter(|h| is_full_absolute_path(&h.to_string_lossy()))
}

#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn is_home_or_system_root(dir_path: &Path, env: Option<&HashMap<String, String>>) -> bool {
    let canon = canonicalize_dir_sync(dir_path);
    if canon.parent().is_none() {
        return true;
    }
    if let Some(home) = resolve_home_from_env(env) {
        let canon_home = canonicalize_dir_sync(&home);
        if canon == canon_home || is_same_or_subdir(&canon_home, &canon) {
            return true;
        }
    }
    false
}

fn is_plugin_dev_checkout(dir: &Path) -> bool {
    dir.join("src").join("mcp-server.ts").exists()
        || (dir.join("Cargo.toml").exists() && dir.join("src").join("main.rs").exists())
}

#[must_use]
pub(crate) fn detect_plugin_install_dir(
    candidate_dir: &Path,
    script_plugin_root: &Path,
    env: Option<&HashMap<String, String>>,
    allow_linked_dev_checkout: bool,
) -> Option<String> {
    let resolved_candidate = resolve_path(&candidate_dir.to_string_lossy(), None);
    let canon_candidate = canonicalize_dir_sync(&resolved_candidate);

    for env_root in [env_get(env, "PLUGIN_ROOT"), env_get(env, "AGY_PLUGIN_ROOT")]
        .into_iter()
        .flatten()
    {
        let trimmed = env_root.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resolved_env = resolve_path(trimmed, None);
        let canon_env = canonicalize_dir_sync(&resolved_env);
        if is_same_or_subdir(&canon_candidate, &canon_env) {
            if !allow_linked_dev_checkout {
                return Some(trimmed.to_string());
            }
            let is_dev = is_plugin_dev_checkout(&canon_env);
            if !is_dev
                || is_same_or_subdir(&resolved_candidate, &resolved_env)
                || is_installed_plugin_path(&resolved_candidate)
            {
                return Some(trimmed.to_string());
            }
        }
    }

    let resolved_script = resolve_path(&script_plugin_root.to_string_lossy(), None);
    let canon_script = canonicalize_dir_sync(&resolved_script);
    if is_same_or_subdir(&canon_candidate, &canon_script) {
        let is_runtime_only =
            canon_script.join("plugin.json").exists() && !is_plugin_dev_checkout(&canon_script);
        if is_installed_plugin_path(&resolved_candidate)
            || is_installed_plugin_path(&canon_script)
            || is_runtime_only
        {
            return Some(script_plugin_root.to_string_lossy().into_owned());
        }
    }
    None
}

fn expand_leading_tilde(raw: &str, env: Option<&HashMap<String, String>>) -> String {
    if raw == "~" {
        return resolve_home_from_env(env)
            .map_or_else(|| raw.to_string(), |h| h.to_string_lossy().into_owned());
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(h) = resolve_home_from_env(env)
    {
        return h.join(rest).to_string_lossy().into_owned();
    }
    raw.to_string()
}

/// Trims `raw` and resolves `~`, `~/...`, or `~\...` against `resolve_home_from_env(env)`,
/// falling back to `resolve_path(trimmed, base)` for ordinary absolute or relative paths.
/// Returns `None` when `raw` is empty or whitespace-only.
#[must_use]
pub(crate) fn resolve_tilde_path(
    raw: &str,
    base: Option<&Path>,
    env: Option<&HashMap<String, String>>,
) -> Option<PathBuf> {
    let trimmed = crate::utils::utf16::js_trim(raw);
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" {
        return Some(resolve_home_from_env(env).unwrap_or_else(|| resolve_path(trimmed, base)));
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
        && let Some(home) = resolve_home_from_env(env)
    {
        return Some(normalize_lexical(&home.join(rest)));
    }
    Some(resolve_path(trimmed, base))
}

#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn resolve_session_workspace_dir(
    payload: &Value,
    script_plugin_root: &Path,
    env: Option<&HashMap<String, String>>,
) -> Option<PathBuf> {
    let mut valid_explicit: Vec<PathBuf> = Vec::new();
    for key in [
        "workspacePaths",
        "workspace_paths",
        "workspaceRoots",
        "workspace_roots",
    ] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    let t = s.trim();
                    if t.is_empty() {
                        continue;
                    }
                    let exp = expand_leading_tilde(t, env);
                    if !is_full_absolute_path(&exp) {
                        continue;
                    }
                    let resolved = resolve_path(&exp, None);
                    if resolved.is_dir() {
                        valid_explicit.push(resolved);
                    }
                }
            }
        }
    }

    let non_home_explicit: Vec<PathBuf> = valid_explicit
        .iter()
        .filter(|r| !is_home_or_system_root(r, env))
        .cloned()
        .collect();
    let (primary_ws, primary_is_home) = if let Some(first) = non_home_explicit.first() {
        (Some(first.clone()), false)
    } else if let Some(first) = valid_explicit.first() {
        (Some(first.clone()), true)
    } else {
        (None, false)
    };

    let valid_cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| expand_leading_tilde(s, env))
        .filter(|exp| is_full_absolute_path(exp))
        .map(|exp| resolve_path(&exp, None))
        .filter(|r| {
            r.is_dir() && detect_plugin_install_dir(r, script_plugin_root, env, true).is_none()
        });

    if let (Some(primary), Some(cwd)) = (&primary_ws, &valid_cwd) {
        if is_home_or_system_root(cwd, env) {
            return Some(primary.clone());
        }
        if primary_is_home {
            return Some(cwd.clone());
        }
        let canon_cwd = canonicalize_dir_sync(cwd);
        for root in &non_home_explicit {
            if is_same_or_subdir(&canon_cwd, &canonicalize_dir_sync(root)) {
                return Some(cwd.clone());
            }
        }
        return Some(primary.clone());
    }
    primary_ws.or(valid_cwd)
}
