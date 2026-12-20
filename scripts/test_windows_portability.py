#!/usr/bin/env python3
"""Offline unit tests for scripts/check_windows_portability.py."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import check_windows_portability as wp


class WindowsPortabilityTests(unittest.TestCase):
    def test_flags_ungated_unix_import_and_accepts_gated(self) -> None:
        bad = "fn demo() {\n    use std::os::unix::fs::PermissionsExt;\n}\n"
        self.assertEqual(len(wp.check_file(Path("src/a.rs"), "src/a.rs", bad)), 1)

        good = "#[cfg(unix)]\nfn demo() {\n    use std::os::unix::fs::PermissionsExt;\n}\n"
        self.assertEqual(wp.check_file(Path("src/a.rs"), "src/a.rs", good), [])

        in_string = 'fn demo() { let s = "std::os::unix::fs::symlink"; }\n'
        self.assertEqual(wp.check_file(Path("tests/a.rs"), "tests/a.rs", in_string), [])

    def test_flags_ungated_canonicalize_in_tests(self) -> None:
        bad = "#[test]\nfn demo() {\n    let home = fs::canonicalize(tmp.path()).unwrap();\n}\n"
        self.assertEqual(len(wp.check_file(Path("tests/t.rs"), "tests/t.rs", bad)), 1)

        good = (
            "fn real_home(tmp: &TempDir) -> io::Result<PathBuf> {\n"
            "    if cfg!(windows) {\n"
            "        Ok(tmp.path().to_path_buf())\n"
            "    } else {\n"
            "        fs::canonicalize(tmp.path())\n"
            "    }\n"
            "}\n"
        )
        self.assertEqual(wp.check_file(Path("tests/t.rs"), "tests/t.rs", good), [])

        gated = "#[cfg(unix)]\n#[test]\nfn demo() {\n    let home = fs::canonicalize(tmp.path()).unwrap();\n}\n"
        self.assertEqual(wp.check_file(Path("tests/t.rs"), "tests/t.rs", gated), [])

    def test_flags_cross_platform_test_home_without_userprofile(self) -> None:
        bad = (
            "#[test]\n"
            "fn demo() {\n"
            '    let _ = Command::new(BIN).env("HOME", &home).output();\n'
            "}\n"
        )
        self.assertEqual(
            len(wp.check_file(Path("tests/t.rs"), "tests/t.rs", bad)),
            1,
        )

        good = (
            "#[test]\n"
            "fn demo() {\n"
            '    let _ = Command::new(BIN).env("HOME", &home).env("USERPROFILE", &home).output();\n'
            "}\n"
        )
        self.assertEqual(wp.check_file(Path("tests/t.rs"), "tests/t.rs", good), [])

        unix_only = (
            "#[cfg(unix)]\n"
            "#[test]\n"
            "fn demo() {\n"
            '    let _ = Command::new(BIN).env("HOME", &home).output();\n'
            "}\n"
        )
        self.assertEqual(wp.check_file(Path("tests/t.rs"), "tests/t.rs", unix_only), [])

    def test_flags_raw_home_and_hardcoded_binary_in_src(self) -> None:
        bad_home = 'fn get() { let _ = std::env::var_os("HOME"); }\n'
        self.assertEqual(len(wp.check_file(Path("src/x.rs"), "src/x.rs", bad_home)), 1)

        good_home = (
            "fn get() {\n"
            '    let _ = if cfg!(windows) { std::env::var_os("USERPROFILE") } else { std::env::var_os("HOME") };\n'
            "}\n"
        )
        self.assertEqual(wp.check_file(Path("src/x.rs"), "src/x.rs", good_home), [])

        bad_bin = 'fn bin(d: &Path) { let _ = d.join("bin").join("agy-fast-mcp"); }\n'
        self.assertEqual(len(wp.check_file(Path("src/x.rs"), "src/x.rs", bad_bin)), 1)

    def test_flags_ungated_posix_shell_command(self) -> None:
        bad = 'fn run() { let _ = Command::new("bash").arg("-c"); }\n'
        self.assertEqual(len(wp.check_file(Path("tests/t.rs"), "tests/t.rs", bad)), 1)

        good = (
            "#[cfg(not(windows))]\n"
            'let mut c = Command::new("sh");\n'
        )
        self.assertEqual(wp.check_file(Path("tests/t.rs"), "tests/t.rs", good), [])

    def test_flags_ungated_posix_file_uri_but_allows_messages_and_cfg(self) -> None:
        bad = 'fn t() { let u = "file:///old/ws"; }\n'
        self.assertEqual(len(wp.check_file(Path("tests/t.rs"), "tests/t.rs", bad)), 1)

        msg = 'fn t() { assert!(ok, "file:/// root must be rejected"); }\n'
        self.assertEqual(wp.check_file(Path("tests/t.rs"), "tests/t.rs", msg), [])

        win_branch = (
            "#[cfg(windows)]\n"
            'let u = "file:///C:/old";\n'
            "#[cfg(not(windows))]\n"
            'let u = "file:///old";\n'
        )
        self.assertEqual(wp.check_file(Path("tests/t.rs"), "tests/t.rs", win_branch), [])


if __name__ == "__main__":
    unittest.main()
