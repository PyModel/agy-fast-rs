"""Offline checks for the official agy mirror."""

import json
import tempfile
import unittest
from pathlib import Path

from sync_agy_changelog import snapshot, sync


def release(tag):
    return dict(tag_name=tag, published_at="2026-01-01T00:00:00Z", draft=False, prerelease=False)


class SyncTests(unittest.TestCase):
    def test_only_stable_releases_with_matching_notes(self):
        latest = release("v2.0.0")
        releases = [dict(release("3.0.0"), draft=True), dict(release("2.1.0"), prerelease=True),
                    latest, release("1.0.0")]
        raw = b"## 2.0.0\n- New --flag for agy\n  continued\n- Other fix\n## 1.0.0\n- Other fix\n"
        files = snapshot(latest, releases, raw)
        state = json.loads(files["agy-cli-state.json"])
        self.assertEqual([r["tag"] for r in state["trackedReleases"]], ["v2.0.0", "1.0.0"])
        notes = files["AGY_CLI_CHANGELOG.md"]
        self.assertIn("continued", notes)
        self.assertNotIn("Other fix", notes)
        self.assertIn("No matching changes", notes)
        self.assertIn("/releases/tag/v2.0.0", notes)

    def test_invalid_metadata_and_missing_sections_stop_sync(self):
        for tag in ["1.2.3\nother=value", "1.2.3/other", "1.2.3"]:
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                snapshot(release(tag), [], b"## 1.2.2\n- agy\n")

    def test_check_is_read_only_and_repeated_sync_is_clean(self):
        files = snapshot(release("1.0.0"), [], b"## 1.0.0\n- MCP change\n")
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "upstream"
            self.assertTrue(sync(dest, files, True))
            self.assertFalse(dest.exists())
            self.assertTrue(sync(dest, files, False))
            self.assertFalse(sync(dest, files, False))
            path = dest / "agy-cli-state.json"
            path.write_text("drift", encoding="utf-8")
            self.assertTrue(sync(dest, files, True))
            self.assertEqual(path.read_text(encoding="utf-8"), "drift")
