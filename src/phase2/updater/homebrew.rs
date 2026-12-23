//! Finds the version that Homebrew has installed.
//!
//! `brew upgrade` replaces its own copy only. Homebrew runs formula hooks in a sandbox with a
//! temporary home directory, so the formula cannot update the plugin, and the plugin must notice
//! the newer copy itself.

use std::fs;
use std::path::{Path, PathBuf};

use super::checksum::{compare_semver, parse_semver};
use super::get_env;
use super::types::EnvMap;

const FORMULA: &str = "agy-fast-rs";
const PROGRAM: &str = "bin/agy-fast-mcp";
const STANDARD_PREFIXES: [&str; 3] = ["/opt/homebrew", "/usr/local", "/home/linuxbrew/.linuxbrew"];

/// The release that Homebrew has linked, as `X.Y.Z`.
///
/// This is only a reason to look for an update. The updater still downloads and verifies the
/// release itself, so a wrong answer here cannot install anything.
pub(super) fn installed_version(env: &EnvMap) -> Option<String> {
    // Graphical hosts start hooks without the variables of the shell.
    let custom = get_env(env, "HOMEBREW_PREFIX")
        .map(|raw| PathBuf::from(raw.trim()))
        .filter(|prefix| prefix.is_absolute());
    let prefixes = custom.map_or_else(
        || STANDARD_PREFIXES.iter().map(PathBuf::from).collect(),
        |prefix| vec![prefix],
    );
    prefixes
        .iter()
        .filter_map(|prefix| linked_version(prefix))
        .max_by(|a, b| compare_semver(a, b))
}

/// Homebrew links `opt/<formula>` to `Cellar/<formula>/<version>`.
fn linked_version(prefix: &Path) -> Option<String> {
    let keg = fs::canonicalize(prefix.join("opt").join(FORMULA)).ok()?;
    if keg.parent()?.file_name()? != FORMULA || !keg.join(PROGRAM).is_file() {
        return None;
    }
    release_of_keg(keg.file_name()?.to_str()?)
}

/// `0.9.3_1` is a rebuild of the release `0.9.3`. A `HEAD-…` build has no release.
fn release_of_keg(name: &str) -> Option<String> {
    let release = match name.split_once('_') {
        Some((release, revision)) => {
            revision.parse::<u32>().ok()?;
            release
        }
        None => name,
    };
    let (major, minor, patch) = parse_semver(release)?;
    (format!("{major}.{minor}.{patch}") == release).then(|| release.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_release_kegs_have_a_version() {
        for (name, expect) in [
            ("0.9.3", Some("0.9.3")),
            ("0.9.3_1", Some("0.9.3")),
            ("10.20.30_12", Some("10.20.30")),
            ("HEAD-62350ed", None),
            ("0.9.3-rc.1", None),
            ("0.9.3_", None),
            ("0.9.3_x", None),
            ("v0.9.3", None),
            ("0.9", None),
            ("", None),
        ] {
            assert_eq!(release_of_keg(name).as_deref(), expect, "{name}");
        }
    }
}
