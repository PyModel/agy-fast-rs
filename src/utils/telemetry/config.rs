//! Telemetry opt-in/opt-out configuration and process-exit flush helper.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use super::storage::resolve_telemetry_paths;
use super::writer::close_background;
use crate::utils::fs_utils::read_regular_file_nofollow_bounded;
use crate::utils::saved_settings::main_home_setting;

const TELEMETRY_CONFIG_MAX_BYTES: u64 = 64 * 1024;

/// Whether the user still allows recording. A server can run for days, so it must not go by the
/// answer from its start.
#[derive(Debug, Clone)]
pub(crate) enum Consent {
    /// The caller has already decided.
    Granted,
    /// Read the settings each time, with the environment of the server.
    Saved(Option<Arc<HashMap<String, String>>>),
}

impl Consent {
    /// Whether both ask the same server.
    pub(super) fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Granted, Self::Granted) | (Self::Saved(None), Self::Saved(None)) => true,
            (Self::Saved(Some(a)), Self::Saved(Some(b))) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    pub(crate) fn is_granted(&self) -> bool {
        match self {
            Self::Granted => true,
            Self::Saved(env) => is_telemetry_enabled(env.as_deref()),
        }
    }
}

/// Parse a telemetry boolean flag value from config or CLI/env strings.
#[must_use]
pub fn parse_telemetry_bool_value(val: &Value) -> Option<bool> {
    if let Some(b) = val.as_bool() {
        return Some(b);
    }
    val.as_str().and_then(parse_telemetry_flag_str)
}

/// Parse a telemetry flag string (`on|off|true|false|1|0|yes|no`).
#[must_use]
pub fn parse_telemetry_flag_str(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "0" | "off" | "false" | "no" => Some(false),
        "1" | "on" | "true" | "yes" => Some(true),
        _ => None,
    }
}

/// Determine whether local telemetry is enabled (default `true`; opt-out via
/// `AGY_FAST_TELEMETRY=0|off|false|no` or `"telemetry": false` in the `config.json` of this
/// home or of `~/.gemini`).
/// Under a test runner (`CARGO_MANIFEST_DIR`, `NEXTEST_RUN_ID`, `PYTEST_CURRENT_TEST`, or
/// `AGY_FAST_TEST_MODE=1` set without an explicit cache/telemetry override), defaults to `false`
/// so unit/integration tests and smoke scripts never pollute the user's real home cache.
#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "matches spill/host_compat Option<&HashMap<String, String>> env API"
)]
pub fn is_telemetry_enabled(env: Option<&HashMap<String, String>>) -> bool {
    let get = |key: &str| -> Option<String> {
        match env {
            Some(map) => map.get(key).cloned(),
            None => std::env::var(key).ok(),
        }
    };
    // As in `config`, a value that is not a flag does not override the saved setting.
    if let Some(enabled) = get("AGY_FAST_TELEMETRY").and_then(|raw| parse_telemetry_flag_str(&raw))
    {
        return enabled;
    }
    if crate::utils::env_flags::is_test_runner_env(env)
        && get("AGY_FAST_TELEMETRY_DIR").is_none()
        && get("AGY_FAST_CACHE_DIR").is_none()
    {
        return false;
    }
    // Store availability is separate from opt-out. Writers still require resolved paths.
    if let Some(paths) = resolve_telemetry_paths(env)
        && let Ok(bytes) = read_regular_file_nofollow_bounded(
            &paths.cache_dir.join("config.json"),
            TELEMETRY_CONFIG_MAX_BYTES,
            false,
        )
        && let Ok(text) = std::str::from_utf8(&bytes)
        && let Ok(val) =
            serde_json::from_str::<Value>(text.strip_prefix('\u{feff}').unwrap_or(text))
        && let Some(enabled) = val.get("telemetry").and_then(parse_telemetry_bool_value)
    {
        return enabled;
    }
    get("AGY_FAST_TELEMETRY_DIR").is_some_and(|v| !v.trim().is_empty())
        || main_home_setting(env, "telemetry", parse_telemetry_bool_value).unwrap_or(true)
}

/// Flush pending background telemetry events on process exit.
pub fn flush_on_shutdown() {
    close_background(Duration::from_millis(200));
}
