//! Distinguish direct evidence, hook observations, session scope and transport-level health.
use agy_fast::phase2::telemetry::{
    SourceEvents, TelemetryFilter, TelemetrySource, aggregate_events, cli::format_summary_markdown,
    merge_source_events,
};
use agy_fast::utils::telemetry::{
    HookOutcome, ReadEventsResult, TELEMETRY_SCHEMA_VERSION, TelemetryEvent, TelemetryPaths,
    TelemetrySurface,
};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn pair() -> serde_json::Result<ReadEventsResult> {
    let call: TelemetryEvent = serde_json::from_value(json!({
        "v":TELEMETRY_SCHEMA_VERSION,"ts_ms":10,"surface":"mcp","tool":"batch_search",
        "ok":true,"total_us":7,"ws":"ws:0123456789ab","session_key":"aabbccddeeff0011",
        "root_session_key":"0123456789abcdef","request_key":"0123456789abcdef0123456789abcdef"
    }))?;
    let mut hook = call.clone();
    hook.tool = "hook_attribution".into();
    hook.surface = TelemetrySurface::Hook;
    hook.observed_tool = Some(call.tool.clone());
    hook.observed_surface = Some(call.surface);
    hook.observed_outcome = Some(HookOutcome::Success);
    Ok(ReadEventsResult {
        events: vec![call],
        hook_attributions: vec![hook],
        ..ReadEventsResult::default()
    })
}

#[test]
fn accept_only_unique_explicit_matches_in_one_store() -> TestResult {
    let read = pair()?;
    let filter = TelemetryFilter {
        since_ms: Some(5),
        ..TelemetryFilter::default()
    };
    let matches = |data: &ReadEventsResult| {
        aggregate_events(data, &filter)
            .attribution
            .session_health
            .matched_requests
    };
    assert_eq!(matches(&read), 1);
    for mutate in [
        |ev: &mut TelemetryEvent| ev.observed_surface = Some(TelemetrySurface::Cli),
        |ev: &mut TelemetryEvent| ev.observed_tool = Some("read_slices".into()),
        |ev: &mut TelemetryEvent| ev.root_session_key = Some("aaaaaaaaaaaaaaaa".into()),
        |ev: &mut TelemetryEvent| ev.session_key = Some("bbbbbbbbbbbbbbbb".into()),
        |ev: &mut TelemetryEvent| ev.request_key = None,
        |ev: &mut TelemetryEvent| ev.session_key = None,
    ] {
        let mut mismatch = read.clone();
        mutate(&mut mismatch.hook_attributions[0]);
        assert_eq!(matches(&mismatch), 0);
    }
    let mut duplicate = read.clone();
    let mut earlier = read.events[0].clone();
    earlier.ts_ms = 1;
    duplicate.events.push(earlier);
    assert_eq!(matches(&duplicate), 0);
    let mut duplicate = read.clone();
    duplicate
        .hook_attributions
        .push(read.hook_attributions[0].clone());
    assert_eq!(matches(&duplicate), 0);
    let home = tempfile::tempdir()?;
    let store = |id: &str, read| SourceEvents {
        source: TelemetrySource {
            label: id.to_owned(),
            paths: TelemetryPaths {
                cache_dir: home.path().to_owned(),
                telemetry_dir: home.path().join(id),
                strict_dirs: vec![],
            },
        },
        read,
    };
    let mut direct = read.clone();
    direct.hook_attributions.clear();
    let mut marker = read;
    marker.events.clear();
    let merged = merge_source_events(&[store("a", direct), store("b", marker)]);
    assert_eq!(matches(&merged), 0);
    Ok(())
}

#[test]
fn side_observations_never_change_call_totals_or_guess_sessions() -> TestResult {
    let mut read = pair()?;
    let mut startup = read.events[0].clone();
    startup.tool = "session_start".into();
    startup.surface = TelemetrySurface::Hook;
    startup.session_key.clone_from(&startup.root_session_key);
    startup.request_key = None;
    read.events.push(startup);
    let mut failed = read.events[0].clone();
    failed.ok = false;
    failed.request_key = None;
    failed.session_key = None;
    failed.root_session_key = None;
    failed.checks_failed = 2;
    read.events.push(failed);
    for outcome in [Some(HookOutcome::Failed), None, Some(HookOutcome::Unknown)] {
        let mut marker = read.hook_attributions[0].clone();
        marker.observed_outcome = outcome;
        marker.ok = outcome.is_none();
        marker.request_key = None;
        read.hook_attributions.push(marker);
    }
    let summary = aggregate_events(
        &read,
        &TelemetryFilter {
            surface: Some(TelemetrySurface::Mcp),
            ..TelemetryFilter::default()
        },
    );
    assert_eq!(summary.calls, 2);
    assert_eq!(summary.errors, 1);
    let h = &summary.attribution.session_health;
    assert_eq!((h.hook_success, h.hook_failed, h.hook_unknown), (1, 1, 2));
    assert_eq!(
        (
            h.matched_requests,
            h.unmatched_calls,
            h.unmatched_observations
        ),
        (1, 1, 3)
    );
    assert_eq!(
        (h.failed_checks, h.check_failure_calls, h.other_tool_errors),
        (2, 1, 0)
    );
    assert_eq!(
        (h.tool_calls, h.calls_with_session, h.calls_with_root),
        (2, 1, 1)
    );
    assert_eq!(
        (h.sessions, h.children, h.roots, h.roots_with_start),
        (1, 1, 1, 1)
    );
    assert_eq!(summary.attribution.hook_session_correlated_calls, 3);
    read.events[1].ts_ms = 11;
    let historical = aggregate_events(
        &read,
        &TelemetryFilter {
            until_ms: Some(10),
            ..TelemetryFilter::default()
        },
    );
    assert_eq!(historical.attribution.session_health.roots_with_start, 0);
    read.events.truncate(1);
    read.hook_attributions.clear();
    let summary = aggregate_events(&read, &TelemetryFilter::default());
    assert_eq!(summary.attribution.session_health.roots_with_start, 0);
    let markdown = format_summary_markdown(&summary, true, "store", &[], &[]);
    assert!(markdown.contains("1 session-correlated"));
    assert!(!markdown.contains("aabbccddeeff0011"));
    Ok(())
}
