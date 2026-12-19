//! Zero-dependency 3-byte ASCII-lowercased trigram inverted index for sub-millisecond
//! warm candidate pruning in `batch_search`.
//!
//! Candidate sets are strictly conservative supersets of exact matches: every file
//! that can match a query is guaranteed to appear in the returned candidate set
//! (or `TrigramQueryResult::All` is returned when sound pruning is not possible),
//! and downstream exact verification preserves 100% accuracy.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};

const MAX_TRIGRAMS_PER_FILE: usize = 40_000;
const POSTING_SHARDS: usize = 16;

/// Fast, deterministic, zero-dependency FxHash-style hasher for internal integer keys.
#[derive(Default, Clone)]
struct FastU32Hasher {
    state: u64,
}

impl Hasher for FastU32Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.state
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.state;
        let (chunks, remainder) = bytes.as_chunks::<8>();
        for &arr in chunks {
            let word = u64::from_ne_bytes(arr);
            h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        }
        for &b in remainder {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
        self.state = h;
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.state = (self.state.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.state = (self.state.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

#[derive(Default, Clone, Copy, Debug)]
struct FastU32BuildHasher;

impl BuildHasher for FastU32BuildHasher {
    type Hasher = FastU32Hasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastU32Hasher::default()
    }
}

type FastU32Map<V> = HashMap<u32, V, FastU32BuildHasher>;

#[inline]
const fn trigram_hash(trigram: u32) -> u32 {
    trigram.wrapping_mul(0x9e37_79b1)
}

#[inline]
const fn pack_trigram(a: u8, b: u8, c: u8) -> u32 {
    ((a.to_ascii_lowercase() as u32) << 16)
        | ((b.to_ascii_lowercase() as u32) << 8)
        | (c.to_ascii_lowercase() as u32)
}

/// Reusable open-addressed generation-stamped deduplication table for O(N) trigram extraction.
struct TrigramDedupTable {
    slots: Vec<(u32, u32)>,
    mask: usize,
    generation: u32,
}

impl TrigramDedupTable {
    fn new(size: usize) -> Self {
        let cap = size.next_power_of_two().max(1024);
        Self {
            slots: vec![(0, 0); cap],
            mask: cap - 1,
            generation: 0,
        }
    }

    #[inline]
    fn reset_for(&mut self, expected_unique: usize) {
        let needed = (expected_unique.saturating_mul(3) / 2)
            .next_power_of_two()
            .clamp(2_048, 131_072);
        if needed > self.slots.len() {
            self.slots.resize(needed, (0, 0));
            self.mask = needed - 1;
            self.generation = 1;
            for slot in &mut self.slots {
                slot.1 = 0;
            }
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.generation = 1;
            for slot in &mut self.slots {
                slot.1 = 0;
            }
        }
    }

    #[inline]
    fn grow_preserving(&mut self, existing: &[u32]) {
        let next_cap = (self.slots.len() * 2).min(131_072);
        self.slots.resize(next_cap, (0, 0));
        self.mask = next_cap - 1;
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.generation = 1;
        }
        for slot in &mut self.slots {
            slot.1 = 0;
        }
        let gen_now = self.generation;
        let mask = self.mask;
        for &tri in existing {
            let mut idx = (trigram_hash(tri).rotate_left(16) as usize) & mask;
            loop {
                if let Some(slot) = self.slots.get_mut(idx)
                    && slot.1 != gen_now
                {
                    *slot = (tri, gen_now);
                    break;
                }
                idx = (idx + 1) & mask;
            }
        }
    }

    #[inline]
    fn insert(&mut self, tri: u32) -> bool {
        let gen_now = self.generation;
        let mask = self.mask;
        let mut idx = (trigram_hash(tri).rotate_left(16) as usize) & mask;
        loop {
            let Some(slot) = self.slots.get_mut(idx) else {
                return false;
            };
            if slot.1 != gen_now {
                *slot = (tri, gen_now);
                return true;
            }
            if slot.0 == tri {
                return false;
            }
            idx = (idx + 1) & mask;
        }
    }
}

thread_local! {
    static DEDUP_TABLE: RefCell<TrigramDedupTable> = RefCell::new(TrigramDedupTable::new(8_192));
}

/// Extracts deduplicated 3-byte ASCII-lowercased trigrams from `bytes` in O(N) time.
/// Returns `None` if the file exceeds `MAX_TRIGRAMS_PER_FILE` unique trigrams, is not valid UTF-8,
/// or contains rare Unicode codepoints that fold to ASCII under Rust `regex` case-insensitive
/// matching (`U+017F` `'ſ'` -> `'s'`, `U+212A` `'K'` -> `'k'`), keeping those files in overflow.
#[must_use]
pub fn extract_unique_trigrams(bytes: &[u8]) -> Option<Vec<u32>> {
    if bytes.len() < 3 {
        return Some(Vec::new());
    }
    // Non-UTF-8 (e.g. GB18030) files stay in overflow so legacy-encoded searches remain 100% sound.
    if std::str::from_utf8(bytes).is_err() {
        return None;
    }
    if bytes.get(bytes.len() - 2) == Some(&0xC5) && bytes.last() == Some(&0xBF) {
        return None;
    }

    let est_unique = (bytes.len() / 4).clamp(16, MAX_TRIGRAMS_PER_FILE);
    DEDUP_TABLE.with(|cell| {
        let mut table = cell.borrow_mut();
        table.reset_for(est_unique);
        let mut grow_at = (table.slots.len() * 2) / 3;
        let mut tris = Vec::with_capacity(est_unique.min(4_096));

        for w in bytes.windows(3) {
            let (Some(&a), Some(&b), Some(&c)) = (w.first(), w.get(1), w.get(2)) else {
                break;
            };
            if a >= 0x80
                && ((a == 0xC5 && b == 0xBF) // U+017F 'ſ'
                    || (a == 0xE2 && b == 0x84 && c == 0xAA))
            // U+212A 'K'
            {
                return None;
            }
            let tri = pack_trigram(a, b, c);
            if table.insert(tri) {
                if tris.len() >= MAX_TRIGRAMS_PER_FILE {
                    return None;
                }
                tris.push(tri);
                if tris.len() >= grow_at && table.slots.len() < 131_072 {
                    table.grow_preserving(&tris);
                    grow_at = (table.slots.len() * 2) / 3;
                }
            }
        }
        tris.shrink_to_fit();
        Some(tris)
    })
}

/// Extracts required 3-byte ASCII-lowercased trigrams for a literal substring query.
/// Returns `None` when sound trigram pruning is not applicable (`len < 3`, Unicode fold edge,
/// or non-ASCII case-insensitive query).
#[must_use]
pub fn extract_literal_query_trigrams(literal: &str, case_sensitive: bool) -> Option<Vec<u32>> {
    if literal.len() < 3
        || literal.contains(['\u{FFFD}', '\u{017F}', '\u{212A}'])
        || (!case_sensitive && !literal.is_ascii())
    {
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

/// Conservative literal-run extractor for simple regex patterns (no top-level `|`, no optional
/// repetition on the extracted run). Returns `None` whenever a pattern cannot be safely pruned.
#[must_use]
pub fn extract_conservative_regex_trigrams(
    pattern: &str,
    case_sensitive: bool,
) -> Option<Vec<u32>> {
    if pattern.len() < 3 || pattern.contains(['\u{FFFD}', '\u{017F}', '\u{212A}']) {
        return None;
    }
    // Inline flags like `(?i)` can switch case sensitivity mid-pattern; require ASCII run if seen.
    let effective_cs = case_sensitive && !pattern.contains("(?");
    let bytes = pattern.as_bytes();
    let mut paren_depth = 0usize;
    let mut in_class = false;
    let mut best_run = String::new();
    let mut cur_run = String::new();
    let mut i = 0usize;

    let flush_run = |cur: &mut String, best: &mut String| {
        if cur.len() > best.len() && (effective_cs || cur.is_ascii()) {
            best.clear();
            best.push_str(cur);
        }
        cur.clear();
    };

    while i < bytes.len() {
        let Some(&b) = bytes.get(i) else {
            break;
        };
        if in_class {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b']' {
                in_class = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'|' if paren_depth == 0 => {
                // Top-level alternation means no single branch is guaranteed required.
                return None;
            }
            b'(' => {
                flush_run(&mut cur_run, &mut best_run);
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            }
            b'[' => {
                flush_run(&mut cur_run, &mut best_run);
                in_class = true;
                i += 1;
            }
            b'\\' => {
                // Escaped metacharacters (`\.`, `\_`, `\(`, etc.) are literals only at depth 0
                // when not followed by a zero-min quantifier; character classes (`\d`, `\w`, `\b`) break runs.
                let next = bytes.get(i + 1).copied();
                let is_lit_escape = next.is_some_and(|n| {
                    matches!(
                        n,
                        b'.' | b'+'
                            | b'*'
                            | b'?'
                            | b'('
                            | b')'
                            | b'['
                            | b']'
                            | b'{'
                            | b'}'
                            | b'^'
                            | b'$'
                            | b'|'
                            | b'\\'
                            | b'/'
                            | b'-'
                            | b'_'
                    )
                });
                let after = bytes.get(i + 2).copied();
                let zero_min_quant = matches!(after, Some(b'?' | b'*' | b'{'));
                if paren_depth == 0 && is_lit_escape && !zero_min_quant {
                    if let Some(n) = next {
                        cur_run.push(char::from(n));
                    }
                } else {
                    flush_run(&mut cur_run, &mut best_run);
                }
                i += 2;
            }
            b'.' | b'^' | b'$' | b'?' | b'*' | b'+' | b'{' | b'}' => {
                flush_run(&mut cur_run, &mut best_run);
                i += 1;
            }
            _ => {
                let ch = pattern.get(i..).and_then(|s| s.chars().next())?;
                let ch_len = ch.len_utf8();
                let after = bytes.get(i + ch_len).copied();
                let zero_min_quant = matches!(after, Some(b'?' | b'*' | b'{'));
                if paren_depth == 0 && !zero_min_quant {
                    cur_run.push(ch);
                } else {
                    flush_run(&mut cur_run, &mut best_run);
                }
                i += ch_len;
            }
        }
    }
    flush_run(&mut cur_run, &mut best_run);
    extract_literal_query_trigrams(&best_run, effective_cs)
}

/// Result of querying [`TrigramIndex`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrigramQueryResult {
    /// Query cannot be safely pruned; caller must scan all files.
    All,
    /// Sorted list of candidate file IDs guaranteed to be a superset of matches.
    Candidates(Vec<u32>),
}

/// Incremental 16-shard 3-byte trigram inverted index keyed by `rel_posix` paths.
#[derive(Debug)]
pub struct WorkspaceTrigramIndex {
    shards: Vec<FastU32Map<Vec<u32>>>,
    path_to_id: HashMap<String, u32>,
    id_to_path: Vec<String>,
    file_trigrams: FastU32Map<Vec<u32>>,
    overflow_files: Vec<u32>,
    next_id: u32,
}

impl Default for WorkspaceTrigramIndex {
    fn default() -> Self {
        Self {
            shards: (0..POSTING_SHARDS).map(|_| FastU32Map::default()).collect(),
            path_to_id: HashMap::new(),
            id_to_path: Vec::new(),
            file_trigrams: FastU32Map::default(),
            overflow_files: Vec::new(),
            next_id: 0,
        }
    }
}

impl WorkspaceTrigramIndex {
    #[inline]
    fn shard_idx(tri: u32) -> usize {
        (trigram_hash(tri) >> (u32::BITS - POSTING_SHARDS.ilog2())) as usize
    }

    /// Returns `true` when `rel_path` has already been indexed (either in posting lists or overflow).
    #[must_use]
    pub fn contains_path(&self, rel_path: &str) -> bool {
        self.path_to_id.contains_key(rel_path)
    }

    /// Inserts or replaces a file's trigrams. Passing `None` records the file in `overflow_files`
    /// so it is conservatively included in every query result.
    pub fn upsert_file(&mut self, rel_path: String, maybe_tris: Option<Vec<u32>>) {
        let file_id = if let Some(&existing_id) = self.path_to_id.get(&rel_path) {
            self.remove_postings(existing_id);
            existing_id
        } else {
            let id = self.next_id;
            self.next_id = self.next_id.saturating_add(1);
            self.path_to_id.insert(rel_path.clone(), id);
            self.id_to_path.push(rel_path);
            id
        };

        match maybe_tris {
            Some(tris) => {
                for &tri in &tris {
                    if let Some(shard) = self.shards.get_mut(Self::shard_idx(tri)) {
                        let list = shard.entry(tri).or_default();
                        match list.binary_search(&file_id) {
                            Ok(_) => {}
                            Err(pos) => list.insert(pos, file_id),
                        }
                    }
                }
                self.file_trigrams.insert(file_id, tris);
            }
            None => match self.overflow_files.binary_search(&file_id) {
                Ok(_) => {}
                Err(pos) => self.overflow_files.insert(pos, file_id),
            },
        }
    }

    /// Removes `rel_path` from the index (e.g., after `apply_edits` writes it) so the next
    /// search treats it as unindexed and re-scans/re-indexes it freshly.
    pub fn invalidate_path(&mut self, rel_path: &str) {
        if let Some(id) = self.path_to_id.remove(rel_path) {
            self.remove_postings(id);
        }
    }

    fn remove_postings(&mut self, file_id: u32) {
        if let Some(old_tris) = self.file_trigrams.remove(&file_id) {
            for tri in old_tris {
                if let Some(shard) = self.shards.get_mut(Self::shard_idx(tri))
                    && let Some(list) = shard.get_mut(&tri)
                {
                    if let Ok(pos) = list.binary_search(&file_id) {
                        list.remove(pos);
                    }
                    if list.is_empty() {
                        shard.remove(&tri);
                    }
                }
            }
        }
        if let Ok(pos) = self.overflow_files.binary_search(&file_id) {
            self.overflow_files.remove(pos);
        }
    }

    /// Returns the set of indexed `rel_path`s that may contain all `required_trigrams`,
    /// always unioned with `overflow_files`. Any file NOT in `self.contains_path` must still
    /// be scanned by the caller!
    #[must_use]
    pub fn candidate_paths(&self, required_trigrams: &[u32]) -> HashSet<String> {
        let mut lists: Vec<&[u32]> = Vec::with_capacity(required_trigrams.len());
        for &tri in required_trigrams {
            let Some(list) = self
                .shards
                .get(Self::shard_idx(tri))
                .and_then(|s| s.get(&tri))
            else {
                // Zero indexed files contain this trigram; only overflow files can match.
                return self
                    .overflow_files
                    .iter()
                    .filter_map(|&id| self.id_to_path.get(id as usize).cloned())
                    .collect();
            };
            lists.push(list.as_slice());
        }
        if lists.is_empty() {
            return self.path_to_id.keys().cloned().collect();
        }
        // Intersect shortest posting lists first for minimal work.
        lists.sort_unstable_by_key(|l| l.len());
        let mut acc: Vec<u32> = lists.first().copied().unwrap_or(&[]).to_vec();
        for list in lists.iter().skip(1) {
            if acc.is_empty() {
                break;
            }
            acc = intersect_sorted(&acc, list);
        }
        let mut out: HashSet<String> =
            HashSet::with_capacity(acc.len().saturating_add(self.overflow_files.len()));
        for id in acc.into_iter().chain(self.overflow_files.iter().copied()) {
            if let Some(path) = self.id_to_path.get(id as usize)
                && self.path_to_id.get(path).copied() == Some(id)
            {
                out.insert(path.clone());
            }
        }
        out
    }
}

fn intersect_sorted(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    let (mut i, mut j) = (0usize, 0usize);
    while let (Some(&av), Some(&bv)) = (a.get(i), b.get(j)) {
        match av.cmp(&bv) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(av);
                i += 1;
                j += 1;
            }
        }
    }
    out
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

    #[test]
    fn conservative_regex_trigram_extractor_skips_alternations_and_optionals() {
        assert!(extract_conservative_regex_trigrams("foo|bar", true).is_none());
        assert!(extract_conservative_regex_trigrams("a?b?c?", true).is_none());
        let tris = extract_conservative_regex_trigrams(r"pub fn compute_[a-z_]+", true);
        assert!(tris.is_some());
        assert!(extract_literal_query_trigrams("café", false).is_none());
        assert!(extract_literal_query_trigrams("café", true).is_some());
    }

    proptest! {
        #[test]
        fn prop_trigram_candidates_never_miss_linear_regex_matches(
            corpus in prop::collection::vec("[a-zA-Z0-9_ \\-\\u{00E9}\\u{017F}\\u{212A}]{0,48}", 1..12),
            needle in "[a-zA-Z0-9_ \\-]{3,10}",
            case_sensitive in any::<bool>(),
        ) {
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
        }
    }
}
