//! Consistency contract tests for repository `hooks.json`.
//!
//! Ensures `SessionStart`, `PostToolUse`, and `PreInvocation` share the exact same
//! POSIX binary-lookup preamble so their lookup order and fallback cannot silently drift.

#![forbid(unsafe_code)]

use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const HOOKS_JSON: &str = include_str!("../hooks.json");

fn hook_command<'a>(root: &'a Value, pointer: &str) -> Result<&'a str, Box<dyn std::error::Error>> {
    let entry = root
        .pointer(pointer)
        .ok_or_else(|| format!("missing hook entry at {pointer}"))?;
    assert_eq!(
        entry.get("type").and_then(Value::as_str),
        Some("command"),
        "expected command hook at {pointer}"
    );
    let timeout = entry
        .get("timeout")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("missing positive timeout at {pointer}"))?;
    assert!(timeout > 0, "timeout must be positive at {pointer}");
    entry
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing command string at {pointer}").into())
}

fn normalize_lookup_template(cmd: &str, subcommand: &str) -> String {
    let needle = format!(" {subcommand};");
    let count = cmd.matches(&needle).count();
    assert_eq!(
        count, 3,
        "expected {subcommand:?} in all 3 lookup branches (bundle, known paths, PATH), found {count}: {cmd}"
    );
    cmd.replace(&needle, " <SUBCOMMAND>;")
}

#[test]
fn hooks_json_entries_share_identical_posix_binary_lookup_preamble() -> TestResult {
    let root: Value = serde_json::from_str(HOOKS_JSON)?;

    let session_start = hook_command(&root, "/agy-fast-snapshot/SessionStart/0")?;
    let post_tool_use = hook_command(&root, "/agy-fast-routing/PostToolUse/0/hooks/0")?;
    let pre_invocation = hook_command(&root, "/agy-fast-routing/PreInvocation/0")?;
    let pre_tool_use = hook_command(&root, "/agy-fast-routing/PreToolUse/0/hooks/0")?;

    assert_eq!(
        pre_tool_use, pre_invocation,
        "PreToolUse and PreInvocation routing hooks must stay identical"
    );
    assert_eq!(
        post_tool_use, pre_invocation,
        "PostToolUse and PreInvocation routing hooks must stay identical"
    );

    let ss_template = normalize_lookup_template(session_start, "session-start");
    let post_template = normalize_lookup_template(post_tool_use, "routing-hook");
    let pre_template = normalize_lookup_template(pre_invocation, "routing-hook");

    assert_eq!(
        ss_template, post_template,
        "SessionStart and PostToolUse binary-lookup preambles drifted"
    );
    assert_eq!(
        post_template, pre_template,
        "PostToolUse and PreInvocation binary-lookup preambles drifted"
    );
    assert!(
        ss_template.ends_with("printf '{}\\n'"),
        "all hook commands must degrade cleanly to empty JSON when the binary is absent"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn hooks_json_commands_pass_posix_sh_syntax_check() -> TestResult {
    let root: Value = serde_json::from_str(HOOKS_JSON)?;
    for (name, pointer) in [
        ("SessionStart", "/agy-fast-snapshot/SessionStart/0"),
        ("PostToolUse", "/agy-fast-routing/PostToolUse/0/hooks/0"),
        ("PreInvocation", "/agy-fast-routing/PreInvocation/0"),
        ("PreToolUse", "/agy-fast-routing/PreToolUse/0/hooks/0"),
    ] {
        let cmd = hook_command(&root, pointer)?;
        let out = std::process::Command::new("sh")
            .args(["-n", "-c", cmd])
            .output()?;
        assert!(
            out.status.success(),
            "sh -n failed for {name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}
