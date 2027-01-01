# Architecture & Security

English | [简体中文](zh-CN/ARCHITECTURE.md)

`agy-fast-rs` is designed as a single, zero-dependency pure-Rust binary (`agy-fast-mcp`) that serves simultaneously as an MCP stdio server, a subagent/script CLI runner, a `SessionStart` hook, an offline transcript analyzer, a release updater, and a self-contained Antigravity plugin installer.

## System Architecture

```mermaid
flowchart TD
    User["User / Antigravity App / IDE / agy CLI"] --> Entry["agy-fast-mcp (Single Pure-Rust Binary)"]
    Entry -->|"default stdio"| MCP["MCP Stdio Server (NDJSON & Content-Length)"]
    Entry -->|"--cli <cmd>"| CLI["CLI Runner (Subagents & Swarm Workers)"]
    Entry -->|"session-start"| Hook["SessionStart Hook (Fail-Open JSON Snapshot)"]
    Entry -->|"routing-hook"| Routing["Routing Hook (PostToolUse count, PreInvocation reminder, PreToolUse swarm note)"]
    Entry -->|"install / update / doctor / uninstall"| Inst["Self-Contained Plugin Installer"]
    Entry -->|"benchmark"| Bench["Offline Transcript Analyzer"]
    Entry -->|"dashboard"| Dash["Live Loopback HTTP/SSE Token Dashboard"]

    MCP --> Tools["5 Batched Tools (batch_search, apply_edits, quick_outline, read_slices, run_checks)"]
    CLI --> Tools

    Inst --> Bundle["Embedded Plugin Bundle (include_bytes!/include_str!)"]
    Inst --> Stage["Stage Bundle + agy plugin install Delegation & Atomic Fallback"]
    Inst --> Shims["Managed PATH Shims + Verified External PATH Detection"]
    Inst --> AgyCLI["agy CLI Integration (plugin install/enable/uninstall, validate --strict, list --json)"]
```

## Core Design Decisions

### 1. Single-Binary Embedded Plugin Bundle (`src/phase2/installer/bundle.rs`)
- Standalone binaries distributed via `cargo-dist`, Homebrew, or GitHub Releases do not live inside a git checkout.
- Embedding `plugin.json`, `mcp_config.json`, `hooks.json`, `rules/AGENTS.md`, `skills/token-dashboard/SKILL.md`, SVG icons, `LICENSE`, and the Antigravity-formatted `assets/plugin-readme.md` (staged as `README.md`) at compile time allows `agy-fast-mcp install` to run from any directory with zero network calls or runtime files.
- When invoked from a source checkout, `resolve_plugin_source()` prefers the local checkout directory.

### 2. Concrete Installed Paths & Cross-Surface Discovery
- Antigravity App, Antigravity IDE, and `agy` CLI all discover global plugins from `~/.gemini/config/plugins/<dir>/` (and workspace plugins from `.agents/plugins/<dir>/`).
- Antigravity does **not** expand `${PLUGIN_ROOT}` inside `mcp_config.json` `"command"`, and macOS GUI apps launched via `launchd` inherit a stripped `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`).
- During staging, `apply_native_install_paths(stage_dir, final_plugin_dir, ...)` writes the concrete final path (`<final_plugin_dir>/bin/agy-fast-mcp(.exe)`) into `mcp_config.json` and an OS-native command (`sh` on Unix, `cmd.exe` on Windows) into `hooks.json`. Computing paths from `final_plugin_dir` guarantees temporary `.agy-fast-stage-*` paths never leak into installed configs.

### 3. Canonical `agy plugin install` Delegation & Atomic Fallback
- Global installs materialize a clean staged plugin directory (`0644` for non-executable files, `0755` for `bin/agy-fast-mcp`, with no duplicate `bin/agy-fast` symlink inside the plugin directory), apply settings, restore any `rules/*.local.md` overrides, and delegate registration to `agy plugin install <stage_dir>` + `agy plugin enable agy-fast` so Antigravity records native `"source": "antigravity"` provenance.
- When `agy` CLI is absent or `--no-enable` / project / custom targets are used, `install` falls back to same-parent atomic stage-and-swap with rollback. On Windows or when a running MCP host holds a directory handle lock (`EACCES`/`EBUSY`/`ERROR_SHARING_VIOLATION`), `install` falls back to atomic per-file replacement writing `plugin.json` last so version markers never advance prematurely.

### 4. Separation of Control Plane and User Config
- `agy-fast` **never** reads or writes `~/.gemini/config/config.json` directly (which holds user settings, permission grants, and OAuth/MCP state).
- Plugin lifecycle state is delegated strictly to `agy plugin install/enable/uninstall` when `agy` CLI is available, or left to the user in Antigravity (`Plugins > Installed > agy-fast`).

## Security Boundaries & Threat Model

| Surface | Control |
| :--- | :--- |
| Memory safety | `unsafe_code = "forbid"` crate-wide; pure-Rust TLS (`rustls`), no OpenSSL, no Node.js |
| File reads & symlinks | `O_NOFOLLOW` bounded regular-file reads (`read_regular_file_nofollow_bounded`), owner UID verification on Unix, explicit symlink refusal on destructive targets |
| Write containment | `apply_edits` resolves paths lexically (`normalize_lexical`) and refuses writes outside `cwd` by default; atomic rollback on multi-hunk/multi-file failure unless `bestEffort: true` |
| Subprocess hygiene | RAII process-group cleanup (`shutdown_children`), bounded pipe readers (no >64 KiB deadlock), bounded timeouts on all `agy` CLI and `doctor` probes |
| Supply chain & installers | `scripts/install.sh` and `scripts/install.ps1` enforce fail-closed SHA-256 verification before extraction; release artifacts include GitHub SLSA attestations; `updater.rs` enforces HTTPS-only allowlisted GitHub hosts and tag-hijack detection |
| Bin shims | `shims.rs` refuses to overwrite existing unmanaged executables or unrelated symlinks, and only removes shims verified to belong to the uninstalled plugin |
| Hook failure mode | `SessionStart` hook catches panics (`catch_unwind`), enforces bounded stdin timeout, and fails open with `{}` so it never blocks an Antigravity session |
