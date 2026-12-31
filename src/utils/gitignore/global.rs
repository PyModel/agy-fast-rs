//! The user's global ignore file: `core.excludesFile`, else `$XDG_CONFIG_HOME/git/ignore`.
//!
//! Only the user's own Git configuration is read. The configuration of a repository can come from
//! someone else, so it must not choose a file outside that repository.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use super::{GitignoreRule, IgnoreCache, MAX_IGNORE_FILE_BYTES, is_expired, parse_gitignore_rules};
use crate::utils::fs_utils::{
    FileFingerprint, fingerprint_from_meta, home_dir, read_regular_file_bounded,
};
use crate::utils::workspace_cache::{is_racy_mtime, lock_recover, now_ms_u128};

const MAX_GIT_CONFIG_BYTES: u64 = 256 * 1024;

/// Whether every change of a file changes its fingerprint. Stable Rust does not report the change
/// time of a file on Windows, and a copy over a file can keep its size and all other times. The
/// configuration is a small file, so it is read each time there.
const FINGERPRINT_SHOWS_EVERY_CHANGE: bool = cfg!(unix);

#[derive(Debug, Clone, PartialEq, Eq)]
struct GlobalConfigInputs {
    home: Option<PathBuf>,
    xdg: Option<PathBuf>,
    configs: [Option<PathBuf>; 2],
    fingerprints: [Option<FileFingerprint>; 2],
}

#[derive(Debug, Clone)]
struct CachedGlobalConfig {
    inputs: GlobalConfigInputs,
    configured: Option<String>,
}

static GLOBAL_CONFIG_CACHE: LazyLock<Mutex<Option<CachedGlobalConfig>>> =
    LazyLock::new(|| Mutex::new(None));

fn stat_config_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let meta = std::fs::metadata(path).ok()?;
    meta.is_file().then(|| fingerprint_from_meta(&meta))
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigRead {
    /// The fingerprint is that of the opened file, not of the path.
    Read {
        configured: Option<String>,
        fingerprint: FileFingerprint,
    },
    Missing,
    Failed,
}

fn resolve_configured_excludes_file(
    home: Option<&Path>,
    xdg: Option<&Path>,
    configs: [Option<PathBuf>; 2],
    now_ms: u128,
    cache_slot: &Mutex<Option<CachedGlobalConfig>>,
    mut read_config: impl FnMut(&Path) -> ConfigRead,
) -> Option<String> {
    let fingerprints = [
        configs[0].as_deref().and_then(stat_config_fingerprint),
        configs[1].as_deref().and_then(stat_config_fingerprint),
    ];
    let cacheable = FINGERPRINT_SHOWS_EVERY_CHANGE
        && !fingerprints
            .iter()
            .flatten()
            .any(|&fp| is_racy_mtime(fp, now_ms));
    let inputs = GlobalConfigInputs {
        home: home.map(Path::to_path_buf),
        xdg: xdg.map(Path::to_path_buf),
        configs,
        fingerprints,
    };
    if cacheable {
        let guard = lock_recover(cache_slot);
        if let Some(cached) = guard.as_ref()
            && cached.inputs == inputs
        {
            return cached.configured.clone();
        }
    }
    let mut configured = None;
    // The file can change between the `stat` and the read. Such a result is valid for this call,
    // but the cache must not keep it under the fingerprint of another state.
    let mut matches_key = true;
    for (path, expected) in inputs.configs.iter().zip(&inputs.fingerprints) {
        let Some(path) = path else {
            continue;
        };
        match read_config(path) {
            ConfigRead::Read {
                configured: value,
                fingerprint,
            } => {
                matches_key &= *expected == Some(fingerprint);
                configured = value;
                if configured.is_some() {
                    break;
                }
            }
            ConfigRead::Missing => matches_key &= expected.is_none(),
            ConfigRead::Failed => matches_key = false,
        }
    }
    if cacheable && matches_key {
        *lock_recover(cache_slot) = Some(CachedGlobalConfig {
            inputs,
            configured: configured.clone(),
        });
    }
    configured
}

fn read_gitconfig_excludes_file(path: &Path) -> ConfigRead {
    match read_regular_file_bounded(path, MAX_GIT_CONFIG_BYTES) {
        Ok((bytes, _, meta)) => ConfigRead::Read {
            configured: excludes_file_of(&String::from_utf8_lossy(&bytes)),
            fingerprint: fingerprint_from_meta(&meta),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => ConfigRead::Missing,
        Err(_) => ConfigRead::Failed,
    }
}

fn resolve_global_gitignore_path_from(
    home: Option<&Path>,
    xdg: Option<&Path>,
    configs: [Option<PathBuf>; 2],
    now_ms: u128,
    cache_slot: &Mutex<Option<CachedGlobalConfig>>,
) -> Option<PathBuf> {
    let configured = resolve_configured_excludes_file(
        home,
        xdg,
        configs,
        now_ms,
        cache_slot,
        read_gitconfig_excludes_file,
    );
    let default = xdg.map(|d| d.join("ignore"));
    match configured {
        // As in Git, a set value replaces the default file, also when it is empty or not usable.
        Some(value) => match value.strip_prefix(":(optional)") {
            Some("") => default,
            // Only this form goes back to the default file when its own file is missing.
            Some(optional) => expand_user_path(optional, home).and_then(|path| {
                if matches!(path.try_exists(), Ok(false)) {
                    default
                } else {
                    Some(path)
                }
            }),
            None => expand_user_path(&value, home),
        },
        None => default,
    }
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
    resolve_global_gitignore_path_from(
        home.as_deref(),
        xdg.as_deref(),
        configs,
        now_ms_u128(),
        &GLOBAL_CONFIG_CACHE,
    )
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

    #[test]
    fn global_config_cache_avoids_reread_and_invalidates_on_edit()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::{Duration, SystemTime};

        let tmp = tempfile::tempdir()?;
        let home = tmp.path().to_path_buf();
        let xdg = home.join(".config").join("git");
        let gitconfig = home.join(".gitconfig");
        let ignore_a = home.join(".ignore_a");
        let ignore_b = home.join(".ignore_b");
        let format_gitconfig = |path: &Path| {
            let escaped = path
                .to_string_lossy()
                .replace('\\', "\\\\")
                .replace('"', "\\\"");
            format!("[core]\n\texcludesFile = \"{escaped}\"\n")
        };
        std::fs::write(&ignore_a, "*.tmp\n")?;
        std::fs::write(&ignore_b, "*.bak\n")?;
        std::fs::write(&gitconfig, format_gitconfig(&ignore_a))?;

        // Backdate mtime outside the 250ms racy window so the fingerprint cache activates.
        let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&gitconfig)?
            .set_modified(t1)?;
        let now_ms = 1_700_000_010_000_u128;
        let slot: Mutex<Option<CachedGlobalConfig>> = Mutex::new(None);
        let mut reads = 0usize;

        let read_once = |reads: &mut usize| -> Option<String> {
            resolve_configured_excludes_file(
                Some(&home),
                Some(&xdg),
                [Some(gitconfig.clone()), Some(xdg.join("config"))],
                now_ms,
                &slot,
                |path| {
                    *reads += 1;
                    read_gitconfig_excludes_file(path)
                },
            )
        };

        // First call populates the cache with 1 config read.
        assert_eq!(read_once(&mut reads), Some(ignore_a.display().to_string()));
        assert_eq!(reads, 1);

        // Second call with unchanged metadata hits cache without re-reading `.gitconfig`, where
        // metadata can prove that.
        let per_call = usize::from(!FINGERPRINT_SHOWS_EVERY_CHANGE);
        assert_eq!(read_once(&mut reads), Some(ignore_a.display().to_string()));
        assert_eq!(reads, 1 + per_call);

        // Editing `.gitconfig` invalidates the cache and reflects the new excludesFile.
        std::fs::write(&gitconfig, format_gitconfig(&ignore_b))?;
        let t2 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_005);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&gitconfig)?
            .set_modified(t2)?;
        assert_eq!(read_once(&mut reads), Some(ignore_b.display().to_string()));
        assert_eq!(reads, 2 + per_call);

        // Repeated call after edit hits the refreshed cache.
        assert_eq!(read_once(&mut reads), Some(ignore_b.display().to_string()));
        assert_eq!(reads, 2 + 2 * per_call);

        // Racy mtime (same millisecond as `now_ms`) bypasses the cache so rapid edits are visible.
        let racy_now = 1_700_000_005_000_u128;
        let racy_path = resolve_global_gitignore_path_from(
            Some(&home),
            Some(&xdg),
            [Some(gitconfig.clone()), Some(xdg.join("config"))],
            racy_now,
            &slot,
        );
        assert_eq!(racy_path, Some(ignore_b));

        // Removing `.gitconfig` invalidates the cache and falls back to `$XDG_CONFIG_HOME/git/ignore`.
        std::fs::remove_file(&gitconfig)?;
        let fallback = resolve_global_gitignore_path_from(
            Some(&home),
            Some(&xdg),
            [Some(gitconfig), Some(xdg.join("config"))],
            now_ms,
            &slot,
        );
        assert_eq!(fallback, Some(xdg.join("ignore")));
        Ok(())
    }

    #[test]
    fn global_config_cache_skips_publication_on_transient_read_error()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::{Duration, SystemTime};

        let tmp = tempfile::tempdir()?;
        let home = tmp.path().to_path_buf();
        let xdg = home.join(".config").join("git");
        let gitconfig = home.join(".gitconfig");
        std::fs::write(&gitconfig, "[core]\n\texcludesFile = \"~/.ignore_ok\"\n")?;
        let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&gitconfig)?
            .set_modified(t1)?;
        let now_ms = 1_700_000_010_000_u128;
        let slot: Mutex<Option<CachedGlobalConfig>> = Mutex::new(None);
        let mut reads = 0usize;

        // First call simulates a transient read error (e.g., EMFILE / EACCES) while metadata succeeds.
        let first = resolve_configured_excludes_file(
            Some(&home),
            Some(&xdg),
            [Some(gitconfig.clone()), None],
            now_ms,
            &slot,
            |_path| {
                reads += 1;
                ConfigRead::Failed
            },
        );
        assert_eq!(first, None);
        assert_eq!(reads, 1);

        // Second call with identical metadata MUST retry instead of returning a cached negative result.
        let second = resolve_configured_excludes_file(
            Some(&home),
            Some(&xdg),
            [Some(gitconfig), None],
            now_ms,
            &slot,
            |path| {
                reads += 1;
                read_gitconfig_excludes_file(path)
            },
        );
        assert_eq!(second.as_deref(), Some("~/.ignore_ok"));
        assert_eq!(reads, 2);
        Ok(())
    }

    /// The file changes between the `stat` that keys the cache and the read of its content.
    #[test]
    fn global_config_cache_skips_publication_when_the_file_changes_before_the_read()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::{Duration, SystemTime};

        let tmp = tempfile::tempdir()?;
        let home = tmp.path().to_path_buf();
        let gitconfig = home.join(".gitconfig");
        let aside = home.join("aside");
        let now_ms = 1_700_000_010_000_u128;
        let slot: Mutex<Option<CachedGlobalConfig>> = Mutex::new(None);
        let write_old = |value: &str| -> std::io::Result<()> {
            std::fs::write(&gitconfig, format!("[core]\n\texcludesFile = {value}\n"))?;
            std::fs::OpenOptions::new()
                .write(true)
                .open(&gitconfig)?
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        };
        let resolve = |read: &mut dyn FnMut(&Path) -> ConfigRead| {
            resolve_configured_excludes_file(
                Some(&home),
                None,
                [Some(gitconfig.clone()), None],
                now_ms,
                &slot,
                read,
            )
        };

        // Absent at the `stat`, present for the read, and absent again.
        let mut io = Vec::new();
        let during = resolve(&mut |path| {
            io.push(write_old("~/.created"));
            let read = read_gitconfig_excludes_file(path);
            io.push(std::fs::remove_file(path));
            read
        });
        io.into_iter().collect::<std::io::Result<()>>()?;
        assert_eq!(during.as_deref(), Some("~/.created"));
        assert_eq!(resolve(&mut read_gitconfig_excludes_file), None);

        // Present at the `stat`, absent for the read, and then the same file again.
        *lock_recover(&slot) = None;
        write_old("~/.moved")?;
        let mut io = Vec::new();
        let during = resolve(&mut |path| {
            io.push(std::fs::rename(path, &aside));
            let read = read_gitconfig_excludes_file(path);
            io.push(std::fs::rename(&aside, path));
            read
        });
        io.into_iter().collect::<std::io::Result<()>>()?;
        assert_eq!(during, None);
        assert!(
            lock_recover(&slot).is_none(),
            "a read that does not match its key must not be cached"
        );
        assert_eq!(
            resolve(&mut read_gitconfig_excludes_file).as_deref(),
            Some("~/.moved")
        );
        Ok(())
    }

    /// A copy over the file can keep its size and both times that Windows reports.
    #[test]
    fn global_config_change_with_the_same_size_and_times_is_seen()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;
        use std::time::{Duration, SystemTime};

        let tmp = tempfile::tempdir()?;
        let gitconfig = tmp.path().join(".gitconfig");
        let slot: Mutex<Option<CachedGlobalConfig>> = Mutex::new(None);
        std::fs::write(&gitconfig, "")?;
        for value in ["~/.one", "~/.two", "~/.six"] {
            // Longer than one step of the clock that stamps a change on Linux.
            std::thread::sleep(Duration::from_millis(30));
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&gitconfig)?;
            write!(file, "[core]\n\texcludesFile = {value}\n")?;
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))?;
            drop(file);
            for _ in 0..2 {
                let seen = resolve_configured_excludes_file(
                    Some(tmp.path()),
                    None,
                    [Some(gitconfig.clone()), None],
                    1_700_000_010_000,
                    &slot,
                    read_gitconfig_excludes_file,
                );
                assert_eq!(seen.as_deref(), Some(value));
            }
        }
        Ok(())
    }
}
