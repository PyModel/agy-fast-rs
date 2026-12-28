"""Offline checks for the release PR, changelog, and GitHub release notes."""

import base64
import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import credit_release_contributors as credit
from release_notes import check_changelog, render_notes

REPO = "https://github.com/PyModel/agy-fast-rs"
HEADER = f"## [0.13.0]({REPO}/compare/v0.12.2...v0.13.0) (2026-12-28)\n"
SUBJECT = f"report incomplete stores and session coverage ([#102]({REPO}/issues/102))"
SECTION = (
    "\n### ⚠ BREAKING CHANGES\n\n"
    f"* **telemetry:** {SUBJECT}\n"
    "* **telemetry:** Local telemetry starts empty after the update. "
    "Older files stay on disk outside current reports and retention.\n"
    "* **telemetry:** A Windows temporary script failure no longer returns a synthetic process exit code.\n"
)
FIXES = f"\n### Bug Fixes\n\n* **telemetry:** {SUBJECT} ([abcdef0]({REPO}/commit/abcdef0))\n"
NOTES = HEADER + SECTION + FIXES


class ReleaseNotesTests(unittest.TestCase):
    def test_release_please_squash_text_does_not_override_the_shipped_contract(self):
        for raw in (NOTES, ":robot: release\n---\n\n" + NOTES + credit.PR_FOOTER_MARKER + " Release Please.\n"):
            with self.subTest(raw=raw[:10]):
                result = credit.enrich_notes(raw, {"commitAuthors": {"abcdef0": "alice"}})
                self.assertNotIn("outside current reports and retention", result)
                self.assertIn("schema 3", result)
                self.assertIn("exit 1", result)
                self.assertIn("AGY_FAST_TELEMETRY_DIR", result)
                self.assertIn("Windows", result)
                self.assertIn("by @alice", result)
                self.assertEqual(result.count(SUBJECT), 1)
                self.assertEqual(credit.enrich_notes(result, {}), result)

    def test_changelog_and_pr_use_the_same_notes_without_changing_older_releases(self):
        old = NOTES.replace("0.13.0", "0.11.0").replace("0.12.2", "0.10.0")
        original = "# Changelog\n\n" + NOTES + "\n" + old
        saved = {}

        def github(api_base, token, method, path, payload=None):
            if method == "GET":
                return {"sha": "original", "content": base64.b64encode(original.encode()).decode()}
            self.assertEqual(method, "PUT")
            self.assertEqual(payload["sha"], "original")
            saved["new"] = base64.b64decode(payload["content"]).decode()

        with mock.patch.object(credit, "github_request", side_effect=github):
            self.assertTrue(credit._update_changelog_on_branch(
                repo="example/project", branch="candidate", credits_data={}, api_base="unused", token="",
            ))
        self.assertEqual(saved["new"], "# Changelog\n\n" + credit.enrich_notes(NOTES, {}) + "\n" + old)
        self.assertEqual(render_notes(saved["new"], check_root=Path.cwd()), saved["new"])

    def test_gate_rejects_stale_or_incomplete_notes(self):
        reviewed = render_notes(NOTES)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "CHANGELOG.md"
            path.write_text(reviewed, encoding="utf-8")
            check_changelog(path)
            for bad in (
                NOTES,
                reviewed.replace("exit 1", "exit 0"),
                "## Unreleased\n\n" + NOTES,
                reviewed.replace("### ⚠ BREAKING CHANGES", "### Changes"),
                HEADER + FIXES,
                reviewed.replace("v0.12.2", "../../other"),
                "",
            ):
                path.write_text(bad, encoding="utf-8")
                with self.subTest(bad=bad[:35]), self.assertRaises(ValueError):
                    check_changelog(path)

    def test_repeated_subject_is_flagged_but_clear_notes_need_no_mapping(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.assertEqual(render_notes(NOTES, root), NOTES)
            with self.assertRaisesRegex(ValueError, "v0.12.2.json"):
                render_notes(NOTES, root, check_root=root)
            self.assertEqual(render_notes(HEADER + FIXES, root, check_root=root), HEADER + FIXES)
            clear = NOTES.replace(SUBJECT, "Use the new flag.", 1)
            self.assertEqual(render_notes(clear, root, check_root=root), clear)
            extra = render_notes(NOTES).replace("### Bug Fixes", "* Keep a backup.\n\n### Bug Fixes")
            self.assertEqual(render_notes(extra, check_root=root), extra)
            hidden = NOTES.replace("* **telemetry:**", "<!-- comment -->\n* **telemetry:**", 1)
            with self.assertRaisesRegex(ValueError, "repeats a commit title"):
                render_notes(hidden, root, check_root=root)

    def test_newlines_and_release_please_footer_survive_a_second_run(self):
        raw = HEADER + SECTION + "\n---\nThis PR was generated with Release Please.\n"
        lines = raw.replace("\n", "\r\n")
        fixed = render_notes(lines)
        self.assertEqual(fixed.count("\r\n"), lines.count("\r\n"))
        self.assertIn("\r\n---\r\nThis PR was generated", fixed)
        self.assertEqual(render_notes(fixed, check_root=Path.cwd()), fixed)

    def test_reject_ambiguous_or_malformed_replacements(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "v0.12.2.json").write_text('{"x":"a","x":"b"}', encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "Duplicate source"):
                render_notes(NOTES, root)
            for data in ([], {"a": 1}, {"a": "x\ny"}, {"a": "b", "b": "c"}, {"a": "x", "b": "x"}):
                (root / "v0.12.2.json").write_text(json.dumps(data), encoding="utf-8")
                with self.subTest(data=data), self.assertRaises(ValueError):
                    render_notes(NOTES, root)

    def test_squash_with_conflicting_declarations_needs_explicit_pr_guidance(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def git(*args):
                return subprocess.run(
                    ["git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
                     "-c", "commit.gpgsign=false", *args],
                    cwd=root, capture_output=True, text=True, check=True,
                ).stdout.strip()

            git("init", "-q")
            git("commit", "--allow-empty", "-m", "fix!: change format (#102)",
                "-m", "BREAKING CHANGE: move the files", "-m", "BREAKING-CHANGE: keep the files")
            sha = git("rev-parse", "HEAD")
            notes = NOTES.replace("abcdef0", sha).replace(SUBJECT, "Move the files.", 1)
            with self.assertRaisesRegex(ValueError, "PR #102"):
                render_notes(notes, root, check_root=root)
            final = notes.replace("Move the files.", f"Keep the files. ([#102]({REPO}/pull/102))")
            self.assertEqual(render_notes(final, root, check_root=root), final)
