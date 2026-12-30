<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/banners/agy-github-banner-dark.png" />
    <source media="(prefers-color-scheme: light)" srcset="assets/banners/agy-github-banner-light.png" />
    <img alt="AGY FAST — Rust 构建，速度更快，token 更省。" src="assets/banners/agy-github-banner-dark.png" width="100%" />
  </picture>
</p>

<p align="center">
  <a href="https://github.com/PyModel/agy-fast-rs/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/PyModel/agy-fast-rs/ci.yml?branch=main&style=flat-square&logo=githubactions&logoColor=white&label=CI" alt="CI" /></a>
  <a href="https://github.com/PyModel/agy-fast-rs/releases"><img src="https://img.shields.io/github/downloads/PyModel/agy-fast-rs/total?style=flat-square&logo=github&logoColor=white&label=Release%20Downloads&color=E85A12" alt="发布版下载量" /></a>
  <a href="docs/zh-CN/INSTALL_AND_INTEGRATION.md"><img src="https://img.shields.io/badge/Google%20Antigravity-App%20%7C%20IDE%20%7C%20agy%20CLI-525760?style=flat-square&logo=google&logoColor=white" alt="Google Antigravity 与 agy CLI" /></a>
</p>

<p align="center">
  <a href="README.md">English</a> | 简体中文
</p>

**Rust 构建，速度更快，token 更省。**

`agy-fast-mcp` 是一个纯 Rust 编写的单文件程序，同时是 MCP 服务器、CLI 加速器和自包含的 Antigravity 插件，由 Elkaix — PyModel LLC 维护。

[Antigravity CLI 最新发行说明（英文）](upstream/AGY_CLI_CHANGELOG.md)

它把多次搜索、编辑、大纲提取、切片读取和验证检查合并为一次调用，减少工具往返的延迟，运行时不依赖 Node.js 或 OpenSSL。

## 基准测试：Rust（`agy-fast-rs`）对比 TypeScript（`agy-fast`）

本项目的发布版与上游 [INK-Q/agy-fast](https://github.com/INK-Q/agy-fast) v0.4.0（`572a694ec766`，Node.js v24.22.2）直接对比，在 Apple M5 Max（`Darwin arm64`）上轮流交替运行，共采集 41 个样本。请参阅[交互式基准测试页面](https://pymodel.github.io/agy-fast-rs/?lang=zh-CN#vs-typescript)和原始数据 [site/data/benchmarks.json](site/data/benchmarks.json)。

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/bench-speed-vs-ts-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="assets/bench-speed-vs-ts-light.svg" />
    <img alt="agy-fast-rs（Rust）与 INK-Q/agy-fast（TypeScript/Node.js）的速度和峰值内存对比" src="assets/bench-speed-vs-ts-dark.svg" width="100%" />
  </picture>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/bench-tokens-vs-ts-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="assets/bench-tokens-vs-ts-light.svg" />
    <img alt="agy-fast-rs 与 INK-Q/agy-fast TypeScript 版及直接读取文件相比，节省的 token 和每轮提示词开销" src="assets/bench-tokens-vs-ts-dark.svg" width="100%" />
  </picture>
</p>

### 实测汇总（p50 与精确 token 数）

| 工作负载 / 指标 | TypeScript `v0.4.0`（Node.js） | Rust `v0.6.0`（`agy-fast-rs`） | 提升 |
| :--- | ---: | ---: | ---: |
| 预热后 `batch_search`（4 个查询，2,000 个文件） | `61.99 ms` | `2.99 ms` | **速度为 20.7 倍** |
| 预热后 `batch_search`（1 个查询，2,000 个文件） | `26.70 ms` | `2.54 ms` | **速度为 10.5 倍** |
| 预热后 `quick_outline`（6 个 Rust 文件，骨架模式） | `6.73 ms` | `0.68 ms` | **速度为 9.9 倍** |
| MCP 冷启动（`initialize`，全新进程） | `45.18 ms` | `4.75 ms` | **速度为 9.5 倍** |
| `SessionStart` 钩子（`session-start`） | `63.62 ms` | `22.34 ms` | **速度为 2.85 倍** |
| 冷启动 `firstSearch`（2,000 个文件，全新进程） | `35.69 ms` | `21.90 ms` | **速度为 1.63 倍** |
| `read_slices`（行范围）/ `apply_edits`（`dryRun`） | `0.68 ms` / `0.65 ms` | `0.43 ms` / `0.44 ms` | **速度为 1.57 倍 / 1.47 倍** |
| 进程峰值内存（RSS） | `58.69 MB` | `15.31 MB` | **内存减少到 1/3.83（-73.9%）** |
| 始终加载的 `rules/AGENTS.md`（default / compact） | `2,020 tok`（`8,078 B`） | `989 tok` / `683 tok` | **token 减少 51.1% / 66.2%** |
| 每轮提示词合计（`rules + MCP schema`） | `3,373 tok/turn` | `2,380`（default）/ `1,647`（compact+min） | **-29.4% / -51.2%（每 40 轮 -69.0k）** |
| 相比直接读取文件节省的上下文（`quick_outline`，6 个文件） | 原文 `48,322 tok` | 骨架 `2,107 tok` | **token 减少到 1/22.9（-95.6%）** |
| 相比直接读取文件节省的上下文（`read_slices`，2 个符号） | 原文 `16,943 tok` | 切片 `2,107 tok` | **token 减少到 1/8.0（-87.6%）** |

上表记录的是 v0.6.0 的对比结果。此后默认规则已缩减到 `367 tok`（`1,468 B`），启动快照的上限为 `210 tok`（840 字节）。`--swarm-rules on` 会在 `GEMINI.md` 中增加 `70 tok`。关于宿主、更新或规则文件过大的通知只在适用时出现，最多增加 `165 tok`。

在本地重新生成 JSON 数据集和 SVG 图表：

```sh
./evals/measure_docs_benchmarks.sh --ink /path/to/INK-Q/agy-fast --samples 41
python3 scripts/generate_benchmark_charts.py
```

## 一条命令自动安装（Antigravity App、IDE 和 `agy` CLI）

### macOS 与 Linux

```sh
curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh | bash
```

### Homebrew（macOS 与 Linux）

```sh
brew install pymodel/tap/agy-fast-rs
agy-fast install
```

### Windows（PowerShell）

```powershell
powershell -ExecutionPolicy ByPass -c "irm https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.ps1 | iex"
```

### 使用本地二进制文件或源码安装

`agy-fast-mcp` 内嵌了完整的插件包（`plugin.json`、`mcp_config.json`、`hooks.json`、`rules/AGENTS.md`、`skills/token-dashboard/SKILL.md`、图标和许可证），因此 `install` 可以在任意目录运行，不需要 git 源码目录：

```sh
# 从源码构建（需要 Rust 1.101.0 或更高版本）
git clone https://github.com/PyModel/agy-fast-rs.git
cd agy-fast-rs
./scripts/install.sh --from-source

# 或者在任意位置直接运行构建好的二进制文件
./target/release/agy-fast-mcp install --bin-shim
```

安装之后：

- **Antigravity CLI（`agy`）**：启动新的 `agy` 会话，用 `/plugin` 和 `/mcp`（`agy-fast_fast`）验证。
- **Antigravity 桌面 App / IDE**：打开 **Plugins > Installed > agy-fast**（Software Engineering 布局），确认 **agy-fast** 已启用，并且 MCP 标签页中列出了 `agy-fast_fast`。
- **健康检查**：运行 `agy-fast doctor`（或 `agy-fast doctor --json`）。在 Windows 上，请先给 `.\scripts\install.ps1` 加上 `-AddToPath` 参数并打开新终端，或者直接执行 `& "$env:USERPROFILE\.gemini\config\plugins\agy-fast\bin\agy-fast-mcp.exe" doctor`。

工作区安装（`--project`）、Homebrew / `cargo-dist`、`agy plugin install`、SLSA 来源证明验证、升级和完全卸载，请参阅[安装与集成指南](docs/zh-CN/INSTALL_AND_INTEGRATION.md)。

## 五个批量 MCP 工具

| 工具 | 用途 | 主要限制 |
| :--- | :--- | :--- |
| `batch_search` | 一次调用执行 1–20 个 `text`、`regex`、`symbol`、`related`、`bm25`、`impact`、`glob`、`fuzzy` 或只读 `git` 查询（可选 `dedup` 和 `groupNoisy`） | 1–20 个查询，内联上限 `<= 9.6 KB` |
| `apply_edits` | 原子地应用 1–50 个多块编辑或新建文件（也可设置 `bestEffort: true`），可选 `dryRun`、`diff` 和内联 `verify` | `create` 与 `hunks` 二选一，限于 `cwd` 之内 |
| `quick_outline` | 从多个文件中提取符号表或精简骨架 | 最多 40 个文件，内联上限 `<= 9.6 KB` |
| `read_slices` | 一次调用读取指定的符号体、行范围、大纲、`delta` 未变化存根或 QUBO 预算上下文包（`pack`） | 最多 30 个目标，内联上限 `<= 9.6 KB` |
| `run_checks` | 并发执行 1–12 项检查，支持精简过滤、`CI=1`、`failFast`，大日志写入磁盘 | 1–12 条命令，共享 150 秒预算 |

`read_slices` 会为行范围和符号体返回 `[rev:…]` 标记。在编辑中把其中的 12 位十六进制数字作为 `expectedRev` 传入，即可拒绝基于过期内容的编辑。设置 `rollbackOnVerifyFail: true` 后，如果 `verify` 失败，之后未再改动的文件会恢复到编辑前的内容。请参阅[编辑与搜索选项](docs/zh-CN/CLI_AND_CONFIG.md#编辑与搜索选项)。

重复的 MCP 搜索会复用内存中的 trigram 索引。索引在文件或目录变化之前一直有效，并由服务器在后台刷新。一个服务器为所有工作区总共最多保留 64 MiB 索引和 32 MiB 文件文本。会话钩子把 Git 状态放在最后，并对子智能体跳过它。设置 `AGY_FAST_STABLE_PREFIX_ONLY=1` 可在所有会话中跳过 Git 状态。

## 实时 token 仪表板（`/token-dashboard`）

已安装的插件为 Antigravity App、IDE 和 `agy` CLI 提供 `/token-dashboard` 斜杠命令（`skills/token-dashboard/SKILL.md`）。输入 `/token-dashboard`，即可在 `http://127.0.0.1:4878/` 打开只监听本机回环地址的只读仪表板；也可以在终端中运行：

```sh
agy-fast dashboard --days 30
agy-fast dashboard --export report.html --days 30
agy-fast dashboard --json --days 7
```

## 验证与评估

运行标准的工作区门禁检查（脚本检查、已改动源文件的大小、`rustfmt`、`clippy -D warnings`、`cargo-deny`、`rustdoc -D warnings`、全部单元/集成/评估测试，以及 MSRV `1.101.0`）：

```sh
./scripts/check.sh
```

运行三个确定性评估支柱，并用 `agy` 对全新安装做严格验证：

```sh
./evals/run_evals.sh
```

## 文档（Diátaxis）

- **操作指南**
  - [安装与集成指南](docs/zh-CN/INSTALL_AND_INTEGRATION.md) — macOS/Linux/Windows 自动安装，Antigravity App/IDE/`agy` CLI/ACP 配置，升级、回滚和卸载
  - [Termux 兼容指南](https://github.com/PyModel/agy-fast-rs/blob/main/docs/zh-CN/TERMUX.md) — 在 Android Termux 上运行纯 Rust 的 `agy-fast-rs`
  - [故障排查手册](docs/zh-CN/TROUBLESHOOTING.md) — macOS `launchd` 的 `PATH`、Windows `cmd.exe`/文件锁、`agy plugin validate`、ACP 预先加载模式和本地规则规范
- **参考**
  - [CLI、MCP 工具与配置参考](docs/zh-CN/CLI_AND_CONFIG.md) — 二进制文件的运行模式、安装器参数、MCP 工具、环境变量和清单约定
  - [评估与基准测试](docs/zh-CN/EVALS.md) — 四支柱评估套件、声明式数据集、离线 CI 门禁，以及真实 `agy` CLI `pass@k`/`pass^k` 评估工具
- **说明与研究**
  - [架构与安全](docs/zh-CN/ARCHITECTURE.md) — 单文件分发、内嵌插件包、原子的暂存与替换，以及安全边界
  - [研究报告：Antigravity 插件与 MCP 评估](docs/zh-CN/research/antigravity-plugin-and-evals.md) — 一手资料综述与设计取舍
- **项目治理**
  - [贡献指南](docs/zh-CN/CONTRIBUTING.md) · [安全政策](docs/zh-CN/SECURITY.md) · [更新日志（英文）](CHANGELOG.md)

## 许可证

MIT — 见 [LICENSE](LICENSE)。

Copyright (c) 2026 Elkaix — PyModel LLC。部分内容源自 `agy-fast` 的原始 TypeScript 实现（Copyright (c) 2026 agy-fast contributors）。
