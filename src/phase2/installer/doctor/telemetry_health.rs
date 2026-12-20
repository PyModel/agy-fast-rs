//! Local telemetry health snapshot for `doctor --json` and `status`.

use serde_json::{Value, json};

use crate::utils::telemetry::{
    dropped_event_count, is_telemetry_enabled, read_events, resolve_telemetry_paths,
};

const TELEMETRY_DOCTOR_WINDOW_MS: u64 = 24 * 60 * 60 * 1_000;

/// Inspect local telemetry health without mutating state or leaking live developer
/// data into isolated unit tests where telemetry defaults off.
#[must_use]
pub fn inspect_telemetry_status(now_ms: u64) -> Value {
    let enabled = is_telemetry_enabled(None);
    let paths = resolve_telemetry_paths(None);
    let dir_val = paths.as_ref().map_or(Value::Null, |p| {
        Value::String(p.telemetry_dir.to_string_lossy().into_owned())
    });
    let dropped_events = dropped_event_count();

    if !enabled {
        return json!({
            "enabled": false,
            "dir": dir_val,
            "storageBytes": 0,
            "calls": 0,
            "recentErrors": 0,
            "errorRate": 0.0,
            "droppedEvents": dropped_events,
            "corruptLines": 0,
        });
    }

    let since_ms = now_ms.saturating_sub(TELEMETRY_DOCTOR_WINDOW_MS);
    let mut storage_bytes = 0u64;
    let mut calls = 0u64;
    let mut recent_errors = 0u64;
    let mut corrupt_lines = 0u64;

    if let Some(ref p) = paths {
        if let Ok(entries) = std::fs::read_dir(&p.telemetry_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with("telemetry")
                    && name_str.ends_with(".ndjson")
                    && let Ok(meta) = std::fs::symlink_metadata(entry.path())
                    && !meta.file_type().is_symlink()
                    && meta.is_file()
                {
                    storage_bytes = storage_bytes.saturating_add(meta.len());
                }
            }
        }
        let read_res = read_events(p);
        let recent_events: Vec<_> = read_res
            .events
            .iter()
            .filter(|e| e.ts_ms >= since_ms)
            .collect();
        calls = u64::try_from(recent_events.len()).unwrap_or(u64::MAX);
        recent_errors =
            u64::try_from(recent_events.iter().filter(|e| !e.ok).count()).unwrap_or(u64::MAX);
        corrupt_lines = u64::try_from(read_res.corrupt_lines).unwrap_or(u64::MAX);
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "bounded 24h error-rate ratio for doctor display"
    )]
    let error_rate = if calls == 0 {
        0.0
    } else {
        ((recent_errors as f64 / calls as f64) * 10_000.0).round() / 10_000.0
    };

    json!({
        "enabled": true,
        "dir": dir_val,
        "storageBytes": storage_bytes,
        "calls": calls,
        "recentErrors": recent_errors,
        "errorRate": error_rate,
        "droppedEvents": dropped_events,
        "corruptLines": corrupt_lines,
    })
}
