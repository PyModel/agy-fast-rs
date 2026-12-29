//! Run the real stdio, CLI and hook paths against isolated local telemetry.
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use agy_fast::utils::telemetry::{ACTIVE_SEGMENT_NAME, HOOK_ATTRIBUTION_SEGMENT_NAME};
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn binary(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"));
    cmd.current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("GEMINI_HOME", home.join(".gemini"))
        .env("AGY_FAST_CACHE_DIR", home.join("cache"))
        .env("AGY_FAST_TELEMETRY_DIR", home.join("store"))
        .env("AGY_FAST_TELEMETRY", "1")
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env_remove("TRACEPARENT")
        .env_remove("traceparent")
        .env_remove("BAGGAGE")
        .env_remove("baggage");
    cmd
}

fn invoke(home: &Path, args: &[&str], payload: &Value) -> TestResult<Output> {
    let input = home.join("input.jsonl");
    fs::write(&input, format!("{payload}\n"))?;
    let out = binary(home)
        .args(args)
        .stdin(Stdio::from(fs::File::open(input)?))
        .output_busy_retry()?;
    assert!(out.status.success(), "{out:?}");
    Ok(out)
}

fn records(home: &Path, name: &str) -> TestResult<Vec<Value>> {
    let lines = fs::read_to_string(home.join("store").join(name))?;
    assert!(!lines.contains("private-host"));
    Ok(lines
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?)
}

fn observation(home: &Path, outcome: &Value) -> TestResult<Output> {
    let payload = json!({
        "hookEventName":"PostToolUse","conversationId":"private-host-session",
        "toolCall":{"name":"mcp_agy-fast_fast_batch_search","requestId":"private-host-call","args":{}},
        "toolResult":outcome,"cwd":home
    });
    invoke(home, &["routing-hook"], &payload)
}

#[test]
fn independent_mcp_connections_have_distinct_sequences_and_scoped_requests() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let call = |id: u64, meta: Value| {
        json!({
            "jsonrpc":"2.0","method":"tools/call","id":id,
            "params":{"name":"batch_search","arguments":{"cwd":home,
              "queries":[{"type":"text","pattern":"needle"}]},"_meta":meta}
        })
    };
    let scoped = call(
        1,
        json!({"baggage":"agy.conversation_id=private-host-session,agy.request_id=private-host-call"}),
    );
    let anonymous = call(2, json!({"agy.request_id":"private-host-call"}));
    let independent = call(
        1,
        json!({"baggage":"agy.conversation_id=other-session","agy.request_id":"private-host-call"}),
    );
    invoke(home, &[], &json!([scoped, anonymous]))?;
    invoke(home, &[], &independent)?;
    observation(home, &json!({"isError":false}))?;
    let events = records(home, ACTIVE_SEGMENT_NAME)?;
    assert_eq!(events.len(), 3);
    let mut sequences = Vec::new();
    for ev in &events {
        let id = ev["instance_id"].as_str().ok_or("missing instance id")?;
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        sequences.push(ev["sequence"].as_u64().ok_or("missing sequence")?);
    }
    assert_eq!(events[0]["instance_id"], events[1]["instance_id"]);
    assert_ne!(events[0]["instance_id"], events[2]["instance_id"]);
    sequences[..2].sort_unstable();
    assert_eq!(sequences, [1, 2, 1]);
    let hook = records(home, HOOK_ATTRIBUTION_SEGMENT_NAME)?;
    let key = hook[0]["request_key"].as_str().ok_or("missing hook key")?;
    assert_eq!(key.len(), 32);
    assert_eq!(
        events[..2]
            .iter()
            .filter(|ev| ev["request_key"] == key)
            .count(),
        1
    );
    assert_eq!(
        events[..2]
            .iter()
            .filter(|ev| ev["request_key"].is_null())
            .count(),
        1
    );
    assert_ne!(events[2]["request_key"], key);
    assert!(events[2]["request_key"].is_string());
    Ok(())
}

#[test]
fn separate_failed_unknown_and_successful_observations() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    for outcome in [
        json!({"isError":true,"success":true}),
        json!({}),
        json!({"result":{"exitCode":0}}),
        json!({"result":{"exitCode":"unparseable"}}),
    ] {
        let out = observation(home, &outcome)?;
        assert_eq!(serde_json::from_slice::<Value>(&out.stdout)?, json!({}));
    }
    let markers = records(home, HOOK_ATTRIBUTION_SEGMENT_NAME)?;
    assert_eq!(markers.len(), 4);
    for (ev, expected) in markers
        .iter()
        .zip(["failed", "unknown", "success", "unknown"])
    {
        assert_eq!(ev["observed_outcome"], expected);
        assert_eq!(ev["ok"], expected != "failed");
    }
    assert!(!home.join("store").join(ACTIVE_SEGMENT_NAME).exists());
    Ok(())
}

#[test]
fn oneshot_failures_warn_once_without_disclosing_data_or_changing_results() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    fs::write(home.join("store"), "occupied")?;
    fs::write(home.join("file.rs"), "pub fn sample() {}\n")?;
    let hook = observation(home, &json!({"status":"failed"}))?;
    assert_eq!(serde_json::from_slice::<Value>(&hook.stdout)?, json!({}));
    let cli = binary(home)
        .args(["--cli", "slice", "file.rs:1-1"])
        .output_busy_retry()?;
    assert!(cli.status.success());
    assert!(String::from_utf8_lossy(&cli.stdout).contains("sample"));
    for out in [hook, cli] {
        assert_eq!(
            String::from_utf8(out.stderr)?.trim(),
            "agy-fast: local telemetry write failed"
        );
    }
    Ok(())
}

#[test]
fn matching_mcp_request_evidence_uses_the_decoded_baggage_id() {
    use agy_fast::utils::telemetry::TraceContext;

    let session = "agy.conversation_id=s";
    let single = json!({"baggage":session,"agy.request_id":"r"});
    let expected = TraceContext::from_mcp_meta(single.as_object()).request_key;
    assert!(expected.is_some());
    for id in ["r", "%72"] {
        let meta = json!({"baggage":format!("{session},agy.request_id={id}"),"agy.request_id":"r"});
        assert_eq!(
            TraceContext::from_mcp_meta(meta.as_object()).request_key,
            expected
        );
    }
}

#[test]
fn request_keys_require_explicit_unambiguous_scope_on_both_paths() {
    use agy_fast::utils::telemetry::TraceContext;
    let session = "gen_ai.conversation.id=session";
    for meta in [
        json!({"baggage":session,"requestId":"abc","id":"abc"}),
        json!({"baggage":format!("{session},agy.request_id=a,agy.request_id=b")}),
        json!({"baggage":format!("{session},agy.request_id=a,agy.request_id=a")}),
        json!({"baggage":format!("{session},agy.request_id=a"),"agy.request_id":"b"}),
        json!({"baggage":format!("{session},agy.request_id=a"),"agy.request_id":1}),
        json!({"baggage":format!("{session},agy.conversation_id=different,agy.request_id=a")}),
        json!({"baggage":format!("{session},agy.request_id=a%0Ab")}),
        json!({"baggage":session,"agy.request_id":"a".repeat(257)}),
        json!({"baggage":session,"agy.request_id":1}),
    ] {
        let ctx = TraceContext::from_mcp_meta(meta.as_object());
        assert!(ctx.request_key.is_none(), "{meta}");
    }
}

#[test]
fn cli_uses_session_scoped_baggage_and_never_inherits_a_server_identity() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    fs::write(home.join("file.rs"), "pub fn sample() {}\n")?;
    let out = binary(home)
        .args(["--cli", "slice", "file.rs:1-1"])
        .env(
            "BAGGAGE",
            "gen_ai.conversation.id=private-host-session,agy.request_id=private-host-call",
        )
        .output_busy_retry()?;
    assert!(out.status.success());
    let payload = json!({
        "hookEventName":"PostToolUse","conversationId":"private-host-session",
        "toolCall":{"name":"run_command","requestId":"private-host-call",
          "args":{"CommandLine":"agy-fast-mcp --cli slice file.rs:1-1"}},
        "toolResult":{"exitCode":0},"cwd":home
    });
    invoke(home, &["routing-hook"], &payload)?;
    let direct = records(home, ACTIVE_SEGMENT_NAME)?;
    let hook = records(home, HOOK_ATTRIBUTION_SEGMENT_NAME)?;
    assert_eq!(direct.len(), 1);
    assert_eq!(hook.len(), 1);
    assert!(direct[0]["request_key"].is_string());
    assert_eq!(direct[0]["request_key"], hook[0]["request_key"]);
    assert_eq!(hook[0]["observed_surface"], "cli");
    assert!(direct[0].get("instance_id").is_none());
    assert!(direct[0].get("sequence").is_none());
    Ok(())
}

#[test]
fn disabled_telemetry_leaves_no_files_or_warnings() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    fs::write(home.join("file.rs"), "pub fn sample() {}\n")?;
    for args in [&[][..], &["--cli", "slice", "file.rs:1-1"][..]] {
        let out = binary(home)
            .args(args)
            .stdin(Stdio::null())
            .env("AGY_FAST_TELEMETRY", "off")
            .output_busy_retry()?;
        assert!(out.status.success(), "{out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
        assert!(!home.join("store").exists());
    }
    Ok(())
}

#[test]
fn malformed_correlation_fields_cannot_enter_the_store() -> TestResult {
    use agy_fast::utils::telemetry::{
        EventAttribution, HookOutcome, TelemetryEvent, TelemetrySurface, serialize_event_bounded,
    };
    let dir = tempfile::tempdir()?;
    let mut event = TelemetryEvent::hook_attribution(
        dir.path(),
        "read_slices",
        TelemetrySurface::Cli,
        &EventAttribution::default(),
    );
    event.source_index = 4;
    let record = serialize_event_bounded(&event).ok_or("missing marker")?;
    assert!(!record.contains("source_index"));
    assert_eq!(event.observed_outcome, Some(HookOutcome::Unknown));
    assert!(event.ok);
    event.observed_outcome = Some(HookOutcome::Failed);
    assert!(serialize_event_bounded(&event).is_none());
    event.ok = false;
    event.observed_outcome = Some(HookOutcome::Success);
    assert!(serialize_event_bounded(&event).is_none());
    event.ok = true;
    event.request_key = Some("a".repeat(32));
    assert!(serialize_event_bounded(&event).is_none());
    event.session_key = Some("b".repeat(16));
    assert!(serialize_event_bounded(&event).is_some());
    event.instance_id = Some("c".repeat(32));
    event.sequence = Some(1);
    assert!(serialize_event_bounded(&event).is_none());
    let mut direct = TelemetryEvent::gap_marker("ws:test".to_owned(), 0);
    direct.tool = "batch_search".to_owned();
    direct.instance_id = Some("d".repeat(32));
    assert!(serialize_event_bounded(&direct).is_none());
    direct.sequence = Some(0);
    assert!(serialize_event_bounded(&direct).is_none());
    direct.sequence = Some(1);
    assert!(serialize_event_bounded(&direct).is_some());
    direct.instance_id = Some("x".repeat(32));
    assert!(serialize_event_bounded(&direct).is_none());
    Ok(())
}

#[test]
fn conflicting_baggage_roots_never_select_the_first_root_or_join_a_request() {
    use agy_fast::utils::telemetry::{TraceContext, hash_session_key};

    for roots in [
        "agy.root_conversation_id=A,gen_ai.root_conversation.id=B",
        "gen_ai.root_conversation.id=B,agy.root_conversation_id=A",
        "agy.root_conversation_id=,agy.root_conversation_id=B",
        "agy.root_conversation_id=%0A",
    ] {
        let baggage = format!("agy.conversation_id=s,{roots},agy.request_id=r");
        let meta = json!({"baggage":baggage});
        for ctx in [
            TraceContext::from_mcp_meta(meta.as_object()),
            TraceContext::from_env_map(Some(&std::collections::HashMap::from([(
                "BAGGAGE".to_owned(),
                baggage,
            )]))),
        ] {
            assert_eq!(ctx.session_key, hash_session_key("s"));
            assert!(ctx.root_session_key.is_none(), "{roots}");
            assert!(ctx.request_key.is_none(), "{roots}");
        }
    }
}

#[test]
fn matching_ambient_request_evidence_uses_the_hook_session() {
    use agy_fast::utils::telemetry::{EventAttribution, TraceContext};
    use std::collections::HashMap;

    let payload = json!({
        "hookEventName":"PostToolUse","conversationId":"s","toolCall":{"requestId":"r"}
    });
    let expected = EventAttribution::from_hook_payload(&payload, Some(&HashMap::new())).request_key;
    assert!(expected.is_some());
    for id in ["r", "%72"] {
        let env = HashMap::from([("BAGGAGE".to_owned(), format!("agy.request_id={id}"))]);
        assert!(TraceContext::from_env_map(Some(&env)).request_key.is_none());
        let hook = EventAttribution::from_hook_payload(&payload, Some(&env));
        assert_eq!(hook.request_key, expected);
    }
}

#[test]
fn hook_aliases_must_agree_for_exact_request_matching() {
    use agy_fast::utils::telemetry::{EventAttribution, hash_session_key};
    use std::collections::HashMap;

    let env = HashMap::from([(
        "BAGGAGE".to_owned(),
        "agy.conversation_id=s,agy.root_conversation_id=A,agy.request_id=r".to_owned(),
    )]);
    let payload = json!({
        "hookEventName":"PostToolUse","conversationId":"s","conversation_id":"s",
        "rootConversationId":"A","root_conversation_id":"A",
        "toolCall":{"requestId":"r","id":"json-rpc-id"}
    });
    let from = |v: &Value| EventAttribution::from_hook_payload(v, Some(&env));
    assert!(from(&payload).request_key.is_some());
    let mut missing = payload.clone();
    missing["toolCall"] = json!({"id":"r"});
    assert!(from(&missing).request_key.is_none());
    missing["toolCall"]["requestId"] = json!(null);
    assert!(from(&missing).request_key.is_none());

    let mut conflicting = payload.clone();
    conflicting["conversation_id"] = json!("other");
    assert!(from(&conflicting).session_key.is_none());
    assert!(from(&conflicting).request_key.is_none());

    let mut conflicting = payload.clone();
    conflicting["root_conversation_id"] = json!("B");
    assert!(from(&conflicting).root_session_key.is_none());
    assert_eq!(from(&conflicting).session_key, hash_session_key("s"));
    assert!(from(&conflicting).request_key.is_none());

    let mut conflicting = payload.clone();
    conflicting["toolCall"]["request_id"] = json!("other");
    assert!(from(&conflicting).request_key.is_none());

    for baggage in [
        "agy.conversation_id=other",
        "agy.conversation_id=s,agy.root_conversation_id=other",
        "agy.conversation_id=s,agy.request_id=other",
        "agy.request_id=other",
        "agy.request_id=",
        "agy.request_id",
        "agy.request_id=r%0A",
        "agy.request_id=r,agy.request_id=r",
    ] {
        let env = HashMap::from([("BAGGAGE".to_owned(), baggage.to_owned())]);
        let hook = EventAttribution::from_hook_payload(&payload, Some(&env));
        assert_eq!(hook.session_key, hash_session_key("s"));
        assert!(hook.request_key.is_none(), "{baggage}");
    }
}

#[test]
fn invalid_mcp_store_warns_once_without_a_fallback() -> TestResult {
    let root = tempfile::tempdir()?;
    let out = binary(root.path())
        .env("AGY_FAST_TELEMETRY_DIR", "private-host\nstore")
        .stdin(Stdio::null())
        .output_busy_retry()?;
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stderr)?.trim(),
        "agy-fast: MCP connection telemetry unavailable"
    );
    assert!(!root.path().join("cache/telemetry").exists());
    Ok(())
}
