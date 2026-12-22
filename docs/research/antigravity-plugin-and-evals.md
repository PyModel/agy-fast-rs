# Research Report: Antigravity Plugin Integration, Auto-Installers, Documentation, and MCP Evals

English | [简体中文](../zh-CN/research/antigravity-plugin-and-evals.md)

*Prepared via `/research-stack` (Investigate mode). Date: 2026-12-18.*

## 1. Executive Overview

Building a clean, robust Antigravity + `agy` CLI plugin integration for a pure-Rust MCP server (`agy-fast-rs`) rests on four verified platform mechanics. First, Antigravity App, Antigravity IDE, and `agy` CLI share `~/.gemini/config/plugins/<dir>/` globally (and `.agents/plugins/<dir>/` per workspace), but **do not expand `${PLUGIN_ROOT}` inside `mcp_config.json` `"command"`** and execute `hooks.json` through `sh` on Unix and `cmd.exe` on Windows ([S1], [S2], [S3]). Second, macOS GUI apps inherit a stripped `launchd` `PATH`, so installed plugins must pin the concrete absolute binary path in `mcp_config.json` while keeping the source repo's `mcp_config.json` portable (`"agy-fast-mcp"`) ([S1], [S7], [S8]). Third, standalone binaries distributed via `cargo-dist` or Homebrew need compile-time embedded plugin assets and fail-closed SHA-256 bootstrap scripts to auto-install cleanly from any directory ([S5], [S6]). Fourth, production MCP tool evaluation requires separating deterministic offline CI regression evals (protocol, schema, safety, cold/warm latency, token budgets) from stochastic model-in-the-loop evals scored with `pass@k` and `pass^k` ([S9], [S10], [S11]).

**Overall confidence:** High (all load-bearing Antigravity platform facts are Tier-A primary documentation corroborated by live `agy` CLI `v1.6.0`).  
**What would most change the design:** If a future Antigravity release adds `${PLUGIN_ROOT}` expansion inside `mcp_config.json` `"command"` or native cross-platform binary packaging inside the Antigravity Marketplace, the concrete-path rewrite step during copy-install could simplify to a portable relative command.

---

## 2. Analysis by Dimension

### 2.1 Antigravity Plugin, MCP, Hook, and `agy` CLI Contracts
- **Shared cross-surface plugin root:** Global plugins live in `~/.gemini/config/plugins/<dir>/` (`%USERPROFILE%\.gemini\config\plugins\<dir>\` on Windows) and workspace plugins in `.agents/plugins/<dir>/`. Plugins installed in Antigravity App automatically appear in `agy` CLI and vice versa ([S1], [S2]).
- **Strict `plugin.json` schema:** Official v1 schema at `https://antigravity.google/schemas/v1/plugin.json` (`additionalProperties: false`, kebab-case `name`, up to 3 `suggestedPrompts`, relative `logo`, optional `$schema`, `displayName`, `version`, `description`, `author`, `homepage`, `repository`, `license`, `keywords`) ([S1]).
- **`${PLUGIN_ROOT}` expansion boundary (load-bearing):** Both `build-plugins.md` ([S1]) and live `agy plugin validate --strict` (`v1.6.0`) confirm `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` are expanded only in `args`, `env`, and `cwd` — **never in `command`**. Putting `${PLUGIN_ROOT}/bin/agy-fast-mcp` in `command` triggers a strict validation warning and breaks launch.
- **Cross-platform hooks:** `hooks.json` runs with `cwd = <plugin_dir>` through `sh` on macOS/Linux and `cmd.exe` on Windows; non-zero exit codes or malformed JSON fail open ([S3]). POSIX `for ... do ... done` loops fail on Windows `cmd.exe`.
- **Enablement & config safety:** `agy plugin enable/disable/list --json/validate --strict --json` is the sanctioned CLI surface ([S1], [S4]). Tools must never hand-edit `~/.gemini/config/config.json`, which holds concurrent user settings and permission grants.
- **Multi-tool repository warnings:** `agy plugin validate` warns on repo-root `AGENTS.md` (contributor rules not loaded by plugins). Official guidance recommends keeping `rules/AGENTS.md` for plugin rules and filtering only known multi-tool root files in repo-level CI, while running full `--strict` on installed bundles ([S1]).

### 2.2 Robust Auto-Installers & Native Rust Distribution
- **macOS GUI `launchd` `PATH` hazard (load-bearing):** GUI apps launched from Dock/Spotlight inherit `/usr/bin:/bin:/usr/sbin:/sbin` without `~/.zshrc`, Homebrew, or `~/.local/bin` ([S7], [S8]). Pinning the concrete installed binary path `<plugin_dir>/bin/agy-fast-mcp` in `mcp_config.json` eliminates `ENOENT` failures on GUI launches.
- **Fail-closed integrity:** Modern Rust CLI shell/PowerShell installers (`uv`, `cargo-dist` 0.26+) verify `.sha256` checksums before extracting archives and pair prebuilt releases with GitHub SLSA attestations (`gh attestation verify`) ([S5], [S6]).
- **Self-contained binary install:** `cargo-dist` installs the executable into `~/.local/bin` or Homebrew prefix without staging a full plugin directory tree ([S5]). Embedding the plugin bundle (`include_bytes!`/`include_str!`) makes `agy-fast-mcp install` work offline from any directory.

### 2.3 Documentation Architecture (Diátaxis)
- Separating docs into **How-To Guides** (`INSTALL_AND_INTEGRATION.md`, `TROUBLESHOOTING.md`), **Reference** (`CLI_AND_CONFIG.md`, `EVALS.md`), and **Explanation** (`ARCHITECTURE.md`) while keeping `README.md` as a concise entry portal avoids mixing flags, conceptual explanations, and quickstart steps ([S13]).

### 2.4 MCP Server & Agent Evaluation Practices (2025–2026)
- **Dual-layer eval architecture (load-bearing):** Anthropic's *"Writing effective tools for agents"* (Sep 2025) and *"Demystifying evals for AI agents"* (Jan 2026) distinguish **deterministic code-based graders** (regression suites that must stay near 100%) from **stochastic model-in-the-loop evals** measured across repeated trials with **`pass@k`** (at least one success in `k` trials) and **`pass^k`** (all `k` trials succeed; e.g., 75% per-trial yields `pass^3 ≈ 42%`) ([S9], [S10]).
- **Transport & token-budget benchmarking:** Production MCP benchmarks separate cold-start (`spawn` + `initialize` + `tools/list`) from warmed steady-state per-call latency (`p50`/`p95`) and track exact tool-definition token counts because every eager tool schema adds prefill cost on every turn ([S11], [S12]).

---

## 3. Trade-Offs and Dissent

- **Absolute path vs bare `PATH` command in `mcp_config.json`:** A bare `"agy-fast-mcp"` is portable across machines (ideal for the source repo when installed via `agy plugin install`), but breaks on macOS GUI apps under `launchd`'s stripped `PATH`. Resolving both: keep `"agy-fast-mcp"` in the repo root and write the concrete installed path during `agy-fast-mcp install`.
- **Eager vs lazy tool loading:** Eager loading removes the schema-read round-trip on frequent tools, while lazy loading reduces per-turn prompt tokens and avoids ACP `1.5.25+` eager-loading regressions [S2]. Supporting both via `--tool-loading eager|lazy` and tool profiles (`full|readonly|minimal`) lets users choose the right trade-off.
- **Python eval frameworks vs native Rust CI harness:** Tools like `mcp-eval` and `evalmcp` offer rich Python pytest ergonomics, but add a Python runtime dependency to a zero-dependency Rust repository [S11]. Implementing Pillars 1–3 as a pure-Rust offline `tests/eval_suite.rs` driven by declarative JSON datasets preserves zero-dependency CI across Linux/macOS/Windows, while Pillar 4 provides an opt-in live `agy` CLI shell harness.

---

## 4. Assumptions, Edge Cases, and Limits

- **Assumptions:** Antigravity App `v2.34+` / `agy` CLI `v1.5.x–1.6.x`; Rust MSRV `1.88.0`; GitHub Releases hosting `cargo-dist` `.tar.gz`/`.zip` + `.sha256` assets.
- **Edge cases:** Windows file locks when Antigravity holds an open handle to `agy-fast-mcp.exe` (handled via atomic in-place fallback with clear retry message); existing unmanaged user binaries in `~/.local/bin` (handled via fail-closed refusal in `shims.rs`); live `agy` CLI auth unavailable in offline CI (handled by keeping Pillar 4 opt-in and mocking `agy` in Pillar 1).
- **What would change the answer:** Native Antigravity Marketplace support for multi-platform compiled Rust binaries or `${PLUGIN_ROOT}` expansion in `mcp_config.json` `"command"`.
- **Stop reason:** Saturation (two consecutive stress-test searches added no new load-bearing claims; stayed well within research budget).

---

## 5. Takeaways

1. Pin the concrete installed binary path in installed `mcp_config.json` and keep `"agy-fast-mcp"` in repo root `mcp_config.json` (§ 2.1, § 2.2).
2. Embed the plugin bundle in `agy-fast-mcp` so standalone binaries auto-install offline from any directory (§ 2.2).
3. Emit OS-native `hooks.json` (`sh` on Unix, `cmd.exe` on Windows) with fail-open `{}` fallback (§ 2.1).
4. Enforce fail-closed SHA-256 verification in `scripts/install.sh` and `scripts/install.ps1` and never hand-edit `~/.gemini/config/config.json` (§ 2.1, § 2.2).
5. Gate every PR on deterministic Pillars 1–3 (`tests/eval_suite.rs`) and provide an opt-in Pillar 4 live `agy` CLI `pass@k`/`pass^k` harness (§ 2.4).

---

## 6. Open Questions

- **Antigravity Marketplace submission for compiled binaries:** Antigravity's Marketplace currently emphasizes remote HTTPS MCP servers and cross-platform scripts (`node`/`python3`) [S1]. Submitting `agy-fast` to the public Marketplace would require confirming partner intake support for prebuilt multi-arch Rust binaries or a thin bootstrapper.

---

## 7. Sources

- **[S1]** Google Antigravity Docs — *Build plugins* (`https://antigravity.google/docs/build-plugins.md`) — Tier A, checked 2026-12-18 (`single-source` owner spec, corroborated by live `agy` CLI `v1.6.0`).
- **[S2]** Google Antigravity Docs — *Plugins* & *Model Context Protocol (MCP)* (`https://antigravity.google/docs/plugins.md`, `https://antigravity.google/docs/mcp.md`) — Tier A, checked 2026-12-18.
- **[S3]** Google Antigravity Docs — *Hooks* (`https://antigravity.google/docs/hooks.md`) — Tier A, checked 2026-12-18.
- **[S4]** Google Antigravity Docs — *CLI commands reference* & *Marketplace* (`https://antigravity.google/docs/cli/reference.md`, `https://antigravity.google/docs/marketplace.md`) — Tier A, checked 2026-12-18.
- **[S5]** `cargo-dist` & Rust CLI distribution notes — *lumis #1463* (`https://github.com/leandrocp/lumis/issues/1463`), *linesmith-plugin* (`https://lib.rs/crates/linesmith-plugin`) — Tier B, 2025–2026.
- **[S6]** Ivan Carvalho — *Homebrew and One-Line Installers for My Rust CLI* (`https://ivaniscoding.github.io/posts/rustpackaging2`) — Tier B, 2025–2026.
- **[S7]** Zed Issue #60800 — *Custom stdio MCP servers fail to auto-start on macOS GUI launch before login shell PATH is loaded* (`https://github.com/zed-industries/zed/issues/60800`) — Tier A/B, Jul 2026.
- **[S8]** FramesField / DEV Community — *launchd's minimal PATH breaks MCP servers* (`https://dev.to/clarkbw--/launchds-minimal-path-breaks-mcp-servers-uv-command-not-found-18me`) — Tier B, 2026.
- **[S9]** Anthropic Engineering — *Writing effective tools for AI agents* (`https://www.anthropic.com/research/writing-tools-for-agents`) — Tier A, Sep 2025.
- **[S10]** Anthropic Engineering — *Demystifying evals for AI agents* (`https://www.anthropic.com/engineering/demystifying-evals-for-ai-agents`) — Tier A, Jan 2026.
- **[S11]** Braintrust / MCP-Eval — *Ultimate guide to MCP testing and evals* (`https://www.braintrust.dev/articles/ultimate-guide-mcp-testing-evals`) & *MCP Server Evaluation* (`https://mcp-eval.ai/server-evaluation`) — Tier B, 2026.
- **[S12]** MCP Codex / Microsoft Azure MCP PerformanceBenchmarks — *How to Benchmark MCP Transports* (`https://mcp-codex.com/articles/mcp-server-benchmarks-2026`) — Tier B, 2026.
- **Diátaxis Framework** — *Diátaxis Technical Documentation Guide* (`https://www.lucasaguiar.xyz/posts/diataxis-technical-documentation-guide-2026`) — Tier B, 2026.

[S1]: https://antigravity.google/docs/build-plugins.md
[S2]: https://antigravity.google/docs/plugins.md
[S3]: https://antigravity.google/docs/hooks.md
[S4]: https://antigravity.google/docs/cli/reference.md
[S5]: https://github.com/leandrocp/lumis/issues/1463
[S6]: https://ivaniscoding.github.io/posts/rustpackaging2
[S7]: https://github.com/zed-industries/zed/issues/60800
[S8]: https://dev.to/clarkbw--/launchds-minimal-path-breaks-mcp-servers-uv-command-not-found-18me
[S9]: https://www.anthropic.com/research/writing-tools-for-agents
[S10]: https://www.anthropic.com/engineering/demystifying-evals-for-ai-agents
[S11]: https://www.braintrust.dev/articles/ultimate-guide-mcp-testing-evals
[S12]: https://mcp-codex.com/articles/mcp-server-benchmarks-2026
[S13]: https://www.lucasaguiar.xyz/posts/diataxis-technical-documentation-guide-2026
