#!/usr/bin/env python3
"""Offline unit tests for scripts/ci_test_report.py."""

from __future__ import annotations

import io
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import ci_test_report as rep

# Shape taken from a real cargo-nextest 0.9.154 run of the `ci` profile:
# one pass, one test that failed once and passed on retry, one deterministic
# failure that failed all three attempts, and one skipped test.
JUNIT = """<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="4" skipped="1" failures="1" errors="0">
  <testsuite name="demo" tests="4" skipped="1" errors="0" failures="1">
    <testcase name="tests::always_passes" classname="demo" time="0.009"/>
    <testcase name="tests::flaky" classname="demo" time="0.008">
      <flakyFailure time="0.009" message="panicked at src/lib.rs:12:9" type="test failure with exit code 101">first attempt fails | with pipe, 100% &lt;tag&gt;
second line</flakyFailure>
    </testcase>
    <testcase name="tests::always_fails" classname="demo" time="0.010">
      <failure message="panicked at src/lib.rs:17:9" type="test failure with exit code 101">deterministic failure</failure>
      <rerunFailure time="0.008" message="panicked at src/lib.rs:17:9" type="test failure with exit code 101">deterministic failure</rerunFailure>
      <rerunFailure time="0.008" message="panicked at src/lib.rs:17:9" type="test failure with exit code 101">deterministic failure</rerunFailure>
    </testcase>
    <testcase name="tests::ignored" classname="demo" time="0.000"><skipped/></testcase>
  </testsuite>
</testsuites>
"""


class ParseReportTests(unittest.TestCase):
    def test_classifies_pass_flaky_failure_and_skip(self) -> None:
        report = rep.parse_report(JUNIT)
        self.assertEqual(report.total, 4)
        self.assertEqual(report.skipped, 1)
        self.assertEqual([t.name for t in report.failed], ["tests::always_fails"])
        self.assertEqual(report.failed[0].attempts_failed, 3)
        self.assertEqual([t.name for t in report.flaky], ["tests::flaky"])
        self.assertEqual(report.flaky[0].attempts_failed, 1)
        self.assertIn("100% <tag>", report.flaky[0].detail)

    def test_all_pass_has_no_findings(self) -> None:
        xml = '<testsuites><testsuite><testcase name="a" classname="s" time="1"/></testsuite></testsuites>'
        report = rep.parse_report(xml)
        self.assertEqual((report.total, report.failed, report.flaky), (1, [], []))


class AnnotationTests(unittest.TestCase):
    def test_flaky_is_a_warning_and_failure_is_an_error(self) -> None:
        cmds = rep.annotations(rep.parse_report(JUNIT), "Windows")
        self.assertEqual(len(cmds), 2)
        self.assertTrue(cmds[0].startswith("::error title=Windows%3A test failed%3A demo tests%3A%3Aalways_fails::"))
        self.assertIn("failed 3 attempt(s)", cmds[0])
        self.assertTrue(cmds[1].startswith("::warning title=Windows%3A flaky test passed on retry%3A"))

    def test_overflow_past_the_annotation_limit_gets_one_notice(self) -> None:
        cases = "".join(
            f'<testcase name="t{i}" classname="s" time="0"><failure message="boom {i}">x</failure></testcase>'
            for i in range(13)
        )
        report = rep.parse_report(f"<testsuites><testsuite>{cases}</testsuite></testsuites>")
        cmds = rep.annotations(report, "Linux")
        self.assertEqual(sum(c.startswith("::error ") for c in cmds), rep.MAX_ANNOTATIONS_PER_KIND)
        notices = [c for c in cmds if c.startswith("::notice ")]
        self.assertEqual(len(notices), 1)
        self.assertIn("3 more failed and 0 more flaky", notices[0])
        md = rep.markdown(report, "Linux")
        self.assertEqual(sum(line.startswith("| s t") for line in md.splitlines()), 13)

    def test_message_data_is_escaped(self) -> None:
        cmds = rep.annotations(rep.parse_report(JUNIT), "x")
        warning = cmds[1]
        self.assertNotIn("\n", warning)
        self.assertIn("100%25 <tag>%0Asecond line", warning)


class MarkdownTests(unittest.TestCase):
    def test_summary_counts_and_escapes_table_cells(self) -> None:
        md = rep.markdown(rep.parse_report(JUNIT), "Linux")
        self.assertIn("4 tests: 2 passed (1 only on retry), 1 failed, 1 skipped.", md)
        self.assertIn("#### Failed", md)
        self.assertIn("#### Flaky", md)
        self.assertIn("| demo tests::always_fails | 3 |", md)


class MainTests(unittest.TestCase):
    def _run(self, path: Path, summary: Path) -> tuple[int, str]:
        out = io.StringIO()
        with mock.patch.dict(os.environ, {"GITHUB_STEP_SUMMARY": str(summary)}), redirect_stdout(out):
            code = rep.main([str(path), "--label", "macOS"])
        return code, out.getvalue()

    def test_missing_report_is_an_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            summary = Path(tmp) / "summary.md"
            code, out = self._run(Path(tmp) / "absent.xml", summary)
            self.assertEqual(code, 1)
            self.assertIn("::error title=macOS%3A test report missing::", out)
            self.assertIn("no readable nextest JUnit report", summary.read_text(encoding="utf-8"))

    def test_missing_report_before_tests_started_is_a_notice(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = io.StringIO()
            summary = Path(tmp) / "summary.md"
            argv = [str(Path(tmp) / "absent.xml"), "--label", "Gate", "--started-marker", str(Path(tmp) / "tests-started")]
            with mock.patch.dict(os.environ, {"GITHUB_STEP_SUMMARY": str(summary)}), redirect_stdout(out):
                code = rep.main(argv)
            self.assertEqual(code, 0)
            self.assertIn("::notice title=Gate%3A no test report::", out.getvalue())

    def test_missing_report_after_tests_started_is_an_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            marker = Path(tmp) / "tests-started"
            marker.write_text("", encoding="utf-8")
            out = io.StringIO()
            argv = [str(Path(tmp) / "absent.xml"), "--label", "Gate", "--started-marker", str(marker)]
            with mock.patch.dict(os.environ, {"GITHUB_STEP_SUMMARY": str(Path(tmp) / "s.md")}), redirect_stdout(out):
                code = rep.main(argv)
            self.assertEqual(code, 1)
            self.assertIn("::error title=Gate%3A test report missing::", out.getvalue())

    def test_failed_run_with_clean_report_is_flagged(self) -> None:
        clean = '<testsuites><testsuite><testcase name="a" classname="s" time="1"/></testsuite></testsuites>'
        with tempfile.TemporaryDirectory() as tmp:
            junit = Path(tmp) / "junit.xml"
            junit.write_text(clean, encoding="utf-8")
            for outcome, expected in (("failure", 1), ("success", 0), ("unknown", 0)):
                out = io.StringIO()
                argv = [str(junit), "--label", "Linux", "--run-outcome", outcome]
                with mock.patch.dict(os.environ, {"GITHUB_STEP_SUMMARY": str(Path(tmp) / "s.md")}), redirect_stdout(out):
                    self.assertEqual(rep.main(argv), 0)
                self.assertEqual(out.getvalue().count("unexplained test run failure"), expected, outcome)

    def test_malformed_report_is_an_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "junit.xml"
            bad.write_text("<testsuites><testcase", encoding="utf-8")
            code, _ = self._run(bad, Path(tmp) / "summary.md")
            self.assertEqual(code, 1)

    def test_valid_report_writes_summary_and_annotations(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            junit = Path(tmp) / "junit.xml"
            junit.write_text(JUNIT, encoding="utf-8")
            summary = Path(tmp) / "summary.md"
            code, out = self._run(junit, summary)
            self.assertEqual(code, 0)
            self.assertEqual(out.count("::error "), 1)
            self.assertEqual(out.count("::warning "), 1)
            self.assertIn("### Tests (macOS)", summary.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
