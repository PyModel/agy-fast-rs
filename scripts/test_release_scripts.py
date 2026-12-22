#!/usr/bin/env python3
"""Offline unit tests for release and CI automation scripts."""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import credit_release_contributors as credit
import notify_release_prs as notify
import release_config
import release_github as rgh
import retry_starved_runs as retry
import update_homebrew_formula as brew


class ReleaseGithubTests(unittest.TestCase):
    def test_is_bot_login(self) -> None:
        self.assertTrue(rgh.is_bot_login("dependabot[bot]"))
        self.assertTrue(rgh.is_bot_login("pymodel-release-bot"))
        self.assertTrue(rgh.is_bot_login("github-actions"))
        self.assertTrue(rgh.is_bot_login("someone", "Bot"))
        self.assertTrue(rgh.is_bot_login(""))
        self.assertFalse(rgh.is_bot_login("elkaix", "User"))

    def test_dedupe_logins_strips_bots_and_preserves_case(self) -> None:
        got = rgh.dedupe_logins(["@Elkaix", "elkaix", "dependabot[bot]", "alice"], sort=True)
        self.assertEqual(got, ["alice", "Elkaix"])

    def test_extract_co_author_logins(self) -> None:
        msg = (
            "feat: batch edits\n\n"
            "Co-authored-by: Alice <12345+alice-dev@users.noreply.github.com>\n"
            "Co-authored-by: Bot <999+dependabot[bot]@users.noreply.github.com>\n"
            "Co-authored-by: Local <dev@example.com>\n"
        )
        self.assertEqual(rgh.extract_co_author_logins(msg), ["alice-dev"])

    def test_parse_pr_and_closing_issues(self) -> None:
        self.assertEqual(rgh.parse_pr_number_from_subject("feat(docs): add site (#8)"), 8)
        self.assertEqual(rgh.parse_pr_number_from_subject("Merge pull request #12 from PyModel/x"), 12)
        self.assertIsNone(rgh.parse_pr_number_from_subject("chore: update lockfile"))

        body = "Fixes #4, closes PyModel/agy-fast-rs#9, resolves https://github.com/PyModel/agy-fast-rs/issues/11, fixes Other/repo#99"
        self.assertEqual(rgh.parse_closing_issue_numbers(body, "PyModel/agy-fast-rs"), [4, 9, 11])


class CreditReleaseContributorsTests(unittest.TestCase):
    def test_enrich_notes_is_idempotent(self) -> None:
        raw_notes = (
            ":robot: I have created a release *beep* *boop*\n---\n\n"
            "## [0.2.0](https://github.com/PyModel/agy-fast-rs/compare/v0.1.0...v0.2.0) (2026-12-18)\n\n"
            "### Features\n\n"
            "* add docs ([0dbb86a](https://github.com/PyModel/agy-fast-rs/commit/0dbb86abcebd8a6595fdb9a934966dd56240b90b))\n\n"
            "---\nThis PR was generated with [Release Please](https://github.com/googleapis/release-please).\n"
        )
        credits_data = {
            "commitAuthors": {"0dbb86abcebd8a6595fdb9a934966dd56240b90b": "elkaix", "0dbb86a": "elkaix"},
            "newContributors": [{"login": "alice", "prNumber": 8}],
            "codeContributors": ["elkaix", "alice"],
            "reviewers": ["bob"],
            "reporters": ["carol"],
        }
        once = credit.enrich_notes(raw_notes, credits_data)
        twice = credit.enrich_notes(once, credits_data)
        self.assertEqual(once, twice)
        self.assertIn(") by @elkaix\n", once)
        self.assertIn("### New Contributors", once)
        self.assertIn("* @alice made their first contribution in #8", once)
        self.assertIn("Thanks to @alice, @bob, @carol, and @elkaix for contributing to this release!", once)
        self.assertIn("* Reviews & maintenance: @bob", once)
        self.assertIn("* Issue reports: @carol", once)
        self.assertLess(once.index(credit.BLOCK_END), once.index("This PR was generated with"))


class NotifyReleasePrsTests(unittest.TestCase):
    def test_release_comment_and_marker(self) -> None:
        comment = notify.build_release_comment(
            tag_name="v0.2.0",
            release_url="https://github.com/PyModel/agy-fast-rs/releases/tag/v0.2.0",
            recipient="alice",
            kind="pr",
        )
        self.assertIn(notify.release_marker("v0.2.0"), comment)
        self.assertIn("Thank you @alice for contributing to this release.", comment)
        self.assertTrue(notify.has_release_marker([{"body": comment}], "v0.2.0"))
        self.assertFalse(notify.has_release_marker([{"body": comment}], "v0.3.0"))


class RetryStarvedRunsTests(unittest.TestCase):
    def test_reruns_only_when_all_failures_are_starved(self) -> None:
        run = {"conclusion": "failure", "run_attempt": 1, "head_sha": "abc123"}
        jobs = [
            {"id": 1, "name": "Test (Linux)", "status": "completed", "conclusion": "success"},
            {"id": 2, "name": "Test (macOS)", "status": "completed", "conclusion": "cancelled"},
        ]
        annotations = {2: ["The job was not acquired by Runner of type hosted even after multiple attempts"]}
        decision = retry.decide_starved_rerun(
            run=run,
            jobs=jobs,
            annotations=annotations,
            max_attempts=3,
            current_head_sha="abc123",
        )
        self.assertTrue(decision["rerun"])
        self.assertEqual(decision["starved"], ["Test (macOS)"])

        # Real failure blocks rerun
        jobs_real_fail = [
            {"id": 1, "name": "Test (Linux)", "status": "completed", "conclusion": "failure"},
            {"id": 2, "name": "Test (macOS)", "status": "completed", "conclusion": "cancelled"},
        ]
        decision_fail = retry.decide_starved_rerun(
            run=run,
            jobs=jobs_real_fail,
            annotations=annotations,
            max_attempts=3,
            current_head_sha="abc123",
        )
        self.assertFalse(decision_fail["rerun"])

        # Attempt cap blocks rerun
        decision_cap = retry.decide_starved_rerun(
            run={**run, "run_attempt": 3},
            jobs=jobs,
            annotations=annotations,
            max_attempts=3,
            current_head_sha="abc123",
        )
        self.assertFalse(decision_cap["rerun"])

        # Superseded SHA blocks rerun
        decision_old = retry.decide_starved_rerun(
            run=run,
            jobs=jobs,
            annotations=annotations,
            max_attempts=3,
            current_head_sha="def456",
        )
        self.assertFalse(decision_old["rerun"])


class ReleaseConfigTests(unittest.TestCase):
    def test_a_large_set_of_fixes_gets_a_minor_version(self):
        limit = release_config.LARGE_FIX_SET
        fixes = ["fix: a", "fix(install): b", "fix(doctor)!: c", "Fix: d"] * limit
        others = ["docs: a", "test: b", "fixup! c", "chore(main): release 0.8.2"] * limit
        self.assertEqual(release_config.choose(fixes[:limit] + others), release_config.MINOR_CONFIG)
        self.assertEqual(release_config.choose(fixes[: limit - 1] + others), release_config.DEFAULT_CONFIG)

    def test_the_commits_are_counted_from_the_released_version(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / ".release-please-manifest.json").write_text('{".": "1.2.3"}', encoding="utf-8")
            git = ["git", "-C", tmp, "-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"]
            subprocess.run([*git, "init", "-q"], check=True)
            for step in (["commit", "-qm", "fix: old"], ["tag", "v1.2.3"], ["commit", "-qm", "fix: new"]):
                extra = ["--allow-empty", "--no-verify"] if step[0] == "commit" else []
                subprocess.run([*git, step[0], *extra, *step[1:]], check=True)
            self.assertEqual(release_config.subjects_since_last_release(root), ["fix: new"])
            # A merged release PR: the manifest has the new version, and the tag comes later.
            (root / ".release-please-manifest.json").write_text('{".": "1.3.0"}', encoding="utf-8")
            self.assertEqual(release_config.subjects_since_last_release(root), [])

    def test_both_configs_differ_only_in_the_versioning(self):
        read = lambda name: json.loads((release_config.ROOT / name).read_text(encoding="utf-8"))
        minor = read(release_config.MINOR_CONFIG)
        self.assertEqual(minor.pop("versioning"), "always-bump-minor")
        self.assertEqual(minor, read(release_config.DEFAULT_CONFIG))

    def test_the_site_shows_the_released_version(self):
        """A release changes the page, which also starts its deployment (docs.yml)."""
        read = lambda name: (release_config.ROOT / name).read_text(encoding="utf-8")
        files = json.loads(read(release_config.DEFAULT_CONFIG))["packages"]["."]["extra-files"]
        self.assertIn({"type": "generic", "path": "site/index.html"}, files)
        marked = [line for line in read("site/index.html").splitlines() if "x-release-please-version" in line]
        self.assertEqual(len(marked), 1)
        version = json.loads(read("plugin.json"))["version"]
        self.assertIn(f'<span class="brand-version">v{version}</span>', marked[0])

    def test_the_site_is_deployed_with_the_changelog_and_after_the_release(self):
        workflow = (release_config.ROOT / ".github/workflows/docs.yml").read_text(encoding="utf-8")
        copy, upload = workflow.index("run: cp CHANGELOG.md site/CHANGELOG.md"), workflow.index("upload-pages-artifact")
        self.assertLess(copy, upload)
        self.assertIn('workflows: ["Release"]', workflow)
        self.assertIn("if: needs.version.outputs.deploy == 'true'", workflow)

    def test_the_site_states_the_current_size_of_the_rules(self):
        root = release_config.ROOT
        budgets = json.loads((root / "site/data/benchmarks.json").read_text(encoding="utf-8"))["budgets"]
        size = len((root / "rules/AGENTS.md").read_text(encoding="utf-8").encode("utf-8"))
        self.assertEqual(budgets["rules"]["default"]["bytes"], size, "run ./evals/measure_docs_benchmarks.sh --budgets-only")
        page = (root / "site/index.html").read_text(encoding="utf-8")
        for profile in ("default", "compact"):
            tokens = budgets["rules"][profile]["estTokens"]
            self.assertIn(f'<span id="rules-{profile}-tok">{tokens}</span>', page)


class HomebrewFormulaTests(unittest.TestCase):
    def test_parse_and_render_formula(self) -> None:
        digest = "a" * 64
        sums = "\n".join(
            f"{digest}  {name}" for name in brew.REQUIRED_ARCHIVES.values()
        )
        parsed = brew.parse_checksums(sums)
        formula = brew.render_formula("v0.2.0", parsed)
        self.assertIn("class AgyFastRs < Formula", formula)
        # Homebrew scans the version from the URL; `brew audit` rejects a repeat.
        self.assertNotIn('  version "', formula)
        self.assertIn("releases/download/v0.2.0/", formula)
        self.assertIn('bin.install "agy-fast-mcp"', formula)
        self.assertIn('bin.install_symlink "agy-fast-mcp" => "agy-fast"', formula)
        self.assertIn('shell_output("#{bin}/agy-fast --version")', formula)

        with tempfile.TemporaryDirectory() as tmp:
            sum_path = Path(tmp) / "sha256.sum"
            out_path = Path(tmp) / "Formula" / "agy-fast-rs.rb"
            sum_path.write_text(sums + "\n", encoding="utf-8")
            self.assertEqual(brew.main(["--tag", "v0.2.0", "--checksums", str(sum_path), "--output", str(out_path)]), 0)
            self.assertTrue(out_path.exists())

    def test_missing_archive_raises(self) -> None:
        with self.assertRaises(ValueError):
            brew.render_formula("v0.2.0", {"agy-fast-rs-aarch64-apple-darwin.tar.gz": "a" * 64})

    def test_rendered_formula_passes_ruby_syntax_check(self) -> None:
        ruby_bin = shutil.which("ruby")
        if ruby_bin is None:
            self.skipTest("ruby not installed on PATH")
        digest = "b" * 64
        sums = "\n".join(f"{digest}  {name}" for name in brew.REQUIRED_ARCHIVES.values())
        with tempfile.TemporaryDirectory() as tmp:
            sum_path = Path(tmp) / "sha256.sum"
            out_path = Path(tmp) / "Formula" / "agy-fast-rs.rb"
            sum_path.write_text(sums + "\n", encoding="utf-8")
            self.assertEqual(
                brew.main(["--tag", "v0.3.0", "--checksums", str(sum_path), "--output", str(out_path)]),
                0,
            )
            proc = subprocess.run([ruby_bin, "-c", str(out_path)], check=True, capture_output=True, text=True)
            self.assertIn("Syntax OK", proc.stdout)


if __name__ == "__main__":
    unittest.main()
