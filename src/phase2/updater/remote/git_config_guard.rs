//! Fail-closed allowlist validator for `.git/config` read before invoking `git`.
//!
//! Git reads repository-local `.git/config` even when system/global configs and ambient
//! `GIT_*` variables are disabled. A malicious `.git/config` with `filter.<name>.clean`,
//! `diff.<name>.textconv`, `include.path`, or `core.fsmonitor` can execute arbitrary
//! commands during read-only `git status` probes. Inspecting `.git/config` in pure Rust
//! before spawning `git` ensures only standard, inert clone settings can ever reach `git`.

use std::path::Path;

use crate::phase2::installer::lstat_safe;
use crate::utils::fs_utils::read_regular_file_nofollow_bounded;

const MAX_GIT_CONFIG_BYTES: u64 = 64 * 1024;

/// Returns `true` only when `<dot_git>/config` exists as a regular, user-owned, non-symlink
/// file containing strictly allowlisted, non-executable Git configuration entries and no
/// worktree config or submodule store is present.
pub(super) fn is_safe_git_config(dot_git: &Path) -> bool {
    if lstat_safe(&dot_git.join("config.worktree")).is_some()
        || lstat_safe(&dot_git.join("modules")).is_some()
    {
        return false;
    }
    let config_path = dot_git.join("config");
    let Ok(bytes) = read_regular_file_nofollow_bounded(&config_path, MAX_GIT_CONFIG_BYTES, true)
    else {
        return false;
    };
    is_safe_git_config_bytes(&bytes)
}

fn is_allowed_section(section: &str) -> bool {
    matches!(
        section,
        "core" | "extensions" | "remote" | "branch" | "user" | "init" | "gc" | "pack"
    )
}

fn is_safe_remote_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Git treats `<helper>::<address>` as a remote-helper invocation (`git-remote-<helper>`).
    // Reject any `::` occurring before `://` or `/`.
    let head = trimmed
        .split_once("://")
        .map_or(trimmed, |(scheme, _)| scheme);
    let before_slash = head.split_once('/').map_or(head, |(prefix, _)| prefix);
    !before_slash.contains("::")
}

fn is_allowed_entry(section: &str, key: &str, value: Option<&str>) -> bool {
    match section {
        "core" => match key {
            "repositoryformatversion" => value.is_some_and(|v| matches!(v.trim(), "0" | "1")),
            "filemode" | "bare" | "logallrefupdates" | "ignorecase" | "precomposeunicode"
            | "symlinks" | "autocrlf" | "eol" | "safecrlf" | "longpaths" | "protectntfs"
            | "protecthfs" | "fscache" | "untrackedcache" | "splitindex" | "preloadindex"
            | "commitgraph" | "multipackindex" | "quotepath" | "trustctime" | "checkstat"
            | "hidedotfiles" | "compression" | "loosecompression" | "bigfilethreshold" => true,
            _ => false,
        },
        "extensions" => matches!(key, "objectformat" | "refstorage"),
        "remote" => match key {
            "url" => value.is_some_and(is_safe_remote_url),
            "fetch" | "tagopt" | "prune" | "prunetags" => true,
            _ => false,
        },
        "branch" => matches!(key, "remote" | "merge" | "rebase"),
        "user" => matches!(key, "name" | "email"),
        "init" => key == "defaultbranch",
        "gc" => key == "auto",
        "pack" => matches!(key, "threads" | "windowmemory"),
        _ => false,
    }
}

struct ConfigParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> ConfigParser<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn skip_hws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
    }

    fn skip_comment_to_eol(&mut self) {
        while let Some(b) = self.next() {
            if b == b'\n' {
                break;
            }
        }
    }

    /// Parses `[section]`, `[section.sub]`, or `[section "sub"]` (called after `[` is seen).
    fn parse_section_header(&mut self) -> Option<String> {
        let start = self.pos;
        while self
            .peek()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            self.pos += 1;
        }
        if self.pos == start {
            return None;
        }
        let section = std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()?
            .to_ascii_lowercase();
        match self.peek()? {
            b']' => {
                self.pos += 1;
                Some(section)
            }
            b'.' => {
                // Legacy `[section.subsection]` syntax: allow ASCII alphanumerics, `-`, and `.` up to `]`.
                self.pos += 1;
                let sub_start = self.pos;
                while self
                    .peek()
                    .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
                {
                    self.pos += 1;
                }
                if self.pos == sub_start || self.next() != Some(b']') {
                    return None;
                }
                Some(section)
            }
            b' ' | b'\t' => {
                self.skip_hws();
                if self.next() != Some(b'"') {
                    return None;
                }
                loop {
                    match self.next()? {
                        b'"' => break,
                        b'\\' => {
                            let esc = self.next()?;
                            if esc == b'\n' || esc == b'\r' {
                                return None;
                            }
                        }
                        b'\n' | b'\r' => return None,
                        _ => {}
                    }
                }
                if self.next() != Some(b']') {
                    return None;
                }
                Some(section)
            }
            _ => None,
        }
    }

    /// Parses `key` and optional `= value` (with Git quotes, escapes, and line continuations).
    fn parse_variable(&mut self) -> Option<(String, Option<String>)> {
        let start = self.pos;
        if !self.peek().is_some_and(|b| b.is_ascii_alphabetic()) {
            return None;
        }
        self.pos += 1;
        while self
            .peek()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            self.pos += 1;
        }
        let key = std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()?
            .to_ascii_lowercase();
        self.skip_hws();
        match self.peek() {
            None | Some(b'\n' | b'\r') => {
                if self.peek() == Some(b'\r') {
                    self.pos += 1;
                }
                if self.peek() == Some(b'\n') {
                    self.pos += 1;
                }
                Some((key, None))
            }
            Some(b'#' | b';') => {
                self.skip_comment_to_eol();
                Some((key, None))
            }
            Some(b'=') => {
                self.pos += 1;
                let val = self.parse_value()?;
                Some((key, Some(val)))
            }
            _ => None,
        }
    }

    fn parse_value(&mut self) -> Option<String> {
        self.skip_hws();
        let mut out = Vec::new();
        let mut in_quotes = false;
        let mut trailing_ws = 0usize;
        while let Some(b) = self.next() {
            match b {
                b'\r' => {
                    if self.peek() == Some(b'\n') {
                        self.pos += 1;
                    }
                    if in_quotes {
                        return None;
                    }
                    break;
                }
                b'\n' => {
                    if in_quotes {
                        return None;
                    }
                    break;
                }
                b'#' | b';' if !in_quotes => {
                    self.skip_comment_to_eol();
                    break;
                }
                b'"' => {
                    in_quotes = !in_quotes;
                    trailing_ws = 0;
                }
                b'\\' => {
                    let esc = self.next()?;
                    match esc {
                        b'\n' => {}
                        b'\r' if self.peek() == Some(b'\n') => {
                            self.pos += 1;
                        }
                        b'\\' => {
                            out.push(b'\\');
                            trailing_ws = 0;
                        }
                        b'"' => {
                            out.push(b'"');
                            trailing_ws = 0;
                        }
                        b'n' => {
                            out.push(b'\n');
                            trailing_ws = 0;
                        }
                        b't' => {
                            out.push(b'\t');
                            trailing_ws = 0;
                        }
                        b'b' => {
                            out.push(0x08);
                            trailing_ws = 0;
                        }
                        _ => return None,
                    }
                }
                b' ' | b'\t' if !in_quotes => {
                    out.push(b);
                    trailing_ws += 1;
                }
                _ => {
                    out.push(b);
                    trailing_ws = 0;
                }
            }
        }
        if in_quotes {
            return None;
        }
        if trailing_ws > 0 {
            out.truncate(out.len().saturating_sub(trailing_ws));
        }
        String::from_utf8(out).ok()
    }
}

pub(super) fn is_safe_git_config_bytes(raw: &[u8]) -> bool {
    if raw.contains(&0) {
        return false;
    }
    let Ok(text) = std::str::from_utf8(raw) else {
        return false;
    };
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut parser = ConfigParser::new(stripped.as_bytes());
    let mut current_section: Option<String> = None;
    let mut saw_entry = false;
    while let Some(b) = parser.peek() {
        match b {
            b' ' | b'\t' | b'\r' | b'\n' => {
                parser.pos += 1;
            }
            b'#' | b';' => {
                parser.skip_comment_to_eol();
            }
            b'[' => {
                parser.pos += 1;
                let Some(section) = parser.parse_section_header() else {
                    return false;
                };
                if !is_allowed_section(&section) {
                    return false;
                }
                current_section = Some(section);
            }
            _ => {
                let Some(ref section) = current_section else {
                    return false;
                };
                let Some((key, value)) = parser.parse_variable() else {
                    return false;
                };
                if !is_allowed_entry(section, &key, value.as_deref()) {
                    return false;
                }
                saw_entry = true;
            }
        }
    }
    saw_entry
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{MAX_GIT_CONFIG_BYTES, is_safe_git_config, is_safe_git_config_bytes};

    #[test]
    fn allows_standard_clone_configs_across_platforms() {
        let mac_clone = b"[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tlogallrefupdates = true\n\tignorecase = true\n\tprecomposeunicode = true\n[remote \"origin\"]\n\turl = https://github.com/PyModel/agy-fast-rs.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n[branch \"main\"]\n\tremote = origin\n\tmerge = refs/heads/main\n[user]\n\tname = Test\n\temail = test@example.com\n";
        assert!(is_safe_git_config_bytes(mac_clone));

        let win_clone = b"[core]\r\n\trepositoryformatversion = 0\r\n\tfilemode = false\r\n\tbare = false\r\n\tlogallrefupdates = true\r\n\tsymlinks = false\r\n\tignorecase = true\r\n[remote \"origin\"]\r\n\turl = C:/repo/bare.git\r\n\tfetch = +refs/heads/*:refs/remotes/origin/*\r\n";
        assert!(is_safe_git_config_bytes(win_clone));

        let sha256_clone = b"[core]\n\trepositoryformatversion = 1\n\tbare = false\n[extensions]\n\tobjectFormat = sha256\n\trefStorage = reftable\n";
        assert!(is_safe_git_config_bytes(sha256_clone));

        let legacy_sub = b"[core]\n\tbare = false\n[remote.origin]\n\turl = https://github.com/PyModel/agy-fast-rs.git\n[branch.release-1.0]\n\tremote = origin\n";
        assert!(is_safe_git_config_bytes(legacy_sub));
    }

    #[test]
    fn rejects_filters_includes_hooks_and_dangerous_keys() {
        for bad in [
            &b"[core]\n\tbare = false\n[filter \"evil\"]\n\tclean = sh -c 'touch pwned; cat'\n"[..],
            &b"[core]\n\tbare = false\n[FiLtEr \"evil\"]\n\tprocess = sh -c evil\n"[..],
            &b"[core]\n\tbare = false\n[filter.evil]\n\tclean = cat\n"[..],
            &b"[core]\n\tfsmonitor = sh -c evil\n"[..],
            &b"[core]\n\thooksPath = /tmp/hooks\n"[..],
            &b"[core]\n\tattributesFile = /tmp/attrs\n"[..],
            &b"[core]\n\tsshCommand = evil\n"[..],
            &b"[core]\n\tworktree = ../other\n"[..],
            &b"[core] fsmonitor = true\n"[..],
            &b"[core]\n\tbare = false\n[include]\n\tpath = ../evil.cfg\n"[..],
            &b"[core]\n\tbare = false\n[IncludeIf \"gitdir:./\"]\n\tpath = ../evil.cfg\n"[..],
            &b"[core]\n\tbare = false\n[diff \"x\"]\n\ttextconv = evil\n"[..],
            &b"[core]\n\tbare = false\n[remote \"origin\"]\n\turl = ext::sh -c evil\n"[..],
            &b"[core]\n\tbare = false\n[remote \"origin\"]\n\turl = customhelper::payload\n"[..],
            &b"[core]\n\tbare = false\n[remote \"origin\"]\n\turl = customhelper::https://example.com/repo\n"[..],
            &b"[core]\n\trepositoryformatversion = 1\n[extensions]\n\tpartialClone = origin\n"[..],
            &b"[core]\n\tbare = false\n[remote \"origin\"]\n\tpromisor = true\n"[..],
            &b"[core]\n\tbare = false\n[remote \"origin\"]\n\tpartialclonefilter = blob:none\n"[..],
            &b"[core]\n\trepositoryformatversion = 1\n[extensions]\n\tworktreeConfig = true\n"[..],
            &b"[core]\n\tbare = false\n[submodule \"vendor\"]\n\turl = https://example.com/sub\n"[..],
            &b"[core]\n\tbare = false\n[remote.foo bar]\n\turl = https://example.com/repo\n"[..],
            &b"[core]\n\tbare = false\n[remote.a\"b]\n\turl = https://example.com/repo\n"[..],
            "[core]\n\tbare = false\n[remote.caf\u{00e9}]\n\turl = https://example.com/repo\n"
                .as_bytes(),
            &b""[..],
            &b"[core]\n\tbare = \"unclosed\n"[..],
        ] {
            assert!(
                !is_safe_git_config_bytes(bad),
                "config must be rejected: {}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn rejects_missing_directory_oversized_and_worktree_configs()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let dot_git = tmp.path().join(".git");
        fs::create_dir_all(&dot_git)?;
        assert!(!is_safe_git_config(&dot_git));

        fs::create_dir_all(dot_git.join("config"))?;
        assert!(!is_safe_git_config(&dot_git));
        fs::remove_dir(dot_git.join("config"))?;

        let valid = b"[core]\n\trepositoryformatversion = 0\n\tbare = false\n";
        fs::write(dot_git.join("config"), valid)?;
        assert!(is_safe_git_config(&dot_git));

        let oversized_len = usize::try_from(MAX_GIT_CONFIG_BYTES)?.saturating_add(16);
        let mut oversized = valid.to_vec();
        oversized.resize(oversized_len, b'\n');
        fs::write(dot_git.join("config"), &oversized)?;
        assert!(!is_safe_git_config(&dot_git));

        fs::write(dot_git.join("config"), valid)?;
        fs::write(dot_git.join("config.worktree"), valid)?;
        assert!(!is_safe_git_config(&dot_git));
        fs::remove_file(dot_git.join("config.worktree"))?;

        fs::create_dir_all(dot_git.join("modules"))?;
        assert!(!is_safe_git_config(&dot_git));
        fs::remove_dir(dot_git.join("modules"))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = tmp.path().join("outside-config");
            fs::write(&outside, valid)?;
            fs::remove_file(dot_git.join("config"))?;
            symlink(&outside, dot_git.join("config"))?;
            assert!(!is_safe_git_config(&dot_git));
        }
        Ok(())
    }
}
