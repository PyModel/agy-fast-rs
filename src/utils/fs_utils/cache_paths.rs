//! Shared strict-ownership cache directory resolution (`AGY_FAST_CACHE_DIR`, `GEMINI_HOME`,
//! or `~/.gemini/cache/agy-fast`) used by spill cache, swarm rules, installer config, and telemetry.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::{home_dir, resolve_path};

/// Resolved `agy-fast` private cache root, optional leaf subdir, and strict-ownership chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedCacheDir {
    pub(crate) cache_dir: PathBuf,
    pub(crate) target_dir: PathBuf,
    pub(crate) strict_dirs: Vec<PathBuf>,
}

fn env_trimmed<S: std::hash::BuildHasher>(
    env: Option<&HashMap<String, String, S>>,
    key: &str,
) -> Option<String> {
    let raw = match env {
        Some(map) => map.get(key).cloned(),
        None => std::env::var(key).ok(),
    }?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn private_home_dir<S: std::hash::BuildHasher>(
    env: Option<&HashMap<String, String, S>>,
    fallback_process_home: bool,
) -> Option<PathBuf> {
    let raw = if cfg!(windows) {
        env_trimmed(env, "USERPROFILE")
            .or_else(|| {
                let d = env_trimmed(env, "HOMEDRIVE")?;
                let p = env_trimmed(env, "HOMEPATH")?;
                Some(format!("{d}{p}"))
            })
            .or_else(|| env_trimmed(env, "HOME"))
    } else {
        env_trimmed(env, "HOME").or_else(|| env_trimmed(env, "USERPROFILE"))
    };
    if let Some(val) = raw {
        if has_control_chars(&val) {
            return None;
        }
        return Some(resolve_path(&val, None));
    }
    if env.is_some() && !fallback_process_home {
        return None;
    }
    home_dir()
}

/// Resolve the `.gemini` base directory (`GEMINI_HOME` or `~/.gemini`), rejecting control chars.
pub(crate) fn resolve_gemini_base_dir<S: std::hash::BuildHasher>(
    env: Option<&HashMap<String, String, S>>,
) -> Option<PathBuf> {
    if let Some(raw) = env_trimmed(env, "GEMINI_HOME") {
        if has_control_chars(&raw) {
            return None;
        }
        return Some(resolve_path(&raw, None));
    }
    Some(private_home_dir(env, false)?.join(".gemini"))
}

/// Resolve the private `agy-fast` cache directory (and optional `subdir` such as `"spills"`
/// or `"telemetry"`) together with every directory that must be user-owned and non-symlink.
pub(crate) fn resolve_agy_fast_cache_dir<S: std::hash::BuildHasher>(
    env: Option<&HashMap<String, String, S>>,
    subdir: Option<&str>,
    fallback_process_home: bool,
) -> Option<ResolvedCacheDir> {
    if let Some(raw) = env_trimmed(env, "AGY_FAST_CACHE_DIR") {
        if has_control_chars(&raw) {
            return None;
        }
        let cache_dir = resolve_path(&raw, None);
        let (target_dir, strict_dirs) = match subdir {
            Some(sub) => {
                let target = cache_dir.join(sub);
                (target.clone(), vec![cache_dir.clone(), target])
            }
            None => (cache_dir.clone(), vec![cache_dir.clone()]),
        };
        return Some(ResolvedCacheDir {
            cache_dir,
            target_dir,
            strict_dirs,
        });
    }

    if let Some(raw) = env_trimmed(env, "GEMINI_HOME") {
        if has_control_chars(&raw) {
            return None;
        }
        let base = resolve_path(&raw, None);
        let cache_parent = base.join("cache");
        let cache_dir = cache_parent.join("agy-fast");
        let mut strict_dirs = vec![base, cache_parent, cache_dir.clone()];
        let target_dir = match subdir {
            Some(sub) => {
                let target = cache_dir.join(sub);
                strict_dirs.push(target.clone());
                target
            }
            None => cache_dir.clone(),
        };
        return Some(ResolvedCacheDir {
            cache_dir,
            target_dir,
            strict_dirs,
        });
    }

    private_home_dir(env, fallback_process_home).map(|home| home_cache_dir(&home, subdir))
}

/// `~/.gemini/cache/agy-fast`, where `agy-fast config` saves preferences, when `GEMINI_HOME`
/// points this process at another home. `AGY_FAST_CACHE_DIR` stays authoritative.
pub(crate) fn main_home_cache_dir<S: std::hash::BuildHasher>(
    env: Option<&HashMap<String, String, S>>,
) -> Option<ResolvedCacheDir> {
    if env_trimmed(env, "AGY_FAST_CACHE_DIR").is_some() {
        return None;
    }
    env_trimmed(env, "GEMINI_HOME")?;
    Some(home_cache_dir(&private_home_dir(env, false)?, None))
}

fn home_cache_dir(home: &Path, subdir: Option<&str>) -> ResolvedCacheDir {
    let cache_parent = home.join(".gemini").join("cache");
    let cache_dir = cache_parent.join("agy-fast");
    let mut strict_dirs = vec![cache_parent, cache_dir.clone()];
    let target_dir = match subdir {
        Some(sub) => {
            let target = cache_dir.join(sub);
            strict_dirs.push(target.clone());
            target
        }
        None => cache_dir.clone(),
    };
    ResolvedCacheDir {
        cache_dir,
        target_dir,
        strict_dirs,
    }
}
