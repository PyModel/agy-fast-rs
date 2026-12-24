//! Bounded per-session read-range tracker for delta-aware `read_slices` (`delta: true`).
//!
//! Default MCP calls share an in-memory bounded LRU (`<= 512` files) keyed by normalized
//! path and invalidated whenever `apply_edits` writes or `content_rev` changes. Named CLI
//! sessions (`--session <id>`) persist compact JSON state under the strict-owned
//! `~/.gemini/cache/agy-fast/read-sessions/` directory without touching repository roots.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::utils::fs_utils::{
    create_strict_dir_0700, read_regular_file_nofollow_bounded, resolve_agy_fast_cache_dir,
    resolve_path, verify_real_dir_owned, write_private_file_atomic,
};
use crate::utils::workspace_cache::lock_recover;

/// Maximum distinct files retained in one read session (LRU eviction beyond this bound).
pub(crate) const MAX_TRACKED_FILES: usize = 512;

/// Maximum serialized bytes read from a named disk session file.
const MAX_SESSION_FILE_BYTES: u64 = 512 * 1024;

/// Maximum length of a validated named session identifier.
const MAX_SESSION_ID_LEN: usize = 64;

/// Contiguous inclusive line segment produced when partitioning a slice request against
/// previously emitted lines in the active session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RangeSegment {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) already_seen: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TrackedFile {
    rev: String,
    ranges: Vec<(usize, usize)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedSession {
    version: u32,
    files: Vec<(String, TrackedFile)>,
}

#[derive(Debug, Clone, Default)]
struct TrackedIntervals {
    rev: String,
    ranges: BTreeMap<usize, usize>,
}

/// Bounded LRU map of normalized file paths to revision-stamped emitted line intervals.
#[derive(Debug, Clone, Default)]
pub(crate) struct ReadSession {
    files: IndexMap<String, TrackedIntervals>,
}

pub(crate) type SharedReadSession = Arc<Mutex<ReadSession>>;
static DEFAULT_SESSION: LazyLock<SharedReadSession> = LazyLock::new(SharedReadSession::default);

fn norm_session_path_for(abs_path: &Path, case_insensitive: bool) -> String {
    let resolved = resolve_path(&abs_path.to_string_lossy(), None)
        .to_string_lossy()
        .into_owned();
    if case_insensitive {
        resolved.to_lowercase()
    } else {
        resolved
    }
}

fn norm_session_path(abs_path: &Path) -> String {
    norm_session_path_for(abs_path, cfg!(any(windows, target_os = "macos")))
}

/// Validate a named read session identifier (`[A-Za-z0-9._-]{1,64}`, rejecting `.` and `..`).
pub(crate) fn validate_session_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_SESSION_ID_LEN
        || trimmed == "."
        || trimmed == ".."
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(
            "Error: 'session' must be 1-64 ASCII characters in [A-Za-z0-9._-] (not '.' or '..')."
                .to_owned(),
        );
    }
    Ok(trimmed.to_owned())
}

impl ReadSession {
    /// Returns `true` when `[start, end]` was already emitted for `abs_path` at `rev`.
    #[must_use]
    pub(crate) fn is_covered(
        &mut self,
        abs_path: &Path,
        rev: &str,
        start: usize,
        end: usize,
    ) -> bool {
        if rev.is_empty() || start == 0 || start > end {
            return false;
        }
        let key = norm_session_path(abs_path);
        let Some(entry) = self.files.get(&key) else {
            return false;
        };
        if entry.rev != rev {
            return false;
        }
        let covered = entry
            .ranges
            .range(..=start)
            .next_back()
            .is_some_and(|(_, &ie)| ie >= end);
        if covered {
            self.touch(&key);
        }
        covered
    }

    /// Partition inclusive `[start, end]` into contiguous seen/unseen segments against
    /// intervals already recorded for `(abs_path, rev)`.
    #[must_use]
    pub(crate) fn partition_range(
        &mut self,
        abs_path: &Path,
        rev: &str,
        start: usize,
        end: usize,
    ) -> Vec<RangeSegment> {
        if start == 0 || start > end {
            return Vec::new();
        }
        if rev.is_empty() {
            return vec![RangeSegment {
                start,
                end,
                already_seen: false,
            }];
        }
        let key = norm_session_path(abs_path);
        let Some(entry) = self.files.get(&key).filter(|item| item.rev == rev) else {
            return vec![RangeSegment {
                start,
                end,
                already_seen: false,
            }];
        };

        let segments = Self::segments(entry, start, end);
        if segments.iter().any(|seg| seg.already_seen) {
            self.touch(&key);
        }
        segments
    }

    fn touch(&mut self, key: &str) {
        if let Some(index) = self.files.get_index_of(key) {
            self.files.move_index(index, self.files.len() - 1);
        }
    }

    fn segments(entry: &TrackedIntervals, start: usize, end: usize) -> Vec<RangeSegment> {
        let mut out = Vec::new();
        let mut cursor = start;

        if let Some((_, &prev_end)) = entry.ranges.range(..=start).next_back()
            && prev_end >= cursor
        {
            let seen_end = prev_end.min(end);
            out.push(RangeSegment {
                start: cursor,
                end: seen_end,
                already_seen: true,
            });
            if seen_end == end {
                return out;
            }
            cursor = seen_end.saturating_add(1);
        }

        for (&is, &ie) in entry.ranges.range(cursor..) {
            if is > end {
                break;
            }
            if is > cursor {
                out.push(RangeSegment {
                    start: cursor,
                    end: is - 1,
                    already_seen: false,
                });
            }
            let seen_end = ie.min(end);
            out.push(RangeSegment {
                start: is,
                end: seen_end,
                already_seen: true,
            });
            if seen_end == end {
                return out;
            }
            cursor = seen_end.saturating_add(1);
        }

        if cursor <= end {
            out.push(RangeSegment {
                start: cursor,
                end,
                already_seen: false,
            });
        }
        out
    }

    /// Record that inclusive `[start, end]` was actually emitted for `abs_path` at `rev`.
    pub(crate) fn record_emitted(&mut self, abs_path: &Path, rev: &str, start: usize, end: usize) {
        if rev.is_empty() || start == 0 || start > end {
            return;
        }
        let key = norm_session_path(abs_path);
        let mut entry = self.files.shift_remove(&key).unwrap_or_default();
        if entry.rev != rev {
            rev.clone_into(&mut entry.rev);
            entry.ranges.clear();
        }
        merge_interval(&mut entry.ranges, start, end);
        while self.files.len() >= MAX_TRACKED_FILES {
            self.files.shift_remove_index(0);
        }
        self.files.insert(key, entry);
    }

    /// Evict tracked state for any path written by `apply_edits`.
    pub(crate) fn invalidate_paths(&mut self, paths: &[PathBuf]) {
        for path in paths {
            let key = norm_session_path(path);
            self.files.shift_remove(&key);
        }
    }

    /// Clear all tracked file entries.
    pub(crate) fn clear(&mut self) {
        self.files.clear();
    }

    fn to_persisted(&self) -> PersistedSession {
        let files = self
            .files
            .iter()
            .map(|(path, tracked)| {
                (
                    path.clone(),
                    TrackedFile {
                        rev: tracked.rev.clone(),
                        ranges: tracked.ranges.iter().map(|(&s, &e)| (s, e)).collect(),
                    },
                )
            })
            .collect();
        PersistedSession { version: 1, files }
    }

    fn from_persisted(persisted: PersistedSession) -> Self {
        let mut session = Self::default();
        if persisted.version != 1 {
            return session;
        }
        let start_idx = persisted.files.len().saturating_sub(MAX_TRACKED_FILES);
        for (path, tracked) in persisted.files.into_iter().skip(start_idx) {
            if path.is_empty() || tracked.rev.is_empty() {
                continue;
            }
            let norm_key = norm_session_path(Path::new(&path));
            let mut ranges = BTreeMap::new();
            for (start, end) in tracked.ranges {
                if start >= 1 && start <= end {
                    merge_interval(&mut ranges, start, end);
                }
            }
            if !ranges.is_empty() {
                session.files.insert(
                    norm_key,
                    TrackedIntervals {
                        rev: tracked.rev,
                        ranges,
                    },
                );
            }
        }
        session
    }
}

fn merge_interval(ranges: &mut BTreeMap<usize, usize>, start: usize, end: usize) {
    let mut new_start = start;
    let mut new_end = end;
    if let Some((&ps, &pe)) = ranges.range(..=new_start).next_back()
        && pe.saturating_add(1) >= new_start
    {
        new_start = ps;
        new_end = new_end.max(pe);
        ranges.remove(&ps);
    }
    while let Some((&ns, &ne)) = ranges.range(new_start..).next() {
        if ns > new_end.saturating_add(1) {
            break;
        }
        new_end = new_end.max(ne);
        ranges.remove(&ns);
    }
    ranges.insert(new_start, new_end);
}

/// Active read session handle for one `read_slices` invocation.
pub(crate) enum ActiveReadSession {
    InMemory {
        shared: SharedReadSession,
        pending: ReadSession,
    },
    NamedDisk {
        id: String,
        state: ReadSession,
        dirty: bool,
    },
    /// Named session supplied with `delta: false`: avoids creating or mutating disk files.
    Noop,
}

impl ActiveReadSession {
    pub(crate) fn open(
        session_id: Option<&str>,
        delta: bool,
        shared: Option<SharedReadSession>,
    ) -> Self {
        if !delta {
            return Self::Noop;
        }
        let Some(id) = session_id else {
            return Self::InMemory {
                shared: shared.unwrap_or_else(|| Arc::clone(&DEFAULT_SESSION)),
                pending: ReadSession::default(),
            };
        };
        let state = load_disk_session(id).unwrap_or_default();
        Self::NamedDisk {
            id: id.to_owned(),
            state,
            dirty: false,
        }
    }

    #[must_use]
    pub(crate) fn is_covered(
        &mut self,
        abs_path: &Path,
        rev: &str,
        start: usize,
        end: usize,
    ) -> bool {
        match self {
            Self::InMemory { shared, .. } => {
                lock_recover(shared).is_covered(abs_path, rev, start, end)
            }
            Self::NamedDisk { state, dirty, .. } => {
                let covered = state.is_covered(abs_path, rev, start, end);
                *dirty |= covered;
                covered
            }
            Self::Noop => false,
        }
    }

    #[must_use]
    pub(crate) fn partition_range(
        &mut self,
        abs_path: &Path,
        rev: &str,
        start: usize,
        end: usize,
    ) -> Vec<RangeSegment> {
        match self {
            Self::InMemory { shared, .. } => {
                lock_recover(shared).partition_range(abs_path, rev, start, end)
            }
            Self::NamedDisk { state, dirty, .. } => {
                let parts = state.partition_range(abs_path, rev, start, end);
                *dirty |= parts.iter().any(|p| p.already_seen);
                parts
            }
            Self::Noop => vec![RangeSegment {
                start,
                end,
                already_seen: false,
            }],
        }
    }

    pub(crate) fn record_emitted(&mut self, abs_path: &Path, rev: &str, start: usize, end: usize) {
        if rev.is_empty() || start == 0 || start > end {
            return;
        }
        match self {
            Self::InMemory { pending, .. } => {
                pending.record_emitted(abs_path, rev, start, end);
            }
            Self::NamedDisk { state, dirty, .. } => {
                state.record_emitted(abs_path, rev, start, end);
                *dirty = true;
            }
            Self::Noop => {}
        }
    }

    /// Publish pending coverage only once the response is delivered.
    pub(crate) fn commit(self) {
        if let Self::InMemory { shared, pending } = self {
            let mut session = lock_recover(&shared);
            for (key, entry) in pending.files {
                for (start, end) in entry.ranges {
                    session.record_emitted(Path::new(&key), &entry.rev, start, end);
                }
            }
        } else if let Self::NamedDisk {
            id,
            state,
            dirty: true,
        } = self
        {
            let _ = save_disk_session(&id, &state);
        }
    }
}

/// Evict in-memory delta state for files modified by `apply_edits`.
pub(crate) fn invalidate_paths(paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    lock_recover(&DEFAULT_SESSION).invalidate_paths(paths);
}

/// Clear the shared in-memory read session.
pub(crate) fn clear() {
    lock_recover(&DEFAULT_SESSION).clear();
}

fn load_disk_session(session_id: &str) -> Option<ReadSession> {
    let resolved = resolve_agy_fast_cache_dir::<std::collections::hash_map::RandomState>(
        None,
        Some("read-sessions"),
        true,
    )?;
    if !resolved
        .strict_dirs
        .iter()
        .all(|d| verify_real_dir_owned(d))
    {
        return None;
    }
    let real_dir = std::fs::canonicalize(&resolved.target_dir).ok()?;
    if !verify_real_dir_owned(&real_dir) {
        return None;
    }
    let path = real_dir.join(format!("{session_id}.json"));
    let bytes = read_regular_file_nofollow_bounded(&path, MAX_SESSION_FILE_BYTES, true).ok()?;
    let persisted: PersistedSession = serde_json::from_slice(&bytes).ok()?;
    Some(ReadSession::from_persisted(persisted))
}

fn save_disk_session(session_id: &str, session: &ReadSession) -> Result<(), ()> {
    let resolved = resolve_agy_fast_cache_dir::<std::collections::hash_map::RandomState>(
        None,
        Some("read-sessions"),
        true,
    )
    .ok_or(())?;
    let real_dir = create_strict_dir_0700(&resolved.target_dir, &resolved.strict_dirs).ok_or(())?;
    let payload = serde_json::to_vec(&session.to_persisted()).map_err(|_| ())?;
    if u64::try_from(payload.len()).unwrap_or(u64::MAX) > MAX_SESSION_FILE_BYTES {
        return Err(());
    }
    write_private_file_atomic(&real_dir, &format!("{session_id}.json"), &payload).map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_adjacent_and_overlapping_intervals() {
        let mut session = ReadSession::default();
        let path = Path::new("/tmp/read_session_merge.rs");
        session.record_emitted(path, "abc123456789", 1, 10);
        session.record_emitted(path, "abc123456789", 11, 20);
        session.record_emitted(path, "abc123456789", 15, 25);

        assert!(session.is_covered(path, "abc123456789", 1, 25));
        assert!(session.is_covered(path, "abc123456789", 5, 18));
        assert!(!session.is_covered(path, "abc123456789", 1, 26));
        assert!(!session.is_covered(path, "differentrev", 1, 25));
    }

    #[test]
    fn partitions_partial_overlaps_cleanly() {
        let mut session = ReadSession::default();
        let path = Path::new("/tmp/read_session_part.rs");
        session.record_emitted(path, "rev111111111", 5, 10);
        session.record_emitted(path, "rev111111111", 20, 25);

        assert_eq!(
            session.partition_range(path, "rev111111111", 1, 30),
            vec![
                RangeSegment {
                    start: 1,
                    end: 4,
                    already_seen: false
                },
                RangeSegment {
                    start: 5,
                    end: 10,
                    already_seen: true
                },
                RangeSegment {
                    start: 11,
                    end: 19,
                    already_seen: false
                },
                RangeSegment {
                    start: 20,
                    end: 25,
                    already_seen: true
                },
                RangeSegment {
                    start: 26,
                    end: 30,
                    already_seen: false
                },
            ]
        );
        assert_eq!(
            session.partition_range(path, "rev111111111", 6, 9),
            vec![RangeSegment {
                start: 6,
                end: 9,
                already_seen: true
            }]
        );
        assert_eq!(
            session.partition_range(path, "rev222222222", 6, 9),
            vec![RangeSegment {
                start: 6,
                end: 9,
                already_seen: false
            }]
        );
    }

    #[test]
    fn covered_reads_refresh_recency() {
        let mut session = ReadSession::default();
        for i in 0..MAX_TRACKED_FILES {
            session.record_emitted(Path::new(&i.to_string()), "rev", 1, 2);
        }
        assert!(session.is_covered(Path::new("0"), "rev", 1, 2));
        assert!(session.partition_range(Path::new("1"), "rev", 2, 4)[0].already_seen);
        session.record_emitted(Path::new("new"), "rev", 1, 2);
        assert!(!session.is_covered(Path::new("2"), "rev", 1, 2));
    }

    #[test]
    fn evicts_oldest_file_past_lru_cap_and_invalidates() {
        let mut session = ReadSession::default();
        for i in 0..=MAX_TRACKED_FILES {
            let path = PathBuf::from(format!("/tmp/lru_file_{i}.rs"));
            session.record_emitted(&path, "rev000000000", 1, 5);
        }
        assert_eq!(session.files.len(), MAX_TRACKED_FILES);
        assert!(!session.is_covered(Path::new("/tmp/lru_file_0.rs"), "rev000000000", 1, 5));
        let newest = PathBuf::from(format!("/tmp/lru_file_{MAX_TRACKED_FILES}.rs"));
        assert!(session.is_covered(&newest, "rev000000000", 1, 5));

        session.invalidate_paths(std::slice::from_ref(&newest));
        assert!(!session.is_covered(&newest, "rev000000000", 1, 5));
    }

    #[test]
    fn normalizes_windows_and_case_insensitive_paths_consistently() {
        let upper = Path::new("C:/Repo/Src/Auth.RS");
        let lower = Path::new("c:/repo/src/auth.rs");
        assert_eq!(
            norm_session_path_for(upper, true),
            norm_session_path_for(lower, true)
        );
        assert_ne!(
            norm_session_path_for(upper, false),
            norm_session_path_for(lower, false)
        );
    }

    #[test]
    fn validates_session_ids() {
        assert!(validate_session_id("agent-1_ok.test").is_ok());
        assert!(validate_session_id("").is_err());
        assert!(validate_session_id(".").is_err());
        assert!(validate_session_id("..").is_err());
        assert!(validate_session_id("../escape").is_err());
        assert!(validate_session_id("bad/slash").is_err());
        assert!(validate_session_id(&"a".repeat(MAX_SESSION_ID_LEN + 1)).is_err());
    }
}
