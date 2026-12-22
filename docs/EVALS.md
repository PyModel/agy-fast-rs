# Evaluations & Benchmarks

English | [简体中文](zh-CN/EVALS.md)

`agy-fast-rs` uses a **4-pillar evaluation suite** designed around modern MCP server and coding-agent evaluation practices (grounded in Anthropic's *"Writing effective tools for agents"* and *"Demystifying evals for AI agents"*, plus MCP transport and schema-footprint benchmarking methodology).

## Design Principles

1. **Separate deterministic regression evals from stochastic model evals.**
   - **Pillars 1–3** are 100% deterministic, offline, fast, and CI-gated (`cargo test --test eval_suite --locked` on Linux, macOS, and Windows). They must maintain a **100% pass rate**.
   - **Pillar 4** runs real `agy -p --output-format json` sessions against a live authenticated model and scores repeated trials with both **`pass@k`** (peak capability: at least 1 of `k` trials succeeds) and **`pass^k`** (consistency: all `k` trials succeed).
2. **Separate cold startup from warmed steady-state latency.**
   - Process spawn + MCP `initialize` + `tools/list` is measured independently from warmed per-call `p50`/`p95` dispatch latency.
3. **Measure tool-definition and rule token overhead directly.**
   - Every eager MCP schema and always-on rule file (`rules/AGENTS.md`) adds per-turn prefill cost, and Antigravity enforces a 24,000-byte truncation cap on rule files. Pillar 3 asserts exact byte and token budgets on every run.
4. **Keep datasets declarative and auditable.**
   - Tool scenarios (`evals/datasets/tool_scenarios.json`) and live routing tasks (`evals/datasets/agent_routing_tasks.json`) live as plain JSON datasets separated from runner code.

## The Four Eval Pillars

| Pillar | Runner | Mode | What It Proves |
| :--- | :--- | :--- | :--- |
| **1. Integration & Protocol Conformance** | `tests/eval_suite.rs` (`eval_pillar1_*`) | Offline, CI-gated | Antigravity v1 `plugin.json` schema, embedded standalone auto-install, concrete `mcp_config.json` command (no `${PLUGIN_ROOT}`), live OS-native `hooks.json` execution (`sh` / `cmd.exe`), `AGENTS.local.md` preservation, bin-shim lifecycle, mocked `agy` CLI (`enable`/`disable`/`list --json`/`validate --strict`), `scripts/install.sh` SHA-256 verification (positive + tampered fail-closed), NDJSON & `Content-Length` MCP framing |
| **2. Declarative Tool Correctness & Safety** | `tests/eval_suite.rs` (`eval_pillar2_*`) + `evals/datasets/tool_scenarios.json` | Offline, CI-gated | Positive and negative scenarios across all 5 MCP tools (`batch_search`, `quick_outline`, `read_slices`, `apply_edits`, `run_checks`) over TS/Go/Python/Rust/YAML fixtures, workspace containment, atomic rollback on ambiguous hunk, read-only `git` enforcement, 9.6 KB spill truncation, malformed input resilience |
| **3. Performance, Token Budgets & Compression** | `tests/eval_suite.rs` (`eval_pillar3_*`) | Offline, CI-gated | Cold-start latency, warmed steady-state `p50`/`p95` latency, `SessionStart` latency & bytes, `tools/list` schema token footprint (`full`/`readonly`/`minimal` × `standard`/`minimal`), `rules/AGENTS.md` `< 24,000 B` cap (`default` and `compact`), and batch call-compression ratio (`>= 3x`) |
| **4. Live `agy` CLI Routing & Transcript Eval** | `evals/run_live_agy_eval.sh` + `evals/datasets/agent_routing_tasks.json` | Opt-in, requires authenticated `agy` | End-to-end tool selection precision/recall, negative routing discipline (single `read_file`, Plan Mode safety), `pass@1`, `pass@k`, `pass^k`, and transcript efficiency via `agy-fast-mcp benchmark` |

## Running the Offline Deterministic Suite (Local & CI)

### Full Scorecard + Live `agy plugin validate`

```sh
./evals/run_evals.sh
```

This script:
1. Runs `tests/eval_suite.rs` with `AGY_FAST_EVAL_REPORT` enabled to generate JSON and Markdown scorecards under `evals/reports/` (gitignored). It only scores Pillars 1–2 as `PASS` after the whole suite exits 0 and all three pillar tests appear in the captured log.
2. If `agy` CLI is installed, runs:
   - `agy plugin validate --json .` (filtering only the documented multi-tool root `AGENTS.md` warning).
   - A fresh embedded auto-install into a temporary `HOME` followed by `agy plugin validate --strict <temp_plugin_dir>` (asserting **0 errors and 0 warnings**).

### Direct Cargo Execution

```sh
cargo test --test eval_suite --locked -- --nocapture
```

## Compare the Rust server with INK-Q/agy-fast

Use a trusted checkout of [INK-Q/agy-fast](https://github.com/INK-Q/agy-fast) and its bundled `dist/mcp-server.mjs`.
Record the commit of each checkout and the Node version. Build both Rust binaries with the same release profile.

```sh
cargo build --locked --release --bin agy-fast-mcp
python3 scripts/bench_mcp.py --ink ../agy-fast \
  --baseline ../baseline/target/release/agy-fast-mcp \
  --candidate target/release/agy-fast-mcp --samples 60
```

Omit `--baseline` for a two-way comparison. Node runs only for the reference server.
The script rotates server order on each round. It measures process startup through `initialize`,
then the first search in each fresh process. The OS file cache stays warm.
Separate long-lived processes run one untimed round, then changing one- and four-query
searches, a slice, five Python outlines, an edit preview and two `echo` checks per round.
Cache expiry and refresh costs remain in the samples.

Each server uses a separate temporary home and the same generated workspace with 2,000 source
files plus project fixtures and ignored noise. The comparison rejects missing expected results,
different result text or a file written by the preview. It ignores slice revision tags and
check durations. JSON includes median and nearest-rank p95 in milliseconds. A `p50Speedup`
above 1 means the candidate was faster. These measurements cover MCP latency only.

## Running the Opt-In Live `agy` CLI Eval (Pillar 4)

Requires an authenticated `agy` CLI session on `PATH`:

```sh
# Run 3 trials per task in an isolated temporary workspace
./evals/run_live_agy_eval.sh --trials 3

# Filter to a single task ID
./evals/run_live_agy_eval.sh --trials 1 --filter batch-search
```

## Target Thresholds & Budgets

| Metric | Target / Gate |
| :--- | :--- |
| Deterministic Pillars 1–2 pass rate | `100%` (CI-blocking) |
| Installed `agy plugin validate --strict` findings | `0` errors, `0` warnings |
| `rules/AGENTS.md` byte size (`default` & `compact`) | `< 24,000 B` (strictly below Antigravity truncation cap) |
| Single MCP tool response inline size | `<= 9,600 B` UTF-8 (oversized outputs spill to disk) |
| Cold-start `initialize` + `tools/list` (CI ceiling) | `< 5,000 ms` (typical local macOS/Linux: `< 100 ms`) |
| Batch call-compression ratio (`batch_search`, `apply_edits`, `run_checks`) | `>= 3.0x` fewer round-trips |
| Live Pillar 4 tool selection precision / recall (recommended) | `>= 85%` precision, `>= 90%` recall |
| Live Pillar 4 consistency (`pass^3` on core routing tasks) | `>= 80%` |

## Offline Transcript Benchmarking

To measure real session impact from historical Antigravity Desktop and `agy` CLI transcripts:

```sh
agy-fast-mcp benchmark analyze --recent 20
agy-fast-mcp benchmark surfaces --since 14d
```

## GitHub Pages Docs & Reproducible Benchmarks

The interactive documentation and benchmark portal deploys automatically to GitHub Pages at `https://pymodel.github.io/agy-fast-rs/` via `.github/workflows/docs.yml`, and the README displays dark/light SVG charts generated directly from `site/data/benchmarks.json`:

- `assets/bench-speed-vs-ts-{dark,light}.svg` — Rust vs TypeScript (`INK-Q/agy-fast`) latency & peak RSS comparison
- `assets/bench-tokens-vs-ts-{dark,light}.svg` — Per-turn prompt token overhead vs TypeScript & real-repo context compression

Regenerate `site/data/benchmarks.json` (including head-to-head TypeScript comparison data) and all README SVG charts against a fresh local release build:

```sh
./evals/measure_docs_benchmarks.sh --ink /path/to/INK-Q/agy-fast --samples 41
python3 scripts/generate_benchmark_charts.py
```

Omit `--ink` to regenerate only the standalone `agy-fast-rs` release benchmarks. After a change of `rules/AGENTS.md`, run `./evals/measure_docs_benchmarks.sh --budgets-only`: it refreshes the sizes and token budgets, which do not depend on the load of the machine.

release-please writes the version into `site/index.html`, so each release also deploys the page. The page renders `CHANGELOG.md`, which `docs.yml` copies next to it. For a local preview: `cp CHANGELOG.md site/ && python3 -m http.server --directory site`.

### Chinese translation

The language button on the page switches between English and Simplified Chinese, and `?lang=zh-CN` opens the Chinese page directly. The Chinese text is in `site/i18n/zh-CN.json`, with the English text as the key. The Chinese documents are `README.zh-CN.md` and `docs/zh-CN/`. When you change English text on the page, or a heading, table or command in a document, change the Chinese version too: `python3 -m unittest discover -s scripts -p 'test_docs_translation.py'` names what is missing, and `./scripts/check.sh` runs it. The test compares the structure of the documents, not their meaning. It cannot find changed wording in a paragraph, heading or table cell, so compare those yourself.
