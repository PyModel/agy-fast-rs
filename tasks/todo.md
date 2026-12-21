# Routing reminders for long sessions

Branch: `feat/routing-reminders` (base: `main`, `6b8b51e`, v0.7.2). Owner go-ahead: 2026-12-20.

Problem: live sessions call agy-fast early, then drift back to shell searches. One session used `batch_search` for 10 minutes, then ran 19 `git grep` calls; another made no agy-fast call after its fourth minute; some ran up to 98 shell searches with no agy-fast call.

Contract (agy 1.6.1 hooks, checked live with a throwaway workspace hook): `PostToolUse` with `matcher` gets `toolCall.{name,args.CommandLine}`, `conversationId`, `cwd`; a `PreInvocation` `injectSteps` system message reaches the model mid-turn; `agy -p` sessions list no agy-fast MCP tools.

## Acceptance

- [x] `R1` `routing-hook` on `PostToolUse` counts a read-only shell search (the `benchmark analyze` definition), ignores other commands, and resets on an agy-fast MCP or `--cli` call. It always prints `{}`.
- [x] `R2` `routing-hook` on `PreInvocation` prints `{}` until 3 searches since the last reset or reminder, then injects one system message under 400 bytes with the count, `batch_search` and a CLI form that resolves. Thresholds double (3, 6, 12); at most 3 reminders per conversation.
- [x] `R3` Fail open: no stdin, bad JSON, an unsafe `conversationId`, an unsafe cache dir, a panic, or the off switch all print `{}` and exit 0.
- [x] `R4` Off switch `routingReminders` (default on): `agy-fast config --routing-reminders on|off`, `AGY_FAST_ROUTING_REMINDERS`, honored in T3 Code homes.
- [x] `R5` `hooks.json` and every install carry `agy-fast-routing` (`PostToolUse` on `run_command|mcp_tool`, `PreInvocation`, 2 s timeouts), with installed POSIX and Windows commands; `doctor` reports a missing routing hook.
- [x] `R6` One telemetry event per injected reminder (`hook`/`routing_reminder`), none for a no-op. A reminder counts as one call and adds no `round_trips_saved`.
- [x] `R7` State: one append-only file per conversation under the verified cache dir, pruned after 7 days, capped at 64 KiB.
- [x] `R8` No-op `PreInvocation` p95 <= 10 ms (hyperfine, direct binary).
- [x] `R9` Full gate `./scripts/check.sh`, Windows portability and target Clippy.
- [x] `R10` Live proof: a workspace hook on the candidate build injects the reminder in a real `agy -p` turn after 3 shell searches.

## Evidence

- `tests/routing_hook.rs` (8 tests) went red first: all failed while `routing-hook` did not exist. Two defects found in review were each reproduced red before the fix: the state file grew past its read bound (65537 bytes), and a reminder reported `batch_size` 3, which `telemetry summary` adds up as 2 saved round trips.
- `R5`: `s22_native_install_surface_and_lifecycle_matrix` fails when the install step does not write the routing hook. `eval_pillar1` runs the installed `PostToolUse` and `PreInvocation` commands through the OS shell and gets the reminder; `doctor --json` reports `routingReminders: {enabled: true, hookInstalled: true}`.
- `R8` (release build, hyperfine 2.0, `-N`, 20 warm-up): on the first candidate, no-op `PreInvocation` p95 6.14 ms, non-search `PostToolUse` p95 4.00 ms, search `PostToolUse` p95 4.56 ms (300 runs each). On the final code, at host load average 40-50 from other sessions: run 1 no-op p95 11.25 ms (over the limit; it overlapped a release build and a live session start), run 2 p95 9.52 ms, run 3 (500 runs) wall p95 4.82 ms and CPU p95 3.52 ms, against `/usr/bin/true` wall p95 2.61 ms in the same run. The hook's own cost is the CPU time; the spread in wall time is scheduling under load.
- `R10` (agy 1.6.1, `agy -p`, scratch workspace hook, scratch cache and telemetry): 4 `grep` calls. `PreInvocation` 0-2 printed `{}`, invocation 3 injected the reminder, invocation 4 printed `{}`. The model quoted the reminder verbatim. State `sssrs`; one `hook`/`routing_reminder` event with `batch_size` 1 and no `round_trips_saved`.
- `R10` through the shipped plugin: `install --project` of the candidate into a scratch workspace (sandboxed HOME and shim dir), then the same `agy -p` turn. The installed `agy-fast-routing` hook injected the reminder; its telemetry has `session_start` and one `routing_reminder`. `agy plugin validate --strict` on a sandboxed install: 2 hooks, 0 findings.
- MCP reset (`R1`): `agy -p` lists no MCP tools, so no live hook payload for an MCP call was seen. Local transcripts name the step `call_mcp_tool` with `ServerName` `agy-fast_fast`, `ToolName` and `Arguments`; the hook matcher uses the step type name `mcp_tool`. `routing-hook` accepts both names. First check after install: an MCP `batch_search` call in an app session resets the count.
- Not covered: whether reminders change model behaviour in long sessions. Measure after release with `benchmark analyze` (shell searches per session before and after).

---

# Embedded Live Telemetry & Token Dashboard

Branch: `feat/telemetry-dashboard` (base: `main`, `6b8b51e`, v0.7.2).

Baseline (`main` `6b8b51e`, macOS arm64):
- `target/release/agy-fast-mcp`: `9,170,976` bytes (`8.75 MiB`).
- `telemetry summary --json`: `21.4 ms`.
- `benchmark analyze --local --days 7 --split-usage --json`: `3,456.5 ms` (`538` files, `1,466.9 MiB`).
- `benchmark analyze --local --days 30 --split-usage --json`: `10,047.9 ms`.

## Acceptance Checklist

- [x] `D1` Single-pass transcript monoid (`src/phase2/benchmark/core/ledger.rs`), canonical `u64` token totals (`total_input_tokens`, `total_cache_read_tokens`, `total_estimated_thinking_tokens`), and `SlimGenericStep` zero-drift speedup.
- [x] `D2` Unified dashboard ledger (`src/phase2/dashboard/{mod,ledger_types,corpus_cache,ledger}.rs`), two-channel savings (measured direct vs modeled turn-elimination), UTC time-series with explicit `undated` bucket, and incremental `TranscriptCorpusCache`.
- [x] `D3` Embedded zero-CDN frontend (`src/phase2/dashboard/assets/{index.html,style.css,app.js}`, `43,568 B` total) combining the seamless rounded floating sidebar + rounded sticky top navbar shell (`16px` radius, `12px` uniform gutter, solid canvas backdrop behind all four corners), custom aligned dropdown menus with centered rotating chevrons (auto right-edge flip), reference-grounded neutral `#111111`/`#191919` dark and `#f7f7f8`/`#ffffff` light palette with theme-adaptive `light-dark()` series tokens `--p0`..`--p6` (`CLI` `#70a3f3`/`#346fd0`, `Desktop 2.0` `#65c29c`/`#2b8c67`, `IDE` `#cc7c5e`/`#b56345`, plus `#ea7987`/`#62baf3`/`#f2c14b`/`#868a96`), hairline `1px` stacked-bar separation, translucent `14%` copper active nav pill `.nb.on`, `/favicon.svg` live brand icon plus offline `XMLSerializer` synthesized favicon, Usage / Contributions (52-week blue heatmap `#263c5a`–`#8ab5e3`) / 5-column Overview / rounded Token breakdown / Habits (12-month weekday chart), separated two-channel `AGY FAST token savings` cards, keyboard-accessible sort buttons, zero `innerHTML` sinks, CLI window hydration, partial-read footer warnings, download invalidation during pending filter changes, and offline export hydration with filters and custom dropdown triggers disabled.
- [x] `D4` Zero-dependency loopback HTTP/1.1 + live SSE server (`src/phase2/dashboard/{http,server,export}.rs`) with `Host`/`Origin`/`Sec-Fetch-Site` validation, strict CSP, `/favicon.svg` route, version-keyed pre-serialized snapshot cache, `< 200 ms` live telemetry updates (covered by the SSE latency test; transcript refreshes poll on a slower cadence), and atomic offline HTML export with `<script>` escaping and `/favicon.svg` link stripping.
- [x] `D5` CLI front-door (`agy-fast dashboard`), `--json`, `--export`, `--port`, `--days`/`--since`/`--until`, `--no-open`, bundled `/token-dashboard` Antigravity plugin skill (`skills/token-dashboard/SKILL.md`), full AGY FAST brand standardization (deleted legacy `assets/banner*.svg` and `site/assets/logo-*.svg`, added `assets/banners/`, `assets/icons/`, `site/assets/{banners,icons}/`, recolored `assets/bench-*.svg`), and doc updates (`README.md`, `site/`, `plugin.json`, `docs/CLI_AND_CONFIG.md`, `docs/INSTALL_AND_INTEGRATION.md`, `docs/ARCHITECTURE.md`, `AGENTS.md`).
- [x] `D6` `proptest` conservation (`16` checks including per-bucket `by_surface` and `by_tool_saved` `BTreeMap` conservation), `SlimGenericStep` differential equivalence, CLI/API cross-reconciliation, `< 200 ms` SSE latency, security/zero-URL, read-only, warm `< 20 ms` refresh, `/token-dashboard` bundle installation, and offline export tests (`tests/dashboard_reconciliation_props.rs`, `tests/dashboard_invariants.rs`, `tests/eval_suite/installation.rs`).
- [x] `D7` `0` new crates (`Cargo.toml`/`Cargo.lock` untouched), release binary delta `+250,928 B` (`+245.05 KiB <= 250.00 KiB`), cold scan `528.2 ms` (`< 1.0 s`), first-paint `12.1 ms` (`< 50 ms`), warm cached `/api/snapshot` `1.97 ms` median (`< 20 ms`), exact `0` drift on real local corpus.
- [x] `D8` Resolved PR #29 CodeRabbit review findings: bounded HTTP header read deadline (`408 Request Timeout`), `5s` response write timeout, stale default relative-window expiry check, `Arc`-pinned window snapshots during concurrent eviction, per-model `model_benches` reconstruction preserving tool/timing counters, `.hero-banner img` shared `display` removed, `/token-dashboard` server reuse limited to default window, and `driftsort` replaced in 3 dashboard sort call sites (`sort_token_accums` insertion sort + `sort_unstable_by`).

## Verification

| Check | Result | Evidence |
| :--- | :--- | :--- |
| New crates (`Cargo.toml` / `Cargo.lock`) | PASS | `git diff --stat Cargo.toml Cargo.lock` empty (`0` new crates) |
| Release binary size delta | PASS | `9,170,976 B` -> `9,421,904 B` (`+250,928 B`, `+245.05 KiB` vs `<= 250.00 KiB` cap; `__TEXT` `8,716,288 B`, `__text` `6,505,452 B`) |
| Embedded assets + JS syntax + brand invariants | PASS | `index.html` `9,032 B`, `style.css` `11,224 B`, `app.js` `23,312 B` (`43,568 B` total); `node --check: OK`; zero `http://`/`https://` literals; zero `innerHTML` sinks; theme-adaptive `var(--p0)`..`var(--p6)` chart palette verified |
| Chrome CDP visual & geometry check | PASS | 3-surface fixture (`CLI`, `Desktop 2.0`, `IDE`) with `30` synthetic `events.jsonl` calls (`conservation.ok=true`, `16` checks): dark `CLI` `rgb(112, 163, 243)`, `Desktop 2.0` `rgb(101, 194, 156)`, `IDE` `rgb(204, 124, 94)`; light `CLI` `rgb(52, 111, 208)`, `Desktop 2.0` `rgb(43, 140, 103)`, `IDE` `rgb(181, 99, 69)`; hairline `1px` stacked bars, dark/light (`1440×960`), offline export (`file://`), top/scrolled junction crops (`12px` gap, `16px` radius), open `#fts` dropdown crop (`6px` gap, `0px` drift, `0px` chevron offset, copper check `rgb(232, 122, 66)`); `0` JS errors |
| Live local daemon (`http://127.0.0.1:4878/`) | PASS | Rebuilt binary serving `/api/health` (`200`), `/favicon.svg` (`200`, `image/svg+xml`, `#F97330`), `/app.js` (`var(--p`), `/app.css` (`#111111`/`#191919`/`#70a3f3`/`#65c29c`/`#cc7c5e`), `/api/snapshot?sync=1` (`conservation.ok=true`, `16` checks, `0` drift) |
| Cold `dashboard --days 7 --json` | PASS | `528.2 ms` wall (`telemetryMs=0.9`, `walkMs=103.5`, `parseMs=360.2`, `aggregateMs=18.5`, `totalMs=483.1`, `2,969` files; measured on `8da864b`) |
| `benchmark analyze --local --days 7 --split-usage` | PASS | `664.7 ms` (baseline `3,456.5 ms`; `425.1 ms` best measured run; measured on `8da864b`) |
| First-paint `/api/snapshot` | PASS | `12.1 ms` (`status=scanning`, `calls=515`; measured on `8da864b`) |
| Warm cached `/api/snapshot` | PASS | `1.97 ms` median (`[1.94, 2.52, 3.35, 1.97, 1.79] ms`; measured on `8da864b`) |
| Real-corpus reconciliation (`--days 7`) | PASS | `calls=515/515`, `saved=1946107/1946107`, `sessions=537/537`, `turns=87554/87554`, `conservation.ok=True`, `drift=0` (measured on `8da864b`) |
| `cargo fmt`, portability, source size, Python (24/24), Clippy, rustdoc | PASS | All exit `0`, zero warnings (`-D warnings`) |
| `cargo test --locked --no-fail-fast` | PASS | `24` suites, `265/265` tests pass (`0` failed, `0` ignored), including `stale_default_relative_window_refreshes_on_explicit_days_query` and extended mixed-model assertions |
| `cargo +1.88.0 check --locked` | PASS | Exit `0` (incremental in `target/msrv-1.88`) |
| `./evals/run_evals.sh` | PASS | 3/3 pillars (`9.40s` on `182a97b`); `agy` CLI not on `PATH` |
| Windows cross-target Clippy (`zig` / `mingw`) | NOT_RUN | Neither `zig` nor `x86_64-w64-mingw32-gcc` installed |
| `cargo-deny` | NOT_RUN | `cargo-deny` not installed |
| `agy` CLI live validation | NOT_RUN | `agy` binary not installed on `PATH` |
| Remote CI on PR #29 (review-fix commit) | PENDING | Will run after push to `origin/feat/telemetry-dashboard` |

---

# Live telemetry hardening, latency and token efficiency

Branch: `perf/live-telemetry-hardening` (base: `main`, `dbbb6b9`, v0.7.1).

Measurement rule: "after" numbers use the 0.7.1 analyzer and its marker regexes, replaying the same live calls. A renamed marker or a reclassified call is not a gain.

## Sync

- [x] Fast-forward `main` to `dbbb6b9` and delete merged local branches.
- [x] Refresh the global plugin and the T3 Code ACP link from 0.7.0 to released 0.7.1 (one binary hash on all three surfaces, saved config unchanged).
- [x] Trash the 16 leaked test spills. Four real spills stay.
- [x] Install the final candidate and check live telemetry: one binary on all three surfaces, `doctor` in sync, a search under the T3 Code home records its event there, saved config unchanged.

## Defects

- [x] `D1` `doctor` reports `ok: true` for an installed binary whose version differs from the running CLI, globally and for ACP targets.
- [x] `D2` Telemetry written under another `GEMINI_HOME` is invisible to `telemetry` and `doctor`.
- [x] `D3` `batch_search` with `queries: []` is classed `protocol_error`, while `apply_edits` with `edits: []` is `corrupted_host_args`.
- [x] `D4` `telemetry` advises `--edits-format string` while `benchmark suggest` advises `--tool-loading eager` for the same evidence.
- [x] `D5` `benchmark suggest` advises `--spill on` when spill is on by default.
- [x] `D6` `batch_search` never records `concurrency_saved_us`.
- [x] `D7` File-index and trigram caches expire after 5 s, so live calls that are minutes apart always miss.
- [x] `D8` `benchmark analyze --days N` parses every transcript on disk before it applies the time filter.
- [x] `D9` `run_checks` compact mode drops the data that a passing command prints, so agents ask for full mode.
- [x] `D10` The session-start snapshot cuts its layout in the middle and lists the first ten make targets, so the test target is often missing.
- [x] `D11` The live routing eval reads no tool call from agy 1.6, so it fails every run.
- [x] `D12` `batch_search` drops whole matches, files and enclosing blocks from a broad answer, although their line numbers would fit. The 8,800-byte cap also leaves part of the host limit unused.
- [x] `D13` The usage split compares the number of prompt-cache misses of two groups with different numbers of turns, so it reports +230% misses.
- [x] `D14` Each `git` query forks the server process, so it gets slower as the search index grows.
- [x] `D15` Preferences saved with `agy-fast config` do not reach isolated Gemini homes: T3 Code servers record telemetry after `--telemetry off` and ignore `--edits-format` and `--swarm-rules`.

Found by two independent reviews of the branch (D16-D26 are new in this branch, D27 is older):

- [x] `D16` Each ignore-rule chain copies every inherited rule and stays registered, so 2,000 directories under 3,000 root rules hold 3.6 GB, and 7 GB more after each edit of the root file (0.7.1: 15 MB). Chains now share their parent's rules, and the registry holds at most 32,768 rules: 20-29 MB.
- [x] `D17` The index rules out a file that holds `ſ` or the Kelvin sign when a character class matches it, so `[ΩKÅ]/min` stops finding `5 K/min` after the first call.
- [x] `D18` A regex that can cross lines makes the line scan quadratic: `(?s)INFO.*needle` on a 1.9 MB log takes 60 s and hits the time limit (now 0.02 s).
- [x] `D19` A compact enclosing block shows only its first match, but the answer counts as complete, so the other matches of the block disappear without a notice.
- [x] `D20` The background indexer does not count the bytes of binary files, and each new workspace starts another indexing thread.
- [x] `D21` The session hook fits its layout line in quadratic time: 20,000 top-level directories take 11 s, past the 5 s hook limit.
- [x] `D22` The `PATH` lookup that avoids a fork stops at a program that cannot start, where `execvp` tries the next entry or runs a script without `#!` with `sh`.
- [x] `D23` `doctor` reports an ACP profile as `ok` with a probed version when its configured command is missing or holds an unexpanded `${PLUGIN_ROOT}`; it probed the bundled binary instead.
- [x] `D24` `run_checks` compact mode hides data lines next to a test summary (also in 0.7.1), and reports "0 tests ran" for `go test` with one package without tests.
- [x] `D25` `run_checks` compact mode shows tokens and passwords that the spill file redacts.
- [x] `D26` A `doctor` probe that times out stops only its first process, so processes that it started keep running.
- [x] `D27` (0.7.1) `telemetry: false` behind a byte order mark is ignored, and `uninstall` skips the Swarm cleanup when the plugin directory is already gone.

## Targets

- [x] `session_start` p95 <=12 ms with 0 clamped, or the proven floor. 0 clamped. The hook adds about 5 ms to `git status`, which takes 12 ms here, 60 ms with 10,800 tracked files and 180 ms in the slowest local repository.
- [x] `benchmark analyze --local --days 2` <=850 ms with identical output.
- [x] Warm `batch_search` p95 <=5 ms, >=70% cache hits. Met for calls without a `git` query: 13.2 -> 4.2 ms in the replay of the final build, with 89% cache hits (v0.7.1: 55%). One `git` process costs more than 5 ms, so calls with one stay above it (median 11.1 -> 7.9 ms). 98 later live calls that no change was tuned on: 192 -> 14.6 ms without `git`, 64.8 -> 30.1 ms median with `git`, 89% cache hits (v0.7.1: 41%). The host load average was about 20 during this replay.
- [x] Spill + truncation + cap friction <=5%, or the proven floor. In 98 live calls that no change was tuned on: 46 (46.9%) -> 30 (30.6%). 21 of the 30 are batches of 10-20 `git` queries with 12-714 KB of output, 5 more include `git` queries, and 4 are broad searches (16 and 87 KB, or cut at the match limit). All of them exceed the 10,240 bytes that Antigravity shows. In the 479 replayed calls used for tuning: 162 (33.8%) -> 43 (9.0%); 35 of the 43 are broad searches with 12-117 KB of output.
- [x] `run_checks` full mode <=10%: compact mode must keep the stdout that callers chose `full` to see. In a replay of the live full-mode calls, at most 8% still lose a line that the caller needed. The share that agents choose shows only after new sessions.
- [x] Rules + snapshot <=650 tokens with the routing facts intact. ~1,356 -> 580 at most, or 650 with the `--swarm-rules on` block. A host or update notice adds up to 165 when it applies. Live routing eval: 14 of 18 runs pass with both rule texts.
- [x] Swarm worker coverage: workers get no MCP tools, rules or hooks from Antigravity, but they read `GEMINI.md`. In a small trial with `--swarm-rules on`, 4 of 4 workers used the CLI (3 with this block, 1 with the earlier longer one), against 0 of 4 without it and 1 of 28 in 4 days of live sessions. A worker sees the block only when it shares the workspace of its session, and a tracked `GEMINI.md` stays untouched.
- [x] Avoidable tool errors: none in the replays. The 3 errors there are the same in v0.7.1: 2 calls with arguments that the host corrupted, and 1 call with more than the 20 queries that the schema allows.
- [x] Corrupted arguments: host limit. In 9 of ~580 live calls in 5 days, the host transcript already holds `[null]`, `[0]` or `[]`, so the server never gets the data. The agents followed the rule and did not retry.
- [x] Prompt-cache gap: 1.39 points of it come from switches of the model and of Plan Mode, which drop the cached prompt. Without them, sessions with agy-fast hit more often than sessions without it (7 days). A turn after an agy-fast call misses as often as a turn after another tool.

## Accepted costs

- A cold CLI search for a broad pattern takes longer, because it now finds up to 500 matches instead of stopping at 60: 10.9 -> 22.4 ms for one query that matches 500 of 2,000 files, 25.9 -> 28.4 ms for eight mixed queries. Queries with few matches take the same time.
- A server uses more memory in a large repository: 88 -> 134 MB and 92 -> 136 MB in replays of the two largest, at most 170 MB. Small repositories use less than before (66 -> 38 MB, 44 -> 23 MB). The index and the kept file text have fixed limits (64 MiB and 32 MiB per server).

## Gate

- [x] `CHECK_REQUIRE_WINDOWS_CLIPPY=1 ./scripts/check.sh` (`61eaa4d`, 67 s, Windows cross-Clippy and MSRV 1.88.0)
- [x] `./evals/run_evals.sh` (`61eaa4d`, 3/3 pillars)
- [x] `agy plugin validate --strict`: 0 findings for a fresh install and for the installed plugin. The repository root keeps the documented warning about the root `AGENTS.md`, as on `main`.

---

# Standard-First Antigravity Integration & >=50% Install/Update Reduction

Branch: `refactor/standard-plugin-integration` (base: `main`, `577f88e`).

- [x] Remove legacy Node.js install/update/hook/cutover paths (`0` legacy `node` references in `src/phase2/{installer,updater,native_update*}` and `scripts/{install.sh,install.ps1}`) and delete `scripts/cutover.sh`.
- [x] Reduce total lines across `src/phase2/{installer,updater,native_update*}` + `scripts/{install.sh,install.ps1}` from `19,330` to `9,493` (`<= 9,665`, `-50.9%` cut across 25 files; max maintained file `657` lines `<= 1,000`).
- [x] Route global `install`/`uninstall` through official `agy plugin install`/`enable`/`uninstall` (with verification + atomic fallback), enforce `0644`/`0755` permissions, and stop duplicating `bin/agy-fast` inside staged plugin dirs.
- [x] Fix Homebrew/external `PATH` shim detection (`status: "external"` vs `"unmanaged"`), add `agyPluginSource` + Antigravity App/IDE/CLI/ACP/`workspaceShadow` surface reporting, and update UI/hook paths.
- [x] Update tests (including `s22_native_install_surface_and_lifecycle_matrix` and eval installation lifecycle checks) and repository/user docs.
- [x] Pass `./scripts/check.sh` (43s), `./evals/run_evals.sh` (3/3 pillars + `agy plugin validate --strict` 0 findings), line/grep proofs, and live workstation refresh (`./target/release/agy-fast-mcp install --force`, `"source": "antigravity"`, preserved `~/.gemini/cache/agy-fast/config.json`, stripped `launchd` `PATH` MCP + hook PASS).

## PR #24 CodeRabbit Review Hardening

- [x] Search for `SWARM_RULES_EXCLUDE_END` after `body_start` in `src/phase2/installer/rules.rs` (`#18`).
- [x] Warn on post-commit config persistence failure without aborting update completion in `src/phase2/installer/update_cmd.rs` (`#19`).
- [x] Restore commit-only `main` update notices with `notified_available_commit` deduplication in `src/phase2/updater/state.rs` (`#20`).
- [x] Use `mtime_ms: 0` in `racy_mtime_verifies_content_hash_and_evicts_on_same_size_overwrite` in `src/utils/workspace_cache.rs` (`#21`).
- [x] Match `hooks.json` executable search order and pre-check file lengths before hashing in `src/phase2/installer/doctor/trust.rs` (`#22`, Review #34 minor).
- [x] Paginate GitHub `/tags` fallback via `Link` header with host/path validation and a 10-page cap (`#23`).
- [x] Make `sync_staged_dir_in_place_atomically` atomic for forward writes and rollback (`src/phase2/installer/bundle.rs`), recognize external binaries in default shim dir (`src/phase2/installer/shims.rs`), reject all ASCII control chars including TAB in `has_control_chars` (`src/phase2/installer/cli_args.rs`).
- [x] Strip `GEMINI_HOME` from `run_agy`, verify binary SHA-256 + `rules/AGENTS.md` + restored local rules + registry presence after `agy plugin install`, guard registry entry `path` and treat failed `agy plugin list` as unconfirmed on uninstall.
- [x] Remove UTF-8 BOM and non-ASCII em-dash from `scripts/install.ps1` and align `docs/INSTALL_AND_INTEGRATION.md` with native self-updater behavior.
- [x] Run `CHECK_REQUIRE_WINDOWS_CLIPPY=1 ./scripts/check.sh` (195 Rust + 19 Python tests, Windows cross-Clippy, MSRV 1.88.0) and `./evals/run_evals.sh` (3/3 pillars + `agy plugin validate --strict` 0 findings).
- [ ] Run pre-push public scan, commit, push, resolve all 6 PR #24 review threads, publish `verification-report` artifact, and confirm green remote CI.

---

# Telemetry, trace, spill, and Windows CI hardening

Base: `main` (`d16c70f`). Branch: `fix/telemetry-and-trace-hardening` (merged via PR #25).

## Acceptance Checklist

- [x] `F1` (`src/utils/telemetry/redact.rs`): Strip `Closest match` snippet lines and `Example:` blocks before `classify_error`, prioritize `apply_edits` `hunk_miss` over body keywords, and append first `- ` failure bullet to `error_summary`.
- [x] `F2` (`src/tools/batch_search/`, `src/tools/apply_edits/mod.rs`, `src/utils/workspace_cache.rs`, `src/utils/telemetry/mod.rs`): Propagate `CallStats` across `JoinSet` tasks, `tokio::spawn` rollback path, and `spawn_blocking` workers; record `FileIndex` hits/misses in `get_or_build_content_file_index_sync` and `Skeleton` hits/misses in `symbol.rs`.
- [x] `F3` (`src/utils/telemetry/mod.rs`): Compute `raw_bytes = raw_recorded.max(emitted_bytes).max(spilled_bytes)` so spilled calls never double-count inline bytes.
- [x] `F4` (`src/phase2/installer/agy_cli.rs`, `src/phase2/updater/remote.rs`): Pass `AGY_FAST_TELEMETRY=0` to live MCP and `session-start` smoke probes.
- [x] `F5` (`src/utils/spill.rs`, `tests/wave0_utils_and_outliners.rs`): Honor `AGY_FAST_SPILL_DIR`, add `CARGO_MANIFEST_DIR` test-isolation guard to `is_spill_enabled`, align Windows `USERPROFILE` precedence in `resolve_default_spill_paths`, and fix `write_spill_file` `max_file_bytes` test argument.
- [x] `F6` (`src/utils/telemetry/mod.rs`, `src/tools/apply_edits/mod.rs`, `src/phase2/telemetry/`): Record inline `verify_us` on `apply_edits` telemetry and evaluate `telemetry-slow-*` against net latency (`total_us - verify_us`).
- [x] `F7` (`src/runtime/session_start.rs`): Detect `[snapshot capped]` and `[project capped]` (plus truncated update notices) in `wire_clamped`.
- [x] `F8` (`src/phase2/benchmark/core/`): Track `agy-fast` private spill footers (`[Full output saved:`) separately via `agy_spill_calls` alongside host `mcp_spill_calls`.
- [x] `O1` (`src/utils/host_compat.rs`, `rules/AGENTS.md`, `src/utils/rules_profile.rs`): Surface CLI 1.6+ `--cli` fallback compat guidance on `session-start` and tighten rules wording for lazy `call_mcp_tool` / disabled-MCP sessions.
- [x] `O2` (`src/phase2/benchmark/core/analyze_helpers.rs`, `src/phase2/benchmark/suggest.rs`, `src/phase2/telemetry/decisions.rs`): Surface transcript `corrupted-host-args` diagnostics, avoid redundant `--edits-format string` recommendations, and prefer `--tool-loading eager` when lazy mode causes corruption without ACP risk.
- [x] `O3` (`src/utils/snapshot.rs`, `src/utils/snapshot/layout.rs`, `src/utils/snapshot/manifests.rs`): Improve monorepo/Go/Rust priority dirs, ignore `target-*` build dirs, skip eval/bench subdirs in manifest scan, and extract `Cargo.toml` crate name.
- [x] `W1`–`W3` (`scripts/check-windows-target.sh`, `scripts/check_windows_portability.py`, `scripts/test_windows_portability.py`, `scripts/check.sh`, `AGENTS.md`, `tests/`): Add automated Windows cross-Clippy and static Windows portability gate, and fix missing `USERPROFILE` env isolation in existing cross-platform tests.
- [x] Verify with `CHECK_REQUIRE_WINDOWS_CLIPPY=1 ./scripts/check.sh`, `./evals/run_evals.sh`, and push branch to open PR with `verification-report` artifact.

---

# Compare MCP performance with INK-Q/agy-fast

Base: v0.6.0 (`8dd107d`). Reference: INK-Q/agy-fast `572a694` (0.4.0).

- [x] Compare cold startup and interleaved MCP calls on identical offline fixtures. Check results before accepting timings.
- [x] Reduce repeated search latency without skipping external change detection or changing the wire contract.
- [x] Compare against both the reference and unmodified release. Report medians, p95, trade-offs and verification.

On macOS arm64, both 60 and 120 rounds passed the result checks. Warm search median latency fell 42–52% against v0.6.0. The 120-round run measured 2.79/7.44 ms (median/p95) for one query and 2.62/5.30 ms for four. First search latency barely changed against v0.6.0. Tail latencies varied between runs. The verification artifact records both runs and all five tools. The workspace gate passed 151 Rust and 12 Python tests.

## Adopt the search, output and editing optimizations

Base: v0.5.0 (`9a560fb`). Keep one Rust crate, Rust 1.88, five MCP tools and the locked dependencies.

## PR #19 review

- [x] Protect rollback ownership, cancellation, recovery and diagnostics. Document writer compatibility.
- [x] Recheck search stamps, deadlines, catalog publication and posting limits.
- [x] Exercise startup, previews, command capture, wire limits, log filters and the push comparison.

The initial review covered 27 threads (28 findings), ten additional comments and three architecture findings. A local stdio check cancelled a guarded edit during verification and confirmed recovery. Oversized plain and escaped IDs returned errors without writing files. A temporary Git repository confirmed the push check could fetch a missing previous tip and reject oversized source.

Record verification, the new release comparison and thread status against the pushed commit in the PR artifact.

Windows Clippy rejected the borrowed creation timestamp on `1d43e1f`. Pass the optional identity to the directory check by value. Keep the Unix file handle open through cleanup and skip removal when identity is unavailable.

On `3aadd66`, Windows passed Clippy but the open write handle blocked verification from redirecting output to the edited file. Capture the creation time from the committed handle and close it before verification on non-Unix platforms. Verify that the original regression preserves the external write, reports incomplete rollback and removes unchanged creations.

## Adoption checklist

- [x] Check stable hook bytes and prefix, ignore precedence, terminal normalization, wire limits and command tails.
- [x] Compare indexed results with exact scans, including external edits, fallback paths and concurrent walks.
- [x] Preserve mixed line endings. Check revisions, safe commit and opt-in rollback, signature hints and oversized symbols.
- [x] Run the repository gate, evals, plugin validation, interleaved release measurements and docs benchmarks.
- [x] Review the public diff and commit history. Keep deployment, merge and release out of scope.

## Verification

| Check | Result |
| --- | --- |
| `./scripts/check.sh` | PASS on `3116edf`, including MSRV and 139 Rust tests |
| `./evals/run_evals.sh` | PASS on the `71b6d1e` source tree, including strict validation of a fresh install |
| `PROPTEST_CASES=4096 cargo test --locked --lib trigram::tests` | PASS on `71b6d1e` |
| `./evals/measure_docs_benchmarks.sh` | PASS on `3116edf`, 25 samples per latency metric |

The unlimited snapshot budget regression failed before the fix. All nine adoption tests passed after the fix. The benchmark script now checks the sample count for edits and commands as well as reads.

## Release comparison

`python3 scripts/bench_polyglot.py --baseline <v0.5.0> --candidate target/release/agy-fast-mcp --samples 61` compared the release binaries on macOS arm64. The measured source was `71b6d1e`. The subsequent change in `3116edf` only corrected the separate docs benchmark. The harness alternated execution order and compared warm search output byte for byte. Both builds returned all nine expected related files.

| Median latency (ms) | v0.5.0 | Candidate |
| --- | ---: | ---: |
| Warm MCP search, one query over 2,000 files | 34.34 | 7.72 |
| Warm MCP search, four queries | 37.82 | 7.99 |
| CLI search, one query | 42.27 | 47.74 |
| CLI search, eight queries | 49.08 | 50.88 |
| Related files | 153.60 | 153.33 |
| Session start | 37.00 | 31.62 |
| Transcript analysis (30 samples) | 17.06 | 18.29 |
| Outline five Rust files | 9.84 | 9.21 |
| Version | 7.04 | 7.32 |

The binary grew from 8,887,584 to 9,014,080 bytes. Size tuning applies only to `rustls` and `ureq`. Host load varied. A separate 31-sample run also showed faster warm searches, but the direction of the single CLI search and transcript changes varied.

Delivery: publish a feature PR against `main`. Record the final commit and platform checks in the PR verification report.
