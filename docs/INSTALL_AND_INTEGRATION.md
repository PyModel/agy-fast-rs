# Install & Integration Guide

English | [简体中文](zh-CN/INSTALL_AND_INTEGRATION.md)

This guide covers every supported way to install, verify, upgrade, and remove `agy-fast` across **Antigravity App (Desktop)**, **Antigravity IDE**, **Antigravity CLI (`agy`)**, and **T3 Code / ACP** profiles on macOS, Linux, and Windows.

## Installation Matrix

| Method | Best For | Auto-Configures Plugin | Installs `PATH` Shims | Works Offline |
| :--- | :--- | :--- | :--- | :--- |
| One-line auto-install (`scripts/install.sh` / `scripts/install.ps1`) | Most users (macOS, Linux, Windows) | Yes (`~/.gemini/config/plugins/agy-fast`) | Yes (`agy-fast`, `agy-fast-mcp`) | With `--archive` + `--checksum` or `--bin` |
| Homebrew (`brew install pymodel/tap/agy-fast-rs`) | Homebrew users on macOS & Linux | Run `agy-fast install` after install | Provided by Homebrew (`agy-fast`, `agy-fast-mcp`) | After `brew fetch` |
| Standalone binary (`agy-fast-mcp install --bin-shim`) | Users who installed via `cargo-dist` or Homebrew | Yes (uses embedded bundle) | Yes (with `--bin-shim`) | Yes |
| From source (`./scripts/install.sh --from-source`) | Contributors and custom builds | Yes | Yes | Yes (with cached crates) |
| Workspace install (`agy-fast-mcp install --project .`) | Per-repo team setup (`.agents/plugins/agy-fast`) | Yes (project-scoped) | Optional (`--bin-shim`) | Yes |
| `agy plugin install https://github.com/PyModel/agy-fast-rs` | Users with `agy-fast-mcp` already on `PATH` | Clones source repo only (no bundled binary; clean clones auto-convert to native bundles on update) | Requires `agy-fast-mcp` on `PATH` | No |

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
brew update && brew upgrade pymodel/tap/agy-fast-rs
agy-fast update
```

`brew upgrade` replaces the Homebrew copy only. The plugin has its own copy of the program, and Homebrew does not let a formula change files in your home directory. `agy-fast update` updates the plugin. It installs the latest release from GitHub, which can be later than the one that Homebrew has. On the `main` channel, it only checks: [reinstall the plugin](#check-and-apply-updates) instead.

In the default `auto` mode (with a plugin newer than v0.10.0), you usually do not need the second command; you only need to run `agy-fast config --auto-update auto` if you previously changed the setting. A session start sees the newer Homebrew version and starts the update in the background, without a wait for the normal check interval. Sessions that start after the update is complete use the new version. Each Homebrew version gets one such early check, and there can be a pause of 5 minutes after another check. If the update fails, the normal interval applies again. Run `agy-fast config --auto-update notify` if you prefer notices only.

This early check needs the `release` channel, the official repository, and a plugin that is a copy with its own program (or a clean git clone), not a link. It does not look for a version that you skipped. In all other cases, [update the plugin yourself](#check-and-apply-updates).

An older plugin does not have this function. Run `agy-fast update` once.

To give the plugin exactly the version that Homebrew has, or to update it without a network connection, install it from the Homebrew copy. Use the full path, because a plain `agy-fast` can start the old copy in `~/.local/bin`:

```sh
AGY_FAST_PLUGIN_SOURCE=embedded "$(brew --prefix)/bin/agy-fast" install --force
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
   - Stages the plugin bundle with clean permissions (`0644` for config/rule/asset files, `0755` for `bin/agy-fast-mcp`, with no duplicate `bin/agy-fast` symlink inside the plugin directory) and delegates global registration to `agy plugin install <stage_dir>` + `agy plugin enable agy-fast` so Antigravity records native `"source": "antigravity"` provenance (falling back to atomic stage-and-swap when `agy` is unavailable or `--no-enable` / project targets are used).
   - Writes the **concrete absolute path** to `<plugin_dir>/bin/agy-fast-mcp(.exe)` in `mcp_config.json` (never unexpanded `${PLUGIN_ROOT}` in `"command"`).
   - Writes **OS-native** `SessionStart` and routing hooks in `hooks.json` (POSIX `sh` on Unix, `cmd.exe` on Windows) with fail-open `{}` fallback.
   - Preserves any personal `rules/*.local.md` files and saved preferences (`~/.gemini/cache/agy-fast/config.json`) across re-installs.
   - Creates managed `PATH` shims (`agy-fast` and `agy-fast-mcp` in `~/.local/bin` on Unix; `.cmd` wrappers in `%LOCALAPPDATA%\Programs\agy-fast\bin` on Windows) without clobbering unrelated binaries. Homebrew or Cargo binaries already on `PATH` are detected as verified external shims (`status: "external"`) in `agy-fast doctor`.
   - Syncs isolated T3 Code ACP / `GEMINI_HOME` profiles (unless `--no-acp`).
   - Never hand-edits `~/.gemini/config/config.json`.
   - Runs `agy-fast doctor` to verify live MCP `initialize` + `tools/list` + `tools/call`, live `SessionStart` hook execution, `PATH` shims, `workspaceShadow`, surfaces, and `agy plugin validate --strict`.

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
4. Run `/hooks` to confirm `agy-fast-snapshot` (`SessionStart`) and `agy-fast-routing` (`PostToolUse`, `PreInvocation`, `PreToolUse`) are active.
5. Run `/token-dashboard` to launch or open the local live token and telemetry dashboard (`skills/token-dashboard/SKILL.md` is staged automatically on install and update).

### Antigravity Desktop App & Antigravity IDE

1. Open **Plugins > Installed > agy-fast** (in Software Engineering layout, or **... > Customizations > Plugins** in IDE) and confirm **agy-fast** is enabled.
2. In the MCP panel/tab, look for the **`agy-fast_fast`** server (`plugin_name` + `_` + `server_name`).
3. Because `agy-fast-mcp install` writes the concrete absolute binary path into `mcp_config.json`, macOS GUI launches (which inherit a minimal `launchd` `PATH`) start the MCP server reliably without needing shell profile edits.
4. Type `/token-dashboard` in chat to launch or open the local live token and telemetry dashboard (or pass `--days 30` / `--export report.html`).

### Workspace-Scoped (Project) Install

To install `agy-fast` inside a single repository without touching your global profile:

```sh
agy-fast-mcp install --project /path/to/repo
```

This installs to `/path/to/repo/.agents/plugins/agy-fast`. When a workspace plugin exists alongside a global install, Antigravity loads the workspace copy and `agy-fast doctor` reports `workspaceShadow.shadowsGlobal: true`.

### T3 Code / Isolated `GEMINI_HOME` ACP Profiles

Global installs automatically discover and sync isolated ACP profiles under `~/.t3/userdata/providers/antigravity/*` and `$GEMINI_HOME`. Pass `--no-acp` to skip isolated profile syncing. Preferences saved with `agy-fast config` apply to these profiles too. A key in a profile's own `cache/agy-fast/config.json` takes precedence for that key only.

> [!NOTE]
> Antigravity ACP `1.5.25+` can fail to load eager MCP tools in some hosts. If affected, run `agy-fast config --tool-loading lazy`.

## 4. Direct `agy plugin install` from GitHub

If `agy-fast-mcp` is already installed on your `PATH` (for example via Homebrew or `cargo install`), you can also install the plugin directly through `agy`:

```sh
agy plugin install https://github.com/PyModel/agy-fast-rs
```

The repository's `mcp_config.json` uses `"command": "agy-fast-mcp"` and passes `agy plugin validate` with zero MCP/manifest warnings. However, keep these limitations in mind:

- `agy plugin install <url>` only clones the source repository once into `~/.gemini/config/plugins/agy-fast`. Antigravity has no built-in plugin auto-updater.
- Because the source repository bundles no `agy-fast-mcp` binary, neither the MCP server nor the `SessionStart` hook or background updater runs unless `agy-fast-mcp` is already on `PATH`.
- When `agy-fast-mcp` is already on `PATH` and the clone is clean (no local edits, uncommitted or untracked files other than `rules/*.local.md`, stashes, or unpushed commits), `agy-fast update` or background `auto` updates automatically convert it into a native self-updating bundle while preserving `rules/*.local.md`. Dirty clones with local changes are left untouched to protect local work.
- For GUI apps on macOS where `PATH` is stripped by `launchd`, prefer the one-command installer or `agy-fast-mcp install` so `mcp_config.json` pins the concrete binary path.

To switch manually to a self-contained native install (or recover a dirty or broken clone):

```sh
agy plugin uninstall agy-fast
curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh | bash
agy-fast config --auto-update auto
```

If `agy-fast_fast` was previously disabled in `~/.gemini/config/mcp_config.json`, remove `"disabled": true` under `mcpServers.agy-fast_fast` and start a new session (`agy-fast doctor` detects and reports this state without editing your global `mcp_config.json`).

## 5. Upgrades, Rollback, and Clean Uninstall

### Check and Apply Updates

Check for newer releases:

```sh
agy-fast update --check
```

For copied native pure-Rust installations (and clean git clones when `agy-fast-mcp` is on `PATH`), `agy-fast update` (or `agy-fast update --prompt`) downloads the latest GitHub Release archive, verifies its SHA-256 checksum (`sha256.sum` or `.sha256`), smoke-tests the staged binary, atomically replaces the live bundle (preserving `rules/*.local.md` and saved preferences), syncs managed shims and isolated ACP profiles, and runs post-update `doctor`.

An older updater can install the new binary but leave the previous `README.md` in place. Check **Plugins > Installed > agy-fast > Overview**. If images still appear broken on the release channel, run `agy-fast update --force` once with the new binary. This downloads and reapplies the latest release even if the version is unchanged. Reload the app and check the Overview again.

Background `SessionStart` update checks default to `auto` mode and install verified updates automatically on the `release` channel. To receive notices only or disable background checks, run `agy-fast config --auto-update notify` or `agy-fast config --auto-update off`.

An update that changes the tool list, the rules or the skill of the plugin changes the prompt of every open `agy` session. Each of these sessions then loses its prompt cache and sends its whole context again. In `auto` mode, such an update therefore waits until 24 hours after the last update. Other updates install at once, and `agy-fast update` never waits.

For `main`-channel updates or linked/source installs, upgrade by reinstalling a verified release (pass `--bin-shim-dir <dir>` if you use a custom shim directory):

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

### Clean Uninstall

```sh
agy-fast uninstall
# or via bootstrap script:
./scripts/install.sh --uninstall
```

`uninstall` delegates global removal to `agy plugin uninstall agy-fast` (with safe fallback when `agy` is unavailable), removes only managed `PATH` shims pointing to the uninstalled plugin, removes any synced isolated profiles, and cleans tracked Swarm CLI blocks from workspace `GEMINI.md` files. It never modifies unrelated user files or `~/.gemini/config/config.json`.
