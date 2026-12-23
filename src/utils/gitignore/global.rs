//! The user's global ignore file: `core.excludesFile`, else `$XDG_CONFIG_HOME/git/ignore`.
//!
//! Only the user's own Git configuration is read. The configuration of a repository can come from
//! someone else, so it must not choose a file outside that repository.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use super::{GitignoreRule, IgnoreCache, MAX_IGNORE_FILE_BYTES, is_expired, parse_gitignore_rules};
use crate::utils::fs_utils::{home_dir, read_regular_file_bounded};

const MAX_GIT_CONFIG_BYTES: u64 = 256 * 1024;

/// A relative home directory would let the workspace choose the configuration.
fn absolute_home() -> Option<PathBuf> {
    home_dir().filter(|home| home.is_absolute())
}

fn xdg_git_dir() -> Option<PathBuf> {
    // A relative path would depend on the workspace.
    match std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        Some(xdg) if xdg.is_absolute() => Some(xdg),
        _ => absolute_home().map(|h| h.join(".config")),
    }
    .map(|dir| dir.join("git"))
}

/// The value after `=`, without quotes, escapes and a trailing comment. A backslash at the end of a
/// line continues the value on the next one.
fn config_value<'a>(first: &'a str, lines: &mut impl Iterator<Item = &'a str>) -> String {
    // Git trims only these characters, and not every Unicode space.
    let is_space = |ch: char| matches!(ch, ' ' | '\t' | '\r' | '\n');
    let mut out = String::new();
    let mut quoted = false;
    // Length up to the last character that is quoted or not a space.
    let mut keep = 0;
    let mut chars = first.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => quoted = !quoted,
            '#' | ';' if !quoted => break,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('b') => out.push('\u{8}'),
                Some(escaped) => out.push(escaped),
                None => {
                    // Git keeps the spaces before this backslash.
                    keep = out.len();
                    chars = lines.next().unwrap_or_default().chars();
                    continue;
                }
            },
            _ if is_space(ch) && !quoted && out.is_empty() => {}
            _ => out.push(ch),
        }
        if quoted || !is_space(ch) {
            keep = out.len();
        }
    }
    out.truncate(keep);
    out
}

/// The name of a section and the text after its `]`. A quoted subsection can hold a `]`.
fn split_header(line: &str) -> Option<(&str, &str)> {
    let header = line.strip_prefix('[')?;
    let (mut quoted, mut escaped) = (false, false);
    let end = header.find(|ch: char| {
        if escaped {
            escaped = false;
            return false;
        }
        match ch {
            '"' => quoted = !quoted,
            '\\' => escaped = quoted,
            _ => {}
        }
        ch == ']' && !quoted
    })?;
    Some((header.get(..end)?, header.get(end + 1..)?))
}

/// The last `core.excludesFile` of a Git configuration text.
fn excludes_file_of(config: &str) -> Option<String> {
    let mut in_core = false;
    let mut found = None;
    let mut lines = config.trim_start_matches('\u{feff}').lines();
    while let Some(line) = lines.next() {
        let mut rest = line.trim_start();
        // Of two headers on one line, the last one counts.
        while rest.starts_with('[') {
            let (name, after) = split_header(rest).unwrap_or_default();
            in_core = name.trim().eq_ignore_ascii_case("core");
            rest = after.trim_start();
        }
        let Some((key, value)) = rest.split_once('=') else {
            continue;
        };
        if key.starts_with(['#', ';']) {
            continue;
        }
        let value = config_value(value, &mut lines);
        if in_core && key.trim().eq_ignore_ascii_case("excludesfile") {
            found = Some(value);
        }
    }
    found
}

/// `~/x` is in the home directory. A relative path has no fixed base here, so it is not used.
fn expand_user_path(value: &str, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        // An absolute rest, as in `~//x` or `~/C:/x`, would replace the home directory.
        let rest = rest.trim_start_matches(std::path::is_separator);
        return home
            .map(|h| h.join(rest))
            .filter(|p| home.is_some_and(|h| p.starts_with(h)));
    }
    Some(PathBuf::from(value)).filter(|p| p.is_absolute())
}

fn resolve_global_gitignore_path() -> Option<PathBuf> {
    let home = absolute_home();
    let xdg = xdg_git_dir();
    // `~/.gitconfig` wins, because Git reads it last.
    let configs = match std::env::var_os("GIT_CONFIG_GLOBAL") {
        // Git then reads this file only.
        Some(only) => [Some(PathBuf::from(only)).filter(|p| p.is_absolute()), None],
        None => [
            home.as_ref().map(|h| h.join(".gitconfig")),
            xdg.as_ref().map(|d| d.join("config")),
        ],
    };
    let configured = configs.into_iter().flatten().find_map(|path| {
        let (bytes, _, _) = read_regular_file_bounded(&path, MAX_GIT_CONFIG_BYTES).ok()?;
        excludes_file_of(&String::from_utf8_lossy(&bytes))
    });
    let default = xdg.map(|d| d.join("ignore"));
    match configured {
        // As in Git, a set value replaces the default file, also when it is empty or not usable.
        Some(value) => match value.strip_prefix(":(optional)") {
            Some("") => default,
            // Only this form goes back to the default file when its own file is missing.
            Some(optional) => expand_user_path(optional, home.as_deref()).and_then(|path| {
                if matches!(path.try_exists(), Ok(false)) {
                    default
                } else {
                    Some(path)
                }
            }),
            None => expand_user_path(&value, home.as_deref()),
        },
        None => default,
    }
}

pub(super) fn load_global_gitignore_rules_sync(
    cache: Option<&IgnoreCache>,
    deadline: Option<Instant>,
) -> Vec<GitignoreRule> {
    if is_expired(deadline) {
        return Vec::new();
    }
    let Some(path) = resolve_global_gitignore_path() else {
        return Vec::new();
    };
    let key = format!("{}\0__global__\00", path.display());
    if let Some(c) = cache
        && let Some(hit) = c.get(&key)
    {
        return hit.to_vec();
    }
    // Git follows a link here, and dotfile managers link this file.
    let mut rules = match read_regular_file_bounded(&path, MAX_IGNORE_FILE_BYTES) {
        Ok((bytes, _, _)) => parse_gitignore_rules(&String::from_utf8_lossy(&bytes), "", 0),
        Err(_) => Vec::new(),
    };
    for rule in &mut rules {
        rule.base_dir_depth = 0;
    }
    if let Some(c) = cache {
        c.insert(key, Arc::from(rules.clone()));
    }
    rules
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_file_is_read_like_git_reads_it() {
        let of = |text: &str| excludes_file_of(text);
        assert_eq!(
            of("[core]\n\texcludesFile = ~/.gitignore_global\n").as_deref(),
            Some("~/.gitignore_global")
        );
        assert_eq!(of("[CORE]\nEXCLUDESFILE=/a # note").as_deref(), Some("/a"));
        assert_eq!(
            of("[core] excludesfile = \"/a b/#x\" ; note").as_deref(),
            Some("/a b/#x")
        );
        assert_eq!(
            of("[core]\nexcludesfile = \"C:\\\\Users\\\\x\\\\ignore\"").as_deref(),
            Some("C:\\Users\\x\\ignore")
        );
        assert_eq!(
            of("[core]\nexcludesfile = /a\n[user]\nexcludesfile = /b\n[core]\nexcludesfile = /c")
                .as_deref(),
            Some("/c"),
            "the last value of the section counts"
        );
        assert_eq!(of("[core \"x\"]\nexcludesfile = /a"), None);
        assert_eq!(of("[core][user]\nexcludesfile = /a"), None);
        for headers in ["[user][core]", "[user] [core] ", "[a \"]\\\"]\"][core]"] {
            assert_eq!(
                of(&format!("{headers}excludesfile = /a")).as_deref(),
                Some("/a"),
                "{headers}"
            );
        }
        assert_eq!(of("[core\nexcludesfile = /a"), None);
        assert_eq!(of("[core]\n# excludesfile = /a\npager = less"), None);
        assert_eq!(of("[core]\nexcludesfile =").as_deref(), Some(""));
        assert_eq!(
            of("[core]\nexcludesfile = \"/a\\tb\\bc\"").as_deref(),
            Some("/a\tb\u{8}c")
        );
        for eol in ["\n", "\r\n"] {
            assert_eq!(
                of(&format!(
                    "[core]{eol}excludesFile = ~/git/\\{eol}ignore{eol}"
                ))
                .as_deref(),
                Some("~/git/ignore"),
                "a continued line"
            );
        }
        // Each expected value is the output of `git config` 2.98.
        for (text, expected) in [
            ("\\\n    /tmp/ignore", "/tmp/ignore"),
            ("\\\n  \\\n \t /tmp/ig\\\n  nore", "/tmp/ig  nore"),
            ("\"\\\n  /a\"", "  /a"),
            ("\"\" \\\n  /a", "/a"),
            ("/a \\\n  \\\n  b \\\n\n", "/a     b "),
            ("\\t /a", "\t /a"),
            ("\\\n\u{a0}/a", "\u{a0}/a"),
            ("\u{b}/a\u{c}", "\u{b}/a\u{c}"),
        ] {
            let config = format!("[core]\nexcludesfile = {text}");
            assert_eq!(of(&config).as_deref(), Some(expected), "{config}");
        }
        assert_eq!(
            of("[core]\n# x = \\\nexcludesfile = /a\n").as_deref(),
            Some("/a"),
            "a comment does not continue"
        );
        assert_eq!(of("[core]\nexcludesfile = /a\\").as_deref(), Some("/a"));
        let long = format!(
            "[alias]\nx = !{}y\n[core]\nexcludesfile = /a\n",
            "z\\\n".repeat(60_000)
        );
        let started = Instant::now();
        assert_eq!(of(&long).as_deref(), Some("/a"));
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
    }

    #[test]
    fn only_home_and_absolute_paths_are_used() {
        let home = Path::new("/home/u");
        assert_eq!(
            expand_user_path("~/.ignore", Some(home)),
            Some(home.join(".ignore"))
        );
        assert_eq!(
            expand_user_path("~///.ignore", Some(home)),
            Some(home.join(".ignore"))
        );
        assert_eq!(expand_user_path("~/.ignore", None), None);
        assert_eq!(expand_user_path("sub/ignore", Some(home)), None);
        assert_eq!(expand_user_path("~other/ignore", Some(home)), None);
    }
}
