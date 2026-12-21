# Telemetry, CLI Invocation, and Host-Routing Robustness

Branch: `fix/telemetry-cli-robustness` (base: `origin/main`, `8dbae82`).

## Acceptance Criteria

- [x] `A1` `--cli` telemetry records actual `batch_size` / `round_trips_saved`, effective `--cwd` / JSON `cwd` workspace hash, `wire_clamped` on truncated output, and real error classification/summary instead of `"exit code 1"`; `--cli <cmd> --help` does not emit a fake tool event.
- [x] `A2` `--cli` flag parser accepts MCP camelCase parameter aliases (`--contextLines`, `--maxResults`, `--outputMode`, `--sortBy`, `--fileType`, `--globFilter`, `--ignoreCase`, `--maxChars`, `--failFast`, `--timeoutSec`, `--bestEffort`, `--dryRun`, `--replaceAll`, `--startLine`, `--endLine`, `--verifyTimeoutSec`, `--maxVerifyChars`) including inline `=` forms.
- [x] `A3` `aggregate_events` excludes `TelemetrySurface::Hook` from `wire_clamped_total` so 1.5 KB `session_start` snapshot cuts do not falsely trip `telemetry-wire-clamp-no-spill` while keeping per-event `ev.wire_clamped` intact.
- [x] `A4` `evaluate_telemetry_decisions_with_context` gives `apply_edits` an edit-appropriate rationale for `telemetry-slow-apply_edits` instead of search-walk advice.
- [x] `A5` `host_compat` recognizes `antigravity-acp` as `HostSurface::Acp` (both via `transcript_path`/`artifact_directory_path` and via `ANTIGRAVITY_APP_DATA_DIR` even when `ANTIGRAVITY_LS_VERSION=cli-1.6.1`), `resolve_swarm_cli_command` avoids bare `agy-fast-mcp --cli` when `PATH` shadows the installed plugin binary with a different binary, and `agy_cli` falls back to `$HOME/.local/bin/agy` on Unix when `agy` is absent from non-login `PATH`.
- [x] `A6` Regression tests prove all new invariants (`tests/telemetry_cli_robustness.rs`), `tests/telemetry_accounting_regressions.rs` clears inherited host-compat env vars, and full gate `./scripts/check.sh` + release build pass.
- [x] `A7` Safe live local plugin optimizations applied (`--edits-format string`, `--bin-shim`) and verified with `agy-fast doctor` + `agy-fast telemetry --days 1`.

## Verification Evidence

- Rebased onto `origin/main` (`8dbae82`) and verified with `./scripts/check.sh` and `cargo build --release --locked --bin agy-fast-mcp`.
