use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, CallStats, EventAttribution, HOOK_ATTRIBUTION_SEGMENT_NAME,
    RotationPolicy, TelemetryEvent, TelemetrySurface, append_hook_attribution_strict,
    append_line_strict, build_event, is_telemetry_segment_name, prune_telemetry, read_events,
    serialize_event_bounded,
};

use super::{TestResult, make_paths};

#[test]
fn attribution_streams_reject_misplaced_records_and_only_prune_current_files() -> TestResult {
    let dir = tempfile::tempdir()?;
    let paths = make_paths(dir.path());
    let default_policy = RotationPolicy::default();
    for name in [
        ACTIVE_SEGMENT_NAME,
        HOOK_ATTRIBUTION_SEGMENT_NAME,
        "events.1700000000.abcdef.jsonl",
        "hook-attributions.1700000000.abcdef.jsonl",
    ] {
        assert!(is_telemetry_segment_name(name), "{name}");
    }
    for non_segment in [".rotate.lock", ".rotate-hook-attr.lock"] {
        assert!(!is_telemetry_segment_name(non_segment), "{non_segment}");
    }
    let ignored = [
        "notes.txt",
        "events.jsonl.bak",
        "hook-attributions.jsonl.bak",
    ];
    let normal = build_event(
        TelemetrySurface::Mcp,
        "batch_search",
        dir.path(),
        500,
        1,
        10,
        20,
        "ok",
        false,
        &CallStats::default(),
    );
    let normal_line = serialize_event_bounded(&normal).ok_or("serialize normal")?;
    assert!(append_line_strict(&paths, &normal_line, default_policy));

    for name in ignored {
        assert!(!is_telemetry_segment_name(name), "{name}");
        std::fs::write(paths.telemetry_dir.join(name), &normal_line)?;
    }

    let marker = TelemetryEvent::hook_attribution(
        dir.path(),
        "quick_outline",
        TelemetrySurface::Mcp,
        &EventAttribution {
            model: Some("gemini-4-hydrogen-high".to_owned()),
            ..EventAttribution::default()
        },
    );
    let line = serialize_event_bounded(&marker).ok_or("serialize marker")?;
    let small_policy = RotationPolicy {
        max_segment_bytes: u64::try_from(line.len())?,
        max_segments: 4,
        max_age_ms: 86_400_000,
    };
    for _ in 0..3 {
        assert!(append_hook_attribution_strict(&paths, &line, small_policy));
    }
    let rotated = std::fs::read_dir(&paths.telemetry_dir)?
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name != HOOK_ATTRIBUTION_SEGMENT_NAME
                && name.starts_with("hook-attributions.")
                && is_telemetry_segment_name(&name)
        })
        .count();
    assert_eq!(rotated, 3);

    assert!(append_line_strict(&paths, &line, default_policy));
    assert!(append_hook_attribution_strict(
        &paths,
        &normal_line,
        default_policy
    ));
    let read = read_events(&paths);
    assert_eq!(read.read_errors, 0);
    assert_eq!(read.corrupt_lines, 2);
    assert_eq!(read.events, [normal]);
    assert_eq!(read.hook_attributions, vec![marker; 3]);

    let pruned = prune_telemetry(&paths, None, true);
    assert_eq!(pruned.remaining_files, 0);
    assert_eq!(pruned.removed_files, 5);
    let after_prune = read_events(&paths);
    assert_eq!(after_prune.files_read, 0);
    assert_eq!(after_prune.events.len(), 0);
    assert_eq!(after_prune.hook_attributions.len(), 0);
    for name in ignored {
        assert_eq!(
            std::fs::read_to_string(paths.telemetry_dir.join(name))?,
            normal_line
        );
    }
    Ok(())
}
