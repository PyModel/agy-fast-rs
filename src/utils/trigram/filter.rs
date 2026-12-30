//! Compact per-file summaries that rule files out of a content search without opening them.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{FileStamp, GramQuery, four_gram};

/// Bloom filter over the ASCII-folded grams of one file. A false positive costs a needless read. A
/// false negative cannot happen.
///
/// The length is a power of two. A gram picks its word with the top bits of its hash, so merging
/// neighbouring words gives the same filter at half the size.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct GramFilter(Box<[u64]>);

const MAX_WORDS: usize = 32 * 1024;

/// Share of bits set, in percent, that a filter may reach by shrinking. Three probes at this
/// density admit about one in fifteen of the grams that the file does not hold, and a search of
/// more than four characters checks several.
const MAX_FILL_PERCENT: usize = 33;

thread_local! {
    static SCRATCH: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

/// Single-pass replacement of `\u{017F}` (`ſ`) -> `s` and `\u{212A}` (`K`) -> `k`.
/// Returns `None` without allocating when neither character appears.
fn fold_special_ascii_chars(text: &str) -> Option<Vec<u8>> {
    // UTF-8 lead bytes: U+017F is [0xC5, 0xBF], U+212A is [0xE2, 0x84, 0xAA].
    memchr::memchr2(0xC5, 0xE2, text.as_bytes())?;
    let mut out: Option<Vec<u8>> = None;
    let mut last_copied = 0usize;
    for (idx, ch) in text.char_indices() {
        let replacement = match ch {
            '\u{017F}' => b's',
            '\u{212A}' => b'k',
            _ => continue,
        };
        let buf = out.get_or_insert_with(|| Vec::with_capacity(text.len()));
        if let Some(prefix) = text.as_bytes().get(last_copied..idx) {
            buf.extend_from_slice(prefix);
        }
        buf.push(replacement);
        last_copied = idx + ch.len_utf8();
    }
    if let Some(mut buf) = out {
        if let Some(tail) = text.as_bytes().get(last_copied..) {
            buf.extend_from_slice(tail);
        }
        return Some(buf);
    }
    None
}

impl GramFilter {
    pub(crate) fn new(trigrams: &[u32]) -> Self {
        Self::build(trigrams.len(), |draft| {
            for &trigram in trigrams {
                draft.add(u64::from(trigram));
            }
        })
    }

    /// Summarizes a file's bytes. Returns `None` for a legacy encoding, whose bytes are not the
    /// text that searches see.
    #[optimize(speed)]
    pub(crate) fn of_text(bytes: &[u8]) -> Option<Self> {
        let folded = if bytes.is_ascii() {
            None
        } else {
            let text = std::str::from_utf8(bytes).ok()?;
            fold_special_ascii_chars(text)
        };
        let folded = folded.as_deref().unwrap_or_default();
        Some(Self::build(2 * (bytes.len() + folded.len()), |draft| {
            draft.add_all(bytes);
            // These two letters also match `s` and `k` when case is ignored.
            draft.add_all(folded);
        }))
    }

    /// `at_most` bounds how many grams `fill` adds.
    fn build(at_most: usize, fill: impl FnOnce(&mut Draft<'_>)) -> Self {
        // One word per 6 grams leaves room even if none repeats. Most do, so shrink after.
        let mut words = at_most.div_ceil(6).next_power_of_two().min(MAX_WORDS);
        SCRATCH.with_borrow_mut(|scratch| {
            scratch.clear();
            scratch.resize(words, 0);
            fill(&mut Draft(scratch));
            let mut set: usize = scratch.iter().map(|w| w.count_ones() as usize).sum();
            while words > 1 && set * 100 <= words * 32 * MAX_FILL_PERCENT {
                words /= 2;
                set = 0;
                for word in 0..words {
                    let merged = scratch
                        .get(word * 2..word * 2 + 2)
                        .map_or(0, |pair| pair.iter().fold(0, |all, half| all | half));
                    if let Some(slot) = scratch.get_mut(word) {
                        *slot = merged;
                    }
                    set += merged.count_ones() as usize;
                }
            }
            Self(scratch.iter().take(words).copied().collect())
        })
    }

    pub(crate) fn may_contain(&self, gram: u64) -> bool {
        let (word, bits) = Self::place(gram, self.0.len());
        self.0.get(word).is_some_and(|slot| slot & bits == bits)
    }

    /// The word and the bits in it that stand for `gram` in a filter of `words` words.
    const fn place(gram: u64, words: usize) -> (usize, u64) {
        let spread = (gram + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let hash = (spread ^ (spread >> 32)).wrapping_mul(0xD6E8_FEB8_6659_FD93);
        let word = (((hash >> 32) * words as u64) >> 32) as usize;
        let bits = 1 << ((hash >> 14) & 63) | 1 << ((hash >> 20) & 63) | 1 << ((hash >> 26) & 63);
        (word, bits)
    }

    const fn heap_words(&self) -> usize {
        self.0.len()
    }
}

/// The bits of a filter that is still at its largest size.
struct Draft<'s>(&'s mut [u64]);

impl Draft<'_> {
    #[inline]
    fn add(&mut self, gram: u64) {
        let (word, bits) = GramFilter::place(gram, self.0.len());
        if let Some(slot) = self.0.get_mut(word) {
            *slot |= bits;
        }
    }

    fn add_all(&mut self, bytes: &[u8]) {
        let mut window = 0u32;
        for (at, byte) in bytes.iter().enumerate() {
            window = (window << 8) | u32::from(byte.to_ascii_lowercase());
            if at >= 2 {
                self.add(u64::from(window & 0x00FF_FFFF));
            }
            if at >= 3 {
                self.add(four_gram(window));
            }
        }
    }
}

/// What a search needs to know about a file it has read before.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum IndexedContents {
    /// Never matches a text search.
    Binary,
    /// Could match anything, so it is read every time.
    Opaque,
    Filter(GramFilter),
}

impl IndexedContents {
    #[optimize(speed)]
    pub(crate) fn admits(&self, query: &GramQuery) -> bool {
        match self {
            Self::Binary => false,
            Self::Opaque => true,
            Self::Filter(filter) => query.admits(filter),
        }
    }

    const fn heap_words(&self) -> usize {
        match self {
            Self::Filter(filter) => filter.heap_words(),
            Self::Binary | Self::Opaque => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexedFile {
    /// Absent when the caller cannot prove which version of the file it read.
    pub(crate) stamp: Option<FileStamp>,
    pub(crate) contents: IndexedContents,
}

#[derive(Debug)]
struct TrackedFile {
    file: IndexedFile,
    last_used: AtomicU64,
}

/// Summaries of every file a content search has read, keyed by path.
#[derive(Debug)]
pub struct WorkspaceTrigramIndex {
    files: HashMap<String, TrackedFile>,
    words: usize,
    max_words: usize,
    clock: AtomicU64,
}

/// 64 MiB of filters, which is several large repositories.
const MAX_FILTER_WORDS: usize = 8 * 1024 * 1024;
const MAX_INDEXED_FILES: usize = 100_000;

impl Default for WorkspaceTrigramIndex {
    fn default() -> Self {
        Self {
            files: HashMap::new(),
            words: 0,
            max_words: MAX_FILTER_WORDS,
            clock: AtomicU64::new(0),
        }
    }
}

impl WorkspaceTrigramIndex {
    fn next_tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    /// Returns `true` when `path` has been recorded, whether or not it can be ruled out.
    #[must_use]
    pub fn contains_path(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    /// Inserts or replaces a file's trigrams. Passing `None` keeps the file a candidate for
    /// every query.
    pub fn upsert_file(&mut self, path: String, maybe_tris: Option<Vec<u32>>) {
        let contents = maybe_tris.map_or(IndexedContents::Opaque, |tris| {
            IndexedContents::Filter(GramFilter::new(&tris))
        });
        self.record(
            path,
            IndexedFile {
                stamp: None,
                contents,
            },
        );
    }

    pub(crate) fn record(&mut self, path: String, file: IndexedFile) {
        self.invalidate_path(&path);
        let added = file.contents.heap_words();
        if self.words + added > self.max_words || self.files.len() >= MAX_INDEXED_FILES {
            if added >= self.max_words {
                self.files.clear();
                self.words = 0;
            } else {
                let target_words = (self.max_words.saturating_mul(3) / 4).saturating_sub(added);
                let target_files = (MAX_INDEXED_FILES.saturating_mul(3) / 4).saturating_sub(1);
                let mut order: Vec<(u64, String)> = self
                    .files
                    .iter()
                    .map(|(k, v)| (v.last_used.load(Ordering::Relaxed), k.clone()))
                    .collect();
                order.sort_unstable_by_key(|(tick, _)| *tick);
                for (_, key) in order {
                    if self.words <= target_words && self.files.len() <= target_files {
                        break;
                    }
                    if let Some(evicted) = self.files.remove(&key) {
                        self.words = self
                            .words
                            .saturating_sub(evicted.file.contents.heap_words());
                    }
                }
            }
        }
        let tick = self.next_tick();
        self.words += added;
        self.files.insert(
            path,
            TrackedFile {
                file,
                last_used: AtomicU64::new(tick),
            },
        );
    }

    /// `true` while `files` fit and leave a quarter of the index free.
    pub(crate) fn has_room_for(&self, files: &[(String, IndexedFile)]) -> bool {
        let added: usize = files.iter().map(|(_, f)| f.contents.heap_words()).sum();
        self.words + added <= self.max_words / 4 * 3
            && self.files.len() + files.len() <= MAX_INDEXED_FILES / 4 * 3
    }

    pub fn invalidate_path(&mut self, path: &str) {
        if let Some(old) = self.files.remove(path) {
            self.words = self.words.saturating_sub(old.file.contents.heap_words());
        }
    }

    pub(crate) fn get(&self, path: &str) -> Option<&IndexedFile> {
        let entry = self.files.get(path)?;
        entry.last_used.store(self.next_tick(), Ordering::Relaxed);
        Some(&entry.file)
    }

    /// For saving the index, which only Unix does.
    #[cfg(unix)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&String, &IndexedFile)> {
        self.files.iter().map(|(k, v)| (k, &v.file))
    }

    /// Returns the recorded paths that may contain all `required_trigrams`. A path that is not
    /// recorded must still be searched.
    #[must_use]
    pub fn candidate_paths(&self, required_trigrams: &[u32]) -> HashSet<String> {
        let query = GramQuery::All(
            required_trigrams
                .iter()
                .map(|&trigram| GramQuery::Has(u64::from(trigram)))
                .collect(),
        );
        self.files
            .iter()
            .filter(|(_, tracked)| tracked.file.contents.admits(&query))
            .map(|(path, _)| path.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_never_loses_a_trigram_and_rarely_invents_one() {
        for count in [1u32, 3, 40, 900, 20_000, 60_000] {
            let held: Vec<u32> = (0..count).map(|i| i * 7).collect();
            let filter = GramFilter::new(&held);
            let admits = |tri: u32| filter.may_contain(u64::from(tri));
            assert!(held.iter().all(|&tri| admits(tri)), "{count}");
            let invented = (0..70_000)
                .filter(|i| (i % 7 != 0 || *i >= count * 7) && admits(*i))
                .count();
            assert!(invented < 6_000, "{invented} of 60,000 with {count} held");
        }
        assert!(!GramFilter::new(&[]).may_contain(1));
    }

    #[test]
    fn text_filters_hold_every_folded_gram_at_a_compact_size() {
        let text =
            "pub fn Compute_Tax(order: &Order) -> Money { order.total() * RATE }\n".repeat(90);
        let filter = GramFilter::of_text(text.as_bytes());
        let tris = crate::utils::trigram::extract_unique_trigrams(text.as_bytes());
        let (Some(filter), Some(tris)) = (filter, tris) else {
            unreachable!("plain ASCII is always indexable");
        };
        assert!(tris.iter().all(|&tri| filter.may_contain(u64::from(tri))));
        assert!(filter.heap_words() <= 32, "{} words", filter.heap_words());
        assert!(GramFilter::of_text(b"ab").is_some_and(|f| !f.may_contain(0x6162)));
        assert!(GramFilter::of_text(b"gb18030 \xB0\xA1").is_none());
    }

    #[test]
    fn words_that_share_only_trigrams_do_not_admit_a_phrase() {
        // Every trigram of "abcde" is here, but no four characters of it are in a row.
        let filter = GramFilter::of_text(b"abc bcd cde");
        let query = GramQuery::literal("abcde", true);
        assert!(query.zip(filter).is_some_and(|(q, f)| !q.admits(&f)));
    }

    #[test]
    fn letters_that_fold_to_ascii_are_indexed_both_ways() {
        let text = "\u{017F}um \u{212A}elvin";
        let admits = |pattern: &str, case_sensitive| {
            let query = GramQuery::regex(pattern, case_sensitive);
            query
                .zip(GramFilter::of_text(text.as_bytes()))
                .map(|(query, filter)| query.admits(&filter))
        };
        for (pattern, case_sensitive, expected) in [
            ("sum", false, true),
            ("KELVIN", false, true),
            ("\u{017F}um", true, true),
            ("[\u{017F}s]um", true, true),
            ("kelvins", false, false),
        ] {
            assert_eq!(admits(pattern, case_sensitive), Some(expected), "{pattern}");
        }
    }

    #[test]
    fn a_class_with_only_the_unfolded_letter_rules_out_no_file() {
        for (pattern, text) in [
            ("[\u{03A9}\u{212A}\u{00C5}]/min", "5 \u{212A}/min"),
            ("[\u{0178}-\u{017F}]um", "\u{017F}um"),
            ("\u{017F}[\u{017F}s]um", "\u{017F}\u{017F}um"),
            ("(?:[\u{2120}-\u{212B}]){1,3}", "\u{212A}"),
        ] {
            let query = GramQuery::regex(pattern, true);
            let filter = GramFilter::of_text(text.as_bytes());
            let ruled_out = query.zip(filter).is_some_and(|(q, f)| !q.admits(&f));
            assert!(!ruled_out, "{pattern} matches {text}");
        }
    }

    #[test]
    fn replacement_and_overflow_never_leave_an_old_filter_behind() {
        let mut index = WorkspaceTrigramIndex {
            max_words: 4,
            ..WorkspaceTrigramIndex::default()
        };
        index.upsert_file("a".into(), Some(vec![1, 2, 3]));
        index.upsert_file("a".into(), Some(vec![7, 8, 9]));
        assert!(index.candidate_paths(&[7]).contains("a"));
        assert!(!index.candidate_paths(&[1]).contains("a"));
        assert_eq!(index.words, 1);

        // A file over the whole budget empties the index; its own entry is still correct.
        index.upsert_file("b".into(), Some((100..200).collect()));
        assert!(!index.contains_path("a"));
        assert!(index.candidate_paths(&[150]).contains("b"));
        index.invalidate_path("b");
        assert_eq!(index.words, 0);
    }

    #[test]
    fn lru_overflow_evicts_cold_entries_and_preserves_hot_entries() {
        let mut index = WorkspaceTrigramIndex {
            max_words: 6,
            ..WorkspaceTrigramIndex::default()
        };
        for i in 0..6 {
            index.upsert_file(format!("f{i}"), Some(vec![i + 1]));
        }
        assert_eq!(index.words, 6);
        assert!(index.get("f0").is_some());
        index.upsert_file("f6".into(), Some(vec![99]));
        assert!(index.words <= 6);
        assert!(index.contains_path("f0"), "hot entry must survive overflow");
        assert!(index.contains_path("f6"), "newly inserted entry must exist");
        assert!(
            !index.contains_path("f1"),
            "oldest cold entry should be evicted"
        );
    }

    #[test]
    fn fold_special_ascii_chars_skips_unrelated_utf8_and_folds_single_pass() {
        assert_eq!(fold_special_ascii_chars("plain ascii text"), None);
        // Contains 0xC5 ('Ł') and 0xE2 ('—') lead bytes without U+017F or U+212A.
        assert_eq!(fold_special_ascii_chars("Łódź — café 日本語"), None);
        assert_eq!(
            fold_special_ascii_chars("\u{017F}um"),
            Some(b"sum".to_vec())
        );
        assert_eq!(
            fold_special_ascii_chars("\u{212A}elvin"),
            Some(b"kelvin".to_vec())
        );
        assert_eq!(
            fold_special_ascii_chars("a\u{017F}b—\u{212A}c"),
            Some("asb—kc".as_bytes().to_vec())
        );
    }
}
