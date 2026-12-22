# Termux 兼容指南

[English](../TERMUX.md) | 简体中文

介绍如何在 Android 的 Termux 中，配合 Google Antigravity CLI（`agy`）运行纯 Rust 的 `agy-fast-rs`。

## 1. 前提条件

`agy-fast-rs` 不依赖 Node.js 和 OpenSSL，并内置纯 Rust 的多核搜索引擎（不需要外部的 `rg` 程序）。

通过 Termux 软件包安装 Rust 和 Git，然后从源码构建：

```bash
pkg install rust git
git clone https://github.com/PyModel/agy-fast-rs.git
cd agy-fast-rs
./scripts/install.sh --from-source
```

## 2. 执行 shell 命令（`run_checks`）

在 Termux 上的 Antigravity CLI 中，内置的 `run_command` 可能会失败，并提示 `fork/exec .../agy.real: invalid argument`。请改用 `agy-fast` 的 `run_checks` 执行非交互式 shell 检查，并让每条命令的 `timeoutSec <= 45`。

在非标准的 Android 应用前缀下（例如 `PREFIX=/data/user/0/com.agy/files/usr`，此时 `/data/data/com.termux/files/usr/bin/sh` 不存在），`run_checks` 和 `apply_edits(verify)` 会自动解析 `$PREFIX/bin/sh`（找不到时依次尝试 `PATH` 中的 `sh`、`/bin/sh` 或 `/system/bin/sh`）。

## 3. 保留本地规则覆盖

请把 Termux 专用的智能体路由规则放在已安装插件目录的 `~/.gemini/config/plugins/agy-fast/rules/AGENTS.local.md` 中（对于源码目录，`rules/*.local.md` 也已被 `.gitignore` 忽略），并加上 Antigravity 要求的 YAML frontmatter。插件更新时，只会自动保留可读且不超过 256 KiB 的常规文件；更新前请自行备份符号链接或更大的文件：

```markdown
---
trigger: always_on
---
```
