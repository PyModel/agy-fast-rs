# Live Session Monitoring & 0.9.x Robustness / Performance Fixes

Branch: `fix/session-perf-and-robustness` (PR #65).

## Acceptance Criteria

- [x] `F1` Dashboard browser launch (`try_open_browser`) reaps its spawned child process without blocking server startup so no `<defunct>` zombie persists.
- [x] `F2` Dashboard live watcher shares one file discovery pass per tick across all cached windows, uses a `brain/` directory-mtime fast path with pending-session tracking and periodic resync, skips session cloning when unchanged, bounds cold-scan parse worker concurrency (`<= 6`), and uses calm default polling (`250ms` telemetry / `3s` transcript / `10s` source rediscovery).
- [x] `F3` `cli_skills` / `routing-hook` / `doctor` recognize `agy >= 1.6.2` (where CLI clips excess skills under context budget and keeps `call_mcp_tool`) via a binary-metadata-keyed version cache, and `routing-hook` records MCP calls (`m`) separately from `--cli` (`a`) so MCP-capable sessions skip the 619-file skill scan and receive MCP `batch_search` reminders instead of `--cli`-only reminders. `agy <= 1.6.1` and unversioned hosts keep conservative fallback.
- [x] `F4` Workspace snapshot test-runner detection recognizes `bun` (`bun` command in `scripts.test` and `bunfig.toml` `[test]`) before falling back to `node:test`, so a `bun <dir>/scripts/test-suite.mjs` script is reported as `bun` instead of `node:test`.
- [x] `F5` `CorpusDiscoveryCache::discover` preserves canonical physical-file deduplication across roots and pending-session probes via `collect_transcript_files_with_real_paths`, preventing symlink-aliased roots from inflating session or token totals.
- [x] `F6` Pending-directory probes track errors separately (`probe_skipped`) and clear both `probe_skipped` and matching `walk_skipped` entries when a directory recovers (including partial recovery and normalized roots).
- [x] `F7` Pending-session directory discovery shares full-walk child exclusions (`is_brain_child_dir_skipped`, `.system_generated`) so excluded directories such as `brain/scratch` cannot be probed as input roots.
- [x] `F8` Snapshot `bun` detection matches `bun` / `bun.exe` only in command position (`invokes_bun_command`) and only treats `bunfig.toml` as a test runner when it defines a `[test]` section (preserving subproject cues for install-only `bunfig.toml`); cohesive env-detection helpers split to `src/utils/snapshot/env_detect.rs`.
- [x] `F9` One-shot `--cli` searches skip throwaway in-memory trigram indexing when `AGY_FAST_INDEX_DISK_CACHE` is off (7.3x faster wall / 11.5x faster tool execution on this repo, zero bogus `trigram_misses`), and telemetry slow-tool decisions avoid false `telemetry-slow-batch_search` alerts when warm MCP calls are fast (< 500 ms p95) and only cold CLI invocations skew combined p95.
- [x] `F10` Mitigated `corrupted-host-args` (`editsFormat=string` already active while eager loading is unavailable/off) drops the contradictory `"switch apply_edits to string mode"` directive from evidence and lowers severity from `warn` to `info`.
- [x] `F11` Legacy pre-v0.8.0 inline-`verify` `apply_edits` events (`verify_us == 0`, `!wire_clamped`, `raw_bytes > emitted_bytes`) are excluded from slow-edit alert thresholds (keeping `netP95Us` JSON schema unchanged and requiring `>= 5` non-excluded samples).
- [x] `F12` Security hardening from architecture & independent reviews: cached discovery preserves root containment on reads (including Unix `(dev, ino)` identity and non-Unix canonicalization), `cli_skills` rejects relative and world-writable/untrusted `PATH` entries, prefers `ANTIGRAVITY_LS_VERSION` for CLI surfaces while preserving prerelease tags, and strips Windows `\\?\` verbatim prefixes before spawning `.cmd`/`.bat`.
- [x] `V1` Full `./scripts/check.sh` passes, release build passes, live telemetry/dashboard verification passes, and independent code review of commits since `4317152` completes clean.

## Live Evidence (2026-12-22, agy 1.6.2 + agy-fast-mcp 0.9.1)

- Live `routing_reminder` in telemetry: before `20–62 ms` (`raw=254`, `--cli`-only) -> after `0.95 ms` (`raw=310`, MCP `batch_search` + CLI fallback).
- Live `dashboard` on real 3,187-file corpus: steady-state `0.0% CPU`, `104 MB` RSS (down from `52% CPU` / `314–390 MB` RSS in `0.9.0`), conservation `ok=true` (`drift=0`), 24h recommendations `[]`, 7d recommendations drop false `telemetry-slow-batch_search` & `telemetry-slow-apply_edits` and show mitigated `corrupted-host-args` at `info` without contradictory directive.
- Cold `--cli search` on `agy-fast-rs`: wall `133.3 ms -> 18.2 ms` (7.3x faster), internal `127.9 ms -> 11.1 ms` (11.5x faster), `trigram_misses` `1 -> 0`.
- `doctor --json` on `agy 1.6.2`: `ok=true`, `cliSkills.mayHideMcpTools=false`.
- `session-start` on a Bun + pnpm monorepo: `Env: pnpm | test: bun` (and install-only `bunfig.toml` preserves subproject test runners).
