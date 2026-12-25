# AGY FAST

Single-binary, pure-Rust MCP server and CLI accelerator (`agy-fast-mcp`) for Google Antigravity, maintained by Elkaix — PyModel LLC.

Batches searches, edits, outlines, slices, and verification checks into single calls to reduce round-trip latency and prompt token overhead with zero Node.js or OpenSSL runtime dependencies.

## What's Included

### Five Batched MCP Tools (`agy-fast_fast`)

| Tool | Purpose | Key Bounds |
| :--- | :--- | :--- |
| `batch_search` | Run 1–20 `text`, `regex`, `symbol`, `related`, `bm25`, `impact`, `glob`, `fuzzy`, or read-only `git` queries in one call (with optional `dedup` and `groupNoisy`) | 1–20 queries, `<= 9.6 KB` inline cap |
| `apply_edits` | Apply 1–50 multi-hunk edits or file creations atomically (or `bestEffort: true`), with optional `dryRun`, `diff`, `expectedRev`, and inline `verify` | `create` XOR `hunks`, scoped to `cwd` |
| `quick_outline` | Extract symbol tables or compact skeletons across multiple files | Up to 40 files, `<= 9.6 KB` inline cap |
| `read_slices` | Read targeted symbol bodies, line ranges, outlines, `delta` unchanged stubs, or QUBO-budgeted context packs (`pack`) in one call with `[rev:...]` tokens | Up to 30 targets, `<= 9.6 KB` inline cap |
| `run_checks` | Execute 1–12 checks concurrently with compact filtering, `CI=1`, `failFast`, and spill-to-disk for large logs | 1–12 commands, 150s shared budget |

### Bundled Skill

- **`/token-dashboard`** (`skills/token-dashboard/SKILL.md`): Launches, inspects, or exports the loopback-only, read-only local token and telemetry dashboard (default port `127.0.0.1:4878`).

### Routing Rules & Lifecycle Hooks

- **Routing rules** (`rules/AGENTS.md`): Compact always-on tool routing guidance (`367 tok`, `1,468 B`).
- **Session snapshot hook** (`session-start`): Injects a bounded workspace snapshot (max `210 tok` / `840 B`) at session start and fails open with `{}` on timeout or error.
- **Routing reminder hook** (`routing-hook`): Tracks repeated shell searches on long sessions with a bounded 2s timeout and fails open.

## Common Commands

Run these from chat or a terminal after installation:

```sh
# Launch the local token and diagnostics dashboard (or type /token-dashboard in chat)
agy-fast dashboard --days 30

# Verify plugin files, MCP server health, hooks, and PATH shims
agy-fast doctor

# Inspect local token savings, tool timings, and recent errors
agy-fast telemetry summary --days 7
agy-fast telemetry errors --days 7

# Update to the latest verified release or inspect configuration
agy-fast update
agy-fast config --show
```

## Measured Performance

Benchmarked against upstream TypeScript `agy-fast` v0.4.0 (Node.js) across 41 interleaved samples on Apple M5 Max (`Darwin arm64`). See the [interactive benchmark portal](https://pymodel.github.io/agy-fast-rs/#vs-typescript) for full methodology and raw data.

| Workload / Metric | TypeScript `v0.4.0` | Rust `v0.6.0` (`agy-fast-rs`) | Improvement |
| :--- | ---: | ---: | ---: |
| Warm `batch_search` (4 queries, 2,000 files) | `61.99 ms` | `2.99 ms` | **20.7x faster** |
| Warm `quick_outline` (6 Rust files, skeleton) | `6.73 ms` | `0.68 ms` | **9.9x faster** |
| MCP cold start (`initialize`, fresh process) | `45.18 ms` | `4.75 ms` | **9.5x faster** |
| `SessionStart` hook (`session-start`) | `63.62 ms` | `22.34 ms` | **2.85x faster** |
| Peak process memory (RSS) | `58.69 MB` | `15.31 MB` | **3.83x less RAM** |
| Context saved vs raw reads (`quick_outline` 6 files) | `48,322 tok` raw | `2,107 tok` skeleton | **22.9x fewer tokens** |

## Documentation & Links

- [Repository & Full README](https://github.com/PyModel/agy-fast-rs)
- [Install & Integration Guide](https://github.com/PyModel/agy-fast-rs/blob/main/docs/INSTALL_AND_INTEGRATION.md)
- [CLI, MCP Tools & Configuration Reference](https://github.com/PyModel/agy-fast-rs/blob/main/docs/CLI_AND_CONFIG.md)
- [Troubleshooting Runbook](https://github.com/PyModel/agy-fast-rs/blob/main/docs/TROUBLESHOOTING.md)
- [Architecture & Security](https://github.com/PyModel/agy-fast-rs/blob/main/docs/ARCHITECTURE.md)
- [Issue Tracker](https://github.com/PyModel/agy-fast-rs/issues) · [Security Policy](https://github.com/PyModel/agy-fast-rs/blob/main/SECURITY.md) · [License (MIT)](https://github.com/PyModel/agy-fast-rs/blob/main/LICENSE)
