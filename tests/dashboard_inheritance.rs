//! Model evidence in dashboard subagent inheritance patterns.

use agy_fast::phase2::benchmark::{LoadedSession, analyze_single_session};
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
