use std::collections::HashSet;

use serde_json::{Map, Value};

use super::manifests::RootManifestMeta;
use super::{
    MAX_ENV_ANCHOR_CHARS, WORD_JEST_RE, WORD_MOCHA_RE, WORD_NODE_TEST_EXPLICIT_RE, WORD_PYTEST_RE,
    WORD_SCRIPTS_TEST_RE, WORD_VITEST_RE, slice_safe_chars, utf16_len,
};

pub(super) struct SubprojectEnvCue {
    pub(super) name: String,
    pub(super) managers: Vec<&'static str>,
    pub(super) test_runners: Vec<&'static str>,
    pub(super) pkg_type: Option<&'static str>,
}

/// True when `raw` defines a TOML table header for `section` (e.g. `[test]`, `["test"]`,
/// `['test']`, or `[test.coverage]`).
pub(super) fn has_toml_section(raw: &str, section: &str) -> bool {
    raw.trim_start_matches('\u{feff}').lines().any(|line| {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix('[') else {
            return false;
        };
        let rest = rest.strip_prefix('[').unwrap_or(rest).trim_start();
        let after = if let Some(quoted) = rest.strip_prefix('"') {
            quoted
                .strip_prefix(section)
                .and_then(|s| s.strip_prefix('"'))
        } else if let Some(quoted) = rest.strip_prefix('\'') {
            quoted
                .strip_prefix(section)
                .and_then(|s| s.strip_prefix('\''))
        } else {
            rest.strip_prefix(section)
        };
        let Some(after) = after else {
            return false;
        };
        let after = after.trim_start();
        after.starts_with(']') || after.starts_with('.')
    })
}

fn is_shell_env_assignment(token: &str) -> bool {
    let Some((key, _)) = token.split_once('=') else {
        return false;
    };
    let mut bytes = key.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn split_shell_segments(cmd: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let bytes = cmd.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => {
                in_single = true;
                i += 1;
            }
            b'"' => {
                in_double = true;
                i += 1;
            }
            b'\\' if i + 1 < bytes.len() => i += 2,
            b';' | b'\n' | b'|' | b'&' => {
                segments.push(&cmd[start..i]);
                if (b == b'|' || b == b'&') && bytes.get(i + 1) == Some(&b) {
                    i += 2;
                } else {
                    i += 1;
                }
                start = i;
            }
            _ => i += 1,
        }
    }
    if start <= cmd.len() {
        segments.push(&cmd[start..]);
    }
    segments
}

fn split_command_tokens(segment: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = segment.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '\\'
                && let Some(&next) = chars.peek()
                && matches!(next, '"' | '\\')
            {
                let _ = chars.next();
                current.push(next);
            } else if ch == '"' {
                in_double = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// True when any command in a shell script line executes `bun` (or `bun.exe`) in command position.
pub(super) fn invokes_bun_command(test_cmd: &str) -> bool {
    for segment in split_shell_segments(test_cmd) {
        let tokens = split_command_tokens(segment);
        let mut idx = 0usize;
        while let Some(tok) = tokens.get(idx) {
            if is_shell_env_assignment(tok) {
                idx += 1;
                continue;
            }
            let base = tok.rsplit(['/', '\\']).next().unwrap_or(tok.as_str());
            if matches!(
                base.to_ascii_lowercase().as_str(),
                "env" | "cross-env" | "exec" | "time" | "command" | "nohup"
            ) {
                idx += 1;
                while let Some(flag) = tokens.get(idx) {
                    if flag == "--" {
                        idx += 1;
                        break;
                    }
                    if flag.starts_with('-') {
                        // `env -u VAR` takes a value token; stop skipping once a non-flag appears.
                        idx += if flag == "-u" || flag == "--unset" {
                            2
                        } else {
                            1
                        };
                    } else {
                        break;
                    }
                }
                continue;
            }
            if base.eq_ignore_ascii_case("bun") || base.eq_ignore_ascii_case("bun.exe") {
                return true;
            }
            break;
        }
    }
    false
}

pub(super) fn detect_pkg_test_runner(pkg: &Map<String, Value>) -> Option<&'static str> {
    if let Some(test_cmd) = pkg
        .get("scripts")
        .and_then(Value::as_object)
        .and_then(|s| s.get("test"))
        .and_then(Value::as_str)
    {
        if WORD_VITEST_RE
            .as_ref()
            .is_some_and(|r| r.is_match(test_cmd))
        {
            return Some("vitest");
        }
        if WORD_JEST_RE.as_ref().is_some_and(|r| r.is_match(test_cmd)) {
            return Some("jest");
        }
        if WORD_MOCHA_RE.as_ref().is_some_and(|r| r.is_match(test_cmd)) {
            return Some("mocha");
        }
        if WORD_NODE_TEST_EXPLICIT_RE
            .as_ref()
            .is_some_and(|r| r.is_match(test_cmd))
        {
            return Some("node:test");
        }
        if WORD_PYTEST_RE
            .as_ref()
            .is_some_and(|r| r.is_match(test_cmd))
        {
            return Some("pytest");
        }
        if invokes_bun_command(test_cmd) {
            return Some("bun");
        }
        if WORD_SCRIPTS_TEST_RE
            .as_ref()
            .is_some_and(|r| r.is_match(test_cmd))
        {
            return Some("node:test");
        }
    }
    let has_dep = |name: &str| -> bool {
        ["devDependencies", "dependencies"].iter().any(|bag| {
            pkg.get(*bag)
                .and_then(Value::as_object)
                .is_some_and(|obj| obj.contains_key(name))
        })
    };
    if has_dep("vitest") {
        Some("vitest")
    } else if has_dep("jest") {
        Some("jest")
    } else if has_dep("mocha") {
        Some("mocha")
    } else {
        None
    }
}

pub(super) fn detect_package_managers(known_files: Option<&HashSet<String>>) -> Vec<&'static str> {
    let Some(files) = known_files else {
        return Vec::new();
    };
    let mut managers = Vec::new();
    if files.contains("pnpm-lock.yaml") {
        managers.push("pnpm");
    } else if files.contains("bun.lockb") || files.contains("bun.lock") {
        managers.push("bun");
    } else if files.contains("yarn.lock") {
        managers.push("yarn");
    } else if files.contains("package-lock.json") {
        managers.push("npm");
    }
    if files.contains("uv.lock") {
        managers.push("uv");
    } else if files.contains("poetry.lock") {
        managers.push("poetry");
    }
    managers
}

pub(super) fn detect_test_runners_from_files(
    known_files: Option<&HashSet<String>>,
    meta: &RootManifestMeta,
) -> Vec<&'static str> {
    let mut runners: Vec<&'static str> = Vec::new();
    let mut add = |r: &'static str| {
        if !runners.contains(&r) {
            runners.push(r);
        }
    };
    if let Some(r) = meta.pkg_test_runner {
        add(r);
    }
    if let Some(files) = known_files {
        if [
            "vitest.config.ts",
            "vitest.config.mts",
            "vitest.config.js",
            "vitest.config.mjs",
        ]
        .iter()
        .any(|f| files.contains(*f))
        {
            add("vitest");
        }
        if [
            "jest.config.ts",
            "jest.config.js",
            "jest.config.mjs",
            "jest.config.cjs",
        ]
        .iter()
        .any(|f| files.contains(*f))
        {
            add("jest");
        }
        if files.contains("pytest.ini") {
            add("pytest");
        }
    }
    if meta.pyproject_has_pytest {
        add("pytest");
    }
    if runners.is_empty() && meta.bunfig_has_test {
        runners.push("bun");
    }
    runners
}

pub(super) fn format_env_anchor(
    root_known_files: Option<&HashSet<String>>,
    root_meta: &RootManifestMeta,
    sub_cues: &[SubprojectEnvCue],
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let managers = detect_package_managers(root_known_files);
    if !managers.is_empty() {
        parts.push(managers.join(", "));
    }
    if let Some(pt) = root_meta.pkg_type {
        parts.push(pt.to_owned());
    }
    let test_runners = detect_test_runners_from_files(root_known_files, root_meta);
    if !test_runners.is_empty() {
        parts.push(format!("test: {}", test_runners.join(", ")));
    }

    let mut sub_parts: Vec<String> = Vec::new();
    if managers.is_empty() || test_runners.is_empty() {
        for cue in sub_cues {
            let mut tokens: Vec<&str> = Vec::new();
            for &m in &cue.managers {
                if !tokens.contains(&m) {
                    tokens.push(m);
                }
            }
            for &t in &cue.test_runners {
                if !tokens.contains(&t) {
                    tokens.push(t);
                }
            }
            if tokens.is_empty()
                && let Some(pt) = cue.pkg_type
            {
                tokens.push(pt);
            }
            if !tokens.is_empty() {
                let shown: Vec<&str> = tokens.into_iter().take(2).collect();
                sub_parts.push(format!("{}({})", cue.name, shown.join(", ")));
            }
            if sub_parts.len() >= 3 {
                break;
            }
        }
    }

    if parts.is_empty() && sub_parts.is_empty() {
        return None;
    }

    let mut line = "Env: ".to_owned();
    let mut count = 0usize;
    let mut try_append = |seg: &str| -> bool {
        let candidate = if count == 0 {
            format!("{line}{seg}")
        } else {
            format!("{line} | {seg}")
        };
        if utf16_len(&candidate) <= MAX_ENV_ANCHOR_CHARS {
            line = candidate;
            count += 1;
            true
        } else {
            false
        }
    };

    for p in &parts {
        let _ = try_append(p);
    }
    for sp in &sub_parts {
        let _ = try_append(sp);
    }
    if count > 0 {
        Some(slice_safe_chars(&line, MAX_ENV_ANCHOR_CHARS).to_owned())
    } else {
        None
    }
}
