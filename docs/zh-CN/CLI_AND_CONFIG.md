# CLI、MCP 工具与配置参考

[English](../CLI_AND_CONFIG.md) | 简体中文

## 运行模式

`agy-fast-mcp` 是一个支持多种模式的单文件程序。通过名为 `agy-fast` 的符号链接调用时（在 Windows 上则由 `.cmd` shim 设置 `AGY_FAST_INVOKED_AS=agy-fast`），安装器子命令（`install`、`update`、`uninstall`、`config`、`swarm-brief`、`status`、`doctor`、`--version`、`--help`）会直接分派，核心模式（`--cli`、`session-start`、`updater`、`benchmark`、`--schema-compat=*`、`--tools=*`）则继续经过标准入口。

| 模式 | 命令 | 用途 |
| :--- | :--- | :--- |
| MCP stdio 服务器 | `agy-fast-mcp` | 基于 stdio 的 JSON-RPC 2.0（NDJSON 与 `Content-Length`） |
| CLI 运行器 | `agy-fast-mcp --cli <cmd> [opts]` | 供子智能体、脚本和 Swarm 工作智能体直接使用的 CLI |
| SessionStart 钩子 | `agy-fast-mcp session-start` | 快速生成工作区快照 JSON（失败时输出 `{}` 放行） |
| 更新器 | `agy-fast-mcp updater [opts]` | 检查新版本并管理更新通知 |
| 基准测试 | `agy-fast-mcp benchmark <cmd>` | 离线分析 Antigravity 会话记录 |
| 仪表板 | `agy-fast-mcp dashboard [opts]` | 本机回环 HTTP/SSE 实时遥测与 token 账本（或使用 `--export` / `--json`） |
| 安装器 | `agy-fast-mcp <install\|update\|uninstall\|config\|swarm-brief\|status\|doctor>` | 管理插件安装、shim、配置和诊断 |

## 安装器子命令与主要参数

| 子命令 | 说明 | 主要参数 |
| :--- | :--- | :--- |
| `install` | 从本地源码目录或内嵌插件包安装或重新安装插件（全局安装委托给 `agy plugin install`） | `--project [dir]`、`--target <dir>`、`--bin-shim`、`--bin-shim-dir <dir>`、`--tool-loading eager\|lazy`、`--profile full\|readonly\|minimal`、`--rules-profile default\|compact`、`--no-enable`、`--no-acp`、`--dry-run`、`--force`、`--quiet` |
| `update` | 检查新版本，并就地应用经校验的原生二进制更新 | `--check`、`--prompt`、`--skip-version <ver\|none>`、`--force`、`--channel release\|main`、`--repo <url\|default>`、`--bin-shim-dir <dir>`、`--dry-run` |
| `status` / `doctor` | 实时健康检查（MCP `initialize`/`tools/list`/`tools/call`、`SessionStart`、shim 与外部 `PATH` 检测、`workspaceShadow`、各使用环境、`agy plugin validate --strict`）。JSON 中包含 `problems`（退出码 `1`，每项附修复命令）和 `warnings`（退出码 `0`） | `--json`、`--bin-shim-dir <dir>`、`--project [dir]`、`--target <dir>`、`--no-acp` |
| `config` | 查看、保存或重置 `~/.gemini/cache/agy-fast/config.json` 中的偏好设置 | `--tool-loading`、`--profile`、`--rules-profile`、`--auto-update`、`--interval`、`--channel`、`--edits-format`、`--spill`、`--swarm-rules`、`--telemetry on\|off`、`--routing-reminders`、`--reset`、`--json` |
| `swarm-brief` | 输出精简的 `agy-fast-mcp --cli` 使用说明，供子智能体/Swarm 任务简报使用 | `--profile <preset>`、`--target <dir>` |
| `uninstall` | 通过 `agy plugin uninstall agy-fast` 卸载（带回退），删除受管理的 shim，并清理记录在案的 Swarm 规则 | `--project [dir]`、`--target <dir>`、`--bin-shim-dir <dir>`、`--no-enable`、`--no-acp`、`--dry-run` |

## MCP 工具

1. **`batch_search`** — 一次调用执行 1–20 个 `text`、`regex`、`symbol`、`related`、`bm25`、`impact`、`glob`、`fuzzy` 或只读 `git` 查询（`maxChars` 为 500–9,600），可选 `dedup` 折叠近似重复命中和 `groupNoisy` 分组。
2. **`apply_edits`** — 原子地应用 1–50 个多块编辑或新建文件（也可设置 `bestEffort: true`），可选 `dryRun`、`diff` 和内联 `verify`（`verifyTimeoutSec` 最大 150 秒；写入限于 `cwd` 之内）。
3. **`quick_outline`** — 从最多 40 个文件中提取符号表或精简骨架（`mode: "outline" | "skeleton"`）。
4. **`read_slices`** — 在 9,600 B 的 UTF-8 上限内读取指定的行范围（`path:start-end`）、符号体（`path::sym`）、大纲、`delta`/`session` 未变化存根，或基于 QUBO 预算打包的上下文（`pack: { query, path?, maxChars? }`）。
5. **`run_checks`** — 并发执行 1–12 条命令（`concurrency` 为 1–8），支持精简输出过滤，默认设置 `CI=1`，支持 `failFast` 取消，大日志自动写入磁盘。

### 结果较多时的输出

Antigravity 最多显示工具结果中的 10,240 字节，更长的结果会被替换为文件路径。因此每个工具的输出都不超过 9,600 字节（`maxChars`）。

当结果放不下时，`batch_search` 会保留每个匹配的位置：

- `text` 或 `regex` 查询默认显示 40 个匹配及其文本。其余匹配（最多 500 个）按文件和行号列出，例如 `src/app.ts: lines 12, 48, 90`。如果行号也放不下，则只显示该文件的匹配数。设置 `maxResults` 可更改第一个上限。为了找到这些匹配，查询会读取所有文件，而不会在达到第一个上限时停止。
- 较长的路径列表按目录分组。`(+N more)` 标出放不下的路径。
- 内容搜索最多列出 8,000 个文件，并读取不超过 32 MiB 的文件。对于大于 2 MiB 的文件，每次搜索合计最多读取 128 MiB，每个查询搜索这些文件的总时间最多 3 秒，超时后会跳过其余的大文件；用 `path` 直接指定的文件不受此限制。`multiline` 查询的一个匹配可能跨越整个文件，因此可能超过 3 秒。结果后的 `[warning: …]` 行会列出因这些限制而未覆盖的内容及原因。二进制文件、被忽略或隐藏的文件、依赖和构建目录、锁文件以及压缩（minified）文件会被跳过，不发出警告。
- 只有当结果中缺少某个匹配或路径时，才会出现 `... [truncated: …]`。完整输出保存在该消息指出的溢出文件中。

在精简模式下，如果成功命令的输出不超过 2 KB，`run_checks` 会直接显示。已知测试运行器的日志会缩减为摘要，除非其中还有其他内容。更长的输出显示摘要，并说明省略了多少行。两种模式都会隐去符合已知模式的敏感信息，与溢出文件中的处理相同，涵盖输出、命令以及错误附近的源代码行。只有必须逐行阅读日志时，才使用 `outputMode: "full"`。

### 编辑与搜索选项

依赖编辑保护功能之前，请先检查写入端。确认已连接服务器的 `tools/list` 中列出了 `expectedRev` 和 `rollbackOnVerifyFail`。通过 CLI 重放时，请使用由同时支持这两个选项的版本构建的二进制文件。回退或降级之后要重新检查，因为旧版写入端可能会静默忽略这些字段。以 UTF-16 读取的内容是只读的，不带修订标记。

- 向 `read_slices` 传入 `skeletonFallback: true`，可把过大的多行符号体替换为签名预览和一个 `lineRanges` 请求。传入 `delta: true` 可为同一修订 `[rev:…]` 下已读取的范围输出精简的未变化存根。在 MCP 模式下，服务器会按连接自动跟踪会话；在单次 `--cli` 模式下，需同时传入 `--session <id>` 和 `--delta`（未传 `--session <id>` 时，`--delta` 为空操作）。传入 `pack: { query, path?, maxChars? }` 可结合 BM25、CSR 调用图 `hk-relax` 扩散与重复惩罚，在严格字节预算内打包上下文。
- 切片或符号预览有足够空间时，会按文件请求合并并返回遗漏行的 `lineRanges`。请使用返回的 `lineRanges` 继续读取。路径以服务器的主目录（`~/`）开头，或为绝对路径。切换同一服务器的默认工作区不会改读其他工作区的同名文件。各范围共享预览预算。可用时请从溢出文件读取完整输出。遇到超长行或预算过小时，可能需要单独读取。
- 打包工具保留 `pack.path` 开头的空白字符。如果指定的路径以空白字符结尾，工具会拒绝该路径。扫描时遇到此类匹配项，工具会跳过并提示，以免将片段路径复制到 `apply_edits` 后选中其他文件。
- 在 `batch_search` 中，传入 `dedup: true` 可折叠近似重复命中（Jaccard >= 0.6），传入 `groupNoisy: true` 可把 `tests / mocks / generated` 命中分组排在源码之后。使用 `type: "bm25"` 进行代码感知的 BM25 词法排序，或使用 `type: "impact"` 搭配 `<symbol>`、`<file>::<symbol>`、`@changed` 或 `@staged` 进行 CSR 调用图影响面分析。
- 把 `[rev:…]` 中的 12 位十六进制数字作为 `expectedRev` 复制到对应的 `edits` 条目中。这项可选检查覆盖整个解码后的文件，忽略 UTF-8 BOM，并把 CRLF 视为 LF。按块编辑会保留混合的换行符。`[api-impact]` 提示会标出导出声明可能发生的变化，并在调用图已预热时附加外部调用方摘要。
- 把 `rollbackOnVerifyFail: true` 与 `verify` 一起使用，检查失败时，或者服务器在检查通过之前收到停止信号时，会恢复原始字节并删除新建的文件。此选项不能与 `bestEffort` 同时使用。如果文件内容在验证期间发生变化，回滚会跳过这些文件，并报告恢复不完整。服务器停止时最多等待 10 秒让写入和回滚完成；如果到时仍未完成，请检查相关文件。命令本身的副作用会保留。不设置此选项时，检查失败后编辑仍然保留。
- 搜索遍历和快照布局中，`.antigravityignore` 的优先级高于 `.rgignore`、`.ignore` 和 `.gitignore`。全局忽略文件取自您自己的 Git 配置中的 `core.excludesFile`，否则为 `$XDG_CONFIG_HOME/git/ignore`（该变量未设置为绝对路径时为 `~/.config/git/ignore`）；`include` 部分和仓库自身的配置不会用于此目的。空值或相对路径表示不使用全局忽略文件。明确的正向搜索 glob 可以覆盖忽略规则。忽略文件不是访问控制手段。
- 在 Unix 上，内置搜索引擎会先检查文件元数据，再根据索引排除路径，并直接扫描候选文件和不受支持的模式。其他平台使用直接扫描，因为仅凭文件时间戳无法发现所有重写。外部对目录和忽略规则的更改最多可能需要五秒才会生效。`apply_edits` 写入时会使受影响的缓存失效。

### 可选语义检索伴生工具

`agy-fast-rs` 有意保持为无 ONNX、无向量模型且无向量数据库依赖的单文件纯 Rust 二进制程序（`batch_search` 提供词法 `bm25` 排序和 CSR 调用图 `impact` 分析，`read_slices` 提供 QUBO `pack` 打包）。如果您还需要基于神经网络嵌入的代码库语义检索，可以按需将 `semantic-rust-mcp` 作为独立的伴生 MCP 服务器与 `agy-fast-mcp` 并行运行。

### 恢复与传输限制

受保护的提交开始之后，即使取消 MCP 回复，验证和恢复仍会继续。请让服务器保持运行，直到恢复完成。进程退出会丢失内存中的原始内容。回滚会检查文件内容和身份，把当前文件移到一旁，再次检查，然后在不覆盖新保存内容的前提下恢复。发生冲突时，目标旁边可能会留下 `.agy-recovery-*` 目录。重试之前，请检查其中的 `saved` 文件。

使用回滚时，请确保工作区没有被其他程序同时使用。Unix 通过打开的句柄检查设备号和 inode。其他平台使用创建时间，而创建时间可能重复或被保留。在这些平台上，回滚拒绝覆盖悬空链接。对于通过已打开句柄进行的写入、父目录被并发替换，或删除空目录时的竞态，文件系统无法保证恢复成功。

如果空的成功响应序列化后超过 16,384 字节，MCP 会在执行前拒绝该工具调用。错误会原样返回请求 ID，即使该 ID 使最小的错误也无法放下。

## CLI 示例

```sh
# 查看支持的 CLI 参数
agy-fast-mcp --cli --help

# 提取文件大纲
agy-fast-mcp --cli outline Cargo.toml src/main.rs
agy-fast-mcp --cli outline --skeleton src/main.rs

# 批量搜索（batch_search JSON 中查询级的 "cwd" 会覆盖该查询的调用级 cwd）
agy-fast-mcp --cli search --path src --text "normalize_lexical" --git "status --short"
agy-fast-mcp --cli search --cwd src --regex "pub fn [a-z_]+" --dedup --group-noisy
agy-fast-mcp --cli search --bm25 "invoice tax calculation" --impact "@changed"

# 按预算打包上下文或读取增量切片
agy-fast-mcp --cli pack "invoice tax calculation" --path src --max-chars 4000 --delta --session s1

# 并发检查，输出精简结果
agy-fast-mcp --cli check --compact "cargo fmt --check" "cargo test"

# 从 JSON 文件、stdin 或 base64 JSON 应用编辑
agy-fast-mcp --cli edit --from-file edits.json
agy-fast-mcp --cli edit --path src/main.rs --old "fn a()" --new "fn b()"
agy-fast-mcp --cli edit --json-b64 eyJlZGl0cyI6W3sicGF0aCI6ImV4YW1wbGUudHh0IiwiY3JlYXRlIjoiaGVsbG9cbiJ9XX0=
agy-fast-mcp --cli edit --stdin <<'EOF'
{"edits":[{"path":"example.txt","create":"hello\n"}]}
EOF
```

## Swarm 工作智能体

Antigravity 不向 Swarm 工作智能体提供 MCP 工具、插件规则、插件钩子或启动快照，但它们会收到主智能体编写的任务说明。主智能体添加工作智能体时，`PreToolUse` 钩子会在该任务说明末尾加上一段简短的 `agy-fast-mcp --cli` 命令说明。Antigravity 会向主智能体显示这项更改。以下三类调用保持不变：`narrator` 或 `monitor`、已包含这些命令的任务说明，以及计划模式会话中的所有调用。`agy-fast config --swarm-rules off` 可关闭此说明；但如果设置了 `AGY_FAST_SWARM_RULES=on`，则以该环境变量为准，它优先于已保存的设置。

从 0.18 或更早版本更新后，第一个非计划模式的会话会把该钩子加入已安装的 `hooks.json`，之后的会话会使用它。如果 `hooks.json` 已由 Git 跟踪，或 Git 没有给出明确答复，该文件保持不变。如果团队把插件保存在仓库中，请在该仓库中更新插件。缺少该钩子时，`agy-fast doctor` 会发出警告。

### 早期版本写入的区块

启用 `--swarm-rules on` 时，0.18 及更早版本会把这些命令保存在工作区 `GEMINI.md` 的带标记区块中，并把新建的 `GEMINI.md` 加入 `.git/info/exclude`。agy-fast 不再写入这些位置。在此类工作区中启动的下一个会话会删除该区块和排除项；如果文件由 agy-fast 创建，也会删除该文件。计划模式会话不会执行此操作；没有写入权限的文件夹保持不变；如果 `GEMINI.md` 已由 Git 跟踪，或 Git 没有给出明确答复，该文件也保持不变。`agy-fast config --swarm-rules off` 和 `agy-fast uninstall` 会清理所有有记录的工作区，包括由 Git 跟踪的文件。

当多个配置文件使用同一仓库时，它们会通过共享 Git 目录中的 `agy-fast-swarm-rules.lock` 协调对 Git 排除项的更改。该文件以及缓存目录中的 `swarm-rules-state.lock` 在清理后会保留。

如果清理未能完成，命令会以退出码 1 结束。这适用于 `agy-fast config`、`agy-fast uninstall`，以及带 `--swarm-rules off` 的 `agy-fast install` 和 `agy-fast update`。设置已保存。消息会列出每个仍有内容未清理的路径及其原因。使用 `agy-fast config --json` 时，请在 `swarmRulesCleanupNote` 中查看。其他命令没有 JSON 输出。如果再次运行可以完成清理，消息末尾会说明需要重复的操作。卸载会在清理工作区之前移除 `agy-fast` 命令。要重复卸载，请使用发布版中的 `agy-fast-mcp` 可执行文件并传入相同的参数。已变成符号链接或目录的 `GEMINI.md` 只报告一次。agy-fast 不会通过链接写入，因此它会停止跟踪该文件，并把区块及其 Git 排除项留给你手动删除。随 Git 目录一起移动的排除项（例如执行 `git submodule absorbgitdirs` 之后）同样只报告一次。

这两个命令必须能访问工作区才能清理它。如果文件夹缺失（例如所在的卷暂时不可用），记录会被移除，区块仍留在工作区中。

## 路由提醒

在长会话中，模型可能会忘记 agy-fast 规则，又开始用 shell 命令搜索。`agy-fast-routing` 钩子会统计这类搜索。`PostToolUse` 会看到每次 `run_command` 和 agy-fast MCP 调用。只含一次只读搜索（例如 `rg`、`grep` 或 `git log`）的命令计一次，即使它把结果通过管道传给 `head` 或 `sort` 也是如此。包含两次或更多搜索的脚本已经是批量操作，不计数。调用 agy-fast 会把计数清零。累计 3 次搜索后，`PreInvocation` 会在下一次模型调用之前注入一条简短的系统消息。之后的提醒出现在第 6 次和第 12 次搜索之后，每个对话最多提醒 3 次。消息会指出 `batch_search` 和备用的 `agy-fast-mcp --cli`。如果 `agy` CLI 会话的技能可能隐藏 MCP 工具，则只指出 `--cli` 命令（见[故障排查](TROUBLESHOOTING.md)第 13 节）。如果计划模式会话的设置没有批准 agy-fast，则不会收到提醒（第 16 节）。

同一个钩子还会报告过大的上下文。`agy` 只有在接近模型上限时才会自行压缩，而每一轮都会重新发送全部上下文。当上一轮达到或超过 180,000 个 token 时，会注入一条系统消息，请模型建议您运行 `/compact`。子智能体以及只有一条用户消息的会话（例如 `agy -p` 运行）不会收到该消息。钩子本身无法启动压缩。只有在上下文重新低于 100,000 个 token 之后，才会再次发出该消息。

每个对话在 `~/.gemini/cache/agy-fast/routing` 中保留一个小的计数文件。新对话开始时，会顺便清理超过 7 天的文件。每条消息写入一个遥测事件（`hook` / `routing_reminder` 或 `context_notice`）。该钩子在失败时放行：输入无效、缓存缺失或超时都会输出 `{}`。用 `agy-fast config --routing-reminders off` 或 `AGY_FAST_ROUTING_REMINDERS=off` 可关闭这两种消息。

## 遥测

`agy-fast-mcp telemetry` 和 `agy-fast doctor` 会读取所找到的每个 Gemini 主目录中的事件：`~/.gemini`、`$GEMINI_HOME`，以及 T3 Code 为其 Antigravity 提供方创建的主目录。每个来源都会列出其调用次数。在 `doctor --json` 中，如果某个来源至少有 10 次会话启动和 10 次 `--cli` 调用，并且每次 MCP 调用对应至少 10 次 `--cli` 调用，则 `mcpRarelyUsed` 为 `true`：宿主可能没有向其会话提供 MCP 工具。设置 `AGY_FAST_TELEMETRY_DIR` 可只读取一个目录。

Antigravity 可以在沙箱中运行 shell 命令，禁止写入 `~/.gemini` 之下的目录。此时智能体的 `--cli` 调用不会留下遥测事件，也不会留下溢出文件。`benchmark analyze` 会根据会话记录统计这些调用。

使用 `telemetry errors --limit N` 和 `telemetry slow --limit N` 最多可以查看 500 条样本。摘要保留最近的 25 条错误和最慢的 20 次调用。

**使用计数前请检查退出状态。** 覆盖不完整时，五个遥测读取命令都会向标准错误流发出警告并以状态码 1 退出。CLI 会排除读取失败的存储，保留其他存储中的有效记录。`tail` 和 `slow` 的 JSON 仍为数组，`export` 仍输出 NDJSON。

摘要中的 `summary.coverage` 和错误报告中的 `coverage` 分为 `complete`、`partial` 和 `unavailable`。读取失败或不支持的版本导致没有可用记录时，报告显示不可用。仪表板和 doctor 会提示覆盖不完整，调优助手会跳过遥测建议。停用记录后仍可读取历史数据，但不会生成遥测调优建议。

- `unsupportedLines` 统计带有其他整数版本号的有效 JSON 对象。只读取版本 3，旧记录保持不变。
- `corruptLines` 统计格式错误、超长或存储位置错误的记录。无法可靠地按时间或工具筛选这两类计数。
- `readErrors` 统计存储访问错误。`droppedEvents` 统计 MCP 写入器报告的已知丢失事件。

请核对写入和读取时使用的二进制版本。保留原有存储供分析。如需单独存储，可为读写双方设置相同的 `AGY_FAST_TELEMETRY_DIR`。

编辑规划器会在摘要被截短前记录错误原因。搜索完成但没有匹配项时，仍计为有效回答。搜索被跳过或中断且没有匹配项时，不计入节省量。

命令退出、因信号终止或超时均计为检查结果。无法启动、被取消或未运行的命令不计入节省的往返次数。命令含有 NUL 字节时，工具会在执行任何检查或编辑之前拒绝整个请求。

使用 `telemetry prune --days N` 删除早于 N 天的轮转文件。`telemetry prune --legacy` 会压缩所选存储，仅移除旧版 schema 记录，保留当前版本、更高版本和格式错误的记录。请升级 agy-fast 以读取更高版本的记录。运行 `telemetry prune --legacy` 前请先停止或重载升级前启动的 MCP 服务器进程，避免旧版写入器继续向已替换的文件追加记录。`telemetry prune --all` 也会删除所有选中存储中的活动文件。不要同时使用这些选项。清理命令在删除前会拒绝筛选条件。如果清理以状态码 1 退出，请检查 `readErrors` 和 `failedRemovals`。已删除的文件不会恢复。

钩子将归因记录单独写入 `hook-attributions.jsonl`，与 `events.jsonl` 分开存储。两个文件流独立轮转，默认各保留最多五个 2 MiB 的分段（每个流 10 MiB）。

### 会话覆盖

`telemetry summary --json` 与 **Diagnostics → Session coverage** 将当前连接与历史活动分开。每个 MCP 服务器使用随机 `instance_id` 和从 1 开始的回复序号 `sequence`。一个连接可以服务多个会话。旧版本不报告连接。

`connections` 显示采集时的互斥状态，不受事件时间窗口影响。loaded 表示等待初始化，ready 表示已初始化但尚未回复工具调用，used 表示最近五分钟内回复过，idle 表示上次回复已超过五分钟。写入器每 30 秒更新私有标记，正常退出时移除。两分钟未更新的标记记为 stale，超过一天的废弃标记由后续写入器回收。标记时间比当前时间快 30 秒以内时按刚更新处理。超过此范围的标记计入 `readErrors`，不计入活动连接。每个存储最多检查 2,048 个目录项和 512 个 `.live` 标记。请检查 `truncated` 和 `readErrors`。

`summary.attribution.sessionHealth` 将 MCP 和 CLI 直接调用与钩子观测分开。会话、根会话和子会话计数需要明确的键。根会话启动要求在窗口结束前，同一存储中有对应的成功 `session_start`。缺少记录不能证明启动失败。`failedChecks` 单独统计检查失败次数。

钩子结果分为成功、失败和未知。缺失结果记为未知。`hookSessionCorrelatedCalls` 不包含明确失败的观测。存储明确失败的观测时使用 `failed_session_key` 和 `failed_model`，避免旧版读取器将失败计入归属统计。钩子观测不会增加调用次数。唯一配对必须具有相同的存储、会话和请求哈希、传输方式及工具名。宿主必须提供会话 ID 和双方共享的请求 ID（`agy.request_id` 和对应的工具调用）。缺失或冲突时不匹配，也不会根据时间或路径推断。

实时路由和离线分析共用同一匹配器。它核对已注册的工具名和准确的服务器名或插件限定前缀。仅名称中包含 `agy-fast` 不会计入。

使用 `call_mcp_tool` 时，请将整个 `edits` 列表编码为一个 JSON 数组字符串。没有验证命令时请省略 `verify`。如果修改块列表为空且没有 `create`，或嵌套条目损坏，即使启用了 `bestEffort`，整批操作也会在写入前停止。遇到 `hunk_miss` 时请重新读取当前文本。遇到 `hunk_ambiguous` 时请增加唯一上下文或指定行范围。遇到 `cwd_not_found` 时请检查工作区绝对路径。即使摘要被截短，报告也会使用记录中的错误代码。

`agy-fast config --telemetry off` 对正在运行的 MCP 服务器同样生效。服务器不再存储任何事件（包括仍在等待的事件），并在 30 秒内删除其连接标记。启动时遥测已关闭的服务器，要到下次启动后才开始记录。设置了 `AGY_FAST_TELEMETRY_DIR` 的服务器不会读取 `~/.gemini` 中的设置：请改用 `AGY_FAST_TELEMETRY=off` 启动它。`AGY_FAST_TELEMETRY` 会覆盖已保存的设置。除 `on`、`off`、`true`、`false`、`yes`、`no`、`1`、`0` 以外的值会被忽略。

如果服务器暂时无法写入事件，例如其他进程持有锁或磁盘已满，它最多在内存中保留 256 个事件并重试。两次尝试的间隔从 250 毫秒逐步增加到 30 秒。

`droppedEvents` 统计服务器无法记录的 MCP 调用：等待的事件超过 256 个、新事件队列已满，或服务器在目录恢复可用之前就已关闭。服务器会保留该计数，并随下一个事件写入（`dropped`）。首次丢失时，还会在 stderr 输出一条警告。如果之后没有事件，它会在关闭时写入一条 `telemetry_gap` 记录。这些记录不算调用。单次运行的 `--cli` 或钩子如果无法写入，则不计入。如果丢失的数量只由关闭时的记录承载，而该记录未能在约 200 毫秒内写入，或进程先被终止，这部分数量也会丢失。

丢失事件无法可靠地归属到工具、工作区或时间。时间窗口按承载计数的记录筛选，工具、传输方式和工作区筛选不会隐藏窗口中的已知丢失。单次写入失败会向标准错误流输出固定警告，命令响应和退出状态保持不变。

每次运行 `session-start` 都会写入一个 `session_start` 事件。读取到输入并找到工作区的运行为 `ok: true`，即使没有内容可注入也是如此（此时没有 `emitted_bytes`）。被跳过的运行为 `ok: false`，并带有以下错误码之一：`no_payload`（宿主没有发送输入）、`stdin_timeout`（输入在 1.5 秒之后才到达）、`stdin_truncated`（输入超过 4 MiB 标准输入上限）、`invalid_json`（输入不是有效的 JSON）或 `no_workspace`（没有存在的工作区路径）。

缓存命中是指搜索、大纲或切片在检查文件元数据之后，复用了索引或已解析的文件。`concurrency_saved_us` 是一个批次因查询同时运行而节省的时间。

## 本地实时仪表板

`agy-fast dashboard` 把一个零依赖的只读可观测性仪表板直接内嵌在 `agy-fast-mcp` 中。它只绑定本机回环地址（`127.0.0.1:4878`，被占用时改用临时端口），拒绝非回环的 `Host`/`Origin` 请求头和跨站请求，执行严格的内容安全策略且不加载任何外部资源，并通过 SSE 推送实时遥测更新。

在宽屏上，点击标志旁的菜单按钮可将侧边栏折叠为图标或展开。在窄屏（`920 px` 及以下）上，菜单默认关闭；点击菜单按钮可打开或关闭导航，选择分区后菜单也会自动关闭。

在 **Diagnostics → Errors** 中，点击 **Clear old errors** 会隐藏列表中最新时间戳及之前的所有错误，适用于所有筛选条件。点击 **Show all errors** 可恢复显示。浏览器会为相同的地址和端口记住此时间戳。实时页面使用 `/api/snapshot` 和 `/api/events`。新错误、跳过的文件和读取失败仍会点亮 Diagnostics 提示圆点（窄屏菜单关闭时会同步显示在菜单按钮上）。计数、遥测文件和导出内容保持不变。在离线报告中，刷新页面即可恢复显示。

点击任意错误行末尾的臭虫图标，或点击 **Errors** 标题栏中的 **Report issue**，即可在本地起草 GitHub 问题报告。弹窗会在数据离开 `127.0.0.1` 之前让您审阅并编辑标题、Markdown 正文与可选上下文；若草稿中出现疑似路径、邮箱或凭据片段会发出提示，提供相似问题检索链接与离线可用的复制功能，并在链接超出 GitHub URL 长度预算时自动切换为短链接并提示粘贴。实时 SSE 刷新不会打断正在编辑的弹窗，且在离线 `--export` 报告中同样可用，不会修改任何本地遥测文件。

已安装的插件还会在 Antigravity App、IDE 和 `agy` CLI 中注册 **`/token-dashboard`** 斜杠命令（`skills/token-dashboard/SKILL.md`）。运行 `/token-dashboard` 可复用在 `/api/health` 验证通过的默认时间窗口 `agy-fast` 服务器；也可以传入 `/token-dashboard --days 30` 或 `/token-dashboard --export report.html` 等参数，以指定参数启动本地服务器。

```sh
agy-fast dashboard [--port <N>] [--days <N> | --since <TIME>] [--until <TIME>] [--no-open]
agy-fast dashboard --export report.html [--force] [--days 7]
agy-fast dashboard --json [--days 7]
```

`--export` 不会替换已有文件：命令以退出码 1 结束，原文件保持不变。如需替换，请添加 `--force`。

节省的 token 分为两个严格独立的类别报告，绝不合并成一个没有标注的总数：
- **实测直接节省**：仅计算有效结果的字节压缩，含未通过的检查。读取失败和已回滚的编辑不计入节省量（`ceil(max(0, raw_bytes - emitted_bytes) / 4)`）。`spilled_bytes` 包含写入磁盘的诊断信息。截短越界提示不会增加节省量。
- **模型估算的轮次节省**：避免的 LLM 轮次，以每 10 个逻辑操作在使用与不使用 `agy-fast` 时的轮次为基准，报告从未缓存输入（下限）到总上下文（上限）的范围。两个选定组都必须包含轮次和逻辑操作。证据不足时不提供估算，没有改善时避免的轮次为零。工具往返次数单独计量。

## 环境变量

| 变量 | 作用 |
| :--- | :--- |
| `GEMINI_HOME` | 覆盖默认的配置/缓存目录 `~/.gemini` |
| `PLUGIN_ROOT` / `AGY_PLUGIN_ROOT` | 插件目录提示，用于来源发现和 `session-start` 钩子 |
| `AGY_FAST_CACHE_DIR` | 覆盖私有的缓存与溢出目录（`~/.gemini/cache/agy-fast`） |
| `AGY_FAST_INDEX_DISK_CACHE` | 在 Unix 上设为 `1`，可在进程之间持久保存搜索和 CSR 调用图数据（`index-cache/`、`graphs/`）。默认关闭。要求搜索根目录之外已有一个私有缓存目录。 |
| `AGY_FAST_STABLE_PREFIX_ONLY` | 设为 `1` 可在 `session-start` 中省略 Git。子智能体会自动跳过 Git。 |
| `AGY_FAST_SPILL` | 设为 `0` / `off` 可禁用截断输出的溢出文件 |
| `AGY_FAST_SWARM_RULES` | 设为 `on` / `off`，控制是否在 Swarm 工作智能体的任务说明中加入 CLI 命令（默认：`on`） |
| `AGY_FAST_ROUTING_REMINDERS` | 设为 `on` / `off`，控制是否在长会话中提醒模型把 shell 搜索合并为批量调用（默认 `on`） |
| `AGY_FAST_AUTO_UPDATE` | 控制更新检查（`auto`、`notify`、`off`；默认 `auto`） |
| `AGY_FAST_TELEMETRY`、`AGY_FAST_TOOL_LOADING`、`AGY_FAST_PROFILE`、`AGY_FAST_RULES_PROFILE`、`AGY_FAST_EDITS_FORMAT`、`AGY_FAST_UPDATE_CHANNEL`、`AGY_FAST_UPDATE_INTERVAL_HOURS`、`AGY_FAST_REPO` | 覆盖 `config --telemetry`、`--tool-loading`、`--profile`、`--rules-profile`、`--edits-format`、`--channel`、`--interval` 和 `--repo` 保存的设置 |
| `AGY_FAST_TELEMETRY_DIR` | 只在一个目录中读写遥测事件 |
| `AGY_FAST_SPILL_DIR` | 覆盖溢出文件的目录 |
| `AGY_FAST_HOST` | 覆盖检测到的 Antigravity 宿主环境/版本（例如 `desktop@2.36.0`） |
| `AGY_FAST_SCHEMA_COMPAT` | 覆盖 schema 兼容模式（`standard` 或 `minimal`） |
| `AGY_FAST_TOOLS` | 要提供的 MCP 工具子集，以逗号分隔 |
| `AGY_FAST_ALLOW_OUTSIDE_CWD` | 设为 `1` 可关闭 `apply_edits` 的工作区边界限制 |
| `AGY_FAST_RG_PATH` | `rg` 可执行文件的明确路径（可选；默认使用内置的纯 Rust 多核搜索引擎） |
| `AGY_FAST_PLUGIN_SOURCE` | 设为 `embedded` 可强制从二进制文件编译时内嵌的插件包安装 |
| `AGY_FAST_INVOKED_AS` | Windows `.cmd` shim 使用的内部提示（`agy-fast`） |

可选的 `index-cache/` 保存相对路径、文件元数据和可搜索的三字节组。请把这些数据视为敏感数据。共有四个槽位，每个最多 8 MiB。SHA-256 校验失败或工作区不匹配时，按缓存未命中处理。关闭该选项会停止读写，但现有缓存文件仍会保留。

## 压力基准测试与调优建议

运行包含 7 个场景的离线纯 Rust 压力与并发测试套件：

```sh
agy-fast-mcp benchmark stress --scale=standard
agy-fast-mcp benchmark stress --scale=quick --json
```

根据您自己的会话记录，对比使用与不使用 agy-fast 的会话：

```sh
agy-fast-mcp benchmark analyze --local --days 7 --split-usage
```

两组包含的轮次数不同，因此提示词缓存未命中按每 100 轮显示。在任何会话中，切换模型或计划模式都会丢弃已缓存的提示词。表格会单独用一行显示排除这些切换之后的比率。

根据 Antigravity 会话记录或 `doctor`，在本地生成有依据的配置建议：

```sh
agy-fast-mcp benchmark suggest --local --days 7
agy-fast doctor --tune
```

`benchmark suggest --json` 的 `telemetryCoverage.status` 包含 `analyzed`、`partial`、`unavailable`、`noCalls`、`disabled` 或 `readError`。前两种还显示匹配的调用次数。如果至少两轮分别通过 `read_file` 读取三个以上（含三个）不同路径，离线助手会建议使用定向切片，不增加实时读取钩子。

## MCP 协议能力

- **工具注解（`tools/list`）：** 为全部 5 个工具声明 `readOnlyHint`、`destructiveHint`、`idempotentHint` 和 `openWorldHint`（`batch_search`、`read_slices` 和 `quick_outline` 标记为只读且幂等）。
- **进度通知：** 如果客户端在 `tools/call` 中提供 `params._meta.progressToken`，服务器会按当前的分帧模式（`NDJSON` 或 `Content-Length`）发送 `notifications/progress` 的开始帧和完成帧。
- **工作区根目录：** 支持通过 `roots/list` 按需发现工作区。

## 插件清单约定

### `plugin.json`

遵循 Antigravity 官方 v1 schema（`https://antigravity.google/schemas/v1/plugin.json`）。只包含有效的 schema 字段（`$schema`、`name`、`displayName`、`version`、`description`、`logo`、`author`、`homepage`、`repository`、`license`、`keywords`、`suggestedPrompts`）。

当插件只有一个 skill 时，Antigravity App 会在每条建议提示词前自动加上该 skill 的标签。因此每条 `suggestedPrompts` 都是针对 `token-dashboard` skill 的请求，并且不重复写 `/token-dashboard`。报告的保存位置应由用户决定，因此所有条目都不会触发导出。

### `mcp_config.json`

Antigravity **不会**展开 `"command"` 中的 `${PLUGIN_ROOT}` 或 `${PLUGIN_DATA}`（只在 `"args"`、`"env"` 和 `"cwd"` 中展开）。

- **源码仓库（`mcp_config.json`）**：使用 `"command": "agy-fast-mcp"`，因此程序在 `PATH` 中时可以直接运行 `agy plugin install`，且 `agy plugin validate` 没有任何 MCP 警告。
- **已安装的插件（`~/.gemini/config/plugins/agy-fast/mcp_config.json`）**：`agy-fast-mcp install` 写入具体的绝对路径 `<plugin_dir>/bin/agy-fast-mcp`（Windows 上带 `.exe`），因此 macOS 图形应用由 `launchd` 启动时不受 shell `PATH` 影响，`agy plugin validate --strict` 也以 0 个问题通过。

### `hooks.json`

Antigravity 在 macOS/Linux 上通过 `sh`、在 Windows 上通过 `cmd.exe` 执行命令钩子，工作目录为 `<plugin_dir>`。`agy-fast-mcp install` 会生成操作系统原生的 `SessionStart` 命令，失败时输出 `{}` 放行。

### 使用 `agy plugin validate` 验证

已安装的插件必须以零问题通过严格验证：

```sh
agy plugin validate --strict ~/.gemini/config/plugins/agy-fast
```

如果您验证的源码目录根部有本地的 `AGENTS.md`（供编程智能体使用的规则，已被 gitignore），Antigravity 会针对它给出一条预期内的多工具警告。只过滤这个已知文件：

```sh
agy plugin validate --json . | jq -e '
  [.findings[] | select(
    .severity == "error" or (
      .severity == "warning" and (
        .file != "AGENTS.md" or
        .message != "never loaded: plugins load rules only from rules/. Move it to rules/AGENTS.md"
      )
    )
  )] | length == 0
'
```

## 发布流程

发布由 `release-please`（创建草稿版本，同时创建标签）和 `cargo-dist`（`dist-workspace.toml`、`create-release = false`、`github-attestations = true`）配置。请编辑 `dist-workspace.toml`，然后重新生成 `.github/workflows/release.yml`：

```sh
dist generate
dist plan
```

不要手动编辑 `.github/workflows/release.yml`。
