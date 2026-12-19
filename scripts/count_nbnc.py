#!/usr/bin/env python3
"""Deterministic NBNC (non-blank, non-comment, non-#[cfg(test)]) Rust line counter."""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

CFG_TEST_RE = re.compile(r"^\s*#\[cfg\(test\)\]")


class RustLexer:
    """Track Rust block-comment and string-literal state across lines."""

    def __init__(self) -> None:
        self.block_comment_depth = 0
        # None, "normal", or ("raw", hash_count)
        self.string_state: None | str | tuple[str, int] = None
        self.last_code_char: str | None = None

    def is_clean(self) -> bool:
        return self.block_comment_depth == 0 and self.string_state is None

    @staticmethod
    def _match_raw_start(line: str, i: int) -> tuple[int, int] | None:
        n = len(line)
        ch = line[i]
        if ch in "bc" and i + 1 < n and line[i + 1] == "r":
            r_idx = i + 1
        elif ch == "r":
            r_idx = i
        else:
            return None
        if i > 0 and (line[i - 1].isalnum() or line[i - 1] == "_"):
            return None
        j = r_idx + 1
        hashes = 0
        while j < n and line[j] == "#":
            hashes += 1
            j += 1
        if j < n and line[j] == '"':
            return hashes, j + 1 - i
        return None

    @staticmethod
    def _match_char_literal(line: str, i: int) -> int:
        n = len(line)
        if i >= n or line[i] != "'":
            return 0
        j = i + 1
        if j >= n:
            return 0
        if line[j] == "\\":
            j += 1
            if j >= n:
                return 0
            esc = line[j]
            if esc == "x":
                j += 3
            elif esc == "u":
                if j + 1 >= n or line[j + 1] != "{":
                    return 0
                close = line.find("}", j + 2)
                if close == -1:
                    return 0
                j = close + 1
            else:
                j += 1
            if j < n and line[j] == "'":
                return j - i + 1
            return 0
        j += 1
        if j < n and line[j] == "'":
            return j - i + 1
        return 0

    def scan_line(self, line: str) -> tuple[bool, int, int]:
        """Return (has_code, open_braces, close_braces) outside comments/strings."""
        has_code = False
        opens = 0
        closes = 0
        i = 0
        n = len(line)
        self.last_code_char = None
        while i < n:
            ch = line[i]
            nxt = line[i + 1] if i + 1 < n else ""
            if self.block_comment_depth > 0:
                if ch == "/" and nxt == "*":
                    self.block_comment_depth += 1
                    i += 2
                elif ch == "*" and nxt == "/":
                    self.block_comment_depth -= 1
                    i += 2
                else:
                    i += 1
                continue
            if self.string_state is not None:
                if not ch.isspace():
                    has_code = True
                if self.string_state == "normal":
                    if ch == "\\":
                        i += 2 if i + 1 < n else 1
                        continue
                    if ch == '"':
                        self.string_state = None
                        self.last_code_char = '"'
                    i += 1
                    continue
                _, hashes = self.string_state
                if ch == '"' and line.startswith("#" * hashes, i + 1):
                    self.string_state = None
                    self.last_code_char = '"'
                    i += 1 + hashes
                    continue
                i += 1
                continue
            if ch == "/" and nxt == "/":
                break
            if ch == "/" and nxt == "*":
                self.block_comment_depth = 1
                i += 2
                continue
            raw = self._match_raw_start(line, i)
            if raw is not None:
                hashes, consumed = raw
                self.string_state = ("raw", hashes)
                self.last_code_char = '"'
                has_code = True
                i += consumed
                continue
            if ch == '"':
                self.string_state = "normal"
                self.last_code_char = '"'
                has_code = True
                i += 1
                continue
            if ch == "'":
                consumed = self._match_char_literal(line, i)
                if consumed:
                    has_code = True
                    self.last_code_char = "'"
                    i += consumed
                    continue
            if not ch.isspace():
                has_code = True
                self.last_code_char = ch
            if ch == "{":
                opens += 1
            elif ch == "}":
                closes += 1
            i += 1
        return has_code, opens, closes


def count_file_nbnc(path: Path) -> tuple[int, int, int]:
    """Return (raw_lines, prod_nbnc, test_raw_lines) for a Rust source file."""
    lines = path.read_text(encoding="utf-8").splitlines()
    raw_lines = len(lines)
    prod_nbnc = 0
    test_raw = 0
    lexer = RustLexer()
    in_test_mod = False
    test_brace_depth = 0
    saw_test_open = False

    for line in lines:
        if not in_test_mod and lexer.is_clean() and (attr := CFG_TEST_RE.match(line)):
            in_test_mod = True
            test_brace_depth = 0
            saw_test_open = False
            test_raw += 1
            rest = line[attr.end() :]
            has_code, opens, closes = lexer.scan_line(rest)
            if has_code:
                if opens:
                    test_brace_depth += opens
                    saw_test_open = True
                test_brace_depth -= closes
                if saw_test_open and test_brace_depth <= 0:
                    in_test_mod = False
                elif not saw_test_open and lexer.last_code_char == ";":
                    in_test_mod = False
            continue

        if in_test_mod:
            test_raw += 1
            _, opens, closes = lexer.scan_line(line)
            if opens:
                test_brace_depth += opens
                saw_test_open = True
            test_brace_depth -= closes
            if saw_test_open and test_brace_depth <= 0:
                in_test_mod = False
            elif not saw_test_open and lexer.last_code_char == ";":
                in_test_mod = False
            continue

        has_code, _, _ = lexer.scan_line(line)
        if has_code:
            prod_nbnc += 1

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
