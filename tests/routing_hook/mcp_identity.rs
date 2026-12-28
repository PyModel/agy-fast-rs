use agy_fast::utils::telemetry::{HOOK_ATTRIBUTION_SEGMENT_NAME, hash_workspace};
use serde_json::{Value, json};
use std::fs;

use super::{CONV, TestResult, agy, hook_with, post, real_home, shell, state_dir};

#[test]
fn conflicting_outer_maps_do_not_reset_searches_or_emit_observations() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let observations = state_dir(&home)
        .with_file_name("telemetry")
        .join(HOOK_ATTRIBUTION_SEGMENT_NAME);
    shell(&home, "rg -n alpha")?;
    let fast = json!({"server":"fast","name":"read_slices"});
    let foreign = json!({"server":"foreign","name":"read_slices"});
    for call in [
        json!({"name":"call_mcp_tool","args":fast,"arguments":foreign}),
        json!({"name":"mcp_agy-fast_fast_read_slices","args":fast.to_string(),"arguments":json!(foreign.to_string()).to_string()}),
    ] {
        let payload = json!({
            "hookEventName":"PostToolUse", "conversationId":CONV, "cwd":home, "toolCall":call,
        });
        hook_with(agy(&home), payload.to_string().as_bytes())?;
    }
    assert_eq!(fs::read(state_dir(&home).join(CONV))?, b"s");
    assert!(!observations.exists());
    Ok(())
}

#[test]
fn only_identified_plugin_calls_reset_searches_and_emit_observations() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let observations = state_dir(&home)
        .with_file_name("telemetry")
        .join(HOOK_ATTRIBUTION_SEGMENT_NAME);
    shell(&home, "rg -n alpha")?;
    for args in [
        json!({"ServerName":"unrelated-agy-fast-demo","ToolName":"batch_search"}),
        json!({"ServerName":"other","ToolName":"mcp_agy-fast_fast_batch_search"}),
        json!({"ServerName":"fast","ToolName":"unknown"}),
        json!({"ServerName":"fast","server":"other","ToolName":"read_slices"}),
        json!({"ServerName":"fast","ToolName":"read_slices","tool_name":"apply_edits"}),
        json!({"ToolName":"batch_search"}),
    ] {
        post(&home, CONV, "call_mcp_tool", &args)?;
    }
    post(&home, CONV, "mcp_agy-fast_fast_unknown", &json!({}))?;
    let foreign = Value::String(json!({"server":"foreign"}).to_string());
    post(&home, CONV, "mcp_agy-fast_fast_read_slices", &foreign)?;
    let eager = json!({
        "hookEventName":"PostToolUse", "conversationId":CONV, "cwd":home,
        "toolCall":{"name":"mcp_agy-fast_fast_read_slices", "arguments":foreign.to_string()},
    });
    hook_with(agy(&home), eager.to_string().as_bytes())?;
    assert!(!observations.exists());
    assert_eq!(fs::read(state_dir(&home).join(CONV))?, b"s");

    let cwd = home.join("workspace");
    fs::create_dir(&cwd)?;
    let args = json!({"mcp_server":"fast", "tool_name":"read_slices", "arguments":{"cwd":cwd}});
    post(&home, CONV, "mcp_tool", &args)?;
    post(&home, CONV, "mcp_tool", &json!(args.to_string()))?;
    for alias in [Value::Null, args.clone()] {
        let payload = json!({
            "hookEventName":"PostToolUse", "conversationId":CONV, "cwd":home,
            "toolCall":{"name":"call_mcp_tool", "args":alias, "arguments":args.to_string()},
        });
        hook_with(agy(&home), payload.to_string().as_bytes())?;
    }
    assert_eq!(fs::read(state_dir(&home).join(CONV))?, b"smmmm");
    let records = fs::read_to_string(observations)?;
    assert_eq!(records.lines().count(), 4);
    for line in records.lines() {
        let observed: Value = serde_json::from_str(line)?;
        assert_eq!(observed["observed_tool"], "read_slices");
        assert_eq!(observed["ws"], hash_workspace(&cwd));
    }
    Ok(())
}
