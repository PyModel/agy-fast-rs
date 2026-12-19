//! Optional, disposable postings for the next process. Only the current walk supplies paths to open.
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::{FILE_INDEX_MAX_FILES, PostingBatch};
use crate::utils::fs_utils::{
    create_strict_dir_0700, read_regular_file_nofollow_bounded, verify_real_dir_owned,
};
use crate::utils::swarm_rules::resolve_swarm_rules_cache_dir;
use crate::utils::trigram::MAX_POSTINGS;

const MAX_BYTES: u64 = 8 * 1024 * 1024;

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
        let root = root.canonicalize().ok()?;
        if !verify_real_dir_owned(base)
            || base.metadata().ok()?.mode() & 0o077 != 0
            || base
                .canonicalize()
                .ok()?
                .join("index-cache")
                .starts_with(&root)
        {
            return None;
        }
        let dir = create_strict_dir_0700(&base.join("index-cache"), &[base.to_path_buf()])?;
        let root_hash: [u8; 32] = Sha256::digest(root.as_os_str().as_encoded_bytes()).into();
        // Four slots bound storage across workspaces. Collisions are cache misses.
        let slot = root_hash[0] % 4;
        Some(Self {
            path: dir.join(format!("v1-{slot}.bin")),
            root_hash,
        })
    }

    pub(super) fn load(&self) -> Option<PostingBatch> {
        let raw = read_regular_file_nofollow_bounded(&self.path, MAX_BYTES, true).ok()?;
        let (digest, data) = raw.split_at_checked(32)?;
        if data.get(..32)? != self.root_hash || Sha256::digest(data).as_slice() != digest {
            return None;
        }
        let entries: PostingBatch = serde_json::from_slice(data.get(32..)?).ok()?;
        if entries.len() > FILE_INDEX_MAX_FILES
            || entries
                .iter()
                .filter_map(|(_, _, tris)| tris.as_ref())
                .map(Vec::len)
                .sum::<usize>()
                > MAX_POSTINGS
        {
            return None;
        }
        Some(entries)
    }

    pub(super) fn save_workspace(&self, root: &Path, generation: u64) -> Option<()> {
        // Take snapshots in publication order, outside the critical section for edits.
        static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _writer = super::lock_recover(&WRITER);
        let key = super::norm_cache_path(&super::resolve_path(&root.to_string_lossy(), None));
        let entries = super::lock_recover(&super::TRIGRAM_CACHE)
            .get(&key)?
            .1
            .snapshot();
        self.save(&entries, generation)
    }

    fn save(&self, entries: &PostingBatch, generation: u64) -> Option<()> {
        let mut data = self.root_hash.to_vec();
        serde_json::to_writer(&mut data, entries).ok()?;
        if data.len() as u64 + 32 > MAX_BYTES {
            return None;
        }
        let mut file = tempfile::NamedTempFile::new_in(self.path.parent()?).ok()?;
        file.write_all(&Sha256::digest(&data)).ok()?;
        file.write_all(&data).ok()?;
        let _guard = super::lock_recover(&super::TRIGRAM_CACHE);
        if super::current_trigram_gen() != generation {
            return None;
        }
        file.persist(&self.path).ok()?;
        Some(())
    }
}

#[test]
fn catalog_rejects_corruption_symlinks_and_in_tree_storage()
-> Result<(), Box<dyn std::error::Error>> {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    let base = tempfile::tempdir()?;
    let root = tempfile::tempdir()?;
    fs::set_permissions(base.path(), fs::Permissions::from_mode(0o700))?;
    assert!(Catalog::new(base.path(), base.path()).is_none());
    let cache = Catalog::new(base.path(), root.path()).ok_or("missing catalog")?;
    assert!(Catalog::new(base.path(), &base.path().join("index-cache")).is_none());
    let source = root.path().join("source.rs");
    fs::write(&source, "abc")?;
    fs::File::open(&source)?
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(1500))?;
    let stamp = super::FileStamp::read(&source).ok_or("missing stamp")?;
    let batch = vec![("source.rs".to_owned(), stamp, Some(vec![42]))];
    cache
        .save(&batch, super::current_trigram_gen())
        .ok_or("cache write")?;
    assert!(cache.save(&Vec::new(), u64::MAX).is_none());
    assert_eq!(cache.load(), Some(batch));
    let mut data = fs::read(&cache.path)?;
    data[0] ^= 1;
    fs::write(&cache.path, data)?;
    assert!(cache.load().is_none());
    fs::remove_file(&cache.path)?;
    symlink(&source, &cache.path)?;
    assert!(cache.load().is_none());
    Ok(())
}
