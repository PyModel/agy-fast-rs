//! The plugin files that Antigravity itself must read.
//!
//! `agy plugin validate` accepts an empty `mcp_config.json`, and a live probe of the bundled
//! binary says nothing about the configuration that starts it. Each problem here is one that
//! leaves the host without the server, the hooks or the whole plugin.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::super::{
    PLUGIN_NAME, canonicalize_entry_compare_path, config, lstat_safe, quote_shell_arg,
};
use super::DoctorOptions;

type JsonMap = Map<String, Value>;

/// The option that selects the checked install again, with a leading space.
///
/// An explicit `--target` stays, also for the global directory: without it, `install` registers
/// the plugin with Antigravity and syncs isolated profiles, which the user did not ask for.
pub(crate) fn scope_flag(target_dir: &Path, opts: &DoctorOptions) -> String {
    if let Some(project) = &opts.project_dir {
        format!(" --project {}", quoted_path(project))
    } else if opts.is_custom_target || !is_global_plugin_dir(target_dir) {
        format!(" --target {}", quoted_path(target_dir))
    } else {
        String::new()
    }
}

/// The install command that restores the plugin that `scope` selects.
pub(crate) fn repair_command(scope: &str) -> String {
    format!("agy-fast install{scope} --force")
}

fn is_global_plugin_dir(dir: &Path) -> bool {
    canonicalize_entry_compare_path(dir)
        == canonicalize_entry_compare_path(&config::get_global_plugin_dir())
}

/// `path` with `/` separators, quoted for a command that a person copies.
pub(crate) fn quoted_path(path: &Path) -> String {
    let text = path
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/");
    quote_shell_arg(&text, cfg!(windows))
}

/// Reads one JSON file of the plugin, or says why the host cannot use it.
fn load(plugin_dir: &Path, name: &str, repair: &str) -> Result<JsonMap, String> {
    let path = plugin_dir.join(name);
    if lstat_safe(&path).is_none() {
        return Err(format!("{name} is missing; run '{repair}' to restore it."));
    }
    config::read_json_safe(&path).ok_or_else(|| {
        format!("{name} is damaged (not a readable JSON object); run '{repair}' to restore it.")
    })
}

pub(super) struct HostFiles {
    pub(super) manifest: Result<JsonMap, String>,
    pub(super) mcp: Result<JsonMap, String>,
    pub(super) hooks: Result<JsonMap, String>,
}

impl HostFiles {
    pub(super) fn read(plugin_dir: &Path, repair: &str) -> Self {
        let manifest = load(plugin_dir, "plugin.json", repair).and_then(|m| {
            match m.get("name").and_then(Value::as_str) {
                Some(PLUGIN_NAME) => Ok(m),
                None => Err(format!(
                    "plugin.json has no plugin name; run '{repair}' to restore it."
                )),
                // `install` never replaces a directory that names another plugin.
                Some(other) => Err(format!(
                    "plugin.json names the plugin '{other}', not {PLUGIN_NAME}; move {} away, then run '{repair}' to install {PLUGIN_NAME}.",
                    quoted_path(plugin_dir)
                )),
            }
        });
        let mcp = load(plugin_dir, "mcp_config.json", repair).and_then(|m| {
            if mcp_command(&m).is_some() {
                Ok(m)
            } else {
                Err(format!(
                    "mcp_config.json has no command for the '{PLUGIN_NAME}' server, so no session gets its tools; run '{repair}' to restore it."
                ))
            }
        });
        let hooks = load(plugin_dir, "hooks.json", repair).and_then(|m| {
            if session_start_command(&m).is_some() {
                Ok(m)
            } else {
                Err(format!(
                    "hooks.json has no {PLUGIN_NAME} SessionStart hook; run '{repair}' to restore it."
                ))
            }
        });
        Self {
            manifest,
            mcp,
            hooks,
        }
    }
}

/// The command that the host starts for the MCP server.
pub(super) fn mcp_command(config: &JsonMap) -> Option<&str> {
    config
        .get("mcpServers")?
        .pointer("/fast/command")?
        .as_str()
        .map(str::trim)
        .filter(|command| !command.is_empty())
}

/// Whether the host skips the server. Antigravity then starts no session with its tools.
pub(super) fn is_server_disabled(config: &JsonMap) -> bool {
    config
        .get("mcpServers")
        .and_then(|servers| servers.pointer("/fast/disabled"))
        .and_then(Value::as_bool)
        .unwrap_or_default()
}

/// The tools that the host hides from every agent.
pub(super) fn disabled_tools(config: &JsonMap) -> Vec<&str> {
    config
        .get("mcpServers")
        .and_then(|servers| servers.pointer("/fast/disabledTools"))
        .and_then(Value::as_array)
        .map_or_default(|tools| tools.iter().filter_map(Value::as_str).collect())
}

pub(super) fn session_start_command(hooks: &JsonMap) -> Option<&str> {
    hooks
        .get("agy-fast-snapshot")?
        .pointer("/SessionStart/0/command")?
        .as_str()
}

/// How long the host lets the installed `SessionStart` hook run.
pub(super) fn session_start_limit_ms(hooks: Option<&JsonMap>) -> u64 {
    const DEFAULT_SECS: u64 = 5;
    hooks
        .and_then(|h| {
            h.get("agy-fast-snapshot")?
                .pointer("/SessionStart/0/timeout")
        })
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_SECS)
        .saturating_mul(1_000)
}

/// A warning when saved settings exist but cannot be read, because defaults then apply silently.
pub(super) fn settings_warning(settings: &Path) -> Option<String> {
    (lstat_safe(settings).is_some() && config::read_json_safe(settings).is_none()).then(|| {
        format!(
            "Saved settings in {} cannot be read, so defaults apply; correct or delete that file.",
            settings.display()
        )
    })
}

/// Diagnostics from Antigravity's global `mcp_config.json` (`<g_root>/config/mcp_config.json`).
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct GlobalMcpDiagnostics {
    pub(super) problems: Vec<String>,
    pub(super) warnings: Vec<String>,
}

/// Path to Antigravity's global `mcp_config.json` under the resolved Gemini root.
pub(super) fn global_mcp_config_path(g_root: &Path) -> PathBuf {
    g_root.join("config").join("mcp_config.json")
}

/// Read-only inspection of Antigravity's global `mcp_config.json`.
///
/// Never follows a symlink at `mcp_config.json` itself and never modifies the file. Parent
/// directories (such as a dotfiles-symlinked `config/`) are still traversed. Missing, symlinked,
/// unreadable, or non-JSON files produce no diagnostics.
pub(super) fn inspect_global_mcp_config(
    g_root: &Path,
    require_enabled: bool,
) -> GlobalMcpDiagnostics {
    let path = global_mcp_config_path(g_root);
    let Some(cfg) = config::read_json_safe(&path) else {
        return GlobalMcpDiagnostics::default();
    };
    inspect_global_mcp_config_map(&cfg, &path, require_enabled)
}

pub(super) fn inspect_global_mcp_config_map(
    cfg: &JsonMap,
    path: &Path,
    require_enabled: bool,
) -> GlobalMcpDiagnostics {
    let mut out = GlobalMcpDiagnostics::default();
    let server_key = format!("{PLUGIN_NAME}_fast");
    let Some(server) = cfg
        .get("mcpServers")
        .and_then(|servers| servers.get(&server_key))
        .and_then(Value::as_object)
    else {
        return out;
    };
    let path_display = path.display();
    if server.get("disabled").and_then(Value::as_bool) == Some(true) {
        let message = format!(
            "{path_display} has the '{server_key}' server disabled (\"disabled\": true), so no session gets its tools; remove \"disabled\": true from mcpServers.{server_key} in {path_display} and start a new session."
        );
        if require_enabled {
            out.problems.push(message);
        } else {
            out.warnings.push(message);
        }
    }
    let disabled_tools: Vec<&str> = server
        .get("disabledTools")
        .and_then(Value::as_array)
        .map_or_default(|tools| {
            tools
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|tool| !tool.is_empty())
                .collect()
        });
    if !disabled_tools.is_empty() {
        out.warnings.push(format!(
            "{path_display} disables {} for '{server_key}', so agents cannot use them; remove those entries from mcpServers.{server_key}.disabledTools in {path_display} and start a new session.",
            disabled_tools.join(", ")
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::{
        GlobalMcpDiagnostics, global_mcp_config_path, inspect_global_mcp_config,
        inspect_global_mcp_config_map,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn missing_or_invalid_global_mcp_config_produces_no_diagnostics() -> TestResult {
        let tmp = tempfile::tempdir()?;
        assert_eq!(
            inspect_global_mcp_config(tmp.path(), true),
            GlobalMcpDiagnostics::default()
        );

        let path = global_mcp_config_path(tmp.path());
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        for content in ["", "{not valid json", "[]", "null"] {
            fs::write(&path, content)?;
            assert_eq!(
                inspect_global_mcp_config(tmp.path(), true),
                GlobalMcpDiagnostics::default(),
                "content={content:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn disabled_server_reports_problem_or_warning_based_on_require_enabled() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let path = global_mcp_config_path(tmp.path());
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = format!(
            "\u{feff}{}",
            json!({
                "mcpServers": {
                    "agy-fast_fast": { "disabled": true },
                    "other_server": { "disabled": true }
                }
            })
        );
        fs::write(&path, &body)?;

        let required = inspect_global_mcp_config(tmp.path(), true);
        assert_eq!(required.problems.len(), 1, "{required:?}");
        assert!(required.warnings.is_empty(), "{required:?}");
        let msg = &required.problems[0];
        let path_str = path.to_string_lossy();
        assert!(msg.contains(path_str.as_ref()), "{msg}");
        assert!(msg.contains("agy-fast_fast"), "{msg}");
        assert!(msg.contains("\"disabled\": true"), "{msg}");
        assert!(msg.contains("mcpServers.agy-fast_fast"), "{msg}");

        let optional = inspect_global_mcp_config(tmp.path(), false);
        assert!(optional.problems.is_empty(), "{optional:?}");
        assert_eq!(optional.warnings, required.problems);
        assert_eq!(fs::read_to_string(&path)?, body);
        Ok(())
    }

    #[test]
    fn disabled_tools_and_enabled_server_cases() -> TestResult {
        let path = std::path::Path::new("/tmp/gemini/config/mcp_config.json");
        let enabled = json!({
            "mcpServers": {
                "agy-fast_fast": { "disabled": false, "disabledTools": [] },
                "fast": { "disabled": true }
            }
        });
        let enabled_map = enabled.as_object().ok_or("expected object")?;
        assert_eq!(
            inspect_global_mcp_config_map(enabled_map, path, true),
            GlobalMcpDiagnostics::default()
        );

        let hidden = json!({
            "mcpServers": {
                "agy-fast_fast": {
                    "disabledTools": ["apply_edits", "", "  ", 42, "batch_search"]
                }
            }
        });
        let hidden_map = hidden.as_object().ok_or("expected object")?;
        let diag = inspect_global_mcp_config_map(hidden_map, path, true);
        assert!(diag.problems.is_empty(), "{diag:?}");
        assert_eq!(diag.warnings.len(), 1, "{diag:?}");
        assert!(diag.warnings[0].contains("apply_edits, batch_search"));
        assert!(diag.warnings[0].contains("mcp_config.json"));
        assert!(diag.warnings[0].contains("agy-fast_fast"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_global_mcp_config_is_not_followed() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let outside = tmp.path().join("outside.json");
        fs::write(
            &outside,
            r#"{"mcpServers":{"agy-fast_fast":{"disabled":true}}}"#,
        )?;
        let path = global_mcp_config_path(tmp.path());
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        std::os::unix::fs::symlink(&outside, &path)?;
        assert_eq!(
            inspect_global_mcp_config(tmp.path(), true),
            GlobalMcpDiagnostics::default()
        );
        Ok(())
    }
}
