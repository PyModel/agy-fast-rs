# Live Session Monitoring & 0.9.0 Robustness / Performance Fixes

Branch: `fix/session-perf-and-robustness` (from `main` `95634c1`).

## Acceptance Criteria

- [x] `F1` Dashboard browser launch (`try_open_browser`) reaps its spawned child process without blocking server startup so no `<defunct>` zombie persists.
- [x] `F2` Dashboard live watcher shares one file discovery pass per tick across all cached windows, uses a `brain/` directory-mtime fast path with pending-session tracking and periodic resync, skips session cloning when unchanged, bounds cold-scan parse worker concurrency (`<= 6`), and uses calm default polling (`250ms` telemetry / `3s` transcript / `10s` source rediscovery).
- [x] `F3` `cli_skills` / `routing-hook` / `doctor` recognize `agy >= 1.6.2` (where CLI clips excess skills under context budget and keeps `call_mcp_tool`) via a binary-metadata-keyed version cache, and `routing-hook` records MCP calls (`m`) separately from `--cli` (`a`) so MCP-capable sessions skip the 619-file skill scan and receive MCP `batch_search` reminders instead of `--cli`-only reminders. `agy <= 1.6.1` and unversioned hosts keep conservative fallback.
- [x] `F4` Workspace snapshot test-runner detection recognizes `bun` (`bun` command in `scripts.test` and `bunfig.toml`) before falling back to `node:test`, so a `bun <dir>/scripts/test-suite.mjs` script is reported as `bun` instead of `node:test`.
- [x] `V1` Full `./scripts/check.sh` passes (fmt, clippy, Windows portability & cross-target clippy, deny, doc, nextest + doctests, MSRV 1.88.0, release build) plus live before/after benchmarks.

## Live Evidence (2026-12-22, agy 1.6.2 + agy-fast-mcp 0.9.0)

- Active monorepo session (+ 7 subagents, `agy-fast-mcp`): 89 events since 0.9.0 install, 0 errors, `1.16s` CPU in `20m48s`, `63 MB` RSS; `batch_search` warm `3–36 ms`, `quick_outline` `3.6 ms` (35 KB -> 7.8 KB).
- Live `agy-fast dashboard`: burned `7m44s` CPU in `14m54s` wall (~52% CPU continuously), `314–390 MB` RSS (`332 MB Malloc Small`), leaked a `<defunct>` browser launcher child.
- Live `routing-hook` on `agy 1.6.2` with 619 skills (221 KB) in `<gemini>/antigravity-cli/skills`: took `20–62 ms` (up to `331 ms`) per reminder and injected `--cli`-only hints, steering subagents onto cold `--cli` searches instead of warm MCP `batch_search`.
- Live `session-start` on a Bun + pnpm monorepo: reported `Env: pnpm | test: node:test` despite `"test": "bun tooling/scripts/test-suite.mjs"` and `bunfig.toml`.

## Verified Before/After Results

- `./scripts/check.sh`: PASS (123s; fmt, clippy, Windows portability & cross-target clippy, deny, rustdoc, full nextest suite, doctests, MSRV 1.88.0, cargo-dist sync).
- `cargo build --release --locked --bin agy-fast-mcp`: PASS.
- `dashboard` on real 3,184-file corpus: `walkMs` `125.1 ms -> 0.2 ms` (625x faster), 12s steady CPU `3.06 s (25.5% core) -> 0.63 s (5.2% core)` (4.9x less CPU; live multi-window 0.9.0 burned `7m44s` CPU in `14m54s` = 52% core), RSS `115.1 MB -> 101.5 MB` (live 0.9.0 held `314–390 MB`), zombie browser child reaped.
- `routing-hook` on `agy 1.6.2` (619 CLI skills / 221 KB): warm `11.2 ms -> 5.2 ms` (live 0.9.0 `20–62 ms`), switched from `--cli`-only to MCP `batch_search` + CLI fallback.
- `doctor` on `agy 1.6.2`: `cliSkills.mayHideMcpTools` `true -> false`.
- `session-start` on a Bun + pnpm monorepo: `Env: pnpm | test: node:test` -> `Env: pnpm | test: bun`.
