#!/usr/bin/env python3
"""Summarize a cargo-nextest JUnit report for GitHub Actions.

Writes a Markdown summary (totals, failed tests, flaky tests) to
$GITHUB_STEP_SUMMARY, or stdout when it is unset, and prints one workflow
annotation per failed test (error) and per flaky test (warning), so a test
that only passed on a retry is never silent.

Exit status: 0 when the report was read, 1 when it is missing or unreadable.
The test step's own exit status decides pass or fail; this script only reports.
"""

from __future__ import annotations

import argparse
import os
import sys
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field
from pathlib import Path

MAX_DETAIL_LINES = 12
# GitHub shows at most 10 error and 10 warning annotations per step and drops
# the rest. Past the limit, one notice points to the step summary, which
# lists every test.
MAX_ANNOTATIONS_PER_KIND = 10


@dataclass
class TestOutcome:
    suite: str
    name: str
    time_s: float
    failed: bool
    attempts_failed: int
    first_message: str
    detail: str


@dataclass
class Report:
    total: int = 0
    skipped: int = 0
    failed: list[TestOutcome] = field(default_factory=list)
    flaky: list[TestOutcome] = field(default_factory=list)


def _first_lines(text: str, limit: int = MAX_DETAIL_LINES) -> str:
    lines = [line.rstrip() for line in (text or "").strip().splitlines()]
    return "\n".join(lines[:limit])


def parse_report(xml_text: str) -> Report:
    """Parse nextest JUnit XML. Raises ET.ParseError on malformed input."""
    root = ET.fromstring(xml_text)
    report = Report()
    for case in root.iter("testcase"):
        report.total += 1
        if case.find("skipped") is not None:
            report.skipped += 1
            continue
        final = case.find("failure")
        if final is None:
            final = case.find("error")
        reruns = case.findall("rerunFailure") + case.findall("rerunError")
        flaky = case.findall("flakyFailure") + case.findall("flakyError")
        source = final if final is not None else (flaky[0] if flaky else None)
        if source is None:
            continue
        outcome = TestOutcome(
            suite=case.get("classname") or "",
            name=case.get("name") or "",
            time_s=float(case.get("time") or 0.0),
            failed=final is not None,
            attempts_failed=(1 + len(reruns)) if final is not None else len(flaky),
            first_message=source.get("message") or source.get("type") or "",
            detail=_first_lines(source.text or ""),
        )
        if outcome.failed:
            report.failed.append(outcome)
        else:
            report.flaky.append(outcome)
    return report


def _escape_data(value: str) -> str:
    return value.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def _escape_property(value: str) -> str:
    return _escape_data(value).replace(":", "%3A").replace(",", "%2C")


def annotations(report: Report, label: str) -> list[str]:
    """Return GitHub workflow commands: an error per failure and a warning per flaky
    test, up to the per-step limit, plus a notice for any that do not fit."""
    out = []
    for t in report.failed[:MAX_ANNOTATIONS_PER_KIND]:
        title = _escape_property(f"{label}: test failed: {t.suite} {t.name}")
        body = _escape_data(f"failed {t.attempts_failed} attempt(s): {t.first_message}\n{t.detail}")
        out.append(f"::error title={title}::{body}")
    for t in report.flaky[:MAX_ANNOTATIONS_PER_KIND]:
        title = _escape_property(f"{label}: flaky test passed on retry: {t.suite} {t.name}")
        body = _escape_data(
            f"failed {t.attempts_failed} attempt(s) before passing: {t.first_message}\n{t.detail}"
        )
        out.append(f"::warning title={title}::{body}")
    hidden_failed = max(0, len(report.failed) - MAX_ANNOTATIONS_PER_KIND)
    hidden_flaky = max(0, len(report.flaky) - MAX_ANNOTATIONS_PER_KIND)
    if hidden_failed or hidden_flaky:
        title = _escape_property(f"{label}: more test outcomes in the step summary")
        body = _escape_data(
            f"{hidden_failed} more failed and {hidden_flaky} more flaky test(s) did not fit "
            "the annotation limit; the step summary and the JUnit artifact list every one."
        )
        out.append(f"::notice title={title}::{body}")
    return out


def _cell(value: str) -> str:
    return value.replace("|", "\\|").replace("\n", " ").replace("`", "'")


def markdown(report: Report, label: str) -> str:
    passed = report.total - report.skipped - len(report.failed)
    lines = [
        f"### Tests ({label})",
        "",
        f"{report.total} tests: {passed} passed ({len(report.flaky)} only on retry), "
        f"{len(report.failed)} failed, {report.skipped} skipped.",
    ]
    for heading, items, attempts_label in (
        ("Failed", report.failed, "Failed attempts"),
        ("Flaky: passed only on retry. Fix the cause; do not ignore", report.flaky, "Failed attempts"),
    ):
        if not items:
            continue
        lines += ["", f"#### {heading}", "", f"| Test | {attempts_label} | First error |", "|---|---|---|"]
        for t in items:
            lines.append(f"| {_cell(t.suite)} {_cell(t.name)} | {t.attempts_failed} | {_cell(t.first_message)} |")
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("junit", type=Path, help="nextest JUnit XML report")
    parser.add_argument("--label", default=os.environ.get("RUNNER_OS", "local"))
    parser.add_argument(
        "--started-marker",
        type=Path,
        help="file written when the test run starts; without it a missing report "
        "means the tests never ran (notice, exit 0) instead of an error",
    )
    parser.add_argument(
        "--run-outcome",
        choices=("success", "failure", "unknown"),
        default="unknown",
        help="how the test run ended; a failed run whose report lists no failed "
        "test (global timeout during a retry, runner crash) is reported as an error",
    )
    args = parser.parse_args(argv)

    summary_path = os.environ.get("GITHUB_STEP_SUMMARY")

    def emit_summary(text: str) -> None:
        if summary_path:
            with open(summary_path, "a", encoding="utf-8") as fh:
                fh.write(text)
        else:
            sys.stdout.write(text)

    if args.started_marker is not None and not args.started_marker.exists() and not args.junit.exists():
        message = "tests did not start: an earlier step failed first"
        print(f"::notice title={_escape_property(args.label + ': no test report')}::{_escape_data(message)}")
        emit_summary(f"### Tests ({args.label})\n\n{message}\n")
        return 0

    try:
        report = parse_report(args.junit.read_text(encoding="utf-8"))
    except (OSError, ET.ParseError) as exc:
        message = f"no readable nextest JUnit report at {args.junit}: {exc}"
        print(f"::error title={_escape_property(args.label + ': test report missing')}::{_escape_data(message)}")
        emit_summary(f"### Tests ({args.label})\n\n{message}\n")
        return 1

    for command in annotations(report, args.label):
        print(command)
    emit_summary(markdown(report, args.label))
    if args.run_outcome == "failure" and not report.failed:
        message = (
            "the test run failed, but its report lists no failed test. A test was "
            "probably cut by the global timeout between retries (nextest leaves it "
            "out of JUnit) or the run crashed. See the test step log."
        )
        print(f"::error title={_escape_property(args.label + ': unexplained test run failure')}::{_escape_data(message)}")
        emit_summary(f"\n**Unexplained failure:** {message}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
