"""Exercise the sync workflow against a temporary local Git remote."""

import os
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

WORKFLOWS = Path(__file__).resolve().parents[1] / ".github/workflows"
SYNC = (WORKFLOWS / "sync-agy-upstream.yml").read_text(encoding="utf-8")
BRANCH = "chore/sync-agy-1.2.3"
FILES = ("AGY_CLI_CHANGELOG.md", "agy-cli-state.json")


class ReleasePreflightTests(unittest.TestCase):
    def test_automations_validate_the_checked_out_release_before_write_access(self):
        for workflow in (SYNC, (WORKFLOWS / "release-please.yml").read_text(encoding="utf-8")):
            with self.subTest(workflow=workflow.splitlines()[0]):
                validator = workflow.index("        run: python3 scripts/release_notes.py\n")
                self.assertLess(workflow.index("fetch-depth: 0"), validator)
                self.assertLess(validator, workflow.index("uses: actions/create-github-app-token@"))


@unittest.skipIf(os.name == "nt", "The sync job runs on Ubuntu")
class SyncReviewTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.env = dict(PATH=f"{self.root}:{os.environ['PATH']}", HOME=tmp.name,
                        USERPROFILE=tmp.name, GIT_CONFIG_NOSYSTEM="1",
                        VERSION="1.2.3")
        gh = self.root / "gh"
        gh.write_text('#!/bin/sh\ncase "$1 $2" in\n'
                      '  "auth setup-git") exit 0;;\n  "pr list") echo 1;;\n  *) exit 1;;\nesac\n')
        gh.chmod(0o700)
        self.git("init", "-q", "-b", "main")
        self.git("config", "--global", "user.name", "Test")
        self.git("config", "--global", "user.email", "test@example.invalid")
        self.git("init", "--bare", "-q", str(self.root / "remote"))
        self.git("remote", "add", "origin", str(self.root / "remote"))
        (self.repo / "upstream").mkdir()
        for name in FILES:
            (self.repo / "upstream" / name).write_text("old")
        (self.repo / "CHANGELOG.md").write_text("old release")
        self.git("add", ".")
        self.git("commit", "-qm", "initial")
        self.git("push", "-q", "origin", "main")

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.repo, env=self.env,
                                       text=True, stderr=subprocess.PIPE).strip()

    def sync(self, content="new", *, success=True):
        # A scheduled run always starts on a fresh checkout of main.
        self.repo = Path(tempfile.mkdtemp(dir=self.root))
        self.git("clone", "-q", "-b", "main", str(self.root / "remote"), ".")
        if "STALE_BASE" in self.env:
            self.git("checkout", "-q", "--detach", self.env["STALE_BASE"])
        for name in FILES:
            (self.repo / "upstream" / name).write_text(content)
        self.git("add", "upstream")
        self.assertTrue(self.git("diff", "--cached", "--name-only"), "sync would exit before review")
        script = textwrap.dedent(SYNC.split("      - name: Open or refresh the upstream review\n")[1]
                                 .split("        run: |\n", 1)[1])
        proc = subprocess.run(["bash", "-c", script], cwd=self.repo, env=self.env,
                              capture_output=True, text=True, timeout=15)
        self.assertEqual(proc.returncode == 0, success, proc.stdout + proc.stderr)
        self.git("restore", "--staged", "--worktree", "--", "upstream")
        return self.git("ls-remote", "origin", f"refs/heads/{BRANCH}").split()[0]

    def test_repair_reaches_unchanged_review_and_retries_are_idempotent(self):
        first = self.sync()
        (self.repo / "CHANGELOG.md").write_text("reviewed release")
        self.git("commit", "-qm", "repair release notes", "--", "CHANGELOG.md")
        self.git("push", "-q", "origin", "main")
        base = self.git("rev-parse", "HEAD")
        second = self.sync()
        self.assertNotEqual(first, second)
        self.assertEqual(self.git("show", f"{second}:CHANGELOG.md"), "reviewed release")
        self.assertEqual(self.git("show", "-s", "--format=%P", second), f"{first} {base}")
        self.assertEqual(self.sync(), second)
        third = self.sync("revised")
        self.assertEqual(self.git("show", "-s", "--format=%P", third), second)
        for name in FILES:
            self.assertEqual(self.git("show", f"{third}:upstream/{name}"), "revised")

    def test_refuse_to_publish_from_a_stale_checkout(self):
        first = self.sync()
        self.env["STALE_BASE"] = self.git("rev-parse", "HEAD")
        self.git("commit", "--allow-empty", "-qm", "main advanced")
        self.git("push", "-q", "origin", "main")
        self.assertEqual(self.sync("newer", success=False), first)

    def test_reject_unrelated_branch_edits(self):
        first = self.sync()
        self.git("switch", "--detach", first)
        (self.repo / "CHANGELOG.md").write_text("unrelated")
        self.git("commit", "-qam", "manual change")
        tip = self.git("rev-parse", "HEAD")
        self.git("push", "-q", "origin", f"HEAD:refs/heads/{BRANCH}")
        self.git("switch", "main")
        self.assertEqual(self.sync("revised", success=False), tip)
