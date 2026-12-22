# 研究报告：Antigravity 插件集成、自动安装器、文档与 MCP 评估

[English](../../research/antigravity-plugin-and-evals.md) | 简体中文

*通过 `/research-stack`（Investigate 模式）编写。日期：2026-12-18。*

## 1. 概述

要为纯 Rust MCP 服务器（`agy-fast-rs`）构建干净、稳健的 Antigravity + `agy` CLI 插件集成，需要依据四项经过验证的平台机制。第一，Antigravity App、Antigravity IDE 和 `agy` CLI 全局共用 `~/.gemini/config/plugins/<dir>/`（每个工作区则为 `.agents/plugins/<dir>/`），但**不会展开 `mcp_config.json` 的 `"command"` 中的 `${PLUGIN_ROOT}`**，并且在 Unix 上通过 `sh`、在 Windows 上通过 `cmd.exe` 执行 `hooks.json`（[S1]、[S2]、[S3]）。第二，macOS 图形应用继承的是精简的 `launchd` `PATH`，因此已安装的插件必须在 `mcp_config.json` 中固定二进制文件的具体绝对路径，同时让源码仓库的 `mcp_config.json` 保持可移植（`"agy-fast-mcp"`）（[S1]、[S7]、[S8]）。第三，通过 `cargo-dist` 或 Homebrew 分发的独立二进制文件，需要在编译时内嵌插件资源，并配合校验失败即中止的 SHA-256 引导脚本，才能在任意目录干净地自动安装（[S5]、[S6]）。第四，生产级 MCP 工具评估需要把确定性的离线 CI 回归评估（协议、schema、安全性、冷/热延迟、token 预算）与随机性的模型在环评估分开，后者用 `pass@k` 和 `pass^k` 评分（[S9]、[S10]、[S11]）。

**总体置信度：** 高（所有关键的 Antigravity 平台事实均来自 A 级一手文档，并由实际的 `agy` CLI `v1.6.0` 佐证）。  
**最可能改变设计的因素：** 如果未来的 Antigravity 版本支持在 `mcp_config.json` 的 `"command"` 中展开 `${PLUGIN_ROOT}`，或在 Antigravity Marketplace 中支持原生的跨平台二进制打包，那么复制安装时改写具体路径的步骤就可以简化为可移植的相对命令。

---

## 2. 分维度分析

### 2.1 Antigravity 插件、MCP、钩子与 `agy` CLI 约定
- **跨环境共用的插件根目录：** 全局插件位于 `~/.gemini/config/plugins/<dir>/`（Windows 上为 `%USERPROFILE%\.gemini\config\plugins\<dir>\`），工作区插件位于 `.agents/plugins/<dir>/`。在 Antigravity App 中安装的插件会自动出现在 `agy` CLI 中，反之亦然（[S1]、[S2]）。
- **严格的 `plugin.json` schema：** 官方 v1 schema 位于 `https://antigravity.google/schemas/v1/plugin.json`（`additionalProperties: false`、kebab-case 的 `name`、最多 3 个 `suggestedPrompts`、相对路径的 `logo`，可选的 `$schema`、`displayName`、`version`、`description`、`author`、`homepage`、`repository`、`license`、`keywords`）（[S1]）。
- **`${PLUGIN_ROOT}` 的展开边界（关键事实）：** `build-plugins.md`（[S1]）和实际运行的 `agy plugin validate --strict`（`v1.6.0`）都证实，`${PLUGIN_ROOT}` 和 `${PLUGIN_DATA}` 只在 `args`、`env` 和 `cwd` 中展开——**绝不在 `command` 中展开**。把 `${PLUGIN_ROOT}/bin/agy-fast-mcp` 写入 `command` 会触发严格验证警告，并导致启动失败。
- **跨平台钩子：** `hooks.json` 以 `cwd = <plugin_dir>` 运行，在 macOS/Linux 上通过 `sh`，在 Windows 上通过 `cmd.exe`；非零退出码或格式错误的 JSON 会失败放行（[S3]）。POSIX 的 `for ... do ... done` 循环在 Windows `cmd.exe` 上会失败。
- **启用方式与配置安全：** `agy plugin enable/disable/list --json/validate --strict --json` 是官方认可的 CLI 接口（[S1]、[S4]）。工具绝不能手动编辑 `~/.gemini/config/config.json`，其中保存着会被并发修改的用户设置和权限授予。
- **多工具仓库警告：** `agy plugin validate` 会对仓库根目录的 `AGENTS.md`（插件不加载的贡献者规则）发出警告。官方建议用 `rules/AGENTS.md` 存放插件规则，在仓库级 CI 中只过滤已知的多工具根文件，同时对已安装的插件包运行完整的 `--strict`（[S1]）。

### 2.2 稳健的自动安装器与原生 Rust 分发
- **macOS 图形应用的 `launchd` `PATH` 隐患（关键事实）：** 从 Dock/Spotlight 启动的图形应用继承 `/usr/bin:/bin:/usr/sbin:/sbin`，不包含 `~/.zshrc`、Homebrew 或 `~/.local/bin`（[S7]、[S8]）。在 `mcp_config.json` 中固定已安装二进制文件的具体路径 `<plugin_dir>/bin/agy-fast-mcp`，可以消除图形界面启动时的 `ENOENT` 失败。
- **失败即中止的完整性校验：** 现代 Rust CLI 的 shell/PowerShell 安装器（`uv`、`cargo-dist` 0.26+）在解压归档之前校验 `.sha256`，并为预构建版本附上 GitHub SLSA 证明（`gh attestation verify`）（[S5]、[S6]）。
- **自包含的二进制安装：** `cargo-dist` 把可执行文件安装到 `~/.local/bin` 或 Homebrew 前缀，但不放置完整的插件目录树（[S5]）。内嵌插件包（`include_bytes!`/`include_str!`）使 `agy-fast-mcp install` 可以在任意目录离线工作。

### 2.3 文档架构（Diátaxis）
- 把文档分为**操作指南**（`INSTALL_AND_INTEGRATION.md`、`TROUBLESHOOTING.md`）、**参考**（`CLI_AND_CONFIG.md`、`EVALS.md`）和**说明**（`ARCHITECTURE.md`），同时让 `README.md` 作为简洁的入口，可以避免把参数、概念说明和快速上手步骤混在一起（[S13]）。

### 2.4 MCP 服务器与智能体评估实践（2025–2026）
- **双层评估架构（关键事实）：** Anthropic 的 *"Writing effective tools for agents"*（2025 年 9 月）和 *"Demystifying evals for AI agents"*（2026 年 1 月）区分了**基于代码的确定性评分器**（必须保持接近 100% 的回归套件）与**随机性的模型在环评估**，后者通过重复试验，用 **`pass@k`**（`k` 次试验中至少成功一次）和 **`pass^k`**（`k` 次试验全部成功；例如单次成功率为 75% 时 `pass^3 ≈ 42%`）来衡量（[S9]、[S10]）。
- **传输与 token 预算基准测试：** 生产级 MCP 基准测试把冷启动（`spawn` + `initialize` + `tools/list`）与预热后每次调用的稳态延迟（`p50`/`p95`）分开，并跟踪工具定义的精确 token 数，因为每个预先加载的工具 schema 都会增加每一轮的预填充成本（[S11]、[S12]）。

---

## 3. 取舍与不同意见

- **`mcp_config.json` 中的绝对路径与裸 `PATH` 命令：** 裸命令 `"agy-fast-mcp"` 可以跨机器移植（适合通过 `agy plugin install` 安装的源码仓库），但在 `launchd` 的精简 `PATH` 下，macOS 图形应用无法使用它。兼顾两者的方法是：在仓库根目录保留 `"agy-fast-mcp"`，并在 `agy-fast-mcp install` 时写入具体的安装路径。
- **预先加载与按需加载工具：** 预先加载省去了常用工具读取 schema 的往返；按需加载减少每轮提示词的 token，并避开 ACP `1.5.25+` 预先加载的回归问题 [S2]。通过 `--tool-loading eager|lazy` 和工具方案（`full|readonly|minimal`）同时支持两者，让用户自行选择合适的取舍。
- **Python 评估框架与原生 Rust CI 工具：** `mcp-eval` 和 `evalmcp` 等工具提供丰富的 Python pytest 使用体验，但会给零依赖的 Rust 仓库增加 Python 运行时依赖 [S11]。把支柱 1–3 实现为纯 Rust 的离线 `tests/eval_suite.rs`，由声明式 JSON 数据集驱动，可以在 Linux/macOS/Windows 上保持零依赖的 CI；支柱 4 则提供需主动启用的实时 `agy` CLI shell 工具。

---

## 4. 假设、边界情况与局限

- **假设：** Antigravity App `v2.34+` / `agy` CLI `v1.5.x–1.6.x`；Rust MSRV `1.88.0`；GitHub Releases 托管 `cargo-dist` 的 `.tar.gz`/`.zip` + `.sha256` 文件。
- **边界情况：** Antigravity 持有 `agy-fast-mcp.exe` 的打开句柄时的 Windows 文件锁（通过原子的就地回退处理，并给出清晰的重试消息）；`~/.local/bin` 中已有的不受管理的用户程序（由 `shims.rs` 拒绝并中止）；离线 CI 中没有实时的 `agy` CLI 登录（支柱 4 保持主动启用，并在支柱 1 中模拟 `agy`）。
- **会改变结论的因素：** Antigravity Marketplace 原生支持多平台编译的 Rust 二进制文件，或支持在 `mcp_config.json` 的 `"command"` 中展开 `${PLUGIN_ROOT}`。
- **停止原因：** 已达饱和（连续两次压力测试式搜索没有带来新的关键结论；远未超出研究预算）。

---

## 5. 要点

1. 在已安装的 `mcp_config.json` 中固定二进制文件的具体路径，在仓库根目录的 `mcp_config.json` 中保留 `"agy-fast-mcp"`（§ 2.1、§ 2.2）。
2. 把插件包内嵌到 `agy-fast-mcp` 中，使独立二进制文件可以在任意目录离线自动安装（§ 2.2）。
3. 生成操作系统原生的 `hooks.json`（Unix 用 `sh`，Windows 用 `cmd.exe`），失败时输出 `{}` 放行（§ 2.1）。
4. 在 `scripts/install.sh` 和 `scripts/install.ps1` 中强制执行失败即中止的 SHA-256 校验，绝不手动编辑 `~/.gemini/config/config.json`（§ 2.1、§ 2.2）。
5. 用确定性的支柱 1–3（`tests/eval_suite.rs`）作为每个 PR 的门禁，并提供需主动启用的支柱 4 实时 `agy` CLI `pass@k`/`pass^k` 工具（§ 2.4）。

---

## 6. 待解决的问题

- **向 Antigravity Marketplace 提交编译好的二进制文件：** Antigravity 的 Marketplace 目前侧重远程 HTTPS MCP 服务器和跨平台脚本（`node`/`python3`）[S1]。要把 `agy-fast` 提交到公开的 Marketplace，需要确认合作伙伴接收流程是否支持预构建的多架构 Rust 二进制文件，或支持轻量的引导程序。

---

## 7. 资料来源

- **[S1]** Google Antigravity Docs — *Build plugins*（`https://antigravity.google/docs/build-plugins.md`）— A 级，核查于 2026-12-18（`single-source` 官方规范，由实际的 `agy` CLI `v1.6.0` 佐证）。
- **[S2]** Google Antigravity Docs — *Plugins* 与 *Model Context Protocol (MCP)*（`https://antigravity.google/docs/plugins.md`、`https://antigravity.google/docs/mcp.md`）— A 级，核查于 2026-12-18。
- **[S3]** Google Antigravity Docs — *Hooks*（`https://antigravity.google/docs/hooks.md`）— A 级，核查于 2026-12-18。
- **[S4]** Google Antigravity Docs — *CLI commands reference* 与 *Marketplace*（`https://antigravity.google/docs/cli/reference.md`、`https://antigravity.google/docs/marketplace.md`）— A 级，核查于 2026-12-18。
- **[S5]** `cargo-dist` 与 Rust CLI 分发笔记 — *lumis #1463*（`https://github.com/leandrocp/lumis/issues/1463`）、*linesmith-plugin*（`https://lib.rs/crates/linesmith-plugin`）— B 级，2025–2026。
- **[S6]** Ivan Carvalho — *Homebrew and One-Line Installers for My Rust CLI*（`https://ivaniscoding.github.io/posts/rustpackaging2`）— B 级，2025–2026。
- **[S7]** Zed Issue #60800 — *Custom stdio MCP servers fail to auto-start on macOS GUI launch before login shell PATH is loaded*（`https://github.com/zed-industries/zed/issues/60800`）— A/B 级，2026 年 7 月。
- **[S8]** FramesField / DEV Community — *launchd's minimal PATH breaks MCP servers*（`https://dev.to/clarkbw--/launchds-minimal-path-breaks-mcp-servers-uv-command-not-found-18me`）— B 级，2026。
- **[S9]** Anthropic Engineering — *Writing effective tools for AI agents*（`https://www.anthropic.com/research/writing-tools-for-agents`）— A 级，2025 年 9 月。
- **[S10]** Anthropic Engineering — *Demystifying evals for AI agents*（`https://www.anthropic.com/engineering/demystifying-evals-for-ai-agents`）— A 级，2026 年 1 月。
- **[S11]** Braintrust / MCP-Eval — *Ultimate guide to MCP testing and evals*（`https://www.braintrust.dev/articles/ultimate-guide-mcp-testing-evals`）与 *MCP Server Evaluation*（`https://mcp-eval.ai/server-evaluation`）— B 级，2026。
- **[S12]** MCP Codex / Microsoft Azure MCP PerformanceBenchmarks — *How to Benchmark MCP Transports*（`https://mcp-codex.com/articles/mcp-server-benchmarks-2026`）— B 级，2026。
- **Diátaxis 框架** — *Diátaxis Technical Documentation Guide*（`https://www.lucasaguiar.xyz/posts/diataxis-technical-documentation-guide-2026`）— B 级，2026。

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
