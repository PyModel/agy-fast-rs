# Install & Integration Guide

This guide covers every supported way to install, verify, upgrade, and remove `agy-fast` across **Antigravity App (Desktop)**, **Antigravity IDE**, **Antigravity CLI (`agy`)**, and **T3 Code / ACP** profiles on macOS, Linux, and Windows.

## Installation Matrix

| Method | Best For | Auto-Configures Plugin | Installs `PATH` Shims | Works Offline |
| :--- | :--- | :--- | :--- | :--- |
| One-line auto-install (`scripts/install.sh` / `scripts/install.ps1`) | Most users (macOS, Linux, Windows) | Yes (`~/.gemini/config/plugins/agy-fast`) | Yes (`agy-fast`, `agy-fast-mcp`) | With `--archive` + `--checksum` or `--bin` |
| Homebrew (`brew install pymodel/tap/agy-fast-rs`) | Homebrew users on macOS & Linux | Run `agy-fast install` after install | Provided by Homebrew (`agy-fast`, `agy-fast-mcp`) | After `brew fetch` |
| Standalone binary (`agy-fast-mcp install --bin-shim`) | Users who installed via `cargo-dist` or Homebrew | Yes (uses embedded bundle) | Yes (with `--bin-shim`) | Yes |
| From source (`./scripts/install.sh --from-source`) | Contributors and custom builds | Yes | Yes | Yes (with cached crates) |
| Workspace install (`agy-fast-mcp install --project .`) | Per-repo team setup (`.agents/plugins/agy-fast`) | Yes (project-scoped) | Optional (`--bin-shim`) | Yes |
| `agy plugin install https://github.com/PyModel/agy-fast-rs` | Users with `agy-fast-mcp` already on `PATH` | Yes (via `agy` CLI) | Requires binary on `PATH` | No |
| Legacy Node.js cutover (`./scripts/cutover.sh --yes`) | Migrating an existing Node.js `agy-fast` install | Yes (with `*.node.bak` rollback) | No | Yes |

## 1. One-Command Auto-Install

### macOS & Linux

```sh
curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh | bash
```

Pass custom options after `-s --`:

```sh
# Pin a release version, use compact rules and readonly tool profile
curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh \
  | bash -s -- --version v0.1.0 --profile readonly --rules-profile compact

# Preview actions without modifying disk
curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh \
  | bash -s -- --dry-run
```

### Homebrew (macOS & Linux)

`Formula/agy-fast-rs.rb` is automatically published to [`PyModel/homebrew-tap`](https://github.com/PyModel/homebrew-tap) on every GitHub Release via `.github/workflows/homebrew-tap.yml`.

```sh
brew install pymodel/tap/agy-fast-rs
agy-fast install
agy-fast doctor
```

To upgrade later:

```sh
brew upgrade pymodel/tap/agy-fast-rs
agy-fast install --force
```

### Windows (PowerShell 5.1+ / 7+)

```powershell
powershell -ExecutionPolicy ByPass -c "irm https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.ps1 | iex"
```

Or download and run with explicit parameters:

```powershell
.\scripts\install.ps1 -Version v0.1.0 -ToolProfile readonly -RulesProfile compact -AddToPath
```

### What the Auto-Installer Does

1. Detects your OS and CPU architecture (`aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `x86_64-pc-windows-msvc`).
2. Downloads the release archive and its `.sha256` checksum file, then performs **fail-closed SHA-256 verification** before extracting.
3. Runs `agy-fast-mcp install --bin-shim`, which:
   - Materializes the plugin bundle atomically via stage-and-swap into `~/.gemini/config/plugins/agy-fast` (`%USERPROFILE%\.gemini\config\plugins\agy-fast` on Windows).
   - Writes the **concrete absolute path** to `<plugin_dir>/bin/agy-fast-mcp(.exe)` in `mcp_config.json` (never unexpanded `${PLUGIN_ROOT}` in `"command"`).
   - Writes an **OS-native** `SessionStart` hook in `hooks.json` (POSIX `sh` on Unix, `cmd.exe` on Windows) with fail-open `{}` fallback.
   - Preserves any personal `rules/*.local.md` files across re-installs.
   - Creates managed `PATH` shims (`agy-fast` and `agy-fast-mcp` in `~/.local/bin` on Unix; `.cmd` wrappers in `%LOCALAPPDATA%\Programs\agy-fast\bin` on Windows) without clobbering unrelated binaries.
   - Syncs isolated T3 Code ACP / `GEMINI_HOME` profiles (unless `--no-acp`).
   - Enables the plugin via `agy plugin enable agy-fast` when `agy` CLI is installed (never hand-editing `~/.gemini/config/config.json`).
   - Runs `agy-fast doctor` to verify live MCP `initialize` + `tools/list` + `tools/call`, live `SessionStart` hook execution, `PATH` shims, and `agy plugin validate --strict`.

## 2. Verifying Release Provenance (Optional)

Prebuilt GitHub Release binaries ship with GitHub SLSA attestations (`github-attestations = true` in `dist-workspace.toml`). Verify an installed binary with GitHub CLI:

```sh
gh attestation verify "$HOME/.gemini/config/plugins/agy-fast/bin/agy-fast-mcp" --owner PyModel
```

## 3. Surface-Specific Integration

Antigravity automatically shares `~/.gemini/config/plugins/agy-fast` across Antigravity App, Antigravity IDE, and Antigravity CLI (`agy`).

### Antigravity CLI (`agy`)

1. Start a new `agy` session.
2. Run `/plugin` (or `agy plugin list`) to confirm `agy-fast` is listed and `enabled`.
3. Run `/mcp` to confirm the `agy-fast_fast` server is connected (`✓`) with its expected tools.
4. Run `/hooks` to confirm `agy-fast-snapshot` (`SessionStart`) is active.

### Antigravity Desktop App & Antigravity IDE

1. Open **Customizations > Installed** in the left sidebar (or **... > Customizations** in IDE).
2. Confirm **agy-fast** is toggled on.
3. Because `agy-fast-mcp install` writes the concrete absolute binary path into `mcp_config.json`, macOS GUI launches (which inherit a minimal `launchd` `PATH`) start the MCP server reliably without needing shell profile edits.

### Workspace-Scoped (Project) Install

To install `agy-fast` inside a single repository without touching your global profile:

```sh
agy-fast-mcp install --project /path/to/repo
```

This installs to `/path/to/repo/.agents/plugins/agy-fast`.

### T3 Code / Isolated `GEMINI_HOME` ACP Profiles

Global installs automatically discover and sync isolated ACP profiles under `~/.t3/userdata/providers/antigravity/*` and `$GEMINI_HOME`. Pass `--no-acp` to skip isolated profile syncing.

> [!NOTE]
> Antigravity ACP `1.5.25+` can fail to load eager MCP tools in some hosts. If affected, run `agy-fast config --tool-loading lazy`.

## 4. Direct `agy plugin install` from GitHub

If `agy-fast-mcp` is already installed on your `PATH` (for example via Homebrew or `cargo install`), you can also install the plugin directly through `agy`:

```sh
agy plugin install https://github.com/PyModel/agy-fast-rs
```

The repository's `mcp_config.json` uses `"command": "agy-fast-mcp"` and passes `agy plugin validate` with zero MCP/manifest warnings. For GUI apps on macOS where `PATH` is stripped by `launchd`, prefer `agy-fast-mcp install` so `mcp_config.json` pins the concrete binary path.

## 5. Upgrades, Rollback, and Clean Uninstall

### Check and Apply Updates

Check for newer releases:

```sh
agy-fast update --check
```

For native pure-Rust installations, `agy-fast update` checks release status and intentionally requires reinstalling a verified release binary (preserving your `rules/*.local.md` and saved preferences). Re-run the auto-installer or the new binary's `install` command (pass `--bin-shim-dir <dir>` if you use a custom shim directory):

```sh
# macOS / Linux (re-downloads latest verified release and refreshes native paths & shims)
curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh | bash

# Or with a custom shim directory
./scripts/install.sh --bin-shim-dir /custom/bin
```

```powershell
# Windows (re-downloads latest verified release; pass -BinShimDir if custom)
.\scripts\install.ps1 -AddToPath
```

### Legacy Node.js Cutover & Rollback

If migrating an existing Node.js `agy-fast` plugin install:

```sh
./scripts/cutover.sh          # interactive preview
./scripts/cutover.sh --yes    # atomic cutover (saves *.node.bak)
./scripts/cutover.sh --rollback
```

### Clean Uninstall

```sh
agy-fast uninstall
# or via bootstrap script:
./scripts/install.sh --uninstall
```

`uninstall` disables `agy-fast` via `agy plugin disable agy-fast`, removes only managed `PATH` shims pointing to the uninstalled plugin, removes the plugin directory (and synced isolated profiles), and cleans tracked Swarm CLI blocks from workspace `GEMINI.md` files. It never modifies unrelated user files or `~/.gemini/config/config.json`.
