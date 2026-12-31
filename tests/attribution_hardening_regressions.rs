//! Regression tests for attribution edge cases:
//! - ID-less multi-spawn turns where an earlier spawn fails and a later spawn succeeds
//! - Unknown model placeholders excluded from model transitions
//! - Causal spawn-time effort downgrade and handoff-only executor inheritance
//! - Ambiguous duplicate child display IDs remain unlinked
//! - Unexecuted conditional CLI branches in `routing-hook` emit zero `hook_attribution` markers

#![forbid(unsafe_code)]

use std::path::Path;

use agy_fast::utils::telemetry::TelemetryPaths;

#[path = "attribution_hardening_regressions/routing_hook_shell_filtering.rs"]
mod routing_hook_shell_filtering;
#[path = "attribution_hardening_regressions/spawn_and_model_transitions.rs"]
mod spawn_and_model_transitions;
#[path = "attribution_hardening_regressions/telemetry_streams.rs"]
mod telemetry_streams;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn make_paths(dir: &Path) -> TelemetryPaths {
    let telem = dir.join("telemetry");
    TelemetryPaths {
        cache_dir: dir.to_path_buf(),
        strict_dirs: vec![dir.to_path_buf(), telem.clone()],
        telemetry_dir: telem,
    }
}
