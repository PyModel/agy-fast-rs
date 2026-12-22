# Contributing to agy-fast-rs

English | [简体中文](docs/zh-CN/CONTRIBUTING.md)

Thank you for contributing to `agy-fast-rs`.

## Prerequisites

- Rust `1.100.1` (pinned in `rust-toolchain.toml`, with `clippy` and `rustfmt`)
- Rust `1.88.0` minimal toolchain (for MSRV verification):
  ```sh
  rustup toolchain install 1.88.0 --profile minimal
  ```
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
7. `cargo +1.88.0 check --locked`

## Code Standards

- Edition 2024, MSRV `1.88.0`, `#![forbid(unsafe_code)]` enforced via `Cargo.toml`.
- Production code forbids `unwrap`, `expect`, `panic!`, `todo!`, `unimplemented!`, `dbg!`, and `#[allow]`. Use `#[expect(lint, reason = "...")]` only on the smallest item when a suppression is strictly required.
- Add regression tests for every bug fix and security hardening change. All tests must run offline against temporary directories.
- Use Conventional Commits (`feat:`, `fix:`, `docs:`, `refactor:`, `test:`, `chore:`). They set the next version: `feat` gives a minor version and `fix` a patch. Add `!` (`fix(doctor)!:`) when an exit code, flag, JSON key or saved setting changes, which also gives a minor version before 1.0. From 15 fixes on, a release is always a minor version (`scripts/release_config.py`).
- When you change a document or text on the site, update its Chinese version too (see [Evaluations & Benchmarks](docs/EVALS.md#chinese-translation)). If you do not write Chinese, say so in the pull request.
