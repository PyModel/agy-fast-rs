# Changelog

All notable changes to `agy-fast-rs` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - 2026-12-18

### Added
- Standalone pure-Rust MCP stdio server and CLI accelerator (`agy-fast-mcp`) with zero Node.js or OpenSSL runtime dependencies.
- Five batched MCP tools: `batch_search`, `apply_edits`, `quick_outline`, `read_slices`, and `run_checks`.
- Built-in `--cli` runner, `session-start` workspace snapshot hook, `benchmark` transcript analyzer, `updater`, and `installer` (`install`, `config`, `status`, `doctor`, `swarm-brief`).
- Defensive-design hardening across path normalization, `O_NOFOLLOW` bounded file reads, symlink/TOCTOU confinement, strict HTTPS redirect validation, MCP framing/concurrency bounds, RAII process-group cleanup, atomic read-only rollback, and OS-CSPRNG temp/spill naming.
- Property-based (`proptest`) and adversarial regression test suite (`tests/defensive_regressions.rs`).
- Pure-Rust plugin manifests (`plugin.json`, `mcp_config.json`, `hooks.json`, `rules/AGENTS.md`) and atomic `scripts/cutover.sh` with `--rollback`.
