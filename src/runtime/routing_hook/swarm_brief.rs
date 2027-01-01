//! Tells each new swarm worker how to use agy-fast.
//!
//! Antigravity gives a worker no MCP tools, no plugin rules, no plugin hooks and no startup snapshot.
//! It does give the worker the assignment that the lead wrote. On `PreToolUse` of `swarm`, the hook
//! adds the `--cli` commands to that assignment. Antigravity then shows the change to the lead.

use std::time::Instant;

use serde_json::{Value, json};

use super::{EMPTY, emit_reminder_telemetry};
use crate::runtime::mcp_server_core::default_plugin_root;
use crate::utils::plan_mode::PlanAccess;
use crate::utils::swarm_rules::{is_swarm_rules_enabled, resolve_swarm_cli_command};

const TOOL: &str = "swarm";
/// An assignment with this text already has the commands, for example from `agy-fast swarm-brief`.
const CLI_SEARCH: &str = "--cli search";

/// Antigravity reserves these names, also with a number as in `narrator-2`, for members that only
/// follow the board. They read no code.
fn is_board_member(name: &str) -> bool {
    ["narrator", "monitor"].iter().any(|role| {
        name.strip_prefix(role).is_some_and(|rest| {
            rest.is_empty()
                || rest
                    .strip_prefix('-')
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
    })
}

/// The assignment in a call that adds a worker, when the commands are not in it yet.
fn brief_of(call: &Value) -> Option<&str> {
    if call.get("name").and_then(Value::as_str) != Some(TOOL) {
        return None;
    }
    let args = call.get("args")?;
    let text = |key: &str| args.get(key).and_then(Value::as_str);
    if text("action") != Some("add") || text("name").is_some_and(is_board_member) {
        return None;
    }
    text("brief").filter(|brief| !brief.trim().is_empty() && !brief.contains(CLI_SEARCH))
}

fn note(cli: &str) -> String {
    format!(
        "Search and read code with `{cli}`, not `rg`, `grep`, `find` or `cat`. Put several queries in one call: `{cli} search --path src --text foo --symbol Bar --bm25 \"q\" --git \"status --short\"`. Also: `outline a b`, `slice a:1-60 b::sym`, `check \"c1\" \"c2\"`."
    )
}

/// Returns the longer assignment, or `{}` to leave the call as it is.
pub(super) fn pre_tool_use(payload: &Value, started: Instant) -> String {
    let Some(brief) = payload.get("toolCall").and_then(brief_of) else {
        return EMPTY.into();
    };
    // In a headless plan-mode run, a refused command ends the run without an answer.
    if !is_swarm_rules_enabled(None) || PlanAccess::detect(payload) != PlanAccess::Normal {
        return EMPTY.into();
    }
    let note = note(&resolve_swarm_cli_command(&default_plugin_root(), None));
    let response = json!({ "overwrite": { "brief": format!("{}\n\n{note}", brief.trim_end()) } });
    // The lead wrote the rest of the assignment, so only the note is a cost of agy-fast.
    emit_reminder_telemetry("swarm_brief", payload, started, note.len());
    format!("{response}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_reserved_names_are_board_members() {
        for name in ["narrator", "monitor", "narrator-2", "monitor-10"] {
            assert!(is_board_member(name), "{name}");
        }
        for name in ["narrators", "monitor-", "monitor-api", "my-narrator", ""] {
            assert!(!is_board_member(name), "{name}");
        }
    }

    #[test]
    fn only_a_new_worker_with_an_assignment_gets_the_commands() {
        let brief =
            |args: Value| brief_of(&json!({ "name": "swarm", "args": args })).map(str::to_owned);
        let add = |name: &str, text: &str| json!({"action": "add", "name": name, "brief": text});
        assert_eq!(brief(add("api", "Fix it.")).as_deref(), Some("Fix it."));
        assert!(brief(json!({"action": "add", "brief": "Fix it."})).is_some());
        assert_eq!(brief(add("monitor", "Watch.")), None);
        assert_eq!(brief(add("api", " \n")), None);
        assert_eq!(
            brief(add("api", "Use `agy-fast-mcp --cli search --text x`.")),
            None
        );
        for args in [
            json!({"action": "status"}),
            json!({"action": "kill", "name": "api", "brief": "x"}),
            json!({"action": "add", "name": "api"}),
            json!({"action": "add", "name": "api", "brief": 7}),
            json!("add"),
            Value::Null,
        ] {
            assert_eq!(brief(args.clone()), None, "{args}");
        }
        let other = json!({ "name": "invoke_subagent", "args": add("api", "Fix it.") });
        assert_eq!(brief_of(&other), None);
    }

    /// The worker reads the assignment again on every turn.
    #[test]
    fn the_note_stays_short() {
        let note = note("agy-fast-mcp --cli");
        assert!(note.len() <= 320, "{} B", note.len());
    }
}
