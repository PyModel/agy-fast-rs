#!/usr/bin/env python3
"""Chooses the release-please config for the next release.

release-please reads the size of a release from the commit types: `feat` gives a minor version and
`fix` a patch. A large set of fixes changes a lot for users, but would still be a patch. From
`LARGE_FIX_SET` fixes on, the config that always gives a minor version applies.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CONFIG = "release-please-config.json"
MINOR_CONFIG = "release-please-config.minor.json"
# Patch releases up to v0.8.2 had 3 to 10 fixes. The first set that needed a minor version had 19.
LARGE_FIX_SET = 15
FIX = re.compile(r"fix(\([^)]*\))?!?: ", re.IGNORECASE)


def choose(subjects: list[str]) -> str:
    fixes = sum(1 for subject in subjects if FIX.match(subject))
    return MINOR_CONFIG if fixes >= LARGE_FIX_SET else DEFAULT_CONFIG


def subjects_since_last_release(root: Path) -> list[str]:
    """Returns the subjects of all commits after the tag of the version in the manifest.

    The merge of a release PR writes the new version before release-please creates its tag. No commit
    is newer than that release yet, and release-please must still run to create the tag.
    """
    version = json.loads((root / ".release-please-manifest.json").read_text(encoding="utf-8"))["."]
    git = ["git", "-C", str(root)]
    tags = subprocess.run([*git, "tag", "--list", f"v{version}"], check=True, capture_output=True, text=True)
    if not tags.stdout.strip():
        return []
    log = [*git, "log", "--no-merges", "--format=%s", f"v{version}..HEAD"]
    return subprocess.run(log, check=True, capture_output=True, text=True).stdout.splitlines()


def main() -> None:
    subjects = subjects_since_last_release(ROOT)
    config = choose(subjects)
    print(f"{len(subjects)} commits since the last release: {config}")
    if output := os.environ.get("GITHUB_OUTPUT"):
        with open(output, "a", encoding="utf-8") as f:
            f.write(f"config={config}\n")


if __name__ == "__main__":
    main()
