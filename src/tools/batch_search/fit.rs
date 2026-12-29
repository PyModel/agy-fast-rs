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

    fn fit(&self, budget: Size) -> Fitted {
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
            SectionBody::Custom(fit) => Fitted {
                text: fit(budget.chars, budget.bytes).unwrap_or_else(|| self.text.clone()),
                is_complete: false,
            },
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

/// Splits `total` between sections. When every section's complete answer fits, each section first
/// gets what its complete answer needs and any remaining budget goes to the sections that want to
/// show more. When even the complete answers overflow `total` (so truncation and disk spill are
/// unavoidable), water-fill directly against `wanted` so smaller queries keep their match text
/// snippets instead of being starved to bare line numbers by an overflowing sibling.
fn allocate(wanted: &[usize], complete: &[Option<usize>], total: usize) -> Vec<usize> {
    let fair = total / wanted.len().max(1);
    let floors: Vec<usize> = wanted
        .iter()
        .zip(complete)
        .map(|(&wanted, complete)| complete.unwrap_or(fair).min(wanted))
        .collect();
    let needed: usize = floors.iter().sum();
    if needed > total {
        return compute_water_fill_budgets(wanted, total);
    }
    let extra: Vec<usize> = wanted
        .iter()
        .zip(&floors)
        .map(|(wanted, floor)| wanted - floor)
        .collect();
    floors
        .iter()
        .zip(compute_water_fill_budgets(&extra, total - needed))
        .map(|(floor, extra)| floor + extra)
        .collect()
}

fn fit_sections(sections: &[ExecutedQuerySection], limit: Size) -> Fitted {
    let separators = SEPARATOR.len() * sections.len().saturating_sub(1);
    let wanted: Vec<Size> = sections.iter().map(|s| Size::of(&s.text)).collect();
    let complete: Vec<Option<Size>> = sections
        .iter()
        .map(ExecutedQuerySection::complete_size)
        .collect();
    let split = |unit: fn(Size) -> usize| {
        allocate(
            &wanted.iter().copied().map(unit).collect::<Vec<_>>(),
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
        .map(|(section, (chars, bytes))| section.fit(Size { chars, bytes }))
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
    use super::allocate;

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
}
