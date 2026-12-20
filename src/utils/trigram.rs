//! ASCII-folded three- and four-byte grams that rule files out of `batch_search`. Exact scans
//! verify every candidate.

use std::time::SystemTime;

use memchr::memmem;

mod filter;
mod query;
pub use filter::WorkspaceTrigramIndex;
pub(crate) use filter::{GramFilter, IndexedContents, IndexedFile};
pub(crate) use query::GramQuery;

/// Identifies one version of a file's contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileStamp {
    identity: crate::utils::fs_utils::FileFingerprint,
    /// Whether any later write must change the identity.
    settled: bool,
}

impl FileStamp {
    pub(crate) fn read(path: &std::path::Path) -> Option<Self> {
        let now = SystemTime::now();
        Self::from_metadata(&path.metadata().ok()?, now)
    }

    /// `as_of` is a time before `meta` was read.
    pub(crate) fn from_metadata(meta: &std::fs::Metadata, as_of: SystemTime) -> Option<Self> {
        meta.is_file().then(|| Self {
            identity: crate::utils::fs_utils::fingerprint_from_meta(meta),
            // Without a change time, a same-size overwrite can restore every other field.
            settled: cfg!(unix) && crate::utils::fs_utils::is_settled(meta, as_of),
        })
    }

    /// `true` when a file stamped `self` still holds the same bytes now that it reads `now`.
    pub(crate) fn proves(&self, now: &Self) -> bool {
        self.settled && self.identity == now.identity
    }
}

#[inline]
const fn pack_trigram(a: u8, b: u8, c: u8) -> u32 {
    ((a.to_ascii_lowercase() as u32) << 16)
        | ((b.to_ascii_lowercase() as u32) << 8)
        | (c.to_ascii_lowercase() as u32)
}

/// The key of the four-byte gram `bytes`, distinct from the key of every trigram.
const fn four_gram(bytes: u32) -> u64 {
    (1 << 32) | bytes as u64
}

/// `true` when every text search over `bytes` can be decided from its trigrams. Files in a legacy
/// encoding are decoded first, and U+017F and U+212A match `s` and `k` when case is ignored.
fn is_trigram_safe(bytes: &[u8]) -> bool {
    bytes.is_ascii()
        || (std::str::from_utf8(bytes).is_ok()
            && memmem::find(bytes, "\u{017F}".as_bytes()).is_none()
            && memmem::find(bytes, "\u{212A}".as_bytes()).is_none())
}

/// Extracts the distinct ASCII-lowercased trigrams of `bytes`. Returns `None` when they cannot
/// decide every search.
#[must_use]
pub fn extract_unique_trigrams(bytes: &[u8]) -> Option<Vec<u32>> {
    if !is_trigram_safe(bytes) {
        return None;
    }
    let mut tris: Vec<u32> = bytes
        .windows(3)
        .filter_map(|w| match *w {
            [a, b, c] => Some(pack_trigram(a, b, c)),
            _ => None,
        })
        .collect();
    tris.sort_unstable();
    tris.dedup();
    Some(tris)
}

/// Decoding can put U+FFFD where the file has other bytes, and letters outside ASCII fold in ways
/// that the index does not follow.
fn can_check_literal(literal: &str, case_sensitive: bool) -> bool {
    literal.len() >= 3
        && !literal.contains(['\u{FFFD}', '\u{017F}', '\u{212A}'])
        && (case_sensitive || literal.is_ascii())
}

/// Extracts required 3-byte ASCII-lowercased trigrams for a literal substring query.
/// Returns `None` when sound trigram pruning is not applicable (`len < 3`, Unicode fold edge,
/// or non-ASCII case-insensitive query).
#[must_use]
pub fn extract_literal_query_trigrams(literal: &str, case_sensitive: bool) -> Option<Vec<u32>> {
    if !can_check_literal(literal, case_sensitive) {
        return None;
    }
    let bytes = literal.as_bytes();
    let mut tris = Vec::with_capacity(bytes.len().saturating_sub(2));
    for w in bytes.windows(3) {
        if let (Some(&a), Some(&b), Some(&c)) = (w.first(), w.get(1), w.get(2)) {
            tris.push(pack_trigram(a, b, c));
        }
    }
    tris.sort_unstable();
    tris.dedup();
    (!tris.is_empty()).then_some(tris)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use regex::RegexBuilder;

    use super::*;

    #[test]
    fn trigram_index_prunes_and_keeps_unicode_fold_overflow_sound() {
        let mut idx = WorkspaceTrigramIndex::default();
        idx.upsert_file(
            "a.rs".to_owned(),
            extract_unique_trigrams(b"pub fn compute_tax() {}"),
        );
        idx.upsert_file(
            "b.rs".to_owned(),
            extract_unique_trigrams(b"pub fn format_invoice() {}"),
        );
        // Contains U+017F 'ſ' (folds to 's' under case-insensitive regex) -> overflow!
        idx.upsert_file(
            "c.rs".to_owned(),
            extract_unique_trigrams("pub fn \u{017F}um() {}".as_bytes()),
        );

        let tris = extract_literal_query_trigrams("compute_tax", true).unwrap_or_default();
        let cands = idx.candidate_paths(&tris);
        assert!(cands.contains("a.rs"));
        assert!(!cands.contains("b.rs"));
        assert!(
            cands.contains("c.rs"),
            "overflow file must always remain candidate"
        );

        // Invalidation removes stale posting entries.
        idx.invalidate_path("a.rs");
        assert!(!idx.contains_path("a.rs"));
        let cands2 = idx.candidate_paths(&tris);
        assert!(!cands2.contains("a.rs"));
    }

    proptest! {
        #[test]
        fn prop_trigram_candidates_never_miss_linear_regex_matches(
            corpus in prop::collection::vec("[a-zA-Z0-9_ \\-\\u{00E9}\\u{017F}\\u{212A}]{0,48}", 1..12),
            needle in "[a-zA-Z0-9_ \\-]{3,10}",
            case_sensitive in any::<bool>(),
        ) {
            let mut corpus = corpus;
            corpus.push(format!("before {needle} after"));
            corpus.push(needle.to_uppercase());
            let mut idx = WorkspaceTrigramIndex::default();
            for (i, content) in corpus.iter().enumerate() {
                idx.upsert_file(format!("f{i}.txt"), extract_unique_trigrams(content.as_bytes()));
            }
            if let Some(tris) = extract_literal_query_trigrams(&needle, case_sensitive) {
                let cands = idx.candidate_paths(&tris);
                let re = RegexBuilder::new(&regex::escape(&needle))
                    .case_insensitive(!case_sensitive)
                    .build()
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;
                for (i, content) in corpus.iter().enumerate() {
                    if re.is_match(content) {
                        let name = format!("f{i}.txt");
                        prop_assert!(
                            cands.contains(&name),
                            "trigram index missed matching file {name} for needle {needle:?} (cs={case_sensitive})"
                        );
                    }
                }
            }
            for tail in ["?", "{0,2}", "[xy]*", r"\d*", "(?i)abc", "|other", ".*"] {
                let pattern = format!("{}{tail}", regex::escape(&needle));
                let Some(query) = GramQuery::regex(&pattern, case_sensitive) else { continue };
                let re = RegexBuilder::new(&pattern).case_insensitive(!case_sensitive).build()
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;
                for text in &corpus {
                    let admitted = GramFilter::of_text(text.as_bytes())
                        .is_none_or(|filter| query.admits(&filter));
                    prop_assert!(!re.is_match(text) || admitted);
                }
            }
        }
    }
}
