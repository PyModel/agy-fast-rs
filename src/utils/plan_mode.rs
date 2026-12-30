//! Approval of agy-fast MCP calls in `agy` plan mode.
//!
//! A headless run (`agy -p`) approves MCP calls, but not in plan mode (`--mode plan` or a `/plan`
//! prompt). There, `agy` refuses a call that no `allow` rule covers, and the run ends at once with
//! the status `SUCCESS` and an empty answer. No hook runs for a refused call, so telemetry cannot
//! show it.
//!
//! Measured on `agy` 1.6.2 and 1.6.3. They read the rules of the CLI settings and the rules that all
//! Antigravity apps share. They accept `mcp(<server>/<tool>)`, `mcp(<server>/*)` and `mcp(*)`, but
//! not a server name alone or a partial wildcard.

use std::io::ErrorKind;
use std::path::Path;

use serde_json::Value;

use crate::utils::cli_skills::cli_app_dir;
use crate::utils::fs_utils::read_regular_file_bounded;

pub(crate) const CLI_SETTINGS_FILE: &str = "settings.json";
/// Rules that the CLI shares with the other apps, relative to the Gemini root.
const SHARED_CONFIG_FILE: [&str; 2] = ["config", "config.json"];
/// Server name that Antigravity gives to the plugin: `<plugin>_<server in mcp_config.json>`.
const SERVER: &str = "agy-fast_fast";
/// Tools that change nothing, so a plan-mode session may use them. The other tools stay out of the
/// advice: a rule for them would let a read-only session edit files and run commands.
const READ_ONLY_TOOLS: [&str; 3] = ["batch_search", "read_slices", "quick_outline"];
const ACTING_TOOLS: [&str; 2] = ["apply_edits", "run_checks"];
const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;

/// Told to a plan-mode session whose settings do not approve the read-only tools.
const UNAPPROVED_NOTICE: &str = "[agy-fast] Plan mode: the settings do not approve agy-fast calls, and in a headless run a refused call ends the session without an answer. Use the built-in file tools instead, unless a person can approve the call.";
/// Told to a plan-mode session whose settings approve only the read-only tools.
const READ_ONLY_NOTICE: &str = "[agy-fast] Plan mode: call only batch_search, read_slices and quick_outline. In a headless run, a refused apply_edits or run_checks call ends the session without an answer. In other runs, a person can approve it.";

/// Whether the session or turn runs in plan mode. `--mode plan` also puts `/plan` before the prompt.
pub(crate) fn is_plan_prompt(payload: &Value) -> bool {
    payload
        .get("lastUserInput")
        .or_else(|| payload.get("last_user_input"))
        .and_then(Value::as_str)
        .and_then(|text| text.trim_start().strip_prefix("/plan"))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// The permission settings of one CLI profile.
struct Permissions {
    settings: Value,
    shared: Value,
}

impl Permissions {
    /// `None` when a file cannot be understood, so nothing is known about the rules.
    fn load(app_dir: &Path) -> Option<Self> {
        let shared = app_dir
            .parent()?
            .join(SHARED_CONFIG_FILE[0])
            .join(SHARED_CONFIG_FILE[1]);
        Some(Self {
            settings: read_settings(&app_dir.join(CLI_SETTINGS_FILE))?,
            shared: read_settings(&shared)?,
        })
    }

    fn has_rule(&self, list: &str, tool: &str) -> bool {
        [
            self.settings.pointer(&format!("/permissions/{list}")),
            self.shared
                .pointer(&format!("/userSettings/globalPermissionGrants/{list}")),
        ]
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|rule| rule.trim().strip_prefix("mcp(")?.strip_suffix(')'))
        .any(|target| {
            target == "*"
                || target
                    .strip_prefix(SERVER)
                    .and_then(|rest| rest.strip_prefix('/'))
                    .is_some_and(|name| name == "*" || name == tool)
        })
    }

    /// The tools that plan mode does not approve. `ask` and `deny` rules win over `allow` rules.
    fn refused(&self, tools: &[&'static str]) -> Vec<&'static str> {
        let always =
            self.settings.get("toolPermission").and_then(Value::as_str) == Some("always-proceed");
        tools
            .iter()
            .copied()
            .filter(|tool| {
                self.has_rule("ask", tool)
                    || self.has_rule("deny", tool)
                    || !(always || self.has_rule("allow", tool))
            })
            .collect()
    }
}

/// The JSON object in `path`, `null` for a missing file, or `None` when it cannot be understood.
fn read_settings(path: &Path) -> Option<Value> {
    match read_regular_file_bounded(path, MAX_SETTINGS_BYTES) {
        Ok((bytes, ..)) => serde_json::from_slice::<Value>(&bytes)
            .ok()
            .filter(Value::is_object),
        Err(err) if err.kind() == ErrorKind::NotFound => Some(Value::Null),
        Err(_) => None,
    }
}

/// The `allow` rules that the read-only tools need in plan mode and the profile does not have.
pub(crate) fn missing_plan_rules(app_dir: &Path) -> Option<Vec<String>> {
    let refused = Permissions::load(app_dir)?.refused(&READ_ONLY_TOOLS);
    Some(
        refused
            .into_iter()
            .map(|tool| format!("mcp({SERVER}/{tool})"))
            .collect(),
    )
}

/// An unreadable plan profile is not evidence of approval or denial.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanAccess {
    Normal,
    Unknown,
    Unapproved,
    ReadOnly,
    Approved,
}

impl PlanAccess {
    pub(crate) fn detect(payload: &Value) -> Self {
        if !is_plan_prompt(payload) {
            return Self::Normal;
        }
        let permissions = payload
            .get("transcriptPath")
            .or_else(|| payload.get("transcript_path"))
            .and_then(Value::as_str)
            .and_then(|path| cli_app_dir(Path::new(path)))
            .and_then(Permissions::load);
        match permissions {
            None => Self::Unknown,
            Some(p) if !p.refused(&READ_ONLY_TOOLS).is_empty() => Self::Unapproved,
            Some(p) if !p.refused(&ACTING_TOOLS).is_empty() => Self::ReadOnly,
            Some(_) => Self::Approved,
        }
    }

    pub(crate) fn suggest_reads(self) -> bool {
        matches!(self, Self::Normal | Self::ReadOnly | Self::Approved)
    }

    pub(crate) fn notice(self) -> Option<&'static str> {
        match self {
            Self::Unapproved => Some(UNAPPROVED_NOTICE),
            Self::ReadOnly => Some(READ_ONLY_NOTICE),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn refused(settings: Value, shared: Value) -> Vec<&'static str> {
        Permissions { settings, shared }.refused(&READ_ONLY_TOOLS)
    }

    fn allow(rules: &Value) -> Vec<&'static str> {
        refused(json!({ "permissions": { "allow": rules } }), Value::Null)
    }

    #[test]
    fn only_a_plan_command_marks_a_plan_prompt() {
        let plan = |text: &str| is_plan_prompt(&json!({ "lastUserInput": text }));
        assert!(plan("/plan"));
        assert!(plan("/plan Review the change"));
        assert!(plan("\n/plan\nReview the change"));
        assert!(!plan("/planner Review the change"));
        assert!(!plan("Explain /plan"));
        assert!(!is_plan_prompt(&json!({})));
    }

    #[test]
    fn rules_of_other_tools_and_servers_do_not_count() {
        assert_eq!(refused(Value::Null, Value::Null), READ_ONLY_TOOLS);
        assert_eq!(
            allow(&json!([
                "read_file(*)",
                "command(*)",
                "mcp(other/batch_search)",
                "mcp(agy-fast_fast_two/*)",
                "mcp(agy-fast_fast)",
                "mcp(agy-fast_fast/batch_*)",
                7
            ])),
            READ_ONLY_TOOLS
        );
        assert_eq!(
            allow(&json!(["mcp(agy-fast_fast/batch_search)"])),
            ["read_slices", "quick_outline"]
        );
        for rule in ["mcp(agy-fast_fast/*)", "mcp(*)"] {
            assert_eq!(allow(&json!([rule])).len(), 0, "{rule}");
        }
    }

    #[test]
    fn shared_rules_count_too() {
        let shared = |list: &str, rule: &str| json!({ "userSettings": { "globalPermissionGrants": { list: [rule] } } });
        assert_eq!(
            refused(Value::Null, shared("allow", "mcp(agy-fast_fast/*)")).len(),
            0
        );
        assert_eq!(
            refused(
                json!({ "permissions": { "allow": ["mcp(*)"] } }),
                shared("deny", "mcp(agy-fast_fast/read_slices)")
            ),
            ["read_slices"]
        );
    }

    #[test]
    fn ask_and_deny_rules_win() {
        for list in ["ask", "deny"] {
            let settings = json!({
                "toolPermission": "always-proceed",
                "permissions": { "allow": ["mcp(*)"], list: ["mcp(agy-fast_fast/read_slices)"] }
            });
            assert_eq!(refused(settings, Value::Null), ["read_slices"], "{list}");
        }
    }

    #[test]
    fn only_always_proceed_replaces_the_rules() {
        let count = |mode: &str| refused(json!({ "toolPermission": mode }), Value::Null).len();
        assert_eq!(count("always-proceed"), 0);
        assert_eq!(count("request-review"), READ_ONLY_TOOLS.len());
        assert_eq!(count("strict"), READ_ONLY_TOOLS.len());
    }
}
