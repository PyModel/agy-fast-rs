//! The matches of one content query, with text where it fits and line numbers everywhere else.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::super::content::{FileMatches, format_matched_file_header};
use super::super::format::{MAX_SEARCH_LINE_CHARS, format_line_snippet};
use super::locations::{FileLocations, fit_locations, numbers_label};
use super::{Fitted, Size};

/// How many matches show their text when the caller sets no `maxResults`.
pub(in super::super) const DEFAULT_TEXT_MATCHES: usize = 40;
/// Minimum per-query match-text target when scaling a multi-query batch.
const MIN_BATCH_TEXT_MATCHES: usize = 3;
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
    number_label: String,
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
    /// Total duplicates collapsed onto canonical matches in this file.
    collapsed_similar: usize,
    /// Match line numbers in this file that were collapsed into another canonical match.
    /// Treated as contiguous distance-bridging anchors for surviving context lines without
    /// rendering the collapsed match lines themselves.
    collapsed_match_lines: BTreeSet<usize>,
}

impl FileLines {
    pub(in super::super) fn new(file: &FileMatches) -> Self {
        Self::from_prepared(
            file,
            &HashMap::new(),
            &HashMap::new(),
            BTreeSet::new(),
            None,
        )
    }

    pub(in super::super) fn from_prepared(
        file: &FileMatches,
        line_notes: &HashMap<usize, String>,
        line_similar_counts: &HashMap<usize, usize>,
        collapsed_match_lines: BTreeSet<usize>,
        group_divider: Option<String>,
    ) -> Self {
        let mut matches = Vec::new();
        let mut contexts = BTreeMap::new();
        let mut collapsed_similar = 0usize;
        for line in &file.lines {
            let mark = if line.is_match { ':' } else { '-' };
            let suffix = if line.is_match {
                line_notes.get(&line.line_number).map_or("", String::as_str)
            } else {
                ""
            };
            let similar = if line.is_match {
                line_similar_counts
                    .get(&line.line_number)
                    .copied()
                    .unwrap_or(0)
            } else {
                0
            };
            collapsed_similar = collapsed_similar.saturating_add(similar);
            let number_label = if similar > 0 {
                format!("{} (+{similar} similar)", line.line_number)
            } else {
                line.line_number.to_string()
            };
            let rendered = Line {
                number: line.line_number,
                number_label,
                text: format!(
                    "\n  {}{mark} {}{suffix}",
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
            total += line.number_label.len() + ", ".len();
            number_sizes.push(total);
        }
        number_sizes.reverse();
        let header = match group_divider {
            Some(divider) => format!("{divider}\n{}", format_matched_file_header(file)),
            None => format!("\n{}", format_matched_file_header(file)),
        };
        Self {
            header,
            matches,
            contexts,
            text_sizes,
            number_sizes,
            collapsed_similar,
            collapsed_match_lines,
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

    /// Formatted line labels from match `texts` on (preserving `(+N similar)` notes).
    fn rendered_numbers_text(&self, texts: usize) -> String {
        let remaining = self.matches.get(texts..).unwrap_or_default();
        if remaining.is_empty() {
            return String::new();
        }
        let joined = remaining
            .iter()
            .map(|line| line.number_label.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        format!("{}{joined}", numbers_label(texts > 0, remaining.len()))
    }
}

/// What a rendering shows of one file.
struct Pick<'a> {
    file: &'a FileLines,
    texts: usize,
    admitted_matches: HashSet<usize>,
    contexts: BTreeSet<usize>,
    can_grow: bool,
}

impl Pick<'_> {
    /// Context lines that become contiguously anchored when admitting `self.file.matches[self.texts]`.
    ///
    /// Any newly anchored context line must lie within `1..=context_lines` of the newly admitted
    /// match with an unbroken chain of already-shown lines, collapsed dedup anchors, or new context
    /// lines in between, so scanning outward from that match alone is `O(context_lines)` per step.
    fn collect_new_context(&self, next_texts: usize, context_lines: usize) -> (Vec<usize>, Size) {
        if context_lines == 0 {
            return (Vec::new(), Size::default());
        }
        let Some(new_match) = self.file.matches.get(next_texts.saturating_sub(1)) else {
            return (Vec::new(), Size::default());
        };
        let mut added = Vec::new();
        let mut added_size = Size::default();
        for backward in [true, false] {
            for distance in 1..=context_lines {
                let Some(number) = (if backward {
                    new_match.number.checked_sub(distance)
                } else {
                    new_match.number.checked_add(distance)
                }) else {
                    break;
                };
                if self.contexts.contains(&number)
                    || self.admitted_matches.contains(&number)
                    || self.file.collapsed_match_lines.contains(&number)
                {
                    continue;
                }
                if let Some(line) = self.file.contexts.get(&number) {
                    added.push(number);
                    added_size += Size::of(&line.text);
                } else {
                    break;
                }
            }
        }
        (added, added_size)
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
        text.push_str(&self.file.rendered_numbers_text(self.texts));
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

    /// Per-query match-text target scaled dynamically by query count while preserving
    /// single-query behavior.
    pub(super) fn scaled_max_text(&self, query_count: usize) -> usize {
        if query_count <= 1 {
            return self.max_text;
        }
        let batch_cap = DEFAULT_TEXT_MATCHES
            .div_ceil(query_count)
            .max(MIN_BATCH_TEXT_MATCHES);
        self.max_text.min(batch_cap)
    }

    /// Size of the query-count-scaled compact representation (fewer match texts, all locations).
    pub(super) fn compact_size(&self, query_count: usize) -> Size {
        Size::of(
            &self
                .fit_texts(self.scaled_max_text(query_count), Size::UNLIMITED)
                .text,
        )
    }

    /// The size of everything but the files, with the longest notice that can follow them.
    fn frame_size(&self) -> Size {
        // The number of shown matches can have as many digits as the total.
        let digits = self.total_matches().to_string().len();
        Size::of(&self.header)
            + Size::of(&self.notice(0))
            + Size::of(&self.footer)
            + Size {
                chars: digits,
                bytes: digits,
            }
    }

    fn notice(&self, texts: usize) -> String {
        let total = self.total_matches();
        let mut notice = String::new();
        if texts < total {
            notice = format!(
                "\n... [{texts} of {total} matches shown with text, the others by line number]"
            );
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
                .map(|file| {
                    let header = if file.collapsed_similar > 0 {
                        format!("{} (+{} similar)", file.header, file.collapsed_similar)
                    } else {
                        file.header.clone()
                    };
                    FileLocations {
                        header,
                        numbers: file.matches.iter().map(|line| line.number).collect(),
                    }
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
                admitted_matches: HashSet::new(),
                contexts: BTreeSet::new(),
                can_grow: !file.matches.is_empty(),
            })
            .collect();
        let mut texts = 0;
        // One match per file and round, so that a file with many matches does not hide the others.
        // Admit each match atomically with its contiguous context lines so context is never cut
        // after match text exhausts the budget.
        while texts < max_text && picks.iter().any(|pick| pick.can_grow) {
            for pick in picks.iter_mut().filter(|pick| pick.can_grow) {
                if texts == max_text {
                    pick.can_grow = false;
                    continue;
                }
                let next_texts = pick.texts + 1;
                let base_grown =
                    used.minus(pick.file.size(pick.texts)) + pick.file.size(next_texts);
                let (new_contexts, ctx_size) =
                    pick.collect_new_context(next_texts, self.context_lines);
                let grown = base_grown + ctx_size;
                if !grown.fits(room) {
                    pick.can_grow = false;
                    continue;
                }
                used = grown;
                texts += 1;
                if let Some(admitted) = pick.file.matches.get(pick.texts) {
                    pick.admitted_matches.insert(admitted.number);
                }
                pick.texts = next_texts;
                pick.contexts.extend(new_contexts);
                pick.can_grow = pick.texts < pick.file.matches.len();
            }
        }

        let body: String = picks.iter().map(Pick::render).collect();
        Fitted {
            text: format!("{}{body}{}{}", self.header, self.notice(texts), self.footer),
            is_complete: true,
        }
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
                is_generated_header: false,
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

    #[test]
    fn collapsed_similar_counts_survive_tight_budget_fallback() {
        let file = FileMatches {
            file: "src/app.rs".to_owned(),
            lines: vec![
                SearchLine {
                    line_number: 10,
                    text: "let alpha = build_item(1);".to_owned(),
                    is_match: true,
                    match_start: Some(0),
                    match_end: None,
                },
                SearchLine {
                    line_number: 20,
                    text: "let beta = build_item(2);".to_owned(),
                    is_match: true,
                    match_start: Some(0),
                    match_end: None,
                },
            ],
            count: None,
            encoding: None,
            is_generated_header: false,
        };
        let file2 = FileMatches {
            file: "src/second_module_with_long_name.rs".to_owned(),
            lines: (1..=10)
                .map(|ln| SearchLine {
                    line_number: ln * 10,
                    text: format!("let other_{ln} = build_item({ln});"),
                    is_match: true,
                    match_start: Some(0),
                    match_end: None,
                })
                .collect(),
            count: None,
            encoding: None,
            is_generated_header: false,
        };
        let mut notes = HashMap::new();
        notes.insert(20, "\n    + 2 similar: src/b.rs:5, src/c.rs:9".to_owned());
        let mut similar = HashMap::new();
        similar.insert(20, 2);
        let section = MatchSection {
            header: "## Query 1 [text] build_item".to_owned(),
            files: vec![
                FileLines::from_prepared(&file, &notes, &similar, BTreeSet::new(), None),
                FileLines::new(&file2),
            ],
            is_capped: false,
            context_lines: 0,
            max_text: 1,
            footer: "\n... [dedup: collapsed 2 near-duplicate match(es)]".to_owned(),
        };
        let wanted = section.wanted_text();
        assert!(wanted.contains("20 (+2 similar)"), "{wanted}");
        // Tight budget below `complete_size` triggers `fit_locations` fallback while keeping
        // room to list the file header (`src/app.rs (+2 similar)`) and dedup footer.
        let tight_budget = section.complete_size().bytes.saturating_sub(15);
        let tight = section.fit(Size {
            chars: tight_budget,
            bytes: tight_budget,
        });
        assert!(!tight.is_complete, "{}", tight.text);
        assert!(tight.text.len() <= tight_budget, "{}", tight.text);
        assert!(tight.text.contains("(+2 similar)"), "{}", tight.text);
        assert!(
            tight
                .text
                .contains("dedup: collapsed 2 near-duplicate match(es)"),
            "{}",
            tight.text
        );
    }

    #[test]
    fn scaled_max_text_preserves_single_query_and_scales_batches() {
        let mut s = section(2, 30, 0);
        assert_eq!(s.scaled_max_text(1), DEFAULT_TEXT_MATCHES);
        assert_eq!(s.scaled_max_text(4), 10);
        assert_eq!(s.scaled_max_text(8), 5);
        assert_eq!(s.scaled_max_text(10), 4);
        assert_eq!(s.scaled_max_text(20), MIN_BATCH_TEXT_MATCHES);
        assert!(s.compact_size(8).bytes < Size::of(&s.wanted_text()).bytes);
        s.max_text = 2;
        assert_eq!(s.scaled_max_text(8), 2);
    }

    #[test]
    fn large_context_full_text_scales_linearly_and_bridges_collapsed_anchors() {
        // 500 spaced matches with context_lines = 20 exercises `full_text` without quadratic rescan.
        let mut lines = Vec::new();
        for index in 0..500usize {
            let center = 50 + index * 50;
            for line_no in (center - 20)..=(center + 20) {
                let is_match = line_no == center;
                lines.push(SearchLine {
                    line_number: line_no,
                    text: format!("let v_{line_no} = 1;"),
                    is_match,
                    match_start: is_match.then_some(4),
                    match_end: is_match.then_some(5),
                });
            }
        }
        let wide = MatchSection {
            header: "## Query 1 [text] v_".to_owned(),
            files: vec![FileLines::new(&FileMatches {
                file: "src/wide.rs".to_owned(),
                lines,
                count: None,
                encoding: None,
                is_generated_header: false,
            })],
            is_capped: false,
            context_lines: 20,
            max_text: 40,
            footer: String::new(),
        };
        let full = wide.full_text();
        assert!(full.contains("  30- let v_30 = 1;"));
        assert!(full.contains("  50: let v_50 = 1;"));
        assert!(full.contains("  25020- let v_25020 = 1;"));

        // Contiguous anchor bridging through a collapsed dedup line still anchors context beyond it.
        let bridged = FileLines::from_prepared(
            &FileMatches {
                file: "src/bridge.rs".to_owned(),
                lines: vec![
                    SearchLine {
                        line_number: 10,
                        text: "hit_a".to_owned(),
                        is_match: true,
                        match_start: Some(0),
                        match_end: Some(5),
                    },
                    SearchLine {
                        line_number: 12,
                        text: "ctx_after_collapsed".to_owned(),
                        is_match: false,
                        match_start: None,
                        match_end: None,
                    },
                ],
                count: None,
                encoding: None,
                is_generated_header: false,
            },
            &HashMap::new(),
            &HashMap::new(),
            BTreeSet::from([11usize]),
            None,
        );
        let bridged_section = MatchSection {
            header: "## Query 1".to_owned(),
            files: vec![bridged],
            is_capped: false,
            context_lines: 2,
            max_text: 10,
            footer: String::new(),
        };
        let rendered = bridged_section.full_text();
        assert!(rendered.contains("  10: hit_a"));
        assert!(rendered.contains("  12- ctx_after_collapsed"));
    }
}
