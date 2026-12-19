#!/usr/bin/env bash
set -euo pipefail

# Opt-in Pillar 4 live `agy` CLI routing evaluation harness.
# Runs `agy -p --output-format json` across evals/datasets/agent_routing_tasks.json
# in an isolated temporary workspace for K trials per task, computing pass@1, pass@k,
# and pass^k. Never runs inside offline `cargo test` or unauthenticated CI.
#
# Usage:
#   ./evals/run_live_agy_eval.sh [--trials 3] [--filter <substr>] [--model <model>]

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
DATASET="$REPO_ROOT/evals/datasets/agent_routing_tasks.json"
OUT_DIR="$REPO_ROOT/evals/reports"
TRIALS=3
FILTER=""
MODEL=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --trials)
      [[ $# -ge 2 ]] || { echo "ERROR: Missing value after --trials" >&2; exit 2; }
      TRIALS="$2"
      shift 2
      ;;
    --filter)
      [[ $# -ge 2 ]] || { echo "ERROR: Missing value after --filter" >&2; exit 2; }
      FILTER="$2"
      shift 2
      ;;
    --model)
      [[ $# -ge 2 ]] || { echo "ERROR: Missing value after --model" >&2; exit 2; }
      MODEL="$2"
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

command -v agy >/dev/null 2>&1 || { echo "ERROR: 'agy' CLI not found on PATH." >&2; exit 1; }
command -v python3 >/dev/null 2>&1 || { echo "ERROR: 'python3' not found on PATH." >&2; exit 1; }
[[ -f "$DATASET" ]] || { echo "ERROR: Dataset not found: $DATASET" >&2; exit 1; }

mkdir -p "$OUT_DIR"
STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
REPORT_PATH="$OUT_DIR/live-agy-eval-${STAMP}.json"

WORK_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/agy-fast-live-eval.XXXXXX")"
cleanup() {
  rm -rf "$WORK_ROOT"
}
trap cleanup EXIT

python3 - "$DATASET" "$WORK_ROOT" "$TRIALS" "$FILTER" "$MODEL" "$REPORT_PATH" <<'PY'
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

dataset_path = Path(sys.argv[1])
work_root = Path(sys.argv[2])
trials = int(sys.argv[3])
substr_filter = sys.argv[4]
model = sys.argv[5]
report_path = Path(sys.argv[6])

dataset = json.loads(dataset_path.read_text(encoding="utf-8"))
tasks = [
    t for t in dataset["tasks"]
    if not substr_filter or substr_filter in t["id"] or substr_filter in t.get("category", "")
]
if not tasks:
    print("No tasks matched filter.", file=sys.stderr)
    sys.exit(2)


def seed_workspace(ws: Path) -> None:
    (ws / "src").mkdir(parents=True, exist_ok=True)
    (ws / "src" / "router.ts").write_text(
        "export const DEFAULT_TIMEOUT_MS = 5000;\n"
        "export function calculateInvoiceTotal(a: number, b: number) { return a + b; }\n"
        "export function registerRoutes() { return ['/health', '/invoice']; }\n",
        encoding="utf-8",
    )
    (ws / "src" / "lib.rs").write_text(
        "pub struct BillingEngine { pub rate: f64 }\n"
        "pub fn compute_tax(amount: f64) -> f64 { amount * 0.1 }\n",
        encoding="utf-8",
    )
    (ws / "src" / "worker.py").write_text(
        "MAX_RETRIES = 3\n"
        "def process_batch(items):\n"
        "    return [item for item in items]\n",
        encoding="utf-8",
    )
    (ws / "config.yaml").write_text("service: billing-api\nport: 8080\n", encoding="utf-8")
    git_env = {
        **os.environ,
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
    }
    subprocess.run(["git", "init", "-q"], cwd=ws, env=git_env, check=True)
    subprocess.run(["git", "config", "user.email", "eval@example.com"], cwd=ws, env=git_env, check=True)
    subprocess.run(["git", "config", "user.name", "Eval"], cwd=ws, env=git_env, check=True)
    subprocess.run(["git", "add", "."], cwd=ws, env=git_env, check=True)
    subprocess.run(
        ["git", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", "-c", "core.hooksPath=/dev/null", "commit", "-q", "-m", "initial fixture"],
        cwd=ws,
        env=git_env,
        check=True,
    )


def _normalize_tool_name(raw_name: str, args: object) -> str:
    name = raw_name.strip()
    if name == "call_mcp_tool" and isinstance(args, dict):
        nested = args.get("ToolName") or args.get("tool_name") or args.get("toolName")
        if isinstance(nested, str) and nested.strip():
            name = nested.strip()
    for prefix in ("mcp_agy-fast_fast_", "agy-fast_fast/", "agy-fast_fast:", "default_api:"):
        if name.startswith(prefix):
            name = name[len(prefix):]
    return name


def _collect_tool_calls(obj: object, out: list[str]) -> None:
    if isinstance(obj, list):
        for item in obj:
            _collect_tool_calls(item, out)
        return
    if not isinstance(obj, dict):
        return

    rec_type = obj.get("type")
    if rec_type in ("tool_use", "tool_call", "function_call"):
        raw = obj.get("name") or obj.get("tool") or obj.get("toolName")
        if isinstance(raw, str) and raw.strip():
            out.append(_normalize_tool_name(raw, obj.get("input") or obj.get("arguments") or obj.get("args")))
            return

    for nested_key in ("toolCall", "tool_call", "functionCall", "function_call"):
        nested = obj.get(nested_key)
        if isinstance(nested, dict):
            raw = nested.get("name") or nested.get("tool") or nested.get("toolName")
            if isinstance(raw, str) and raw.strip():
                out.append(_normalize_tool_name(raw, nested.get("args") or nested.get("arguments") or nested.get("input")))

    for val in obj.values():
        if isinstance(val, (dict, list)):
            _collect_tool_calls(val, out)


def extract_tool_calls_from_stdout(stdout_text: str) -> list[str]:
    calls: list[str] = []
    stripped = stdout_text.strip()
    if not stripped:
        return calls
    # Parse either a single JSON document or stream-json NDJSON lines.
    try:
        _collect_tool_calls(json.loads(stripped), calls)
        return calls
    except json.JSONDecodeError:
        pass
    for line in stripped.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            _collect_tool_calls(json.loads(line), calls)
        except json.JSONDecodeError:
            continue
    return calls


results = []
for task in tasks:
    trial_passes = []
    for k in range(1, trials + 1):
        ws = work_root / f"{task['id']}-trial-{k}"
        if ws.exists():
            shutil.rmtree(ws)
        seed_workspace(ws)
        cmd = ["agy", "-p", task["prompt"], "--output-format", "stream-json", "--print-timeout", "120s"]
        if task.get("mode"):
            cmd.extend(["--mode", task["mode"]])
        if model:
            cmd.extend(["--model", model])
        proc = subprocess.run(cmd, cwd=ws, capture_output=True, text=True)
        observed_calls = extract_tool_calls_from_stdout(proc.stdout or "")
        unique_observed = list(dict.fromkeys(observed_calls))
        expected_ok = all(t in unique_observed for t in task.get("expectedTools", []))
        forbidden_ok = all(t not in unique_observed for t in task.get("forbiddenTools", []))
        max_calls = task.get("maxToolCalls")
        min_calls = task.get("minToolCalls")
        call_count_ok = ((max_calls is None) or (len(observed_calls) <= max_calls)) and (
            (min_calls is None) or (len(observed_calls) >= min_calls)
        )
        passed = proc.returncode == 0 and expected_ok and forbidden_ok and call_count_ok
        trial_passes.append({
            "trial": k,
            "exitCode": proc.returncode,
            "toolCallCount": len(observed_calls),
            "maxToolCalls": max_calls,
            "observedToolCalls": observed_calls,
            "observedTools": unique_observed,
            "passed": passed,
        })
    n_pass = sum(1 for t in trial_passes if t["passed"])
    results.append({
        "id": task["id"],
        "category": task.get("category"),
        "trials": trial_passes,
        "passAt1": trial_passes[0]["passed"],
        "passAtK": n_pass >= 1,
        "passPowK": n_pass == trials,
        "passRate": round(n_pass / trials, 3),
    })

summary = {
    "trialsPerTask": trials,
    "taskCount": len(results),
    "passAt1Rate": round(sum(1 for r in results if r["passAt1"]) / len(results), 3),
    "passAtKRate": round(sum(1 for r in results if r["passAtK"]) / len(results), 3),
    "passPowKRate": round(sum(1 for r in results if r["passPowK"]) / len(results), 3),
    "results": results,
}
report_path.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
print(json.dumps({k: v for k, v in summary.items() if k != "results"}, indent=2))
print(f"Full report saved to: {report_path}")
PY
