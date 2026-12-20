//! Matches that show only where they are.

use super::{Fitted, Size};

/// The matching lines of one file.
pub(super) struct FileLocations {
    /// The line that names the file, with its leading line break.
    pub(super) header: String,
    pub(super) numbers: Vec<usize>,
}

/// The words before the line numbers of `count` matches.
pub(super) const fn numbers_label(follows_text: bool, count: usize) -> &'static str {
    match (follows_text, count) {
        (false, 1) => ": line ",
        (false, _) => ": lines ",
        (true, 1) => "\n  also on line ",
        (true, _) => "\n  also on lines ",
    }
}

/// The line numbers of the matches that show no text, or nothing when there are none.
pub(super) fn numbers_text(follows_text: bool, numbers: &[usize]) -> String {
    if numbers.is_empty() {
        return String::new();
    }
    let joined = numbers
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    format!("{}{joined}", numbers_label(follows_text, numbers.len()))
}

impl FileLocations {
    pub(super) fn complete(&self) -> String {
        format!("{}{}", self.header, numbers_text(false, &self.numbers))
    }

    fn count(&self) -> String {
        let count = self.numbers.len();
        let unit = if count == 1 { "match" } else { "matches" };
        format!("{}: {count} {unit}", self.header)
    }

    /// As many line numbers as fit into `room` and how many they are.
    fn partial(&self, room: Size) -> Option<(usize, String)> {
        let text = |shown: usize| {
            let numbers = self.numbers.get(..shown).unwrap_or_default();
            format!(
                "{}{} (+{} more)",
                self.header,
                numbers_text(false, numbers),
                self.numbers.len() - shown
            )
        };
        let fitting = longest_fitting(self.numbers.len(), room, text);
        (fitting > 0).then(|| (fitting, text(fitting)))
    }
}

/// The largest number of items below `count` whose text fits into `room`.
pub(super) fn longest_fitting(count: usize, room: Size, text: impl Fn(usize) -> String) -> usize {
    let (mut fitting, mut too_long) = (0, count);
    while fitting + 1 < too_long {
        let middle = usize::midpoint(fitting, too_long);
        if Size::of(&text(middle)).fits(room) {
            fitting = middle;
        } else {
            too_long = middle;
        }
    }
    fitting
}

/// Lists as many files as fit with their match counts. Then it adds line numbers, first to the
/// files that need the least room for them, so that most files are complete.
pub(super) fn fit_locations(
    header: &str,
    files: &[FileLocations],
    is_capped: bool,
    footer: &str,
    budget: Size,
) -> Fitted {
    let total: usize = files.iter().map(|file| file.numbers.len()).sum();
    let notice = |located: usize, listed: usize| {
        let more = if is_capped { "+" } else { "" };
        format!(
            "\n... [truncated: showed {located} of {total}{more} matches across {listed} of {} files; narrow path or glob]",
            files.len()
        )
    };
    let room =
        budget.minus(Size::of(header) + Size::of(&notice(total, files.len())) + Size::of(footer));
    let mut used = Size::default();
    let mut lines: Vec<String> = Vec::new();
    for file in files {
        let line = file.count();
        let grown = used + Size::of(&line);
        if !grown.fits(room) {
            break;
        }
        used = grown;
        lines.push(line);
    }
    let listed = lines.len();

    let mut located = 0;
    let mut by_size: Vec<(&FileLocations, &mut String)> = files.iter().zip(&mut lines).collect();
    by_size.sort_by_key(|(file, _)| file.numbers.len());
    for (file, line) in by_size {
        let others = used.minus(Size::of(line));
        let complete = file.complete();
        let (shown, text) = if (others + Size::of(&complete)).fits(room) {
            (file.numbers.len(), complete)
        } else if let Some(partial) = file.partial(room.minus(others)) {
            partial
        } else {
            continue;
        };
        used = others + Size::of(&text);
        located += shown;
        *line = text;
    }
    Fitted {
        text: format!(
            "{header}{}{}{footer}",
            lines.concat(),
            notice(located, listed)
        ),
        is_complete: false,
    }
}
