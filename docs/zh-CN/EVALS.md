# 评估与基准测试

[English](../EVALS.md) | 简体中文

`agy-fast-rs` 使用**四支柱评估套件**，围绕现代 MCP 服务器和编程智能体的评估实践设计（依据 Anthropic 的 *"Writing effective tools for agents"* 和 *"Demystifying evals for AI agents"*，以及 MCP 传输和 schema 占用的基准测试方法）。

## 设计原则

1. **把确定性的回归评估与随机性的模型评估分开。**
   - **支柱 1–3** 完全确定、离线、快速，并作为 CI 门禁（在 Linux、macOS 和 Windows 上运行 `cargo test --test eval_suite --locked`）。它们必须保持 **100% 通过率**。
   - **支柱 4** 针对已登录的真实模型运行实际的 `agy -p --output-format json` 会话，并对重复试验同时计算 **`pass@k`**（最佳能力：`k` 次试验中至少成功 1 次）和 **`pass^k`**（一致性：`k` 次试验全部成功）。
2. **把冷启动与预热后的稳态延迟分开。**
   - 进程启动 + MCP `initialize` + `tools/list` 单独测量，与预热后每次调用的 `p50`/`p95` 分派延迟分开。
3. **直接测量工具定义和规则的 token 开销。**
   - 每个预先加载的 MCP schema 和始终加载的规则文件（`rules/AGENTS.md`）都会增加每轮的预填充成本，而且 Antigravity 会在 24,000 字节处截断规则文件。支柱 3 在每次运行时都断言精确的字节和 token 预算。
4. **让数据集保持声明式且可审查。**
   - 工具场景（`evals/datasets/tool_scenarios.json`）和真实模型路由任务（`evals/datasets/agent_routing_tasks.json`）以纯 JSON 数据集的形式保存，与运行器代码分离。

## 四个评估支柱

| 支柱 | 运行器 | 模式 | 证明的内容 |
| :--- | :--- | :--- | :--- |
| **1. 集成与协议一致性** | `tests/eval_suite.rs`（`eval_pillar1_*`） | 离线，CI 门禁 | Antigravity v1 `plugin.json` schema、内嵌插件包的独立自动安装、`mcp_config.json` 中的具体命令（无 `${PLUGIN_ROOT}`）、操作系统原生 `hooks.json` 的实际执行（`sh` / `cmd.exe`）、`AGENTS.local.md` 的保留、命令 shim 生命周期、模拟的 `agy` CLI（`enable`/`disable`/`list --json`/`validate --strict`）、`scripts/install.sh` 的 SHA-256 校验（正常情况 + 被篡改时中止）、NDJSON 与 `Content-Length` MCP 分帧 |
| **2. 声明式工具正确性与安全性** | `tests/eval_suite.rs`（`eval_pillar2_*`）+ `evals/datasets/tool_scenarios.json` | 离线，CI 门禁 | 全部 5 个 MCP 工具（`batch_search`、`quick_outline`、`read_slices`、`apply_edits`、`run_checks`）在 TS/Go/Python/Rust/YAML 测试文件上的正向和负向场景、工作区限制、编辑块有歧义时的原子回滚、强制只读 `git`、9.6 KB 溢出截断、对畸形输入的容错 |
| **3. 性能、token 预算与压缩** | `tests/eval_suite.rs`（`eval_pillar3_*`） | 离线，CI 门禁 | 冷启动延迟、预热后的稳态 `p50`/`p95` 延迟、`SessionStart` 的延迟与字节数、`tools/list` schema 的 token 占用（`full`/`readonly`/`minimal` × `standard`/`minimal`）、`rules/AGENTS.md` 的 `< 24,000 B` 上限（`default` 和 `compact`），以及批量调用压缩比（`>= 3x`） |
| **4. 真实 `agy` CLI 路由与会话记录评估** | `evals/run_live_agy_eval.sh` + `evals/datasets/agent_routing_tasks.json` | 主动启用，要求 `agy` 已登录 | 端到端的工具选择精确率/召回率、负向路由约束（单个 `read_file`、计划模式安全性）、`pass@1`、`pass@k`、`pass^k`，以及通过 `agy-fast-mcp benchmark` 得出的会话记录效率 |

## 运行离线确定性套件（本地与 CI）

### 完整评分卡 + 实际的 `agy plugin validate`

```sh
./evals/run_evals.sh
```

该脚本会：
1. 启用 `AGY_FAST_EVAL_REPORT` 运行 `tests/eval_suite.rs`，在 `evals/reports/`（已被 gitignore）下生成 JSON 和 Markdown 评分卡。只有整个套件以 0 退出，并且三个支柱测试都出现在捕获的日志中，才会把支柱 1–2 记为 `PASS`。
2. 如果已安装 `agy` CLI，则运行：
   - `agy plugin validate --json .`（只过滤文档中说明的根目录 `AGENTS.md` 多工具警告）。
   - 把内嵌插件包全新自动安装到临时的 `HOME`，然后运行 `agy plugin validate --strict <temp_plugin_dir>`（断言 **0 个错误和 0 个警告**）。

### 直接用 Cargo 执行

```sh
cargo test --test eval_suite --locked -- --nocapture
```

## 将 Rust 服务器与 INK-Q/agy-fast 对比

请使用可信的 [INK-Q/agy-fast](https://github.com/INK-Q/agy-fast) 源码目录及其打包好的 `dist/mcp-server.mjs`。
记录每个源码目录的提交和 Node 版本，并用相同的发布配置构建两个 Rust 二进制文件。

```sh
cargo build --locked --release --bin agy-fast-mcp
python3 scripts/bench_mcp.py --ink ../agy-fast \
  --baseline ../baseline/target/release/agy-fast-mcp \
  --candidate target/release/agy-fast-mcp --samples 60
```

省略 `--baseline` 则只做双方对比。Node 只用于运行参照服务器。
脚本在每一轮都会轮换服务器的顺序。它测量进程启动直到 `initialize` 完成的时间，
然后测量每个全新进程中的第一次搜索。操作系统的文件缓存保持预热状态。
另外的长期运行进程先执行一轮不计时的操作，之后每一轮依次执行内容不断变化的单查询和四查询
搜索、一次切片、五个 Python 大纲、一次编辑预览和两次 `echo` 检查。
缓存过期和刷新的成本保留在样本中。

每个服务器使用单独的临时主目录，以及相同的生成工作区，其中有 2,000 个源
文件，以及项目测试文件和被忽略的干扰文件。如果缺少预期结果、
结果文本不同，或预览写入了文件，对比就会判为失败。它会忽略切片修订标记和
检查耗时。JSON 中包含中位数和最近秩 p95（毫秒）。`p50Speedup`
大于 1 表示被测版本更快。这些测量只覆盖 MCP 延迟。

## 运行需主动启用的真实 `agy` CLI 评估（支柱 4）

要求 `PATH` 中有已登录的 `agy` CLI：

```sh
# 在隔离的临时工作区中，每个任务运行 3 次试验
./evals/run_live_agy_eval.sh --trials 3

# 只运行单个任务 ID
./evals/run_live_agy_eval.sh --trials 1 --filter batch-search
```

## 目标阈值与预算

| 指标 | 目标 / 门禁 |
| :--- | :--- |
| 确定性支柱 1–2 的通过率 | `100%`（阻断 CI） |
| 已安装插件的 `agy plugin validate --strict` 问题数 | `0` 个错误，`0` 个警告 |
| `rules/AGENTS.md` 的字节数（`default` 与 `compact`） | `< 24,000 B`（严格低于 Antigravity 截断上限） |
| 单个 MCP 工具响应的内联大小 | `<= 9,600 B` UTF-8（过大的输出写入磁盘） |
| 冷启动 `initialize` + `tools/list`（CI 上限） | `< 5,000 ms`（本地 macOS/Linux 通常为 `< 100 ms`） |
| 批量调用压缩比（`batch_search`、`apply_edits`、`run_checks`） | 往返次数减少到 1/3 以下（`>= 3.0x`） |
| 支柱 4（真实模型）的工具选择精确率 / 召回率（建议值） | 精确率 `>= 85%`，召回率 `>= 90%` |
| 支柱 4（真实模型）的一致性（核心路由任务的 `pass^3`） | `>= 80%` |

## 离线会话记录基准测试

根据历史的 Antigravity 桌面版和 `agy` CLI 会话记录，测量对真实会话的影响：

```sh
agy-fast-mcp benchmark analyze --recent 20
agy-fast-mcp benchmark surfaces --since 14d
```

## GitHub Pages 文档与可复现的基准测试

交互式文档与基准测试页面通过 `.github/workflows/docs.yml` 自动部署到 GitHub Pages：`https://pymodel.github.io/agy-fast-rs/`。README 则显示直接由 `site/data/benchmarks.json` 生成的深色/浅色 SVG 图表：

- `assets/bench-speed-vs-ts-{dark,light}.svg` — Rust 与 TypeScript（`INK-Q/agy-fast`）的延迟和峰值 RSS 对比
- `assets/bench-tokens-vs-ts-{dark,light}.svg` — 与 TypeScript 相比的每轮提示词 token 开销，以及真实仓库的上下文压缩

针对全新的本地发布构建，重新生成 `site/data/benchmarks.json`（包括与 TypeScript 的直接对比数据）和 README 中的所有 SVG 图表：

```sh
./evals/measure_docs_benchmarks.sh --ink /path/to/INK-Q/agy-fast --samples 41
python3 scripts/generate_benchmark_charts.py
```

省略 `--ink` 则只重新生成 `agy-fast-rs` 自身的发布版基准数据。更改 `rules/AGENTS.md` 之后，请运行 `./evals/measure_docs_benchmarks.sh --budgets-only`：它会刷新大小和 token 预算，这些数据不受机器负载影响。

release-please 会把版本号写入 `site/index.html`，因此每次发布也会部署该页面。页面会渲染 `CHANGELOG.md`，该文件由 `docs.yml` 复制到页面旁边。本地预览：`cp CHANGELOG.md site/ && python3 -m http.server --directory site`。

### 中文翻译

页面上的语言按钮在英文与简体中文之间切换，`?lang=zh-CN` 直接打开中文页面。中文文本保存在 `site/i18n/zh-CN.json` 中，以英文原文为键。中文文档是 `README.zh-CN.md` 和 `docs/zh-CN/`。更改页面上的英文文本，或文档中的标题、表格或命令时，请同时更改中文版本：`python3 -m unittest discover -s scripts -p 'test_docs_translation.py'` 会指出缺少的内容，`./scripts/check.sh` 也会运行它。该测试比较的是文档结构，而不是含义。它无法发现段落、标题或表格单元格中措辞的变化，因此请自行对照这些内容。
