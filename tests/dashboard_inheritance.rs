//! Model evidence in dashboard subagent inheritance patterns.

use agy_fast::phase2::benchmark::{
    AnalyzedFileOutcome, AnalyzedSession, LoadedSession, SessionBenchAccum, SessionKind,
    SubagentSpawnRecord, TranscriptStep, TurnTokenRecord, analyze_single_session,
    filter_steps_by_time, load_single_analyzed_file, load_transcript_jsonl,
    load_transcript_jsonl_file, parse_time_ms,
};
use agy_fast::phase2::dashboard::{
    DashboardQueryFilter, DashboardSnapshot, ScanProgress, StageTimings, TranscriptStatus,
    build_dashboard_snapshot,
};
use serde_json::{Value, json};

fn snapshot(parent_model: &str, child_models: &[&str]) -> serde_json::Result<DashboardSnapshot> {
    let child_id = "aaaaaaaa-1111-4111-8111-aaaaaaaaaaaa";
    let parent = LoadedSession::new(vec![
        serde_json::from_value(json!({
            "step_index": 0, "type": "PLANNER_RESPONSE", "model": parent_model,
            "tool_calls": [{"name": "invoke_subagent", "args": {"TypeName": "\"child\""}}]
        }))?,
        serde_json::from_value(json!({
            "step_index": 1, "type": "GENERIC",
            "content": format!("Created the following subagent:\n{{\"conversationId\":\"{child_id}\"}}")
        }))?,
    ]);
    let child = LoadedSession::new(
        child_models
            .iter()
            .enumerate()
            .map(|(index, model)| {
                serde_json::from_value(json!({
                    "step_index": index, "type": "PLANNER_RESPONSE", "model": model
                }))
            })
            .collect::<serde_json::Result<_>>()?,
    );
    let sessions = [
        analyze_single_session(&parent, "CLI", "parent"),
        analyze_single_session(&child, "CLI", child_id),
    ];
    let snap = build_dashboard_snapshot(
        &[],
        true,
        "test",
        &sessions,
        &[],
        &DashboardQueryFilter::default(),
        StageTimings::default(),
        TranscriptStatus::Ready,
        ScanProgress::default(),
    );
    assert!(snap.conservation.ok);
    assert_eq!(snap.transcripts.subagent_inheritance.linked_spawns, 1);
    Ok(snap)
}

#[test]
fn missing_model_evidence_cannot_establish_a_match_or_change() -> serde_json::Result<()> {
    for (parent, child) in [
        ("unknown", "(unknown)"),
        ("", "model-low"),
        ("model-high", "unknown"),
    ] {
        let snap = snapshot(parent, &[child])?;
        let summary = snap.transcripts.subagent_inheritance;
        assert_eq!(summary.effort_downgraded_spawns, 0);
        let row = serde_json::to_value(&summary.patterns[0])?;
        assert_eq!(
            row.get("exactMatch"),
            Some(&Value::Null),
            "{parent} / {child}"
        );
    }
    Ok(())
}

#[test]
fn known_child_turns_take_precedence_over_missing_model_labels() -> serde_json::Result<()> {
    let snap = snapshot("model-high", &["(unknown)", "model-low", "unknown"])?;
    let summary = snap.transcripts.subagent_inheritance;
    assert_eq!(summary.patterns[0].child_primary_model, "model-low");
    assert_eq!(
        serde_json::to_value(&summary.patterns[0])?["exactMatch"],
        false
    );
    // A later known turn establishes the primary model, but cannot establish startup.
    assert_eq!(summary.patterns[0].child_start_model, None);
    assert_eq!(summary.patterns[0].effort_downgraded, None);
    assert_eq!(summary.effort_downgraded_spawns, 0);
    Ok(())
}

#[test]
fn case_variants_form_one_model_in_the_ledger_and_inheritance() -> serde_json::Result<()> {
    let snap = snapshot("Model-HIGH", &["MODEL-HIGH", "model-high", "A-low"])?;
    let summary = snap.transcripts.subagent_inheritance;
    assert_eq!(summary.effort_downgraded_spawns, 0);
    assert_eq!(summary.patterns[0].child_primary_model, "model-high");
    assert_eq!(
        serde_json::to_value(&summary.patterns[0])?["exactMatch"],
        true
    );
    assert_eq!(snap.transcripts.by_model.len(), 2);
    assert_eq!(
        snap.transcripts
            .by_model
            .iter()
            .find(|row| row.model == "model-high")
            .map(|row| (row.sessions, row.llm_turns)),
        Some((2, 3))
    );
    Ok(())
}

#[test]
fn startup_effort_is_independent_of_the_childs_later_model() -> serde_json::Result<()> {
    let high = "model-high";
    let low = "model-low";
    for (models, primary, downgraded) in [
        ([high, low, low], low, false),
        ([low, high, high], high, true),
    ] {
        let snap = snapshot(high, &models)?;
        let summary = snap.transcripts.subagent_inheritance;
        let row = &summary.patterns[0];
        assert_eq!(row.child_primary_model, primary);
        assert_eq!(row.exact_match, Some(primary == high));
        assert_eq!(summary.effort_downgraded_spawns, u64::from(downgraded));
        let json = serde_json::to_value(row)?;
        assert_eq!(json["effortDowngraded"], downgraded);
        assert_eq!(json["childStartModel"], models[0]);
    }
    Ok(())
}

#[test]
fn direct_analyzed_sessions_merge_case_variants_and_skip_unknown_placeholders() {
    let make_turn = |model: &str| TurnTokenRecord {
        ts_ms: Some(1_700_000_000_000),
        model: std::sync::Arc::from(model),
        input_tokens: 100,
        cache_read_tokens: 0,
        output_tokens: 20,
        estimated_thinking_tokens: 0,
        context_tokens: 100,
        agy_fast_calls: 0,
        agy_fast_logical_ops: 0,
        total_logical_ops: 1,
        cache_miss: false,
        agy_fast_tool_calls: [0; 5],
        mid_turn_model_switch: false,
    };
    let parent = AnalyzedSession {
        session_id: "parent-direct".to_owned(),
        surface: "CLI".to_owned(),
        kind: SessionKind::Main,
        uses_agy_fast: false,
        startup_model: Some("Gemini-high".to_owned()),
        bench: SessionBenchAccum {
            has_planner: true,
            llm_turns: 1,
            total_input_tokens: 100,
            total_output_tokens: 20,
            ..SessionBenchAccum::default()
        },
        model_benches: Vec::new(),
        turns: vec![make_turn("Gemini-high")],
        first_ts_ms: Some(1_700_000_000_000),
        last_ts_ms: Some(1_700_000_000_000),
        model_transitions: Vec::new(),
        spawns: vec![
            SubagentSpawnRecord {
                tool: "invoke_subagent".to_owned(),
                target: "worker".to_owned(),
                requested_model: Some("inherit".to_owned()),
                parent_active_model: "Gemini-High".to_owned(),
                child_session_id: "child-direct".to_owned(),
                parent_had_handoff_at_spawn: false,
                from_mid_turn_handoff: false,
                parent_max_effort_rank_at_spawn: Some(3),
            },
            SubagentSpawnRecord {
                tool: "invoke_subagent".to_owned(),
                target: "worker".to_owned(),
                requested_model: Some("inherit".to_owned()),
                parent_active_model: "GEMINI-HIGH".to_owned(),
                child_session_id: "child-direct".to_owned(),
                parent_had_handoff_at_spawn: false,
                from_mid_turn_handoff: false,
                parent_max_effort_rank_at_spawn: Some(3),
            },
        ],
    };
    let partial_bench = SessionBenchAccum {
        kind: SessionKind::Subagent,
        has_planner: true,
        llm_turns: 1,
        total_input_tokens: 100,
        total_output_tokens: 20,
        ..SessionBenchAccum::default()
    };
    let child = AnalyzedSession {
        session_id: "child-direct".to_owned(),
        surface: "CLI".to_owned(),
        kind: SessionKind::Subagent,
        uses_agy_fast: false,
        startup_model: Some("Gemini-High\x00".to_owned()),
        bench: SessionBenchAccum {
            kind: SessionKind::Subagent,
            has_planner: true,
            llm_turns: 9,
            total_input_tokens: 900,
            total_output_tokens: 180,
            ..SessionBenchAccum::default()
        },
        // Incomplete raw-keyed bench covering only 1 of 3 case/truncation-variant gemini-high turns.
        model_benches: vec![("Gemini-high".to_owned(), partial_bench)],
        turns: vec![
            make_turn("Gemini-High\x00"),
            make_turn("GEMINI-HIGH"),
            make_turn(&format!("gemini-high{}x", " ".repeat(120))),
            make_turn("Claude-low"),
            make_turn("unknown"),
            make_turn("\x07unknown"),
            make_turn("\x07  unknown  \x07"),
            make_turn(&format!("unknown{}x", " ".repeat(121))),
            make_turn(""),
        ],
        first_ts_ms: Some(1_700_000_000_000),
        last_ts_ms: Some(1_700_000_000_000),
        model_transitions: Vec::new(),
        spawns: Vec::new(),
    };
    let sessions = [parent, child];
    let snap = build_dashboard_snapshot(
        &[],
        true,
        "test",
        &sessions,
        &[],
        &DashboardQueryFilter::default(),
        StageTimings::default(),
        TranscriptStatus::Ready,
        ScanProgress::default(),
    );
    assert!(snap.conservation.ok && snap.conservation.drift_count == 0);
    let summary = &snap.transcripts.subagent_inheritance;
    assert_eq!(summary.linked_spawns, 2);
    assert_eq!(summary.effort_downgraded_spawns, 0);
    assert_eq!(summary.patterns.len(), 1);
    assert_eq!(summary.patterns[0].count, 2);
    assert_eq!(summary.patterns[0].parent_active_model, "gemini-high");
    assert_eq!(summary.patterns[0].child_primary_model, "gemini-high");
    assert_eq!(
        summary.patterns[0].child_start_model.as_deref(),
        Some("gemini-high")
    );
    assert_eq!(summary.patterns[0].exact_match, Some(true));
    assert_eq!(summary.patterns[0].effort_downgraded, Some(false));
    assert_eq!(
        snap.transcripts
            .by_model
            .iter()
            .find(|row| row.model == "gemini-high")
            .map(|row| (row.sessions, row.llm_turns)),
        Some((2, 4))
    );
    assert_eq!(
        snap.transcripts
            .by_model
            .iter()
            .find(|row| row.model == "(unknown)")
            .map(|row| (row.sessions, row.llm_turns)),
        Some((1, 5))
    );
    assert_eq!(
        snap.available_filters
            .models
            .iter()
            .filter(|m| m.eq_ignore_ascii_case("gemini-high"))
            .count(),
        1
    );
    let child_row = snap
        .transcripts
        .sessions
        .iter()
        .find(|row| row.session_id == "child-direct");
    assert_eq!(
        child_row.map(|row| row.models.clone()),
        Some(vec![
            "(unknown)".to_owned(),
            "claude-low".to_owned(),
            "gemini-high".to_owned(),
        ])
    );
    assert_eq!(
        child_row.map(|row| row.efforts.clone()),
        Some(vec![
            "high".to_owned(),
            "low".to_owned(),
            "unknown".to_owned()
        ])
    );

    // Filtering by canonical "(unknown)" or mixed-case "GEMINI-HIGH" must conserve totals
    // and bypass incomplete raw-keyed `model_benches` entries.
    for (filter_model, expected_turns) in [("(unknown)", 5u64), ("GEMINI-HIGH", 4u64)] {
        let filtered = build_dashboard_snapshot(
            &[],
            true,
            "test",
            &sessions,
            &[],
            &DashboardQueryFilter {
                model: Some(filter_model.to_owned()),
                ..DashboardQueryFilter::default()
            },
            StageTimings::default(),
            TranscriptStatus::Ready,
            ScanProgress::default(),
        );
        assert!(
            filtered.conservation.ok && filtered.conservation.drift_count == 0,
            "drift under model filter {filter_model}: {:?}",
            filtered.conservation
        );
        assert_eq!(
            filtered.transcripts.totals.llm_turns, expected_turns,
            "model filter {filter_model}"
        );
        assert_eq!(
            filtered.transcripts.metrics.llm_turns, expected_turns,
            "metrics.llm_turns under model filter {filter_model}"
        );
    }
}

#[test]
fn bounded_window_preserves_child_startup_model_across_dropped_first_turn()
-> Result<(), Box<dyn std::error::Error>> {
    let since_ms = parse_time_ms(Some("2026-12-20T10:00:00Z"));
    assert!(since_ms.is_some());
    let dir = tempfile::tempdir()?;
    let child_id = "dddddddd-4444-4444-8444-dddddddddddd";
    let parent_steps: Vec<TranscriptStep> = vec![
        serde_json::from_value(json!({
            "step_index": 0,
            "type": "PLANNER_RESPONSE",
            "model": "model-high",
            "created_at": "2026-12-20T10:01:00Z",
            "tool_calls": [{"name": "invoke_subagent", "args": {"TypeName": "\"child\""}}]
        }))?,
        serde_json::from_value(json!({
            "step_index": 1,
            "type": "GENERIC",
            "created_at": "2026-12-20T10:01:01Z",
            "content": format!("Created the following subagent:\n{{\"conversationId\":\"{child_id}\"}}")
        }))?,
    ];
    let parent_analyzed = analyze_single_session(
        &filter_steps_by_time(&parent_steps, since_ms, None),
        "CLI",
        "parent-windowed",
    );

    // Case 1: Child starts on model-high (untimestamped OR pre-window), then has in-window model-low.
    for first_turn in [
        json!({"step_index": 0, "type": "PLANNER_RESPONSE", "model": "model-high"}),
        json!({"step_index": 0, "type": "PLANNER_RESPONSE", "model": "model-high", "created_at": "2026-12-19T00:00:00Z"}),
    ] {
        let second_turn = json!({
            "step_index": 1,
            "type": "PLANNER_RESPONSE",
            "model": "model-low",
            "created_at": "2026-12-20T10:02:00Z"
        });
        let child_steps: Vec<TranscriptStep> = vec![
            serde_json::from_value(first_turn.clone())?,
            serde_json::from_value(second_turn.clone())?,
        ];

        // Path A: in-memory filter_steps_by_time
        let mem_child = analyze_single_session(
            &filter_steps_by_time(&child_steps, since_ms, None),
            "CLI",
            child_id,
        );
        assert_eq!(mem_child.turns.len(), 1);
        assert_eq!(mem_child.turns[0].model.as_ref(), "model-low");
        assert_eq!(mem_child.startup_model.as_deref(), Some("model-high"));

        // Path B: streaming load_single_analyzed_file from JSONL on disk
        let child_dir = dir
            .path()
            .join("brain")
            .join(child_id)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&child_dir)?;
        let tx_path = child_dir.join("transcript.jsonl");
        std::fs::write(&tx_path, format!("{first_turn}\n{second_turn}\n"))?;
        let AnalyzedFileOutcome::Session(file_child) =
            load_single_analyzed_file(&tx_path.to_string_lossy(), since_ms, None)
        else {
            return Err("expected windowed file child".into());
        };
        assert_eq!(file_child.turns.len(), 1);
        assert_eq!(file_child.turns[0].model.as_ref(), "model-low");
        assert_eq!(file_child.startup_model.as_deref(), Some("model-high"));

        for child in [mem_child, *file_child] {
            let sessions = [parent_analyzed.clone(), child];
            let snap = build_dashboard_snapshot(
                &[],
                true,
                "test",
                &sessions,
                &[],
                &DashboardQueryFilter::default(),
                StageTimings::default(),
                TranscriptStatus::Ready,
                ScanProgress::default(),
            );
            assert!(snap.conservation.ok && snap.conservation.drift_count == 0);
            let si = &snap.transcripts.subagent_inheritance;
            assert_eq!(si.linked_spawns, 1);
            assert_eq!(si.effort_downgraded_spawns, 0);
            assert_eq!(si.patterns[0].child_primary_model, "model-low");
            assert_eq!(
                si.patterns[0].child_start_model.as_deref(),
                Some("model-high")
            );
            assert_eq!(si.patterns[0].effort_downgraded, Some(false));
        }
    }

    // Case 2: Dropped first turn had unknown/missing model OR a malformed line preceded the first
    // parsed turn -> startup cannot be established and must stay None (never inferred from model-low).
    let unknown_tx = dir
        .path()
        .join("unknown-first")
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    if let Some(p) = unknown_tx.parent() {
        std::fs::create_dir_all(p)?;
    }
    let unknown_steps_jsonl = format!(
        "{}\n{}\n",
        json!({"step_index": 0, "type": "PLANNER_RESPONSE", "model": "(unknown)"}),
        json!({"step_index": 1, "type": "PLANNER_RESPONSE", "model": "model-low", "created_at": "2026-12-20T10:02:00Z"}),
    );
    let malformed_first_jsonl = format!(
        "{{not valid json\n{}\n",
        json!({"step_index": 1, "type": "PLANNER_RESPONSE", "model": "model-low", "created_at": "2026-12-20T10:02:00Z"}),
    );
    for raw_jsonl in [unknown_steps_jsonl, malformed_first_jsonl] {
        std::fs::write(&unknown_tx, raw_jsonl)?;
        let AnalyzedFileOutcome::Session(mut child) =
            load_single_analyzed_file(&unknown_tx.to_string_lossy(), since_ms, None)
        else {
            return Err("expected child session".into());
        };
        child.session_id = child_id.to_owned();
        assert_eq!(child.startup_model, None);
        let sessions = [parent_analyzed.clone(), *child];
        let snap = build_dashboard_snapshot(
            &[],
            true,
            "test",
            &sessions,
            &[],
            &DashboardQueryFilter::default(),
            StageTimings::default(),
            TranscriptStatus::Ready,
            ScanProgress::default(),
        );
        let si = &snap.transcripts.subagent_inheritance;
        assert_eq!(si.effort_downgraded_spawns, 0);
        assert_eq!(si.patterns[0].child_start_model, None);
        assert_eq!(si.patterns[0].effort_downgraded, None);
    }

    Ok(())
}

#[test]
fn canonical_model_benches_preserve_tool_metrics_across_control_char_aliases()
-> serde_json::Result<()> {
    let loaded = LoadedSession::new(vec![
        serde_json::from_value(json!({
            "step_index": 0,
            "type": "PLANNER_RESPONSE",
            "model": "gemini-high",
            "input_tokens": 100,
            "output_tokens": 20,
            "tool_calls": [{"name": "read_file", "args": {"Path": "a.rs"}}]
        }))?,
        serde_json::from_value(json!({
            "step_index": 1,
            "type": "PLANNER_RESPONSE",
            "model": "gemini-high\u{0000}",
            "input_tokens": 200,
            "output_tokens": 30,
            "tool_calls": [{"name": "read_file", "args": {"Path": "b.rs"}}]
        }))?,
        serde_json::from_value(json!({
            "step_index": 2,
            "type": "PLANNER_RESPONSE",
            "model": "claude-low",
            "input_tokens": 300,
            "output_tokens": 40,
            "tool_calls": [{"name": "read_file", "args": {"Path": "c.rs"}}]
        }))?,
    ]);
    let analyzed = analyze_single_session(&loaded, "CLI", "alias-bench-session");
    assert_eq!(analyzed.model_benches.len(), 2);

    let sessions = [analyzed];
    let filtered = build_dashboard_snapshot(
        &[],
        true,
        "test",
        &sessions,
        &[],
        &DashboardQueryFilter {
            model: Some("gemini-high".to_owned()),
            ..DashboardQueryFilter::default()
        },
        StageTimings::default(),
        TranscriptStatus::Ready,
        ScanProgress::default(),
    );
    assert!(filtered.conservation.ok && filtered.conservation.drift_count == 0);
    assert_eq!(filtered.transcripts.metrics.llm_turns, 2);
    assert_eq!(filtered.transcripts.metrics.tool_turns, 2);
    assert_eq!(filtered.transcripts.metrics.total_tool_calls, 2);
    assert_eq!(filtered.transcripts.totals.input_tokens, 300);
    assert_eq!(filtered.transcripts.totals.output_tokens, 50);
    Ok(())
}

#[test]
fn public_transcript_loaders_preserve_startup_uncertainty_on_malformed_and_invalid_utf8()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let planner_low = json!({
        "step_index": 1,
        "type": "PLANNER_RESPONSE",
        "model": "model-low",
        "created_at": "2026-12-20T10:02:00Z",
        "input_tokens": 100,
        "output_tokens": 20
    })
    .to_string();
    let planner_high = json!({
        "step_index": 0,
        "type": "PLANNER_RESPONSE",
        "model": "model-high",
        "created_at": "2026-12-20T10:01:00Z",
        "input_tokens": 100,
        "output_tokens": 20
    })
    .to_string();
    let since_ms = parse_time_ms(Some("2026-12-20T10:01:30Z"));

    // String loader: malformed leading line keeps startup_model unset even across time filtering.
    let malformed_str = format!("{{not valid json\n{planner_low}\n");
    let loaded_str = load_transcript_jsonl(&malformed_str);
    assert_eq!(loaded_str.steps.len(), 1);
    assert_eq!(loaded_str.identity.startup_model, None);
    assert_eq!(
        loaded_str
            .filter_by_time(since_ms, None)
            .identity
            .startup_model,
        None
    );
    assert_eq!(
        analyze_single_session(&loaded_str, "CLI", "str-malformed").startup_model,
        None
    );

    // String loader: malformed line AFTER the first PLANNER_RESPONSE preserves startup_model.
    let trailing_malformed = format!("{planner_high}\n{{not valid json\n{planner_low}\n");
    let loaded_ok = load_transcript_jsonl(&trailing_malformed);
    assert_eq!(
        loaded_ok.identity.startup_model.as_deref(),
        Some("model-high")
    );
    assert_eq!(
        loaded_ok
            .filter_by_time(since_ms, None)
            .identity
            .startup_model
            .as_deref(),
        Some("model-high")
    );

    // File loader: leading invalid UTF-8 or malformed JSON matches streaming loader (None).
    let invalid_utf8_path = dir.path().join("invalid-utf8-first.jsonl");
    let mut raw_bytes = b"\xff\xfeinvalid-utf8\n".to_vec();
    raw_bytes.extend_from_slice(planner_low.as_bytes());
    raw_bytes.push(b'\n');
    std::fs::write(&invalid_utf8_path, raw_bytes)?;

    let malformed_file_path = dir.path().join("malformed-first.jsonl");
    std::fs::write(&malformed_file_path, &malformed_str)?;

    for path in [&invalid_utf8_path, &malformed_file_path] {
        let loaded_file = load_transcript_jsonl_file(path)?;
        assert_eq!(loaded_file.steps.len(), 1);
        assert_eq!(loaded_file.identity.startup_model, None);
        let analyzed_file = analyze_single_session(&loaded_file, "CLI", "file-case");
        let AnalyzedFileOutcome::Session(streamed) =
            load_single_analyzed_file(&path.to_string_lossy(), None, None)
        else {
            return Err("expected streamed session".into());
        };
        assert_eq!(analyzed_file.startup_model, None);
        assert_eq!(streamed.startup_model, None);
    }

    // File loader: invalid UTF-8 AFTER the first PLANNER_RESPONSE keeps startup_model.
    let trailing_utf8_path = dir.path().join("trailing-invalid-utf8.jsonl");
    let mut ok_bytes = planner_high.into_bytes();
    ok_bytes.extend_from_slice(b"\n\xff\xfeinvalid-utf8\n");
    ok_bytes.extend_from_slice(planner_low.as_bytes());
    ok_bytes.push(b'\n');
    std::fs::write(&trailing_utf8_path, ok_bytes)?;

    let loaded_trailing = load_transcript_jsonl_file(&trailing_utf8_path)?;
    assert_eq!(
        loaded_trailing.identity.startup_model.as_deref(),
        Some("model-high")
    );
    let AnalyzedFileOutcome::Session(streamed_trailing) =
        load_single_analyzed_file(&trailing_utf8_path.to_string_lossy(), None, None)
    else {
        return Err("expected streamed trailing session".into());
    };
    assert_eq!(
        streamed_trailing.startup_model.as_deref(),
        Some("model-high")
    );

    Ok(())
}
