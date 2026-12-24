//! Fail-closed boolean environment variable parser shared across `agy-fast` modules.

/// Parses a boolean environment variable value fail-closed.
///
/// Accepts `1`, `true`, `yes`, `on` (true) and `0`, `false`, `no`, `off` (false),
/// trimmed and ASCII case-insensitive. Any other value returns an explicit error.
pub fn parse_env_bool(name: &str, raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!(
            "Invalid boolean value {raw:?} for {name}. Expected 1/true/yes/on or 0/false/no/off."
        )),
    }
}

/// Parses a saved preference: a JSON bool, or a string accepted by [`parse_env_bool`].
#[must_use]
pub fn parse_bool_value(val: &serde_json::Value) -> Option<bool> {
    match val {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::String(s) => parse_env_bool("", s).ok(),
        _ => None,
    }
}

/// Reads an optional boolean environment variable (`None` when unset or whitespace-empty).
pub fn read_optional_env_bool(name: &str) -> Result<Option<bool>, String> {
    match std::env::var(name) {
        Ok(raw) => {
            if raw.trim().is_empty() {
                Ok(None)
            } else {
                parse_env_bool(name, &raw).map(Some)
            }
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!(
            "Invalid non-UTF-8 value for boolean environment variable {name}."
        )),
    }
}

/// Returns `true` when `name` is present and trimmed ASCII-case-insensitively matches
/// `1`, `true`, `yes`, or `on`. Unset, empty, falsy, or invalid values return `false`.
pub fn env_var_is_truthy(name: &str) -> bool {
    matches!(read_optional_env_bool(name), Ok(Some(true)))
}

/// Returns `true` when the environment belongs to a known test harness (`cargo test`,
/// `cargo nextest`, `pytest`, or `AGY_FAST_TEST_MODE=1`).
#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "matches spill/telemetry Option<&HashMap<String, String>> env API"
)]
pub fn is_test_runner_env(env: Option<&std::collections::HashMap<String, String>>) -> bool {
    let env_has_non_empty = |key: &str| {
        env.is_some_and(|map| map.get(key).is_some_and(|v| !v.trim().is_empty()))
            || std::env::var_os(key).is_some_and(|v| !v.is_empty())
    };
    if env_has_non_empty("CARGO_MANIFEST_DIR")
        || env_has_non_empty("NEXTEST_RUN_ID")
        || env_has_non_empty("PYTEST_CURRENT_TEST")
    {
        return true;
    }
    if let Some(map) = env
        && let Some(raw) = map.get("AGY_FAST_TEST_MODE")
        && !raw.trim().is_empty()
    {
        return parse_env_bool("AGY_FAST_TEST_MODE", raw).unwrap_or(false);
    }
    env_var_is_truthy("AGY_FAST_TEST_MODE")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_env_bool_accepts_canonical_values_and_rejects_invalid() {
        for truthy in ["1", "true", " TRUE ", "yes", "YES", "on", " On "] {
            assert_eq!(parse_env_bool("TEST_VAR", truthy), Ok(true));
        }
        for falsy in ["0", "false", " FALSE ", "no", "NO", "off", " Off "] {
            assert_eq!(parse_env_bool("TEST_VAR", falsy), Ok(false));
        }
        for bad in ["", "   ", "banana", "2", "y", "truee"] {
            let err = parse_env_bool("TEST_VAR", bad);
            assert!(err.is_err(), "expected error for {bad:?}");
        }
        assert!(!env_var_is_truthy(
            "AGY_FAST_DEFINITELY_UNSET_ENV_FLAG_TEST"
        ));
    }
}
