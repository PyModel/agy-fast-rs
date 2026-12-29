//! Integration tests for diagnostic summary extraction and compression-ratio usability gating.

use std::sync::Arc;

use agy_fast::phase2::telemetry::{TelemetryFilter, aggregate_events};
use agy_fast::utils::telemetry::{
    CallStats, ReadEventsResult, TELEMETRY_SCHEMA_VERSION, TelemetryEvent, TelemetrySurface,
    build_event, record_raw_bytes, sanitize_diagnostic_summary, with_sync_call_stats,
};

fn assert_approx(actual: f64, expected: f64, label: &str) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "{label}: expected {expected}, got {actual}"
    );
}

fn make_event(
    tool: &str,
    ok: bool,
    rollback_triggered: bool,
    checks_failed: u32,
    raw_bytes: u64,
    emitted_bytes: u64,
    tokens_saved: u64,
) -> TelemetryEvent {
    let mut ev = TelemetryEvent::gap_marker("ws:aabbccddeeff".to_owned(), 0);
    ev.v = TELEMETRY_SCHEMA_VERSION;
    ev.ts_ms = 1_797_700_000_000;
    ev.surface = TelemetrySurface::Mcp;
    ev.tool = tool.to_owned();
    ev.ok = ok;
    ev.rollback_triggered = rollback_triggered;
    ev.checks_failed = checks_failed;
    ev.raw_bytes = raw_bytes;
    ev.emitted_bytes = emitted_bytes;
    ev.tokens_saved = tokens_saved;
    ev
}

fn make_read(events: Vec<TelemetryEvent>) -> ReadEventsResult {
    ReadEventsResult {
        events,
        gap_markers: Vec::new(),
        hook_attributions: Vec::new(),
        corrupt_lines: 0,
        unsupported_lines: 0,
        files_read: 1,
        read_errors: 0,
        total_bytes: 0,
    }
}

#[test]
fn sanitize_diagnostic_summary_extracts_real_failure_and_is_idempotent() {
    let cases = [
        (
            "## Query 1 [regex] secret_pattern (in file.rs)\nERROR: invalid regex syntax in query",
            "ERROR: invalid regex syntax in query",
            &["secret_pattern", "## Query"][..],
        ),
        (
            "## Query 2 [regex] another_secret_pattern:\nError: regex timed out",
            "Error: regex timed out",
            &["another_secret_pattern", "## Query"][..],
        ),
        (
            "## Skeleton: src/missing.rs\nERROR: File not found: src/missing.rs",
            "ERROR: File not found: src/missing.rs",
            &["## Skeleton:"][..],
        ),
        (
            "## Symbols: src/lib.rs\nERROR: cannot parse file",
            "ERROR: cannot parse file",
            &["## Symbols:"][..],
        ),
        (
            "## Symbols: src/lib.rs\n--- Symbol 'Foo' NOT FOUND ---\nAvailable symbols: Bar, Baz",
            "--- Symbol 'Foo' NOT FOUND ---",
            &["## Symbols:", "Available symbols:"][..],
        ),
        (
            "Checks: 0/2 passed, 2 failed (wall: 42ms)\n## [PASS] clippy (10ms)\n## [FAIL (exit 101)] cargo test (42ms)\ndetails",
            "Checks: 0/2 passed, 2 failed (wall: 42ms) | ## [FAIL (exit 101)] cargo test (42ms)",
            &["## [PASS]", "details"][..],
        ),
        (
            "Checks: 0/1 passed, 1 failed (wall: 5000ms)\n## [TIMEOUT] npm test (5000ms)",
            "Checks: 0/1 passed, 1 failed (wall: 5000ms) | ## [TIMEOUT] npm test (5000ms)",
            &[][..],
        ),
        (
            "Checks: 0/1 passed, 1 error (wall: 12ms)\n## [ERROR] missing binary (12ms)",
            "Checks: 0/1 passed, 1 error (wall: 12ms) | ## [ERROR] missing binary (12ms)",
            &[][..],
        ),
        (
            "Checks: 0/1 passed, 1 failed (wall: 12ms)\nERROR: command cwd does not exist",
            "Checks: 0/1 passed, 1 failed (wall: 12ms) | ERROR: command cwd does not exist",
            &[][..],
        ),
        (
            "Checks: 0/1 passed, 1 failed (wall: 12ms)\nError: invalid check config",
            "Checks: 0/1 passed, 1 failed (wall: 12ms) | Error: invalid check config",
            &[][..],
        ),
        (
            "Atomic edit aborted (0 files modified):\n- src/lib.rs hunk #1: target not found\nApplied:\n- src/other.rs",
            "Atomic edit aborted (0 files modified): - src/lib.rs hunk #1: target not found",
            &["Applied:", "src/other.rs"][..],
        ),
        (
            "## Query 1 [regex] fallback_query\nNo matches found",
            "## Query 1 [regex] fallback_query",
            &["No matches found"][..],
        ),
        (
            "## Query 1 [regex] guarded_query\nExample:\nERROR: ignored after example",
            "## Query 1 [regex] guarded_query",
            &["ignored after example"][..],
        ),
        (
            "## Query 1 [regex] closest_query\nClosest match near line 10:\nERROR: ignored after snippet",
            "## Query 1 [regex] closest_query",
            &["ignored after snippet"][..],
        ),
        (
            "## Query 1 [regex] applied_query\nApplied:\nERROR: ignored after applied",
            "## Query 1 [regex] applied_query",
            &["ignored after applied"][..],
        ),
        (
            "Checks: 0/1 passed, 1 failed (wall: 12ms)\nExample:\nERROR: ignored after example",
            "Checks: 0/1 passed, 1 failed (wall: 12ms)",
            &["ignored after example"][..],
        ),
        (
            "Checks: 0/1 passed, 1 failed (wall: 12ms)\nClosest match near line 4:\n## [FAIL (exit 1)] ignored (1ms)",
            "Checks: 0/1 passed, 1 failed (wall: 12ms)",
            &["ignored"][..],
        ),
    ];

    for (raw, expected, forbidden) in cases {
        let once = sanitize_diagnostic_summary(raw);
        assert_eq!(once, expected, "raw={raw:?}");
        for needle in forbidden {
            assert!(
                !once.contains(needle),
                "unexpected {needle:?} leaked in {once:?} for raw={raw:?}"
            );
        }
        let twice = sanitize_diagnostic_summary(&once);
        assert_eq!(twice, once, "not idempotent for raw={raw:?}");
    }
}

#[test]
fn failed_and_rolled_back_events_do_not_inflate_compression_ratio()
-> Result<(), Box<dyn std::error::Error>> {
    let work = tempfile::tempdir()?;
    let stats = Arc::new(CallStats::default());
    let failed_raw = with_sync_call_stats(Some(Arc::clone(&stats)), || {
        record_raw_bytes(50_000);
        build_event(
            TelemetrySurface::Mcp,
            "batch_search",
            work.path(),
            100,
            1,
            50,
            500,
            "## Query 1 [regex] secret_pattern\nERROR: invalid regex syntax",
            true,
            &stats,
        )
    });
    assert!(!failed_raw.ok);
    assert_eq!(failed_raw.checks_failed, 0);
    assert_eq!(failed_raw.raw_bytes, 50_000);
    assert_eq!(failed_raw.emitted_bytes, 500);
    assert_eq!(failed_raw.tokens_saved, 0);
    let summary_text = failed_raw
        .error_summary
        .as_deref()
        .ok_or("missing error_summary")?;
    assert_eq!(summary_text, "ERROR: invalid regex syntax");
    assert!(!summary_text.contains("secret_pattern"));

    let failed_summary =
        aggregate_events(&make_read(vec![failed_raw]), &TelemetryFilter::default());
    assert_approx(
        failed_summary.overall_compression_ratio,
        1.0,
        "failed overall",
    );
    assert_eq!(failed_summary.tokens_saved, 0);
    let failed_tool = failed_summary
        .by_tool
        .first()
        .ok_or("missing batch_search stats")?;
    assert_approx(failed_tool.compression_ratio, 1.0, "failed tool");
    assert_eq!(failed_tool.raw_bytes, 50_000);
    assert_eq!(failed_tool.emitted_bytes, 500);
    assert_eq!(failed_tool.tokens_saved, 0);

    let rolled_back = make_event("apply_edits", true, true, 0, 40_000, 400, 0);
    let rb_summary = aggregate_events(&make_read(vec![rolled_back]), &TelemetryFilter::default());
    assert_approx(
        rb_summary.overall_compression_ratio,
        1.0,
        "rollback overall",
    );
    let rb_tool = rb_summary
        .by_tool
        .first()
        .ok_or("missing apply_edits stats")?;
    assert_approx(rb_tool.compression_ratio, 1.0, "rollback tool");
    assert_eq!(rb_tool.raw_bytes, 40_000);
    assert_eq!(rb_tool.emitted_bytes, 400);

    Ok(())
}

#[test]
fn mixed_events_and_non_rolled_back_check_failures_credit_only_usable_raw_bytes()
-> Result<(), Box<dyn std::error::Error>> {
    let usable_ok = make_event("batch_search", true, false, 0, 10_000, 500, 2_375);
    let failed = make_event("batch_search", false, false, 0, 50_000, 500, 0);
    let checks_fail_usable = make_event("run_checks", false, false, 2, 8_000, 400, 1_900);
    let checks_fail_rolled_back = make_event("run_checks", false, true, 2, 20_000, 400, 0);

    let summary = aggregate_events(
        &make_read(vec![
            usable_ok,
            failed,
            checks_fail_usable,
            checks_fail_rolled_back,
        ]),
        &TelemetryFilter::default(),
    );

    // batch_search: usable_raw = 10_000 + 500 = 10_500, emitted = 1_000 -> 10.5
    let search = summary
        .by_tool
        .iter()
        .find(|t| t.tool == "batch_search")
        .ok_or("missing batch_search stats")?;
    assert_eq!(search.raw_bytes, 60_000);
    assert_eq!(search.emitted_bytes, 1_000);
    assert_approx(search.compression_ratio, 10.5, "batch_search ratio");

    // run_checks: usable_raw = 8_000 + 400 = 8_400, emitted = 800 -> 10.5
    let checks = summary
        .by_tool
        .iter()
        .find(|t| t.tool == "run_checks")
        .ok_or("missing run_checks stats")?;
    assert_eq!(checks.raw_bytes, 28_000);
    assert_eq!(checks.emitted_bytes, 800);
    assert_approx(checks.compression_ratio, 10.5, "run_checks ratio");

    // overall: usable_raw = 18_900, emitted = 1_800 -> 10.5
    assert_approx(summary.overall_compression_ratio, 10.5, "overall ratio");
    assert_eq!(summary.tokens_saved, 2_375 + 1_900);

    // Zero emitted bytes still returns 1.0 without dividing by zero.
    let zero_emitted = make_event("batch_search", true, false, 0, 1_000, 0, 250);
    let zero_summary =
        aggregate_events(&make_read(vec![zero_emitted]), &TelemetryFilter::default());
    assert_approx(
        zero_summary.overall_compression_ratio,
        1.0,
        "zero emitted overall",
    );
    assert_approx(
        zero_summary
            .by_tool
            .first()
            .ok_or("missing zero-emitted tool")?
            .compression_ratio,
        1.0,
        "zero emitted tool",
    );

    Ok(())
}
