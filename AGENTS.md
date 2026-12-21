# agy-fast-rs

`agy-fast-rs` is a standalone pure-Rust MCP stdio server and CLI accelerator (`agy-fast-mcp`) for Google Antigravity, maintained by Elkaix — PyModel LLC. It has no Node.js runtime and no OpenSSL dependency.

## Build & Verify

Run the full gate before submitting any Rust or script change:

```sh
./scripts/check.sh
```

Individual commands:
- Format: `cargo fmt --all -- --check`
- Lint: `cargo clippy --all-targets --all-features --locked -- -D warnings`
- Windows cross-target Clippy & portability guardrails: `python3 scripts/check_windows_portability.py && ./scripts/check-windows-target.sh`
- Advisories & licenses: `cargo deny --locked check`
- Docs: `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked`
- Tests: `cargo nextest run --locked` plus `cargo test --doc --locked` (`check.sh` falls back to `cargo test --locked` when cargo-nextest is not installed). `.config/nextest.toml` sets a 3 min per-test kill; its `ci` profile adds up to 2 retries and reports a test that passes only on retry as flaky.
- MSRV: `cargo +1.88.0 check --locked`
- Release build: `cargo build --release --locked --bin agy-fast-mcp`

## Architecture

- `src/main.rs`, `src/lib.rs`: Binary entry and library root (`agy_fast`).
- `src/protocol/mcp.rs`: MCP stdio JSON-RPC framing (NDJSON and `Content-Length`), bounded batching, concurrency limits, and panic isolation.
- `src/runtime/`: Unified front-door dispatch (`mod.rs`), MCP tool registration (`mcp_server_core.rs`), `--cli` runner (`cli_runner.rs`), `session-start` hook (`session_start.rs`), and `routing-hook` (`routing_hook.rs`).
- `src/tools/`: `batch_search`, `apply_edits`, `read_slices`, `run_checks`.
- `src/outliners/`: Language-aware symbol and skeleton extractors.
- `src/utils/`: Shared filesystem primitives (`fs_utils.rs`), hardened `git` config args, subprocess lifecycle (`exec_utils/`), `snapshot.rs`, `swarm_rules.rs`, `spill.rs`, `error_hydrate.rs`, `host_compat.rs`, `output_filter/`.
- `src/phase2/`: `updater/`, `native_update/`, `installer/`, `telemetry/`, `dashboard/`, and `benchmark/`.
- `plugin.json`, `mcp_config.json`, `hooks.json`, `rules/AGENTS.md`, `skills/token-dashboard/SKILL.md`: Pure-Rust Antigravity plugin manifests and bundled `/token-dashboard` slash command.
- `scripts/install.sh`, `scripts/install.ps1`: Fail-closed SHA-256 bootstrap installers delegating to `agy-fast-mcp install`.

## Rust Contracts

- Rust 2024, MSRV `1.88.0`, `unsafe_code = "forbid"`.
- Clippy `all` + `pedantic` warn (denied with `-D warnings`); `unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `dbg_macro`, and `allow_attributes` are denied. Use `#[expect(lint, reason = "...")]` only when strictly required.
- Reuse `crate::utils::fs_utils` helpers (`normalize_lexical`, `read_regular_file_nofollow_bounded`, `create_strict_dir_0700`, `verify_real_dir_owned`, `random_hex_bytes`, `HARDENED_GIT_CONFIG_ARGS`, `is_native_rust_plugin_install`) instead of duplicating filesystem or git-hardening logic.
- All tests must run offline inside temporary directories. Any cross-platform test that sets `HOME` must also set `USERPROFILE`, and any Unix-only API, shell, or POSIX `file:///` URI must be gated with `#[cfg(unix)]` / `#[cfg(not(windows))]` (enforced by `scripts/check_windows_portability.py` and `scripts/check-windows-target.sh`).
- Keep `AGENTS.md` canonical and `CLAUDE.md` as a single `@AGENTS.md` import.
