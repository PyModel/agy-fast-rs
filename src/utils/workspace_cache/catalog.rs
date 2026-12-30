//! Optional, disposable content index for the next process. Only the current walk supplies paths
//! to open, and every entry is checked against its file before use.
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use super::FILE_INDEX_MAX_FILES;
use crate::utils::fs_utils::{
    create_strict_dir_0700, is_owned_by_current_user, open_regular_file_sync,
    read_regular_file_nofollow_bounded, verify_real_dir_owned,
};
use crate::utils::swarm_rules::resolve_swarm_rules_cache_dir;
use crate::utils::trigram::{FileStamp, IndexedContents, IndexedFile};

const MAX_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum workspace catalogs kept on disk under LRU eviction.
pub(super) const MAX_SLOTS: usize = 32;
const SLOT_PREFIX: &str = "v4-";
const LEGACY_PREFIX: &str = "v3-";
const SLOT_SUFFIX: &str = ".bin";
/// 128 bits (16 bytes -> 32 lowercase hex characters) of SHA-256 avoid cross-workspace collisions.
const SLOT_HASH_BYTES: usize = 16;
const SLOT_HEX_LEN: usize = SLOT_HASH_BYTES * 2;

type Entry = (String, FileStamp, IndexedContents);

pub(super) struct Catalog {
    path: PathBuf,
    root_hash: [u8; 32],
}

pub(super) fn location(root: &Path) -> Option<Catalog> {
    let base = resolve_swarm_rules_cache_dir(None)?;
    Catalog::new(&base, root)
}

impl Catalog {
    fn new(base: &Path, root: &Path) -> Option<Self> {
        let canon_root = root.canonicalize().ok()?;
        if !verify_real_dir_owned(base) || base.metadata().ok()?.mode() & 0o077 != 0 {
            return None;
        }
        let canon_base = base.canonicalize().ok()?;
        let cache_dir = canon_base.join("index-cache");
        if cache_dir.starts_with(&canon_root) || canon_root.starts_with(&cache_dir) {
            return None;
        }
        let dir = create_strict_dir_0700(&base.join("index-cache"), &[base.to_path_buf()])?;
        let root_hash: [u8; 32] = Sha256::digest(canon_root.as_os_str().as_encoded_bytes()).into();
        let slot_id = hex::encode(root_hash.get(..SLOT_HASH_BYTES)?);
        Some(Self {
            path: dir.join(format!("{SLOT_PREFIX}{slot_id}{SLOT_SUFFIX}")),
            root_hash,
        })
    }

    pub(super) fn load(&self) -> Option<Vec<(String, IndexedFile)>> {
        let raw = read_regular_file_nofollow_bounded(&self.path, MAX_BYTES, true).ok()?;
        let (digest, data) = raw.split_at_checked(32)?;
        if data.get(..32)? != self.root_hash || Sha256::digest(data).as_slice() != digest {
            return None;
        }
        let entries: Vec<Entry> = serde_json::from_slice(data.get(32..)?).ok()?;
        let files = (entries.len() <= FILE_INDEX_MAX_FILES).then(|| {
            entries
                .into_iter()
                .map(|(rel, stamp, contents)| {
                    let stamp = Some(stamp);
                    (rel, IndexedFile { stamp, contents })
                })
                .collect()
        })?;
        touch_slot_mtime(&self.path);
        Some(files)
    }

    /// Writes as many of `files` as fit and enforces the bounded LRU slot cap. A partial catalog
    /// only means more files to read.
    pub(super) fn save(&self, files: Vec<(String, IndexedFile)>) -> Option<()> {
        self.save_with_max_slots(files, MAX_SLOTS)
    }

    fn save_with_max_slots(
        &self,
        files: Vec<(String, IndexedFile)>,
        max_slots: usize,
    ) -> Option<()> {
        // Serialize writers so that the last one to start is the last one to publish.
        static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _writer = super::lock_recover(&WRITER);
        let mut data = self.root_hash.to_vec();
        data.push(b'[');
        let stamped = files
            .into_iter()
            .filter_map(|(rel, file)| Some((rel, file.stamp?, file.contents)));
        let mut scratch = Vec::new();
        for entry in stamped.take(FILE_INDEX_MAX_FILES) {
            let entry: Entry = entry;
            scratch.clear();
            serde_json::to_writer(&mut scratch, &entry).ok()?;
            let projected =
                u64::try_from(data.len().saturating_add(scratch.len()).saturating_add(34))
                    .unwrap_or(u64::MAX);
            if projected > MAX_BYTES {
                break;
            }
            if data.len() > 33 {
                data.push(b',');
            }
            data.extend_from_slice(&scratch);
        }
        data.push(b']');
        let dir = self.path.parent()?;
        let mut file = tempfile::NamedTempFile::new_in(dir).ok()?;
        file.write_all(&Sha256::digest(&data)).ok()?;
        file.write_all(&data).ok()?;
        file.persist(&self.path).ok()?;
        if let Some(keep_name) = self.path.file_name() {
            prune_slots(dir, keep_name, max_slots);
        }
        Some(())
    }
}

fn touch_slot_mtime(path: &Path) {
    if let Ok((file, meta)) = open_regular_file_sync(path, true)
        && is_owned_by_current_user(&meta)
    {
        let _ = file.set_modified(SystemTime::now());
    }
}

fn is_active_slot_name(name: &str) -> bool {
    name.strip_prefix(SLOT_PREFIX)
        .and_then(|rest| rest.strip_suffix(SLOT_SUFFIX))
        .is_some_and(|hex_id| {
            hex_id.len() == SLOT_HEX_LEN && hex_id.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

fn is_legacy_slot_name(name: &str) -> bool {
    name.strip_prefix(LEGACY_PREFIX)
        .and_then(|rest| rest.strip_suffix(SLOT_SUFFIX))
        .is_some_and(|slot| !slot.is_empty() && slot.bytes().all(|b| b.is_ascii_digit()))
}

fn prune_slots(dir: &Path, keep_name: &OsStr, max_slots: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut others: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        if file_name == keep_name {
            continue;
        }
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let is_active = is_active_slot_name(name);
        let is_legacy = !is_active && is_legacy_slot_name(name);
        if !is_active && !is_legacy {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || !is_owned_by_current_user(&meta) {
            continue;
        }
        if is_legacy {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        others.push((modified, path));
    }
    let allowed_others = max_slots.saturating_sub(1);
    if others.len() <= allowed_others {
        return;
    }
    others.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let to_remove = others.len().saturating_sub(allowed_others);
    for (_, old_path) in others.into_iter().take(to_remove) {
        let _ = std::fs::remove_file(old_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::Duration;

    fn sample_entry(root: &Path, name: &str) -> Result<IndexedFile, Box<dyn std::error::Error>> {
        let source = root.join(name);
        fs::write(&source, "abc")?;
        fs::File::open(&source)?
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(1500))?;
        let stamp = FileStamp::read(&source).ok_or("missing stamp")?;
        let contents = IndexedContents::Filter(crate::utils::trigram::GramFilter::new(&[42]));
        Ok(IndexedFile {
            stamp: Some(stamp),
            contents,
        })
    }

    #[test]
    fn catalog_rejects_corruption_symlinks_and_in_tree_storage()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = tempfile::tempdir()?;
        let root = tempfile::tempdir()?;
        fs::set_permissions(base.path(), fs::Permissions::from_mode(0o755))?;
        assert!(Catalog::new(base.path(), root.path()).is_none());
        fs::set_permissions(base.path(), fs::Permissions::from_mode(0o700))?;
        assert!(Catalog::new(base.path(), base.path()).is_none());
        let cache = Catalog::new(base.path(), root.path()).ok_or("missing catalog")?;
        assert!(Catalog::new(base.path(), &base.path().join("index-cache")).is_none());
        let file = sample_entry(root.path(), "source.rs")?;
        let files = vec![
            ("source.rs".to_owned(), file.clone()),
            ("other.rs".to_owned(), file),
        ];
        cache.save(files.clone()).ok_or("cache write")?;
        assert_eq!(cache.load(), Some(files));
        let mut data = fs::read(&cache.path)?;
        data[0] ^= 1;
        fs::write(&cache.path, data)?;
        assert!(cache.load().is_none());
        fs::remove_file(&cache.path)?;
        symlink(root.path().join("source.rs"), &cache.path)?;
        assert!(cache.load().is_none());
        Ok(())
    }

    #[test]
    fn catalog_holds_many_worktrees_without_collision_and_evicts_lru()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = tempfile::tempdir()?;
        let roots_parent = tempfile::tempdir()?;
        fs::set_permissions(base.path(), fs::Permissions::from_mode(0o700))?;

        let mut catalogs = Vec::new();
        for idx in 0..16 {
            let ws = roots_parent.path().join(format!("wt_{idx:02}"));
            fs::create_dir(&ws)?;
            let file = sample_entry(&ws, "lib.rs")?;
            let cat = Catalog::new(base.path(), &ws).ok_or("missing catalog")?;
            cat.save(vec![("lib.rs".to_owned(), file.clone())])
                .ok_or("save failed")?;
            catalogs.push((cat, file));
        }
        // All 16 workspaces coexist with zero collisions under MAX_SLOTS = 32.
        for (cat, expected) in &catalogs {
            assert_eq!(
                cat.load(),
                Some(vec![("lib.rs".to_owned(), expected.clone())])
            );
        }

        // Verify strict LRU eviction when exceeding a bounded cap (also verifies legacy v3 cleanup
        // and preservation of unrelated files).
        let lru_base = tempfile::tempdir()?;
        fs::set_permissions(lru_base.path(), fs::Permissions::from_mode(0o700))?;
        let index_dir = lru_base.path().join("index-cache");
        fs::create_dir(&index_dir)?;
        fs::set_permissions(&index_dir, fs::Permissions::from_mode(0o700))?;
        let legacy = index_dir.join("v3-0.bin");
        let unrelated = index_dir.join("keep.txt");
        fs::write(&legacy, b"old-slot")?;
        fs::write(&unrelated, b"user-note")?;

        let mut lru_cats = Vec::new();
        for idx in 0..4 {
            let ws = roots_parent.path().join(format!("lru_{idx:02}"));
            fs::create_dir(&ws)?;
            let file = sample_entry(&ws, "a.rs")?;
            let cat = Catalog::new(lru_base.path(), &ws).ok_or("missing lru catalog")?;
            cat.save_with_max_slots(vec![("a.rs".to_owned(), file.clone())], 4)
                .ok_or("lru save")?;
            // Give each slot a strictly ordered older mtime so load() recency is deterministic.
            let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + idx);
            fs::File::open(&cat.path)?.set_modified(t)?;
            lru_cats.push((cat, file));
        }
        assert!(!legacy.exists(), "legacy v3 slot should be pruned");
        assert!(unrelated.is_file(), "unrelated file must not be touched");

        // Touch slot 0 via load() so slot 1 becomes the least-recently-used entry.
        assert_eq!(
            lru_cats[0].0.load(),
            Some(vec![("a.rs".to_owned(), lru_cats[0].1.clone())])
        );
        let ws_new = roots_parent.path().join("lru_04");
        fs::create_dir(&ws_new)?;
        let file_new = sample_entry(&ws_new, "a.rs")?;
        let cat_new = Catalog::new(lru_base.path(), &ws_new).ok_or("missing new catalog")?;
        cat_new
            .save_with_max_slots(vec![("a.rs".to_owned(), file_new)], 4)
            .ok_or("new save")?;

        assert!(
            lru_cats[0].0.path.is_file(),
            "hot slot 0 must survive LRU eviction"
        );
        assert!(
            !lru_cats[1].0.path.exists(),
            "cold slot 1 must be evicted first"
        );
        assert!(lru_cats[2].0.path.is_file(), "slot 2 must survive");
        assert!(lru_cats[3].0.path.is_file(), "slot 3 must survive");
        assert!(cat_new.path.is_file(), "newly saved slot must exist");
        Ok(())
    }

    #[test]
    fn catalog_default_cap_never_exceeds_max_slots() -> Result<(), Box<dyn std::error::Error>> {
        let base = tempfile::tempdir()?;
        let roots_parent = tempfile::tempdir()?;
        fs::set_permissions(base.path(), fs::Permissions::from_mode(0o700))?;

        let total = MAX_SLOTS + 4;
        for idx in 0..total {
            let ws = roots_parent.path().join(format!("cap_{idx:02}"));
            fs::create_dir(&ws)?;
            let file = sample_entry(&ws, "mod.rs")?;
            let cat = Catalog::new(base.path(), &ws).ok_or("missing catalog")?;
            cat.save(vec![("mod.rs".to_owned(), file)])
                .ok_or("save failed")?;
            let t =
                SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_001_000 + u64::try_from(idx)?);
            fs::File::open(&cat.path)?.set_modified(t)?;
        }
        let slot_files = fs::read_dir(base.path().join("index-cache"))?
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|ft| ft.is_file()))
            .count();
        assert_eq!(slot_files, MAX_SLOTS);
        Ok(())
    }
}
