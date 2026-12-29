# 故障排查手册

[English](../TROUBLESHOOTING.md) | 简体中文

针对 `agy-fast-rs` 在 Antigravity App、Antigravity IDE、`agy` CLI 和 T3 Code / ACP 中的具体症状，给出对应的解决方法。

## 1. `agy plugin validate --strict` 针对 `mcp_config.json` 中的 `${PLUGIN_ROOT}` 发出警告

- **症状：**
  `server "fast": ${PLUGIN_ROOT} and ${PLUGIN_DATA} aren't expanded in "command", only in "args", "env" and "cwd"`
- **原因：** Antigravity 只在 `args`、`env` 和 `cwd` 中展开 `${PLUGIN_ROOT}`，绝不在 `command` 中展开。如果旧版安装或手动编辑把 `${PLUGIN_ROOT}/bin/agy-fast-mcp` 写入 `command`，严格验证会失败，程序也可能无法启动。
- **解决方法：** 重新运行 `agy-fast-mcp install`（对于已有的原生安装，也可以运行 `agy-fast config --reset`）。安装器会把 `mcp_config.json` 的 `"command"` 改写为具体的绝对路径 `<plugin_dir>/bin/agy-fast-mcp(.exe)`。

## 2. MCP 服务器在 `agy` CLI 中正常，但在 Antigravity 桌面 App 中无法启动（macOS）

- **症状：** 工具在 `agy` CLI 中可见，但从 Dock/Spotlight 启动的 Antigravity App 无法连接 `agy-fast_fast`。
- **原因：** 由 `launchd` 启动的 macOS 图形应用只继承精简的 `PATH`（`/usr/bin:/bin:/usr/sbin:/sbin`），其中不包含 `~/.local/bin`、`/opt/homebrew/bin` 和 `~/.cargo/bin`。如果 `mcp_config.json` 只写 `"command": "agy-fast-mcp"`，`launchd` 就找不到该程序。
- **解决方法：** 运行 `agy-fast-mcp install`，让 `~/.gemini/config/plugins/agy-fast/mcp_config.json` 固定二进制文件的具体绝对路径。用 `agy-fast doctor` 验证。

## 3. `SessionStart` 钩子在 Windows 上失败

- **症状：** Windows 会话启动时出现钩子错误或空快照。
- **原因：** 在 Windows 上，Antigravity 通过 `cmd.exe` 运行 `hooks.json` 中的命令，而它无法执行 POSIX 的 `for d in ...; do ...; done` 循环。
- **解决方法：** 在 Windows 上运行 `agy-fast-mcp.exe install`。安装器会写入 `cmd.exe` 原生的 `SessionStart` 命令，失败时用 `echo {}` 放行。

## 4. `Cannot replace ...: target is in use by a running MCP host process`

- **症状：** `install`、`update` 或 `uninstall` 报告文件/目录锁错误（最常见于 Antigravity 正在运行的 Windows）。
- **原因：** 正在运行的 MCP 宿主持有 `bin/agy-fast-mcp.exe` 的打开句柄。
- **解决方法：** 关闭 Antigravity App/IDE/`agy` 会话，重新运行命令，然后再打开 Antigravity。

## 5. `agy-fast` 已安装，但在 `agy` CLI 中未生效

- **症状：** `agy-fast doctor` 通过，或显示 `agy plugin: DISABLED`，而 `agy` 中没有这些工具。
- **原因：** 该插件之前在 Antigravity 的用户配置中被禁用，或安装时使用了 `--no-enable`。
- **解决方法：**
  ```sh
  agy plugin enable agy-fast
  agy plugin list
  ```
  启动新的 `agy` 会话，用 `/plugin` 和 `/mcp` 验证。

## 6. Antigravity ACP（`1.5.25+`）无法加载 eager 模式的工具

- **症状：** `agy-fast doctor` 输出 `Warning: Antigravity ACP (1.5.25+) may fail to load eager MCP tools`。
- **原因：** 某些 ACP 宿主在 `1.5.25+` 上会丢弃预先加载的工具声明。
- **解决方法：** 切换为按需加载工具：
  ```sh
  agy-fast config --tool-loading lazy
  ```
  开启新的 ACP 线程，或重新加载提供方。

## 7. `agy plugin validate` 在自定义的 `rules/*.local.md` 上失败

- **症状：** 添加 `rules/AGENTS.local.md` 之后，`agy plugin validate --strict` 失败。
- **原因：** `rules/AGENTS.md` 之外的命名规则文件必须带 YAML frontmatter（`trigger: always_on`、`model_decision`、`glob` 或 `manual`），而且 Antigravity 会静默截断超过 `24,000` 字节的规则文件。
- **解决方法：** 在 `rules/AGENTS.local.md` 的开头写入：
  ```markdown
  ---
  trigger: always_on
  ---
  ```
  让规则总大小远低于 24 KB（`agy-fast doctor` 会报告精确字节数和估算 token 数）。

## 8. `scripts/install.sh` 报告 `SHA-256 checksum mismatch`

- **症状：** 安装在解压之前中止。
- **原因：** 下载损坏、代理只返回了部分内容，或 `--archive` / `--checksum` 不配套。
- **解决方法：** 绝不要绕过校验。请重新运行下载，或从官方 GitHub Release 重新下载 `.tar.gz`/`.zip` 及其对应的 `.sha256` 文件。

## 9. 插件在 Antigravity 桌面 App 中不可见，或被工作区副本遮蔽

- **症状：** `agy-fast` 在 `agy` CLI 中正常，但在某个仓库中显示意外的版本，或没有出现在桌面版侧边栏中。
- **原因：**
  1. 在 Antigravity 桌面 App 中，已安装的插件位于 **Plugins > Installed > agy-fast**（**Software Engineering** 布局），MCP 服务器在 MCP 面板中显示为 **`agy-fast_fast`**。
  2. 仓库本地的 `.agents/plugins/agy-fast/` 目录会遮蔽全局安装 `~/.gemini/config/plugins/agy-fast/`。
- **解决方法：** 运行 `agy-fast doctor`，检查 `agyPluginSource`（`"antigravity"`）、`agyPluginEnabled` 和 `workspaceShadow`。如果缺少 `agyPluginSource`，请重新运行 `agy-fast-mcp install --force`；如果工作区副本遮蔽了全局安装，请删除或更新 `.agents/plugins/agy-fast`。

## 10. `doctor` 报告二进制文件版本不一致

- **症状：** `agy-fast doctor` 报告 `ok: false`，并指出某个插件的 `mcpCommand` 运行的版本比 CLI 或其自身清单更旧。如果二进制文件的版本较新，则只报告 `newer-binary`：说明 CLI 版本落后，插件可以正常工作。
- **原因：** Homebrew 或 `cargo` 更新了 `PATH` 中的二进制文件，但插件目录或某个 T3 Code ACP 配置中仍是旧副本。
- **解决方法：** 运行 `agy-fast update`，然后启动新会话。它也会更新拥有独立插件副本的 T3 Code ACP 配置（Windows 上总是如此，其他系统上则是配置中有本地规则时）。会话启动时的自动更新不会更新这些副本。如果 `doctor` 仍报告旧的二进制文件，说明清单中已经是新版本：请运行 `agy-fast update --force` 重新安装该版本。正在运行的会话在结束之前会一直使用旧服务器。

## 11. 工具收到 `[]`、`true` 或 `null`，而不是正确的参数

- **症状：** `apply_edits` 或 `batch_search` 因参数损坏而失败，遥测中显示 `corrupted_host_args`。
- **原因：** 该调用在 Antigravity 的会话记录中就已损坏。服务器从未收到这些数据，因此无法恢复。
- **解决方法：** 不要重试同一个调用。请改用 `edit_file` 或 `agy-fast-mcp --cli edit --stdin`。如果经常发生，可以在 ACP 宿主之外尝试 `agy-fast config --tool-loading eager`（见第 6 节）。

## 12. 重置设置或完全卸载

```sh
# 重置已保存的 agy-fast 偏好设置（保留已安装的插件）
agy-fast config --reset

# 完全删除（通过 agy 卸载，删除受管理的 shim 和插件目录）
agy-fast uninstall
```

## 13. `agy` CLI 列出了 MCP 服务器，但模型无法调用它们

- **症状：** `agy-fast doctor` 能找到所有工具，`/mcp` 也列出了 `agy-fast_fast`。但在会话中，模型没有 `call_mcp_tool`，或者调用失败并提示 `tool batch_search is not enabled for server agy-fast_fast`。所有 MCP 服务器都会受影响。`agy-fast doctor` 输出 `CLI skills  : WARNING`。
- **原因：** `~/.gemini/antigravity-cli/skills` 中技能的描述文本过多，此时 `agy` 1.6.1 不会声明 `call_mcp_tool`。测试中，描述文本为 45.6 KB 时工具仍然保留，51.8 KB 时工具消失；技能的数量没有影响。技能管理器常常把同一批技能同时链接到 `~/.gemini/antigravity-cli/skills` 和 `~/.gemini/config/skills`。
- **解决方法：** 把技能保留在 `~/.gemini/config/skills` 中（该目录没有这种影响），并精简 `~/.gemini/antigravity-cli/skills`。正在运行的会话可能仍通过旧路径读取技能文件，因此请等它们结束后再更改。如果该目录由技能管理器填充，请把它从该工具的目标中移除。然后启动新会话。

## 14. `doctor` 报告插件损坏、无法访问或已禁用

- **症状：** `agy-fast doctor` 以退出码 `1` 结束，并指出 `plugin.json`、`mcp_config.json` 或 `hooks.json`，或者说明插件或其服务器已禁用（包括在全局 `~/.gemini/config/mcp_config.json` 中被禁用）。
- **原因：** 在这种状态下，即使 `agy-fast-mcp` 程序正常，Antigravity 也无法加载插件或提供 `agy-fast_fast`。`agy plugin validate` 会接受其中一些状态（例如空的 `mcp_config.json`）；如果 `~/.gemini/config/mcp_config.json` 禁用了 `agy-fast_fast`（`mcpServers.agy-fast_fast` 下设置了 `"disabled": true`），`doctor` 同样会报错失败。
- **解决方法：** 运行消息中给出的命令：`agy-fast install --force` 会恢复插件文件（`plugin.json` 丢失或损坏时也可以），并启用插件自身的 `mcp_config.json` 中设置了 `"disabled": true` 的服务器。`agy plugin enable agy-fast` 会启用插件。如果是 `~/.gemini/config/mcp_config.json` 禁用了 `agy-fast_fast`，请手动编辑该文件，删除 `mcpServers.agy-fast_fast` 下的 `"disabled": true`（`doctor` 绝不会编辑您的全局 `mcp_config.json`）。如果 `plugin.json` 中是另一个插件的名称，`install` 不会替换该目录。请按消息的提示，先把该目录移走。然后启动新会话。
- **警告：** 以 `Warning` 开头的行不影响退出码。它们表示工具仍可使用，但有所缺失：缺少规则、`disabledTools` 中有个别工具、无法读取已保存的设置、`SessionStart` 钩子慢于其时限，或 `agy` 没有给出验证结果。

## 15. macOS 提示 `agy-fast-mcp`“未打开”

- **症状：** 对话框提示 Apple 无法验证 `agy-fast-mcp`，或命令以 `Killed: 9` 结束。
- **原因：** 发布归档由浏览器下载并由访达解压，因此 macOS 隔离了该二进制文件。发布版二进制文件没有经过 Apple 公证。
- **解决方法：** 点击 **完成**，删除解压出的副本，改用一行命令安装器或 Homebrew。它们会校验 SHA-256，且不会触发隔离。离线安装时，请把下载的归档交给安装器：`./scripts/install.sh --archive <tar.gz> --checksum <sha256 file>`。

## 16. 无界面的计划模式运行结束时没有回答

- **现象：** `agy -p --mode plan` 或 `agy -p "/plan ..."` 返回状态 `SUCCESS`，但回答为空。会话记录以 `user denied permission for mcp(agy-fast_fast/batch_search)` 结尾。`agy-fast doctor` 会输出 `Plan mode`。
- **原因：** 在计划模式下，对于没有 `allow` 规则的每个 MCP 调用，`agy`（已用 1.6.2 和 1.6.3 测试）都会请求批准。无界面运行没有人可以批准，因此 `agy` 会拒绝调用并结束运行。其他无界面模式会批准 MCP 调用。`agy` 不会为被拒绝的调用运行任何钩子，因此 agy-fast 遥测不会显示错误。
- **解决方法：** 将三个只读工具添加到 `~/.gemini/antigravity-cli/settings.json`，并保留已有的规则。针对同一工具的 `ask` 或 `deny` 规则优先于 `allow` 规则。共享文件 `~/.gemini/config/config.json`（`userSettings.globalPermissionGrants`）中的规则同样有效。如果只需用于一次运行，请将同样的 JSON 传给 `agy --settings`。

  ```json
  {
    "permissions": {
      "allow": [
        "mcp(agy-fast_fast/batch_search)",
        "mcp(agy-fast_fast/read_slices)",
        "mcp(agy-fast_fast/quick_outline)"
      ]
    }
  }
  ```

  不要为只读会话使用 `mcp(agy-fast_fast/*)`：它还会批准会修改文件的 `apply_edits` 和会运行命令的 `run_checks`。

在添加这些规则之前，启动消息会让计划模式会话使用内置文件工具，路由提醒也不会出现。添加这三条规则后，启动消息会要求会话只调用这三个工具，因为被拒绝的 `apply_edits` 或 `run_checks` 调用同样会结束运行。agy-fast 无法看到 `agy --settings` 中的规则或 `--dangerously-skip-permissions` 标志，因此这类会话也会收到同样的消息。

## 17. 通过 `agy plugin install <url>` 安装后无法自动更新或工具不运行

- **症状：** 您使用 `agy plugin install https://github.com/PyModel/agy-fast-rs` 安装了插件，但新版本从未自动安装，或者 MCP 工具和 `SessionStart` 钩子从未运行。
- **原因：** 从 GitHub URL 安装有四个常见原因：
  1. Antigravity（`agy`）只把仓库一次性克隆到 `~/.gemini/config/plugins/agy-fast`，没有内置的插件自动更新器。
  2. 克隆源码仓库不会打包 `agy-fast-mcp` 二进制文件，除非 `agy-fast-mcp` 已在 `PATH` 中，否则钩子会静默放行并输出 `{}`（MCP 服务器也无法启动）。
  3. 旧版本，以及存在本地修改、未跟踪文件（`rules/*.local.md` 除外）、stash 或未推送提交的脏 git 克隆，无法就地自我更新。在当前版本中，只要 `agy-fast-mcp` 在 `PATH` 中，干净的克隆会自动转换为原生插件包。
  4. 旧版本默认将 `autoUpdate` 设为 `notify`。当前版本默认为 `auto`，但如果此前明确保存过 `notify`，在您修改之前会一直保持该设置。
- **解决方法：** 干净地切换到自包含的原生安装：

  ```sh
  agy plugin uninstall agy-fast
  curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh | bash
  agy-fast config --auto-update auto
  ```

  检查 `~/.gemini/config/mcp_config.json`，如果 `mcpServers.agy-fast_fast` 下有 `"disabled": true`，请将其删除，然后启动新会话并运行 `agy-fast doctor` 验证。
