# agy-fast-rs

A single-binary, pure-Rust MCP server and CLI tool accelerator for Google Antigravity, maintained by Elkaix — PyModel LLC.

Batching multiple searches, edits, outlines, slices, and verification checks into one call reduces round-trip tool latency with no Node.js or OpenSSL runtime dependencies.

## Features

- **Five batched MCP tools:** `batch_search`, `apply_edits`, `quick_outline`, `read_slices`, and `run_checks`.
- **Single multi-mode binary (`agy-fast-mcp`):** MCP stdio server (NDJSON and `Content-Length`), `--cli` runner for subagents and scripts, `session-start` workspace snapshot hook, `benchmark` transcript analyzer, `updater`, and `installer`.
- **Pure-Rust & hardened:** `unsafe_code = "forbid"`, pure-Rust TLS (`rustls`), `O_NOFOLLOW` bounded regular-file reads, explicit-stack lexical path normalization, strict HTTPS redirect validation, bounded MCP framing/concurrency, RAII process-group cleanup, and atomic read-only rollback.

## Quick Start

### Build from source

Requires Rust `1.88.0+` (workspace pins `1.100.1` via `rust-toolchain.toml`):

```sh
git clone https://github.com/PyModel/agy-fast-rs.git
cd agy-fast-rs
cargo build --release --locked --bin agy-fast-mcp
```

### Verify the binary

```sh
./target/release/agy-fast-mcp --help
./target/release/agy-fast-mcp --cli outline Cargo.toml
```

Expected output from `--cli outline Cargo.toml`:

```text
## Outline: Cargo.toml (80 lines)
(no top-level symbols detected)
```

### Install as an Antigravity plugin

```sh
# Preview cutover changes (dry run)
./scripts/cutover.sh

# Apply atomic cutover to ~/.gemini/config/plugins/agy-fast
./scripts/cutover.sh --yes
```

To revert to backed-up configs, run `./scripts/cutover.sh --rollback`.

## Verification

Run the canonical workspace gate (shell syntax, `rustfmt`, `clippy -D warnings`, `cargo-deny`, `rustdoc -D warnings`, `cargo test`, and MSRV `1.88.0` check):

```sh
./scripts/check.sh
```

## Documentation

- [CLI, MCP Tools, and Configuration](docs/CLI_AND_CONFIG.md)
- [Agent & Development Guide](AGENTS.md)
- [Contributing](CONTRIBUTING.md)
- [Security Policy](SECURITY.md)
- [Changelog](CHANGELOG.md)

## License

MIT — see [LICENSE](LICENSE).

Copyright (c) 2026 Elkaix — PyModel LLC. Portions derived from the original TypeScript implementation of `agy-fast` (Copyright (c) 2026 agy-fast contributors).
