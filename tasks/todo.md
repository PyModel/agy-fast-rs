# Session routing and transcript accounting

Branch `fix/session-routing` starts at `e21914a`. Preserve permission boundaries and stored telemetry.

- [x] F01–F07. Show the lazy call fields, batch independent reads, and keep a reminder available for missing paths. Verify the reminder cap and both rule profiles.
- [x] F08–F09. Count an adjacent host echo once. Exclude denied and failed searches while preserving no-match results.
- [x] F10–F11. Verify stale leases stay outside active counts. Retain strict coverage for legacy records that lack current attribution fields.
- [x] V01. The full gate passed with 1,020 tests and zero skips. Track the release build and hosted evidence on the PR.
- [x] R01–R03. Count an EOF identified only by the host. Keep the permission condition and resolved path when shortening reminders.

A host can withhold tools or refuse a command. Only a new host session can establish whether the model used the suggested tools.

# Release PR upgrade notes

Branch `fix/release-breaking-notes` starts at `4ff60e2`. Correct the release PR and prevent the next regeneration from restoring obsolete upgrade instructions. Keep version selection, publication, existing credits and earlier releases intact.

- [x] F01. Reproduce the discarded storage design and missing exit status in the generated release notes. Verify mixed stores and unreadable exports with the 0.13.0 CLI tests.
- [x] F02. Render the same upgrade instructions in the release PR, changelog and draft. Keep new entries and reject duplicate or chained corrections.
- [x] F03. Detect repeated commit titles and unresolved squash messages with several breaking changes. Accept clear notes without an extra file.
- [x] V01. Compare the generated and corrected release PR and changelog. Track the canonical gate and hosted results on the PR.

# Session health and telemetry integrity

Branch `fix/session-health` from `78707dc`. Verify PR #102. Keep Pulse required and hold the merge at the owner's request. Use isolated fixtures. Keep installed hosts and historical records intact.

- [x] F01. Separate unsupported schemas, malformed records, unreadable sources and recorded drops. Show incomplete coverage across readers and suppress telemetry tuning.
- [x] F02. Count active MCP connections independently of tool use. Separate request evidence, hook outcomes, session keys and startup records. Join only unique explicit request keys.
- [x] F03. Match registered identities consistently in live hooks and transcript analysis.
- [x] F04. Verify missing-symbol accounting and result limits.
- [x] F05. Offer bounded read continuations and offline multi-file advice.
- [x] V01. Run isolated regressions, dashboard checks, the full project gate and release build. The full gate passed with 830 tests and zero skips. Track hosted checks and the merge decision on the PR.

D01. Drain all installer pipes concurrently. Sequential reads could block the installer that held the lock. The four-installer test timed out at 180 seconds before the change. It passed in 2.03 seconds alone and 5.62 seconds in the full gate. Keep the large hook payload test isolated in nextest so the real deadlines remain in effect.

D02. Verify event files through the storage reader. A store also contains connection markers. Watch the same segment metadata and access failures that the reader sees. A rejected segment must invalidate the dashboard even if no valid event changed.

R01. Reject conflicting outer maps before recognizing an MCP call. Accept matching explicit and ambient request IDs only after resolving the session. Reject malformed session keys before storage or export.

R02. Preserve failure evidence in fields that earlier v3 readers ignore for attribution. Accept integral numeric exit codes consistently. Suppress tuning when recording is disabled.

R03. Retry marker registration on activity or the next heartbeat after a storage failure. Check the open file against its path before refresh and cleanup. Verify that a replacement survives.

R04. Test replay with an explicit working directory. R06 also covers an implicit root.

R05. A full event queue hid a second server through two heartbeats. Reserve bounded registration capacity so visibility recovers without another request. Eight concurrent starts after 512 departures passed 100 consecutive runs.

R06. Changing the default MCP root redirected a relative continuation to a different file. Use a single resolved path for both slice and symbol continuations. Replay the returned range without a working directory after changing the root.

R07. The macOS cache timing test passed only on retry. Its fastest initial refresh took 26.88 ms while nine other test cases overlapped. Schedule the measurement alone, retaining all 120 files, five samples and platform deadlines.

# Workflow trigger guards and tracker cleanup

Branch `fix/workflow-pr-title-guards` from `5544fae`. Prevent duplicate `PR Title` check runs on non-title PR edits, harden PR title and release workflow scripts, and reconcile completed tracker checkboxes. Scope ends at the PR and its checks.

- [x] F01. Skip `jobs.pr-title` in `.github/workflows/pr-title.yml` on `pull_request: edited` events unless `title` changed (`github.event.changes.title != null`), drop unused `contents: read` job permission, use locale-independent ASCII lowercase scope matching, reject control characters/newlines and whitespace-only subjects, and percent-encode workflow-command delimiters in `::error::` output.
- [x] F02. Require `github.event.workflow_run.conclusion == 'success'` on `Release` `workflow_run` events in `.github/workflows/docs.yml` (matching `post-release.yml` and `homebrew-tap.yml`), and escape `` `pymodel-release-bot` `` backticks in `.github/workflows/release-please.yml` (`SC2006`).
- [x] F03. Add fail-before-fix offline workflow, bash-validator, and CodeRabbit contract tests in `scripts/test_workflow_configs.py` and `scripts/test_release_scripts.py`, and check off the two verified-merged items from PRs `#79`–`#84` and `#96` in `tasks/todo.md`.
- [x] F04. Add schema-v2-verified `.coderabbit.yaml` (`review_status: false`, `auto_pause_after_reviewed_commits: 25`, `review_progress: true`, `commit_status: true`, `auto_approvals.enabled: false`, `REVIEW.md`/`CONTRIBUTING.md`/`SECURITY.md`/`docs/ARCHITECTURE.md` guidelines, skip filters, and `"No AI attribution"` check).
- [x] V01. Pass CodeRabbit schema-v2 validation, `yamllint -d default --strict`, `./scripts/check.sh`, `actionlint`, and two-axis `/code-review`.

Track hosted PR checks, CodeRabbit status, and body-edit skip verification on the PR.

# Telemetry schema simplification and dashboard health verification

Branch `fix/telemetry-clean-start` from `d262865`. Simplify local telemetry to one clean schema without `v2` naming or backward-compatibility shims. Scope ends at the PR and its checks.

- [x] F01. Keep canonical unversioned telemetry streams (`events.jsonl`, `hook-attributions.jsonl`, `.rotate.lock`, `.rotate-hook-attr.lock`) and dashboard cutoff key (`agy_fast_errors_through`).
- [x] F02. Enforce strict single-schema validation (`TELEMETRY_SCHEMA_VERSION = 3`, rejecting legacy `v: 1` and `v: 2` records cleanly as `corruptLines`), hook transport (`observed_surface`), stream separation, and exact `MAX_EVENT_LINE_BYTES` framing. Remove historical error and latency inference while preserving measured verification time and failure accounting.
- [x] F03. Serve canonical `/api/snapshot` and `/api/events`, expose `service: "agy-fast"` and `defaultWindow` on `/api/health`, verify `/api/health` identity in the browser UI on initial load and SSE reconnect, and verify the listener before opening the browser.
- [x] F04. Report `telemetryCoverage` in `benchmark suggest` without inferring health from an empty recommendation list, reserving `readError` for unreadable stores and reporting `partial` (`calls: 0`) when malformed lines appear in a readable store with zero matching calls.
- [x] F05. Start the bundled dashboard with `--no-open`, resolve `GEMINI_HOME` on both Unix and Windows in `skills/token-dashboard/SKILL.md`, stop the spawned child process if `/api/health` fails, verify `/api/health` before opening it, and retry a closed SSE stream without discarding pending snapshots.
- [x] R01. Validate all findings from `spot-and-report`, CodeRabbit, and `/code-review`; fix all 8 confirmed issues (schema version bump, browser `/api/health` verification, Windows `GEMINI_HOME` + child cleanup, `Partial { calls: 0 }` coverage, `TelemetryEvent::sanitize_stored_record`, `DEFAULT_LIVE_DAYS` / `is_default_live_window`, shared `format_suggest_report_markdown`) and keep the 2 validated non-issues intact.
- D01. Use a clean single schema with zero `v2` naming and zero legacy compatibility shims; users upgrading across breaking schema changes can clear old records with `agy-fast telemetry prune --all`.
- D02. Use recorded producer error codes and measured net latency instead of inferring causes or durations from truncated summaries or response compression.
- D03. Run the cold routing probe first in `.config/nextest.toml` before parallel process tests compete with its 250 ms deadline.
- [x] R02. Unify live dashboard UI status/scan-bar transitions under single-writer syncStatus and post-await fresh/checkAbort guards, and add mutation-verified regression coverage for filter-transition scan-bar reset, progress completion, single health probe per generation, and unverified error-banner preservation.
- [x] V01. Pass `./scripts/check.sh`, release offline verification, `/code-review`, and `/pulse` CI verification on PR #100.

# Telemetry integrity and edit diagnostics

Branch `fix/telemetry-integrity` from `5f176e8`. Scope covers code, offline verification and PR. Keep live stores and sessions unchanged.

- [x] F01–F03, F13. Reject invalid prune requests before deletion. Surface storage failures. Return complete ordered samples up to the requested bound.
- [x] F04, F08–F12. Account for answered operations, validated inputs and actual framed output. Classify structured errors before diagnostic text.
- [x] F05, F07, F14. Use comparable transcript cohorts, validate ranges and expire idle rolling windows.
- [x] F06. Keep direct context separate from observed calls. Preserve model and session evidence under surface filters without guessing joins.
- [x] D01. Handle missing workspaces, collapsed edits, invalid verification and ambiguous or absent targets. Correct recognizable legacy labels on read. Never guess an edit or replay a write.
- [x] V01. Reproduce with offline fixtures and compare read-only reports. Verify the final reply size, rolling expiry and no-write cases.
- [x] R01. Independent review covered invalid overrides, mixed query batches, failed verification and reversed ranges. Each has a regression test.
- [x] R02. Record completed calls before blocking progress sends. Distinguish opt-out from invalid paths. Keep healthy profiles available on partial failure. Assert the injected store failure.
- [x] R03. Address the hosted macOS timeout with bounded case-insensitive literal scans. Preserve the indexing slot on rejected acquisitions. Keep concurrent search tests within the original budget.
- [x] R04. Reproduce both the rename gap and immediate replacement during rotation. Verify retained records appear once and repeated changes report an incomplete read.
- [x] R05. Pulse review reproduced best-effort hunk misclassification, runtime search credit and command-directory timeouts. Verify CLI and MCP parity, including mixed batches and failed verification setup. Independent review confirmed all three corrections.
- [x] R06. Reproduce filename collisions, overlapping hunks and incomplete search credit. Preserve the planner's result across storage and reload. Test named binary targets and valid empty files on CLI and MCP.
- [x] R07. Verify incomplete related searches in both standalone and shared scans. Keep credit for useful partial results. Apply the failed-call savings invariant to both supported event versions. Independent review confirmed these fixes.
- [x] R08. Empty read requests, oversized input arrays and missing workspace roots fail validation before execution. Check both stored summaries and live MCP replies.
- [x] R09. Reproduce a write before an invalid verification command and extra credit for failed command launches. Validate all commands before dispatch and check real directory loss between preflight and execution.
- [x] R10. Reproduce a Windows temporary script failure before launch. Preserve the diagnostic without inventing an exit code for either shell.
- [x] V02. The full gate passed with 779 Rust tests and 83 Python tests. Verified the release binary over MCP and CLI. Verified rolling expiry and date validation over HTTP and SSE.

## Decisions and alternatives

- D02. Record edit failures at the planner. Inferring them from the displayed message lets paths change the diagnosis. With several failures, use a stable priority across files instead of the first error.
- D03. Write event version 2 with the existing fields. Reclassifying every version on read loses information after shortening. Repair recognizable version 1 summaries in memory and leave ambiguous history intact.
- D04. Count usable hits and complete empty answers. Counting every successful transport reply overstates savings. Rejecting all partial results would discard useful hits.
- D05. Distinguish named binary targets from empty text in the existing BM25 loader. A second read would cost I/O and could observe a different file.
- D06. Reject invalid or ambiguous edits before changing files. Guessing targets or rebuilding lost arguments from log summaries risks a wrong write.
- D07. Keep the entire gate. Run release measurements alongside it once the source is stable. The default budget measurement already builds the locked release binary. A second build command adds no evidence for an unchanged candidate.
- D08. Count a completed check, signal or timeout as a result. Keep launch failures visible in the failure count, but exclude them from savings. Treating every failure alike hid missing results.

Track hosted checks and independent approval on the PR. Merge requires a fresh Pulse verdict. Keep installation separate.

---

# Live Session Defect Fixes (`fix/live-session-defects`)

Branch: `fix/live-session-defects` (merged with `origin/main` `2b86809` / PR `#93`).

## Acceptance Criteria

- [x] `F1` Dashboard avoids full byte-0 re-parses of growing active JSONL transcripts via a verified append-only `IncrementalTranscriptCache` (header+tail SHA-256 verification, partial trailing line overlay, bounded LRU + idle eviction, opened-handle metadata binding, live bounded `mpsc::sync_channel` worker drain) integrated into `origin/main`'s unified span-aware `TranscriptCorpusCache`.
- [x] `F2` `batch_search` budget allocator (`src/tools/batch_search/fit.rs`) stops starving smaller match queries to `0` text matches when large queries in the same batch overflow or crowd out match text, preserving the `9,600`-byte inline cap and complete-before-detail invariant where appropriate.
- [x] `F3` `batch_search` `glob` supports Windows `.\` prefix in `match_basename`, caps `WalkOptions.max_depth` for positive non-basename non-`**` patterns (so `./*.{ts,tsx}` scans only depth 0 instead of walking nested subtrees), documents `./*` top-level syntax in the `batch_search` tool description, and returns an actionable hint when regex syntax (e.g. `^[^/]+\.(ts|tsx)$`) matches 0 files.
- [x] `F4` `routing-hook` extracts the tool call's effective target `cwd` (from `call_mcp_tool` `Arguments.cwd`, direct `mcp_agy-fast_*` `args.cwd`, or guaranteed `--cli` `run_command` `Cwd` / `cd` / `env -C` / `--cwd`) through `EffectiveWorkspace` when emitting `hook-attributions.jsonl`, failing closed on opaque `--file`/`--from-file`, `CDPATH`, missing local `cd`, symlink-`PWD` divergence, non-absolute `~` home, Windows partial roots, and Unix shell-ambiguous unquoted backslashes.
- [x] `F5` `quick_outline` truncation footer adapts its batch-size tip to `total_files` so callers who already passed `<= 8` files are never told to `"batch <=5-8 files"`.
- [x] `F6` `format_rule_limit_notice_with_limit` removes the stale `Antigravity Desktop v2.34-v2.36 / CLI v1.5.x` version pin in favor of timeless `Antigravity Desktop / CLI` wording.
- [x] `F7` `skills/token-dashboard/SKILL.md` clarifies how to open `http://127.0.0.1:4878/` across OSes (and return the URL if launch is blocked) to prevent Plan Mode / browser-tool hesitation.
- [x] `V1` Regression tests reproduce and prove every fix (including equivalence tests for incremental vs full transcript parsing and opened-handle TOCTOU stamping), all maintained source files stay `<= 1,000` lines, full `./scripts/check.sh` + release build pass, and live before/after benchmarks confirm improvements.

---

# Live v0.12.0 Dashboard Cache, Memory & Attribution Fixes

Branch: `fix/dashboard-cache-memory-and-attribution` (base: `origin/main` `2a135c4`).

## Acceptance Criteria

- [x] `D1` Dashboard caches relative `?days=N` windows by typed `WindowCacheKey` (`RelativeDays { days, until_ms }` vs `FixedBounds { since_ms, until_ms }`), updates rolling `since_ms` in place without evicting slots or bumping `transcript_version` when nothing changed, includes `since_ms`/`until_ms` in `SnapshotCacheKey`, and reuses settled `TranscriptCorpusCache` entries monotonically when `since_ms` advances (`Empty` entries and `Session` entries whose minimum kept step timestamp is `>= new_since_ms`).
- [x] `D2` `TranscriptCorpusCache`, `CorpusRefreshResult`, and `CachedWindowSnapshot` share `Arc<AnalyzedSession>` instead of deep-cloning every session on refresh; `build_dashboard_snapshot_shared` accepts `&[Arc<AnalyzedSession>]` while preserving `build_dashboard_snapshot`'s public signature; `TurnTokenRecord.model` uses bounded interned `Arc<str>` with wire-identical JSON serialization.
- [x] `D3` `aggregate_events` sanitizes `hook_attributions` models with `sanitize_model_name`, canonicalizes `observed_tool` against canonical `agy-fast` tool aliases (`unknown` fallback), and keys `attr_by_model` and `hook_tool_map` by `canonical_model_label`.
- [x] `D4` `format_summary_markdown` renders a concise `## Attribution` section when direct or hook attribution counts are non-zero while leaving zero-attribution output unchanged.
- [x] `V4` Regression tests cover `D1`–`D4`, every maintained `.rs` file stays `<= 1,000` lines, `./scripts/check.sh` and release build pass, and live corpus benchmark verifies cache hit rate and memory reduction.
- [x] `R-CR1` Address CodeRabbit PR #93 findings: notify SSE waiters on changed shared-slot refreshes (`server.rs`), exclude clock-dependent relative timestamps from monotonic reuse (`transcript.rs` / `corpus_cache.rs`), escape CommonMark code spans in attribution Markdown (`telemetry/cli.rs`), resolve CLI tool aliases in `TelemetryFilter::matches_tool` (`telemetry/mod.rs`), keep bare `/api/snapshot` aligned with rolling `?days=N` (`http.rs`), and join `scan_handle` before sampling `notify_seq` in tests (`server/tests.rs`).
- [x] `U1` Replace per-window duplicated `TranscriptCorpusCache` instances (`corpus_caches: Mutex<Vec<...>>`) with one unified, file-level, span-aware `TranscriptCorpusCache` (`discovery.rs` submodule, `AnalyzedFileWithSpan`, whole-file `[min_ts, max_ts]` + bounded straddling slices + same-tick unsettled epoch sharing), encapsulate `WindowViewStore` + `SnapshotJsonCache` in `server/cache.rs`, unify rolling-day resolution via `DashboardTimeWindow::rolling_days_at`, simplify `watcher.rs` to one shared discovery/stat/parse batch, fix all 5 independent-review findings (`F1`–`F5`), and verify with `./scripts/check.sh`, live corpus benchmark, and CI on PR #93.
- [x] `R-CR2` Restrict transcript step `parse_time_ms` to absolute ISO-8601 timestamps via `parse_iso_timestamp_ms` (keeping relative CLI/API expressions in `parse_time_filter`), harden `may_reach_window` for whitespace, JSON-escaped values, nested escaped keys, and pre-epoch mtimes (`PRRT_kwDOWYpxzM7I-Z30`), and preserve distinct pre-1970 mtimes in `TranscriptCorpusCache` (`Option<i128>`).
- [x] `U2` Replace the hand-rolled byte JSON lexer in `may_reach_window` with RFC 8259 `serde_json::from_slice::<StepHeader>` tail parsing, make `CachedTranscriptEntry` invalid states unrepresentable by removing redundant `always_empty`, unify stale-discovery re-probing and signed `Option<i128>` mtime handling across `corpus_cache` / `discovery` / `watcher`, make `WindowViewStore` and zero-copy `Arc<str>` `SnapshotJsonCache` enforce their own invariants, eliminate the startup scan double-bump race, and centralize `now_epoch_ms_i64` / `DashboardTimeWindow::rolling_days_now`.

---

# Live Telemetry & Reliability Fixes (`B-live-deep-20261224-1855`)

Branch: `fix/live-telemetry-and-reliability` (base: `origin/main` `d3f3c75`).

## Acceptance Criteria

- [x] `S1` Default (`rules/AGENTS.md`) and compact (`render_compact_plugin_rules`) routing rules document JSON array string syntax for `apply_edits.edits` (and `read_slices.slices` / flat `lineRanges`) so compaction never re-introduces native-array corruption under `call_mcp_tool`.
- [x] `S2` `routing_hook::prune_stale` replaces the `MAX_PRUNE_SCAN = 256` cap with a once-per-day `.prune-stamp` gate (enabled once `>= 64` entries survive or the budget is hit) and wall-clock-bounded (`50 ms`) full directory scan so stale files sorting past entry 256 are evicted cleanly while small directories keep immediate pruning.
- [x] `S3` `batch_search/content/pipeline.rs` stops adding intra-query scan thread overlap into `CallStats::concurrency_saved_us`, keeping `concurrency_saved_us` strictly inter-query (`batch_size == 1` reports `0`).
- [x] `S4` `session_start` and `routing_hook` raise `MAX_STDIN_BYTES` to `4 MiB` and return typed `StdinPayloadRead` errors (`no_payload`, `stdin_timeout`, `stdin_truncated`, `invalid_json`) with redacted byte-count summaries instead of silently dropping large Turn-0 hook payloads.
- [x] `S5` Dashboard SSE (`/api/events`) pushes compact `event: versions` ticks (`{telemetryVersion, transcriptVersion, transcriptReady}`), `app.js` refetches `/api/snapshot` debounced when visible, and `cached_unfiltered_json` caches serialized snapshots per window up to `MAX_CACHED_WINDOWS`.
- [x] `S6` MCP server tracks shutdown-signal exit (`SIGTERM` / `Ctrl-C`) and uses a `5 ms` runtime shutdown timeout after cleanup so it exits immediately instead of hanging `2 s` on `tokio::io::stdin()` and triggering host `SIGKILL`.
- [x] `S7` `bundle::sync_staged_dir_in_place_atomically` skips replacing regular files whose bytes and permissions already match the staged copy, avoiding redundant watcher churn on unchanged `mcp_config.json` / `hooks.json`.
- [x] `S8` `telemetry::build_event` and `cli_runner::exec` rely strictly on explicit `stats.wire_clamped` recorded at every real truncation/spill boundary instead of grepping arbitrary output text tails.
- [x] `S6b` After a stop signal the server refuses new edit commits and new child processes, then waits only for writes and rollbacks that already started. A guarded edit (`rollbackOnVerifyFail`) whose verify did not pass is rolled back, and shutdown does not wait for the verify command.
- [x] `S8b` `wire_clamped` is also recorded for a cut `diff`, omitted applied-file lines, errors formatted inside blocking edit workers, and the final 16 KiB MCP reply limit.
- [x] `F6` A non-string `create` is rejected with what `create` must hold and an example that uses it; the default and compact rules show `create` inside an edit object.
- [x] `S2b` The sweep budget covers the directory listing, there is no sort, and an interrupted sweep keeps its position for the next one.
- [x] `S5b` The dashboard runs one snapshot fetch at a time with one follow-up, starts it 150 ms after the first event, and refreshes after each reconnect. The all-time calendar uses the same code and follows the data at most once a minute.
- [x] `V3` Fail-before-fix regression tests pass for `S1`–`S8` (8/8 verified failing on `origin/main` and passing on candidate), all maintained source files stay `<= 1,000` lines, and full `./scripts/check.sh` + release build pass.

---

# Telemetry Audit Robustness & Performance Fixes

Branch: `fix/telemetry-audit-robustness` (base: `origin/main` `cbeba57`).

## Acceptance Criteria

- [x] `S1` `context_notice::user_came_back` persists a bounded, no-follow incremental scan cursor (`<conv>.ctx`) verified by line boundary and 64-byte tail fingerprint, avoiding repeated full-transcript scans while preserving rewrite/truncation safety and auto-pruning.
- [x] `S2` `routing_hook::observe` matches `mcp_tool` / `call_mcp_tool` strictly on server/tool keys instead of arbitrary argument string values, and `PostToolUse` defensively ignores error/denied tool calls (`S3` live premise refuted against 38 CLI sessions and `77b82b7`).
- [x] `S4` `benchmark::suggest` keeps `swarm-low-coverage` and `run-checks-full-overuse` visible at `info` severity with mitigation-aware guidance when `swarmRules=true` / `spill=true` instead of silently dropping them.
- [x] `S5` `telemetry::decisions` tracks which tools emitted `corrupted_host_args` (`corrupted_arg_tools`) so `editsFormat=string` only mitigates/clears tools covered by string-mode schemas (`apply_edits`, `read_slices`).
- [x] `S6` `read_slices` tool schema honors `compat.edits_format == ResolvedEditsFormat::String` (dynamic schema provider, stringified `slices` description, nested stringified `ranges` support, and stringified `batch_size` accounting).
- [x] `S7` Over-budget `quick_outline` and `read_slices` responses spill full untruncated content via `SpillToolName::QuickOutline` / `SpillToolName::ReadSlices`, reserve space cleanly for the spill footer, and record `raw_bytes`, `spilled_bytes`, and `wire_clamped` telemetry.
- [x] `S8` `telemetry::decisions` triggers `apply_edits` hunk/rev miss warnings at `>= 10%` once `calls >= 10` (preserving `>= 25%` at `4..9` calls) and emits `telemetry-low-skeleton-cache-hit-rate` only when cold `--cli` invocations drive at least half of skeleton misses (`>= 5` CLI misses, `>= 10` total lookups, `< 15%` hit rate) so healthy single-pass MCP `quick_outline` sessions do not false-alert.
- [x] `S9` Telemetry records `checks_failed` on `TelemetryEvent` and `checks_failed_total` on `ToolTelemetryStats` for failing `run_checks` commands and failing `apply_edits` inline `verify` commands without altering MCP `is_error: false`.
- [x] `S10` `TextCache` and `WorkspaceTrigramIndex` use bounded lock-free-tick LRU eviction down to 75% capacity on overflow instead of full-cache clears; `indexDiskCache` is supported as an optional saved setting (default `false`, preserving `F9a`).
- [x] `S11` `session_start` overlaps `consume_snapshot_update_notice` and `resolve_host_compat` inside `tokio::join!` with `build_session_snapshot` and tightens snapshot git timeouts (`500 ms` primary / `250 ms` `-uno` fallback).
- [x] `S12` `doctor` reports `"windowHours": 24` in telemetry JSON, labels text output `telemetry=on (24h: N calls/M err)`, and reuses that same 24h `TelemetrySummary` in `doctor --tune` without a second disk read; `benchmark suggest` applies its `--days` / `--since` / `--until` window to telemetry recommendations via `generate_tuning_recommendations_for_window`.
- [x] `S13` Shared `is_test_runner_env` helper guards both telemetry and spill defaults under `CARGO_MANIFEST_DIR`, `NEXTEST_RUN_ID`, `PYTEST_CURRENT_TEST`, and `AGY_FAST_TEST_MODE`.
- [x] `V2` Unit/integration regression tests added, all maintained source files stay `<= 1,000` lines, and full `./scripts/check.sh` passes cleanly.

---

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
- [x] `F9` One-shot `--cli` searches skip throwaway in-memory trigram indexing when `AGY_FAST_INDEX_DISK_CACHE` is off (7.3x faster wall / 11.5x faster tool execution on this repo, zero bogus `trigram_misses`), and telemetry slow-tool decisions intentionally ignore `--cli` latency when a tool has `>= 5` fast warm MCP calls (`< 500 ms` p95) because v1 telemetry records total CLI wall time without a separate cold-start duration field.
- [x] `F10` Mitigated `corrupted-host-args` (`editsFormat=string` already active while eager loading is unavailable/off) drops the contradictory `"switch apply_edits to string mode"` directive from evidence and lowers severity from `warn` to `info`.
- [x] `F11` Legacy pre-v0.8.0 inline-`verify` `apply_edits` events (`verify_us == 0`, `!wire_clamped`, `raw_bytes > emitted_bytes`) are excluded from slow-edit alert thresholds (keeping `netP95Us` JSON schema unchanged and requiring `>= 5` non-excluded samples).
- [x] `F12` Security hardening from architecture & independent reviews: cached discovery preserves exact expected canonical path & regular-file (`meta.is_file()`) checks on reads (rejecting FIFOs, cross-root redirects, and sibling symlink aliases), handles symlinked `.system_generated` in pending-dir selection, `cli_skills` rejects relative, group-writable, and world-writable Unix `PATH` entries and restricts Windows `PATH` probing to trusted user/system roots, stops version-probe process groups on timeout, prefers `ANTIGRAVITY_LS_VERSION` for CLI surfaces while preserving prerelease tags, and strips Windows `\\?\` verbatim prefixes before spawning `.cmd`/`.bat`.
- [x] `F13` Resilient CI & Windows uninstall hardening: bounded Windows transient-lock retry (`os error 5/32/33`) + self-uninstall binary parking on directory renames in `install.rs` / `recovery.rs`, reusable `.github/actions/setup-rust` composite action with 3-attempt backoff retry on `rustup` timeouts across `ci.yml` and `install-matrix.yml`, retry wrappers for `apt-get` and `gh release list`, and `retry_starved_runs.py` support for `"hosted runner lost communication with the server"` failures.
- [x] `V1` Full `./scripts/check.sh` passes, release build passes, live telemetry/dashboard verification passes, and CI + CodeRabbit are green before merge.

## Live Evidence (2026-12-22, agy 1.6.2 + agy-fast-mcp 0.9.1)

- Live `routing_reminder` in telemetry: before `20–62 ms` (`raw=254`, `--cli`-only) -> after `0.95 ms` (`raw=310`, MCP `batch_search` + CLI fallback).
- Live `dashboard` on real 3,187-file corpus: steady-state `0.0% CPU`, `104 MB` RSS (down from `52% CPU` / `314–390 MB` RSS in `0.9.0`), conservation `ok=true` (`drift=0`), 24h recommendations `[]`, 7d recommendations drop false `telemetry-slow-batch_search` & `telemetry-slow-apply_edits` and show mitigated `corrupted-host-args` at `info` without contradictory directive.
- Cold `--cli search` on `agy-fast-rs`: wall `133.3 ms -> 18.2 ms` (7.3x faster), internal `127.9 ms -> 11.1 ms` (11.5x faster), `trigram_misses` `1 -> 0`.
- `doctor --json` on `agy 1.6.2`: `ok=true`, `cliSkills.mayHideMcpTools=false`.
- `session-start` on a Bun + pnpm monorepo: `Env: pnpm | test: bun` (and install-only `bunfig.toml` preserves subproject test runners).

## Open feature stack verification

- [x] Preserve delta tracking, range validation, and spill output across the base merge.
- [x] Verify review findings and run the repository gate on each updated branch.
- [x] Confirm remote checks and review status for each published head.

## Search and telemetry accuracy (2026-12-26)

- [x] `AGYF-01` A content search reads files up to 32 MiB. Every answer says that it did not search all files, names up to three of them with the reason and counts the rest.
- [x] `AGYF-02` A background update that changes the tool list, rules or skill waits until 24 hours after the last update. Other updates and `agy-fast update` do not wait.
- [x] `AGYF-03` A missing directory gets the directory with the same path as its suggestion, not files of a similar name.
- [x] `AGYF-04` Rejected arguments are recorded as `protocol_error`, not as `timeout`.
- [x] `AGYF-05` A failed call records no saved round trips, except when only a check failed.
- [x] `AGYF-06` The release archive contains every file that an update installs, `SKILL.md` included.
- [x] `V2` The replay of live searches has no wrong `(no matches)`, `./scripts/check.sh` passes, and the PR checks are green.
