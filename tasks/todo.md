# Resilient CI and the flakes behind it

Owner requests (2026-12-21): find why release PR #34 failed on Windows; build "resilient CI with proper timeout and retry logic and error handler"; fix the ETXTBSY flake on PR #36; "fix all issues found robustly".

This file is the single record for three branches off `main` `92df54e`:

| Branch | PR | Scope |
|---|---|---|
| `chore/ci-resilient-tests` | #37 | C: timeouts, retries, reporting |
| `fix/etxtbsy-spawn-retry` | #38 | E: ETXTBSY race |
| `fix/dashboard-windows-conn-reset` | (draft) | D: dashboard test and server findings |

## Acceptance

- [x] `C1` Per-test timeout: slow at 60 s, killed at 190 s (3 x 60 s + 10 s grace), locally and in CI.
- [x] `C2` Bounded retry in CI only: 2 retries, exponential backoff with jitter. Local runs keep 0 retries.
- [x] `C3` A test that passes only on retry is never silent: FLAKY in nextest output, `<flakyFailure>` in JUnit, a warning annotation and a step-summary row. Seen working on PR #37's Windows job.
- [x] `C4` Error handling: an error annotation per failed test; a missing or malformed report after tests started is an error; a failed run whose report lists no failure is an error; tests that never started give a notice.
- [x] `C5` Inventory parity: 289 tests under `cargo test` and nextest (244 on Windows, where Unix-only tests are compiled out); doctests run separately (0 today).
- [x] `C6` Timeouts nest: one hung test (3 x 190 s + backoff, about 9.6 min) < 11 min global timeout < 13 min CI Test step (tests prebuilt) < 15 min `check.sh` test step < 25 min gate step.
- [x] `C7` `check.sh` uses nextest when installed (CI requires it) and falls back to `cargo test`; stale reports are removed before a run. `AGENTS.md` matches.
- [ ] `C8` CI green on Linux, macOS and Windows for the final head.
- [ ] `E1` Every process start that may run a just-written executable retries ETXTBSY only, bounded at about 0.8 s: installer and updater capture path, background update spawn, async tool spawn, and the 13 test files that create executables.
- [ ] `D1` `warm_corpus_cache_refresh_completes_under_20ms` stops failing under load without losing its budget.
- [ ] `D2` The dashboard connection counter cannot leak when a connection thread fails to start.
- [ ] `D3` The #34 connection reset (os error 10054) is reproduced and fixed, or reported as unreproduced with the diagnostics kept.

## Decisions

- Retrying tests conflicts with the "never hide a failure" rule. The owner asked for retries, so they are bounded (2), CI only, and every flaky pass is reported. A flaky test still needs a root-cause fix (`D1`).
- `D1` measures the best of 5 warm refreshes against the same 20 ms budget. One wall-clock sample also measured scheduler noise; a refresh that re-parses files is slow every time, and every refresh must still re-parse 0 files.
- Infrastructure retries already exist and stay: `CARGO_NET_RETRY=5`, the MSRV toolchain install loop, `retry_with_timeout` for cargo-deny, `ci-retry.yml` for runner starvation.

## Evidence

- Local (M5 Max): `cargo test` 78 s wall; `cargo nextest run --profile ci` 13.9 s. Slowest test locally 12.7 s; on the macOS Intel CI runner 130.5 s (`eval_pillar1_manifest_autoinstall_and_agy_integration`), so the 190 s kill has 1.45x headroom there.
- PR #37 first CI run: all jobs PASS; Windows reported `warm_corpus_cache_refresh_completes_under_20ms` as FLAKY 3/3 with the warning annotation.
- Scratch crate, nextest 0.9.154: flaky test written as `<flakyFailure>`; deterministic failure fails 3 attempts; a hung test is killed each attempt and reported as `test timeout`; a global-timeout cut still writes JUnit.
- Scaled hang through `check.sh` (temporary test, 40 s global timeout): nextest cut the hung test between retries and left it out of JUnit (289/290 reported, all passed). That gap led to the `--run-outcome` check, which now reports it as an unexplained failure.
- `E1`: in `rust:1.100-bookworm`, a script held open for writing fails to start with ETXTBSY and starts once the writer closes; the full Linux suite passes as a non-root user. As root, `strict_dir::heals_0300_dir_in_trusted_parent_and_rejects_world_writable_parent` fails because root bypasses the permission check (not a CI condition).
- `D3` so far: 200 whole-binary and 200 single-test Windows runs gave 0 resets. The whole-binary runs found `D1` (10/200, 20.2-28.6 ms).
