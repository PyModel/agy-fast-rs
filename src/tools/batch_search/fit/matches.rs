//! The matches of one content query, with text where it fits and line numbers everywhere else.

use std::collections::{BTreeMap, BTreeSet};

use super::super::content::{FileMatches, format_matched_file_header};
use super::super::format::{MAX_SEARCH_LINE_CHARS, format_line_snippet};
use super::locations::{FileLocations, fit_locations, numbers_label, numbers_text};
use super::{Fitted, Size};

/// How many matches show their text when the caller sets no `maxResults`.
pub(in super::super) const DEFAULT_TEXT_MATCHES: usize = 40;
/// How many matches a search locates when the caller sets no `maxResults`. A reply has no room to
/// locate many more.
pub(in super::super) const MAX_LOCATED_MATCHES: usize = 500;

pub(in super::super) struct MatchSection {
    pub(in super::super) header: String,
    pub(in super::super) files: Vec<FileLines>,
    /// The search stopped before it found every match.
    pub(in super::super) is_capped: bool,
    pub(in super::super) context_lines: usize,
    pub(in super::super) max_text: usize,
    /// Warnings that follow the matches.
    pub(in super::super) footer: String,
}

struct Line {
    number: usize,
    text: String,
}

/// The matches of one file with every size that choosing their detail needs.
pub(in super::super) struct FileLines {
    header: String,
    matches: Vec<Line>,
    contexts: BTreeMap<usize, Line>,
    /// `text_sizes[k]` is the size of the first `k` matches with text.
    text_sizes: Vec<Size>,
    /// `number_sizes[k]` is the size of the line numbers from match `k` on.
    number_sizes: Vec<usize>,
}

impl FileLines {
    pub(in super::super) fn new(file: &FileMatches) -> Self {
        let mut matches = Vec::new();
        let mut contexts = BTreeMap::new();
        for line in &file.lines {
            let mark = if line.is_match { ':' } else { '-' };
            let rendered = Line {
                number: line.line_number,
                text: format!(
                    "\n  {}{mark} {}",
                    line.line_number,
                    format_line_snippet(line, MAX_SEARCH_LINE_CHARS)
                ),
            };
            if line.is_match {
                matches.push(rendered);
            } else {
                contexts.insert(line.line_number, rendered);
            }
        }
        let mut text_sizes = vec![Size::default()];
        let mut total = Size::default();
        for line in &matches {
            total += Size::of(&line.text);
            text_sizes.push(total);
        }
        let mut number_sizes = vec![0];
        let mut total = 0;
        for line in matches.iter().rev() {
            total += line.number.to_string().len() + ", ".len();
            number_sizes.push(total);
        }
        number_sizes.reverse();
        Self {
            header: format!("\n{}", format_matched_file_header(file)),
            matches,
            contexts,
            text_sizes,
            number_sizes,
        }
    }

    /// The size with text for the first `texts` matches and line numbers for the others.
    fn size(&self, texts: usize) -> Size {
        let numbers = self.number_sizes.get(texts).map_or(0, |&size| {
            if size == 0 {
                0
            } else {
                size - ", ".len() + numbers_label(texts > 0, self.matches.len() - texts).len()
            }
        });
        Size::of(&self.header)
            + self.text_sizes.get(texts).copied().unwrap_or_default()
            + Size {
                chars: numbers,
                bytes: numbers,
            }
    }

    /// The line numbers from match `texts` on.
    fn numbers(&self, texts: usize) -> Vec<usize> {
        self.matches
            .iter()
            .skip(texts)
            .map(|line| line.number)
            .collect()
    }
}

/// What a rendering shows of one file.
struct Pick<'a> {
    file: &'a FileLines,
    texts: usize,
    contexts: BTreeSet<usize>,
    can_grow: bool,
}

impl Pick<'_> {
    fn shows(&self, number: usize) -> bool {
        self.contexts.contains(&number)
            || self
                .file
                .matches
                .iter()
                .take(self.texts)
                .any(|line| line.number == number)
    }

    fn render(&self) -> String {
        let mut lines: Vec<&Line> = self.file.matches.iter().take(self.texts).collect();
        lines.extend(
            self.contexts
                .iter()
                .filter_map(|number| self.file.contexts.get(number)),
        );
        lines.sort_by_key(|line| line.number);
        let mut text = self.file.header.clone();
        text.extend(lines.iter().map(|line| line.text.as_str()));
        text.push_str(&numbers_text(
            self.texts > 0,
            &self.file.numbers(self.texts),
        ));
        text
    }
}

impl MatchSection {
    /// The answer with text for `max_text` matches and no other limit.
    pub(in super::super) fn wanted_text(&self) -> String {
        self.fit(Size::UNLIMITED).text
    }

    /// The answer with text for every match.
    pub(super) fn full_text(&self) -> String {
        self.fit_texts(self.total_matches(), Size::UNLIMITED).text
    }

    fn total_matches(&self) -> usize {
        self.files.iter().map(|file| file.matches.len()).sum()
    }

    /// The size of the answer with line numbers only.
    pub(super) fn complete_size(&self) -> Size {
        self.frame_size() + self.files.iter().map(|file| file.size(0)).sum::<Size>()
    }

    /// The size of everything but the files, with the longest notice that can follow them.
    fn frame_size(&self) -> Size {
        // The number of shown matches can have as many digits as the total.
        let digits = self.total_matches().to_string().len();
        Size::of(&self.header)
            + Size::of(&self.notice(0, self.context_lines > 0))
            + Size::of(&self.footer)
            + Size {
                chars: digits,
                bytes: digits,
            }
    }

    fn notice(&self, texts: usize, is_context_cut: bool) -> String {
        let total = self.total_matches();
        let mut notice = String::new();
        if texts < total {
            notice = format!(
                "\n... [{texts} of {total} matches shown with text, the others by line number]"
            );
        }
        if is_context_cut {
            notice.push_str("\n... [truncated: omitted context lines]");
        }
        if self.is_capped {
            notice = format!("{notice}\n... [truncated at {total} matches]");
        }
        notice
    }

    pub(super) fn fit(&self, budget: Size) -> Fitted {
        self.fit_texts(self.max_text, budget)
    }

    fn fit_texts(&self, max_text: usize, budget: Size) -> Fitted {
        let room = budget.minus(self.frame_size());
        let mut used: Size = self.files.iter().map(|file| file.size(0)).sum();
        if !used.fits(room) {
            let files: Vec<FileLocations> = self
                .files
                .iter()
                .map(|file| FileLocations {
                    header: file.header.clone(),
                    numbers: file.numbers(0),
                })
                .collect();
            return fit_locations(&self.header, &files, self.is_capped, &self.footer, budget);
        }

        let mut picks: Vec<Pick<'_>> = self
            .files
            .iter()
            .map(|file| Pick {
                file,
                texts: 0,
                contexts: BTreeSet::new(),
                can_grow: !file.matches.is_empty(),
            })
            .collect();
        let mut texts = 0;
        // One match per file and round, so that a file with many matches does not hide the others.
        while texts < max_text && picks.iter().any(|pick| pick.can_grow) {
            for pick in picks.iter_mut().filter(|pick| pick.can_grow) {
                let grown = used.minus(pick.file.size(pick.texts)) + pick.file.size(pick.texts + 1);
                if texts == max_text || !grown.fits(room) {
                    pick.can_grow = false;
                    continue;
                }
                used = grown;
                texts += 1;
                pick.texts += 1;
                pick.can_grow = pick.texts < pick.file.matches.len();
            }
        }
        let is_context_cut = self.add_context(&mut picks, used, room);

        let body: String = picks.iter().map(Pick::render).collect();
        Fitted {
            text: format!(
                "{}{body}{}{}",
                self.header,
                self.notice(texts, is_context_cut),
                self.footer
            ),
            is_complete: !is_context_cut,
        }
    }

    /// Adds context lines from the nearest outwards. Returns whether one did not fit.
    fn add_context(&self, picks: &mut [Pick<'_>], mut used: Size, room: Size) -> bool {
        let mut is_cut = false;
        for distance in 1..=self.context_lines {
            for pick in picks.iter_mut() {
                let file = pick.file;
                for matched in file.matches.iter().take(pick.texts) {
                    let before = matched.number.checked_sub(distance);
                    let candidates = [
                        before.map(|number| (number, number + 1)),
                        Some((matched.number + distance, matched.number + distance - 1)),
                    ];
                    for (number, neighbor) in candidates.into_iter().flatten() {
                        let Some(line) = file.contexts.get(&number) else {
                            continue;
                        };
                        if pick.contexts.contains(&number) || !pick.shows(neighbor) {
                            continue;
                        }
                        let grown = used + Size::of(&line.text);
                        if grown.fits(room) {
                            used = grown;
                            pick.contexts.insert(number);
                        } else {
                            is_cut = true;
                        }
                    }
                }
            }
        }
        is_cut
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::content::SearchLine;
    use super::*;

    fn section(files: usize, matches: usize, context_lines: usize) -> MatchSection {
        let line = |number: usize, is_match: bool| SearchLine {
            line_number: number,
            text: format!("let value_{number} = compute(é);"),
            is_match,
            match_start: is_match.then_some(4),
            match_end: is_match.then_some(9),
        };
        let files = (0..files)
            .map(|file| FileMatches {
                file: format!("src/module_{file}.rs"),
                lines: (0..matches)
                    .flat_map(|index| {
                        let number = 10 + index * 10;
                        (number - context_lines..=number + context_lines)
                            .map(move |at| line(at, at == number))
                    })
                    .collect(),
                count: None,
                encoding: None,
            })
            .map(|file| FileLines::new(&file))
            .collect();
        MatchSection {
            header: "## Query 1 [text] value".to_owned(),
            files,
            is_capped: false,
            context_lines,
            max_text: DEFAULT_TEXT_MATCHES,
            footer: String::new(),
        }
    }

    /// Every match location that `text` shows, as `(file, line)`.
    fn locations(text: &str) -> BTreeSet<(String, usize)> {
        let mut found = BTreeSet::new();
        let mut file = String::new();
        let mut add = |file: &str, numbers: &str| {
            for number in numbers.split(", ") {
                found.extend(number.parse().ok().map(|number| (file.to_owned(), number)));
            }
        };
        for line in text.lines().skip(1) {
            if let Some((_, numbers)) = line.split_once("also on line") {
                add(&file, numbers.trim_start_matches('s').trim());
            } else if let Some(shown) = line.strip_prefix("  ") {
                add(&file, shown.split(':').next().unwrap_or_default());
            } else if let Some((name, numbers)) = line.split_once(": line") {
                add(name, numbers.trim_start_matches('s').trim());
            } else {
                line.clone_into(&mut file);
            }
        }
        found
    }

    #[test]
    fn small_answers_keep_the_plain_format() {
        assert_eq!(
            section(2, 2, 1).wanted_text(),
            "## Query 1 [text] value\n\
             src/module_0.rs\n  \
             9- let value_9 = compute(é);\n  \
             10: let value_10 = compute(é);\n  \
             11- let value_11 = compute(é);\n  \
             19- let value_19 = compute(é);\n  \
             20: let value_20 = compute(é);\n  \
             21- let value_21 = compute(é);\n\
             src/module_1.rs\n  \
             9- let value_9 = compute(é);\n  \
             10: let value_10 = compute(é);\n  \
             11- let value_11 = compute(é);\n  \
             19- let value_19 = compute(é);\n  \
             20: let value_20 = compute(é);\n  \
             21- let value_21 = compute(é);"
        );
        let full = section(4, 30, 2).full_text();
        assert_eq!(full.matches("let value_").count(), 4 * 30 * 5);
        assert!(!full.contains("..."));
    }

    #[test]
    fn every_budget_is_respected_and_a_complete_answer_has_every_location() {
        for (files, matches, context_lines) in [(1, 1, 0), (3, 30, 0), (60, 4, 0), (5, 6, 3)] {
            let section = section(files, matches, context_lines);
            let complete = section.complete_size();
            let mut texts = 0;
            for budget in (200..12_000).step_by(37) {
                let budget = Size {
                    chars: budget,
                    bytes: budget,
                };
                let fitted = section.fit(budget);
                assert!(Size::of(&fitted.text).fits(budget), "{}", fitted.text);
                if fitted.is_complete {
                    assert_eq!(locations(&fitted.text).len(), files * matches);
                    let shown = fitted.text.matches("let value_").count();
                    assert!(shown >= texts, "a larger budget shows at least as much");
                    texts = shown;
                } else {
                    assert!(fitted.text.contains("\n... [truncated: "));
                    assert!(
                        context_lines > 0 || !complete.fits(budget),
                        "{budget:?} has room for every location"
                    );
                }
            }
            assert!(texts > 0);
        }
    }

    #[test]
    fn text_goes_to_every_file_before_one_file_gets_more() {
        let mut section = section(3, 30, 0);
        section.max_text = 7;
        let text = section.wanted_text();
        assert_eq!(text.matches("let value_").count(), 7);
        for file in 0..3 {
            assert!(text.contains(&format!("src/module_{file}.rs\n  10: let value_10")));
        }
        assert!(
            text.ends_with("\n... [7 of 90 matches shown with text, the others by line number]")
        );
    }
}
