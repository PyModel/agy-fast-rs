//! Transcript discovery below Antigravity brain directories.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::utils::fs_utils::resolve_path;

use super::transcript::{extract_io_code, make_skipped_entry};
use super::types::{
    ALWAYS_SKIP_DIRS, BRAIN_SKIP_DIRS, SYSTEM_GENERATED_SKIP_DIRS, SkippedTranscriptFile,
};

const MAX_WALK_DEPTH: usize = 10;
/// A brain directory holds one child per session, often thousands of them.
const PARALLEL_WALK_MIN_DIRS: usize = 64;
const PARALLEL_WALK_WORKERS: usize = 8;

pub(crate) fn is_brain_child_dir_skipped(name: &str) -> bool {
    ALWAYS_SKIP_DIRS.contains(&name) || BRAIN_SKIP_DIRS.contains(&name)
}

fn is_jsonl_path(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "jsonl")
}

fn is_brain_path(target: &Path) -> bool {
    target.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        s == ".system_generated" || s == "brain"
    })
}

struct DirEntryInfo {
    name: String,
    path: PathBuf,
    real_path: PathBuf,
    is_dir: bool,
    is_file: bool,
}

struct SubDir {
    path: PathBuf,
    real_path: PathBuf,
    in_brain_layout: bool,
}

#[derive(Default)]
struct WalkState {
    /// Transcript path and its real path, in walk order.
    found: Vec<(String, PathBuf)>,
    seen_real_files: BTreeSet<PathBuf>,
    visited_real_dirs: BTreeSet<PathBuf>,
    skipped: Vec<(PathBuf, SkippedTranscriptFile)>,
    seen_skipped_paths: BTreeSet<PathBuf>,
    /// A linked directory can alias a tree that another branch also reaches.
    followed_dir_link: bool,
    is_worker: bool,
}

impl WalkState {
    fn record_permission_error(&mut self, target: &Path, err: &io::Error) {
        if !matches!(extract_io_code(err).as_deref(), Some("EACCES" | "EPERM")) {
            return;
        }
        let target_str = target.to_string_lossy();
        let resolved = resolve_path(&target_str, None);
        self.record_skipped(resolved, make_skipped_entry(&target_str, err));
    }

    fn record_skipped(&mut self, resolved: PathBuf, entry: SkippedTranscriptFile) {
        if self.seen_skipped_paths.insert(resolved.clone()) {
            self.skipped.push((resolved, entry));
        }
    }

    fn record_file(&mut self, file: String, real_path: PathBuf) {
        if self.seen_real_files.insert(real_path.clone()) {
            self.found.push((file, real_path));
        }
    }

    fn walk_input(&mut self, target: &Path) {
        let root_canon = match fs::canonicalize(target) {
            Ok(path) => path,
            Err(err) => return self.record_permission_error(target, &err),
        };
        match fs::metadata(target) {
            Ok(stat) if stat.is_file() => {
                if is_jsonl_path(target) {
                    self.record_file(target.to_string_lossy().into_owned(), root_canon);
                }
            }
            Ok(stat) if stat.is_dir() => {
                let root = SubDir {
                    path: target.to_path_buf(),
                    real_path: root_canon.clone(),
                    in_brain_layout: false,
                };
                self.walk_dir(&root, &root_canon, 0);
            }
            Ok(_) => {}
            Err(err) => self.record_permission_error(target, &err),
        }
    }

    fn read_entries(&mut self, dir: &SubDir, root_canon: &Path) -> Option<Vec<DirEntryInfo>> {
        let entries = match fs::read_dir(&dir.path) {
            Ok(entries) => entries,
            Err(err) => {
                self.record_permission_error(&dir.path, &err);
                return None;
            }
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let os_name = entry.file_name();
            let (real_path, is_dir, is_file) = if file_type.is_symlink() {
                let resolved = fs::canonicalize(&path).and_then(|real| {
                    let stat = fs::metadata(&real)?;
                    Ok((real, stat))
                });
                match resolved {
                    Ok((real, stat)) if real.starts_with(root_canon) => {
                        (real, stat.is_dir(), stat.is_file())
                    }
                    Ok(_) => continue,
                    Err(err) => {
                        self.record_permission_error(&path, &err);
                        continue;
                    }
                }
            } else {
                // A plain child of a real directory is already canonical.
                (
                    dir.real_path.join(&os_name),
                    file_type.is_dir(),
                    file_type.is_file(),
                )
            };
            self.followed_dir_link |= file_type.is_symlink() && is_dir;
            out.push(DirEntryInfo {
                name: os_name.to_string_lossy().into_owned(),
                path,
                real_path,
                is_dir,
                is_file,
            });
        }
        Some(out)
    }

    fn walk_dir(&mut self, dir: &SubDir, root_canon: &Path, depth: usize) {
        if depth > MAX_WALK_DEPTH || !self.visited_real_dirs.insert(dir.real_path.clone()) {
            return;
        }
        let Some(entries) = self.read_entries(dir, root_canon) else {
            return;
        };

        let has_system_generated_child = entries
            .iter()
            .any(|e| e.is_dir && e.name == ".system_generated");
        let is_system_generated_dir = dir
            .path
            .file_name()
            .is_some_and(|n| n == ".system_generated");
        let brain_context = dir.in_brain_layout
            || is_system_generated_dir
            || has_system_generated_child
            || is_brain_path(&dir.path);

        let transcript = ["transcript_full.jsonl", "transcript.jsonl"]
            .iter()
            .find_map(|name| entries.iter().find(|e| e.is_file && e.name == *name));
        if let Some(entry) = transcript {
            self.record_file(
                entry.path.to_string_lossy().into_owned(),
                entry.real_path.clone(),
            );
        }
        let has_transcript = transcript.is_some();

        let mut subdirs = Vec::new();
        for entry in entries {
            let name = entry.name.as_str();
            if entry.is_dir {
                let skip = if brain_context {
                    is_brain_child_dir_skipped(name)
                } else {
                    ALWAYS_SKIP_DIRS.contains(&name)
                } || (has_system_generated_child && name != ".system_generated")
                    || (is_system_generated_dir && SYSTEM_GENERATED_SKIP_DIRS.contains(&name));
                if !skip {
                    subdirs.push(SubDir {
                        path: entry.path,
                        real_path: entry.real_path,
                        in_brain_layout: brain_context,
                    });
                }
            } else if entry.is_file
                && is_jsonl_path(&entry.path)
                && !brain_context
                && !has_transcript
            {
                self.record_file(entry.path.to_string_lossy().into_owned(), entry.real_path);
            }
        }
        if self.is_worker
            || subdirs.len() < PARALLEL_WALK_MIN_DIRS
            || !self.walk_subdirs_parallel(&subdirs, root_canon, depth + 1)
        {
            for subdir in &subdirs {
                self.walk_dir(subdir, root_canon, depth + 1);
            }
        }
    }

    /// Walks siblings on worker threads and merges them in order.
    ///
    /// Returns `false`, with nothing recorded, when a branch followed a directory link. Only
    /// then can branches overlap, and the serial walk decides which path wins.
    fn walk_subdirs_parallel(
        &mut self,
        subdirs: &[SubDir],
        root_canon: &Path,
        depth: usize,
    ) -> bool {
        let chunk_len = subdirs.len().div_ceil(PARALLEL_WALK_WORKERS);
        let parts: Vec<Option<Self>> = std::thread::scope(|scope| {
            let workers: Vec<_> = subdirs
                .chunks(chunk_len)
                .map(|chunk| {
                    scope.spawn(move || {
                        let mut part = Self {
                            is_worker: true,
                            ..Self::default()
                        };
                        for subdir in chunk {
                            part.walk_dir(subdir, root_canon, depth);
                        }
                        part
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().ok()).collect()
        });
        let Some(parts) = parts.into_iter().collect::<Option<Vec<Self>>>() else {
            return false;
        };
        if self.followed_dir_link || parts.iter().any(|part| part.followed_dir_link) {
            return false;
        }
        for part in parts {
            self.visited_real_dirs.extend(part.visited_real_dirs);
            for (file, real_path) in part.found {
                self.record_file(file, real_path);
            }
            for (resolved, entry) in part.skipped {
                self.record_skipped(resolved, entry);
            }
        }
        true
    }
}

pub(crate) fn collect_transcript_files_with_real_paths(
    inputs: &[String],
    skipped: &mut Vec<SkippedTranscriptFile>,
) -> Vec<(String, PathBuf)> {
    let mut state = WalkState::default();
    for input in inputs {
        state.walk_input(&resolve_path(input, None));
    }
    skipped.extend(state.skipped.into_iter().map(|(_, entry)| entry));
    let mut found = state.found;
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

pub fn collect_transcript_files(
    inputs: &[String],
    skipped: &mut Vec<SkippedTranscriptFile>,
) -> Vec<String> {
    collect_transcript_files_with_real_paths(inputs, skipped)
        .into_iter()
        .map(|(file, _)| file)
        .collect()
}
