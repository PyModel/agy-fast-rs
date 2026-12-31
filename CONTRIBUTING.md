# Contributing to agy-fast-rs

English | [简体中文](docs/zh-CN/CONTRIBUTING.md)

Thank you for contributing to `agy-fast-rs`.

## Prerequisites

- Rust `1.101.0` (pinned in `rust-toolchain.toml`, also the MSRV, with `clippy` and `rustfmt`)
- `cargo-deny` (`brew install cargo-deny` or `cargo install --locked cargo-deny@0.22.3`)

## Verification

Run the canonical gate before opening a pull request:

```sh
./scripts/check.sh
```

This runs:
1. `bash -n scripts/check.sh scripts/install.sh`
2. `cargo fmt --all -- --check`
3. `cargo clippy --all-targets --all-features --locked -- -D warnings`
4. `cargo deny --locked check`
5. `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked`
6. `cargo test --locked`
7. `cargo +1.101.0 check --locked`, skipped when the active `rustc` is already the MSRV (the pinned default), because the earlier steps then compiled with it. Set `CHECK_FORCE_MSRV=1` to run it anyway.

## Code Standards

- Edition 2024, MSRV `1.101.0`, `#![forbid(unsafe_code)]` enforced via `Cargo.toml`.
- `#[optimize(size)]`, `#[optimize(speed)]` and `#[optimize(none)]` are stable from Rust `1.101.0`, the MSRV, so use them without `#![feature(optimize_attribute)]` and without a nightly toolchain. The `[profile.*]` settings in `Cargo.toml` set the baseline. Add `#[optimize(size)]` to a cold path (startup, errors, rarely called commands) and `#[optimize(speed)]` to a hot path only when call frequency, a profile, or a size limit justifies the override, and check the effect with a benchmark or the binary size, because inlining and LTO change it. `#[optimize(none)]` is a debugging aid: remove it before you open the pull request.
- Production code forbids `unwrap`, `expect`, `panic!`, `todo!`, `unimplemented!`, `dbg!`, and `#[allow]`. Use `#[expect(lint, reason = "...")]` only on the smallest item when a suppression is strictly required.
- Add regression tests for every bug fix and security hardening change. All tests must run offline against temporary directories.
- Use Conventional Commits (`feat:`, `fix:`, `docs:`, `refactor:`, `test:`, `chore:`). They set the next version: `feat` gives a minor version and `fix` a patch. Add `!` (`fix(doctor)!:`) when an exit code, flag, JSON key or saved setting changes, which also gives a minor version before 1.0. A release is also a minor version from 15 fixes on, or from two big changes on: `fix`, `perf`, `refactor` or `security` commits that each change at least 500 lines in `src/` (`scripts/release_config.py`). Each push to `main` updates the open release PR and its version.
- When you change a document or text on the site, update its Chinese version too (see [Evaluations & Benchmarks](docs/EVALS.md#chinese-translation)). If you do not write Chinese, say so in the pull request.
