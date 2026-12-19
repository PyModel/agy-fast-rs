<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="assets/banner-light.svg" />
    <img alt="agy-fast-rs — Pure-Rust MCP Server & CLI Accelerator for Google Antigravity" src="assets/banner.svg" width="100%" />
  </picture>
</p>

<p align="center">
  <a href="https://github.com/PyModel/agy-fast-rs/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/PyModel/agy-fast-rs/ci.yml?branch=main&style=flat-square&logo=githubactions&logoColor=white&label=CI" alt="CI" /></a>
  <a href="https://pymodel.github.io/agy-fast-rs/"><img src="https://img.shields.io/badge/Docs%20%26%20Benchmarks-GitHub%20Pages-1A88FF?style=flat-square&logo=githubpages&logoColor=white" alt="Docs & Benchmarks" /></a>
  <a href="https://github.com/PyModel/agy-fast-rs/releases"><img src="https://img.shields.io/github/downloads/PyModel/agy-fast-rs/total?style=flat-square&logo=github&logoColor=white&label=Downloads&color=1A88FF" alt="Downloads" /></a>
  <a href="https://github.com/PyModel/agy-fast-rs/releases/latest"><img src="https://img.shields.io/github/downloads/PyModel/agy-fast-rs/latest/total?style=flat-square&logo=github&logoColor=white&label=Latest%20Downloads&color=0EA5E9" alt="Latest Release Downloads" /></a>
  <a href="https://github.com/PyModel/homebrew-tap"><img src="https://img.shields.io/badge/Homebrew-pymodel%2Ftap%2Fagy--fast--rs-FBB040?style=flat-square&logo=homebrew&logoColor=black" alt="Homebrew: pymodel/tap/agy-fast-rs" /></a>
  <a href="https://github.com/PyModel/agy-fast-rs/releases"><img src="https://img.shields.io/github/v/release/PyModel/agy-fast-rs?include_prereleases&style=flat-square&logo=github&logoColor=white&label=Release&color=0F172A" alt="Release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/PyModel/agy-fast-rs?style=flat-square&label=License&color=22C55E" alt="License: MIT" /></a>
  <a href="https://github.com/PyModel/agy-fast-rs/stargazers"><img src="https://img.shields.io/github/stars/PyModel/agy-fast-rs?style=flat-square&logo=github&logoColor=white&label=Stars&color=F59E0B" alt="GitHub Stars" /></a>
</p>

<p align="center">
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-1.88%2B%20%7C%20Edition%202024-DEA584?style=flat-square&logo=rust&logoColor=black" alt="Rust 1.88+ Edition 2024" /></a>
  <a href="docs/INSTALL_AND_INTEGRATION.md"><img src="https://img.shields.io/badge/Google%20Antigravity-App%20%7C%20IDE%20%7C%20agy%20CLI-1A88FF?style=flat-square&logo=google&logoColor=white" alt="Google Antigravity & agy CLI" /></a>
  <a href="docs/INSTALL_AND_INTEGRATION.md"><img src="https://img.shields.io/badge/Gemini%204-Neon-00E5FF?style=flat-square&logo=googlegemini&logoColor=black" alt="Gemini 4 Neon" /></a>
  <a href="docs/INSTALL_AND_INTEGRATION.md"><img src="https://img.shields.io/badge/Gemini%204-Carbon-334155?style=flat-square&logo=googlegemini&logoColor=white" alt="Gemini 4 Carbon" /></a>
  <a href="docs/CLI_AND_CONFIG.md"><img src="https://img.shields.io/badge/MCP-JSON--RPC%202.0%20stdio-6366F1?style=flat-square" alt="MCP JSON-RPC 2.0 stdio" /></a>
  <a href="docs/ARCHITECTURE.md"><img src="https://img.shields.io/badge/Zero-Node.js%20%7C%20OpenSSL%20%7C%20unsafe-0F151A?style=flat-square" alt="Zero Node.js, OpenSSL, unsafe" /></a>
</p>

A single-binary, pure-Rust MCP server, CLI accelerator, and self-contained Antigravity plugin (`agy-fast-mcp`) maintained by Elkaix — PyModel LLC.

Batching multiple searches, edits, outlines, slices, and verification checks into one call reduces round-trip tool latency with zero Node.js or OpenSSL runtime dependencies.

## One-Command Auto-Install (Antigravity App, IDE, and `agy` CLI)

### macOS & Linux

```sh
curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh | bash
```

### Homebrew (macOS & Linux)

```sh
brew install pymodel/tap/agy-fast-rs
agy-fast install
```

### Windows (PowerShell)

```powershell
powershell -ExecutionPolicy ByPass -c "irm https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.ps1 | iex"
```

### From a Local Binary or Source Checkout

`agy-fast-mcp` embeds its full plugin bundle (`plugin.json`, `mcp_config.json`, `hooks.json`, `rules/AGENTS.md`, icons, and license), so `install` works from any directory without a git checkout:

```sh
# Build from source (requires Rust 1.88.0+)
git clone https://github.com/PyModel/agy-fast-rs.git
cd agy-fast-rs
./scripts/install.sh --from-source

# Or run the built binary directly from anywhere
./target/release/agy-fast-mcp install --bin-shim
```

After installation:

- **Antigravity CLI (`agy`)**: Start a new `agy` session and verify with `/plugin` and `/mcp`.
- **Antigravity Desktop / IDE**: Open **Customizations > Installed** and confirm **agy-fast** is enabled.
- **Health check**: Run `agy-fast doctor` (or `agy-fast doctor --json`). On Windows, pass `-AddToPath` to `.\scripts\install.ps1` and open a new terminal first, or invoke `& "$env:USERPROFILE\.gemini\config\plugins\agy-fast\bin\agy-fast-mcp.exe" doctor` directly.

See [Install & Integration Guide](docs/INSTALL_AND_INTEGRATION.md) for workspace installs (`--project`), Homebrew / `cargo-dist`, `agy plugin install`, SLSA provenance verification, upgrades, and clean uninstall.

## Five Batched MCP Tools

| Tool | Purpose | Key Bounds |
| :--- | :--- | :--- |
| `batch_search` | Run 1–20 `text`, `regex`, `symbol`, `related`, `glob`, `fuzzy`, or read-only `git` queries in one call | 1–20 queries, `<= 8.8 KB` inline cap |
| `apply_edits` | Apply 1–50 multi-hunk edits or file creations atomically (or `bestEffort: true`), with optional `dryRun`, `diff`, and inline `verify` | `create` XOR `hunks`, scoped to `cwd` |
| `quick_outline` | Extract symbol tables or compact skeletons across multiple files | Up to 40 files, `<= 8.8 KB` inline cap |
| `read_slices` | Read targeted symbol bodies, line ranges, and outlines in one call | Up to 30 targets, `<= 8.8 KB` inline cap |
| `run_checks` | Execute 1–12 checks concurrently with compact filtering, `CI=1`, `failFast`, and spill-to-disk for large logs | 1–12 commands, 150s shared budget |

## Verification & Evals

Run the canonical workspace gate (`bash -n`, `rustfmt`, `clippy -D warnings`, `cargo-deny`, `rustdoc -D warnings`, all unit/integration/eval tests, and MSRV `1.88.0`):

```sh
./scripts/check.sh
```

Run the 4-pillar deterministic evaluation suite and live `agy plugin validate` check:

```sh
./evals/run_evals.sh
```

## Documentation (Diátaxis)

- **How-To Guides**
  - [Install & Integration Guide](docs/INSTALL_AND_INTEGRATION.md) — macOS/Linux/Windows auto-install, Antigravity App/IDE/`agy` CLI/ACP setup, upgrades, rollback, and uninstall
  - [Termux Compatibility Guide](https://github.com/PyModel/agy-fast-rs/blob/main/docs/TERMUX.md) — running pure-Rust `agy-fast-rs` on Android Termux
  - [Troubleshooting Runbook](docs/TROUBLESHOOTING.md) — macOS `launchd` `PATH`, Windows `cmd.exe`/file locks, `agy plugin validate`, ACP eager mode, and local rule hygiene
- **Reference**
  - [CLI, MCP Tools, and Configuration Reference](docs/CLI_AND_CONFIG.md) — binary modes, installer flags, MCP tools, environment variables, and manifest contracts
  - [Evaluations & Benchmarks](docs/EVALS.md) — 4-pillar eval suite, declarative datasets, offline CI gating, and live `agy` CLI `pass@k`/`pass^k` harness
- **Explanation & Research**
  - [Architecture & Security](docs/ARCHITECTURE.md) — single-binary dispatch, embedded bundle, atomic stage-and-swap, and security boundaries
  - [Research Report: Antigravity Plugins & MCP Evals](docs/research/antigravity-plugin-and-evals.md) — primary-source synthesis and design trade-offs
- **Project Governance**
  - [Agent & Development Guide](AGENTS.md) · [Contributing](CONTRIBUTING.md) · [Security Policy](SECURITY.md) · [Changelog](CHANGELOG.md)

## License

MIT — see [LICENSE](LICENSE).

Copyright (c) 2026 Elkaix — PyModel LLC. Portions derived from the original TypeScript implementation of `agy-fast` (Copyright (c) 2026 agy-fast contributors).
