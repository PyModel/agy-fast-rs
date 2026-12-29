//! Fits the answers of a batch into one reply.
//!
//! Antigravity replaces a reply above its limit with a file path, so the batch has to stay below
//! it. A section gives up detail before it gives up an answer: matches keep their line numbers
//! when their text does not fit, and paths share their directory. Only a reply that still leaves an
//! answer out is marked as truncated and saved to disk in full.

mod blocks;
mod listing;
mod locations;
mod matches;

use std::borrow::Cow;
use std::iter::Sum;
use std::ops::{Add, AddAssign};

use crate::utils::output_filter::{
    TruncateMode, compute_water_fill_budgets, fit_sections_to_byte_budget,
};
use crate::utils::spill::{SpillToolName, reserve_and_commit_spill_async};
use crate::utils::utf16::utf16_len;

pub(super) use blocks::{Block, BlockSection};
pub(super) use listing::{ListedPath, PathListing, PathSection};
pub(super) use matches::{DEFAULT_TEXT_MATCHES, FileLines, MAX_LOCATED_MATCHES, MatchSection};

use super::smart::CustomFitFn;
use super::{ExecutedQuerySection, QueryOutcome};

const SEPARATOR: &str = "\n\n";

/// The length of a text in both units that limit a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Size {
    pub(super) chars: usize,
    pub(super) bytes: usize,
}

impl Size {
    const UNLIMITED: Self = Self {
        chars: usize::MAX,
        bytes: usize::MAX,
    };

    fn of(text: &str) -> Self {
        Self {
            chars: utf16_len(text),
            bytes: text.len(),
        }
    }

    const fn fits(self, budget: Self) -> bool {
        self.chars <= budget.chars && self.bytes <= budget.bytes
    }

    const fn minus(self, other: Self) -> Self {
        Self {
            chars: self.chars.saturating_sub(other.chars),
            bytes: self.bytes.saturating_sub(other.bytes),
        }
    }
}

impl Add for Size {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            chars: self.chars.saturating_add(other.chars),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }
}

impl AddAssign for Size {
    fn add_assign(&mut self, other: Self) {
        *self = *self + other;
    }
}

impl Sum for Size {
    fn sum<I: Iterator<Item = Self>>(sizes: I) -> Self {
        sizes.fold(Self::default(), Add::add)
    }
}

pub(super) struct Fitted {
    pub(super) text: String,
    /// The text holds every answer, possibly in less detail.
    pub(super) is_complete: bool,
}

/// How a section can shrink.
pub(super) enum SectionBody {
    /// Only a cut shortens it.
    Fixed,
    Custom(CustomFitFn),
    Matches(MatchSection),
    Blocks(BlockSection),
    Paths(PathSection),
}

impl ExecutedQuerySection {
    /// The smallest size that keeps every answer, when the section knows it.
    fn complete_size(&self) -> Option<Size> {
        match &self.body {
            SectionBody::Matches(section) => Some(section.complete_size()),
            SectionBody::Blocks(section) => Some(section.complete_size()),
            SectionBody::Paths(listing) => Some(listing.complete_size()),
            SectionBody::Fixed | SectionBody::Custom(_) => None,
        }
    }

    /// The compact target size for a multi-query batch, scaled by `query_count` so no single
    /// verbose query hogs the inline reply budget ahead of sibling queries.
    fn compact_size(&self, query_count: usize) -> Size {
        if query_count <= 1 {
            return Size::of(&self.text);
        }
        let wanted = Size::of(&self.text);
        let scaled = match &self.body {
            SectionBody::Matches(section) => section.compact_size(query_count),
            SectionBody::Blocks(section) => section.compact_size(query_count),
            SectionBody::Paths(listing) => listing.complete_size(),
            SectionBody::Fixed | SectionBody::Custom(_) => wanted,
        };
        Size {
            chars: scaled.chars.min(wanted.chars),
            bytes: scaled.bytes.min(wanted.bytes),
        }
    }

    fn fit(&self, budget: Size, query_count: usize) -> Fitted {
        if Size::of(&self.text).fits(budget) {
            return Fitted {
                text: self.text.clone(),
                is_complete: true,
            };
        }
        match &self.body {
            SectionBody::Matches(section) => section.fit(budget),
            SectionBody::Blocks(section) => section.fit(budget),
            SectionBody::Paths(listing) => listing.fit(budget),
            SectionBody::Custom(fit) => {
                if let Some(fitted) = fit(budget.chars, budget.bytes)
                    && Size::of(&fitted).fits(budget)
                {
                    let is_complete = query_count >= 2 && custom_fit_kept_signal(&fitted);
                    return Fitted {
                        text: fitted,
                        is_complete,
                    };
                }
                Fitted {
                    text: self.text.clone(),
                    is_complete: false,
                }
            }
            SectionBody::Fixed => Fitted {
                text: self.text.clone(),
                is_complete: false,
            },
        }
    }

    /// The section without any limit, for the copy on disk.
    fn full_text(&self) -> Cow<'_, str> {
        match &self.body {
            SectionBody::Matches(section) => Cow::Owned(section.full_text()),
            _ => Cow::Borrowed(&self.text),
        }
    }
}

/// Returns `true` when a `Custom` budgeted renderer (`symbol`, `bm25`, `related`, `impact`)
/// retained substantive items rather than collapsing to an all-omitted or count-only stub.
fn custom_fit_kept_signal(text: &str) -> bool {
    let body_lines: Vec<&str> = text.lines().skip(1).collect();
    let Some(&first) = body_lines.first() else {
        return false;
    };
    // BM25 zero-item fallback: `<header>\n... [N ranked hit(s) omitted]`
    if first.starts_with("... [") && first.contains(" omitted]") {
        return false;
    }
    // `impact` count-only minimal fallbacks omit every file/symbol/caller location
    // (`changed: N file(s), ...` or `impact: sym (path:line) — N direct caller(s), ...`),
    // optionally followed only by `[...]` or `... [...]` disclaimer/truncation notes.
    let non_note_lines = body_lines
        .iter()
        .filter(|line| !line.starts_with("... [") && !line.starts_with('['))
        .count();
    if non_note_lines <= 1 && (first.starts_with("changed: ") || first.starts_with("impact: ")) {
        return false;
    }
    // `related` zero-item fallback: every non-empty bucket only renders `  ... (+N more)`.
    let mut saw_indented_omit = false;
    let mut saw_indented_item = false;
    for line in body_lines {
        if line.starts_with("  ... (+") {
            saw_indented_omit = true;
        } else if line.starts_with("  ") && !line.starts_with("  ... (") {
            saw_indented_item = true;
        }
    }
    !saw_indented_omit || saw_indented_item
}

fn distribute_extra(base: &[usize], target: &[usize], total: usize) -> Vec<usize> {
    let used: usize = base.iter().sum();
    let remaining = total.saturating_sub(used);
    if remaining == 0 {
        return base.to_vec();
    }
    let need: Vec<usize> = target
        .iter()
        .zip(base)
        .map(|(&t, &b)| t.saturating_sub(b))
        .collect();
    base.iter()
        .zip(compute_water_fill_budgets(&need, remaining))
        .map(|(&b, grant)| b + grant)
        .collect()
}

/// Splits `total` between sections across three tiers:
/// 1. When every section can be complete (non-shrinkable/custom sections get full `wanted` and
///    shrinkable sections get their `complete_size`), guarantee zero spill first, then grow toward
///    query-count-scaled `compact` targets and expand into any remaining budget.
/// 2. When non-shrinkable/custom sections exceed Tier 1 but shrinkable complete answers plus a
///    fair share for the rest fit, guarantee those floors, fill `compact` targets first, then
///    expand into remaining budget.
/// 3. When even complete answers overflow `total` (truncation is unavoidable), water-fill against
///    `compact` targets first so focused queries keep high signal without starving siblings, then
///    expand into any leftover budget.
fn allocate_adaptive(
    wanted: &[usize],
    compact: &[usize],
    complete: &[Option<usize>],
    total: usize,
) -> Vec<usize> {
    let complete_floors: Vec<usize> = wanted
        .iter()
        .zip(complete)
        .map(|(&w, c)| c.unwrap_or(w).min(w))
        .collect();
    if complete_floors.iter().sum::<usize>() <= total {
        let mid = distribute_extra(&complete_floors, compact, total);
        return distribute_extra(&mid, wanted, total);
    }

    let fair = total / wanted.len().max(1);
    let floors: Vec<usize> = wanted
        .iter()
        .zip(complete)
        .map(|(&w, c)| c.unwrap_or(fair).min(w))
        .collect();
    if floors.iter().sum::<usize>() <= total {
        let mid = distribute_extra(&floors, compact, total);
        return distribute_extra(&mid, wanted, total);
    }

    let effective_compact: Vec<usize> = compact
        .iter()
        .zip(wanted)
        .map(|(&c, &w)| c.min(w))
        .collect();
    let mid = compute_water_fill_budgets(&effective_compact, total);
    distribute_extra(&mid, wanted, total)
}

#[cfg(test)]
fn allocate(wanted: &[usize], complete: &[Option<usize>], total: usize) -> Vec<usize> {
    allocate_adaptive(wanted, wanted, complete, total)
}

fn fit_sections(sections: &[ExecutedQuerySection], limit: Size) -> Fitted {
    let query_count = sections.len();
    let separators = SEPARATOR.len() * query_count.saturating_sub(1);
    let wanted: Vec<Size> = sections.iter().map(|s| Size::of(&s.text)).collect();
    let compact: Vec<Size> = sections
        .iter()
        .map(|s| s.compact_size(query_count))
        .collect();
    let complete: Vec<Option<Size>> = sections
        .iter()
        .map(ExecutedQuerySection::complete_size)
        .collect();
    let split = |unit: fn(Size) -> usize| {
        allocate_adaptive(
            &wanted.iter().copied().map(unit).collect::<Vec<_>>(),
            &compact.iter().copied().map(unit).collect::<Vec<_>>(),
            &complete
                .iter()
                .map(|size| size.map(unit))
                .collect::<Vec<_>>(),
            unit(limit).saturating_sub(separators),
        )
    };
    let fitted: Vec<Fitted> = sections
        .iter()
        .zip(
            split(|size| size.chars)
                .into_iter()
                .zip(split(|size| size.bytes)),
        )
        .map(|(section, (chars, bytes))| section.fit(Size { chars, bytes }, query_count))
        .collect();
    let texts: Vec<&str> = fitted.iter().map(|section| section.text.as_str()).collect();
    let joined = texts.join(SEPARATOR);
    if Size::of(&joined).fits(limit) {
        return Fitted {
            text: joined,
            is_complete: fitted.iter().all(|section| section.is_complete),
        };
    }
    Fitted {
        text: fit_sections_to_byte_budget(
            &texts,
            limit.chars,
            Some(limit.bytes),
            SEPARATOR,
            TruncateMode::Head,
        ),
        is_complete: false,
    }
}

fn join_texts<'a>(
    sections: &'a [ExecutedQuerySection],
    render: impl Fn(&'a ExecutedQuerySection) -> Cow<'a, str>,
) -> (String, usize) {
    let texts: Vec<_> = sections.iter().map(render).collect();
    let answer_bytes = sections
        .iter()
        .zip(&texts)
        .filter(|(section, _)| section.outcome == QueryOutcome::Answered)
        .map(|(_, text)| text.len())
        .reduce(|total, bytes| total + SEPARATOR.len() + bytes)
        .unwrap_or(0);
    (texts.join(SEPARATOR), answer_bytes)
}

/// Joins the sections within `limit`. Saves the full answer when the reply leaves a part out.
pub(super) async fn render_reply(sections: &[ExecutedQuerySection], limit: Size) -> String {
    let (wanted, answer_bytes) = join_texts(sections, |s| Cow::Borrowed(s.text.as_str()));
    crate::utils::telemetry::record_raw_bytes_at_least(
        u64::try_from(answer_bytes).unwrap_or(u64::MAX),
    );
    if Size::of(&wanted).fits(limit) {
        return wanted;
    }
    let reply = fit_sections(sections, limit);
    if reply.is_complete {
        return reply.text;
    }
    crate::utils::telemetry::record_wire_clamped();

    let (mut full, mut full_answer_bytes) = join_texts(sections, ExecutedQuerySection::full_text);
    if !full.ends_with('\n') {
        // Keep the original spill length when the entire payload is an answer.
        if full_answer_bytes == full.len() {
            full_answer_bytes += 1;
        }
        full.push('\n');
    }
    let separators = SEPARATOR.len() * sections.len().saturating_sub(1);
    let saved = reserve_and_commit_spill_async(
        SpillToolName::BatchSearch,
        full,
        limit.chars,
        limit.bytes,
        limit.chars.saturating_sub(separators),
        limit.bytes.saturating_sub(separators),
        None,
    )
    .await;
    if let Some((chars, bytes, footer)) = saved {
        crate::utils::telemetry::record_answer_bytes(full_answer_bytes);
        let with_footer = format!(
            "{}{footer}",
            fit_sections(sections, limit.minus(Size { chars, bytes })).text
        );
        if Size::of(&with_footer).fits(limit) {
            return with_footer;
        }
    }
    reply.text
}

#[cfg(test)]
mod tests {
    use super::{allocate, allocate_adaptive, custom_fit_kept_signal};

    #[test]
    fn complete_answers_come_before_detail() {
        // The second section needs 700 for its line numbers and gets them before the others grow.
        assert_eq!(
            allocate(&[900, 2_000, 900], &[Some(50), Some(700), Some(50)], 1_000),
            [116, 767, 117]
        );
        // Exact-fit complete answers stay complete with zero spill.
        assert_eq!(
            allocate(&[900, 2_000], &[Some(100), Some(900)], 1_000),
            [100, 900]
        );
        // When complete answers overflow total (spill is guaranteed), water-fill against wanted
        // so smaller queries keep detail instead of being starved to bare line numbers.
        assert_eq!(
            allocate(&[900, 2_000], &[Some(100), Some(1_500)], 1_000),
            [500, 500]
        );
        assert_eq!(
            allocate(
                &[400, 20_000, 600],
                &[Some(120), Some(12_000), Some(150)],
                1_500
            ),
            [400, 550, 550]
        );
        assert_eq!(
            allocate(
                &[400, 20_000, 500],
                &[Some(120), Some(12_000), Some(150)],
                1_500
            ),
            [400, 600, 500]
        );
        // A section that cannot shrink gets a fair share.
        assert_eq!(allocate(&[5_000, 80], &[None, None], 1_000), [920, 80]);
    }

    #[test]
    fn adaptive_allocation_preserves_fixed_and_scales_compact_targets_first() {
        // Fixed/Custom section (700) fits alongside a shrinkable complete section (200) in 1,000.
        assert_eq!(
            allocate_adaptive(&[700, 2_000], &[700, 450], &[None, Some(200)], 1_000),
            [700, 300]
        );
        // Tier 2: shrinkable sections reach scaled compact targets (600) before expanding toward
        // full wanted (3,500), giving custom siblings the remaining room.
        assert_eq!(
            allocate_adaptive(
                &[3_500, 3_500, 2_100, 2_100],
                &[600, 600, 2_100, 2_100],
                &[Some(300), Some(300), None, None],
                5_400
            ),
            [600, 600, 2_100, 2_100]
        );
        // Unused budget after compact targets expands into full wanted.
        assert_eq!(
            allocate_adaptive(
                &[3_500, 3_500, 2_100, 2_100],
                &[600, 600, 2_100, 2_100],
                &[Some(300), Some(300), None, None],
                6_000
            ),
            [900, 900, 2_100, 2_100]
        );
    }

    #[test]
    fn custom_fit_signal_check_distinguishes_results_from_empty_stubs() {
        assert!(custom_fit_kept_signal(
            "## Query 1 [symbol] Foo\n[definitions]\nsrc/a.rs\n  1: struct Foo\n... (+10 more hits)"
        ));
        assert!(custom_fit_kept_signal(
            "## Query 2 [bm25] auth\n1. src/auth.rs:1-5 (score 9.00)\n... (+4 more ranked hit(s))"
        ));
        assert!(!custom_fit_kept_signal(
            "## Query 2 [bm25] auth\n... [10 ranked hit(s) omitted]"
        ));
        assert!(!custom_fit_kept_signal(
            "## Query 3 [related] src/a.rs\nImports:\n  ... (+5 more)\nTests: (none)"
        ));
        assert!(custom_fit_kept_signal(
            "## Query 3 [related] src/a.rs\nImports:\n  src/b.rs\n  ... (+4 more)"
        ));
        assert!(!custom_fit_kept_signal(
            "## Query 4 [impact] @changed\nchanged: 3 file(s), 5 symbol(s), 4 caller(s), 2 test file(s)"
        ));
        assert!(!custom_fit_kept_signal(
            "## Query 4 [impact] @changed\nchanged: 3 file(s), 5 symbol(s), 4 caller(s), 2 test file(s)\n... [call graph incomplete — skipped source files or scan limit reached]"
        ));
        assert!(!custom_fit_kept_signal(
            "## Query 4 [impact] @changed\nchanged: 3 file(s), 5 symbol(s), 4 caller(s), 2 test file(s)\n[impact not assessed for 1 path missing from call graph — README.md]\n[Git diff and graph read separately — concurrent working tree edits may misidentify symbols.]\n[Post-edit graph only — removed symbols and their callers are not assessed.]"
        ));
        assert!(custom_fit_kept_signal(
            "## Query 4 [impact] @changed\nchanged files (1, unstaged):\n  src/a.rs (new:1-5)\ntouched symbols (1):\n  run (fn) src/a.rs:1-10\n[Git diff and graph read separately — concurrent working tree edits may misidentify symbols.]"
        ));
        assert!(!custom_fit_kept_signal(
            "## Query 5 [impact] run\nimpact: run (src/a.rs:10) — 4 direct caller(s), 2 transitive, 3 callee(s), 1 test file(s)"
        ));
        assert!(custom_fit_kept_signal(
            "## Query 5 [impact] run\nimpact: run (fn) src/a.rs:10-20 public\ndiffusion: visited 4, iterations 2, truncated false\ndirect callers (1):\n  caller (fn) src/b.rs:5"
        ));
    }
}
