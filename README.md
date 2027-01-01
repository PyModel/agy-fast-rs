<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/banners/agy-github-banner-dark.png" />
    <source media="(prefers-color-scheme: light)" srcset="assets/banners/agy-github-banner-light.png" />
    <img alt="AGY FAST — Built in Rust. Move faster. Use fewer tokens." src="assets/banners/agy-github-banner-dark.png" width="100%" />
  </picture>
</p>

<p align="center">
  <a href="https://github.com/PyModel/agy-fast-rs/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/PyModel/agy-fast-rs/ci.yml?branch=main&style=flat-square&logo=githubactions&logoColor=white&label=CI" alt="CI" /></a>
  <a href="https://github.com/PyModel/agy-fast-rs/releases"><img src="https://img.shields.io/github/downloads/PyModel/agy-fast-rs/total?style=flat-square&logo=github&logoColor=white&label=Release%20Downloads&color=E85A12" alt="Release Downloads" /></a>
  <a href="docs/INSTALL_AND_INTEGRATION.md"><img src="https://img.shields.io/badge/Google%20Antigravity-App%20%7C%20IDE%20%7C%20agy%20CLI-525760?style=flat-square&logo=google&logoColor=white" alt="Google Antigravity & agy CLI" /></a>
</p>

<p align="center">
  English | <a href="https://github.com/PyModel/agy-fast-rs/blob/main/README.zh-CN.md">简体中文</a>
</p>



**Built in Rust. Move faster. Use fewer tokens.**

A single-binary, pure-Rust MCP server, CLI accelerator, and self-contained Antigravity plugin (`agy-fast-mcp`) maintained by Elkaix — PyModel LLC.

[Latest Antigravity CLI release notes](upstream/AGY_CLI_CHANGELOG.md)

Batching multiple searches, edits, outlines, slices, and verification checks into one call reduces round-trip tool latency with zero Node.js or OpenSSL runtime dependencies.

## Benchmarks: Rust (`agy-fast-rs`) vs TypeScript (`agy-fast`)

Head-to-head release benchmarks against upstream [INK-Q/agy-fast](https://github.com/INK-Q/agy-fast) v0.4.0 (`572a694ec766`, Node.js v24.22.2) using 41 interleaved round-robin samples on Apple M5 Max (`Darwin arm64`) — see the [interactive benchmark portal](https://pymodel.github.io/agy-fast-rs/#vs-typescript) and raw [site/data/benchmarks.json](site/data/benchmarks.json).

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/bench-speed-vs-ts-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="assets/bench-speed-vs-ts-light.svg" />
    <img alt="Speed and peak memory benchmark comparing agy-fast-rs (Rust) to INK-Q/agy-fast (TypeScript/Node.js)" src="assets/bench-speed-vs-ts-dark.svg" width="100%" />
  </picture>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/bench-tokens-vs-ts-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="assets/bench-tokens-vs-ts-light.svg" />
    <img alt="Token savings and per-turn prompt overhead comparing agy-fast-rs to INK-Q/agy-fast TypeScript and raw file reads" src="assets/bench-tokens-vs-ts-dark.svg" width="100%" />
  </picture>
</p>

### Measured Summary (p50 & Exact Token Counts)

| Workload / Metric | TypeScript `v0.4.0` (Node.js) | Rust `v0.6.0` (`agy-fast-rs`) | Improvement |
| :--- | ---: | ---: | ---: |
| Warm `batch_search` (4 queries, 2,000 files) | `61.99 ms` | `2.99 ms` | **20.7x faster** |
| Warm `batch_search` (1 query, 2,000 files) | `26.70 ms` | `2.54 ms` | **10.5x faster** |
| Warm `quick_outline` (6 Rust files, skeleton) | `6.73 ms` | `0.68 ms` | **9.9x faster** |
| MCP cold start (`initialize`, fresh process) | `45.18 ms` | `4.75 ms` | **9.5x faster** |
| `SessionStart` hook (`session-start`) | `63.62 ms` | `22.34 ms` | **2.85x faster** |
| Cold `firstSearch` (2,000 files, fresh process) | `35.69 ms` | `21.90 ms` | **1.63x faster** |
| `read_slices` (line range) / `apply_edits` (`dryRun`) | `0.68 ms` / `0.65 ms` | `0.43 ms` / `0.44 ms` | **1.57x / 1.47x faster** |
| Peak process memory (RSS) | `58.69 MB` | `15.31 MB` | **3.83x less RAM (-73.9%)** |
| Always-on `rules/AGENTS.md` (default / compact) | `2,020 tok` (`8,078 B`) | `989 tok` / `683 tok` | **-51.1% / -66.2% tokens** |
| Combined per-turn prompt (`rules + MCP schema`) | `3,373 tok/turn` | `2,380` (default) / `1,647` (compact+min) | **-29.4% / -51.2% (-69.0k / 40 turns)** |
| Context saved vs raw file reads (`quick_outline` 6 files) | `48,322 tok` raw | `2,107 tok` skeleton | **22.9x fewer tokens (-95.6%)** |
| Context saved vs raw file reads (`read_slices` 2 symbols) | `16,943 tok` raw | `2,107 tok` slices | **8.0x fewer tokens (-87.6%)** |

The table records the v0.6.0 comparison. The default rules have since shrunk to `367 tok` (`1,468 B`), and the startup snapshot has a limit of `210 tok` (840 bytes). Each new Swarm worker gets about `75 tok` of CLI commands in its assignment. A notice about the host, an update or an oversized rule file appears only when it applies, and adds at most `165 tok`.

Reproduce both the JSON dataset and SVG charts locally:

```sh
./evals/measure_docs_benchmarks.sh --ink /path/to/INK-Q/agy-fast --samples 41
python3 scripts/generate_benchmark_charts.py
```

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

`agy-fast-mcp` embeds its full plugin bundle (`plugin.json`, `mcp_config.json`, `hooks.json`, `rules/AGENTS.md`, `skills/token-dashboard/SKILL.md`, icons, and license), so `install` works from any directory without a git checkout:

```sh
# Build from source (requires Rust 1.101.0+)
git clone https://github.com/PyModel/agy-fast-rs.git
cd agy-fast-rs
./scripts/install.sh --from-source

# Or run the built binary directly from anywhere
./target/release/agy-fast-mcp install --bin-shim
```

After installation:

- **Antigravity CLI (`agy`)**: Start a new `agy` session and verify with `/plugin` and `/mcp` (`agy-fast_fast`).
- **Antigravity Desktop / IDE**: Open **Plugins > Installed > agy-fast** (Software Engineering layout) and confirm **agy-fast** is enabled and `agy-fast_fast` is listed in the MCP tab.
- **Health check**: Run `agy-fast doctor` (or `agy-fast doctor --json`). On Windows, pass `-AddToPath` to `.\scripts\install.ps1` and open a new terminal first, or invoke `& "$env:USERPROFILE\.gemini\config\plugins\agy-fast\bin\agy-fast-mcp.exe" doctor` directly.

See [Install & Integration Guide](docs/INSTALL_AND_INTEGRATION.md) for workspace installs (`--project`), Homebrew / `cargo-dist`, `agy plugin install`, SLSA provenance verification, upgrades, and clean uninstall.

## Five Batched MCP Tools

| Tool | Purpose | Key Bounds |
| :--- | :--- | :--- |
| `batch_search` | Run 1–20 `text`, `regex`, `symbol`, `related`, `bm25`, `impact`, `glob`, `fuzzy`, or read-only `git` queries in one call (with optional `dedup` and `groupNoisy`) | 1–20 queries, `<= 9.6 KB` inline cap |
| `apply_edits` | Apply 1–50 multi-hunk edits or file creations atomically (or `bestEffort: true`), with optional `dryRun`, `diff`, and inline `verify` | `create` XOR `hunks`, scoped to `cwd` |
| `quick_outline` | Extract symbol tables or compact skeletons across multiple files | Up to 40 files, `<= 9.6 KB` inline cap |
| `read_slices` | Read targeted symbol bodies, line ranges, outlines, `delta` unchanged stubs, or QUBO-budgeted context packs (`pack`) in one call | Up to 30 targets, `<= 9.6 KB` inline cap |
| `run_checks` | Execute 1–12 checks concurrently with compact filtering, `CI=1`, `failFast`, and spill-to-disk for large logs | 1–12 commands, 150s shared budget |

`read_slices` returns a `[rev:…]` token for ranges and symbol bodies. Pass its 12 hex digits as `expectedRev` on an edit to reject stale reads. Set `rollbackOnVerifyFail: true` to restore unchanged writes after a failed `verify`. See [editing and search options](docs/CLI_AND_CONFIG.md#editing-and-search-options).

Repeated MCP searches reuse an in-memory trigram index. The index stays until a file or directory changes, and the server refreshes it in the background. One server keeps at most 64 MiB of index and 32 MiB of file text, for all workspaces together. The session hook places Git status last and skips it for subagents. Set `AGY_FAST_STABLE_PREFIX_ONLY=1` to skip it for every session.

## Live Token Dashboard (`/token-dashboard`)

Installed plugins include the `/token-dashboard` slash command (`skills/token-dashboard/SKILL.md`) for Antigravity App, IDE, and `agy` CLI. Type `/token-dashboard` to launch the loopback-only, read-only dashboard at `http://127.0.0.1:4878/`, or run it from a terminal:

```sh
agy-fast dashboard --days 30
agy-fast dashboard --export report.html --days 30
agy-fast dashboard --json --days 7
```

## Verification & Evals

Run the canonical workspace gate (script checks, changed source file size, `rustfmt`, `clippy -D warnings`, `cargo-deny`, `rustdoc -D warnings`, all unit/integration/eval tests, and MSRV `1.101.0`):

```sh
./scripts/check.sh
```

Run the three deterministic evaluation pillars and strict validation of a fresh install with `agy`:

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
  - [Contributing](CONTRIBUTING.md) · [Security Policy](SECURITY.md) · [Changelog](CHANGELOG.md)

## License

MIT — see [LICENSE](LICENSE).

Copyright (c) 2026 Elkaix — PyModel LLC. Portions derived from the original TypeScript implementation of `agy-fast` (Copyright (c) 2026 agy-fast contributors).
