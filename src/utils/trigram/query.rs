//! Conditions on short byte runs that every file matching a search must meet.

use regex_syntax::ParserBuilder;
use regex_syntax::hir::{Class, Hir, HirKind};

use super::{GramFilter, can_check_literal, four_gram, pack_trigram};

/// A necessary condition over ASCII-folded grams. A file that fails it cannot match. A file that
/// meets it may still not match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GramQuery {
    Has(u64),
    All(Vec<Self>),
    Any(Vec<Self>),
}

/// Bounds the strings enumerated for one stretch of a pattern. Past it the stretch is split, which
/// loses the grams across the split and nothing else.
const MAX_STRINGS: usize = 64;
const MAX_STRING_BYTES: usize = 128;
const MAX_CLASS_CHARS: u32 = 16;

/// The strings a subpattern can match, ASCII-folded. Every match contains one of them there.
type Strings = Vec<Vec<u8>>;

impl GramQuery {
    /// Returns `None` when the index cannot check the literal.
    pub(crate) fn literal(needle: &str, case_sensitive: bool) -> Option<Self> {
        if !can_check_literal(needle, case_sensitive) {
            return None;
        }
        all_of(needle.to_ascii_lowercase().as_bytes())
    }

    /// Returns `None` when some match of `pattern` need not contain any particular gram.
    pub(crate) fn regex(pattern: &str, case_sensitive: bool) -> Option<Self> {
        // Decoding replaces invalid bytes with U+FFFD, so that character is not in the file.
        if pattern.contains('\u{FFFD}') {
            return None;
        }
        let hir = ParserBuilder::new()
            .case_insensitive(!case_sensitive)
            .build()
            .parse(pattern)
            .ok()?;
        required(&hir)
    }

    pub(crate) fn admits(&self, filter: &GramFilter) -> bool {
        match self {
            Self::Has(tri) => filter.may_contain(*tri),
            Self::All(parts) => parts.iter().all(|q| q.admits(filter)),
            Self::Any(parts) => parts.iter().any(|q| q.admits(filter)),
        }
    }
}

fn required(hir: &Hir) -> Option<GramQuery> {
    if let Some(strings) = enumerate(hir) {
        return one_of(&strings);
    }
    match hir.kind() {
        HirKind::Capture(group) => required(&group.sub),
        HirKind::Repetition(rep) if rep.min > 0 => required(&rep.sub),
        HirKind::Alternation(branches) => branches
            .iter()
            .map(required)
            .collect::<Option<Vec<_>>>()
            .map(GramQuery::Any),
        HirKind::Concat(parts) => {
            let mut needs = Vec::new();
            let mut run: Strings = vec![Vec::new()];
            for part in parts {
                let Some(next) = enumerate(part) else {
                    needs.extend(one_of(&run));
                    needs.extend(required(part));
                    run = vec![Vec::new()];
                    continue;
                };
                if let Some(joined) = concat(&run, &next) {
                    run = joined;
                } else {
                    needs.extend(one_of(&run));
                    run = next;
                }
            }
            needs.extend(one_of(&run));
            (!needs.is_empty()).then_some(GramQuery::All(needs))
        }
        _ => None,
    }
}

/// The index of a file that holds `ſ` (U+017F) or `K` (U+212A) adds a copy with `s` and `k` in
/// their place. Query text therefore uses `s` and `k` for them, so it fits either copy.
fn fold_text(text: &str) -> Vec<u8> {
    text.replace('\u{017F}', "s")
        .replace('\u{212A}', "k")
        .into_bytes()
        .to_ascii_lowercase()
}

/// Lists everything `hir` can match, or `None` when that is unbounded or too much.
fn enumerate(hir: &Hir) -> Option<Strings> {
    match hir.kind() {
        // Assertions take no space, so the text around them stays adjacent.
        HirKind::Empty | HirKind::Look(_) => Some(vec![Vec::new()]),
        HirKind::Literal(lit) => (lit.0.len() <= MAX_STRING_BYTES).then(|| {
            vec![match std::str::from_utf8(&lit.0) {
                Ok(text) if text.contains(['\u{017F}', '\u{212A}']) => fold_text(text),
                _ => lit.0.to_ascii_lowercase(),
            }]
        }),
        HirKind::Class(Class::Unicode(class)) => {
            let ranges = class.ranges();
            let size: u32 = ranges
                .iter()
                .map(|r| u32::from(r.end()) - u32::from(r.start()) + 1)
                .fold(0, u32::saturating_add);
            if size > MAX_CLASS_CHARS {
                return None;
            }
            let strings: Strings = ranges
                .iter()
                .flat_map(|r| r.start()..=r.end())
                .map(|c| fold_text(c.encode_utf8(&mut [0; 4])))
                .collect();
            (!strings.is_empty()).then(|| distinct(strings))
        }
        HirKind::Class(Class::Bytes(_)) => None,
        HirKind::Capture(group) => enumerate(&group.sub),
        HirKind::Repetition(rep) => {
            let mut strings = enumerate(&rep.sub)?;
            match (rep.min, rep.max) {
                (1, Some(1)) => Some(strings),
                (0, Some(1)) => {
                    strings.push(Vec::new());
                    Some(distinct(strings))
                }
                _ => None,
            }
        }
        HirKind::Concat(parts) => parts.iter().try_fold(vec![Vec::new()], |run, part| {
            concat(&run, &enumerate(part)?)
        }),
        HirKind::Alternation(branches) => {
            let mut all = Strings::new();
            for branch in branches {
                all.extend(enumerate(branch)?);
                if all.len() > MAX_STRINGS {
                    all = distinct(all);
                    if all.len() > MAX_STRINGS {
                        return None;
                    }
                }
            }
            Some(distinct(all))
        }
    }
}

fn concat(heads: &Strings, tails: &Strings) -> Option<Strings> {
    let longest = |set: &Strings| set.iter().map(Vec::len).max().unwrap_or(0);
    if heads.len() * tails.len() > MAX_STRINGS || longest(heads) + longest(tails) > MAX_STRING_BYTES
    {
        return None;
    }
    let joined = heads
        .iter()
        .flat_map(|head| {
            tails
                .iter()
                .map(move |tail| [head.as_slice(), tail].concat())
        })
        .collect();
    Some(distinct(joined))
}

fn distinct(mut strings: Strings) -> Strings {
    strings.sort_unstable();
    strings.dedup();
    strings
}

/// Requires every gram of an ASCII-folded string. Its four-byte grams imply the shorter ones.
fn all_of(string: &[u8]) -> Option<GramQuery> {
    let mut grams: Vec<u64> = match *string {
        [] | [_] | [_, _] => return None,
        [a, b, c] => vec![u64::from(pack_trigram(a, b, c))],
        _ => string
            .windows(4)
            .filter_map(|w| Some(four_gram(u32::from_be_bytes(w.try_into().ok()?))))
            .collect(),
    };
    grams.sort_unstable();
    grams.dedup();
    Some(GramQuery::All(
        grams.into_iter().map(GramQuery::Has).collect(),
    ))
}

/// Requires the grams of at least one string. One string too short to have any voids the rest.
fn one_of(strings: &Strings) -> Option<GramQuery> {
    let mut options: Vec<GramQuery> = strings
        .iter()
        .map(|string| all_of(string))
        .collect::<Option<_>>()?;
    if options.len() == 1 {
        options.pop()
    } else {
        Some(GramQuery::Any(options))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use regex::RegexBuilder;

    use super::*;

    /// `None` when the index cannot check the pattern at all.
    fn admits(pattern: &str, case_sensitive: bool, text: &str) -> Option<bool> {
        let query = GramQuery::regex(pattern, case_sensitive)?;
        Some(GramFilter::of_text(text.as_bytes()).is_none_or(|f| query.admits(&f)))
    }

    #[test]
    fn alternations_groups_and_classes_rule_files_out() {
        let text = "pub fn compute_tax(order: Order) {}";
        for (pattern, expected) in [
            ("compute_tax|missing_word", Some(true)),
            ("missing_one|missing_two", Some(false)),
            (r"(compute|format)_(tax|rate)\(", Some(true)),
            (r"(parse|format)_(tax|rate)\(", Some(false)),
            (r"\bfn\s+compute_\w+", Some(true)),
            (r"\bfn\s+format_\w+", Some(false)),
            (r"orders?: Order", Some(true)),
            (r"invoices?: Invoice", Some(false)),
            (r"Compute[_ ]Tax", Some(true)),
            (r"tax.*Order|tax.*Invoice", Some(true)),
            (r"tip.*Order|tip.*Invoice", Some(false)),
            (r"(?:missing_word)+", Some(false)),
            // Some match of each of these holds no fixed gram.
            ("compute_tax|xy", None),
            (r"\w+", None),
            ("(compute_tax)*", None),
            ("a?b?c?", None),
            ("[a-z]{3}", None),
        ] {
            assert_eq!(admits(pattern, true, text), expected, "{pattern}");
        }
        assert_eq!(admits("COMPUTE_TAX|NOPE_NOPE", false, text), Some(true));
        assert_eq!(admits("COMPUTE_FEE|NOPE_NOPE", false, text), Some(false));
        // A long sensitive word stays one string although each `s` and `k` folds three ways.
        assert!(matches!(
            GramQuery::regex("assesskiosks", false),
            Some(GramQuery::All(_))
        ));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2_000))]

        /// The one property that matters: a filter never hides a file that the regex matches.
        #[test]
        fn prop_a_matching_file_is_never_ruled_out(
            words in prop::collection::vec("[a-cA-C_kKsS\\u{00E9}\\u{00C9}\\u{017F}\\u{212A}]{1,5}", 1..6),
            glue in prop::collection::vec(prop::sample::select(vec![
                "|", "", "?", "+", "*", r"\s*", ".*", r"\b", "[ab]", "(?:ab|ba)", "{0,2}", "{2}", " ",
                "[\u{03A9}\u{212A}\u{00C5}]", "[\u{0178}-\u{017F}]", "[\u{017F}s]", "[\u{2120}-\u{212B}]",
            ]), 6),
            group in any::<bool>(),
            case_sensitive in any::<bool>(),
            pads in prop::collection::vec("[a-cs k\\n\u{017F}\u{212A}\u{00C5}]{0,4}", 6),
            picks in prop::collection::vec(any::<bool>(), 6),
        ) {
            let mut pattern = String::new();
            let mut text = String::new();
            for (i, word) in words.iter().enumerate() {
                pattern += &if group { ["(", word, ")"].concat() } else { word.clone() };
                pattern.push_str(glue.get(i).copied().unwrap_or(""));
                if picks.get(i) == Some(&true) {
                    text.push_str(&word.to_uppercase());
                } else {
                    text.push_str(word);
                }
                text.push_str(pads.get(i).map_or("", String::as_str));
            }
            let Ok(re) = RegexBuilder::new(&pattern).case_insensitive(!case_sensitive).build() else {
                return Ok(());
            };
            if text.lines().any(|line| re.is_match(line)) {
                prop_assert_ne!(
                    admits(&pattern, case_sensitive, &text),
                    Some(false),
                    "{:?} matches {:?}", pattern, text
                );
            }
        }
    }
}
