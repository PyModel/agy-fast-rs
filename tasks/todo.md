# Resilient CI test runs

Branch: `chore/ci-resilient-tests` (base: `main`, `92df54e`, v0.8.0). Owner request: 2026-12-21 ("resilient CI with proper timeout and retry logic and error handler").

Trigger: release PR #34 went red on Windows from one intermittent test (`non_initial_cached_window_refreshes_and_window_cache_stays_bounded`, os error 10054 connection reset). Its rerun passed. The reset itself is diagnosed on `fix/dashboard-windows-conn-reset`, not here.

## Acceptance

- [ ] `C1` Per-test timeout: a hung test is reported slow at 60 s and killed at 3 min, on every OS and locally (`.config/nextest.toml` default profile).
- [ ] `C2` Bounded retry in CI only: up to 2 retries with exponential backoff and jitter (`ci` profile). Local runs keep 0 retries.
- [ ] `C3` A test that passes only on a retry is never silent: FLAKY in nextest output, `<flakyFailure>` in JUnit, a warning annotation and a step-summary row from `scripts/ci_test_report.py`.
- [ ] `C4` Error handling: every failed test gets an error annotation with attempts and first error lines. A missing or malformed JUnit report after the test step ran is an error, not a pass. The JUnit file is uploaded per OS.
- [ ] `C5` Test inventory parity: nextest lists the same 289 tests as `cargo test`. Doctests still run (`cargo test --doc`).
- [ ] `C6` The whole run ends inside the 15 min step timeout (13 min nextest global timeout), so the report is still written when tests hang.
- [ ] `C7` `check.sh` uses nextest when installed (CI requires it with `CHECK_REQUIRE_NEXTEST=1`) and falls back to `cargo test`. `AGENTS.md` matches.
- [ ] `C8` Full gate `./scripts/check.sh` passes locally; CI passes on Linux, macOS and Windows.

## Decisions

- Retrying tests conflicts with the "never hide a failure" rule. The owner asked for retries, so they are bounded (2), limited to CI, and every flaky pass is reported. The flaky test still needs a root-cause fix.
- Infrastructure retries already exist and stay as they are: `CARGO_NET_RETRY=5`, the MSRV toolchain install loop, `retry_with_timeout` for cargo-deny in `check.sh`, and `ci-retry.yml` for runner starvation.

## Evidence

- Inventory: `cargo test --all-features` 289 passed; `cargo nextest list --all-features` 289 tests; 0 doctests.
- Local timing (M5 Max): `cargo test` 78 s wall; `cargo nextest run --profile ci` 13.9 s wall, 289 passed. Slowest test 12.7 s (`eval_pillar1_manifest_autoinstall_and_agy_integration`).
- Scratch crate, nextest 0.9.154, `ci` profile: a test that fails on attempt 1 passes on attempt 2 and is written as `<flakyFailure>`; a deterministic failure fails all 3 attempts; a 30 s sleep with a 1 s period and terminate-after 2 is killed on each attempt and reported as `test timeout`.
