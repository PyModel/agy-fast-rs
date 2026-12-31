#!/usr/bin/env python3
"""Offline unit tests for scripts/check.sh MSRV guard and shell-check coverage."""

from __future__ import annotations

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CHECK_SH = ROOT / "scripts/check.sh"


def _bash_bin() -> str | None:
    bash = shutil.which("bash")
    if bash is None or (os.name == "nt" and "system32" in bash.lower()):
        return None
    return bash


class CheckShTests(unittest.TestCase):
    def setUp(self) -> None:
        bash = _bash_bin()
        if bash is None:
            self.skipTest("bash not available")
        probe = subprocess.run([bash, "-c", "true"], capture_output=True, text=True)
        if probe.returncode != 0:
            self.skipTest("bash not runnable")
        self.bash = bash

    def _run_sourced(self, snippet: str, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        merged = dict(os.environ)
        merged.pop("RUSTUP_TOOLCHAIN", None)
        merged.pop("CHECK_FORCE_MSRV", None)
        if env:
            merged.update(env)
        script = f'set -euo pipefail; source "{CHECK_SH.as_posix()}"; {snippet}'
        return subprocess.run(
            [self.bash, "-c", script],
            cwd=ROOT,
            env=merged,
            capture_output=True,
            text=True,
            encoding="utf-8",
        )

    def test_parses_repo_msrv_and_toolchain_and_skips_duplicate_check(self) -> None:
        proc = self._run_sourced(
            'msrv="$(parse_cargo_rust_version Cargo.toml)"; '
            'tc="$(parse_toolchain_channel rust-toolchain.toml)"; '
            'printf "%s|%s|%s\\n" "$msrv" "$(normalize_rust_version "$msrv")" "$tc"; '
            'if should_run_msrv_check "$msrv" "$tc" 0; then echo RUN; else echo SKIP; fi'
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        lines = proc.stdout.strip().splitlines()
        self.assertEqual(lines[0], "1.101|1.101.0|1.101.0")
        self.assertEqual(lines[1], "SKIP")

    def test_should_run_msrv_check_decision_matrix(self) -> None:
        cases = [
            # (msrv, active, force, expected)
            ("1.101", "1.101.0", "0", "SKIP"),
            ("1.101.0", "1.101", "0", "SKIP"),
            ("1.101.0", "1.101.0", "0", "SKIP"),
            ("1.101", "1.101.0", "1", "RUN"),
            ("1.101", "1.102.0", "0", "RUN"),
            ("1.101", "1.101.1", "0", "RUN"),
            ("1.101", "stable", "0", "RUN"),
            ("1.101", "nightly", "0", "RUN"),
            ("1.101", "", "0", "RUN"),
            ("", "1.101.0", "0", "RUN"),
            ("stable", "stable", "0", "RUN"),
        ]
        for msrv, active, force, expected in cases:
            with self.subTest(msrv=msrv, active=active, force=force):
                proc = self._run_sourced(
                    f'if should_run_msrv_check "{msrv}" "{active}" "{force}"; then echo RUN; else echo SKIP; fi'
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(proc.stdout.strip(), expected)

    def test_parsers_ignore_other_toml_sections_and_missing_toolchain_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cargo_toml = Path(tmp) / "Cargo.toml"
            cargo_toml.write_text(
                '[workspace]\nrust-version = "1.70"\n\n'
                '[package]\nname = "demo"\nrust-version = "1.101"\n\n'
                '[dependencies]\nrust-version = "1.99"\n',
                encoding="utf-8",
            )
            toolchain_toml = Path(tmp) / "rust-toolchain.toml"
            toolchain_toml.write_text(
                '[toolchain]\nchannel = "1.102.0"\n',
                encoding="utf-8",
            )
            missing_tc = Path(tmp) / "missing.toml"

            proc = self._run_sourced(
                f'm="$(parse_cargo_rust_version "{cargo_toml.as_posix()}")"; '
                f't="$(parse_toolchain_channel "{toolchain_toml.as_posix()}")"; '
                f'x="$(parse_toolchain_channel "{missing_tc.as_posix()}")"; '
                'printf "%s|%s|%s\\n" "$m" "$t" "$x"; '
                'if should_run_msrv_check "$m" "$t" 0; then echo RUN_DIFF; else echo SKIP_DIFF; fi; '
                'if should_run_msrv_check "$m" "$x" 0; then echo RUN_MISS; else echo SKIP_MISS; fi'
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(
                proc.stdout.strip().splitlines(),
                ["1.101|1.102.0|", "RUN_DIFF", "RUN_MISS"],
            )

    def test_shell_syntax_check_covers_check_source_size(self) -> None:
        steps = [
            line
            for line in CHECK_SH.read_text(encoding="utf-8").splitlines()
            if '"Shell syntax checks"' in line
        ]
        self.assertEqual(len(steps), 1, steps)
        # Only this step's own arguments count: "Maintained source size" runs the script, which
        # does not check its syntax first.
        self.assertIn("scripts/check-source-size.sh", steps[0].split())

    @unittest.skipIf(os.name == "nt", "a drive letter cannot be an entry of a POSIX PATH")
    def test_active_rustc_follows_the_cargo_overrides(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            for name, version in (("rustc", "1.1.0"), ("a", "1.2.0"), ("b", "1.3.0")):
                tool = Path(tmp) / name
                tool.write_text(f"#!/bin/sh\necho 'rustc {version} (0 2026-01-01)'\n", encoding="utf-8")
                tool.chmod(0o755)
            first, second = (Path(tmp, name).as_posix() for name in ("a", "b"))
            for overrides, expected in (
                ("", "1.1.0"),
                (f'CARGO_BUILD_RUSTC="{second}";', "1.3.0"),
                (f'RUSTC="{first}"; CARGO_BUILD_RUSTC="{second}";', "1.2.0"),
                (f'RUSTC="{Path(tmp).as_posix()}/missing";', ""),
            ):
                with self.subTest(overrides=overrides):
                    proc = self._run_sourced(
                        f'unset RUSTC CARGO_BUILD_RUSTC; PATH="{Path(tmp).as_posix()}:$PATH"; {overrides} '
                        'parse_rustc_version "$(active_rustc_version_line)"'
                    )
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    self.assertEqual(proc.stdout.strip(), expected)

    def test_msrv_check_ignores_the_compiler_overrides(self) -> None:
        # Either variable would replace the compiler of the MSRV toolchain.
        steps = [line for line in CHECK_SH.read_text(encoding="utf-8").splitlines() if 'cargo +"${MSRV_TOOLCHAIN}"' in line]
        self.assertEqual(len(steps), 1)
        self.assertIn("env -u RUSTC -u CARGO_BUILD_RUSTC cargo +", steps[0])

    def test_parse_rustc_version_handles_stable_and_prerelease(self) -> None:
        cases = [
            ("rustc 1.101.0 (abc123 2026-01-01)", "1.101.0"),
            ("rustc 1.101.0-nightly (abc123 2026-01-01)", ""),
            ("rustc 1.102.0-beta.1 (abc123 2026-01-01)", ""),
            ("", ""),
        ]
        for line, expected in cases:
            with self.subTest(line=line):
                proc = self._run_sourced(f'parse_rustc_version "{line}"')
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(proc.stdout.strip(), expected)



if __name__ == "__main__":
    unittest.main()
