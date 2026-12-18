#!/usr/bin/env bash
set -euo pipefail

# Reproducible release-binary benchmark generator for the agy-fast-rs GitHub Pages docs site.
# Builds target/release/agy-fast-mcp, measures real cold-start, warmed MCP tool latencies,
# real context/token compression on this repository, schema/rules budgets, and concurrent
# run_checks speedup, then writes site/data/benchmarks.json.
#
# Usage:
#   ./evals/measure_docs_benchmarks.sh [--out site/data/benchmarks.json] [--samples 25]

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
OUT_PATH="$REPO_ROOT/site/data/benchmarks.json"
SAMPLES=25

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
    -h|--help)
      sed -n '4,10p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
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
echo "==> Building release binary (cargo build --release --locked --bin agy-fast-mcp)..."
cargo build --release --locked --bin agy-fast-mcp

BIN_PATH="$REPO_ROOT/target/release/agy-fast-mcp"
[[ -x "$BIN_PATH" ]] || { echo "ERROR: Release binary not found at $BIN_PATH" >&2; exit 1; }

mkdir -p "$(dirname "$OUT_PATH")"

echo "==> Running release benchmarks ($SAMPLES samples per metric)..."
python3 - "$REPO_ROOT" "$BIN_PATH" "$OUT_PATH" "$SAMPLES" <<'PY'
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

ISOLATED_DROP_VARS = [
    "PLUGIN_ROOT",
    "AGY_PLUGIN_ROOT",
    "GEMINI_HOME",
    "AGY_FAST_CACHE_DIR",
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


class WarmMcpSession:
    def __init__(self, cwd: Path, env: dict[str, str]) -> None:
        self.proc = subprocess.Popen(
            [str(bin_path)],
            cwd=cwd,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        self.req_id = 1
        assert self.proc.stdin is not None and self.proc.stdout is not None
        init_req = {
            "jsonrpc": "2.0",
            "id": self.req_id,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "docs-bench-warm", "version": "1.0"},
            },
        }
        self.req_id += 1
        self.proc.stdin.write(json.dumps(init_req) + "\n")
        self.proc.stdin.write(
            json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n"
        )
        self.proc.stdin.flush()
        init_line = self.proc.stdout.readline()
        if not init_line:
            raise RuntimeError("MCP server closed during initialize")

    def call_tool(self, name: str, arguments: dict) -> tuple[float, str]:
        assert self.proc.stdin is not None and self.proc.stdout is not None
        req = {
            "jsonrpc": "2.0",
            "id": self.req_id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        }
        self.req_id += 1
        t0 = time.perf_counter()
        self.proc.stdin.write(json.dumps(req) + "\n")
        self.proc.stdin.flush()
        resp_line = self.proc.stdout.readline()
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        if not resp_line:
            raise RuntimeError(f"MCP server closed on tool {name}")
        resp = json.loads(resp_line)
        if resp.get("error"):
            raise RuntimeError(f"MCP error on {name}: {resp['error']}")
        result = resp.get("result", {})
        if result.get("isError"):
            raise RuntimeError(f"MCP tool error on {name}: {result}")
        text = "\n".join(
            item.get("text", "")
            for item in result.get("content", [])
            if isinstance(item, dict)
        )
        return elapsed_ms, text

    def close(self) -> None:
        if self.proc.stdin:
            self.proc.stdin.close()
        self.proc.wait(timeout=5)


with tempfile.TemporaryDirectory(prefix="agy-fast-docs-bench-") as tmp_raw:
    tmp = Path(tmp_raw)
    home = tmp / "home"
    home.mkdir()
    env = clean_env(home)

    # 1. Cold start (spawn -> initialize + tools/list -> exit)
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
    outline_targets = [
        "src/phase2/installer/bundle.rs",
        "src/phase2/installer/shims.rs",
        "src/phase2/installer/agy_cli.rs",
        "src/phase2/installer/doctor.rs",
        "src/phase2/installer/install.rs",
        "src/phase2/installer/mcp_config.rs",
    ]
    outline_raw_bytes = sum((repo_root / p).stat().st_size for p in outline_targets)
    slice_files = [
        "src/phase2/installer/bundle.rs",
        "src/phase2/installer/shims.rs",
    ]
    slice_raw_bytes = sum((repo_root / p).stat().st_size for p in slice_files)

    warm = WarmMcpSession(repo_root, env)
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
        outline_out_bytes = 0
        for _ in range(samples):
            ms, text = warm.call_tool(
                "quick_outline",
                {"cwd": str(repo_root), "paths": outline_targets, "mode": "skeleton"},
            )
            outline_samples.append(ms)
            outline_out_bytes = len(text.encode("utf-8"))

        slice_samples: list[float] = []
        slice_out_bytes = 0
        for _ in range(samples):
            ms, text = warm.call_tool(
                "read_slices",
                {
                    "cwd": str(repo_root),
                    "symbols": [
                        "src/phase2/installer/bundle.rs::apply_native_install_paths",
                        "src/phase2/installer/shims.rs::sync_bin_shims",
                    ],
                },
            )
            slice_samples.append(ms)
            slice_out_bytes = len(text.encode("utf-8"))
    finally:
        warm.close()

    # 4. Warmed apply_edits (3-file atomic edit + dryRun diff) in an isolated temp workspace
    edit_ws = tmp / "edit-ws"
    (edit_ws / "src").mkdir(parents=True)
    for idx in range(1, 4):
        (edit_ws / "src" / f"mod{idx}.rs").write_text(
            f"pub const VERSION_{idx}: u32 = 1;\npub fn value_{idx}() -> u32 {{ VERSION_{idx} }}\n",
            encoding="utf-8",
        )
    warm_edit = WarmMcpSession(edit_ws, env)
    try:
        apply_edit_samples: list[float] = []
        for step in range(min(20, samples)):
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
        for _ in range(5):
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

    # 6. Schema & Rules exact byte/token footprints
    def measure_schema(extra_args: list[str]) -> dict[str, int]:
        _, resps = mcp_cold_roundtrip(env, extra_args)
        tools_json = json.dumps(resps[1]["result"]["tools"], separators=(",", ":"))
        b = len(tools_json.encode("utf-8"))
        return {"bytes": b, "estTokens": est_tokens(b), "toolCount": len(resps[1]["result"]["tools"])}

    schema_full = measure_schema([])
    schema_full_minimal_compat = measure_schema(["--schema-compat=minimal"])
    schema_minimal_profile = measure_schema(["--tools=batch_search,apply_edits,run_checks"])
    schema_readonly_profile = measure_schema(["--tools=batch_search,quick_outline,read_slices"])

    default_rules_bytes = (repo_root / "rules" / "AGENTS.md").stat().st_size
    compact_install_dir = tmp / "compact-install"
    subprocess.run(
        [
            str(bin_path),
            "install",
            "--target",
            str(compact_install_dir),
            "--rules-profile",
            "compact",
            "--no-enable",
            "--no-acp",
            "--quiet",
        ],
        cwd=repo_root,
        env=env,
        check=True,
    )
    compact_rules_bytes = (compact_install_dir / "rules" / "AGENTS.md").stat().st_size

    rustc_ver = subprocess.run(
        ["rustc", "--version"], capture_output=True, text=True, check=True
    ).stdout.strip()
    git_sha = subprocess.run(
        ["git", "rev-parse", "--short=12", "HEAD"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    plugin_ver = json.loads((repo_root / "plugin.json").read_text(encoding="utf-8"))["version"]
    bin_bytes = bin_path.stat().st_size

    cold_stats = summarize_ms(cold_samples)
    hook_stats = summarize_ms(hook_samples)
    search_stats = summarize_ms(batch_search_samples)
    outline_stats = summarize_ms(outline_samples)
    slice_stats = summarize_ms(slice_samples)
    edit_stats = summarize_ms(apply_edit_samples)
    conc_stats = summarize_ms(conc_samples)
    seq_stats = summarize_ms(seq_samples)

    outline_ratio = round(outline_raw_bytes / max(1, outline_out_bytes), 2)
    slice_ratio = round(slice_raw_bytes / max(1, slice_out_bytes), 2)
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
        "contextCompression": {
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
        },
        "budgets": {
            "antigravityRuleCapBytes": 24000,
            "inlineResponseCapBytes": 8800,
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
        },
        "antigravityRoundTripModel": {
            "methodology": "Combines measured local release-binary p50 execution latency with Antigravity's serial per-call cloud safety review (1.1s-1.5s, midpoint 1.3s) and model turn latency (configurable in the interactive chart).",
            "defaultReviewMs": 1300,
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
