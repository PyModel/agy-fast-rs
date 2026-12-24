//! Optional, disposable Unix disk persistence for the CSR call graph
//! (`AGY_FAST_INDEX_DISK_CACHE=1`).
//!
//! Mirrors `workspace_cache/catalog.rs` security invariants:
//! - Requires an existing private (`0o700`), current-user-owned cache base directory
//!   strictly outside the indexed workspace root.
//! - Bounds storage to four rotating slots (`v1-{0..3}.json`) with full SHA-256 root &
//!   payload integrity verification.
//! - Serializes writers via a process-local mutex and writes atomically with `0o600` + `O_NOFOLLOW`.
//! - On load, reconstructs fingerprint-stamped `CachedGraphFile` entries so the normal
//!   walk-and-fingerprint validator verifies freshness before trusting any persisted graph.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::utils::fs_utils::{
    FileFingerprint, create_strict_dir_0700, read_regular_file_nofollow_bounded,
    verify_real_dir_owned, write_private_file_atomic,
};
use crate::utils::swarm_rules::resolve_swarm_rules_cache_dir;
use crate::utils::workspace_cache::{lock_recover, norm_cache_path};

use super::build::CachedGraphFile;
use super::extract::{ExtractedFile, ExtractedSymbol};
use super::schema::{CallGraph, GRAPH_SCHEMA_VERSION};

const MAX_DISK_GRAPH_BYTES: u64 = 24 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PersistedFileStamp {
    pub(super) mtime_ms: u128,
    pub(super) ctime_ms: u128,
    pub(super) mtime_nsec: u32,
    pub(super) ctime_nsec: i64,
    pub(super) size: u64,
    pub(super) ino: u64,
    pub(super) dev: u64,
    pub(super) racy: bool,
}

impl PersistedFileStamp {
    pub(super) const fn from_cached(cached: &CachedGraphFile) -> Self {
        Self {
            mtime_ms: cached.fingerprint.mtime_ms,
            ctime_ms: cached.fingerprint.ctime_ms,
            mtime_nsec: cached.fingerprint.mtime_nsec,
            ctime_nsec: cached.fingerprint.ctime_nsec,
            size: cached.fingerprint.size,
            ino: cached.fingerprint.ino,
            dev: cached.fingerprint.dev,
            racy: cached.racy,
        }
    }

    const fn to_fingerprint(&self) -> FileFingerprint {
        FileFingerprint {
            mtime_ms: self.mtime_ms,
            ctime_ms: self.ctime_ms,
            mtime_nsec: self.mtime_nsec,
            ctime_nsec: self.ctime_nsec,
            size: self.size,
            ino: self.ino,
            dev: self.dev,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct PersistedGraphPayload {
    graph: CallGraph,
    stamps: Vec<PersistedFileStamp>,
}

#[derive(Serialize, Deserialize)]
struct PersistedGraphEnvelope {
    version: u32,
    root_hash_hex: String,
    payload_sha256: String,
    payload_json: String,
}

pub(super) struct GraphDiskCache {
    dir: PathBuf,
    file_name: String,
    path: PathBuf,
    root_hash: [u8; 32],
}

pub(super) fn location(root: &Path) -> Option<GraphDiskCache> {
    let base = resolve_swarm_rules_cache_dir(None)?;
    GraphDiskCache::new(&base, root)
}

impl GraphDiskCache {
    pub(super) fn new(base: &Path, root: &Path) -> Option<Self> {
        let canon_root = root.canonicalize().ok()?;
        let canon_base = base.canonicalize().ok()?;
        let graphs_dir = canon_base.join("graphs");
        if !verify_real_dir_owned(base)
            || base.metadata().ok()?.mode() & 0o077 != 0
            || graphs_dir.starts_with(&canon_root)
            || canon_root.starts_with(&graphs_dir)
        {
            return None;
        }
        let dir = create_strict_dir_0700(&base.join("graphs"), &[base.to_path_buf()])?;
        let root_hash: [u8; 32] = Sha256::digest(canon_root.as_os_str().as_encoded_bytes()).into();
        // Four rotating slots bound storage across workspaces; collisions are safe cache misses.
        let slot = root_hash[0] % 4;
        let file_name = format!("v1-{slot}.json");
        let path = dir.join(&file_name);
        Some(Self {
            dir,
            file_name,
            path,
            root_hash,
        })
    }

    pub(super) fn save(
        &self,
        graph: &CallGraph,
        files: &IndexMap<String, CachedGraphFile>,
    ) -> Result<(), String> {
        static WRITER: Mutex<()> = Mutex::new(());
        let _writer = lock_recover(&WRITER);

        if files.len() != graph.files.len() {
            return Ok(());
        }
        let stamps: Vec<PersistedFileStamp> = files
            .values()
            .map(PersistedFileStamp::from_cached)
            .collect();
        let payload = PersistedGraphPayload {
            graph: graph.clone(),
            stamps,
        };
        let payload_json = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
        let payload_sha256 = hex::encode(Sha256::digest(payload_json.as_bytes()));
        let envelope = PersistedGraphEnvelope {
            version: GRAPH_SCHEMA_VERSION,
            root_hash_hex: hex::encode(self.root_hash),
            payload_sha256,
            payload_json,
        };
        let encoded = serde_json::to_vec(&envelope).map_err(|e| e.to_string())?;
        if u64::try_from(encoded.len()).unwrap_or(u64::MAX) > MAX_DISK_GRAPH_BYTES {
            return Ok(());
        }
        write_private_file_atomic(&self.dir, &self.file_name, &encoded).map_err(|e| e.to_string())
    }

    pub(super) fn load(
        &self,
        root: &Path,
    ) -> Option<(IndexMap<String, CachedGraphFile>, CallGraph)> {
        let bytes =
            read_regular_file_nofollow_bounded(&self.path, MAX_DISK_GRAPH_BYTES, true).ok()?;
        let envelope: PersistedGraphEnvelope = serde_json::from_slice(&bytes).ok()?;
        if envelope.version != GRAPH_SCHEMA_VERSION
            || envelope.root_hash_hex != hex::encode(self.root_hash)
        {
            return None;
        }
        let expected = hex::encode(Sha256::digest(envelope.payload_json.as_bytes()));
        if expected != envelope.payload_sha256 {
            return None;
        }
        let payload: PersistedGraphPayload = serde_json::from_str(&envelope.payload_json).ok()?;
        payload.graph.validate().ok()?;
        if payload.stamps.len() != payload.graph.files.len() {
            return None;
        }
        let files = reconstruct_cached_files(root, &payload.graph, &payload.stamps)?;
        Some((files, payload.graph))
    }
}

fn reconstruct_cached_files(
    root: &Path,
    graph: &CallGraph,
    stamps: &[PersistedFileStamp],
) -> Option<IndexMap<String, CachedGraphFile>> {
    let file_count = graph.files.len();
    let mut symbols_by_file: Vec<Vec<ExtractedSymbol>> = vec![Vec::new(); file_count];
    for (idx, sym) in graph.symbols.iter().enumerate() {
        let file_idx = usize::try_from(sym.file_id).ok()?;
        let start = usize::try_from(*graph.raw_call_offsets.get(idx)?).ok()?;
        let end = usize::try_from(*graph.raw_call_offsets.get(idx + 1)?).ok()?;
        let raw_calls = graph.raw_call_names.get(start..end)?.to_vec();
        symbols_by_file.get_mut(file_idx)?.push(ExtractedSymbol {
            kind: sym.kind.clone(),
            is_inline_test: sym.is_inline_test,
            name: sym.name.clone(),
            signature: sym.signature.clone(),
            start_line: sym.start_line,
            end_line: sym.end_line,
            raw_calls,
        });
    }

    let mut imports_by_file: Vec<Vec<(u32, String)>> = vec![Vec::new(); file_count];
    for imp in &graph.imports {
        let file_idx = usize::try_from(imp.file_id).ok()?;
        imports_by_file
            .get_mut(file_idx)?
            .push((imp.line, imp.signature.clone()));
    }

    let mut map = IndexMap::with_capacity(file_count);
    for (idx, (((gfile, stamp), symbols), imports)) in graph
        .files
        .iter()
        .zip(stamps.iter())
        .zip(symbols_by_file)
        .zip(imports_by_file)
        .enumerate()
    {
        let _ = idx;
        let decoded = hex::decode(&gfile.hash).ok()?;
        let content_hash: [u8; 32] = decoded.try_into().ok()?;
        let extracted = ExtractedFile {
            rel_path: gfile.path.clone(),
            language: gfile.language.clone(),
            line_count: gfile.line_count,
            hash_hex: gfile.hash.clone(),
            symbols,
            imports,
        };
        let approx_bytes = extracted.approx_bytes().saturating_add(96);
        let file_key = norm_cache_path(&root.join(&gfile.path));
        map.insert(
            file_key,
            CachedGraphFile {
                fingerprint: stamp.to_fingerprint(),
                racy: stamp.racy,
                content_hash,
                extracted,
                approx_bytes,
            },
        );
    }
    Some(map)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;
    use crate::utils::workspace_cache::call_graph::build::build_or_refresh_workspace_graph;

    #[test]
    fn disk_cache_enforces_private_dir_confinement_and_integrity()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = tempfile::tempdir()?;
        let root = tempfile::tempdir()?;
        fs::set_permissions(base.path(), fs::Permissions::from_mode(0o755))?;
        assert!(
            GraphDiskCache::new(base.path(), root.path()).is_none(),
            "world/group-readable base dir must be refused"
        );

        fs::set_permissions(base.path(), fs::Permissions::from_mode(0o700))?;
        assert!(
            GraphDiskCache::new(base.path(), base.path()).is_none(),
            "cache dir inside search root must be refused"
        );
        assert!(
            GraphDiskCache::new(base.path(), &base.path().join("graphs")).is_none(),
            "root equal to graphs dir must be refused"
        );

        fs::create_dir_all(root.path().join("src"))?;
        fs::write(
            root.path().join("src/lib.rs"),
            "pub fn leaf() -> u32 { 1 }\npub fn caller() -> u32 { leaf() }\n#[test]\nfn checks_leaf() { leaf(); }\n",
        )?;
        let built = build_or_refresh_workspace_graph(
            root.path(),
            None,
            &std::collections::HashSet::new(),
            5_000,
        )?
        .ok_or("expected cold build")?;

        let cache = GraphDiskCache::new(base.path(), root.path()).ok_or("expected valid cache")?;
        cache.save(&built.graph, &built.files)?;

        let (loaded_files, loaded_graph) = cache
            .load(root.path())
            .ok_or("expected valid roundtrip load")?;
        assert_eq!(loaded_graph, built.graph);
        assert_eq!(loaded_files.len(), built.files.len());
        let test_id = loaded_graph.resolve_symbol("checks_leaf", None, None)?;
        assert!(loaded_graph.is_test_symbol(test_id));
        let restored = loaded_files.values().next().ok_or("missing source file")?;
        assert!(
            restored
                .extracted
                .symbols
                .iter()
                .any(|s| s.name == "checks_leaf" && s.is_inline_test)
        );

        // Cold reload into validator returns None when workspace is unchanged, and rebuilds
        // cleanly when a file changes on disk.
        let unchanged = build_or_refresh_workspace_graph(
            root.path(),
            Some(&loaded_files),
            &std::collections::HashSet::new(),
            5_000,
        )?;
        assert!(
            unchanged.is_none(),
            "persisted graph matching disk must skip rebuild"
        );
        fs::write(
            root.path().join("src/lib.rs"),
            "pub fn leaf_v2() -> u32 { 2 }\npub fn caller() -> u32 { leaf_v2() }\n",
        )?;
        let refreshed = build_or_refresh_workspace_graph(
            root.path(),
            Some(&loaded_files),
            &std::collections::HashSet::new(),
            5_000,
        )?
        .ok_or("modified file must trigger incremental refresh")?;
        assert!(refreshed.graph.symbols.iter().any(|s| s.name == "leaf_v2"));

        let raw = fs::read_to_string(&cache.path)?;
        let mut previous: PersistedGraphEnvelope = serde_json::from_str(&raw)?;
        previous.version = 2;
        fs::write(&cache.path, serde_json::to_vec(&previous)?)?;
        assert!(
            cache.load(root.path()).is_none(),
            "old graphs omit test metadata"
        );

        // Tampered payload rejected.
        fs::write(&cache.path, raw.replace("leaf", "evil"))?;
        assert!(cache.load(root.path()).is_none());

        // Symlink at cache path rejected.
        fs::remove_file(&cache.path)?;
        symlink(root.path().join("src/lib.rs"), &cache.path)?;
        assert!(cache.load(root.path()).is_none());
        Ok(())
    }
}
