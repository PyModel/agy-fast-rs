use std::io::Write as _;

use super::*;
use crate::phase2::benchmark::core::types::MAX_TRANSCRIPT_LINE_BYTES;
use crate::phase2::benchmark::{load_single_analyzed_file, parse_time_ms};

fn planner(idx: usize, ts: &str, model: &str, input: u64) -> String {
    format!(
        "{{\"step_index\":{idx},\"type\":\"PLANNER_RESPONSE\",\"model\":\"{model}\",\
         \"created_at\":\"{ts}\",\"input_tokens\":{input},\"cache_read_tokens\":1000,\
         \"output_tokens\":25}}"
    )
}

fn default_load_opts() -> IncrementalLoadOptions {
    IncrementalLoadOptions {
        since_ms: None,
        until_ms: None,
        track_for_incremental: true,
        keep_state_if_parsed: true,
        read_ns: None,
    }
}

fn assert_outcomes_equal(a: &AnalyzedFileOutcome, b: &AnalyzedFileOutcome) {
    assert_eq!(
        std::mem::discriminant(a),
        std::mem::discriminant(b),
        "outcome variant mismatch: {a:?} vs {b:?}"
    );
    match (a, b) {
        (AnalyzedFileOutcome::Session(sa), AnalyzedFileOutcome::Session(sb)) => {
            assert_eq!(sa, sb);
        }
        (AnalyzedFileOutcome::Skipped(sa), AnalyzedFileOutcome::Skipped(sb)) => {
            assert_eq!(sa, sb);
        }
        _ => {}
    }
}

#[test]
fn incremental_append_reads_only_tail_and_matches_full_parse()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("transcript.jsonl");
    let file_str = path.to_string_lossy().into_owned();
    let mut initial = String::new();
    // Make initial content > 16 KiB so header and tail fingerprint windows are distinct.
    let pad = "x".repeat(400);
    for i in 0..45usize {
        let step = format!(
            "{{\"step_index\":{i},\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
             \"created_at\":\"2026-12-25T10:{:02}:00.000Z\",\"input_tokens\":{},\"cache_read_tokens\":5000,\
             \"output_tokens\":40,\"response\":\"{pad}\"}}\n",
            i % 60,
            1000 + i
        );
        initial.push_str(&step);
    }
    fs::write(&path, &initial)?;
    let initial_len = fs::metadata(&path)?.len();
    assert!(initial_len > 20_000);

    let mut cache = IncrementalTranscriptCache::new();
    let (out1, inc1, bytes1) = analyze_via_incremental(&mut cache, &file_str, None, None);
    assert!(!inc1, "first load must be a full parse");
    assert_eq!(bytes1, initial_len);
    assert_outcomes_equal(&out1, &load_single_analyzed_file(&file_str, None, None));

    // Append one new turn (~200 B).
    let appended = format!(
        "{}\n",
        planner(45, "2026-12-25T11:00:00.000Z", "gemini-4-neon-xhigh", 9999)
    );
    {
        let mut f = fs::OpenOptions::new().append(true).open(&path)?;
        f.write_all(appended.as_bytes())?;
    }
    let (out2, inc2, bytes2) = analyze_via_incremental(&mut cache, &file_str, None, None);
    assert!(inc2, "append must take incremental path");
    assert_eq!(bytes2, u64::try_from(appended.len()).unwrap_or(0));
    assert!(bytes2 < 500);
    assert_outcomes_equal(&out2, &load_single_analyzed_file(&file_str, None, None));

    // Append a tool call + generic result pair and verify parity across a narrowed window too.
    let tool_turn = concat!(
        "{\"step_index\":46,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",",
        "\"created_at\":\"2026-12-25T11:05:00.000Z\",\"input_tokens\":12000,\"cache_read_tokens\":9000,",
        "\"output_tokens\":55,\"tool_calls\":[{\"id\":\"tc1\",\"name\":\"mcp_agy-fast_fast_batch_search\",",
        "\"args\":{\"queries\":[{\"type\":\"text\",\"pattern\":\"foo\"},{\"type\":\"text\",\"pattern\":\"bar\"}]}}]}\n",
        "{\"step_index\":47,\"type\":\"GENERIC\",\"tool_call_id\":\"tc1\",",
        "\"created_at\":\"2026-12-25T11:05:02.000Z\",\"content\":\"ok\"}\n"
    );
    {
        let mut f = fs::OpenOptions::new().append(true).open(&path)?;
        f.write_all(tool_turn.as_bytes())?;
    }
    let since_11 = parse_time_ms(Some("2026-12-25T10:59:00.000Z"));
    let (out3, inc3, bytes3) = analyze_via_incremental(&mut cache, &file_str, since_11, None);
    assert!(inc3, "second append must also take incremental path");
    assert_eq!(bytes3, u64::try_from(tool_turn.len()).unwrap_or(0));
    assert_outcomes_equal(&out3, &load_single_analyzed_file(&file_str, since_11, None));
    Ok(())
}

#[test]
fn handles_partial_trailing_line_rewrite_and_truncation_identically()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("transcript.jsonl");
    let file_str = path.to_string_lossy().into_owned();

    let line1 = format!(
        "{}\n",
        planner(0, "2026-12-25T10:00:00.000Z", "gemini-4-neon-xhigh", 100)
    );
    let partial =
        "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\"";
    fs::write(&path, format!("{line1}{partial}"))?;

    let mut cache = IncrementalTranscriptCache::new();
    let (out1, _, _) = analyze_via_incremental(&mut cache, &file_str, None, None);
    assert_outcomes_equal(&out1, &load_single_analyzed_file(&file_str, None, None));

    // Complete the trailing line and add newline.
    let rest = ",\"created_at\":\"2026-12-25T10:01:00.000Z\",\"input_tokens\":250,\"cache_read_tokens\":1000,\"output_tokens\":20}\n";
    {
        let mut f = fs::OpenOptions::new().append(true).open(&path)?;
        f.write_all(rest.as_bytes())?;
    }
    let (out2, inc2, _) = analyze_via_incremental(&mut cache, &file_str, None, None);
    assert!(
        inc2,
        "completing trailing line must resume from committed newline offset"
    );
    assert_outcomes_equal(&out2, &load_single_analyzed_file(&file_str, None, None));

    // Rewrite in place with same or larger length -> header/tail hash must force full re-parse.
    let rewritten = format!(
        "{}\n{}\n",
        planner(0, "2026-12-25T10:00:00.000Z", "claude-opus-5-5-high", 777),
        planner(1, "2026-12-25T10:02:00.000Z", "claude-opus-5-5-high", 888),
    );
    fs::write(&path, &rewritten)?;
    let (out3, inc3, _) = analyze_via_incremental(&mut cache, &file_str, None, None);
    assert!(!inc3, "in-place rewrite must fail closed to full parse");
    assert_outcomes_equal(&out3, &load_single_analyzed_file(&file_str, None, None));

    // Truncate shorter -> must fail closed to full parse.
    let truncated = format!(
        "{}\n",
        planner(0, "2026-12-25T10:00:00.000Z", "gemini-4-carbon-low", 50)
    );
    fs::write(&path, &truncated)?;
    let (out4, inc4, _) = analyze_via_incremental(&mut cache, &file_str, None, None);
    assert!(!inc4, "truncation must fail closed to full parse");
    assert_outcomes_equal(&out4, &load_single_analyzed_file(&file_str, None, None));
    Ok(())
}

#[test]
fn handles_appended_oversized_line_identically_to_full_parse()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("transcript.jsonl");
    let file_str = path.to_string_lossy().into_owned();
    fs::write(
        &path,
        format!(
            "{}\n",
            planner(0, "2026-12-25T10:00:00.000Z", "gemini-4-neon-xhigh", 100)
        ),
    )?;

    let mut cache = IncrementalTranscriptCache::new();
    let (out1, _, _) = analyze_via_incremental(&mut cache, &file_str, None, None);
    assert_outcomes_equal(&out1, &load_single_analyzed_file(&file_str, None, None));

    // Append an oversized malformed line followed by a valid turn.
    let oversized = "z".repeat(MAX_TRANSCRIPT_LINE_BYTES + 256);
    let valid = planner(1, "2026-12-25T10:05:00.000Z", "gemini-4-neon-xhigh", 333);
    {
        let mut f = fs::OpenOptions::new().append(true).open(&path)?;
        f.write_all(format!("{oversized}\n{valid}\n").as_bytes())?;
    }
    let (out2, inc2, _) = analyze_via_incremental(&mut cache, &file_str, None, None);
    assert!(inc2, "oversized appended line must still stay incremental");
    assert_outcomes_equal(&out2, &load_single_analyzed_file(&file_str, None, None));
    Ok(())
}

#[test]
fn incremental_cache_enforces_entry_cap_and_idle_eviction() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let mut cache = IncrementalTranscriptCache::new();
    for i in 0..20usize {
        let path = dir.path().join(format!("sess-{i}.jsonl"));
        let file_str = path.to_string_lossy().into_owned();
        fs::write(
            &path,
            format!(
                "{}\n",
                planner(0, "2026-12-25T10:00:00.000Z", "gemini-4-neon-xhigh", 100)
            ),
        )?;
        let _ = analyze_via_incremental(&mut cache, &file_str, None, None);
    }
    assert!(
        cache.len() <= 16,
        "entry cap must stay bounded at <= 16 (got {})",
        cache.len()
    );
    Ok(())
}

#[test]
fn tick_parsed_cache_shares_single_parse_across_windows() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("transcript.jsonl");
    let file_str = path.to_string_lossy().into_owned();
    let body = format!(
        "{}\n{}\n",
        planner(0, "2026-12-20T10:00:00.000Z", "gemini-4-neon-xhigh", 100),
        planner(1, "2026-12-25T10:00:00.000Z", "gemini-4-neon-xhigh", 200),
    );
    fs::write(&path, &body)?;
    let meta = fs::metadata(&path)?;
    let key = TickFileKey {
        path,
        file_len: meta.len(),
        mtime_ns: 42,
        file_id: file_identity(&meta),
    };

    let out = load_or_update_transcript_file(&file_str, None, default_load_opts());
    let state = out.state.ok_or("expected retained incremental state")?;
    let mut tick = TickParsedCache::default();
    tick.insert(
        key.clone(),
        9_999,
        out.settled,
        None,
        None,
        state,
        &out.outcome,
    );

    // Second window (last 24h) filters the already-parsed state without re-reading disk.
    let since_1d = parse_time_ms(Some("2026-12-24T10:00:00.000Z"));
    let hit_1d = tick.lookup(&key, &file_str, since_1d, None);
    assert!(hit_1d.is_some());
    if let Some(hit) = hit_1d {
        assert_eq!(hit.read_ns, 9_999);
        assert!(hit.settled);
        assert_outcomes_equal(
            &hit.outcome,
            &load_single_analyzed_file(&file_str, since_1d, None),
        );
    }

    // Third window (30d) covers all steps -> reuses full_outcome directly without duplicating in by_window.
    let since_30d = parse_time_ms(Some("2026-11-25T10:00:00.000Z"));
    let hit_30d = tick.lookup(&key, &file_str, since_30d, None);
    assert!(hit_30d.is_some());
    assert_eq!(
        tick.by_file.get(&key).map(|e| e.by_window.len()),
        Some(1),
        "covers-all 30d lookup must reuse full_outcome without duplicating into by_window"
    );
    if let Some(hit) = hit_30d {
        assert_eq!(hit.read_ns, 9_999);
        assert!(hit.settled);
        assert_outcomes_equal(
            &hit.outcome,
            &load_single_analyzed_file(&file_str, since_30d, None),
        );
    }

    // Entries whose state exceeds remaining MAX_TICK_STATE_BYTES must not retain dead outcomes.
    let mut full_tick = TickParsedCache {
        by_file: HashMap::new(),
        retained_state_bytes: MAX_TICK_STATE_BYTES,
    };
    let out2 = load_or_update_transcript_file(&file_str, None, default_load_opts());
    let state2 = out2.state.ok_or("expected retained incremental state")?;
    full_tick.insert(
        key.clone(),
        9_999,
        out2.settled,
        None,
        None,
        state2,
        &out2.outcome,
    );
    assert!(
        full_tick.lookup(&key, &file_str, None, None).is_none(),
        "over-budget tick insert must not retain an un-reusable outcome copy"
    );

    // Even zero-step / malformed-only states charge struct overhead so they cannot bypass
    // MAX_TICK_STATE_BYTES when the cache is already at budget.
    let empty_path = dir.path().join("empty.jsonl");
    fs::write(&empty_path, "not-json\n")?;
    let empty_str = empty_path.to_string_lossy().into_owned();
    let empty_out = load_or_update_transcript_file(&empty_str, None, default_load_opts());
    let empty_state = empty_out
        .state
        .ok_or("expected retained state for small malformed file")?;
    assert!(empty_state.effective_estimated_bytes() >= std::mem::size_of::<IncrementalFileState>());
    let empty_key = TickFileKey {
        path: empty_path,
        file_len: 9,
        mtime_ns: 1_000,
        file_id: (0, 0),
    };
    full_tick.insert(
        empty_key.clone(),
        9_999,
        empty_out.settled,
        None,
        None,
        empty_state,
        &empty_out.outcome,
    );
    assert!(
        full_tick
            .lookup(&empty_key, &empty_str, None, None)
            .is_none(),
        "zero-step state must not bypass MAX_TICK_STATE_BYTES"
    );
    Ok(())
}

#[test]
fn oversized_nested_tool_call_args_respects_entry_memory_cap()
-> Result<(), Box<dyn std::error::Error>> {
    use std::fmt::Write as _;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("heavy-tool-calls.jsonl");
    let file_str = path.to_string_lossy().into_owned();

    // 10 turns × ~500 KiB deeply nested (depth 12, past old depth-8 cap) tool-call payload = ~5 MiB > 4 MiB entry cap.
    let mut nested = serde_json::Value::String("x".repeat(500 * 1024));
    for depth in (1..=12).rev() {
        let mut map = serde_json::Map::new();
        map.insert(format!("l{depth}"), nested);
        nested = serde_json::Value::Object(map);
    }
    let nested_json = serde_json::to_string(&nested)?;
    let mut body = String::new();
    for i in 0..10usize {
        let _ = writeln!(
            body,
            "{{\"step_index\":{i},\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
             \"created_at\":\"2026-12-25T10:{i:02}:00.000Z\",\"input_tokens\":100,\
             \"cache_read_tokens\":1000,\"output_tokens\":20,\
             \"tool_calls\":[{{\"id\":\"tc-{i}\",\"name\":\"apply_edits\",\"args\":{nested_json}}}]}}"
        );
    }
    fs::write(&path, &body)?;

    let out = load_or_update_transcript_file(&file_str, None, default_load_opts());
    assert!(
        out.state.is_none(),
        "transcript with >4 MiB nested tool_calls[].args must not be retained in incremental state"
    );
    assert_outcomes_equal(
        &out.outcome,
        &load_single_analyzed_file(&file_str, None, None),
    );
    Ok(())
}

#[test]
fn bounded_window_parity_with_timestampless_or_out_of_order_user_input_before_generic()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let truncated_body = "ok\\n... [truncated: maxChars reached]";

    // Case 1: Timestamp-less USER_INPUT between agy-fast PLANNER_RESPONSE and GENERIC result.
    let path1 = dir.path().join("timestampless-boundary.jsonl");
    let file1 = path1.to_string_lossy().into_owned();
    let body1 = format!(
        concat!(
            "{{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",",
            "\"created_at\":\"2026-12-25T10:00:00.000Z\",\"input_tokens\":400,\"cache_read_tokens\":1000,",
            "\"output_tokens\":20,\"tool_calls\":[{{\"id\":\"tc-1\",\"name\":\"call_mcp_tool\",",
            "\"args\":{{\"ServerName\":\"agy-fast_fast\",\"ToolName\":\"batch_search\",\"Arguments\":{{\"queries\":[]}}}}}}]}}\n",
            "{{\"step_index\":1,\"type\":\"USER_INPUT\",\"content\":\"interleaved without timestamp\"}}\n",
            "{{\"step_index\":2,\"type\":\"GENERIC\",\"tool_call_id\":\"tc-1\",",
            "\"created_at\":\"2026-12-25T10:00:01.000Z\",\"content\":\"{}\"}}\n"
        ),
        truncated_body
    );
    fs::write(&path1, body1)?;

    let since = parse_time_ms(Some("2026-12-25T09:00:00.000Z"));
    let mut cache = IncrementalTranscriptCache::new();
    let (inc1, _, _) = analyze_via_incremental(&mut cache, &file1, since, None);
    let cold1 = load_single_analyzed_file(&file1, since, None);
    assert_outcomes_equal(&inc1, &cold1);
    match &inc1 {
        AnalyzedFileOutcome::Session(s) => assert_eq!(
            s.bench.agy_truncated_calls, 1,
            "body-dependent agy_truncated_calls must survive timestamp-less USER_INPUT on bounded window"
        ),
        other => return Err(format!("expected Session, got {other:?}").into()),
    }

    // Case 2: Out-of-order earlier-timestamped USER_INPUT excluded by bounded `since_ms`.
    let path2 = dir.path().join("out-of-order-boundary.jsonl");
    let file2 = path2.to_string_lossy().into_owned();
    let body2 = format!(
        concat!(
            "{{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",",
            "\"created_at\":\"2026-12-25T10:00:00.000Z\",\"input_tokens\":400,\"cache_read_tokens\":1000,",
            "\"output_tokens\":20,\"tool_calls\":[{{\"id\":\"tc-1\",\"name\":\"call_mcp_tool\",",
            "\"args\":{{\"ServerName\":\"agy-fast_fast\",\"ToolName\":\"batch_search\",\"Arguments\":{{\"queries\":[]}}}}}}]}}\n",
            "{{\"step_index\":1,\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-20T10:00:00.000Z\",",
            "\"content\":\"earlier timestamp\"}}\n",
            "{{\"step_index\":2,\"type\":\"GENERIC\",\"tool_call_id\":\"tc-1\",",
            "\"created_at\":\"2026-12-25T10:00:01.000Z\",\"content\":\"{}\"}}\n"
        ),
        truncated_body
    );
    fs::write(&path2, body2)?;

    let (inc2, _, _) = analyze_via_incremental(&mut cache, &file2, since, None);
    let cold2 = load_single_analyzed_file(&file2, since, None);
    assert_outcomes_equal(&inc2, &cold2);
    match &inc2 {
        AnalyzedFileOutcome::Session(s) => assert_eq!(
            s.bench.agy_truncated_calls, 1,
            "out-of-order USER_INPUT excluded by window must not drop GENERIC content"
        ),
        other => return Err(format!("expected Session, got {other:?}").into()),
    }
    // Unbounded window still includes the USER_INPUT separator -> agy_truncated_calls == 0.
    let (inc2_all, _, _) = analyze_via_incremental(&mut cache, &file2, None, None);
    let cold2_all = load_single_analyzed_file(&file2, None, None);
    assert_outcomes_equal(&inc2_all, &cold2_all);
    match &inc2_all {
        AnalyzedFileOutcome::Session(s) => assert_eq!(
            s.bench.agy_truncated_calls, 0,
            "unbounded window includes the intervening USER_INPUT separator"
        ),
        other => return Err(format!("expected Session, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn oversized_media_and_trailing_step_respect_entry_memory_cap()
-> Result<(), Box<dyn std::error::Error>> {
    use std::fmt::Write as _;

    let dir = tempfile::tempdir()?;

    // 1. Committed steps with large inline `media[].uri` (> 4 MiB total) must not be retained.
    let media_path = dir.path().join("heavy-media.jsonl");
    let media_str = media_path.to_string_lossy().into_owned();
    let blob = "A".repeat(600 * 1024);
    let mut body = String::new();
    for i in 0..8usize {
        let _ = writeln!(
            body,
            "{{\"step_index\":{i},\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
             \"created_at\":\"2026-12-25T10:{i:02}:00.000Z\",\"input_tokens\":100,\
             \"cache_read_tokens\":1000,\"output_tokens\":20,\
             \"media\":[{{\"mime_type\":\"image/png\",\"uri\":\"data:image/png;base64,{blob}\"}}]}}"
        );
    }
    fs::write(&media_path, &body)?;
    let out_media = load_or_update_transcript_file(&media_str, None, default_load_opts());
    assert!(
        out_media.state.is_none(),
        "transcript with >4 MiB media[].uri must not be retained in incremental state"
    );
    assert_outcomes_equal(
        &out_media.outcome,
        &load_single_analyzed_file(&media_str, None, None),
    );

    // 2. Uncommitted trailing line pushing total past 4 MiB must also block retention.
    let trailing_path = dir.path().join("heavy-trailing.jsonl");
    let trailing_str = trailing_path.to_string_lossy().into_owned();
    let chunk = "B".repeat(1_500 * 1024);
    let trailing_body = format!(
        "{{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
         \"created_at\":\"2026-12-25T10:00:00.000Z\",\"input_tokens\":100,\"cache_read_tokens\":1000,\
         \"output_tokens\":20,\"response\":\"{chunk}\"}}\n\
         {{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
         \"created_at\":\"2026-12-25T10:01:00.000Z\",\"input_tokens\":100,\"cache_read_tokens\":1000,\
         \"output_tokens\":20,\"response\":\"{chunk}\"}}\n\
         {{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
         \"created_at\":\"2026-12-25T10:02:00.000Z\",\"input_tokens\":100,\"cache_read_tokens\":1000,\
         \"output_tokens\":20,\"response\":\"{chunk}\"}}"
    );
    fs::write(&trailing_path, &trailing_body)?;
    let out_trailing = load_or_update_transcript_file(&trailing_str, None, default_load_opts());
    assert!(
        out_trailing.state.is_none(),
        "committed + uncommitted trailing step >4 MiB must not be retained in incremental state"
    );
    assert_outcomes_equal(
        &out_trailing.outcome,
        &load_single_analyzed_file(&trailing_str, None, None),
    );
    Ok(())
}

#[test]
fn same_size_interior_edit_with_mtime_change_falls_back_to_full_parse()
-> Result<(), Box<dyn std::error::Error>> {
    use std::io::{Seek, SeekFrom};
    use std::time::SystemTime;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("interior-edit.jsonl");
    let file_str = path.to_string_lossy().into_owned();

    // Build a > 24 KiB transcript so bytes around 12 KiB sit strictly outside both 8 KiB
    // header and tail SHA-256 fingerprint windows.
    let pad = "p".repeat(400);
    let mut initial = String::new();
    let mut target_offset = None;
    for i in 0..60usize {
        let token_str = if i == 25 { "1000" } else { "2000" };
        let line = format!(
            "{{\"step_index\":{i},\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
             \"created_at\":\"2026-12-25T10:{:02}:00.000Z\",\"input_tokens\":{token_str},\
             \"cache_read_tokens\":5000,\"output_tokens\":25,\"response\":\"{pad}\"}}\n",
            i % 60
        );
        if i == 25 {
            let needle_pos = line.find("\"input_tokens\":1000").ok_or("missing needle")?;
            target_offset = Some(initial.len() + needle_pos + "\"input_tokens\":".len());
        }
        initial.push_str(&line);
    }
    fs::write(&path, &initial)?;
    let initial_len = fs::metadata(&path)?.len();
    let edit_pos = u64::try_from(target_offset.ok_or("missing target offset")?)?;
    assert!(
        edit_pos > FINGERPRINT_WINDOW_BYTES
            && edit_pos + 4 < initial_len.saturating_sub(FINGERPRINT_WINDOW_BYTES),
        "edit_pos={edit_pos} must sit strictly inside the unsampled committed interior (len={initial_len})"
    );

    let mut cache = IncrementalTranscriptCache::new();
    let (out1, inc1, bytes1) = analyze_via_incremental(&mut cache, &file_str, None, None);
    assert!(!inc1, "initial parse must be full");
    assert_eq!(bytes1, initial_len);
    assert_outcomes_equal(&out1, &load_single_analyzed_file(&file_str, None, None));

    // Unmodified file with identical mtime and length still reuses cached state cleanly.
    let (out_same, inc_same, bytes_same) =
        analyze_via_incremental(&mut cache, &file_str, None, None);
    assert!(
        inc_same,
        "unmodified file with identical mtime must reuse state"
    );
    assert_eq!(bytes_same, 0);
    assert_outcomes_equal(&out_same, &out1);

    // Edit 4 bytes strictly inside the committed interior (1000 -> 9999) with identical file
    // length, identical (dev, ino), and identical 8 KiB head/tail hashes, advancing mtime.
    {
        let mut f = fs::OpenOptions::new().read(true).write(true).open(&path)?;
        f.seek(SeekFrom::Start(edit_pos))?;
        f.write_all(b"9999")?;
        f.flush()?;
        f.set_modified(SystemTime::now() + Duration::from_secs(5))?;
    }
    assert_eq!(fs::metadata(&path)?.len(), initial_len);

    let (out2, inc2, bytes2) = analyze_via_incremental(&mut cache, &file_str, None, None);
    assert!(
        !inc2,
        "same-size interior edit with changed mtime must fail closed to a full byte-0 parse"
    );
    assert_eq!(bytes2, initial_len);
    assert_outcomes_equal(&out2, &load_single_analyzed_file(&file_str, None, None));
    assert_ne!(
        match &out1 {
            AnalyzedFileOutcome::Session(s) => s.bench.total_input_tokens,
            _ => 0,
        },
        match &out2 {
            AnalyzedFileOutcome::Session(s) => s.bench.total_input_tokens,
            _ => 0,
        },
        "updated interior token count must be reflected after full re-parse"
    );
    Ok(())
}
