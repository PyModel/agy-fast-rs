# Termux Compatibility Guide

English | [简体中文](zh-CN/TERMUX.md)

Notes for running pure-Rust `agy-fast-rs` in Termux on Android with Google Antigravity CLI (`agy`).

## 1. Prerequisites

`agy-fast-rs` has zero Node.js and zero OpenSSL dependencies, and includes a built-in pure-Rust multi-core search engine (no external `rg` binary required).

Install Rust and Git via Termux packages to build from source:

```bash
pkg install rust git
git clone https://github.com/PyModel/agy-fast-rs.git
cd agy-fast-rs
./scripts/install.sh --from-source
```

## 2. Shell Command Execution (`run_checks`)

In Antigravity CLI on Termux, built-in `run_command` can fail with `fork/exec .../agy.real: invalid argument`. Route non-interactive shell checks through `agy-fast`'s `run_checks`, keeping `timeoutSec <= 45` per command.

On non-standard Android app prefixes (e.g., `PREFIX=/data/user/0/com.agy/files/usr` where `/data/data/com.termux/files/usr/bin/sh` does not exist), `run_checks` and `apply_edits(verify)` automatically resolve `$PREFIX/bin/sh` (falling back to `sh` on `PATH`, `/bin/sh`, or `/system/bin/sh`).

## 3. Preserving Local Rule Overrides

Place Termux-specific agent routing rules in the installed plugin directory at `~/.gemini/config/plugins/agy-fast/rules/AGENTS.local.md` (for source checkouts, `rules/*.local.md` is also ignored by `.gitignore`) with the YAML frontmatter required by Antigravity. Automatic preservation during plugin updates applies to a readable regular file no larger than 256 KiB; back up symlinks or larger files before updating:

```markdown
---
trigger: always_on
---
```
