//! Model evidence in dashboard subagent inheritance patterns.

use agy_fast::phase2::benchmark::{
    AnalyzedSession, LoadedSession, SessionBenchAccum, SessionKind, SubagentSpawnRecord,
    TurnTokenRecord, analyze_single_session,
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
        model: model.to_owned(),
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
