# 架构与安全

[English](../ARCHITECTURE.md) | 简体中文

`agy-fast-rs` 是一个零依赖的纯 Rust 单文件程序（`agy-fast-mcp`），同时充当 MCP stdio 服务器、子智能体/脚本 CLI 运行器、`SessionStart` 钩子、离线会话记录分析器、版本更新器，以及自包含的 Antigravity 插件安装器。

## 系统架构

```mermaid
flowchart TD
    User["用户 / Antigravity App / IDE / agy CLI"] --> Entry["agy-fast-mcp（纯 Rust 单文件程序）"]
    Entry -->|"默认 stdio"| MCP["MCP stdio 服务器（NDJSON 与 Content-Length）"]
    Entry -->|"--cli <cmd>"| CLI["CLI 运行器（子智能体与 Swarm 工作智能体）"]
    Entry -->|"session-start"| Hook["SessionStart 钩子（失败放行的 JSON 快照）"]
    Entry -->|"routing-hook"| Routing["路由钩子（PostToolUse 计数，PreInvocation 提醒，PreToolUse Swarm 说明）"]
    Entry -->|"install / update / doctor / uninstall"| Inst["自包含的插件安装器"]
    Entry -->|"benchmark"| Bench["离线会话记录分析器"]
    Entry -->|"dashboard"| Dash["本机回环 HTTP/SSE 实时 token 仪表板"]

    MCP --> Tools["5 个批量工具（batch_search、apply_edits、quick_outline、read_slices、run_checks）"]
    CLI --> Tools

    Inst --> Bundle["内嵌插件包（include_bytes!/include_str!）"]
    Inst --> Stage["暂存插件包 + 委托 agy plugin install，原子回退"]
    Inst --> Shims["受管理的 PATH shim + 外部 PATH 验证检测"]
    Inst --> AgyCLI["agy CLI 集成（plugin install/enable/uninstall、validate --strict、list --json）"]
```

## 核心设计决策

### 1. 单文件内嵌插件包（`src/phase2/installer/bundle.rs`）
- 通过 `cargo-dist`、Homebrew 或 GitHub Releases 分发的独立二进制文件，并不在 git 源码目录中。
- 在编译时内嵌 `plugin.json`、`mcp_config.json`、`hooks.json`、`rules/AGENTS.md`、`skills/token-dashboard/SKILL.md`、SVG 图标、`LICENSE` 和适配 Antigravity 概览页的 `assets/plugin-readme.md`（安装为 `README.md`），使 `agy-fast-mcp install` 可以在任意目录运行，无需网络请求，也无需额外的运行时文件。
- 在源码目录中运行时，`resolve_plugin_source()` 优先使用本地源码目录。

### 2. 具体的安装路径与跨环境发现
- Antigravity App、Antigravity IDE 和 `agy` CLI 都从 `~/.gemini/config/plugins/<dir>/` 发现全局插件（工作区插件则来自 `.agents/plugins/<dir>/`）。
- Antigravity **不会**展开 `mcp_config.json` 的 `"command"` 中的 `${PLUGIN_ROOT}`，而由 `launchd` 启动的 macOS 图形应用只继承精简的 `PATH`（`/usr/bin:/bin:/usr/sbin:/sbin`）。
- 暂存时，`apply_native_install_paths(stage_dir, final_plugin_dir, ...)` 把最终的具体路径（`<final_plugin_dir>/bin/agy-fast-mcp(.exe)`）写入 `mcp_config.json`，并把操作系统原生的命令（Unix 用 `sh`，Windows 用 `cmd.exe`）写入 `hooks.json`。路径由 `final_plugin_dir` 计算得出，因此临时的 `.agy-fast-stage-*` 路径绝不会泄漏到已安装的配置中。

### 3. 委托标准的 `agy plugin install` 与原子回退
- 全局安装会生成干净的插件暂存目录（非可执行文件为 `0644`，`bin/agy-fast-mcp` 为 `0755`，插件目录内没有重复的 `bin/agy-fast` 符号链接），应用设置，恢复已有的 `rules/*.local.md` 覆盖文件，然后委托 `agy plugin install <stage_dir>` + `agy plugin enable agy-fast` 完成注册，使 Antigravity 记录原生的 `"source": "antigravity"` 来源。
- 如果没有 `agy` CLI，或使用了 `--no-enable`、项目目标或自定义目标，`install` 会回退为同一父目录内的原子暂存与替换，并支持回滚。在 Windows 上，或正在运行的 MCP 宿主持有目录句柄锁（`EACCES`/`EBUSY`/`ERROR_SHARING_VIOLATION`）时，`install` 会回退为逐文件原子替换，并最后写入 `plugin.json`，避免版本标记提前更新。

### 4. 控制面与用户配置分离
- `agy-fast` **绝不**直接读写 `~/.gemini/config/config.json`（其中保存用户设置、权限授予和 OAuth/MCP 状态）。
- 有 `agy` CLI 时，插件生命周期状态完全委托给 `agy plugin install/enable/uninstall`；否则由用户在 Antigravity 中处理（`Plugins > Installed > agy-fast`）。

## 安全边界与威胁模型

| 层面 | 控制措施 |
| :--- | :--- |
| 内存安全 | 整个 crate 启用 `unsafe_code = "forbid"`；纯 Rust TLS（`rustls`），无 OpenSSL，无 Node.js |
| 文件读取与符号链接 | 使用 `O_NOFOLLOW` 对常规文件做有上限的读取（`read_regular_file_nofollow_bounded`），在 Unix 上验证所有者 UID，对破坏性操作的目标明确拒绝符号链接 |
| 写入限制 | `apply_edits` 按词法解析路径（`normalize_lexical`），默认拒绝写入 `cwd` 之外；多块/多文件编辑失败时原子回滚，除非设置 `bestEffort: true` |
| 子进程管理 | RAII 进程组清理（`shutdown_children`），有上限的管道读取（不会因超过 64 KiB 而死锁），所有 `agy` CLI 和 `doctor` 探测都有超时上限 |
| 供应链与安装器 | `scripts/install.sh` 和 `scripts/install.ps1` 在解压前强制校验 SHA-256，失败即中止；发布产物附带 GitHub SLSA 证明；`updater.rs` 只允许通过 HTTPS 访问白名单中的 GitHub 主机，并检测标签劫持 |
| 命令 shim | `shims.rs` 拒绝覆盖不受管理的现有可执行文件或无关的符号链接，只删除经验证属于被卸载插件的 shim |
| 钩子失败模式 | `SessionStart` 钩子捕获 panic（`catch_unwind`），限制 stdin 等待时间，失败时输出 `{}` 放行，因此绝不会阻塞 Antigravity 会话 |
