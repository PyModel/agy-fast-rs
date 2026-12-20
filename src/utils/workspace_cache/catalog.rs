//! Optional, disposable content index for the next process. Only the current walk supplies paths
//! to open, and every entry is checked against its file before use.
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::FILE_INDEX_MAX_FILES;
use crate::utils::fs_utils::{
    create_strict_dir_0700, read_regular_file_nofollow_bounded, verify_real_dir_owned,
};
use crate::utils::swarm_rules::resolve_swarm_rules_cache_dir;
use crate::utils::trigram::{FileStamp, IndexedContents, IndexedFile};

const MAX_BYTES: u64 = 8 * 1024 * 1024;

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
            path: dir.join(format!("v2-{slot}.bin")),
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
        (entries.len() <= FILE_INDEX_MAX_FILES).then(|| {
            entries
                .into_iter()
                .map(|(rel, stamp, contents)| {
                    let stamp = Some(stamp);
                    (rel, IndexedFile { stamp, contents })
                })
                .collect()
        })
    }

    /// Writes as many of `files` as fit. A partial catalog only means more files to read.
    pub(super) fn save(&self, files: Vec<(String, IndexedFile)>) -> Option<()> {
        // Serialize writers so that the last one to start is the last one to publish.
        static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _writer = super::lock_recover(&WRITER);
        let mut data = self.root_hash.to_vec();
        data.push(b'[');
        let stamped = files
            .into_iter()
            .filter_map(|(rel, file)| Some((rel, file.stamp?, file.contents)));
        for entry in stamped.take(FILE_INDEX_MAX_FILES) {
            let entry: Entry = entry;
            let json = serde_json::to_vec(&entry).ok()?;
            if (data.len() + json.len()) as u64 + 34 > MAX_BYTES {
                break;
            }
            if data.len() > 33 {
                data.push(b',');
            }
            data.extend(json);
        }
        data.push(b']');
        let mut file = tempfile::NamedTempFile::new_in(self.path.parent()?).ok()?;
        file.write_all(&Sha256::digest(&data)).ok()?;
        file.write_all(&data).ok()?;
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
    let stamp = FileStamp::read(&source).ok_or("missing stamp")?;
    let contents = IndexedContents::Filter(crate::utils::trigram::GramFilter::new(&[42]));
    let file = IndexedFile {
        stamp: Some(stamp),
        contents,
    };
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
    symlink(&source, &cache.path)?;
    assert!(cache.load().is_none());
    Ok(())
}
