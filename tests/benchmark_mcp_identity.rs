use agy_fast::phase2::benchmark::core::{
    analyze_transcript_sessions, load_transcript_jsonl, session_uses_agy_fast,
};
use serde_json::{Value, json};

fn transcript(tool_calls: &[Value]) -> agy_fast::phase2::benchmark::core::LoadedSession {
    load_transcript_jsonl(
        &json!({"step_index": 0, "type":"PLANNER_RESPONSE", "tool_calls":tool_calls}).to_string(),
    )
}

#[test]
fn unrelated_tools_cannot_supply_plugin_usage_by_suffix_or_substring() {
    let session = transcript(&[
        json!({"name":"call_mcp_tool","args":{"ServerName":"unrelated-agy-fast-demo","ToolName":"batch_search"}}),
        json!({"name":"call_mcp_tool","args":{"ServerName":"other_fast","ToolName":"batch_search"}}),
        json!({"name":"call_mcp_tool","args":{"ServerName":"fast","ToolName":"other_batch_search"}}),
        json!({"name":"call_mcp_tool","args":{"ToolName":"read_slices"}}),
        json!({"name":"mcp_tool","args":{"ServerName":"other","ToolName":"mcp_agy-fast_fast_batch_search"}}),
        json!({"name":"mcp_tool","args":{"ServerName":false,"ToolName":"mcp_agy-fast_fast_batch_search"}}),
        json!({"name":"mcp_agy-fast_fast_read_slices","args":{"server":"foreign"}}),
        json!({"name":"mcp_agy-fast_fast_read_slices","args":{"ToolName":"apply_edits"}}),
        json!({"name":"mcp_other_read_slices"}),
        json!({"name":"batch_search"}),
        json!({"name":"mcp_agy-fast_fast_unknown"}),
    ]);
    assert!(!session_uses_agy_fast(&session.steps));
    let metrics = analyze_transcript_sessions(&[session]);
    assert_eq!(metrics.sessions_with_agy_fast, 0);
    assert_eq!(metrics.agy_fast_logical_ops, 0);
}

#[test]
fn eager_and_lazy_wrappers_keep_their_operation_counts() {
    let queries = json!({"queries":[{"type":"text","pattern":"a"},{"type":"text","pattern":"b"}]});
    let session = transcript(&[
        json!({"name":"mcp_agy-fast_fast_batch_search","args":queries}),
        json!({"name":"mcp_tool","args":{"serverName":"agy-fast","name":"batch_search","arguments":json!(queries.to_string()).to_string()}}),
        json!({"name":"mcp_tool","args":{"mcp_server":"fast","tool_name":"batch_search","arguments":queries}}),
        json!({"name":"call_mcp_tool","args":{"ServerName":"\"agy-fast_fast\"","ToolName":"\"batch_search\"","Arguments":queries.to_string()}}),
        json!({"name":"call_mcp_tool","args":{"ToolName":"mcp_agy-fast_batch_search","Arguments":queries}}),
    ]);
    assert!(session_uses_agy_fast(&session.steps));
    let metrics = analyze_transcript_sessions(&[session]);
    assert_eq!(metrics.agy_eager_calls, 1);
    assert_eq!(metrics.agy_lazy_calls, 4);
    assert_eq!(metrics.agy_fast_logical_ops, 10);
}

#[test]
fn encoded_outer_maps_check_eager_identity_and_preserve_wrapped_arguments() {
    let foreign = json!({"server":"foreign"}).to_string();
    let args = json!({
        "mcp_server":"fast", "tool_name":"batch_search",
        "arguments":{"queries":[{"type":"text","pattern":"a"},{"type":"text","pattern":"b"}]},
    })
    .to_string();
    let session = transcript(&[
        json!({"name":"mcp_agy-fast_fast_read_slices","args":foreign}),
        json!({"name":"mcp_agy-fast_fast_read_slices","arguments":json!(foreign).to_string()}),
        json!({"name":"mcp_tool","args":args}),
        json!({"name":"call_mcp_tool","args":null,"arguments":args}),
    ]);
    let metrics = analyze_transcript_sessions(&[session]);
    assert_eq!(metrics.agy_eager_calls, 0);
    assert_eq!(metrics.agy_lazy_calls, 2);
    assert_eq!(metrics.agy_fast_logical_ops, 4);
}

#[test]
fn conflicting_outer_maps_cannot_identify_an_mcp_call() {
    let fast = json!({"server":"fast","name":"read_slices"});
    let foreign = json!({"server":"foreign","name":"read_slices"});
    let eager = "mcp_agy-fast_fast_read_slices";
    let session = transcript(&[
        json!({"name":"call_mcp_tool","args":fast,"arguments":foreign}),
        json!({"name":"mcp_tool","args":foreign,"arguments":fast}),
        json!({"name":eager,"args":fast.to_string(),"arguments":json!(foreign.to_string()).to_string()}),
        json!({"name":eager,"args":foreign,"arguments":fast}),
        json!({"name":eager,"args":fast,"arguments":"not a map"}),
        json!({"name":eager,"args":{},"arguments":{"cwd":"elsewhere"}}),
    ]);
    let used = session_uses_agy_fast(&session.steps);
    let metrics = analyze_transcript_sessions(&[session]);
    assert_eq!(
        (used, metrics.agy_eager_calls, metrics.agy_lazy_calls),
        (false, 0, 0)
    );
    assert_eq!(metrics.agy_fast_logical_ops, 0);
}

#[test]
fn matching_outer_maps_count_once_and_non_mcp_calls_keep_args_precedence() {
    let fast = json!({"server":"fast","name":"read_slices"});
    let session = transcript(&[
        json!({"name":"call_mcp_tool","args":fast,"arguments":fast.to_string()}),
        json!({"name":"mcp_agy-fast_fast_read_slices","args":fast.to_string(),"arguments":fast}),
        json!({"name":"mcp_agy-fast_fast_read_slices","args":fast,"arguments":null}),
        json!({"name":"mcp_agy-fast_fast_read_slices"}),
        json!({"name":"run_command","args":{"CommandLine":"agy-fast-mcp --cli search --text foo"},"arguments":{}}),
    ]);
    let metrics = analyze_transcript_sessions(&[session]);
    assert_eq!(metrics.agy_lazy_calls, 1);
    assert_eq!(metrics.agy_eager_calls, 3);
    assert_eq!(metrics.agy_cli_calls, 1);
}
