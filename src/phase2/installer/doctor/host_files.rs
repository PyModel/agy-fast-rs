//! The plugin files that Antigravity itself must read.
//!
//! `agy plugin validate` accepts an empty `mcp_config.json`, and a live probe of the bundled
//! binary says nothing about the configuration that starts it. Each problem here is one that
//! leaves the host without the server, the hooks or the whole plugin.

use std::path::Path;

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
        .map(|tools| tools.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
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
