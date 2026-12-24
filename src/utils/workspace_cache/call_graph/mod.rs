//! Bounded lazy CSR call-graph cache (`<= 24 MiB`), optional safe Unix disk persistence
//! (`AGY_FAST_INDEX_DISK_CACHE=1` under `~/.gemini/cache/agy-fast/graphs/`), and
//! zero-build warm caller summaries for `apply_edits` `[api-impact]` hints.

pub(crate) mod build;
pub(crate) mod diff;
#[cfg(unix)]
mod disk_cache;
pub(crate) mod extract;
pub(crate) mod hk;
pub(crate) mod impact;
pub(crate) mod schema;

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use indexmap::IndexMap;

use crate::utils::workspace_cache::{lock_recover, norm_cache_path};

use self::build::{CachedGraphFile, build_or_refresh_workspace_graph};
use self::impact::DEFAULT_IMPACT_DEPTH;
use self::schema::CallGraph;

const MAX_CALL_GRAPH_CACHE_BYTES: usize = 24 * 1024 * 1024;
const MAX_CACHED_WORKSPACES: usize = 4;

#[derive(Debug, Clone)]
struct WorkspaceGraphEntry {
    files: IndexMap<String, CachedGraphFile>,
    graph: Arc<CallGraph>,
    dirty_files: HashSet<String>,
    truncated: bool,
    approx_bytes: usize,
}

#[derive(Default)]
struct GlobalCallGraphCache {
    generation: u64,
    workspaces: IndexMap<String, WorkspaceGraphEntry>,
    total_bytes: usize,
}

impl GlobalCallGraphCache {
    fn invalidate(&mut self, keys: &[String]) {
        self.generation = self.generation.wrapping_add(1);
        let mut freed_total = 0usize;
        for ws in self.workspaces.values_mut() {
            for key in keys {
                ws.dirty_files.insert(key.clone());
                if let Some(removed) = ws.files.shift_remove(key) {
                    ws.approx_bytes = ws.approx_bytes.saturating_sub(removed.approx_bytes);
                    freed_total = freed_total.saturating_add(removed.approx_bytes);
                }
                if cfg!(target_os = "macos") {
                    let lower = key.to_lowercase();
                    let matched: Vec<String> = ws
                        .files
                        .keys()
                        .filter(|k| k.to_lowercase() == lower)
                        .cloned()
                        .collect();
                    for m in matched {
                        ws.dirty_files.insert(m.clone());
                        if let Some(removed) = ws.files.shift_remove(&m) {
                            ws.approx_bytes = ws.approx_bytes.saturating_sub(removed.approx_bytes);
                            freed_total = freed_total.saturating_add(removed.approx_bytes);
                        }
                    }
                }
            }
        }
        self.total_bytes = self.total_bytes.saturating_sub(freed_total);
    }

    fn evict_to_budget(&mut self) {
        while self.workspaces.len() > MAX_CACHED_WORKSPACES
            || self.total_bytes > MAX_CALL_GRAPH_CACHE_BYTES
        {
            let Some((_, evicted)) = self.workspaces.shift_remove_index(0) else {
                self.total_bytes = 0;
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted.approx_bytes);
        }
    }

    fn publish(&mut self, generation: u64, root_key: String, entry: WorkspaceGraphEntry) -> bool {
        if self.generation != generation {
            return false;
        }
        if let Some(old) = self.workspaces.shift_remove(&root_key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(entry.approx_bytes);
        self.workspaces.insert(root_key, entry);
        self.evict_to_budget();
        true
    }
}

static CALL_GRAPH_CACHE: LazyLock<Mutex<GlobalCallGraphCache>> =
    LazyLock::new(|| Mutex::new(GlobalCallGraphCache::default()));

/// Snapshot returned from `get_or_build`.
#[derive(Debug, Clone)]
pub(crate) struct LoadedCallGraph {
    pub(crate) graph: Arc<CallGraph>,
    pub(crate) truncated: bool,
}

/// Summary of external callers and linked tests for a single edited file from a warm graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WarmCallerSummary {
    pub(crate) caller_count: usize,
    pub(crate) linked_test_count: usize,
    pub(crate) sample_files: Vec<String>,
}

/// Lazily build or incrementally refresh the CSR call graph for `root`.
///
/// # Errors
/// Returns an error if CSR assembly fails.
pub(crate) fn get_or_build(root: &Path, timeout_ms: u64) -> Result<LoadedCallGraph, String> {
    load_graph(&CALL_GRAPH_CACHE, root, timeout_ms)
}

fn load_graph(
    store: &Mutex<GlobalCallGraphCache>,
    root: &Path,
    timeout_ms: u64,
) -> Result<LoadedCallGraph, String> {
    let root_key = norm_cache_path(root);
    let (generation, snapshot) = {
        let cache = lock_recover(store);
        (
            cache.generation,
            cache.workspaces.get(&root_key).map(|entry| {
                (
                    entry.files.clone(),
                    Arc::clone(&entry.graph),
                    entry.dirty_files.clone(),
                    entry.truncated,
                )
            }),
        )
    };

    let mut loaded_from_disk = false;
    let (existing_files, existing_graph, dirty_files, prev_truncated) = match snapshot {
        Some((files, graph, dirty, trunc)) => (Some(files), Some(graph), dirty, trunc),
        None => match load_graph_from_disk(root) {
            Some((files, graph)) => {
                loaded_from_disk = true;
                (Some(files), Some(Arc::new(graph)), HashSet::new(), false)
            }
            None => (None, None, HashSet::new(), false),
        },
    };

    let refreshed =
        build_or_refresh_workspace_graph(root, existing_files.as_ref(), &dirty_files, timeout_ms)?;

    let Some(built) = refreshed else {
        if let Some(graph) = existing_graph {
            if loaded_from_disk && let Some(files) = existing_files {
                let files_bytes: usize = files.values().map(|entry| entry.approx_bytes).sum();
                let approx_bytes = files_bytes.saturating_add(graph.approx_bytes());
                let entry = WorkspaceGraphEntry {
                    files,
                    graph: Arc::clone(&graph),
                    dirty_files: HashSet::new(),
                    truncated: false,
                    approx_bytes,
                };
                lock_recover(store).publish(generation, root_key, entry);
            }
            return Ok(LoadedCallGraph {
                graph,
                truncated: prev_truncated || generation != lock_recover(store).generation,
            });
        }
        return Ok(LoadedCallGraph {
            graph: Arc::new(CallGraph::default()),
            truncated: false,
        });
    };

    let graph_arc = Arc::new(built.graph);
    // A partial scan must never replace a complete snapshot or supply caller hints.
    if built.truncated {
        let mut cache = lock_recover(store);
        if cache.generation == generation
            && let Some(old) = cache.workspaces.shift_remove(&root_key)
        {
            cache.total_bytes = cache.total_bytes.saturating_sub(old.approx_bytes);
        }
        return Ok(LoadedCallGraph {
            graph: graph_arc,
            truncated: true,
        });
    }
    if generation == lock_recover(store).generation {
        save_graph_to_disk(root, &graph_arc, &built.files);
    }

    let entry = WorkspaceGraphEntry {
        files: built.files,
        graph: Arc::clone(&graph_arc),
        dirty_files: HashSet::new(),
        truncated: built.truncated,
        approx_bytes: built.approx_bytes,
    };
    // A write can invalidate even a cold build before it publishes its first entry.
    let published = lock_recover(store).publish(generation, root_key, entry);

    Ok(LoadedCallGraph {
        graph: graph_arc,
        truncated: !published,
    })
}

/// Read an already-warm, clean in-memory graph for `root` without ever triggering a build.
/// Returns `None` if any file in the workspace has been invalidated since the last build.
#[must_use]
pub(crate) fn get_warm_only(root: &Path, deadline: Instant) -> Option<Arc<CallGraph>> {
    warm_snapshot(&CALL_GRAPH_CACHE, root, deadline)
}

fn warm_snapshot(
    store: &Mutex<GlobalCallGraphCache>,
    root: &Path,
    deadline: Instant,
) -> Option<Arc<CallGraph>> {
    let root_key = norm_cache_path(root);
    let graph = {
        let cache = lock_recover(store);
        let entry = cache.workspaces.get(&root_key)?;
        if !entry.dirty_files.is_empty() {
            return None;
        }
        Arc::clone(&entry.graph)
    };
    if !build::matches_workspace(root, &graph, deadline) {
        return None;
    }
    let cache = lock_recover(store);
    let current = cache.workspaces.get(&root_key)?;
    (current.dirty_files.is_empty() && Arc::ptr_eq(&current.graph, &graph)).then_some(graph)
}

/// Summarize external callers and transitive linked tests of symbols defined in `rel_path`
/// from an already-warm, clean graph. Never triggers a cold build.
#[must_use]
pub(crate) fn summarize_warm_file_callers(
    graph: &CallGraph,
    rel_path: &str,
    deadline: Instant,
) -> Option<WarmCallerSummary> {
    // The planner already produced the exact relative path. Whitespace is significant.
    let target_file_id = graph
        .files
        .iter()
        .position(|f| f.path == rel_path)
        .and_then(|idx| u32::try_from(idx).ok())?;

    let mut caller_ids: BTreeSet<u32> = BTreeSet::new();
    let mut linked_test_ids: BTreeSet<u32> = BTreeSet::new();
    let mut source_caller_files: BTreeSet<String> = BTreeSet::new();
    let mut test_caller_files: BTreeSet<String> = BTreeSet::new();
    let mut visited: HashSet<u32> = HashSet::new();
    let mut queue: VecDeque<(u32, usize)> = VecDeque::new();

    for sym in &graph.symbols {
        if sym.file_id == target_file_id && visited.insert(sym.id) {
            queue.push_back((sym.id, 0));
        }
    }

    while let Some((node_id, depth)) = queue.pop_front() {
        if Instant::now() >= deadline {
            return None;
        }
        if depth >= DEFAULT_IMPACT_DEPTH {
            continue;
        }
        let Some(callers) = usize::try_from(node_id)
            .ok()
            .and_then(|idx| graph.callers(idx))
        else {
            continue;
        };
        let next_depth = depth + 1;
        for &caller_id in callers {
            let Some(caller_sym) = usize::try_from(caller_id)
                .ok()
                .and_then(|idx| graph.symbols.get(idx))
            else {
                continue;
            };
            let is_external = caller_sym.file_id != target_file_id;
            let caller_file = usize::try_from(caller_sym.file_id)
                .ok()
                .and_then(|idx| graph.files.get(idx));
            let caller_is_test = graph.is_test_symbol(caller_id);

            if is_external && next_depth == 1 {
                caller_ids.insert(caller_id);
                if let Some(file) = caller_file {
                    if caller_is_test {
                        test_caller_files.insert(file.path.clone());
                    } else {
                        source_caller_files.insert(file.path.clone());
                    }
                }
            }
            if caller_is_test {
                linked_test_ids.insert(caller_id);
            }
            if visited.insert(caller_id) {
                queue.push_back((caller_id, next_depth));
            }
        }
    }

    if caller_ids.is_empty() && linked_test_ids.is_empty() {
        return None;
    }

    let mut sample_files: Vec<String> = source_caller_files.into_iter().take(3).collect();
    if sample_files.len() < 3 {
        let need = 3 - sample_files.len();
        sample_files.extend(test_caller_files.into_iter().take(need));
    }
    Some(WarmCallerSummary {
        caller_count: caller_ids.len(),
        linked_test_count: linked_test_ids.len(),
        sample_files,
    })
}

/// Mark modified files dirty in every cached workspace graph so the next query refreshes them.
pub(crate) fn invalidate_paths(paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    let keys: Vec<String> = paths.iter().map(|p| norm_cache_path(p)).collect();
    lock_recover(&CALL_GRAPH_CACHE).invalidate(&keys);
}

/// Clear all in-memory call-graph caches across workspaces.
pub(crate) fn clear() {
    let mut cache = lock_recover(&CALL_GRAPH_CACHE);
    cache.generation = cache.generation.wrapping_add(1);
    cache.workspaces.clear();
    cache.total_bytes = 0;
}

#[cfg(unix)]
fn is_disk_cache_enabled() -> bool {
    crate::utils::env_flags::env_var_is_truthy("AGY_FAST_INDEX_DISK_CACHE")
}

#[cfg(unix)]
fn load_graph_from_disk(root: &Path) -> Option<(IndexMap<String, CachedGraphFile>, CallGraph)> {
    if !is_disk_cache_enabled() {
        return None;
    }
    disk_cache::location(root)?.load(root)
}

#[cfg(unix)]
fn save_graph_to_disk(root: &Path, graph: &CallGraph, files: &IndexMap<String, CachedGraphFile>) {
    if !is_disk_cache_enabled() {
        return;
    }
    if let Some(loc) = disk_cache::location(root) {
        let _ = loc.save(graph, files);
    }
}

#[cfg(not(unix))]
const fn load_graph_from_disk(
    _root: &Path,
) -> Option<(IndexMap<String, CachedGraphFile>, CallGraph)> {
    None
}

#[cfg(not(unix))]
const fn save_graph_to_disk(
    _root: &Path,
    _graph: &CallGraph,
    _files: &IndexMap<String, CachedGraphFile>,
) {
}

#[cfg(test)]
mod tests {
    use super::hk::{DiffusionConfig, DiffusionDirection, diffuse};
    use super::schema::{CallGraph, GraphFile, GraphSymbol};
    use super::*;

    fn graph_from_specs(specs: &[(&str, &[&str])]) -> Result<CallGraph, String> {
        let symbols: Vec<GraphSymbol> = specs
            .iter()
            .enumerate()
            .map(|(idx, (name, _))| {
                let id = u32::try_from(idx).unwrap_or(0);
                GraphSymbol {
                    id,
                    file_id: 0,
                    kind: "function".to_owned(),
                    is_inline_test: false,
                    name: (*name).to_owned(),
                    signature: format!("pub fn {name}()"),
                    start_line: id + 1,
                    end_line: id + 1,
                }
            })
            .collect();
        let mut offsets = vec![0u32];
        let mut names = Vec::new();
        for (_, calls) in specs {
            for call in *calls {
                names.push((*call).to_owned());
            }
            offsets.push(u32::try_from(names.len()).unwrap_or(0));
        }
        let files = vec![GraphFile {
            path: "src/lib.rs".to_owned(),
            language: "rust".to_owned(),
            line_count: u32::try_from(symbols.len()).unwrap_or(1),
            hash: "a".repeat(64),
        }];
        let mut g = CallGraph::new(files, symbols, Vec::new(), offsets, names);
        g.rebuild_edges(&|| Ok(()))?;
        g.validate()?;
        Ok(g)
    }

    #[test]
    fn cancelled_assembly_preserves_the_last_complete_edges() -> Result<(), String> {
        let mut graph = graph_from_specs(&[("target", &[]), ("caller", &["target"])])?;
        let before = graph.clone();
        let checks = std::cell::Cell::new(0);
        let result = graph.rebuild_edges(&|| {
            checks.set(checks.get() + 1);
            if checks.get() == 4 {
                return Err("cancelled".to_owned());
            }
            Ok(())
        });
        assert_eq!(result, Err("cancelled".to_owned()));
        assert_eq!(graph, before);
        Ok(())
    }

    #[test]
    fn hk_relax_dampens_generic_and_high_degree_hubs() -> Result<(), String> {
        let mut specs: Vec<(String, Vec<String>)> = vec![
            ("target".to_owned(), vec![]),
            ("log".to_owned(), vec!["target".to_owned()]),
            ("audit".to_owned(), vec!["target".to_owned()]),
            ("noise".to_owned(), vec!["log".to_owned()]),
            ("hub".to_owned(), vec!["target".to_owned()]),
        ];
        for i in 0..30 {
            specs.push((format!("hub_caller_{i}"), vec!["hub".to_owned()]));
        }
        let borrowed: Vec<(&str, Vec<&str>)> = specs
            .iter()
            .map(|(n, cs)| (n.as_str(), cs.iter().map(String::as_str).collect()))
            .collect();
        let slice_specs: Vec<(&str, &[&str])> =
            borrowed.iter().map(|(n, cs)| (*n, cs.as_slice())).collect();

        let graph = graph_from_specs(&slice_specs)?;
        let diff = diffuse(
            &graph,
            0,
            &DiffusionConfig::new(DiffusionDirection::Callers).with_time(1.0),
        )?;
        assert!(diff.score(2) > diff.score(1), "audit > log");
        assert!(diff.score(2) > diff.score(4), "audit > hub");
        assert!(
            diff.score(3).abs() < f64::EPSILON,
            "must not expand through log"
        );
        for id in 5..35u32 {
            assert!(
                diff.score(id).abs() < f64::EPSILON,
                "must not expand through high-degree hub"
            );
        }
        let fwd = diffuse(
            &graph,
            0,
            &DiffusionConfig::new(DiffusionDirection::Callees).with_time(1.0),
        )?;
        assert_eq!(fwd.scores, Vec::<(u32, f64)>::new());
        Ok(())
    }

    #[test]
    fn invalidation_blocks_an_inflight_cold_publication() {
        let mut cache = GlobalCallGraphCache::default();
        let before = cache.generation;
        cache.invalidate(&["caller.rs".to_owned()]);
        let entry = WorkspaceGraphEntry {
            files: IndexMap::new(),
            graph: Arc::new(CallGraph::default()),
            dirty_files: HashSet::new(),
            truncated: false,
            approx_bytes: 17,
        };
        assert!(!cache.publish(before, "root".to_owned(), entry.clone()));
        assert_eq!(cache.total_bytes, 0);
        assert!(cache.workspaces.is_empty());
        let current = cache.generation;
        assert!(cache.publish(current, "root".to_owned(), entry.clone()));
        cache.invalidate(&["caller.rs".to_owned()]);
        assert!(!cache.publish(current, "root".to_owned(), entry));
        assert!(cache.workspaces["root"].dirty_files.contains("caller.rs"));
        assert_eq!(cache.total_bytes, 17);
    }

    #[test]
    fn invalidate_paths_updates_total_bytes_and_blocks_warm_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = Mutex::new(GlobalCallGraphCache::default());
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        std::fs::create_dir_all(root.join("src"))?;
        let file_a = root.join("src/a.rs");
        let file_b = root.join("src/b.rs");
        std::fs::write(&file_a, "pub fn leaf() -> u32 { 1 }\n")?;
        std::fs::write(&file_b, "pub fn caller() -> u32 { leaf() }\n")?;

        let _ = load_graph(&store, root, 5_000)?;
        assert!(
            warm_snapshot(
                &store,
                root,
                Instant::now() + std::time::Duration::from_secs(5)
            )
            .is_some()
        );
        let before_total = lock_recover(&store).total_bytes;
        assert!(before_total > 0);

        lock_recover(&store).invalidate(&[norm_cache_path(&file_a)]);
        let (after_total, ws_bytes) = {
            let cache = lock_recover(&store);
            let sum: usize = cache.workspaces.values().map(|w| w.approx_bytes).sum();
            (cache.total_bytes, sum)
        };
        assert_eq!(
            after_total, ws_bytes,
            "total_bytes must stay synchronized with workspace approx_bytes"
        );
        assert!(after_total < before_total);
        assert!(
            warm_snapshot(
                &store,
                root,
                Instant::now() + std::time::Duration::from_secs(5)
            )
            .is_none(),
            "dirty graph must not be served via get_warm_only"
        );
        Ok(())
    }
}
