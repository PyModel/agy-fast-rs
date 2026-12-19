#!/usr/bin/env python3
"""Deterministic NBNC (non-blank, non-comment, non-#[cfg(test)]) Rust line counter."""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

CFG_TEST_RE = re.compile(r"^\s*#\[cfg\(test\)\]")


def count_file_nbnc(path: Path) -> tuple[int, int, int]:
    """Return (raw_lines, prod_nbnc, test_raw_lines) for a Rust source file."""
    lines = path.read_text(encoding="utf-8").splitlines()
    raw_lines = len(lines)
    prod_nbnc = 0
    test_raw = 0
    in_block_comment = 0
    in_test_mod = False
    test_brace_depth = 0
    saw_test_open = False

    i = 0
    while i < raw_lines:
        line = lines[i]
        if not in_test_mod and CFG_TEST_RE.match(line):
            in_test_mod = True
            test_brace_depth = 0
            saw_test_open = False
            test_raw += 1
            i += 1
            continue

        if in_test_mod:
            test_raw += 1
            for ch in line:
                if ch == "{":
                    test_brace_depth += 1
                    saw_test_open = True
                elif ch == "}":
                    test_brace_depth -= 1
            if saw_test_open and test_brace_depth <= 0:
                in_test_mod = False
            elif not saw_test_open and line.rstrip().endswith(";"):
                in_test_mod = False
            i += 1
            continue

        j = 0
        n = len(line)
        has_code = False
        in_str = False
        while j < n:
            ch = line[j]
            nxt = line[j + 1] if j + 1 < n else ""
            if in_block_comment > 0:
                if ch == "/" and nxt == "*":
                    in_block_comment += 1
                    j += 2
                elif ch == "*" and nxt == "/":
                    in_block_comment -= 1
                    j += 2
                else:
                    j += 1
                continue
            if in_str:
                has_code = True
                if ch == "\\" and j + 1 < n:
                    j += 2
                    continue
                if ch == '"':
                    in_str = False
                j += 1
                continue
            if ch == "/" and nxt == "/":
                break
            if ch == "/" and nxt == "*":
                in_block_comment += 1
                j += 2
                continue
            if ch == '"':
                in_str = True
                has_code = True
                j += 1
                continue
            if not ch.isspace():
                has_code = True
            j += 1

        if has_code:
            prod_nbnc += 1
        i += 1

    return raw_lines, prod_nbnc, test_raw


def main() -> int:
    root = Path(sys.argv[1]) if len(sys.argv) > 1 and not sys.argv[1].startswith("--") else Path("src")
    as_json = "--json" in sys.argv
    files = sorted(root.rglob("*.rs"))
    total_raw = 0
    total_nbnc = 0
    total_test = 0
    over_1000: list[tuple[str, int]] = []

    for f in files:
        raw, nbnc, test_raw = count_file_nbnc(f)
        total_raw += raw
        total_nbnc += nbnc
        total_test += test_raw
        rel = f.as_posix()
        if nbnc > 1000:
            over_1000.append((rel, nbnc))

    over_1000.sort(key=lambda item: -item[1])
    if as_json:
        print(
            json.dumps(
                {
                    "files": len(files),
                    "totalRaw": total_raw,
                    "prodNbnc": total_nbnc,
                    "inlineTestRaw": total_test,
                    "over1000Count": len(over_1000),
                    "over1000": [{"file": p, "nbnc": c} for p, c in over_1000],
                },
                indent=2,
            )
        )
    else:
        print(
            f"files={len(files)} raw={total_raw} prod_nbnc={total_nbnc} "
            f"inline_test_raw={total_test} over_1000={len(over_1000)}"
        )
        for p, c in over_1000[:10]:
            print(f"  {c:5d}  {p}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
