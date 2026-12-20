//! ASCII-folded trigram postings for `batch_search`. Exact scans verify all candidates.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};

const MAX_TRIGRAMS_PER_FILE: usize = 40_000;
const POSTING_SHARDS: usize = 16;
pub(crate) const MAX_POSTINGS: usize = 524_288;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileStamp {
    identity: crate::utils::fs_utils::FileFingerprint,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    change_nsec: i64,
}

impl FileStamp {
    pub(crate) fn read(path: &std::path::Path) -> Option<Self> {
        Self::from_metadata(&path.metadata().ok()?)
    }

    pub(crate) fn from_metadata(meta: &std::fs::Metadata) -> Option<Self> {
        let modified = meta.modified().ok()?;
        if !meta.is_file()
            || modified
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .subsec_nanos()
                == 0
        {
            return None;
        }
        Some(Self {
            identity: crate::utils::fs_utils::fingerprint_from_meta(meta),
            modified,
            #[cfg(unix)]
            change_nsec: std::os::unix::fs::MetadataExt::ctime_nsec(meta),
        })
    }
}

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
    extract_with_limit(bytes, MAX_TRIGRAMS_PER_FILE)
}

pub(crate) fn extract_with_limit(bytes: &[u8], limit: usize) -> Option<Vec<u32>> {
    // Non-UTF-8 (e.g. GB18030) files stay in overflow so legacy-encoded searches remain 100% sound.
    if std::str::from_utf8(bytes).is_err() {
        return None;
    }
    if bytes.len() < 3 {
        return Some(Vec::new());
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
                if tris.len() >= limit.min(MAX_TRIGRAMS_PER_FILE) {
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
    if pattern.len() < 3 || pattern.contains(['|', '(']) {
        return None;
    }
    // Stop before escapes and classes; their contents need a full regex parser.
    let source = pattern.trim_start_matches('^');
    let end = source
        .find(['\\', '[', '.', '^', '$', '*', '+', '?', '{'])
        .unwrap_or(source.len());
    let mut prefix = source.get(..end)?;
    if source.get(end..)?.starts_with(['?', '*', '{']) {
        prefix = prefix.get(..prefix.char_indices().next_back()?.0)?;
    }
    extract_literal_query_trigrams(prefix, case_sensitive)
}

/// Incremental 16-shard 3-byte trigram inverted index keyed by `rel_posix` paths.
#[derive(Debug)]
pub struct WorkspaceTrigramIndex {
    pub(crate) stamps: HashMap<String, FileStamp>,
    posting_count: usize,
    shards: Vec<FastU32Map<Vec<u32>>>,
    path_to_id: HashMap<String, u32>,
    id_to_path: Vec<String>,
    free_ids: Vec<u32>,
    file_trigrams: FastU32Map<Vec<u32>>,
    overflow_files: Vec<u32>,
    next_id: u32,
}

impl Default for WorkspaceTrigramIndex {
    fn default() -> Self {
        Self {
            stamps: HashMap::new(),
            posting_count: 0,
            shards: (0..POSTING_SHARDS).map(|_| FastU32Map::default()).collect(),
            path_to_id: HashMap::new(),
            id_to_path: Vec::new(),
            free_ids: Vec::new(),
            file_trigrams: FastU32Map::default(),
            overflow_files: Vec::new(),
            next_id: 0,
        }
    }
}

impl WorkspaceTrigramIndex {
    #[cfg(unix)]
    pub(crate) fn snapshot(&self) -> crate::utils::workspace_cache::PostingBatch {
        self.stamps
            .iter()
            .filter_map(|(path, stamp)| {
                let id = self.path_to_id.get(path)?;
                Some((path.clone(), *stamp, self.file_trigrams.get(id).cloned()))
            })
            .collect()
    }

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
        let existing = self.path_to_id.get(&rel_path).copied();
        let replaced = existing
            .and_then(|id| self.file_trigrams.get(&id))
            .map_or(0, Vec::len);
        if self.posting_count - replaced + maybe_tris.as_ref().map_or(0, Vec::len) > MAX_POSTINGS
            || (existing.is_none()
                && self.free_ids.is_empty()
                && self.next_id as usize >= crate::utils::workspace_cache::FILE_INDEX_MAX_FILES)
        {
            self.invalidate_path(&rel_path);
            return;
        }
        let file_id = if let Some(existing_id) = existing {
            self.remove_postings(existing_id);
            existing_id
        } else if let Some(reused) = self.free_ids.pop() {
            self.path_to_id.insert(rel_path.clone(), reused);
            if let Some(slot) = self.id_to_path.get_mut(reused as usize) {
                *slot = rel_path;
            }
            reused
        } else {
            let id = self.next_id;
            self.next_id = self.next_id.saturating_add(1);
            self.path_to_id.insert(rel_path.clone(), id);
            self.id_to_path.push(rel_path);
            id
        };

        match maybe_tris {
            Some(tris) => {
                self.posting_count += tris.len();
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
        self.stamps.remove(rel_path);
        if let Some(id) = self.path_to_id.remove(rel_path) {
            self.remove_postings(id);
            if let Some(slot) = self.id_to_path.get_mut(id as usize) {
                slot.clear();
            }
            self.free_ids.push(id);
        }
    }

    fn remove_postings(&mut self, file_id: u32) {
        if let Some(old_tris) = self.file_trigrams.remove(&file_id) {
            self.posting_count -= old_tris.len();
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
    fn over_budget_replacement_discards_stale_postings_and_stamp() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("item");
        std::fs::write(&file, "old")?;
        std::fs::File::options()
            .write(true)
            .open(&file)?
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(1500))?;
        let stamp = FileStamp::read(&file).ok_or_else(|| std::io::Error::other("no stamp"))?;
        let mut idx = WorkspaceTrigramIndex::default();
        idx.upsert_file("item".into(), extract_unique_trigrams(b"old"));
        idx.stamps.insert("item".into(), stamp);
        idx.posting_count = MAX_POSTINGS;
        idx.upsert_file("item".into(), extract_unique_trigrams(b"new"));
        assert!(
            idx.candidate_paths(&[pack_trigram(b'n', b'e', b'w')])
                .contains("item")
        );
        assert_eq!(idx.posting_count, MAX_POSTINGS);
        idx.posting_count = 1;
        idx.upsert_file("item".into(), Some(vec![0; MAX_POSTINGS + 1]));
        assert!(!idx.stamps.contains_key("item"));
        assert!(!idx.contains_path("item"));
        assert_eq!(idx.posting_count, 0);
        Ok(())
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
                let Some(keys) = extract_conservative_regex_trigrams(&pattern, case_sensitive) else { continue };
                let re = RegexBuilder::new(&pattern).case_insensitive(!case_sensitive).build()
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;
                let candidates = idx.candidate_paths(&keys);
                for (i, text) in corpus.iter().enumerate() {
                    let path = format!("f{i}.txt");
                    prop_assert!(!re.is_match(text) || candidates.contains(&path));
                }
            }
        }
    }
}
