# Standard-First Antigravity Integration & >=50% Install/Update Reduction

Branch: `refactor/standard-plugin-integration` (base: `main`, `d16c70f`).

- [x] Remove legacy Node.js install/update/hook/cutover paths (`0` legacy `node` references in `src/phase2/{installer,updater,native_update*}` and `scripts/{install.sh,install.ps1}`) and delete `scripts/cutover.sh`.
- [x] Reduce total lines across `src/phase2/{installer,updater,native_update*}` + `scripts/{install.sh,install.ps1}` from `19,330` to `9,493` (`<= 9,665`, `-50.9%` cut across 25 files; max maintained file `657` lines `<= 1,000`).
- [x] Route global `install`/`uninstall` through official `agy plugin install`/`enable`/`uninstall` (with verification + atomic fallback), enforce `0644`/`0755` permissions, and stop duplicating `bin/agy-fast` inside staged plugin dirs.
- [x] Fix Homebrew/external `PATH` shim detection (`status: "external"` vs `"unmanaged"`), add `agyPluginSource` + Antigravity App/IDE/CLI/ACP/`workspaceShadow` surface reporting, and update UI/hook paths.
- [x] Update tests (including `s22_native_install_surface_and_lifecycle_matrix` and eval installation lifecycle checks) and repository/user docs.
- [x] Pass `./scripts/check.sh` (43s), `./evals/run_evals.sh` (3/3 pillars + `agy plugin validate --strict` 0 findings), line/grep proofs, and live workstation refresh (`./target/release/agy-fast-mcp install --force`, `"source": "antigravity"`, preserved `~/.gemini/cache/agy-fast/config.json`, stripped `launchd` `PATH` MCP + hook PASS).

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
