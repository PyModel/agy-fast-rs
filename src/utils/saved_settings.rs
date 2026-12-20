//! Preferences saved by `agy-fast config`.
//!
//! The command always writes `~/.gemini/cache/agy-fast/config.json`. A server that runs under
//! another `GEMINI_HOME`, such as a T3 Code ACP profile, reads its own home first and then
//! that file, key by key, so a saved opt-out holds on every surface.

use std::collections::HashMap;

use serde_json::Value;

use super::fs_utils::{
    ResolvedCacheDir, main_home_cache_dir, read_regular_file_nofollow_bounded,
    resolve_agy_fast_cache_dir, verify_real_dir_owned,
};

const SAVED_SETTINGS_MAX_BYTES: u64 = 64 * 1024;

/// The value saved for `key` in this process's home, else in the main home.
pub(crate) fn saved_setting<T>(
    env: Option<&HashMap<String, String>>,
    key: &str,
    parse: fn(&Value) -> Option<T>,
) -> Option<T> {
    resolve_agy_fast_cache_dir(env, None, false)
        .and_then(|own| read_setting(&own, key, parse))
        .or_else(|| main_home_setting(env, key, parse))
}

/// The value saved for `key` in `~/.gemini`, when `GEMINI_HOME` selects another home.
pub(crate) fn main_home_setting<T>(
    env: Option<&HashMap<String, String>>,
    key: &str,
    parse: fn(&Value) -> Option<T>,
) -> Option<T> {
    read_setting(&main_home_cache_dir(env)?, key, parse)
}

fn read_setting<T>(dir: &ResolvedCacheDir, key: &str, parse: fn(&Value) -> Option<T>) -> Option<T> {
    if !dir.strict_dirs.iter().all(|d| verify_real_dir_owned(d)) {
        return None;
    }
    let real_cache = std::fs::canonicalize(&dir.cache_dir).ok()?;
    if !verify_real_dir_owned(&real_cache) {
        return None;
    }
    let bytes = read_regular_file_nofollow_bounded(
        &real_cache.join("config.json"),
        SAVED_SETTINGS_MAX_BYTES,
        true,
    )
    .ok()?;
    let raw = std::str::from_utf8(&bytes).ok()?;
    let parsed: Value = serde_json::from_str(raw.strip_prefix('\u{feff}').unwrap_or(raw)).ok()?;
    parse(parsed.get(key)?)
}
