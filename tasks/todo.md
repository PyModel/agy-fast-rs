# Resilient CI and the flakes behind it

Owner requests (2026-12-21): find why release PR #34 failed on Windows; build "resilient CI with proper timeout and retry logic and error handler"; fix the ETXTBSY flake on PR #36; "fix all issues found robustly".

This file is the single record for the branches off `main` `92df54e`:

| Branch | PR | Scope |
|---|---|---|
| `chore/ci-resilient-tests` | #37 (merged `9842fa0`) | C: timeouts, retries, reporting |
| `fix/etxtbsy-spawn-retry` | #38 (merged `16e5160`) | E: ETXTBSY race |
| `fix/strict-dir-test-root` | #39 (merged `d0af4b4`) | Root-only test assumption found by `E1` |
| `fix/dashboard-windows-conn-reset` | #41 (merged `8dbae82`) | D1-D3: dashboard test and server findings |
| `fix/dashboard-racy-transcript-cache` | this PR | D4: stale transcript cache found by the #41 loop |

## Acceptance

- [x] `C1` Per-test timeout: slow at 60 s, killed at 190 s (3 x 60 s + 10 s grace), locally and in CI.
- [x] `C2` Bounded retry in CI only: 2 retries, exponential backoff with jitter. Local runs keep 0 retries.
- [x] `C3` A test that passes only on retry is never silent: FLAKY in nextest output, `<flakyFailure>` in JUnit, a warning annotation and a step-summary row. Seen working on PR #37's Windows job.
- [x] `C4` Error handling: an error annotation per failed test; a missing or malformed report after tests started is an error; a failed run whose report lists no failure is an error; tests that never started give a notice.
- [x] `C5` Inventory parity: 289 tests under `cargo test` and nextest (244 on Windows, where Unix-only tests are compiled out); doctests run separately (0 today).
- [x] `C6` Timeouts nest: one hung test (3 x 190 s + backoff, about 9.6 min) < 11 min global timeout < 13 min CI Test step (tests prebuilt) < 15 min `check.sh` test step < 25 min gate step.
- [x] `C7` `check.sh` uses nextest when installed (CI requires it) and falls back to `cargo test`; stale reports are removed before a run. `AGENTS.md` matches.
- [x] `C8` CI green on Linux, macOS and Windows for the final head.
- [x] `E1` Every process start that may run a just-written executable retries ETXTBSY only, bounded at about 0.8 s: installer and updater capture path, background update spawn, async tool spawn, and the 13 test files that create executables.
- [x] `D1` `warm_corpus_cache_refresh_completes_under_20ms` and the SSE push test stop failing under load and keep a time budget.
- [x] `D2` The dashboard connection counter cannot leak when a connection thread fails to start.
- [x] `D3` The #34 connection reset (os error 10054) is reproduced and fixed, or reported as unreproduced with the diagnostics kept.
- [x] `D4` A transcript read during a write can never stay cached: a file whose length and mtime match a torn read is parsed again until it has been quiet for 2 s.

## Decisions

- Retrying tests conflicts with the "never hide a failure" rule. The owner asked for retries, so they are bounded (2), CI only, and every flaky pass is reported. A flaky test still needs a root-cause fix (`D1`).
- `D1` measures the best of 5 warm refreshes. One wall-clock sample also measured scheduler noise; a refresh that re-parses files is slow every time, and every refresh must still re-parse 0 files. The budget is 20 ms, and 40 ms on Windows: there the per-file metadata calls alone took 20-23 ms warm (cold 34-44 ms) on idle runners. A ratio against the same run's cold time did not separate the two on Windows and was dropped.
- The SSE test pushes 3 events and applies its 200 ms budget to the fastest push. Every push must still arrive with exact totals.
- `D3`: the server ends every connection with a lingering close (`shutdown(Write)`, then a drain bounded at 500 ms and 256 KiB), so Windows does not send RST over a response the client has not read. The 503 path uses a nonblocking variant so the accept loop never waits.
- `D2`: an `HttpSlot` guard owns the `active_http` count and releases it on drop, also when the thread fails to start.
- The temporary Windows loop workflow and the server diagnostics were removed before review. The `http_request` test helper keeps its stage, sequence and elapsed-time context.
- `D4` follows git's racily-clean rule: an entry read less than 2 s after the file's mtime, or with an mtime later than the read, is not trusted, so the next refresh parses it again. A file being written changes length anyway, so the extra cost is one parse per refresh for 2 s after the last write. A parse with an unchanged result is not a change, so no extra version bump or SSE push.
- Infrastructure retries already exist and stay: `CARGO_NET_RETRY=5`, the MSRV toolchain install loop, `retry_with_timeout` for cargo-deny, `ci-retry.yml` for runner starvation.

## Evidence

- Local (M5 Max): `cargo test` 78 s wall; `cargo nextest run --profile ci` 13.9 s. Slowest test locally 12.7 s; on the macOS Intel CI runner 130.5 s (`eval_pillar1_manifest_autoinstall_and_agy_integration`), so the 190 s kill has 1.45x headroom there.
- PR #37 first CI run: all jobs PASS; Windows reported `warm_corpus_cache_refresh_completes_under_20ms` as FLAKY 3/3 with the warning annotation.
- Scratch crate, nextest 0.9.154: flaky test written as `<flakyFailure>`; deterministic failure fails 3 attempts; a hung test is killed each attempt and reported as `test timeout`; a global-timeout cut still writes JUnit.
- Scaled hang through `check.sh` (temporary test, 40 s global timeout): nextest cut the hung test between retries and left it out of JUnit (289/290 reported, all passed). That gap led to the `--run-outcome` check, which now reports it as an unexplained failure.
- `E1`: in `rust:1.100-bookworm`, a script held open for writing fails to start with ETXTBSY and starts once the writer closes; the full Linux suite passes as a non-root user. As root, `strict_dir::heals_0300_dir_in_trusted_parent_and_rejects_world_writable_parent` failed because root bypasses the permission check (fixed by #39).
- `D3` first loops: 200 whole-binary and 200 single-test Windows runs gave 0 resets. The whole-binary runs found `D1` (10/200, 20.2-28.6 ms).
- `D3` red proof: a new test sends 256 KiB of headers and expects the 431. Before the fix, 2000 Windows runs gave 20 resets (`576ab9e`); after it, 0 in 2000 (`d6ec275`) and 0 in 2000 (`a7ecbe0`).
- `D3` limit: #34's reset on an ordinary request was never reproduced (0 in more than 6000 Windows runs). The lingering close covers that path too, but there is no red proof for it.
- `D1` on `a7ecbe0` (2000 Windows runs): warm over 20 ms 4 times (cold 34-44 ms); SSE over 200 ms 2 times (224 and 311 ms). `add5ea8` (40 ms Windows warm budget, SSE best of 3), 2000 Windows runs: 0 resets, 0 warm, 0 SSE over budget.
- `D4` found by the same `add5ea8` loop: `concurrent_polling_never_poisons_cached_snapshot_on_refresh` failed 1 in 2000 and held the step-2 total (2400, expected 2900) for 5 s. The snapshot and version code is correct; the corpus cache kept a read whose length and mtime equal the finished file. Red proof: `recently_modified_file_is_parsed_again_with_unchanged_metadata` rewrites a file with the same length and mtime; before the fix the cache parsed 0 files and kept the old session.
- `D4` limit: the Windows read that produced the metadata/content mismatch was not reproduced directly; the unit test forces the same cache state. A Windows loop at 1 in 2000 would need far more runs than 2000 to show the fix.
