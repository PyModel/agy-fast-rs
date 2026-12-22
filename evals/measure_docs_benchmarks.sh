#!/usr/bin/env bash
set -euo pipefail

# Reproducible release-binary benchmark generator for the agy-fast-rs GitHub Pages docs site.
# Builds target/release/agy-fast-mcp, measures real cold-start, warmed MCP tool latencies,
# real context/token compression on this repository, schema/rules budgets, and concurrent
# run_checks speedup, then writes site/data/benchmarks.json.
#
# Usage:
#   ./evals/measure_docs_benchmarks.sh [--out site/data/benchmarks.json] [--samples 25] [--ink /path/to/INK-Q/agy-fast]
#   ./evals/measure_docs_benchmarks.sh --budgets-only [--bin /path/to/published/agy-fast-mcp]
#     Refreshes only the sizes and token budgets, also on a busy machine. Run it after a change of rules/AGENTS.md.
#     --bin measures that binary and builds none.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
OUT_PATH="$REPO_ROOT/site/data/benchmarks.json"
SAMPLES=25
INK_PATH=""
BUDGETS_ONLY=0
BIN_PATH=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --out)
      [[ $# -ge 2 ]] || { echo "ERROR: Missing path after --out" >&2; exit 2; }
      OUT_PATH="$2"
      shift 2
      ;;
    --samples)
      [[ $# -ge 2 ]] || { echo "ERROR: Missing value after --samples" >&2; exit 2; }
      SAMPLES="$2"
      shift 2
      ;;
    --ink)
      [[ $# -ge 2 ]] || { echo "ERROR: Missing path after --ink" >&2; exit 2; }
      INK_PATH="$2"
      shift 2
      ;;
    --bin)
      [[ $# -ge 2 ]] || { echo "ERROR: Missing path after --bin" >&2; exit 2; }
      BIN_PATH="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"
      shift 2
      ;;
    --budgets-only)
      BUDGETS_ONLY=1
      shift
      ;;
    -h|--help)
      sed -n '4,13p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "ERROR: Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

command -v cargo >/dev/null 2>&1 || { echo "ERROR: cargo not found on PATH" >&2; exit 1; }
command -v python3 >/dev/null 2>&1 || { echo "ERROR: python3 not found on PATH" >&2; exit 1; }

cd "$REPO_ROOT"
PUBLISHED_BIN=1
if [[ -z "$BIN_PATH" ]]; then
  PUBLISHED_BIN=0
  echo "==> Building release binary (cargo build --release --locked --bin agy-fast-mcp)..."
  cargo build --release --locked --bin agy-fast-mcp
  BIN_PATH="$REPO_ROOT/target/release/agy-fast-mcp"
fi
[[ -x "$BIN_PATH" ]] || { echo "ERROR: Release binary not found at $BIN_PATH" >&2; exit 1; }

mkdir -p "$(dirname "$OUT_PATH")"

echo "==> Running release benchmarks ($SAMPLES samples per metric)..."
python3 - "$REPO_ROOT" "$BIN_PATH" "$OUT_PATH" "$SAMPLES" "$INK_PATH" "$BUDGETS_ONLY" "$PUBLISHED_BIN" <<'PY'
import datetime
import json
import math
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

repo_root = Path(sys.argv[1])
bin_path = Path(sys.argv[2])
out_path = Path(sys.argv[3])
samples = max(5, int(sys.argv[4]))
ink_path_raw = sys.argv[5].strip() if len(sys.argv) > 5 else ""
budgets_only = len(sys.argv) > 6 and sys.argv[6] == "1"
published_bin = len(sys.argv) > 7 and sys.argv[7] == "1"

sys.path.insert(0, str(repo_root / "scripts"))
from bench_mcp import compare as compare_mcp_vs_ink
from bench_polyglot import WarmMcpSession

ISOLATED_DROP_VARS = [
    "PLUGIN_ROOT",
    "AGY_PLUGIN_ROOT",
    "GEMINI_HOME",
    "AGY_FAST_CACHE_DIR",
    "AGY_FAST_STABLE_PREFIX_ONLY",
    "AGY_FAST_INDEX_DISK_CACHE",
    "AGY_FAST_INVOKED_AS",
    "AGY_FAST_TOOLS",
    "AGY_FAST_SCHEMA_COMPAT",
    "AGY_FAST_EDITS_FORMAT",
    "AGY_FAST_SPILL",
    "AGY_FAST_SWARM_RULES",
    "AGY_FAST_HOST",
]


def clean_env(home_dir: Path) -> dict[str, str]:
    env = dict(os.environ)
    for key in ISOLATED_DROP_VARS:
        env.pop(key, None)
    env["HOME"] = str(home_dir)
    env["USERPROFILE"] = str(home_dir)
    env["AGY_FAST_AUTO_UPDATE"] = "off"
    return env


def summarize_ms(values_ms: list[float]) -> dict[str, float]:
    ordered = sorted(values_ms)
    n = len(ordered)
    p50 = ordered[n // 2]
    p95 = ordered[min(n - 1, int(math.ceil(n * 0.95)) - 1)]
    return {
        "minMs": round(ordered[0], 2),
        "p50Ms": round(p50, 2),
        "p95Ms": round(p95, 2),
        "meanMs": round(statistics.mean(ordered), 2),
    }


def est_tokens(byte_count: int) -> int:
    return (byte_count + 3) // 4


def get_cpu_model() -> str:
    if platform.system() == "Darwin":
        res = subprocess.run(
            ["sysctl", "-n", "machdep.cpu.brand_string"],
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode == 0 and res.stdout.strip():
            return res.stdout.strip()
    return platform.processor() or platform.machine()


def mcp_cold_roundtrip(env: dict[str, str], extra_args: list[str] | None = None) -> tuple[float, list[dict]]:
    args = [str(bin_path)] + (extra_args or [])
    payload = (
        json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "docs-bench", "version": "1.0"},
                },
            }
        )
        + "\n"
        + json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
        + "\n"
    )
    t0 = time.perf_counter()
    proc = subprocess.run(
        args,
        input=payload,
        cwd=repo_root,
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    lines = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
    return elapsed_ms, lines


with tempfile.TemporaryDirectory(prefix="agy-fast-docs-bench-") as tmp_raw:
    tmp = Path(tmp_raw)
    home = tmp / "home"
    home.mkdir()
    env = clean_env(home)

    # 1. Exact sizes and token counts. They do not depend on the load of the machine.
    outline_targets = [
        "src/phase2/installer/bundle.rs",
        "src/phase2/installer/shims.rs",
        "src/phase2/installer/agy_cli.rs",
        "src/phase2/installer/doctor/mod.rs",
        "src/phase2/installer/install.rs",
        "src/phase2/installer/mcp_config.rs",
    ]
    outline_raw_bytes = sum((repo_root / p).stat().st_size for p in outline_targets)
    slice_files = [
        "src/phase2/installer/bundle.rs",
        "src/phase2/installer/shims.rs",
    ]
    slice_raw_bytes = sum((repo_root / p).stat().st_size for p in slice_files)

    outline_args = {"cwd": str(repo_root), "paths": outline_targets, "mode": "skeleton"}
    slice_args = {
        "cwd": str(repo_root),
        "symbols": [
            "src/phase2/installer/bundle.rs::apply_native_install_paths",
            "src/phase2/installer/shims.rs::sync_bin_shims",
        ],
    }
    sizes_session = WarmMcpSession(bin_path, repo_root, env)
    try:
        outline_out_bytes = len(sizes_session.call_tool("quick_outline", outline_args)[1].encode("utf-8"))
        slice_out_bytes = len(sizes_session.call_tool("read_slices", slice_args)[1].encode("utf-8"))
    finally:
        sizes_session.close()
    outline_ratio = round(outline_raw_bytes / max(1, outline_out_bytes), 2)
    slice_ratio = round(slice_raw_bytes / max(1, slice_out_bytes), 2)
    compression = {
        "quickOutline6RustFiles": {
            "fileCount": len(outline_targets),
            "rawBytes": outline_raw_bytes,
            "rawEstTokens": est_tokens(outline_raw_bytes),
            "batchedBytes": outline_out_bytes,
            "batchedEstTokens": est_tokens(outline_out_bytes),
            "reductionRatio": outline_ratio,
            "tokensSavedPct": round((1.0 - (outline_out_bytes / outline_raw_bytes)) * 100.0, 1),
        },
        "readSlices2Symbols": {
            "fileCount": len(slice_files),
            "rawBytes": slice_raw_bytes,
            "rawEstTokens": est_tokens(slice_raw_bytes),
            "batchedBytes": slice_out_bytes,
            "batchedEstTokens": est_tokens(slice_out_bytes),
            "reductionRatio": slice_ratio,
            "tokensSavedPct": round((1.0 - (slice_out_bytes / slice_raw_bytes)) * 100.0, 1),
        },
        "batchSearchRoundTrips": {
            "queriesInOneCall": 5,
            "roundTripCompressionRatio": 5.0,
        },
    }

    def measure_schema(extra_args: list[str]) -> dict[str, int]:
        _, resps = mcp_cold_roundtrip(env, extra_args)
        tools_json = json.dumps(resps[1]["result"]["tools"], separators=(",", ":"))
        b = len(tools_json.encode("utf-8"))
        return {"bytes": b, "estTokens": est_tokens(b), "toolCount": len(resps[1]["result"]["tools"])}

    schema_full = measure_schema([])
    schema_full_minimal_compat = measure_schema(["--schema-compat=minimal"])
    schema_minimal_profile = measure_schema(["--tools=batch_search,apply_edits,run_checks"])
    schema_readonly_profile = measure_schema(["--tools=batch_search,quick_outline,read_slices"])

    def measure_rules(profile: str) -> int:
        target = tmp / f"{profile}-install"
        subprocess.run(
            [str(bin_path), "install", "--target", str(target), "--rules-profile", profile,
             "--no-enable", "--no-acp", "--quiet"],
            cwd=repo_root,
            # A published binary has its own rules. In a checkout, install would take the ones from there.
            env={**env, "AGY_FAST_PLUGIN_SOURCE": "embedded"} if published_bin else env,
            check=True,
        )
        return (target / "rules" / "AGENTS.md").stat().st_size

    default_rules_bytes = measure_rules("default")
    compact_rules_bytes = measure_rules("compact")

    git_sha = subprocess.run(
        ["git", "rev-parse", "--short=12", "HEAD"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    plugin_ver = json.loads((repo_root / "plugin.json").read_text(encoding="utf-8"))["version"]
    bin_bytes = bin_path.stat().st_size
    if published_bin:
        version_line = subprocess.run([str(bin_path), "--version"], env=env, capture_output=True, text=True, check=True)
        sizes_ver = version_line.stdout.split()[-1]
    else:
        # A checkout after a release has the version of that release, but not its files.
        described = subprocess.run(
            ["git", "describe", "--tags", "--match", "v*", "--dirty"], cwd=repo_root, capture_output=True, text=True, check=False
        )
        sizes_ver = described.stdout.strip().removeprefix("v") or plugin_ver
    budgets = {
        "measuredOn": {"version": sizes_ver},
        "binaryBytes": bin_bytes,
        "binaryMb": round(bin_bytes / (1024 * 1024), 2),
        "contextCompression": compression,
        "antigravityRuleCapBytes": 24000,
        "inlineResponseCapBytes": 9600,
        "schemas": {
            "fullStandard": schema_full,
            "fullMinimalCompat": schema_full_minimal_compat,
            "minimalProfile": schema_minimal_profile,
            "readonlyProfile": schema_readonly_profile,
        },
        "rules": {
            "default": {"bytes": default_rules_bytes, "estTokens": est_tokens(default_rules_bytes)},
            "compact": {"bytes": compact_rules_bytes, "estTokens": est_tokens(compact_rules_bytes)},
        },
    }
    if budgets_only:
        data = json.loads(out_path.read_text(encoding="utf-8"))
        data["budgets"] = budgets
        out_path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
        print(f"Wrote the sizes and token budgets of v{plugin_ver} to {out_path}")
        sys.exit(0)

    # 1b. Cold start (spawn -> initialize + tools/list -> exit)
    cold_samples: list[float] = []
    for _ in range(samples):
        ms, _ = mcp_cold_roundtrip(env)
        cold_samples.append(ms)

    # 2. SessionStart hook latency & payload bytes
    hook_samples: list[float] = []
    hook_bytes = 0
    hook_payload = json.dumps({"cwd": str(repo_root)})
    for _ in range(samples):
        t0 = time.perf_counter()
        proc = subprocess.run(
            [str(bin_path), "session-start"],
            input=hook_payload,
            cwd=repo_root,
            env=env,
            capture_output=True,
            text=True,
            check=True,
        )
        hook_samples.append((time.perf_counter() - t0) * 1000.0)
        hook_bytes = len(proc.stdout.encode("utf-8"))

    # 3. Warmed MCP read/search/outline/slice benchmarks against this real repository
    warm = WarmMcpSession(bin_path, repo_root, env)
    try:
        # Warm-up 2 calls (excluded from stats)
        for _ in range(2):
            warm.call_tool(
                "batch_search",
                {
                    "cwd": str(repo_root),
                    "queries": [{"type": "glob", "pattern": "*.rs", "path": "src/phase2/installer"}],
                },
            )

        batch_search_samples: list[float] = []
        for _ in range(samples):
            ms, _ = warm.call_tool(
                "batch_search",
                {
                    "cwd": str(repo_root),
                    "queries": [
                        {"type": "text", "pattern": "apply_native_install_paths", "path": "src"},
                        {"type": "regex", "pattern": "pub fn sync_bin_shims", "path": "src"},
                        {"type": "symbol", "pattern": "PluginSource", "path": "src"},
                        {"type": "glob", "pattern": "*.rs", "path": "src/phase2/installer"},
                        {"type": "git", "pattern": "status --short"},
                    ],
                },
            )
            batch_search_samples.append(ms)

        outline_samples: list[float] = []
        for _ in range(samples):
            ms, _ = warm.call_tool("quick_outline", outline_args)
            outline_samples.append(ms)

        slice_samples: list[float] = []
        for _ in range(samples):
            ms, _ = warm.call_tool("read_slices", slice_args)
            slice_samples.append(ms)
    finally:
        warm.close()

    # 4. Warmed apply_edits (3-file atomic edit) in an isolated temp workspace
    edit_ws = tmp / "edit-ws"
    (edit_ws / "src").mkdir(parents=True)
    for idx in range(1, 4):
        (edit_ws / "src" / f"mod{idx}.rs").write_text(
            f"pub const VERSION_{idx}: u32 = 1;\npub fn value_{idx}() -> u32 {{ VERSION_{idx} }}\n",
            encoding="utf-8",
        )
    warm_edit = WarmMcpSession(bin_path, edit_ws, env)
    try:
        apply_edit_samples: list[float] = []
        for step in range(samples):
            cur = step + 1
            nxt = step + 2
            ms, _ = warm_edit.call_tool(
                "apply_edits",
                {
                    "cwd": str(edit_ws),
                    "edits": [
                        {
                            "path": f"src/mod{idx}.rs",
                            "hunks": [
                                {
                                    "target": f"pub const VERSION_{idx}: u32 = {cur};",
                                    "replacement": f"pub const VERSION_{idx}: u32 = {nxt};",
                                }
                            ],
                        }
                        for idx in range(1, 4)
                    ],
                },
            )
            apply_edit_samples.append(ms)

        # 5. Concurrent vs sequential run_checks (3 x 120ms real python3 subprocesses)
        py_cmd = f"{sys.executable} -c \"import time; time.sleep(0.12); print('ok')\""
        conc_samples: list[float] = []
        seq_samples: list[float] = []
        for _ in range(samples):
            ms_c, _ = warm_edit.call_tool(
                "run_checks",
                {
                    "cwd": str(edit_ws),
                    "concurrency": 3,
                    "outputMode": "compact",
                    "commands": [
                        {"name": "fmt", "command": py_cmd},
                        {"name": "lint", "command": py_cmd},
                        {"name": "test", "command": py_cmd},
                    ],
                },
            )
            conc_samples.append(ms_c)
            ms_s, _ = warm_edit.call_tool(
                "run_checks",
                {
                    "cwd": str(edit_ws),
                    "concurrency": 1,
                    "outputMode": "compact",
                    "commands": [
                        {"name": "fmt", "command": py_cmd},
                        {"name": "lint", "command": py_cmd},
                        {"name": "test", "command": py_cmd},
                    ],
                },
            )
            seq_samples.append(ms_s)
    finally:
        warm_edit.close()

    rustc_ver = subprocess.run(
        ["rustc", "--version"], capture_output=True, text=True, check=True
    ).stdout.strip()

    for timings in (cold_samples, hook_samples, batch_search_samples, outline_samples,
                    slice_samples, apply_edit_samples, conc_samples, seq_samples):
        if len(timings) != samples:
            raise RuntimeError(f"Expected {samples} latency samples, got {len(timings)}")
    cold_stats = summarize_ms(cold_samples)
    hook_stats = summarize_ms(hook_samples)
    search_stats = summarize_ms(batch_search_samples)
    outline_stats = summarize_ms(outline_samples)
    slice_stats = summarize_ms(slice_samples)
    edit_stats = summarize_ms(apply_edit_samples)
    conc_stats = summarize_ms(conc_samples)
    seq_stats = summarize_ms(seq_samples)

    conc_speedup = round(seq_stats["p50Ms"] / max(0.1, conc_stats["p50Ms"]), 2)

    data = {
        "schemaVersion": "1.0",
        "generatedAtUtc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "project": {
            "name": "agy-fast-rs",
            "version": plugin_ver,
            "gitSha": git_sha,
            "repository": "https://github.com/PyModel/agy-fast-rs",
        },
        "environment": {
            "os": f"{platform.system()} {platform.machine()}",
            "cpu": get_cpu_model(),
            "rustc": rustc_ver,
            "profile": "release (lto=thin, codegen-units=1, strip=symbols)",
            "binaryBytes": bin_bytes,
            "binaryMb": round(bin_bytes / (1024 * 1024), 2),
            "samplesPerLatencyMetric": samples,
        },
        "latency": {
            "coldStartInitializeAndList": cold_stats,
            "sessionStartHook": {**hook_stats, "payloadBytes": hook_bytes},
            "warmBatchSearch5Queries": search_stats,
            "warmQuickOutline6Files": outline_stats,
            "warmReadSlices2Symbols": slice_stats,
            "warmApplyEdits3Files": edit_stats,
            "runChecks3Concurrent": conc_stats,
            "runChecks3Sequential": seq_stats,
            "runChecksConcurrencySpeedup": conc_speedup,
        },
        "contextCompression": compression,
        "budgets": budgets,
        "antigravityRoundTripModel": {
            "methodology": "Combines measured local release-binary p50 execution latency with the wait of each Antigravity call: a review (measured with agy 1.6.1: about 0.4 s per shell call with automatic approval, 4.7 s with --mode auto) and a model turn. Both are configurable in the interactive chart.",
            "defaultReviewMs": 400,
            "defaultModelStepMs": 800,
            "workflows": [
                {
                    "id": "explore-module",
                    "label": "Explore module (6 outlines + 4 searches)",
                    "serialCalls": 10,
                    "batchedCalls": 2,
                    "batchedLocalExecMs": round(outline_stats["p50Ms"] + search_stats["p50Ms"], 2),
                    "serialLocalExecMs": round(outline_stats["p50Ms"] * 1.5 + search_stats["p50Ms"] * 2.5, 2),
                    "toolsUsed": "quick_outline + batch_search",
                },
                {
                    "id": "multi-edit-verify",
                    "label": "Multi-file refactor (4 edits + verify)",
                    "serialCalls": 5,
                    "batchedCalls": 1,
                    "batchedLocalExecMs": round(edit_stats["p50Ms"] + 120.0, 2),
                    "serialLocalExecMs": round(edit_stats["p50Ms"] * 2.0 + 120.0, 2),
                    "toolsUsed": "apply_edits(verify)",
                },
                {
                    "id": "pre-pr-checks",
                    "label": "Pre-PR verification (4 checks)",
                    "serialCalls": 4,
                    "batchedCalls": 1,
                    "batchedLocalExecMs": round(conc_stats["p50Ms"], 2),
                    "serialLocalExecMs": round(seq_stats["p50Ms"] * 1.33, 2),
                    "toolsUsed": "run_checks(compact)",
                },
                {
                    "id": "cross-repo-search",
                    "label": "Cross-repo hunt (8 text/regex/git queries)",
                    "serialCalls": 8,
                    "batchedCalls": 1,
                    "batchedLocalExecMs": round(search_stats["p50Ms"] * 1.4, 2),
                    "serialLocalExecMs": round(search_stats["p50Ms"] * 4.5, 2),
                    "toolsUsed": "batch_search",
                },
            ],
        },
    }

    # 7. Optional head-to-head comparison against TypeScript INK-Q/agy-fast
    vs_typescript = None
    if ink_path_raw:
        ink_dir = Path(ink_path_raw).resolve(strict=True)
        ink_mcp_entry = (ink_dir / "dist/mcp-server.mjs").resolve(strict=True)
        ink_hook_entry = (ink_dir / "dist/session-start.mjs").resolve(strict=True)
        ink_rules_path = (ink_dir / "rules/AGENTS.md").resolve(strict=True)
        ink_pkg = json.loads((ink_dir / "package.json").read_text(encoding="utf-8"))
        ink_ver = ink_pkg.get("version", "unknown")
        node_ver = subprocess.run(
            ["node", "--version"], capture_output=True, text=True, check=True
        ).stdout.strip()
        # Use origin/main SHA if dist/ and rules/ match origin/main cleanly, else HEAD.
        ink_ref = "HEAD"
        diff_check = subprocess.run(
            ["git", "-C", str(ink_dir), "diff", "--quiet", "origin/main..HEAD", "--", "dist/", "rules/", "package.json"],
            check=False,
        )
        if diff_check.returncode == 0:
            ink_ref = "origin/main"
        ink_sha_res = subprocess.run(
            ["git", "-C", str(ink_dir), "rev-parse", "--short=12", ink_ref],
            capture_output=True,
            text=True,
            check=False,
        )
        ink_sha = ink_sha_res.stdout.strip() if ink_sha_res.returncode == 0 else "unknown"

        # 7a. Canonical 2,000-file polyglot MCP comparison via scripts/bench_mcp.py
        poly_tmp = tmp / "poly-compare"
        poly_tmp.mkdir()
        poly_cmp = compare_mcp_vs_ink(
            {
                "ink": ["node", str(ink_mcp_entry)],
                "candidate": [str(bin_path)],
            },
            samples,
            poly_tmp,
        )

        # 7b. Interleaved SessionStart hook comparison on this repository
        ts_home = tmp / "ts-home"
        rs_home = tmp / "rs-home"
        ts_home.mkdir()
        rs_home.mkdir()
        env_ts = clean_env(ts_home)
        env_rs = clean_env(rs_home)
        ts_hook_cmd = ["node", str(ink_hook_entry)]
        rs_hook_cmd = [str(bin_path), "session-start"]
        ts_hook_ms: list[float] = []
        rs_hook_ms: list[float] = []
        ts_hook_bytes = 0
        rs_hook_bytes = 0
        for idx in range(samples):
            order = [
                ("ts", ts_hook_cmd, env_ts, ts_hook_ms),
                ("rs", rs_hook_cmd, env_rs, rs_hook_ms),
            ]
            if idx % 2 == 1:
                order.reverse()
            for kind, cmd, cenv, bucket in order:
                t0 = time.perf_counter()
                proc = subprocess.run(
                    cmd,
                    input=hook_payload,
                    cwd=repo_root,
                    env=cenv,
                    capture_output=True,
                    text=True,
                    check=True,
                )
                bucket.append((time.perf_counter() - t0) * 1000.0)
                if kind == "ts":
                    ts_hook_bytes = len(proc.stdout.encode("utf-8"))
                else:
                    rs_hook_bytes = len(proc.stdout.encode("utf-8"))

        # 7c. Interleaved 6-file real-repo quick_outline(skeleton) comparison
        ts_out_ms: list[float] = []
        rs_out_ms: list[float] = []
        ts_out_bytes = 0
        rs_out_bytes = 0
        ts_sess = WarmMcpSession(["node", str(ink_mcp_entry)], repo_root, env_ts)
        rs_sess = WarmMcpSession([str(bin_path)], repo_root, env_rs)
        try:
            for s in (ts_sess, rs_sess):
                s.call_tool(
                    "quick_outline",
                    {"cwd": str(repo_root), "paths": outline_targets, "mode": "skeleton"},
                )
            for idx in range(samples):
                pair = [("ts", ts_sess, ts_out_ms), ("rs", rs_sess, rs_out_ms)]
                if idx % 2 == 1:
                    pair.reverse()
                for kind, sess, bucket in pair:
                    ms, txt = sess.call_tool(
                        "quick_outline",
                        {"cwd": str(repo_root), "paths": outline_targets, "mode": "skeleton"},
                    )
                    bucket.append(ms)
                    if kind == "ts":
                        ts_out_bytes = len(txt.encode("utf-8"))
                    else:
                        rs_out_bytes = len(txt.encode("utf-8"))
        finally:
            ts_sess.close()
            rs_sess.close()

        # 7d. Peak RSS memory comparison (initialize + tools/list + 1 text search)
        def measure_peak_rss_mb(cmd: list[str], cenv: dict[str, str]) -> float:
            payload = (
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "initialize",
                        "params": {
                            "protocolVersion": "2025-03-26",
                            "capabilities": {},
                            "clientInfo": {"name": "docs-bench", "version": "1.0"},
                        },
                    }
                )
                + "\n"
                + json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
                + "\n"
                + json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "tools/call",
                        "params": {
                            "name": "batch_search",
                            "arguments": {
                                "cwd": str(repo_root),
                                "queries": [
                                    {
                                        "type": "text",
                                        "pattern": "apply_native_install_paths",
                                        "path": "src",
                                    }
                                ],
                            },
                        },
                    }
                )
                + "\n"
            )
            if platform.system() == "Darwin":
                proc = subprocess.run(
                    ["/usr/bin/time", "-l", *cmd],
                    input=payload,
                    cwd=repo_root,
                    env=cenv,
                    capture_output=True,
                    text=True,
                    check=True,
                )
                for line in proc.stderr.splitlines():
                    if "maximum resident set size" in line:
                        rss_bytes = int(line.strip().split()[0])
                        return round(rss_bytes / (1024 * 1024), 2)
            else:
                proc = subprocess.run(
                    ["/usr/bin/time", "-v", *cmd],
                    input=payload,
                    cwd=repo_root,
                    env=cenv,
                    capture_output=True,
                    text=True,
                    check=True,
                )
                for line in proc.stderr.splitlines():
                    if "Maximum resident set size" in line:
                        rss_kb = int(line.split(":")[-1].strip())
                        return round(rss_kb / 1024.0, 2)
            return 0.0

        ts_rss_samples = [measure_peak_rss_mb(["node", str(ink_mcp_entry)], env_ts) for _ in range(5)]
        rs_rss_samples = [measure_peak_rss_mb([str(bin_path)], env_rs) for _ in range(5)]
        ts_rss_mb = round(statistics.median(ts_rss_samples), 2)
        rs_rss_mb = round(statistics.median(rs_rss_samples), 2)
        rss_reduction_ratio = round(ts_rss_mb / max(0.01, rs_rss_mb), 2)
        rss_saved_pct = round((1.0 - (rs_rss_mb / max(0.01, ts_rss_mb))) * 100.0, 1)

        # 7e. Exact schema + rules per-turn prompt token comparison
        ts_init_payload = (
            json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {},
                        "clientInfo": {"name": "docs-bench", "version": "1.0"},
                    },
                }
            )
            + "\n"
            + json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
            + "\n"
        )
        ts_schema_proc = subprocess.run(
            ["node", str(ink_mcp_entry)],
            input=ts_init_payload,
            cwd=repo_root,
            env=env_ts,
            capture_output=True,
            text=True,
            check=True,
        )
        ts_schema_lines = [json.loads(l) for l in ts_schema_proc.stdout.splitlines() if l.strip()]
        ts_tools_raw = json.dumps(ts_schema_lines[1]["result"]["tools"], separators=(",", ":"))
        ts_schema_bytes = len(ts_tools_raw.encode("utf-8"))
        ts_schema_tok = est_tokens(ts_schema_bytes)
        ts_rules_bytes = ink_rules_path.stat().st_size
        ts_rules_tok = est_tokens(ts_rules_bytes)

        ts_turn_bytes = ts_rules_bytes + ts_schema_bytes
        ts_turn_tok = ts_rules_tok + ts_schema_tok

        rs_def_turn_bytes = default_rules_bytes + schema_full["bytes"]
        rs_def_turn_tok = est_tokens(default_rules_bytes) + schema_full["estTokens"]
        rs_cmp_turn_bytes = compact_rules_bytes + schema_minimal_profile["bytes"]
        rs_cmp_turn_tok = est_tokens(compact_rules_bytes) + schema_minimal_profile["estTokens"]

        ts_hook_stats = summarize_ms(ts_hook_ms)
        rs_hook_stats = summarize_ms(rs_hook_ms)
        ts_out_stats = summarize_ms(ts_out_ms)
        rs_out_stats = summarize_ms(rs_out_ms)

        vs_typescript = {
            "reference": {
                "name": "INK-Q/agy-fast (TypeScript / Node.js)",
                "repository": "https://github.com/INK-Q/agy-fast",
                "version": ink_ver,
                "gitSha": ink_sha,
                "runtime": f"Node.js {node_ver}",
            },
            "samples": samples,
            "methodology": (
                "Interleaved round-robin execution on the same host with isolated temp HOME directories "
                "and identical workloads: 2,000-file polyglot MCP benchmark (scripts/bench_mcp.py) plus "
                "real-repo SessionStart, 6-file skeleton quick_outline, peak RSS, and exact per-turn rules+schema bytes."
            ),
            "latency": {
                "polyglot": poly_cmp["metrics"],
                "sessionStart": {
                    "ts": ts_hook_stats,
                    "rust": rs_hook_stats,
                    "tsBytes": ts_hook_bytes,
                    "rustBytes": rs_hook_bytes,
                    "p50Speedup": round(ts_hook_stats["p50Ms"] / max(0.01, rs_hook_stats["p50Ms"]), 2),
                },
                "outline6RustFiles": {
                    "ts": ts_out_stats,
                    "rust": rs_out_stats,
                    "tsBytes": ts_out_bytes,
                    "rustBytes": rs_out_bytes,
                    "p50Speedup": round(ts_out_stats["p50Ms"] / max(0.01, rs_out_stats["p50Ms"]), 2),
                },
            },
            "memoryRssMb": {
                "ts": ts_rss_mb,
                "rust": rs_rss_mb,
                "reductionRatio": rss_reduction_ratio,
                "savedPct": rss_saved_pct,
            },
            "promptOverheadPerTurn": {
                "rules": {
                    "ts": {"bytes": ts_rules_bytes, "estTokens": ts_rules_tok},
                    "rustDefault": {
                        "bytes": default_rules_bytes,
                        "estTokens": est_tokens(default_rules_bytes),
                        "savedPct": round((1.0 - default_rules_bytes / ts_rules_bytes) * 100.0, 1),
                        "reductionRatio": round(ts_rules_bytes / max(1, default_rules_bytes), 2),
                    },
                    "rustCompact": {
                        "bytes": compact_rules_bytes,
                        "estTokens": est_tokens(compact_rules_bytes),
                        "savedPct": round((1.0 - compact_rules_bytes / ts_rules_bytes) * 100.0, 1),
                        "reductionRatio": round(ts_rules_bytes / max(1, compact_rules_bytes), 2),
                    },
                },
                "schema": {
                    "ts": {
                        "bytes": ts_schema_bytes,
                        "estTokens": ts_schema_tok,
                        "toolCount": len(ts_schema_lines[1]["result"]["tools"]),
                    },
                    "rustFull": schema_full,
                    "rustMinimalCompat": schema_full_minimal_compat,
                    "rustMinimalProfile": schema_minimal_profile,
                    "rustReadonlyProfile": schema_readonly_profile,
                },
                "combined": {
                    "tsDefault": {"bytes": ts_turn_bytes, "estTokens": ts_turn_tok},
                    "rustDefault": {
                        "bytes": rs_def_turn_bytes,
                        "estTokens": rs_def_turn_tok,
                        "savedTokensPerTurn": ts_turn_tok - rs_def_turn_tok,
                        "savedPct": round((1.0 - rs_def_turn_tok / ts_turn_tok) * 100.0, 1),
                        "savedTokens40Turns": (ts_turn_tok - rs_def_turn_tok) * 40,
                    },
                    "rustCompactMinimal": {
                        "bytes": rs_cmp_turn_bytes,
                        "estTokens": rs_cmp_turn_tok,
                        "savedTokensPerTurn": ts_turn_tok - rs_cmp_turn_tok,
                        "savedPct": round((1.0 - rs_cmp_turn_tok / ts_turn_tok) * 100.0, 1),
                        "savedTokens40Turns": (ts_turn_tok - rs_cmp_turn_tok) * 40,
                    },
                },
            },
        }

    if vs_typescript is not None:
        data["vsTypescript"] = vs_typescript

    out_path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote measured benchmark data to {out_path}")
    print(
        f"Summary: cold={cold_stats['p50Ms']}ms, batch_search(5)={search_stats['p50Ms']}ms, "
        f"quick_outline(6)={outline_stats['p50Ms']}ms ({outline_ratio}x token reduction), "
        f"read_slices(2)={slice_stats['p50Ms']}ms ({slice_ratio}x token reduction), "
        f"run_checks(3)={conc_stats['p50Ms']}ms vs {seq_stats['p50Ms']}ms ({conc_speedup}x), "
        f"bin={data['environment']['binaryMb']}MB"
    )
PY
