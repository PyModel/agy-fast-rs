# CLI, MCP Tools, and Configuration Reference

English | [简体中文](zh-CN/CLI_AND_CONFIG.md)

## Invocation Modes

`agy-fast-mcp` is a single multi-mode binary. When invoked via a symlink named `agy-fast` (or with `AGY_FAST_INVOKED_AS=agy-fast` via Windows `.cmd` shims), installer subcommands (`install`, `update`, `uninstall`, `config`, `swarm-brief`, `status`, `doctor`, `--version`, `--help`) are dispatched directly while core modes (`--cli`, `session-start`, `updater`, `benchmark`, `--schema-compat=*`, `--tools=*`) continue through the standard front door.

| Mode | Command | Purpose |
| :--- | :--- | :--- |
| MCP stdio server | `agy-fast-mcp` | JSON-RPC 2.0 over stdio (NDJSON and `Content-Length`) |
| CLI runner | `agy-fast-mcp --cli <cmd> [opts]` | Direct CLI access for subagents, scripts, and swarm workers |
| SessionStart hook | `agy-fast-mcp session-start` | Fast workspace snapshot JSON (fail-open `{}`) |
| Updater | `agy-fast-mcp updater [opts]` | Check for releases and manage update notices |
| Benchmark | `agy-fast-mcp benchmark <cmd>` | Offline Antigravity transcript analysis |
| Dashboard | `agy-fast-mcp dashboard [opts]` | Live loopback HTTP/SSE telemetry & token ledger (or `--export` / `--json`) |
| Installer | `agy-fast-mcp <install\|update\|uninstall\|config\|swarm-brief\|status\|doctor>` | Manage plugin installation, shims, configuration, and diagnostics |

## Installer Subcommands & Key Flags

| Subcommand | Description | Key Flags |
| :--- | :--- | :--- |
| `install` | Install or re-install the plugin from local checkout or embedded bundle (delegating global installs to `agy plugin install`) | `--project [dir]`, `--target <dir>`, `--bin-shim`, `--bin-shim-dir <dir>`, `--tool-loading eager\|lazy`, `--profile full\|readonly\|minimal`, `--rules-profile default\|compact`, `--no-enable`, `--no-acp`, `--dry-run`, `--force`, `--quiet` |
| `update` | Check for newer releases and apply verified native binary updates in place | `--check`, `--prompt`, `--skip-version <ver\|none>`, `--force`, `--channel release\|main`, `--repo <url\|default>`, `--bin-shim-dir <dir>`, `--dry-run` |
| `status` / `doctor` | Live health check (MCP `initialize`/`tools/list`/`tools/call`, `SessionStart`, shims + external `PATH` detection, `workspaceShadow`, surfaces, `agy plugin validate --strict`). JSON has `problems` (exit `1`, each with its repair command) and `warnings` (exit `0`) | `--json`, `--bin-shim-dir <dir>`, `--project [dir]`, `--target <dir>`, `--no-acp` |
| `config` | View, persist, or reset preferences in `~/.gemini/cache/agy-fast/config.json` | `--tool-loading`, `--profile`, `--rules-profile`, `--auto-update`, `--interval`, `--channel`, `--edits-format`, `--spill`, `--swarm-rules`, `--telemetry on\|off`, `--routing-reminders`, `--reset`, `--json` |
| `swarm-brief` | Print compact `agy-fast-mcp --cli` instructions for subagent/swarm briefs | `--profile <preset>`, `--target <dir>` |
| `uninstall` | Uninstall via `agy plugin uninstall agy-fast` (with fallback), remove managed shims, and clean tracked swarm rules | `--project [dir]`, `--target <dir>`, `--bin-shim-dir <dir>`, `--no-enable`, `--no-acp`, `--dry-run` |

## MCP Tools

1. **`batch_search`** — Run 1–20 `text`, `regex`, `symbol`, `related`, `bm25`, `impact`, `glob`, `fuzzy`, or read-only `git` queries in one call (`maxChars` 500–9,600), with optional `dedup` clone collapsing and `groupNoisy` grouping.
2. **`apply_edits`** — Apply 1–50 multi-hunk edits or file creations atomically (or with `bestEffort: true`), with optional `dryRun`, `diff`, and inline `verify` (`verifyTimeoutSec` max 150s; writes scoped to `cwd`).
3. **`quick_outline`** — Extract symbol tables or compact skeletons across up to 40 files (`mode: "outline" | "skeleton"`).
4. **`read_slices`** — Read targeted line ranges (`path:start-end`), symbol bodies (`path::sym`), outlines, `delta`/`session` unchanged stubs, or QUBO-budgeted context packs (`pack: { query, path?, maxChars? }`) within the 9,600 B UTF-8 cap.
5. **`run_checks`** — Execute 1–12 commands concurrently (`concurrency` 1–8) with compact output filtering, `CI=1` default, `failFast` cancellation, and automatic spill-to-disk for large logs.

### Broad answers

Antigravity shows up to 10,240 bytes of a tool result. It replaces a longer one with a file path. Every tool therefore answers within 9,600 bytes (`maxChars`).

`batch_search` keeps the location of each match when the answer does not fit:

- A `text` or `regex` query shows 40 matches with their text by default. The other matches, up to 500, are listed by file and line number, for example `src/app.ts: lines 12, 48, 90`. When the line numbers do not fit either, a file shows its number of matches. Set `maxResults` to change the first limit. To find them, the query reads all files instead of stopping at the first limit.
- A long path list is grouped by directory. `(+N more)` marks the paths that did not fit.
- A content search lists up to 8,000 files and reads files up to 32 MiB. Files above 2 MiB share a limit of 128 MiB for each search and 3 seconds of search time for each query, unless `path` names the file. A query that uses up this time passes over the remaining large files. A `multiline` query can take longer than 3 seconds, because one match can span the file. A `[warning: …]` line after the answer names what these limits left out, with the reason. The search passes without a warning over binary files, ignored and hidden files, dependency and build folders, lockfiles and minified files.
- `... [truncated: …]` appears only when a match or a path is missing from the answer. The full output is then in the spill file that the message names.

`run_checks` in compact mode shows the output of a passing command when it fits in 2 KB. The log of a known test runner shrinks to its summary, unless it also holds other lines. Longer output shows its summary and says how many lines it leaves out. Secrets that match a known pattern are redacted in both modes, as in the spill file. This covers the output, the commands and the source lines around an error. Use `outputMode: "full"` only for a log that you must read line by line.

### Editing and search options

Check the writer before relying on edit safeguards. Confirm `tools/list` advertises `expectedRev` and `rollbackOnVerifyFail` on the connected server. For CLI replay, use a binary built from a revision that supports both options. Check again after a fallback or downgrade. Older writers can silently ignore these fields. UTF-16 reads are read-only and omit the revision.

- Pass `skeletonFallback: true` to `read_slices` to replace oversized multiline symbol bodies with a signature preview and a `lineRanges` request. Pass `delta: true` to emit compact unchanged stubs for spans already read at the same `[rev:…]`. In MCP mode, sessions are tracked automatically per server connection; in one-shot `--cli` mode, pass `--session <id>` alongside `--delta` (without `--session <id>`, `--delta` is a no-op). Pass `pack: { query, path?, maxChars? }` to assemble a hard-budgeted QUBO context pack combining BM25, CSR call-graph `hk-relax` diffusion, and clone penalties.
- When a slice or symbol preview fits a continuation, pass the returned `lineRanges` to fetch the omitted rows. Each path starts at the server’s home directory (`~/`) or is absolute. Changing the default workspace on the same server cannot redirect the continuation to a different file with the same relative name. The preview shares its budget across ranges and groups the remaining ranges per file request. Check the spill file for full output when available. A very long line or a tiny budget can require a separate read.
- The packer preserves leading whitespace in `pack.path`. It rejects explicit paths with trailing whitespace and reports skipped matches with such names. This keeps a copied snippet path from selecting a different file in `apply_edits`.
- In `batch_search`, pass `dedup: true` to collapse near-duplicate matches (Jaccard >= 0.6) and `groupNoisy: true` to group `tests / mocks / generated` hits below source hits. Use `type: "bm25"` for code-aware BM25 lexical ranking, or `type: "impact"` with `<symbol>`, `<file>::<symbol>`, `@changed`, or `@staged` for CSR call-graph blast-radius analysis.
- Copy the 12 hex digits from `[rev:…]` into the matching `edits` entry as `expectedRev`. This optional check covers the whole decoded file. It ignores a UTF-8 BOM and treats CRLF as LF. Hunk edits preserve mixed line endings. The `[api-impact]` hint flags possible changes to exported declarations and appends external caller summaries when the call graph is already warm.
- Set `rollbackOnVerifyFail: true` with `verify` to restore original bytes and remove new files after a failed check, or when the server is told to stop before the check has passed. This option excludes `bestEffort`. Rollback skips files whose contents changed during verification and reports incomplete recovery. A stopping server waits at most 10 seconds for active writes and rollbacks. If they need longer, inspect the affected files. Side effects of the command itself remain. Without this option, failed checks leave edits in place.
- Search walks and snapshot layouts give `.antigravityignore` priority over `.rgignore`, `.ignore`, and `.gitignore`. The global ignore file is `core.excludesFile` from your own Git configuration, or else `$XDG_CONFIG_HOME/git/ignore` (`~/.config/git/ignore` when that variable is not set to an absolute path); `include` sections and the configuration of the repository are not used for it. An empty value or a relative path means no global ignore file. Explicit positive search globs can override ignore rules. Ignore files are not access controls.
- On Unix, the built-in search engine checks file metadata before pruning indexed paths. It scans candidates and unsupported patterns directly. Other platforms use direct scans because file timestamps alone cannot detect every rewrite. External directory and ignore changes can take up to five seconds to appear. `apply_edits` invalidates affected caches on writes.

### Optional Semantic Companion

`agy-fast-rs` intentionally stays a single pure-Rust binary with zero ONNX, embedding-model, or vector-database dependencies (`batch_search` provides lexical `bm25` ranking and CSR call-graph `impact`, and `read_slices` provides QUBO `pack`). If you also want neural semantic-embedding search over a codebase, you can run `semantic-rust-mcp` alongside `agy-fast-mcp` as an optional separate MCP server.

### Recovery and transport limits

After a guarded commit starts, cancelling the MCP reply leaves verification and recovery running. Keep the server running until recovery finishes. Process exit loses in-memory originals. Rollback checks file contents and identity, moves the current file aside, rechecks it, then restores without overwriting a new save. A conflict can leave a `.agy-recovery-*` directory beside the target. Inspect its `saved` file before retrying.

Use an exclusive workspace for rollback. Unix checks device and inode with open handles. Other platforms use creation times, which can collide or be preserved. Rollback refuses dangling-link overwrites on those platforms. Filesystems cannot guarantee recovery against writes through an already-open handle, concurrent parent directory replacement or a race during empty-directory removal.

MCP rejects tool calls before execution if the empty success response exceeds 16,384 serialized bytes. Errors echo the exact request ID, even when the ID prevents a minimal error from fitting.

## CLI Examples

```sh
# Inspect supported CLI flags
agy-fast-mcp --cli --help

# Outline files
agy-fast-mcp --cli outline Cargo.toml src/main.rs
agy-fast-mcp --cli outline --skeleton src/main.rs

# Run batched search queries (a query-level "cwd" in batch_search JSON overrides the call cwd for that query)
agy-fast-mcp --cli search --path src --text "normalize_lexical" --git "status --short"
agy-fast-mcp --cli search --cwd src --regex "pub fn [a-z_]+" --dedup --group-noisy
agy-fast-mcp --cli search --bm25 "invoice tax calculation" --impact "@changed"

# Pack token-budgeted context or read delta-aware slices
agy-fast-mcp --cli pack "invoice tax calculation" --path src --max-chars 4000 --delta --session s1

# Run concurrent checks with compact output
agy-fast-mcp --cli check --compact "cargo fmt --check" "cargo test"

# Apply edits from a JSON file, stdin, or base64 JSON
agy-fast-mcp --cli edit --from-file edits.json
agy-fast-mcp --cli edit --path src/main.rs --old "fn a()" --new "fn b()"
agy-fast-mcp --cli edit --json-b64 eyJlZGl0cyI6W3sicGF0aCI6ImV4YW1wbGUudHh0IiwiY3JlYXRlIjoiaGVsbG9cbiJ9XX0=
agy-fast-mcp --cli edit --stdin <<'EOF'
{"edits":[{"path":"example.txt","create":"hello\n"}]}
EOF
```

## Swarm workers

Antigravity gives Swarm workers no MCP tools, no plugin rules, no plugin hooks and no startup snapshot. They do get the assignment that the lead writes. When the lead adds a worker, a `PreToolUse` hook puts a short note with the `agy-fast-mcp --cli` commands at the end of that assignment. Antigravity shows the change to the lead. The hook leaves three kinds of calls as they are: a `narrator` or `monitor`, an assignment that already has the commands, and every call in a plan-mode session. `agy-fast config --swarm-rules off` turns the note off, unless `AGY_FAST_SWARM_RULES=on` is set: the variable comes before the saved setting.

After an update from 0.18 or earlier, the first session that is not in plan mode adds the hook to the installed `hooks.json`, and later sessions use it. A `hooks.json` stays as it is when Git tracks it or gives no clear answer. Update a plugin that your team keeps in a repository there. `agy-fast doctor` warns when the hook is missing.

### Blocks from earlier versions

With `--swarm-rules on`, versions up to 0.18 kept the commands in a marked block in the workspace `GEMINI.md`, and added a new `GEMINI.md` to `.git/info/exclude`. agy-fast no longer writes there. The next session in such a workspace removes the block, the exclusion, and the file if agy-fast created it. Plan-mode sessions do not do this, and a folder without write access stays as it is. So does a `GEMINI.md` when Git tracks it or gives no clear answer. `agy-fast config --swarm-rules off` and `agy-fast uninstall` clean every recorded workspace, including files that Git tracks.

When several profiles use the same repository, they coordinate changes to Git exclusions through `agy-fast-swarm-rules.lock` in the shared Git directory. That file and `swarm-rules-state.lock` in the cache directory stay in place after cleanup.

If cleanup cannot finish, the command exits with code 1. This applies to `agy-fast config`, to `agy-fast uninstall`, and to `agy-fast install` and `agy-fast update` with `--swarm-rules off`. The setting is already saved. The message names each path that still has something in place and gives the cause. With `agy-fast config --json`, read it in `swarmRulesCleanupNote`. The other commands have no JSON output. When a later run can finish the cleanup, the message ends with what to repeat. An uninstall removes the `agy-fast` command before it cleans the workspaces. To repeat it, run the `agy-fast-mcp` binary of a release with the same arguments. A `GEMINI.md` that became a symbolic link or a directory is reported once. agy-fast does not write through a link, so it stops tracking the file and leaves the block and its Git exclusion for you to delete. An exclusion that moved with its Git folder, as `git submodule absorbgitdirs` does, is also reported once.

These two commands have to reach a workspace to clean it. If its folder is missing, for example because its volume is away, the record goes and the block stays in the workspace.

## Routing reminders

In a long session, a model can forget the agy-fast rules and search with shell commands again. The `agy-fast-routing` hook counts these searches. `PostToolUse` sees each `run_command` and agy-fast MCP call. A command with one read-only search, such as `rg`, `grep` or `git log`, adds one, also when it pipes the result into `head` or `sort`. A command with multiple read-only searches counts once. A search with no matches (exit 1) counts. A denial, cancellation or explicit error does not. An agy-fast call resets the count unless the host reports a failure. Before the next model call, `PreInvocation` injects one short system message after 3 searches. The next reminders come after 6 and 12 searches, and a conversation gets at most 3. The message names `batch_search` and the `agy-fast-mcp --cli` fallback. It names only the `--cli` command in an `agy` CLI session whose skills can hide the MCP tools (see [Troubleshooting](TROUBLESHOOTING.md), section 13). A plan-mode session whose settings do not approve agy-fast gets no reminder (section 16).

When lazy loading is configured, the main session gets the `call_mcp_tool` fields at startup. Plan mode requires confirmed read permissions for this hint. The hook also checks the recent transcript for consecutive native reads or edits. It reserves the final reminder for a different operation or a missing file. A missing file in an all-read batch prompts a path lookup. The hint never includes file contents or paths from the error.

The same hook reports a large context. `agy` compacts by itself only near the limit of the model, and every turn sends the whole context again. When the last turn had 180,000 tokens or more, one system message asks the model to suggest `/compact` to you. Subagents and sessions with only one user message, such as `agy -p` runs, do not get it. The hook cannot start the compaction itself. It repeats the message only after the context was below 100,000 tokens again.

Each conversation keeps a small counter file in `~/.gemini/cache/agy-fast/routing`. Files older than 7 days are pruned opportunistically when a new conversation starts. Each message writes one telemetry event (`hook` / `routing_reminder` or `context_notice`). The hook fails open: bad input, a missing cache or a timeout prints `{}`. Turn both messages off with `agy-fast config --routing-reminders off` or `AGY_FAST_ROUTING_REMINDERS=off`.

## Telemetry

`agy-fast-mcp telemetry` and `agy-fast doctor` read the events of every Gemini home that they find: `~/.gemini`, `$GEMINI_HOME`, and the homes that T3 Code creates for its Antigravity providers. Each source is listed with its number of calls. In `doctor --json`, `mcpRarelyUsed` is `true` for a source with at least 10 session starts and 10 `--cli` calls, and at least 10 `--cli` calls per MCP call: the host may not offer the MCP tools to its sessions. Set `AGY_FAST_TELEMETRY_DIR` to read one directory only.

Antigravity can run shell commands in a sandbox that blocks writes below `~/.gemini`. A `--cli` call from an agent then leaves no telemetry event and no spill file. `benchmark analyze` counts these calls from the transcripts.

Use `telemetry errors --limit N` and `telemetry slow --limit N` for up to 500 samples. The summary keeps 25 recent errors and 20 slow calls.

**Check the exit status before using a count.** The five telemetry read commands exit 1 and warn on stderr when coverage is incomplete. The CLI excludes stores with a read failure. It keeps valid records from other stores. The JSON outputs of `tail` and `slow` remain arrays. The `export` command still emits NDJSON.

Check `summary.coverage` in the summary or `coverage` in the errors JSON. A `complete` read can have zero matches. The `partial` status means some data was lost or rejected. Coverage is `unavailable` when a read error or unsupported schema leaves no usable records. The dashboard and doctor show a warning. The advisor skips telemetry tuning while coverage is incomplete. Disabling recording keeps history readable and suppresses telemetry tuning.

- `unsupportedLines` counts well-formed objects with a different integer schema version. The reader accepts only version 3. It leaves old records intact.
- `corruptLines` counts malformed, oversized and misplaced records. Neither rejected count can be scoped safely to a date or tool.
- `readErrors` counts store access failures. `droppedEvents` reports known losses from MCP writers.

Compare the installed and reporting binaries before interpreting missing data. Keep the original store for analysis. To start a separate store, set `AGY_FAST_TELEMETRY_DIR` on both writers and readers.

The edit planner records the cause before the summary is shortened. A complete search with zero hits counts as an answer. A skipped or interrupted search with zero hits earns no savings.

A command that exits, receives a signal or times out counts as a check result. Commands that cannot start, are cancelled or never run save no round trips. A NUL byte in a command rejects the request before any check or edit starts.

Use `telemetry prune --days N` to remove rotated segments older than N days. `telemetry prune --legacy` compacts selected stores by removing only older schema records while keeping current, newer and malformed records. Upgrade agy-fast to read newer records. Stop or reload pre-upgrade MCP server processes before running `telemetry prune --legacy` so older writers do not append to replaced files. `telemetry prune --all` also removes active segments in every selected store. Never combine those options. Prune rejects filters before deletion. Check `readErrors` and `failedRemovals` if prune exits with status 1. Successful removals remain in effect.

The hook writes attribution to `hook-attributions.jsonl` separately from `events.jsonl`. Each stream rotates independently and retains up to five 2 MiB segments by default (10 MiB per stream).

`agy-fast config --telemetry off` also applies to MCP servers that are running. They store no further events, also none that still wait, and remove their connection marker within 30 seconds. A server that started with telemetry off begins to record after its next start. A server with `AGY_FAST_TELEMETRY_DIR` does not read the setting of `~/.gemini`: start it with `AGY_FAST_TELEMETRY=off` instead. `AGY_FAST_TELEMETRY` overrides the saved setting. A value that is not `on`, `off`, `true`, `false`, `yes`, `no`, `1` or `0` is ignored.

When a server cannot write an event, for example because another process holds the lock or the disk is full, it keeps up to 256 events in memory and tries again. The wait between two attempts grows from 250 ms to 30 seconds.

`droppedEvents` counts MCP calls that a server could not record: more than 256 were waiting, the queue of new events was full, or the server shut down before the directory was usable again. The server keeps the count and writes it with its next event (`dropped`). It also prints one warning on stderr for the first loss. If no event follows, it writes it into one `telemetry_gap` record when it shuts down. These records are not calls. A one-shot `--cli` or hook run that cannot write is not counted. A loss that only the shutdown record carries is also lost if that record cannot be written within about 200 ms, or if the process is killed first.

Loss records carry no reliable tool, workspace or time for the lost calls. The time window selects the carrier record. Tool, surface and workspace filters cannot hide a recorded loss in that window. One-shot write failures produce a fixed stderr warning. They leave the command response and exit status intact.

### Session coverage

`telemetry summary --json` and **Diagnostics → Session coverage** separate current connections from recorded activity. Each instrumented MCP server uses a random `instance_id` and a reply `sequence` starting at 1. A connection can serve multiple conversations. Older binaries do not advertise connections.

`connections` counts disjoint states at capture time, independent of the selected event window. Loaded servers await initialization. Ready servers have initialized without a tool reply. Used servers have replied within five minutes. Idle servers last replied earlier. A stale marker has missed two minutes of updates. The writer refreshes private markers every 30 seconds and removes its marker on normal exit. Writers reclaim abandoned markers after a day. A marker up to 30 seconds ahead counts as fresh. Larger clock differences count toward `readErrors` and do not establish a live connection. A scan checks up to 2,048 directory entries and 512 `.live` markers per store. Check `truncated` and `readErrors` before using totals.

`summary.attribution.sessionHealth` reports direct MCP and CLI calls separately from hooks. Session and root counts require explicit keys. A root start requires a successful `session_start` for that root in the same store by the window end. A missing record does not prove a startup failure. `failedChecks` counts failed checks separately from other tool errors.

A hook reports success, failure or an unknown outcome. A missing outcome stays unknown. `hookSessionCorrelatedCalls` excludes explicit failures. Failed observations use `failed_session_key` and `failed_model` on disk so older readers exclude them from attribution. Hook observations never add calls. Only a unique pair with the same store, hashed session and request, transport and tool can match. The host must supply a conversation ID and a shared request ID through `agy.request_id` and the corresponding tool call. Missing or conflicting evidence stays unmatched. The reader never joins by time or path.

Live routing and offline analysis use the same tool matcher. It checks the registered tool and an exact server name or plugin-qualified prefix. A name that merely contains `agy-fast` does not count.

For `call_mcp_tool`, encode the entire `edits` list as one JSON array string. Omit `verify` unless providing a command. Empty hunk lists without `create` and damaged nested entries stop the batch before writes, even with `bestEffort`. For `hunk_miss`, read the current text again. For `hunk_ambiguous`, include unique context or set line bounds. For `cwd_not_found`, check the absolute workspace directory. Reports use the recorded error code even when the summary is truncated.

Every `session-start` run writes one `session_start` event. A run that reads its input and finds the workspace has `ok: true`, also when it has nothing to inject (`emitted_bytes` is then absent). A run that skips has `ok: false` and one of these error codes: `no_payload` (the host sent no input), `stdin_timeout` (the input arrived after 1.5 s), `stdin_truncated` (the input exceeded the 4 MiB stdin cap), `invalid_json` (the input was not valid JSON), or `no_workspace` (no workspace path exists).

A cache hit is a search, outline or slice that reused an index or a parsed file after a check of the file metadata. `concurrency_saved_us` is the time that a batch saved because its queries ran at the same time.

## Live Local Dashboard

`agy-fast dashboard` embeds a zero-dependency, read-only observability dashboard directly into `agy-fast-mcp`. It binds strictly to loopback (`127.0.0.1:4878`, falling back to an ephemeral port), rejects non-loopback `Host`/`Origin` headers and cross-site fetches, enforces a strict Content Security Policy with zero external assets, and pushes live telemetry updates over SSE.

On wide screens, use the menu button beside the logo to collapse the sidebar to icons or expand it. On narrow screens (`920 px` or less), the menu starts closed; use the menu button to open or close the navigation, or select a section to close it.

In **Diagnostics → Errors**, **Clear old errors** hides errors through the newest listed timestamp across all filters. **Show all errors** restores them. The browser remembers the cutoff for the same address and port. Live tabs use `/api/snapshot` and `/api/events`. New errors, skipped files and read failures still light the Diagnostics dot (and the menu button while the narrow menu is closed). Counts, telemetry files and exports stay intact. In an offline report, clearing lasts until you reload the page.

Use the bug icon on any error row or **Report issue** in the **Errors** header to draft a GitHub bug report locally. The composer lets you review and edit the title, Markdown body, and optional context before anything leaves `127.0.0.1`, warns if the draft contains path-like, email-like, or credential-like text, links to similar GitHub issues, copies Markdown with offline fallback, and switches to a short prefill URL when a draft exceeds the GitHub URL budget. It stays open during live SSE refreshes and works identically in offline `--export` reports without mutating local telemetry.

Installed plugins also register the **`/token-dashboard`** slash command (`skills/token-dashboard/SKILL.md`) in Antigravity App, IDE, and `agy` CLI. Run `/token-dashboard` to reuse a default-window `agy-fast` server verified at `/api/health`, or pass flags such as `/token-dashboard --days 30` or `/token-dashboard --export report.html` to launch a local server with the requested flags.

```sh
agy-fast dashboard [--port <N>] [--days <N> | --since <TIME>] [--until <TIME>] [--no-open]
agy-fast dashboard --export report.html [--force] [--days 7]
agy-fast dashboard --json [--days 7]
```

`--export` does not replace an existing file: it exits with code 1 and leaves the file unchanged. Add `--force` to replace it.

Token savings are reported in two strictly separated channels and are never merged into one unlabeled total:
- **Measured direct savings**: byte compression for usable answers, including failing check results (`ceil(max(0, raw_bytes - emitted_bytes) / 4)`). Failed reads and rolled-back edits receive no credit. `spilled_bytes` includes diagnostics written to disk. Truncating out-of-bounds messages saves no tokens.
- **Modeled turn-elimination savings**: avoided LLM turns anchored to With-vs-Without `agy-fast` turns per 10 logical ops, reported as an uncached-input floor to total-context ceiling. Both selected groups need turns and logical operations. Missing evidence produces an unavailable estimate. A nonpositive improvement produces zero avoided turns. Batched operations measure tool round trips separately.

## Environment Variables

| Variable | Effect |
| :--- | :--- |
| `GEMINI_HOME` | Override the default `~/.gemini` configuration/cache directory |
| `PLUGIN_ROOT` / `AGY_PLUGIN_ROOT` | Plugin directory hint for source discovery and `session-start` hook |
| `AGY_FAST_CACHE_DIR` | Override private cache and spill directory (`~/.gemini/cache/agy-fast`) |
| `AGY_FAST_INDEX_DISK_CACHE` | Set to `1` on Unix to persist search and CSR call-graph data (`index-cache/`, `graphs/`) across processes. Off by default. Requires an existing private cache directory outside the search root. |
| `AGY_FAST_STABLE_PREFIX_ONLY` | Set to `1` to omit Git from `session-start`. Subagents skip Git automatically. |
| `AGY_FAST_SPILL` | Set to `0` / `off` to disable spill files for truncated outputs |
| `AGY_FAST_SWARM_RULES` | Set to `on` / `off` to control the CLI commands in the assignments of Swarm workers (default: `on`) |
| `AGY_FAST_ROUTING_REMINDERS` | Set to `on` / `off` to control reminders to batch shell searches in long sessions (default `on`) |
| `AGY_FAST_AUTO_UPDATE` | Control update checks (`auto`, `notify`, `off`; default `auto`) |
| `AGY_FAST_TELEMETRY`, `AGY_FAST_TOOL_LOADING`, `AGY_FAST_PROFILE`, `AGY_FAST_RULES_PROFILE`, `AGY_FAST_EDITS_FORMAT`, `AGY_FAST_UPDATE_CHANNEL`, `AGY_FAST_UPDATE_INTERVAL_HOURS`, `AGY_FAST_REPO` | Override the saved setting of `config --telemetry`, `--tool-loading`, `--profile`, `--rules-profile`, `--edits-format`, `--channel`, `--interval` and `--repo` |
| `AGY_FAST_TELEMETRY_DIR` | Read and write telemetry events in one directory |
| `AGY_FAST_SPILL_DIR` | Override the directory of the spill files |
| `AGY_FAST_HOST` | Override detected Antigravity host surface/version (e.g., `desktop@2.36.0`) |
| `AGY_FAST_SCHEMA_COMPAT` | Override schema compatibility mode (`standard` or `minimal`) |
| `AGY_FAST_TOOLS` | Comma-separated subset of MCP tools to expose |
| `AGY_FAST_ALLOW_OUTSIDE_CWD` | Set to `1` to opt out of `apply_edits` workspace-boundary enforcement |
| `AGY_FAST_RG_PATH` | Explicit path to `rg` executable (optional; built-in pure-Rust multi-core search engine is active by default) |
| `AGY_FAST_PLUGIN_SOURCE` | Set to `embedded` to force installing from the binary's compile-time embedded bundle |
| `AGY_FAST_INVOKED_AS` | Internal shim hint (`agy-fast`) used by Windows `.cmd` shims |

The optional `index-cache/` stores relative paths, file metadata and searchable byte triplets. Treat this data as sensitive. Four slots hold up to 8 MiB each. A failed SHA-256 checksum or workspace mismatch causes a cache miss. Disabling the option stops reads and writes; existing cache files remain.

## Stress Benchmark & Tuning Advisor

Run the offline 7-scenario pure-Rust stress & concurrency torture suite:

```sh
agy-fast-mcp benchmark stress --scale=standard
agy-fast-mcp benchmark stress --scale=quick --json
```

Compare sessions with and without agy-fast from your own transcripts:

```sh
agy-fast-mcp benchmark analyze --local --days 7 --split-usage
```

The two groups hold different numbers of turns, so prompt-cache misses are shown per 100 turns. A switch of the model or of Plan Mode drops the cached prompt in any session. The table shows the rate without those switches on its own row.

Generate local, evidence-backed configuration recommendations from Antigravity transcripts or `doctor`:

```sh
agy-fast-mcp benchmark suggest --local --days 7
agy-fast doctor --tune
```

`benchmark suggest --json` reports `telemetryCoverage.status` as `analyzed`, `partial`, `unavailable`, `noCalls`, `disabled` or `readError`. Analyzed and partial results include the number of matching calls. The offline advisor suggests targeted slices after two turns that each read at least three distinct paths with `read_file`. It adds no live read hook.

## MCP Protocol Capabilities

- **Tool annotations (`tools/list`):** Advertises `readOnlyHint`, `destructiveHint`, `idempotentHint`, and `openWorldHint` on all 5 tools (`batch_search`, `read_slices`, and `quick_outline` are marked read-only and idempotent).
- **Progress notifications:** When a client supplies `params._meta.progressToken` on `tools/call`, the server emits `notifications/progress` start and completion frames using the active framing mode (`NDJSON` or `Content-Length`).
- **Workspace roots:** Supports lazy `roots/list` workspace discovery.

## Plugin Manifest Contracts

### `plugin.json`

Follows the official Antigravity v1 schema (`https://antigravity.google/schemas/v1/plugin.json`). Only valid schema fields are included (`$schema`, `name`, `displayName`, `version`, `description`, `logo`, `author`, `homepage`, `repository`, `license`, `keywords`, `suggestedPrompts`).

The Antigravity app puts the chip of a plugin's only skill in front of every suggested prompt. Each `suggestedPrompts` entry is therefore a request for the `token-dashboard` skill, and it does not repeat `/token-dashboard`. No entry starts an export, because the user chooses where a report goes.

### `mcp_config.json`

Antigravity does **not** expand `${PLUGIN_ROOT}` or `${PLUGIN_DATA}` inside `"command"` (only inside `"args"`, `"env"`, and `"cwd"`).

- **Source repository (`mcp_config.json`)**: uses `"command": "agy-fast-mcp"` so direct `agy plugin install` works when on `PATH` and `agy plugin validate` emits zero MCP warnings.
- **Installed plugin (`~/.gemini/config/plugins/agy-fast/mcp_config.json`)**: `agy-fast-mcp install` writes the concrete absolute path `<plugin_dir>/bin/agy-fast-mcp` (`.exe` on Windows) so macOS GUI `launchd` launches work regardless of shell `PATH` and `agy plugin validate --strict` passes with 0 findings.

### `hooks.json`

Antigravity executes command hooks via `sh` on macOS/Linux and `cmd.exe` on Windows, with working directory set to `<plugin_dir>`. `agy-fast-mcp install` generates an OS-native `SessionStart` command with fail-open `{}` fallback.

### Validating with `agy plugin validate`

Installed plugins must pass strict validation with zero findings:

```sh
agy plugin validate --strict ~/.gemini/config/plugins/agy-fast
```

When you validate a source checkout that has a local root `AGENTS.md` (rules for coding agents, gitignored), Antigravity emits one expected multi-tool warning on it. Filter only that known file:

```sh
agy plugin validate --json . | jq -e '
  [.findings[] | select(
    .severity == "error" or (
      .severity == "warning" and (
        .file != "AGENTS.md" or
        .message != "never loaded: plugins load rules only from rules/. Move it to rules/AGENTS.md"
      )
    )
  )] | length == 0
'
```

## Release Workflow

Releases are configured with `release-please` (draft releases with tag creation) and `cargo-dist` (`dist-workspace.toml`, `create-release = false`, `github-attestations = true`). Edit `dist-workspace.toml` and regenerate `.github/workflows/release.yml` using:

```sh
dist generate
dist plan
```

Do not hand-edit `.github/workflows/release.yml`.
