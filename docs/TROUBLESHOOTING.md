# Troubleshooting Runbook

English | [简体中文](zh-CN/TROUBLESHOOTING.md)

Concrete symptom-to-fix recipes for `agy-fast-rs` across Antigravity App, Antigravity IDE, `agy` CLI, and T3 Code / ACP.

## 1. `agy plugin validate --strict` Warns About `${PLUGIN_ROOT}` in `mcp_config.json`

- **Symptom:**
  `server "fast": ${PLUGIN_ROOT} and ${PLUGIN_DATA} aren't expanded in "command", only in "args", "env" and "cwd"`
- **Cause:** Antigravity only expands `${PLUGIN_ROOT}` inside `args`, `env`, and `cwd`, never inside `command`. Older installs or manual edits that put `${PLUGIN_ROOT}/bin/agy-fast-mcp` in `command` fail strict validation and can fail to spawn.
- **Fix:** Re-run `agy-fast-mcp install` (or `agy-fast config --reset` on an existing native install). The installer rewrites `mcp_config.json` `"command"` to the concrete absolute path `<plugin_dir>/bin/agy-fast-mcp(.exe)`.

## 2. MCP Server Works in `agy` CLI but Fails to Start in Antigravity Desktop App (macOS)

- **Symptom:** Tools appear in `agy` CLI, but Antigravity App launched from Dock/Spotlight fails to connect to `agy-fast_fast`.
- **Cause:** macOS GUI apps launched by `launchd` inherit a minimal `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`) that excludes `~/.local/bin`, `/opt/homebrew/bin`, and `~/.cargo/bin`. If `mcp_config.json` uses a bare `"command": "agy-fast-mcp"`, `launchd` cannot resolve it.
- **Fix:** Run `agy-fast-mcp install` so `~/.gemini/config/plugins/agy-fast/mcp_config.json` pins the concrete absolute binary path. Verify with `agy-fast doctor`.

## 3. `SessionStart` Hook Fails on Windows

- **Symptom:** Windows sessions emit a hook error or empty snapshot on startup.
- **Cause:** Antigravity runs `hooks.json` commands via `cmd.exe` on Windows, which cannot execute POSIX `for d in ...; do ...; done` loops.
- **Fix:** Run `agy-fast-mcp.exe install` on Windows. The installer writes a `cmd.exe`-native `SessionStart` command with fail-open `echo {}` fallback.

## 4. `Cannot replace ...: target is in use by a running MCP host process`

- **Symptom:** `install`, `update`, or `uninstall` reports a file/directory lock error (most common on Windows while Antigravity is open).
- **Cause:** The running MCP host holds an open handle to `bin/agy-fast-mcp.exe`.
- **Fix:** Close Antigravity App/IDE/`agy` sessions, re-run the command, then reopen Antigravity.

## 5. `agy-fast` Installed but Not Active in `agy` CLI

- **Symptom:** `agy-fast doctor` passes, or shows `agy plugin: DISABLED`, and tools are missing in `agy`.
- **Cause:** The plugin was previously disabled in Antigravity's user config, or installed with `--no-enable`.
- **Fix:**
  ```sh
  agy plugin enable agy-fast
  agy plugin list
  ```
  Start a new `agy` session and verify with `/plugin` and `/mcp`.

## 6. Antigravity ACP (`1.5.25+`) Fails to Load Eager Tools

- **Symptom:** `agy-fast doctor` prints `Warning: Antigravity ACP (1.5.25+) may fail to load eager MCP tools`.
- **Cause:** Some ACP hosts drop eager tool declarations on `1.5.25+`.
- **Fix:** Switch to lazy tool loading:
  ```sh
  agy-fast config --tool-loading lazy
  ```
  Start a new ACP thread or reload the provider.

## 7. `agy plugin validate` Fails on Custom `rules/*.local.md`

- **Symptom:** `agy plugin validate --strict` fails after adding `rules/AGENTS.local.md`.
- **Cause:** Named rule files outside `rules/AGENTS.md` require YAML frontmatter (`trigger: always_on`, `model_decision`, `glob`, or `manual`), and Antigravity silently truncates rule files above `24,000` bytes.
- **Fix:** Start `rules/AGENTS.local.md` with:
  ```markdown
  ---
  trigger: always_on
  ---
  ```
  Keep total rule size well under 24 KB (`agy-fast doctor` reports exact bytes and estimated tokens).

## 8. `scripts/install.sh` Reports `SHA-256 checksum mismatch`

- **Symptom:** Installation aborts before extracting.
- **Cause:** Corrupted download, partial proxy response, or mismatched `--archive` / `--checksum` pair.
- **Fix:** Never bypass checksum verification. Re-run the download or re-download both the `.tar.gz`/`.zip` and its matching `.sha256` file from the official GitHub Release.

## 9. Plugin Not Visible in Antigravity Desktop App or Shadowed by Workspace

- **Symptom:** `agy-fast` works in `agy` CLI, or shows an unexpected version inside one repository, or does not appear in the Desktop sidebar.
- **Cause:**
  1. In Antigravity Desktop App, installed plugins appear under **Plugins > Installed > agy-fast** (in the **Software Engineering** layout), and the MCP server appears as **`agy-fast_fast`** in the MCP panel.
  2. A repository-local `.agents/plugins/agy-fast/` directory shadows the global `~/.gemini/config/plugins/agy-fast/` install.
- **Fix:** Run `agy-fast doctor` to check `agyPluginSource` (`"antigravity"`), `agyPluginEnabled`, and `workspaceShadow`. Re-run `agy-fast-mcp install --force` if `agyPluginSource` is missing, or remove/update `.agents/plugins/agy-fast` if a workspace copy is shadowing your global install.

## 10. `doctor` Reports a Binary Version Mismatch

- **Symptom:** `agy-fast doctor` reports `ok: false` and names a plugin whose `mcpCommand` runs an older version than the CLI or than its own manifest. A newer binary only reports `newer-binary`: the CLI is behind, and the plugin works.
- **Cause:** Homebrew or `cargo` updated the binary on `PATH`. The plugin directory, or a T3 Code ACP profile, still holds the old copy.
- **Fix:** Run `agy-fast update`, then start a new session. It also updates T3 Code ACP profiles that have their own copy of the plugin (always on Windows, elsewhere when they have local rules). The automatic update at session start does not do this. If `doctor` still reports the old binary, the manifest already has the new version: run `agy-fast update --force` to install the release again. A running session keeps its old server until it ends.

## 11. A Tool Receives `[]`, `true` or `null` Instead of Its Arguments

- **Symptom:** `apply_edits` or `batch_search` fails with a corrupted-arguments error, and telemetry shows `corrupted_host_args`.
- **Cause:** The call was already damaged in the Antigravity transcript. The server never received the data, so it cannot restore it.
- **Fix:** Do not retry the same call. Use `edit_file`, or `agy-fast-mcp --cli edit --stdin`. If it happens often, try `agy-fast config --tool-loading eager` outside ACP hosts (see section 6).

## 12. Clean Reset or Full Uninstall

```sh
# Reset saved agy-fast preferences (keeps plugin installed)
agy-fast config --reset

# Full clean removal (uninstalls via agy, removes managed shims and plugin dir)
agy-fast uninstall
```

## 13. `agy` CLI Lists the MCP Servers, but the Model Cannot Call Them

- **Symptom:** `agy-fast doctor` finds all tools, and `/mcp` lists `agy-fast_fast`. In a session, the model has no `call_mcp_tool`, or a call fails with `tool batch_search is not enabled for server agy-fast_fast`. This applies to every MCP server. `agy-fast doctor` prints `CLI skills  : WARNING`.
- **Cause:** `~/.gemini/antigravity-cli/skills` holds skills with too much description text. `agy` 1.6.1 then does not declare `call_mcp_tool`. In tests, 45.6 KB of descriptions kept the tools and 51.8 KB removed them; the number of skills did not matter. Skill managers often link the same skills into `~/.gemini/antigravity-cli/skills` and `~/.gemini/config/skills`.
- **Fix:** Keep the skills in `~/.gemini/config/skills`, which does not have this effect, and reduce `~/.gemini/antigravity-cli/skills`. Running sessions can still read skill files through the old path, so change it when they are done. If a skill manager fills the directory, remove it from that tool's targets. Then start a new session.

## 14. `doctor` Reports a Damaged, Unreachable or Disabled Plugin

- **Symptom:** `agy-fast doctor` exits `1` and names `plugin.json`, `mcp_config.json` or `hooks.json`, or says that the plugin or its server is disabled (including in the global `~/.gemini/config/mcp_config.json`).
- **Cause:** Antigravity cannot load the plugin or expose `agy-fast_fast` in this state, even when the `agy-fast-mcp` binary works. `agy plugin validate` accepts some of these states, for example an empty `mcp_config.json`, and `doctor` also fails if `~/.gemini/config/mcp_config.json` disables `agy-fast_fast` (`"disabled": true` under `mcpServers.agy-fast_fast`).
- **Fix:** Run the command in the message: `agy-fast install --force` restores the plugin files, also when `plugin.json` is lost or damaged, and enables a server that has `"disabled": true` in the plugin's `mcp_config.json`. `agy plugin enable agy-fast` enables the plugin. If `~/.gemini/config/mcp_config.json` disables `agy-fast_fast`, edit that file manually to remove `"disabled": true` under `mcpServers.agy-fast_fast` (`doctor` never edits your global `mcp_config.json`). If `plugin.json` names another plugin, `install` does not replace the directory. Move the directory away first, as the message says. Then start a new session.
- **Warnings:** Lines that start with `Warning` do not change the exit code. They show a loss that leaves the tools usable: missing rules, single tools in `disabledTools`, saved settings that cannot be read, a `SessionStart` hook that is slower than its limit, or an `agy` that gave no validation result.

## 15. macOS Says That `agy-fast-mcp` Was "Not Opened"

- **Symptom:** A dialog says that Apple could not verify `agy-fast-mcp`, or the command ends with `Killed: 9`.
- **Cause:** A browser downloaded the release archive and Finder unpacked it, so macOS put the binary in quarantine. The release binaries are not notarized by Apple.
- **Fix:** Click **Done**, delete the unpacked copy, and use the one-line installer or Homebrew. They verify the SHA-256 checksum and do not cause quarantine. For an offline install, give the downloaded archive to the installer: `./scripts/install.sh --archive <tar.gz> --checksum <sha256 file>`.

## 16. A Headless Plan-Mode Run Ends Without an Answer

- **Symptom:** `agy -p --mode plan`, or `agy -p "/plan ..."`, returns the status `SUCCESS` and an empty answer. The transcript ends with `user denied permission for mcp(agy-fast_fast/batch_search)`. `agy-fast doctor` prints `Plan mode`.
- **Cause:** In plan mode, `agy` (tested with 1.6.2 and 1.6.3) asks for approval of each MCP call that no `allow` rule covers. A headless run has nobody to ask, so `agy` refuses the call and ends the run. Other headless modes approve MCP calls. `agy` runs no hook for a refused call, so agy-fast telemetry shows no error.
- **Fix:** Add the three read-only tools to `~/.gemini/antigravity-cli/settings.json`, and keep the rules that are there. An `ask` or `deny` rule for the same tool wins over an `allow` rule. Rules in the shared `~/.gemini/config/config.json` (`userSettings.globalPermissionGrants`) count too. For one run only, give the same JSON to `agy --settings`.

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

  Do not use `mcp(agy-fast_fast/*)` for read-only sessions: it also approves `apply_edits` and `run_checks`, which change files and run commands.

Until the rules are there, the startup message tells a plan-mode session to use the built-in file tools, and routing reminders stay silent. With the three rules, the message tells the session to call only these tools, because a refused `apply_edits` or `run_checks` call ends the run too. agy-fast cannot see rules from `agy --settings` or the `--dangerously-skip-permissions` flag, so such a session gets the same message.

## 17. Installed via `agy plugin install <url>` and Auto-Update or Tools Do Not Run

- **Symptom:** You installed the plugin with `agy plugin install https://github.com/PyModel/agy-fast-rs`, and new releases never auto-install, or the MCP tools and `SessionStart` hook never run.
- **Cause:** Installing from the GitHub URL has four common failure modes:
  1. Antigravity (`agy`) clones the repository once into `~/.gemini/config/plugins/agy-fast` and has no built-in plugin auto-updater.
  2. Cloning the source repository bundles no `agy-fast-mcp` binary, so hooks fail open and exit `{}` (and the MCP server cannot start) unless `agy-fast-mcp` is already on `PATH`.
  3. Older versions — and dirty git clones with local edits, untracked files (outside `rules/*.local.md`), stashes, or unpushed commits — cannot self-update in place. Clean clones on current releases automatically convert into a native bundle when `agy-fast-mcp` is on `PATH`.
  4. Older versions defaulted `autoUpdate` to `notify`. Current versions default to `auto`, while an explicitly saved `notify` setting stays in effect until you change it.
- **Fix:** Switch cleanly to a self-contained native installation:

  ```sh
  agy plugin uninstall agy-fast
  curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh | bash
  agy-fast config --auto-update auto
  ```

  Check `~/.gemini/config/mcp_config.json` and remove `"disabled": true` under `mcpServers.agy-fast_fast` if present, then start a new session and verify with `agy-fast doctor`.
