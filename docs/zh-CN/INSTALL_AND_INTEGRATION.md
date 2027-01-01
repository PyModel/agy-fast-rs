# 安装与集成指南

[English](../INSTALL_AND_INTEGRATION.md) | 简体中文

本指南介绍在 macOS、Linux 和 Windows 上，为 **Antigravity App（桌面版）**、**Antigravity IDE**、**Antigravity CLI（`agy`）**和 **T3 Code / ACP** 配置安装、验证、升级和卸载 `agy-fast` 的所有受支持方式。

## 安装方式一览

| 方式 | 适用场景 | 自动配置插件 | 安装 `PATH` shim | 可离线使用 |
| :--- | :--- | :--- | :--- | :--- |
| 一行命令自动安装（`scripts/install.sh` / `scripts/install.ps1`） | 大多数用户（macOS、Linux、Windows） | 是（`~/.gemini/config/plugins/agy-fast`） | 是（`agy-fast`、`agy-fast-mcp`） | 使用 `--archive` + `--checksum` 或 `--bin` 时可以 |
| Homebrew（`brew install pymodel/tap/agy-fast-rs`） | macOS 与 Linux 上的 Homebrew 用户 | 安装后运行 `agy-fast install` | 由 Homebrew 提供（`agy-fast`、`agy-fast-mcp`） | 执行 `brew fetch` 之后可以 |
| 独立二进制文件（`agy-fast-mcp install --bin-shim`） | 通过 `cargo-dist` 或 Homebrew 安装的用户 | 是（使用内嵌插件包） | 是（加 `--bin-shim`） | 是 |
| 从源码安装（`./scripts/install.sh --from-source`） | 贡献者和自定义构建 | 是 | 是 | 是（crate 已缓存时） |
| 工作区安装（`agy-fast-mcp install --project .`） | 按仓库配置的团队（`.agents/plugins/agy-fast`） | 是（限于项目） | 可选（`--bin-shim`） | 是 |
| `agy plugin install https://github.com/PyModel/agy-fast-rs` | `agy-fast-mcp` 已在 `PATH` 中的用户 | 仅克隆源码仓库（不打包二进制文件；干净的克隆在更新时会自动转为原生插件包） | 要求 `agy-fast-mcp` 在 `PATH` 中 | 否 |

## 1. 一条命令自动安装

### macOS 与 Linux

```sh
curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh | bash
```

在 `-s --` 之后传入自定义选项：

```sh
# 固定发布版本，使用精简规则和只读工具方案
curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh \
  | bash -s -- --version v0.1.0 --profile readonly --rules-profile compact

# 只预览操作，不修改磁盘
curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh \
  | bash -s -- --dry-run
```

### Homebrew（macOS 与 Linux）

每次发布 GitHub Release 时，`.github/workflows/homebrew-tap.yml` 会自动把 `Formula/agy-fast-rs.rb` 发布到 [`PyModel/homebrew-tap`](https://github.com/PyModel/homebrew-tap)。

```sh
brew install pymodel/tap/agy-fast-rs
agy-fast install
agy-fast doctor
```

以后升级时运行：

```sh
brew update && brew upgrade pymodel/tap/agy-fast-rs
agy-fast update
```

`brew upgrade` 只替换 Homebrew 自己的副本。插件有自己的程序副本，而 Homebrew 不允许 formula 修改您主目录中的文件。`agy-fast update` 会更新插件。它会安装 GitHub 上的最新发行版，该版本可能比 Homebrew 中的更新。在 `main` 通道上，它只进行检查：请改为[重新安装插件](#检查并应用更新)。

在默认的 `auto` 模式下（插件版本高于 v0.10.0），通常不需要第二条命令；只有之前改过该设置时，才需要运行 `agy-fast config --auto-update auto`。会话启动时会发现 Homebrew 中的新版本，并在后台开始更新，无需等到正常的检查间隔结束。更新完成之后启动的会话会使用新版本。每个 Homebrew 版本只有一次这样的提前检查，并且在另一次检查之后可能有 5 分钟的间歇。如果更新失败，则重新按正常间隔检查。如果只想收到通知，请运行 `agy-fast config --auto-update notify`。

这种提前检查要求使用 `release` 通道和官方仓库，并且插件是带有自己程序的副本（或干净的 git 克隆），而不是链接。它不会查找您已跳过的版本。在所有其他情况下，请[自行更新插件](#检查并应用更新)。

更旧的插件没有这个功能。请运行一次 `agy-fast update`。

如需让插件与 Homebrew 中的版本完全一致，或在没有网络连接时更新插件，请从 Homebrew 的副本安装。请使用完整路径，因为直接运行 `agy-fast` 可能会启动 `~/.local/bin` 中的旧副本：

```sh
AGY_FAST_PLUGIN_SOURCE=embedded "$(brew --prefix)/bin/agy-fast" install --force
```

### Windows（PowerShell 5.1+ / 7+）

```powershell
powershell -ExecutionPolicy ByPass -c "irm https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.ps1 | iex"
```

或者下载脚本后带参数运行：

```powershell
.\scripts\install.ps1 -Version v0.1.0 -ToolProfile readonly -RulesProfile compact -AddToPath
```

### 自动安装器做了什么

1. 检测操作系统和 CPU 架构（`aarch64-apple-darwin`、`x86_64-apple-darwin`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`、`x86_64-pc-windows-msvc`）。
2. 下载发布归档及其 `.sha256` 校验和文件，在解压前执行 **SHA-256 校验，失败即中止**。
3. 运行 `agy-fast-mcp install --bin-shim`，它会：
   - 以干净的权限暂存插件包（配置/规则/资源文件为 `0644`，`bin/agy-fast-mcp` 为 `0755`，插件目录内没有重复的 `bin/agy-fast` 符号链接），并委托 `agy plugin install <stage_dir>` + `agy plugin enable agy-fast` 完成全局注册，使 Antigravity 记录原生的 `"source": "antigravity"` 来源（如果 `agy` 不可用，或使用了 `--no-enable` 或项目目标，则回退为原子的暂存与替换）。
   - 把 `<plugin_dir>/bin/agy-fast-mcp(.exe)` 的**具体绝对路径**写入 `mcp_config.json`（`"command"` 中绝不出现未展开的 `${PLUGIN_ROOT}`）。
   - 把**操作系统原生**的 `SessionStart` 钩子和路由钩子写入 `hooks.json`（Unix 用 POSIX `sh`，Windows 用 `cmd.exe`），失败时输出 `{}` 放行。
   - 重新安装时保留个人的 `rules/*.local.md` 文件和已保存的偏好设置（`~/.gemini/cache/agy-fast/config.json`）。
   - 创建受管理的 `PATH` shim（Unix 上是 `~/.local/bin` 中的 `agy-fast` 和 `agy-fast-mcp`；Windows 上是 `%LOCALAPPDATA%\Programs\agy-fast\bin` 中的 `.cmd` 包装脚本），不会覆盖无关的程序。`PATH` 中已有的 Homebrew 或 Cargo 二进制文件，会在 `agy-fast doctor` 中识别为已验证的外部 shim（`status: "external"`）。
   - 同步隔离的 T3 Code ACP / `GEMINI_HOME` 配置（除非使用 `--no-acp`）。
   - 绝不手动编辑 `~/.gemini/config/config.json`。
   - 运行 `agy-fast doctor`，验证实际的 MCP `initialize` + `tools/list` + `tools/call`、实际的 `SessionStart` 钩子执行、`PATH` shim、`workspaceShadow`、各使用环境，以及 `agy plugin validate --strict`。

## 2. 验证发布来源证明（可选）

GitHub Release 的预构建二进制文件附带 GitHub SLSA 证明（`dist-workspace.toml` 中的 `github-attestations = true`）。使用 GitHub CLI 验证已安装的二进制文件：

```sh
gh attestation verify "$HOME/.gemini/config/plugins/agy-fast/bin/agy-fast-mcp" --owner PyModel
```

## 3. 各使用环境的集成

Antigravity 会自动在 Antigravity App、Antigravity IDE 和 Antigravity CLI（`agy`）之间共用 `~/.gemini/config/plugins/agy-fast`。

### Antigravity CLI（`agy`）

1. 启动新的 `agy` 会话。
2. 运行 `/plugin`（或 `agy plugin list`），确认列出了 `agy-fast` 且状态为 `enabled`。
3. 运行 `/mcp`，确认 `agy-fast_fast` 服务器已连接（`✓`），并带有预期的工具。
4. 运行 `/hooks`，确认 `agy-fast-snapshot`（`SessionStart`）和 `agy-fast-routing`（`PostToolUse`、`PreInvocation`、`PreToolUse`）已生效。
5. 运行 `/token-dashboard`，启动或打开本地的实时 token 与遥测仪表板（安装和更新时会自动放置 `skills/token-dashboard/SKILL.md`）。

### Antigravity 桌面 App 与 Antigravity IDE

1. 打开 **Plugins > Installed > agy-fast**（在 Software Engineering 布局中；IDE 中为 **... > Customizations > Plugins**），确认 **agy-fast** 已启用。
2. 在 MCP 面板/标签页中，找到 **`agy-fast_fast`** 服务器（`plugin_name` + `_` + `server_name`）。
3. `agy-fast-mcp install` 会把二进制文件的具体绝对路径写入 `mcp_config.json`，因此从 macOS 图形界面启动时（只继承 `launchd` 的精简 `PATH`）也能可靠地启动 MCP 服务器，无需修改 shell 配置文件。
4. 在聊天中输入 `/token-dashboard`，启动或打开本地的实时 token 与遥测仪表板（也可以传入 `--days 30` / `--export report.html`）。

### 工作区（项目）安装

只在单个仓库中安装 `agy-fast`，不改动全局配置：

```sh
agy-fast-mcp install --project /path/to/repo
```

这会安装到 `/path/to/repo/.agents/plugins/agy-fast`。如果工作区插件与全局安装同时存在，Antigravity 会加载工作区副本，`agy-fast doctor` 会报告 `workspaceShadow.shadowsGlobal: true`。

### T3 Code / 隔离的 `GEMINI_HOME` ACP 配置

全局安装会自动发现并同步 `~/.t3/userdata/providers/antigravity/*` 和 `$GEMINI_HOME` 下的隔离 ACP 配置。传入 `--no-acp` 可跳过同步。用 `agy-fast config` 保存的偏好设置也适用于这些配置。如果某个配置自己的 `cache/agy-fast/config.json` 中设置了某个键，则仅该键以其自身的值为准。

> [!NOTE]
> 在某些宿主中，Antigravity ACP `1.5.25+` 可能无法加载 eager 模式（预先加载）的 MCP 工具。如果遇到此问题，请运行 `agy-fast config --tool-loading lazy`。

## 4. 从 GitHub 直接运行 `agy plugin install`

如果 `agy-fast-mcp` 已在 `PATH` 中（例如通过 Homebrew 或 `cargo install` 安装），也可以直接通过 `agy` 安装插件：

```sh
agy plugin install https://github.com/PyModel/agy-fast-rs
```

仓库的 `mcp_config.json` 使用 `"command": "agy-fast-mcp"`，通过 `agy plugin validate` 时没有任何 MCP/清单警告。不过，请注意以下限制：

- `agy plugin install <url>` 只会把源码仓库一次性克隆到 `~/.gemini/config/plugins/agy-fast`。Antigravity 没有内置的插件自动更新器。
- 由于源码仓库不打包 `agy-fast-mcp` 二进制文件，除非 `agy-fast-mcp` 已在 `PATH` 中，否则 MCP 服务器以及 `SessionStart` 钩子或后台更新器都不会运行。
- 当 `agy-fast-mcp` 已在 `PATH` 中，且克隆目录保持干净（除 `rules/*.local.md` 外没有本地修改、未提交或未跟踪的文件、stash 或未推送的提交）时，运行 `agy-fast update` 或后台 `auto` 更新会自动将其转换为可自我更新的原生插件包，同时保留 `rules/*.local.md`。包含本地改动的脏克隆会保持原样，以保护本地工作。
- 对于 macOS 上的图形应用，`launchd` 会精简 `PATH`，建议使用一条命令自动安装或 `agy-fast-mcp install`，让 `mcp_config.json` 固定二进制文件的具体路径。

如需手动切换到自包含的原生安装（或恢复有本地改动或损坏的克隆）：

```sh
agy plugin uninstall agy-fast
curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh | bash
agy-fast config --auto-update auto
```

如果 `agy-fast_fast` 之前在 `~/.gemini/config/mcp_config.json` 中被禁用，请删除 `mcpServers.agy-fast_fast` 下的 `"disabled": true`，然后启动新会话（`agy-fast doctor` 会检测并报告此状态，但不会编辑您的全局 `mcp_config.json`）。

## 5. 升级、回滚与完全卸载

### 检查并应用更新

检查是否有新版本：

```sh
agy-fast update --check
```

对于以复制方式安装的原生纯 Rust 版本（以及 `agy-fast-mcp` 在 `PATH` 中的干净 git 克隆），`agy-fast update`（或 `agy-fast update --prompt`）会下载最新的 GitHub Release 归档，校验 SHA-256（`sha256.sum` 或 `.sha256`），对暂存的二进制文件做冒烟测试，原子地替换当前插件包（保留 `rules/*.local.md` 和已保存的偏好设置），同步受管理的 shim 和隔离的 ACP 配置，并在更新后运行 `doctor`。

旧版更新程序可以安装新的二进制文件，但可能保留旧的 `README.md`。如果 **Plugins > Installed > agy-fast > Overview** 仍显示损坏的图片，请在发行通道上使用新的二进制文件运行一次 `agy-fast update --force`。即使版本号没有变化，此命令也会下载并重新安装最新发行版。重新加载应用，再次检查 Overview。

`SessionStart` 时的后台更新检查默认为 `auto` 模式，会在 `release` 通道上自动安装经校验的更新。如果只想收到通知或关闭后台检查，请运行 `agy-fast config --auto-update notify` 或 `agy-fast config --auto-update off`。

如果更新改变了插件的工具列表、规则或技能，每个已打开的 `agy` 会话的提示词都会随之改变。这些会话会失去提示词缓存，并重新发送全部上下文。因此在 `auto` 模式下，这类更新会等到上次更新 24 小时之后才安装。其他更新立即安装，而 `agy-fast update` 从不等待。

对于 `main` 通道更新或链接/源码安装，请通过重新安装经校验的发布版来升级（如果使用自定义 shim 目录，请传入 `--bin-shim-dir <dir>`）：

```sh
# macOS / Linux（重新下载经校验的最新发布版，并刷新原生路径和 shim）
curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh | bash

# 或使用自定义 shim 目录
./scripts/install.sh --bin-shim-dir /custom/bin
```

```powershell
# Windows（重新下载经校验的最新发布版；如使用自定义目录，请传入 -BinShimDir）
.\scripts\install.ps1 -AddToPath
```

### 完全卸载

```sh
agy-fast uninstall
# 或通过引导脚本：
./scripts/install.sh --uninstall
```

`uninstall` 委托 `agy plugin uninstall agy-fast` 完成全局删除（`agy` 不可用时安全回退），只删除指向被卸载插件的受管理 `PATH` shim，删除已同步的隔离配置，并清理工作区 `GEMINI.md` 文件中记录在案的 Swarm CLI 区块。它绝不修改无关的用户文件或 `~/.gemini/config/config.json`。
