#!/usr/bin/env python3
"""Chooses the release-please config for the next release.

release-please reads the size of a release from the commit types: `feat` gives a minor version and
`fix` a patch. A large set of fixes changes a lot for users, but would still be a patch. The config
that always gives a minor version applies from `LARGE_FIX_SET` fixes on, and from `BIG_CHANGE_SET`
big changes on. A squash merge makes one commit of a whole PR, so the count of fixes alone is not
enough. Each push to main runs this again, so the open release PR follows the latest commits.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
from pathlib import Path
from typing import NamedTuple

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CONFIG = "release-please-config.json"
MINOR_CONFIG = "release-please-config.minor.json"
# Patch releases up to v0.8.2 had 3 to 10 fixes. The first set that needed a minor version had 19.
LARGE_FIX_SET = 15
# From v0.8.1 to v0.16.0, all patch releases but v0.12.1 had at most one fix of this size.
BIG_CHANGE_SET = 2
BIG_CHANGE_LINES = 500
FIX = re.compile(r"fix(\([^)]*\))?!?: ", re.IGNORECASE)
# The types that change the program but give no minor version. `test` can also touch `src/`.
PATCH_CHANGE = re.compile(r"(fix|perf|refactor|security)(\([^)]*\))?!?: ", re.IGNORECASE)


class Commit(NamedTuple):
    subject: str
    # Added and deleted lines in `src/`. Docs, tests and generated files do not make a change big.
    lines: int = 0


def big_changes(commits: list[Commit]) -> list[Commit]:
    return [c for c in commits if c.lines >= BIG_CHANGE_LINES and PATCH_CHANGE.match(c.subject)]


def choose(commits: list[Commit]) -> str:
    fixes = sum(1 for commit in commits if FIX.match(commit.subject))
    is_minor = fixes >= LARGE_FIX_SET or len(big_changes(commits)) >= BIG_CHANGE_SET
    return MINOR_CONFIG if is_minor else DEFAULT_CONFIG


def _source_lines(row: str) -> int:
    """Reads one `--numstat` row: added, deleted and path. A binary file has `-` for both counts."""
    added, deleted, path = row.split("\t", 2)
    return int(added) + int(deleted) if path.startswith("src/") and added != "-" else 0


def commits_since_last_release(root: Path) -> list[Commit]:
    """Returns all commits after the tag of the version in the manifest.

    The merge of a release PR writes the new version before release-please creates its tag. No commit
    is newer than that release yet, and release-please must still run to create the tag.
    """
    version = json.loads((root / ".release-please-manifest.json").read_text(encoding="utf-8"))["."]
    git = ["git", "-C", str(root)]
    tags = subprocess.run([*git, "tag", "--list", f"v{version}"], check=True, capture_output=True, text=True)
    if not tags.stdout.strip():
        return []
    # The rename setting of the user must not change the result.
    log = [*git, "log", "--no-merges", "--find-renames", "--numstat", "--format=%x00%s", f"v{version}..HEAD"]
    text = subprocess.run(log, check=True, capture_output=True, encoding="utf-8", errors="replace").stdout
    commits = []
    for entry in text.split("\0")[1:]:
        subject, *rows = entry.split("\n")
        commits.append(Commit(subject, sum(_source_lines(row) for row in rows if row)))
    return commits


def main() -> None:
    commits = commits_since_last_release(ROOT)
    config = choose(commits)
    print(f"{len(commits)} commits since the last release, {len(big_changes(commits))} big: {config}")
    if output := os.environ.get("GITHUB_OUTPUT"):
        with open(output, "a", encoding="utf-8") as f:
            f.write(f"config={config}\n")


if __name__ == "__main__":
    main()
