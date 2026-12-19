#!/usr/bin/env python3
"""Interleaved release-binary benchmark & polyglot recall harness for agy-fast-rs."""

from __future__ import annotations

import argparse
import json
import math
import os
import statistics
import subprocess
import tempfile
import threading
import time
from contextlib import ExitStack
from pathlib import Path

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
    "AGY_FAST_IPC",
]


def clean_env(home_dir: Path, extra: dict[str, str] | None = None) -> dict[str, str]:
    env = dict(os.environ)
    for k in ISOLATED_DROP_VARS:
        env.pop(k, None)
    env["HOME"] = str(home_dir)
    env["USERPROFILE"] = str(home_dir)
    env["AGY_FAST_AUTO_UPDATE"] = "off"
    if extra:
        env.update(extra)
    return env


def summarize_ms(samples: list[float]) -> dict[str, float]:
    ordered = sorted(samples)
    n = len(ordered)
    p50 = statistics.median(ordered)
    p95 = ordered[min(n - 1, int(math.ceil(n * 0.95)) - 1)]
    return {
        "minMs": round(ordered[0], 2),
        "p50Ms": round(p50, 2),
        "p95Ms": round(p95, 2),
        "maxMs": round(ordered[-1], 2),
        "meanMs": round(statistics.mean(ordered), 2),
    }


def generate_polyglot_workspace(root: Path) -> None:
    """Create a deterministic 2,000-file TS/Go/Python/Rust workspace with real module graphs."""
    (root / ".gitignore").write_text("ignored_dir/\n*.generated.log\n", encoding="utf-8")

    (root / "tsconfig.json").write_text(
        json.dumps(
            {
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "@core/*": ["ts/src/core/*"],
                        "@services/*": ["ts/src/services/*"],
                    },
                }
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    (root / "package.json").write_text(
        json.dumps(
            {
                "name": "polyglot-bench",
                "private": True,
                "scripts": {"test": "vitest run", "lint": "biome check ."},
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    (root / "go.mod").write_text("module acme.example/polyglot\n\ngo 1.24\n", encoding="utf-8")
    (root / "pyproject.toml").write_text(
        "[project]\nname = 'polyglot'\nversion = '0.1.0'\n[tool.ruff]\nline-length = 100\n",
        encoding="utf-8",
    )
    (root / "Cargo.toml").write_text(
        "[workspace]\nmembers = [\"crates/billing\"]\nresolver = \"2\"\n",
        encoding="utf-8",
    )

    for d in ["ts/src/core", "ts/src/services", "ts/src/generated"]:
        (root / d).mkdir(parents=True, exist_ok=True)
    (root / "ts/src/core/money.ts").write_text(
        "export interface Money { readonly cents: number; }\n"
        "export const addMoney = <T extends Money>(a: T, b: T): Money => ({\n"
        "  cents: a.cents + b.cents,\n"
        "});\n",
        encoding="utf-8",
    )
    (root / "ts/src/services/invoice.ts").write_text(
        "import { addMoney, type Money } from '@core/money.js';\n"
        "export const computeInvoiceTotal = (a: Money, b: Money): Money => addMoney(a, b);\n",
        encoding="utf-8",
    )
    (root / "ts/src/services/invoice.test.ts").write_text(
        "import { computeInvoiceTotal } from './invoice.js';\n"
        "export const ok = computeInvoiceTotal({ cents: 10 }, { cents: 20 });\n",
        encoding="utf-8",
    )

    for d in ["go/pkg/ledger", "go/pkg/tax", "go/pkg/gen"]:
        (root / d).mkdir(parents=True, exist_ok=True)
    (root / "go/pkg/tax/rate.go").write_text(
        "package tax\n\nfunc RateFor(region string) float64 { return 0.08 }\n",
        encoding="utf-8",
    )
    (root / "go/pkg/ledger/entry.go").write_text(
        "package ledger\n\nimport \"acme.example/polyglot/go/pkg/tax\"\n\n"
        "type Entry struct { Amount float64 }\n\n"
        "func (e Entry) WithTax() float64 { return e.Amount * (1 + tax.RateFor(\"US\")) }\n",
        encoding="utf-8",
    )
    (root / "go/pkg/ledger/helper.go").write_text(
        "package ledger\n\nfunc FormatEntry(e Entry) float64 { return e.Amount }\n",
        encoding="utf-8",
    )
    (root / "go/pkg/ledger/entry_test.go").write_text(
        "package ledger\n\nfunc TestEntry() { _ = Entry{Amount: 10}.WithTax() }\n",
        encoding="utf-8",
    )

    for d in ["src/billing", "tests", "src/gen"]:
        (root / d).mkdir(parents=True, exist_ok=True)
    (root / "src/billing/__init__.py").write_text("from .pricing import calc_price\n", encoding="utf-8")
    (root / "src/billing/pricing.py").write_text(
        "def calc_price(base: float, qty: int) -> float:\n    return base * qty\n",
        encoding="utf-8",
    )
    (root / "src/billing/checkout.py").write_text(
        "from billing.pricing import calc_price\n\n"
        "def run_checkout(base: float, qty: int) -> float:\n    return calc_price(base, qty)\n",
        encoding="utf-8",
    )
    (root / "tests/checkout_test.py").write_text(
        "from billing.checkout import run_checkout\n\n"
        "def test_checkout():\n    assert run_checkout(10.0, 2) == 20.0\n",
        encoding="utf-8",
    )

    for d in ["crates/billing/src", "crates/billing/tests", "crates/billing/src/gen"]:
        (root / d).mkdir(parents=True, exist_ok=True)
    (root / "crates/billing/Cargo.toml").write_text(
        "[package]\nname = \"billing\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        encoding="utf-8",
    )
    (root / "crates/billing/src/tax.rs").write_text(
        "pub fn tax_cents(cents: i64) -> i64 { cents / 10 }\n",
        encoding="utf-8",
    )
    (root / "crates/billing/src/engine.rs").write_text(
        "use crate::tax::tax_cents;\n\n"
        "pub fn total_cents<T: Into<i64>>(amount: T) -> i64 {\n"
        "    let base = amount.into();\n"
        "    base + tax_cents(base)\n"
        "}\n",
        encoding="utf-8",
    )
    (root / "crates/billing/src/lib.rs").write_text(
        "pub mod engine;\npub mod tax;\n",
        encoding="utf-8",
    )
    (root / "crates/billing/tests/engine_integration.rs").write_text(
        "#[test]\nfn engine_ok() { assert_eq!(billing::engine::total_cents(100), 110); }\n",
        encoding="utf-8",
    )

    for i in range(500):
        (root / f"ts/src/generated/mod_{i:04d}.ts").write_text(
            f"export const TS_TOKEN_{i} = 'token_{i}';\n"
            f"export function computeTs{i}(v: number): number {{\n  return v + {i};\n}}\n",
            encoding="utf-8",
        )
        (root / f"go/pkg/gen/gen_{i:04d}.go").write_text(
            f"package gen\n\nconst GoToken{i} = \"token_{i}\"\n\n"
            f"func ComputeGo{i}(v int) int {{ return v + {i} }}\n",
            encoding="utf-8",
        )
        (root / f"src/gen/mod_{i:04d}.py").write_text(
            f"PY_TOKEN_{i} = 'token_{i}'\n\n"
            f"def compute_py_{i}(v: int) -> int:\n    return v + {i}\n",
            encoding="utf-8",
        )
        (root / f"crates/billing/src/gen/mod_{i:04d}.rs").write_text(
            f"pub const RS_TOKEN_{i}: &str = \"token_{i}\";\n"
            f"pub fn compute_rs_{i}(v: usize) -> usize {{ v + {i} }}\n",
            encoding="utf-8",
        )

    ign = root / "ignored_dir"
    ign.mkdir(exist_ok=True)
    for i in range(400):
        (ign / f"noise_{i:04d}.ts").write_text(f"export const NOISE_{i} = 'computeTs';\n", encoding="utf-8")


def generate_synthetic_transcripts(root: Path, count: int = 24, steps_per_file: int = 80) -> Path:
    tdir = root / "transcripts"
    tdir.mkdir(parents=True, exist_ok=True)
    for idx in range(count):
        lines = []
        for s in range(steps_per_file):
            tool = "mcp_agy-fast_fast_batch_search" if s % 2 == 0 else "read_file"
            call_id = f"call_{idx}_{s}"
            planner = {
                "step_index": s * 2,
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-12-18T12:00:00Z",
                "input_tokens": 5000 + s,
                "cache_read_tokens": 15000,
                "output_tokens": 120 + (s % 5),
                "tool_calls": [
                    {
                        "id": call_id,
                        "name": tool,
                        "args": {"queries": [{"type": "text", "pattern": f"tok_{s}"}]},
                    }
                ],
            }
            result = {
                "step_index": s * 2 + 1,
                "type": "GENERIC",
                "tool_call_id": call_id,
                "created_at": "2026-12-18T12:00:01Z",
                "content": "ok",
            }
            lines.append(json.dumps(planner))
            lines.append(json.dumps(result))
        (tdir / f"session_{idx:03d}.jsonl").write_text("\n".join(lines) + "\n", encoding="utf-8")
    return tdir


def run_once(
    bin_path: Path, args: list[str], cwd: Path, env: dict[str, str], stdin_text: str | None = None
) -> tuple[float, str]:
    t0 = time.perf_counter()
    proc = subprocess.run(
        [str(bin_path), *args],
        cwd=cwd,
        env=env,
        input=stdin_text,
        capture_output=True,
        text=True,
        check=True,
    )
    return (time.perf_counter() - t0) * 1000.0, proc.stdout


def validate_analyze_output(label: str, output: str) -> dict:
    try:
        metrics = json.loads(output)
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"benchmark analyze returned invalid JSON for {label}: {exc}") from exc
    sessions = int(metrics.get("sessions", 0))
    tool_calls = int(metrics.get("totalToolCalls", 0))
    if sessions <= 0 or tool_calls <= 0:
        raise RuntimeError(
            f"benchmark analyze reported no analyzed sessions/tool calls for {label} "
            f"(sessions={sessions}, totalToolCalls={tool_calls})"
        )
    return metrics


class WarmMcpSession:
    def __init__(self, binary: Path | list[str], cwd: Path, env: dict[str, str]) -> None:
        start = time.perf_counter()
        self.proc = subprocess.Popen(
            binary if isinstance(binary, list) else [str(binary)],
            cwd=cwd, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            text=True, bufsize=1,
        )
        self.req_id = 0
        try:
            _, info = self.request("initialize", {
                "protocolVersion": "2025-03-26", "capabilities": {},
                "clientInfo": {"name": "bench-warm", "version": "1.0"},
            })
            self.startup_ms = (time.perf_counter() - start) * 1000
            self.version = info["serverInfo"]["version"]
            self.proc.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
            self.proc.stdin.flush()
        except BaseException:
            self.close()
            raise

    def request(self, method: str, params: dict) -> tuple[float, dict]:
        self.req_id += 1
        req = {"jsonrpc": "2.0", "id": self.req_id, "method": method, "params": params}
        watchdog = threading.Timer(30, self.proc.kill)
        watchdog.start()
        try:
            start = time.perf_counter()
            self.proc.stdin.write(json.dumps(req) + "\n")
            self.proc.stdin.flush()
            line = self.proc.stdout.readline()
            elapsed_ms = (time.perf_counter() - start) * 1000.0
        finally:
            watchdog.cancel()
            watchdog.join()
        if not line:
            raise RuntimeError(f"MCP server closed during {method}")
        reply = json.loads(line)
        if reply.get("id") != self.req_id or reply.get("error") or reply["result"].get("isError"):
            raise RuntimeError(f"Unexpected MCP response for {method}: {reply}")
        return elapsed_ms, reply["result"]

    def call_tool(self, name: str, arguments: dict) -> tuple[float, str]:
        ms, result = self.request("tools/call", {"name": name, "arguments": arguments})
        return ms, "\n".join(item.get("text", "") for item in result["content"] if isinstance(item, dict))

    def close(self) -> None:
        try:
            self.proc.stdin.close()
            self.proc.wait(timeout=5)
        finally:
            if self.proc.poll() is None:
                self.proc.kill()
                self.proc.wait()
            self.proc.stdout.close()


def measure_binaries(
    bins: list[tuple[str, Path]],
    repo_root: Path,
    poly_root: Path,
    transcripts_dir: Path,
    home_dir: Path,
    samples: int,
) -> dict[str, dict]:
    env = clean_env(home_dir)
    outline_args = [
        "--cli",
        "outline",
        "src/lib.rs",
        "src/main.rs",
        "src/runtime/mod.rs",
        "src/utils/fs_utils.rs",
        "src/tools/read_slices.rs",
    ]
    search1_args = ["--cli", "search", "--text", "computeInvoiceTotal"]
    search8_args = [
        "--cli",
        "search",
        "--text",
        "computeInvoiceTotal",
        "--text",
        "TS_TOKEN_250",
        "--text",
        "GoToken300",
        "--text",
        "PY_TOKEN_400",
        "--text",
        "RS_TOKEN_450",
        "--regex",
        "pub fn compute_rs_1[0-5]",
        "--symbol",
        "Entry",
        "--glob",
        "*.rs",
    ]
    related4_args = [
        "--cli",
        "search",
        "--related",
        "ts/src/services/invoice.ts",
        "--related",
        "go/pkg/ledger/entry.go",
        "--related",
        "src/billing/checkout.py",
        "--related",
        "crates/billing/src/engine.rs",
    ]
    bench_args = ["benchmark", "analyze", str(transcripts_dir), "--json"]
    hook_stdin = json.dumps({"cwd": str(repo_root)})

    per_bin: dict[str, dict[str, list[float]]] = {
        label: {
            "cliVersion": [],
            "cliOutline5Rust": [],
            "cliSearch1Query2000Files": [],
            "cliSearch8Queries2000Files": [],
            "warmMcpSearch1Query2000Files": [],
            "warmMcpSearch4Queries2000Files": [],
            "cliRelated4Langs2000Files": [],
            "sessionStartRealRepo": [],
            "benchmarkAnalyze24Files": [],
        }
        for label, _ in bins
    }
    related_out: dict[str, str] = {}

    for label, bpath in bins:
        run_once(bpath, ["--version"], repo_root, env)
        run_once(bpath, search1_args, poly_root, env)
        _, bench_out = run_once(bpath, bench_args, repo_root, env)
        validate_analyze_output(label, bench_out)

    # Interleave samples across baseline & candidate to avoid drift bias.
    for i in range(samples):
        order = bins if i % 2 == 0 else list(reversed(bins))
        for label, bpath in order:
            ms, _ = run_once(bpath, ["--version"], repo_root, env)
            per_bin[label]["cliVersion"].append(ms)

            ms, _ = run_once(bpath, outline_args, repo_root, env)
            per_bin[label]["cliOutline5Rust"].append(ms)

            ms, _ = run_once(bpath, search1_args, poly_root, env)
            per_bin[label]["cliSearch1Query2000Files"].append(ms)

            ms, _ = run_once(bpath, search8_args, poly_root, env)
            per_bin[label]["cliSearch8Queries2000Files"].append(ms)

            ms, out = run_once(bpath, related4_args, poly_root, env)
            per_bin[label]["cliRelated4Langs2000Files"].append(ms)
            if label not in related_out:
                related_out[label] = out

            ms, _ = run_once(bpath, ["session-start"], repo_root, env, stdin_text=hook_stdin)
            per_bin[label]["sessionStartRealRepo"].append(ms)

            if i < max(3, samples // 2):
                ms, bench_out = run_once(bpath, bench_args, repo_root, env)
                validate_analyze_output(label, bench_out)
                per_bin[label]["benchmarkAnalyze24Files"].append(ms)

    # Keep both servers alive and alternate requests within the workspace cache TTL.
    needles = ["TS_TOKEN_250", "GoToken300", "PY_TOKEN_400", "RS_TOKEN_450"]
    matches = ["mod_0250.ts", "gen_0300.go", "mod_0400.py", "mod_0450.rs"]
    queries = [{"type": "text", "pattern": needle} for needle in needles]
    with ExitStack() as cleanup:
        sessions = {}
        for label, binary in bins:
            sessions[label] = WarmMcpSession(binary, poly_root, env)
            cleanup.callback(sessions[label].close)
        for i in range(samples + 1):
            for n, metric in [(1, "warmMcpSearch1Query2000Files"), (4, "warmMcpSearch4Queries2000Files")]:
                reference = None
                for label, _ in (bins if i % 2 == 0 else reversed(bins)):
                    ms, text = sessions[label].call_tool("batch_search", {"queries": queries[:n]})
                    if not all(path in text for path in matches[:n]) or (reference is not None and text != reference):
                        raise RuntimeError(f"{label}: missing or different warm search results for {metric}: {text}")
                    reference = text
                    if i:
                        per_bin[label][metric].append(ms)

    out_map: dict[str, dict] = {}
    for label, bpath in bins:
        rel = related_out.get(label, "")
        recall_checks = {
            "ts_import_money": "ts/src/core/money.ts" in rel,
            "ts_test": "ts/src/services/invoice.test.ts" in rel,
            "go_import_tax": "go/pkg/tax/rate.go" in rel,
            "go_sibling_helper": "go/pkg/ledger/helper.go" in rel,
            "go_test": "go/pkg/ledger/entry_test.go" in rel,
            "py_import_pricing": "src/billing/pricing.py" in rel,
            "py_test": "tests/checkout_test.py" in rel,
            "rs_import_tax": "crates/billing/src/tax.rs" in rel,
            "rs_test": "crates/billing/tests/engine_integration.rs" in rel,
        }
        hits = sum(1 for v in recall_checks.values() if v)
        out_map[label] = {
            "label": label,
            "binary": str(bpath),
            "binaryBytes": bpath.stat().st_size,
            "metrics": {k: summarize_ms(v) for k, v in per_bin[label].items()},
            "relatedRecall": {
                "hits": hits,
                "total": len(recall_checks),
                "pct": round(100.0 * hits / len(recall_checks), 1),
                "checks": recall_checks,
            },
        }
    return out_map


def main() -> int:
    parser = argparse.ArgumentParser(description="Polyglot benchmark harness for agy-fast-rs")
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--candidate", type=Path)
    parser.add_argument("--samples", type=int, default=7)
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("--samples must be at least 1")

    repo_root = Path(__file__).resolve().parent.parent
    with tempfile.TemporaryDirectory(prefix="agy-fast-poly-bench-") as tmp_raw:
        tmp = Path(tmp_raw)
        poly_root = tmp / "poly"
        poly_root.mkdir()
        home_dir = tmp / "home"
        home_dir.mkdir()
        generate_polyglot_workspace(poly_root)
        transcripts_dir = generate_synthetic_transcripts(tmp)

        bins: list[tuple[str, Path]] = [("baseline", args.baseline.resolve())]
        if args.candidate:
            bins.append(("candidate", args.candidate.resolve()))
        out = measure_binaries(bins, repo_root, poly_root, transcripts_dir, home_dir, args.samples)
        if "candidate" in out:
            speedups = {}
            for k, b in out["baseline"]["metrics"].items():
                c = out["candidate"]["metrics"][k]
                speedups[k] = round(b["p50Ms"] / max(0.05, c["p50Ms"]), 2)
            out["speedupP50x"] = speedups

    if args.json:
        print(json.dumps(out, indent=2))
    else:
        base = out["baseline"]
        print(f"=== Baseline ({base['binaryBytes'] / 1048576:.2f} MiB) ===")
        for k, v in base["metrics"].items():
            print(f"  {k:28s} p50={v['p50Ms']:7.2f}ms  min={v['minMs']:7.2f}ms  p95={v['p95Ms']:7.2f}ms")
        rr = base["relatedRecall"]
        print(f"  relatedRecall: {rr['hits']}/{rr['total']} ({rr['pct']}%)")
        if "candidate" in out:
            cand = out["candidate"]
            print(f"\n=== Candidate ({cand['binaryBytes'] / 1048576:.2f} MiB) ===")
            for k, v in cand["metrics"].items():
                sp = out["speedupP50x"][k]
                print(
                    f"  {k:28s} p50={v['p50Ms']:7.2f}ms  min={v['minMs']:7.2f}ms  p95={v['p95Ms']:7.2f}ms  ({sp:.2f}x)"
                )
            rr_c = cand["relatedRecall"]
            print(f"  relatedRecall: {rr_c['hits']}/{rr_c['total']} ({rr_c['pct']}%)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
