#!/usr/bin/env python3
"""Render and update Formula/agy-fast-rs.rb from a cargo-dist sha256.sum file."""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

TAG_RE = re.compile(r"^v([0-9]+\.[0-9]+\.[0-9]+(?:[+-][0-9A-Za-z.-]+)?)$")
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
SHA256_RE = re.compile(r"^[0-9a-fA-F]{64}$")

REQUIRED_ARCHIVES = {
    "darwin_arm64": "agy-fast-rs-aarch64-apple-darwin.tar.gz",
    "darwin_x64": "agy-fast-rs-x86_64-apple-darwin.tar.gz",
    "linux_arm64": "agy-fast-rs-aarch64-unknown-linux-gnu.tar.gz",
    "linux_x64": "agy-fast-rs-x86_64-unknown-linux-gnu.tar.gz",
}


def validate_tag(tag: str) -> str:
    match = TAG_RE.fullmatch(tag.strip())
    if not match:
        raise ValueError(f"invalid release tag {tag!r}; expected vX.Y.Z")
    return match.group(1)


def validate_repo(repo: str) -> str:
    clean = repo.strip()
    if not REPO_RE.fullmatch(clean):
        raise ValueError(f"invalid repository {repo!r}; expected owner/name")
    return clean


def parse_checksums(text: str) -> dict[str, str]:
    checksums: dict[str, str] = {}
    for line_no, raw in enumerate(text.splitlines(), start=1):
        line = raw.strip()
        if not line:
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            raise ValueError(f"malformed checksum line {line_no}: {raw!r}")
        digest, name = parts[0], parts[1].strip()
        if not SHA256_RE.fullmatch(digest):
            raise ValueError(f"invalid sha256 digest on line {line_no}: {digest!r}")
        if name.startswith("*"):
            name = name[1:]
        if name.startswith("./"):
            name = name[2:]
        if not name or "/" in name or "\\" in name:
            raise ValueError(f"invalid archive name on line {line_no}: {parts[1]!r}")
        digest_lower = digest.lower()
        existing = checksums.get(name)
        if existing is not None and existing != digest_lower:
            raise ValueError(f"conflicting checksums for {name}")
        checksums[name] = digest_lower
    return checksums


def render_formula(tag: str, checksums: dict[str, str], repo: str = "PyModel/agy-fast-rs") -> str:
    version = validate_tag(tag)
    clean_repo = validate_repo(repo)
    missing = [archive for archive in REQUIRED_ARCHIVES.values() if archive not in checksums]
    if missing:
        raise ValueError(f"sha256.sum missing required Homebrew archive(s): {', '.join(missing)}")

    base = f"https://github.com/{clean_repo}/releases/download/v{version}"
    darwin_arm64 = REQUIRED_ARCHIVES["darwin_arm64"]
    darwin_x64 = REQUIRED_ARCHIVES["darwin_x64"]
    linux_arm64 = REQUIRED_ARCHIVES["linux_arm64"]
    linux_x64 = REQUIRED_ARCHIVES["linux_x64"]

    return (
        "class AgyFastRs < Formula\n"
        '  desc "Pure-Rust MCP server and CLI tool accelerator for Google Antigravity"\n'
        '  homepage "https://pymodel.github.io/agy-fast-rs/"\n'
        '  license "MIT"\n'
        "\n"
        "  on_macos do\n"
        "    if Hardware::CPU.arm?\n"
        f'      url "{base}/{darwin_arm64}"\n'
        f'      sha256 "{checksums[darwin_arm64]}"\n'
        "    else\n"
        f'      url "{base}/{darwin_x64}"\n'
        f'      sha256 "{checksums[darwin_x64]}"\n'
        "    end\n"
        "  end\n"
        "\n"
        "  on_linux do\n"
        "    if Hardware::CPU.arm?\n"
        f'      url "{base}/{linux_arm64}"\n'
        f'      sha256 "{checksums[linux_arm64]}"\n'
        "    else\n"
        f'      url "{base}/{linux_x64}"\n'
        f'      sha256 "{checksums[linux_x64]}"\n'
        "    end\n"
        "  end\n"
        "\n"
        "  def install\n"
        '    bin.install "agy-fast-mcp"\n'
        '    bin.install_symlink "agy-fast-mcp" => "agy-fast"\n'
        '    doc.install "README.md", "CHANGELOG.md", "LICENSE"\n'
        "  end\n"
        "\n"
        "  def caveats\n"
        "    <<~EOS\n"
        "      Install and enable the Antigravity plugin bundle:\n"
        "        agy-fast install\n"
        "        agy-fast doctor\n"
        "\n"
        "      The plugin has its own copy of the program. After an upgrade, update it with:\n"
        "        agy-fast update\n"
        "    EOS\n"
        "  end\n"
        "\n"
        "  test do\n"
        '    assert_match version.to_s, shell_output("#{bin}/agy-fast --version")\n'
        '    assert_match "agy-fast MCP stdio server", shell_output("#{bin}/agy-fast-mcp --help")\n'
        "  end\n"
        "end\n"
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Update Homebrew Formula/agy-fast-rs.rb from sha256.sum")
    parser.add_argument("--tag", required=True, help="Release tag (e.g. v0.2.0)")
    parser.add_argument("--checksums", required=True, type=Path, help="Path to release sha256.sum")
    parser.add_argument("--output", required=True, type=Path, help="Path to Formula/agy-fast-rs.rb")
    parser.add_argument("--repo", default="PyModel/agy-fast-rs", help="GitHub owner/repo")
    args = parser.parse_args(argv)

    checksums = parse_checksums(args.checksums.read_text(encoding="utf-8"))
    rendered = render_formula(args.tag, checksums, repo=args.repo)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    if args.output.exists() and args.output.read_text(encoding="utf-8") == rendered:
        print(f"unchanged: {args.output}")
        return 0
    args.output.write_text(rendered, encoding="utf-8")
    print(f"updated: {args.output} ({args.tag})")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except ValueError as err:
        print(f"error: {err}", file=sys.stderr)
        raise SystemExit(1)
