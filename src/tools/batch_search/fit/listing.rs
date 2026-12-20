//! The paths that a glob or a file-level content query found.

use indexmap::IndexMap;

use super::locations::longest_fitting;
use super::{Fitted, Size};

/// Above this many paths, a listing names each directory once.
const MAX_FLAT_PATHS: usize = 80;

pub(in super::super) struct ListedPath {
    pub(in super::super) path: String,
    /// Matching lines in the file, for `count` queries.
    pub(in super::super) count: Option<usize>,
}

pub(in super::super) struct PathListing {
    pub(in super::super) header: String,
    pub(in super::super) paths: Vec<ListedPath>,
    /// What `count` counts.
    pub(in super::super) count_unit: &'static str,
    /// The order of the paths carries meaning, so they cannot share a directory.
    pub(in super::super) is_ranked: bool,
    /// The caller set the number of paths, so a long flat listing is wanted.
    pub(in super::super) is_requested: bool,
    /// Notices that follow the paths.
    pub(in super::super) footer: String,
}

/// A listing that is ready to shrink.
pub(in super::super) struct PathSection {
    header: String,
    footer: String,
    total: usize,
    /// The shortest answer that names every path.
    complete: String,
    groups: Vec<Group>,
}

/// The files of one directory, or one path that cannot share its directory.
struct Group {
    prefix: String,
    names: Vec<String>,
}

impl Group {
    /// The directory with its first `shown` files.
    fn text(&self, shown: usize) -> String {
        let (prefix, count) = (&self.prefix, self.names.len());
        if count == 1 || shown == count {
            return format!("{prefix}{}", self.names.join(", "));
        }
        let names = self.names.get(..shown).unwrap_or_default();
        if names.is_empty() {
            return format!("{prefix}{count} files");
        }
        format!("{prefix}{} (+{} more)", names.join(", "), count - shown)
    }

    fn complete(&self) -> String {
        self.text(self.names.len())
    }
}

impl ListedPath {
    fn flat(&self, unit: &str) -> String {
        match self.count {
            Some(count) => format!("{}: {count} {unit}", self.path),
            None => self.path.clone(),
        }
    }
}

impl PathListing {
    /// An answer without paths, only `message`.
    pub(in super::super) fn empty(header: String, message: &str) -> Self {
        Self {
            footer: format!("\n{message}"),
            ..Self::new(header, Vec::new())
        }
    }

    pub(in super::super) fn single(header: String, path: String) -> Self {
        Self::new(header, vec![ListedPath { path, count: None }])
    }

    const fn new(header: String, paths: Vec<ListedPath>) -> Self {
        Self {
            header,
            paths,
            count_unit: "",
            is_ranked: false,
            is_requested: false,
            footer: String::new(),
        }
    }

    fn flat(&self) -> String {
        let mut text = String::new();
        for path in &self.paths {
            text.push('\n');
            text.push_str(&path.flat(self.count_unit));
        }
        text
    }

    fn groups(&self) -> Vec<Group> {
        let mut by_dir: IndexMap<&str, Vec<String>> = IndexMap::new();
        let mut single = Vec::new();
        for listed in &self.paths {
            let split = listed.path.rfind('/').map_or(0, |slash| slash + 1);
            let (dir, name) = listed.path.split_at(split);
            if self.is_ranked || name.contains(',') {
                single.push(Group {
                    prefix: "\n".to_owned(),
                    names: vec![listed.flat(self.count_unit)],
                });
                continue;
            }
            by_dir
                .entry(if dir.is_empty() { "./" } else { dir })
                .or_default()
                .push(match listed.count {
                    Some(count) => format!("{name} ({count})"),
                    None => name.to_owned(),
                });
        }
        by_dir
            .into_iter()
            .map(|(dir, names)| Group {
                prefix: format!("\n{dir}: "),
                names,
            })
            .chain(single)
            .collect()
    }

    /// The text without a limit, and the listing that can shrink it.
    pub(in super::super) fn prepare(self) -> (String, PathSection) {
        let flat = self.flat();
        let groups = self.groups();
        let mut grouped: String = groups.iter().map(Group::complete).collect();
        if self.paths.iter().any(|path| path.count.is_some()) {
            grouped.push_str("\n... [(N) is the number of ");
            grouped.push_str(self.count_unit);
            grouped.push(']');
        }
        let shorter = if grouped.len() < flat.len() {
            grouped
        } else {
            flat.clone()
        };
        let wants_flat = self.paths.len() <= MAX_FLAT_PATHS || self.is_ranked || self.is_requested;
        let wanted = if wants_flat { &flat } else { &shorter };
        let text = format!("{}{wanted}{}", self.header, self.footer);
        let section = PathSection {
            complete: format!("{}{shorter}{}", self.header, self.footer),
            header: self.header,
            footer: self.footer,
            total: self.paths.len(),
            groups,
        };
        (text, section)
    }
}

impl PathSection {
    pub(super) fn complete_size(&self) -> Size {
        Size::of(&self.complete)
    }

    pub(super) fn fit(&self, budget: Size) -> Fitted {
        if self.complete_size().fits(budget) {
            return Fitted {
                text: self.complete.clone(),
                is_complete: true,
            };
        }

        let total = self.total;
        let notice = |shown: usize| {
            format!("\n... [truncated: showed {shown} of {total} files; narrow path or glob]")
        };
        let room = budget
            .minus(Size::of(&self.header) + Size::of(&notice(total)) + Size::of(&self.footer));
        let mut used = Size::default();
        let mut lines: Vec<String> = Vec::new();
        for group in &self.groups {
            let line = group.text(0);
            let grown = used + Size::of(&line);
            if !grown.fits(room) {
                break;
            }
            used = grown;
            lines.push(line);
        }
        // Small directories come first, so that most directories are complete.
        let mut shown = 0;
        let mut by_size: Vec<(&Group, &mut String)> = self.groups.iter().zip(&mut lines).collect();
        by_size.sort_by_key(|(group, _)| group.names.len());
        for (group, line) in by_size {
            let others = used.minus(Size::of(line));
            let count = group.names.len();
            let names = if (others + Size::of(&group.complete())).fits(room) {
                count
            } else {
                longest_fitting(count, room.minus(others), |names| group.text(names))
            };
            *line = group.text(names);
            used = others + Size::of(line);
            shown += names;
        }
        Fitted {
            text: format!(
                "{}{}{}{}",
                self.header,
                lines.concat(),
                notice(shown),
                self.footer
            ),
            is_complete: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(dirs: usize, files: usize, count: Option<usize>) -> PathListing {
        let paths = (0..dirs)
            .flat_map(|dir| {
                (0..files).map(move |file| ListedPath {
                    path: format!("crates/package_{dir}/src/file_{file}.rs"),
                    count,
                })
            })
            .collect();
        PathListing {
            count_unit: "matching lines",
            ..PathListing::new("## Query 1 [glob] **/*.rs".to_owned(), paths)
        }
    }

    #[test]
    fn a_short_listing_has_one_path_per_line() {
        let text = listing(1, 2, Some(3)).prepare().0;
        assert_eq!(
            text,
            "## Query 1 [glob] **/*.rs\n\
             crates/package_0/src/file_0.rs: 3 matching lines\n\
             crates/package_0/src/file_1.rs: 3 matching lines"
        );
    }

    #[test]
    fn a_long_listing_names_each_directory_once() {
        let text = listing(2, 50, None).prepare().0;
        assert_eq!(text.matches("crates/package_1/src/").count(), 1);
        assert_eq!(text.matches("file_").count(), 100);
        assert!(!text.contains("truncated"));
    }

    #[test]
    fn every_budget_is_respected_and_hidden_files_are_counted() {
        for count in [None, Some(7)] {
            let (_, listing) = listing(12, 9, count).prepare();
            for bytes in 200..6_000 {
                let budget = Size {
                    chars: bytes,
                    bytes,
                };
                let fitted = listing.fit(budget);
                assert!(Size::of(&fitted.text).fits(budget), "{}", fitted.text);
                let shown = fitted.text.matches("file_").count();
                if fitted.is_complete {
                    assert_eq!(shown, 108);
                } else {
                    assert!(
                        fitted
                            .text
                            .contains(&format!("[truncated: showed {shown} of 108 files;"))
                    );
                }
            }
        }
    }

    #[test]
    fn a_ranked_listing_keeps_its_order() {
        let mut listing = listing(3, 20, None);
        listing.is_ranked = true;
        listing.paths.reverse();
        let text = listing.prepare().0;
        let first = text.lines().nth(1);
        assert_eq!(first, Some("crates/package_2/src/file_19.rs"));
        assert_eq!(text.lines().count(), 61);
    }
}
