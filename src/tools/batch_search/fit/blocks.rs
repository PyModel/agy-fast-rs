//! The symbols that enclose the matches of one query.

use indexmap::IndexMap;

use super::locations::{FileLocations, fit_locations, numbers_text};
use super::{Fitted, Size};

/// Target enclosing-block budget shared across queries in a multi-query batch.
const DEFAULT_BATCH_BLOCKS_BUDGET: usize = 12;

pub(in super::super) struct Block {
    pub(in super::super) file: String,
    /// The matching lines in the block.
    pub(in super::super) hits: Vec<usize>,
    pub(in super::super) body: String,
    /// Only the first line of the symbol and its first match.
    pub(in super::super) compact_body: String,
    /// Optional noisy-group divider heading emitted immediately above this file.
    pub(in super::super) group_divider: Option<String>,
}

/// How much of a block an answer shows.
#[derive(Clone, Copy)]
enum Shown {
    Body,
    /// The compact body, and the other matches by line number.
    Compact,
    Numbers,
}

pub(in super::super) struct BlockSection {
    pub(in super::super) header: String,
    pub(in super::super) blocks: Vec<Block>,
    /// The search stopped before it found every match.
    pub(in super::super) is_capped: bool,
    /// The time limit ended the search for symbols.
    pub(in super::super) is_out_of_time: bool,
    /// A fact about the blocks that does not make the answer incomplete.
    pub(in super::super) note: Option<String>,
    /// Warnings that follow the blocks.
    pub(in super::super) footer: String,
}

/// The blocks of one file and the text chosen for each of them.
struct FileBlocks<'a> {
    header: String,
    blocks: Vec<(&'a Block, Shown)>,
}

impl FileBlocks<'_> {
    fn render(&self) -> String {
        let mut text = self.header.clone();
        let mut numbers = Vec::new();
        for &(block, shown) in &self.blocks {
            let (body, listed) = match shown {
                Shown::Body => (Some(&block.body), &[][..]),
                Shown::Compact => (
                    Some(&block.compact_body),
                    block.hits.get(1..).unwrap_or(&[]),
                ),
                Shown::Numbers => (None, &block.hits[..]),
            };
            if let Some(body) = body {
                text.push('\n');
                text.push_str(body);
            }
            numbers.extend(listed);
        }
        let follows_text = text.len() > self.header.len();
        text.push_str(&numbers_text(follows_text, &numbers));
        text
    }
}

impl BlockSection {
    fn files(&self) -> Vec<FileBlocks<'_>> {
        let mut files: IndexMap<&str, FileBlocks<'_>> = IndexMap::new();
        for block in &self.blocks {
            files
                .entry(&block.file)
                .or_insert_with(|| FileBlocks {
                    header: match &block.group_divider {
                        Some(divider) => format!("{divider}\n{}", block.file),
                        None => format!("\n{}", block.file),
                    },
                    blocks: Vec::new(),
                })
                .blocks
                .push((block, Shown::Numbers));
        }
        files.into_values().collect()
    }

    fn notice(&self, shown: usize) -> String {
        let total = self.blocks.len();
        let note = self.note.as_deref().unwrap_or_default();
        if self.is_capped || self.is_out_of_time {
            let more = if self.is_capped { "+" } else { "" };
            let reason = if self.is_out_of_time {
                "; scan budget reached"
            } else {
                ""
            };
            let separator = if note.is_empty() { "" } else { "; " };
            return format!(
                "\n... [truncated: showed {shown} of {total}{more} enclosing blocks{separator}{note}{reason}]"
            );
        }
        match (shown == total, note) {
            (true, "") => String::new(),
            (true, note) => format!("\n... [{note}]"),
            (false, note) => {
                let separator = if note.is_empty() { "" } else { "; " };
                format!(
                    "\n... [{shown} of {total} enclosing blocks shown, the other matches by line number{separator}{note}]"
                )
            }
        }
    }

    /// The answer without a limit.
    pub(in super::super) fn wanted_text(&self) -> String {
        self.fit(Size::UNLIMITED).text
    }

    fn frame_size(&self) -> Size {
        // A shown block can make the notice shorter, but never longer than for the last but one.
        let notice = self.notice(self.blocks.len().saturating_sub(1));
        Size::of(&self.header)
            + Size::of(&notice)
            + Size::of(&self.notice(self.blocks.len())).minus(Size::of(&notice))
            + Size::of(&self.footer)
    }

    /// The size of the answer with line numbers only.
    pub(super) fn complete_size(&self) -> Size {
        let files: Size = self
            .files()
            .iter()
            .map(|file| Size::of(&file.render()))
            .sum();
        self.frame_size() + files
    }

    /// Per-query enclosing-block cap scaled by query count (unlimited for single queries).
    pub(super) fn scaled_max_blocks(query_count: usize) -> usize {
        if query_count <= 1 {
            usize::MAX
        } else {
            DEFAULT_BATCH_BLOCKS_BUDGET.div_ceil(query_count).max(1)
        }
    }

    /// Size of the query-count-scaled compact representation (fewer blocks, all line numbers).
    pub(super) fn compact_size(&self, query_count: usize) -> Size {
        Size::of(
            &self
                .fit_blocks(Self::scaled_max_blocks(query_count), Size::UNLIMITED)
                .text,
        )
    }

    pub(super) fn fit(&self, budget: Size) -> Fitted {
        self.fit_blocks(usize::MAX, budget)
    }

    fn fit_blocks(&self, max_blocks: usize, budget: Size) -> Fitted {
        let mut files = self.files();
        let room = budget.minus(self.frame_size());
        let mut used: Size = files.iter().map(|file| Size::of(&file.render())).sum();
        if !used.fits(room) {
            let files: Vec<FileLocations> = files
                .into_iter()
                .map(|file| FileLocations {
                    header: file.header,
                    numbers: file
                        .blocks
                        .iter()
                        .flat_map(|(block, _)| block.hits.iter().copied())
                        .collect(),
                })
                .collect();
            return fit_locations(&self.header, &files, self.is_capped, &self.footer, budget);
        }

        let mut shown = 0;
        let rounds = files.iter().map(|file| file.blocks.len()).max();
        // One block per file and round, so that a file with many blocks does not hide the others.
        'rounds: for round in 0..rounds.unwrap_or(0) {
            for file in &mut files {
                if shown >= max_blocks {
                    break 'rounds;
                }
                let others = used.minus(Size::of(&file.render()));
                if round >= file.blocks.len() {
                    continue;
                }
                for choice in [Shown::Body, Shown::Compact, Shown::Numbers] {
                    if let Some(slot) = file.blocks.get_mut(round) {
                        slot.1 = choice;
                    }
                    let grown = others + Size::of(&file.render());
                    if grown.fits(room) {
                        used = grown;
                        shown += usize::from(!matches!(choice, Shown::Numbers));
                        break;
                    }
                }
            }
        }
        let body: String = files.iter().map(FileBlocks::render).collect();
        Fitted {
            text: format!("{}{body}{}{}", self.header, self.notice(shown), self.footer),
            is_complete: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(files: usize, blocks: usize) -> BlockSection {
        BlockSection {
            header: "## Query 1 [text] value".to_owned(),
            blocks: (0..files)
                .flat_map(|file| (0..blocks).map(move |block| (file, block * 100 + 10)))
                .map(|(file, line)| Block {
                    file: format!("src/module_{file}.rs"),
                    hits: vec![line, line + 5],
                    body: format!("  [fn f{line}]{}", "\n> hit".repeat(2)),
                    compact_body: format!("  [fn f{line}]\n> hit\n  ..."),
                    group_divider: None,
                })
                .collect(),
            is_capped: false,
            is_out_of_time: false,
            note: None,
            footer: String::new(),
        }
    }

    #[test]
    fn every_match_has_a_block_or_a_line_number() {
        let section = section(5, 6);
        let complete = section.complete_size();
        for bytes in 300..5_000 {
            let budget = Size {
                chars: bytes,
                bytes,
            };
            let fitted = section.fit(budget);
            assert!(Size::of(&fitted.text).fits(budget), "{}", fitted.text);
            assert_eq!(fitted.is_complete, complete.fits(budget));
            if !fitted.is_complete {
                assert!(fitted.text.contains("\n... [truncated: "));
                continue;
            }
            let shown = fitted.text.matches("> hit").count();
            let numbers: usize = fitted
                .text
                .lines()
                .filter_map(|line| line.split_once(" lines "))
                .map(|(_, numbers)| numbers.split(", ").count())
                .sum();
            assert_eq!(shown + numbers, 60, "{}", fitted.text);
        }
    }

    #[test]
    fn without_a_limit_every_block_is_complete() {
        let text = section(2, 3).wanted_text();
        assert_eq!(text.matches("[fn f").count(), 6);
        assert_eq!(text.matches("> hit").count(), 12);
        assert!(!text.contains("..."));
    }

    #[test]
    fn scaled_max_blocks_preserves_single_query_and_shrinks_batches() {
        let s = section(3, 5);
        assert_eq!(BlockSection::scaled_max_blocks(1), usize::MAX);
        assert_eq!(BlockSection::scaled_max_blocks(4), 3);
        assert_eq!(BlockSection::scaled_max_blocks(6), 2);
        assert_eq!(BlockSection::scaled_max_blocks(12), 1);
        assert!(s.compact_size(6).bytes < Size::of(&s.wanted_text()).bytes);
    }
}
