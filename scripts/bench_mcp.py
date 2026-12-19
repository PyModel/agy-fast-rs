"""Compare INK-Q's bundled MCP server with one or two Rust release binaries."""

from __future__ import annotations

import argparse
import json
import os
import re
import statistics
import tempfile
from contextlib import ExitStack
from pathlib import Path

from bench_polyglot import WarmMcpSession, generate_polyglot_workspace, summarize_ms


def search(i: int, count: int) -> tuple[dict, list[str]]:
    n = 100 + i % 400
    terms = [
        (f"TS_TOKEN_{n}", f"ts/src/generated/mod_{n:04}.ts"),
        (f"GoToken{n}", f"go/pkg/gen/gen_{n:04}.go"),
        (f"PY_TOKEN_{n}", f"src/gen/mod_{n:04}.py"),
        (f"RS_TOKEN_{n}", f"crates/billing/src/gen/mod_{n:04}.rs"),
    ][:count]
    queries = [{"type": "text", "pattern": term} for term, _ in terms]
    return {"queries": queries}, [path for _, path in terms]


def workloads(i: int):
    yield "search1", "batch_search", *search(i, 1)
    yield "search4", "batch_search", *search(i + 80, 4)
    yield "slice", "read_slices", {"lineRanges": ["ts/src/services/invoice.ts:1-2"]}, [
        "import { addMoney", "export const computeInvoiceTotal",
    ]
    yield "outline", "quick_outline", {"files": [f"src/gen/mod_{n:04}.py" for n in range(5)]}, [
        f"compute_py_{n}" for n in range(5)
    ]
    yield "editPreview", "apply_edits", {
        "edits": [{"path": "preview.txt", "create": "checked"}], "dryRun": True,
    }, ["0 files modified", "preview.txt: created"]
    yield "checks", "run_checks", {
        "commands": ["echo alpha", "echo beta"], "outputMode": "full",
    }, ["2/2 passed", "\nalpha\n", "\nbeta\n"]


def validate(metric: str, text: str, expected: list[str], reference: str | None) -> str:
    if metric == "slice":
        text = re.sub(r" \[rev:[0-9a-f]+\](?=\n)", "", text)
    elif metric == "checks":
        text = re.sub(r"\b[0-9]+ms\)", "TIME)", text)
    if any(token not in text for token in expected) or (reference is not None and text != reference):
        raise ValueError(f"{metric}: missing or different results: {text!r} vs {reference!r}")
    return text


def isolated_env(home: Path) -> dict[str, str]:
    home.mkdir()
    env = {key: os.environ[key] for key in ("PATH", "SystemRoot", "COMSPEC") if key in os.environ}
    env.update(HOME=str(home), USERPROFILE=str(home), TMPDIR=str(home),
               TEMP=str(home), TMP=str(home), AGY_FAST_AUTO_UPDATE="off")
    return env


def summarize(times: dict) -> dict:
    metrics = {}
    for name in times["candidate"]:
        metrics[name] = {label: summarize_ms(series[name]) for label, series in times.items()}
        candidate = statistics.median(times["candidate"][name])
        if candidate:
            metrics[name]["p50Speedup"] = {
                label: round(statistics.median(series[name]) / candidate, 2)
                for label, series in times.items() if label != "candidate"
            }
    return metrics


def compare(commands: dict[str, list[str]], samples: int, root: Path) -> dict:
    cwd = root / "poly"
    cwd.mkdir()
    generate_polyglot_workspace(cwd)
    (cwd / ".git").mkdir()
    labels = list(commands)
    envs = {label: isolated_env(root / label) for label in labels}
    times = {label: {} for label in labels}
    versions = {}

    def order(i: int) -> list[str]:
        offset = i % len(labels)
        return labels[offset:] + labels[:offset]

    for i in range(samples):
        reference = None
        args, expected = search(i, 1)
        for label in order(i):
            session = WarmMcpSession(commands[label], cwd, envs[label])
            try:
                versions[label] = session.version
                ms, text = session.call_tool("batch_search", args)
                reference = validate("firstSearch", text, expected, reference)
                times[label].setdefault("initialize", []).append(session.startup_ms)
                times[label].setdefault("firstSearch", []).append(ms)
            finally:
                session.close()

    with ExitStack() as cleanup:
        sessions = {}
        for label in labels:
            sessions[label] = WarmMcpSession(commands[label], cwd, envs[label])
            cleanup.callback(sessions[label].close)
        for i in range(samples + 1):
            for metric, tool, args, expected in workloads(i):
                reference = None
                for label in order(i):
                    ms, text = sessions[label].call_tool(tool, args)
                    reference = validate(metric, text, expected, reference)
                    if metric == "editPreview" and (cwd / "preview.txt").exists():
                        raise ValueError(f"{label}: dry run wrote a file")
                    if i:
                        times[label].setdefault(metric, []).append(ms)
    return {"samples": samples, "versions": versions, "metrics": summarize(times)}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ink", type=Path, required=True, help="Trusted INK-Q/agy-fast checkout")
    parser.add_argument("--baseline", type=Path, help="Optional unmodified Rust binary")
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--samples", type=int, default=21)
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("--samples must be positive")
    commands = {"ink": ["node", str((args.ink / "dist/mcp-server.mjs").resolve(strict=True))]}
    if args.baseline:
        commands["baseline"] = [str(args.baseline.resolve(strict=True))]
    commands["candidate"] = [str(args.candidate.resolve(strict=True))]
    with tempfile.TemporaryDirectory(prefix="agy-mcp-bench-") as tmp:
        print(json.dumps(compare(commands, args.samples, Path(tmp).resolve()), indent=2))


if __name__ == "__main__":
    main()
