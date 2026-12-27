#!/usr/bin/env python3
"""Offline unit tests for repository workflow and review configuration."""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import textwrap
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


class PrTitleWorkflowTests(unittest.TestCase):
    @staticmethod
    def _extract_pr_title_script() -> str:
        workflow = (ROOT / ".github/workflows/pr-title.yml").read_text(encoding="utf-8")
        marker = "        run: |\n"
        start = workflow.index(marker) + len(marker)
        script_lines: list[str] = []
        for line in workflow[start:].splitlines():
            if line and not line.startswith("          "):
                break
            script_lines.append(line)
        return textwrap.dedent("\n".join(script_lines)) + "\n"

    @staticmethod
    def _build_bash_env() -> dict[str, str]:
        env: dict[str, str] = {"PATH": os.environ.get("PATH", "")}
        for key in (
            "LANG",
            "LC_ALL",
            "LC_CTYPE",
            "SYSTEMROOT",
            "WINDIR",
            "TEMP",
            "TMP",
            "COMSPEC",
            "MSYSTEM",
        ):
            if key in os.environ:
                env[key] = os.environ[key]
        if not any(k in env for k in ("LANG", "LC_ALL", "LC_CTYPE")):
            env["LANG"] = "en_US.UTF-8"
        return env

    def test_pr_title_workflow_skips_non_title_edits_and_uses_empty_permissions(
        self,
    ) -> None:
        workflow = (ROOT / ".github/workflows/pr-title.yml").read_text(encoding="utf-8")
        self.assertIn("types: [opened, edited, reopened, synchronize]", workflow)
        self.assertRegex(
            workflow,
            r"(?m)^    if: >-\n"
            r"      github\.event\.action != 'edited' \|\|\n"
            r"      github\.event\.changes\.title != null$",
        )
        # GitHub Actions string comparisons are case-insensitive; comparing
        # changes.title.from != pull_request.title would skip case-only fixes.
        self.assertNotIn("changes.title.from", workflow)
        self.assertIn("    permissions: {}", workflow)
        self.assertNotIn("contents: read", workflow)

    def test_pr_title_validator_accepts_valid_and_rejects_malformed_titles(
        self,
    ) -> None:
        bash_bin = shutil.which("bash")
        if bash_bin is None or (os.name == "nt" and "system32" in bash_bin.lower()):
            self.skipTest("bash not available")
        base_env = self._build_bash_env()
        probe = subprocess.run(
            [bash_bin, "-c", "true"],
            env=base_env,
            capture_output=True,
            text=True,
            encoding="utf-8",
        )
        if probe.returncode != 0:
            self.skipTest("bash not runnable")

        script = self._extract_pr_title_script()

        def run_validator(title: str) -> subprocess.CompletedProcess[str]:
            return subprocess.run(
                [bash_bin, "-c", script],
                env={**base_env, "PR_TITLE": title},
                capture_output=True,
                text=True,
                encoding="utf-8",
            )

        valid_titles = (
            "feat: add shim check",
            "fix(telemetry)!: enforce strict telemetry schema",
            "chore(main): release 0.13.0",
            "docs(zh-cn/cli_1.2-a): update flags",
            "refactor!: simplify live status writer",
            "feat: handle em-dash \u2014 cleanly",
            "feat: " + ("a" * 94),  # exact 100 chars
        )
        for title in valid_titles:
            with self.subTest(valid=title):
                proc = run_validator(title)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)

        invalid_cases = (
            ("Update README", None),
            ("FEAT: uppercase type", None),
            ("feat(): empty scope", None),
            ("feat(Upper): uppercase scope", None),
            ("feat:no-space", None),
            ("feat:   ", None),
            ("feat:  leading double space", None),
            ("feat: line1\nline2", "%0A"),
            ("feat: cr\rinject", "%0D"),
            ("feat: tab\there", None),
            ("bad %25 percent", "%2525"),
            ("feat: " + ("a" * 95), None),  # 101 chars
        )
        for title, expected_escape in invalid_cases:
            with self.subTest(invalid=repr(title)):
                proc = run_validator(title)
                self.assertNotEqual(proc.returncode, 0, f"expected failure for {title!r}")
                non_empty_lines = [line for line in proc.stdout.splitlines() if line.strip()]
                self.assertEqual(len(non_empty_lines), 1, proc.stdout)
                self.assertTrue(non_empty_lines[0].startswith("::error::"), proc.stdout)
                self.assertNotIn("\r", proc.stdout)
                if expected_escape is not None:
                    self.assertIn(expected_escape, non_empty_lines[0])


class CodeRabbitConfigTests(unittest.TestCase):
    @staticmethod
    def _non_comment_lines(text: str) -> list[str]:
        return [
            line.rstrip()
            for line in text.splitlines()
            if line.strip() and not line.lstrip().startswith("#")
        ]

    def test_coderabbit_config_matches_repo_contract(self) -> None:
        config_path = ROOT / ".coderabbit.yaml"
        raw = config_path.read_text(encoding="utf-8")
        self.assertIn(
            "# yaml-language-server: $schema=https://coderabbit.ai/integrations/schema.v2.json",
            raw,
        )

        lines = self._non_comment_lines(raw)
        body = "\n".join(lines)

        # Suppress top-level bot-PR status comments that block Pulse while keeping
        # the CodeRabbit check run/commit status expected by repository review gates.
        self.assertIn("  review_status: false", lines)
        self.assertIn("  review_progress: true", lines)
        self.assertIn("  commit_status: true", lines)
        self.assertIn("  fail_commit_status: false", lines)

        # Use current schema-v2 auto_approvals block (advisory reviewer only).
        self.assertRegex(body, r"(?m)^  auto_approvals:\n    enabled: false$")

        # Raise auto_pause_after_reviewed_commits above the default (5) or disable (0).
        pause_match = re.search(
            r"(?m)^    auto_pause_after_reviewed_commits:\s*(\d+)$", body
        )
        self.assertIsNotNone(pause_match, "auto_pause_after_reviewed_commits missing")
        pause_limit = int(pause_match.group(1))
        self.assertTrue(
            pause_limit == 0 or pause_limit >= 20,
            f"expected 0 or >= 20, got {pause_limit}",
        )

        # Cover stacked PRs targeting non-main branches and align with REVIEW.md skip list.
        self.assertRegex(body, r'(?m)^    base_branches:\n      - "\.\*"$')
        for skipped in (
            "!Cargo.lock",
            "!CHANGELOG.md",
            "!.release-please-manifest.json",
            "!.github/workflows/release.yml",
            "!site/data/benchmarks.json",
            "!assets/bench-*.svg",
        ):
            self.assertIn(f'    - "{skipped}"', lines)

        # Enforce zero AI attribution as a coupled custom-check block.
        self.assertRegex(
            body,
            r'(?m)^      - name: "No AI attribution"\n'
            r"        mode: error\n"
            r"        uses_linked_issues: false\n"
            r"        instructions: >-$",
        )

        # Point code_guidelines only at tracked repo docs (root AGENTS.md is gitignored).
        self.assertRegex(
            body,
            r"(?m)^  code_guidelines:\n"
            r"    enabled: true\n"
            r"    filePatterns:\n"
            r'      - "REVIEW\.md"\n'
            r'      - "CONTRIBUTING\.md"\n'
            r'      - "SECURITY\.md"\n'
            r'      - "docs/ARCHITECTURE\.md"$',
        )
        self.assertNotIn("AGENTS.md", raw)

        # Reject retired or disallowed schema-v2 keys.
        for forbidden in (
            "request_changes_workflow:",
            "docstrings:",
            "opt_out:",
            "automatic_repository_linking:",
            "timeout_ms:",
        ):
            self.assertNotIn(forbidden, body, f"deprecated/invalid key: {forbidden}")

    def test_coderabbit_config_formatting_and_line_length(self) -> None:
        raw_bytes = (ROOT / ".coderabbit.yaml").read_bytes()
        self.assertNotIn(b"\r", raw_bytes, ".coderabbit.yaml must use LF endings")
        raw = raw_bytes.decode("utf-8")
        self.assertTrue(raw.endswith("\n"), ".coderabbit.yaml must end with newline")

        raw_lines = raw.splitlines()
        self.assertIn("---", raw_lines[:5], "expected YAML document start marker")
        doc_start = raw_lines.index("---")
        self.assertTrue(
            all(not line.strip() or line.lstrip().startswith("#") for line in raw_lines[:doc_start]),
            "only comments may precede YAML document start marker",
        )

        for idx, line in enumerate(raw_lines, start=1):
            self.assertNotIn("\t", line, f"line {idx} contains tab indentation")
            self.assertEqual(line, line.rstrip(" "), f"line {idx} has trailing spaces")
            prev = raw_lines[idx - 2].strip() if idx > 1 else ""
            if prev != "# yamllint disable-line rule:line-length":
                self.assertLessEqual(
                    len(line),
                    80,
                    f"line {idx} exceeds 80 chars ({len(line)}): {line}",
                )


if __name__ == "__main__":
    unittest.main()
