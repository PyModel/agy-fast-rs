# Telemetry, CLI Invocation, and Host-Routing Robustness

Branch: `fix/telemetry-cli-robustness` (merged `origin/main` `abd6d6a`).

## Acceptance Criteria

- [x] `A1` `--cli` telemetry records actual `batch_size` / `round_trips_saved`, effective `--cwd` / JSON `cwd` workspace hash (including pre-execution parse errors when `--cwd` is valid), `wire_clamped` on truncated output, and real error classification/summary instead of `"exit code 1"`; `--cli <cmd> --help` does not emit a fake tool event; CLI option/parse diagnostics classify as `protocol_error` before scanning usage hints.
- [x] `A2` `--cli` flag parser accepts MCP camelCase parameter aliases (`--contextLines`, `--maxResults`, `--outputMode`, `--sortBy`, `--fileType`, `--globFilter`, `--ignoreCase`, `--maxChars`, `--failFast`, `--timeoutSec`, `--bestEffort`, `--dryRun`, `--replaceAll`, `--startLine`, `--endLine`, `--verifyTimeoutSec`, `--maxVerifyChars`) including inline `=` forms (including boolean `=true`/`=false` without consuming positional args on bare flags).
- [x] `A3` `aggregate_events` excludes `TelemetrySurface::Hook` from `wire_clamped_total` so 1.5 KB `session_start` snapshot cuts do not falsely trip `telemetry-wire-clamp-no-spill` while keeping per-event `ev.wire_clamped` intact.
- [x] `A4` `evaluate_telemetry_decisions_with_context` gives `apply_edits` an edit-appropriate rationale for `telemetry-slow-apply_edits` instead of search-walk advice.
- [x] `A5` `host_compat` recognizes `antigravity-acp` data roots as `HostSurface::Acp` without letting an unrelated ancestor override `.gemini/antigravity-cli`, preserves ACP 1.5.x string-edits compat and `doctor` `AGY_FAST_HOST=acp` overrides, `resolve_swarm_cli_command` avoids bare `agy-fast-mcp --cli` when `PATH` shadows the installed plugin binary (respecting Windows `PATHEXT`, managed `.cmd` shims, and PowerShell `&` invocation), and `agy_cli` preserves native OS `PATH` lookup before falling back to `$HOME/.local/bin/agy` on Unix when `PATH` is non-empty.
- [x] `A6` Regression tests prove all new invariants (`tests/telemetry_cli_robustness.rs`), `tests/telemetry_accounting_regressions.rs` clears inherited host-compat env vars, and full gate `./scripts/check.sh` + release build pass.
- [x] `A7` Safe live local plugin optimizations applied (`--edits-format string`, `--bin-shim`) and verified with `agy-fast doctor` + `agy-fast telemetry --days 1`.

## Review Fixes (PR #43)

- [x] `R1` `agy_cli`: run native `Command::new("agy")` first so OS `PATH` skips non-executable-by-user candidates (`0610`) and empty segments; fall back to `$HOME/.local/bin/agy` on Unix only on `NotFound` when `PATH` is not explicitly empty.
- [x] `R2` `cli_runner/parse.rs`: support inline `=true`/`=false` for `--dryRun`, `--bestEffort`, `--replaceAll`, `--ignoreCase` (and kebab equivalents) without letting bare flags consume positional args.
- [x] `R3` `host_compat.rs` & `doctor/mod.rs`: match `antigravity-acp` as data root only (not unrelated ancestor over `.gemini/antigravity-cli`), preserve ACP 1.5.x string-edits compat & `clientInfo` consistency, and accept `acp` in `doctor`'s `is_valid_host_override`.
- [x] `R4` `swarm_rules/mod.rs`: emit PowerShell `& "..." --cli` on Windows for explicit plugin paths, recognize managed Windows `.cmd` shims targeting `plugin_bin`, follow Windows `PATHEXT` order without extensionless candidates, and handle symlinked `plugin_bin`.
- [x] `R5` `telemetry/redact.rs` & `cli_runner/exec.rs`: classify anchored CLI parser errors (`Error: Unknown option ...`, etc.) as `protocol_error` before scanning usage hints for `timeout`/`cancelled`, preserve validated `--cwd` on pre-execution JSON/`--file` errors, and sanitize CLI parse failures into structured caller-value-free summaries before telemetry storage.
- [x] `R6` Security/reliability hardening from CodeRabbit architecture findings: reject unset/relative `HOME` before `$HOME/.local/bin/agy` fallback in `agy_cli.rs`, and require a launchable (executable) `plugin_bin` before replacing a working `PATH` command in `swarm_rules/mod.rs`. (Arch-3 intentionally keeps `agy-cli-1.6-mcp-tools-disabled` scoped to `HostSurface::Cli`, since ACP hosts support lazy MCP tools on 1.6.1 and guard eager mode via `acpEagerUnsafe`.)
