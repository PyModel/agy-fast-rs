# CLI, MCP Tools, and Configuration Reference

## Invocation Modes

`agy-fast-mcp` is a single multi-mode binary. When invoked via a symlink named `agy-fast`, installer subcommands (`install`, `config`, `status`, `doctor`, `swarm-brief`, `--version`) are dispatched directly while core modes (`--cli`, `mcp`, `session-start`, `updater`, `benchmark`, `--schema-compat=*`, `--tools=*`) continue through the standard front door.

| Mode | Command | Purpose |
| :--- | :--- | :--- |
| MCP stdio server | `agy-fast-mcp` (or `agy-fast mcp`) | JSON-RPC 2.0 over stdio (NDJSON and `Content-Length`) |
| CLI runner | `agy-fast-mcp --cli <cmd> [opts]` | Direct CLI access for subagents, scripts, and swarm workers |
| SessionStart hook | `agy-fast-mcp session-start` | Fast workspace snapshot JSON (fail-open `{}`) |
| Updater | `agy-fast-mcp updater [opts]` | Check for releases and manage update notices |
| Benchmark | `agy-fast-mcp benchmark <cmd>` | Offline Antigravity transcript analysis |
| Installer | `agy-fast-mcp <install\|config\|status\|doctor\|swarm-brief>` | Manage local plugin installation and diagnostics |

## MCP Tools

1. **`batch_search`** — Run 1–20 `text`, `regex`, `symbol`, `related`, `glob`, `fuzzy`, or read-only `git` queries in one call.
2. **`apply_edits`** — Apply 1–50 multi-hunk edits or file creations atomically (or with `bestEffort: true`), with optional `dryRun`, `diff`, and inline `verify`.
3. **`quick_outline`** — Extract symbol tables or compact skeletons across multiple files.
4. **`read_slices`** — Read targeted line ranges, symbol bodies, and outlines within a strict byte/character budget.
5. **`run_checks`** — Execute 1–12 commands concurrently with compact output filtering, `CI=1` default, `failFast` cancellation, and automatic spill-to-disk for large logs.

## CLI Examples

```sh
# Inspect supported CLI flags
agy-fast-mcp --cli --help

# Outline files
agy-fast-mcp --cli outline Cargo.toml src/main.rs

# Run batched search queries
agy-fast-mcp --cli search --path src --text "normalize_lexical" --git "status --short"

# Run concurrent checks with compact output
agy-fast-mcp --cli check --compact "cargo fmt --check" "cargo test"

# Apply edits from a JSON file or stdin
agy-fast-mcp --cli edit --from-file edits.json
agy-fast-mcp --cli edit --stdin <<'EOF'
{"edits":[{"path":"example.txt","create":"hello\n"}]}
EOF
```

## Environment Variables

| Variable | Effect |
| :--- | :--- |
| `GEMINI_HOME` | Override the default `~/.gemini` configuration/cache directory |
| `PLUGIN_ROOT` / `AGY_PLUGIN_ROOT` | Plugin directory hint for `session-start` hook discovery |
| `AGY_FAST_SPILL` | Set to `0` to disable spill files for truncated outputs |
| `AGY_FAST_SPILL_DIR` | Override the spill output directory |
| `AGY_FAST_AUTO_UPDATE` | Control update checks (`off`, `notify`, etc.) |
| `AGY_FAST_HOST` | Override detected Antigravity host surface/version (e.g. `desktop@2.36.0`) |
| `AGY_FAST_SCHEMA_COMPAT` | Override schema compatibility mode |

## Plugin Configuration

### `mcp_config.json`

```json
{
  "mcpServers": {
    "fast": {
      "command": "${PLUGIN_ROOT}/bin/agy-fast-mcp",
      "args": []
    }
  }
}
```

### Local Cutover & Rollback

After building `target/release/agy-fast-mcp`, you can atomically install or update a local Antigravity plugin directory:

```sh
# Dry run (default)
./scripts/cutover.sh

# Apply cutover
./scripts/cutover.sh --yes

# Roll back to backed-up configs
./scripts/cutover.sh --rollback
```

Personal routing rule overrides belong in `rules/AGENTS.local.md` and are preserved across updates.

## Release Workflow

Releases are configured with `release-please` (draft releases with tag creation) and `cargo-dist` (`dist-workspace.toml`, `create-release = false`). Edit `dist-workspace.toml` and regenerate `.github/workflows/release.yml` using:

```sh
dist generate
dist plan
```

Do not hand-edit `.github/workflows/release.yml`.
