#!/usr/bin/env python3
"""Static Windows portability guardrails for agy-fast-rs Rust sources and tests.

Catches recurring Windows CI failure patterns before pushing:
1. Ungated Unix-only APIs (`std::os::unix`, `Command::new("sh"|"bash"|"/bin/...")`) outside
   `#[cfg(unix)]` / `#[cfg(not(windows))]` items or blocks.
2. Cross-platform `Command::new(...)` test invocations setting `.env("HOME", ...)` without
   `.env("USERPROFILE", ...)` (on Windows CI, inherited `USERPROFILE` overrides `HOME`).
3. Bare `std::env::var("HOME")` / `std::env::var_os("HOME")` in `src/` without `USERPROFILE`
   handling nearby (use `crate::utils::fs_utils::home_dir()` instead).
4. Hardcoded `.join("agy-fast-mcp")` in `src/` outside `native_binary_path` / `#[cfg(unix)]`.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent

UNIX_CFG_PATTERNS = (
    re.compile(r"#\[cfg\([^\]]*unix[^\]]*\)\]"),
    re.compile(r"#\[cfg\([^\]]*not\(windows\)[^\]]*\)\]"),
)
WINDOWS_CFG_PATTERNS = (
    re.compile(r"#\[cfg\([^\]]*windows[^\]]*\)\]"),
    re.compile(r"cfg!\(\s*windows\s*\)"),
)
UNIX_IMPORT_RE = re.compile(r"\bstd::os::unix\b")
POSIX_SHELL_CMD_PATTERNS = tuple(
    re.compile(r'Command::new\(\s*"' + re.escape(sh) + r'"\s*\)')
    for sh in ("sh", "bash", "/bin/sh", "/bin/bash")
)
CMD_ENV_HOME_RE = re.compile(r'\.env\(\s*"HOME"\s*,')
CMD_ENV_USERPROFILE_RE = re.compile(r'\.env\(\s*"USERPROFILE"\s*,')
SRC_RAW_HOME_RE = re.compile(r'std::env::var(?:_os)?\(\s*"HOME"\s*\)')
SRC_HARDCODED_BIN_RE = re.compile(r'\.join\(\s*"agy-fast-mcp"\s*\)')
CANONICALIZE_RE = re.compile(r"\bcanonicalize\(")
POSIX_FILE_URI_RE = re.compile(r'"file:///(?![A-Za-z]:)[^"\s]*"')
MOD_DECL_RE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z0-9_]+)\s*;")


def collect_unix_gated_submodules(root: Path) -> set[Path]:
    """Find submodules declared with `#[cfg(unix)] mod foo;` or `#[cfg(not(windows))] mod foo;`."""
    gated: set[Path] = set()
    for subdir in ("src", "tests"):
        base = root / subdir
        if not base.is_dir():
            continue
        for rs_file in base.rglob("*.rs"):
            lines = rs_file.read_text(encoding="utf-8", errors="replace").splitlines()
            for idx, line in enumerate(lines):
                m = MOD_DECL_RE.match(strip_line_comment(line))
                if not m:
                    continue
                mod_name = m.group(1)
                j = idx - 1
                is_unix_gated = False
                while j >= 0:
                    stripped = lines[j].strip()
                    if has_unix_cfg(stripped):
                        is_unix_gated = True
                        break
                    if stripped == "" or not stripped.startswith("#"): 
                        break
                    j -= 1
                if not is_unix_gated:
                    continue
                if rs_file.name in ("mod.rs", "lib.rs", "main.rs"):
                    mod_parent = rs_file.parent
                else:
                    mod_parent = rs_file.with_suffix("")
                gated.add(mod_parent / f"{mod_name}.rs")
                gated.add(mod_parent / mod_name)
    return gated


def strip_line_comment(line: str) -> str:
    in_str = False
    escaped = False
    for idx, ch in enumerate(line):
        if in_str:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_str = False
        else:
            if ch == '"':
                in_str = True
            elif ch == "/" and idx + 1 < len(line) and line[idx + 1] == "/":
                return line[:idx]
    return line


def strip_strings_and_comments(line: str) -> str:
    out: list[str] = []
    in_str = False
    escaped = False
    for idx, ch in enumerate(line):
        if in_str:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_str = False
        else:
            if ch == '"':
                in_str = True
                out.append('""')
            elif ch == "/" and idx + 1 < len(line) and line[idx + 1] == "/":
                break
            else:
                out.append(ch)
    return "".join(out)


def has_unix_cfg(text: str) -> bool:
    return any(p.search(text) for p in UNIX_CFG_PATTERNS)


def has_windows_cfg(text: str) -> bool:
    return any(p.search(text) for p in WINDOWS_CFG_PATTERNS)


def has_posix_shell_cmd(text: str) -> bool:
    return any(p.search(text) for p in POSIX_SHELL_CMD_PATTERNS)


def find_enclosing_cfg_unix(lines: list[str], line_idx: int) -> bool:
    """Return True if `line_idx` is inside a `#[cfg(unix)]` or `#[cfg(not(windows))]` scope."""
    # Check immediate preceding lines (local block or attribute on statement/let).
    start = max(0, line_idx - 12)
    for i in range(line_idx, start - 1, -1):
        if has_unix_cfg(lines[i]):
            return True

    # Walk backwards tracking brace depth to inspect enclosing fn/mod/impl attributes.
    depth = 0
    for i in range(line_idx, -1, -1):
        code = strip_line_comment(lines[i])
        # Only count braces after we step above the target line.
        if i < line_idx:
            depth += code.count("}") - code.count("{")
            if depth < 0:
                # Entered enclosing block header on line i; scan its attributes right above.
                j = i
                while j >= 0:
                    stripped = lines[j].strip()
                    if has_unix_cfg(stripped):
                        return True
                    if j < i and (
                        stripped == ""
                        or stripped.endswith(";")
                        or stripped.endswith("}")
                        or stripped.endswith("{")
                    ):
                        break
                    j -= 1
                depth = 0
    return False


def check_file(path: Path, rel: str, text: str) -> list[str]:
    errors: list[str] = []
    lines = text.splitlines()
    is_test = rel.startswith("tests/")
    is_src = rel.startswith("src/")
    # Skip inner `#![cfg(unix)]` files.
    if any("#![cfg(unix)]" in ln or "#![cfg(not(windows))]" in ln for ln in lines[:20]):
        return errors

    for idx, raw_line in enumerate(lines):
        if "windows-portability: allow" in raw_line:
            continue
        code = strip_line_comment(raw_line)
        code_no_strings = strip_strings_and_comments(raw_line)
        lineno = idx + 1

        if UNIX_IMPORT_RE.search(code_no_strings) and not find_enclosing_cfg_unix(lines, idx):
            errors.append(
                f"{rel}:{lineno}: ungated `std::os::unix` reference; gate with `#[cfg(unix)]`"
            )

        if has_posix_shell_cmd(code) and not find_enclosing_cfg_unix(lines, idx):
            errors.append(
                f"{rel}:{lineno}: ungated POSIX shell `Command::new`; gate with `#[cfg(unix)]` or `#[cfg(not(windows))]`"
            )

        if is_test and CMD_ENV_HOME_RE.search(code) and not find_enclosing_cfg_unix(lines, idx):
            window = "\n".join(lines[max(0, idx - 6) : min(len(lines), idx + 8)])
            if not CMD_ENV_USERPROFILE_RE.search(window):
                errors.append(
                    f"{rel}:{lineno}: cross-platform test sets `.env(\"HOME\", ...)` without `.env(\"USERPROFILE\", ...)`"
                )

        if is_src and SRC_RAW_HOME_RE.search(code) and not find_enclosing_cfg_unix(lines, idx):
            window = "\n".join(lines[max(0, idx - 8) : min(len(lines), idx + 8)])
            if "USERPROFILE" not in window and not has_windows_cfg(window):
                errors.append(
                    f"{rel}:{lineno}: direct `std::env::var(\"HOME\")` without Windows `USERPROFILE` handling; use `fs_utils::home_dir()`"
                )

        if (
            is_src
            and not rel.endswith("/tests.rs")
            and SRC_HARDCODED_BIN_RE.search(code)
            and not find_enclosing_cfg_unix(lines, idx)
        ):
            window = "\n".join(lines[max(0, idx - 6) : min(len(lines), idx + 6)])
            if "agy-fast-mcp.exe" not in window and not has_windows_cfg(window):
                errors.append(
                    f"{rel}:{lineno}: hardcoded `.join(\"agy-fast-mcp\")` breaks Windows `.exe` lookup; use `native_binary_path()`"
                )

        if is_test and CANONICALIZE_RE.search(code) and not find_enclosing_cfg_unix(lines, idx):
            window = "\n".join(lines[max(0, idx - 6) : min(len(lines), idx + 6)])
            if not has_windows_cfg(window):
                errors.append(
                    f"{rel}:{lineno}: ungated `canonicalize` in cross-platform test; on Windows it returns a verbatim `\\\\?\\` path that strict cache checks refuse, so keep the plain path under `cfg!(windows)`"
                )

        if (
            is_test
            and POSIX_FILE_URI_RE.search(code)
            and not find_enclosing_cfg_unix(lines, idx)
        ):
            window = "\n".join(lines[max(0, idx - 6) : min(len(lines), idx + 6)])
            if not has_windows_cfg(window):
                errors.append(
                    f"{rel}:{lineno}: ungated POSIX `file:///` URI in cross-platform test; add `#[cfg(windows)]` drive-letter branch"
                )

    return errors


def is_in_gated_submodules(rs_file: Path, gated: set[Path]) -> bool:
    if rs_file in gated:
        return True
    return any(parent in gated for parent in rs_file.parents)


def scan_repo(root: Path = REPO_ROOT) -> list[str]:
    violations: list[str] = []
    gated = collect_unix_gated_submodules(root)
    for subdir in ("src", "tests"):
        base = root / subdir
        if not base.is_dir():
            continue
        for rs_file in sorted(base.rglob("*.rs")):
            if is_in_gated_submodules(rs_file, gated):
                continue
            rel = rs_file.relative_to(root).as_posix()
            text = rs_file.read_text(encoding="utf-8", errors="replace")
            violations.extend(check_file(rs_file, rel, text))
    return violations


def main() -> int:
    violations = scan_repo(REPO_ROOT)
    if violations:
        print("Windows portability check failed:", file=sys.stderr)
        for item in violations:
            print(f"  - {item}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
