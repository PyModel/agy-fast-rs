//! Directory discovery cache for Antigravity `brain/` transcript roots.
//!
//! Caches `brain/` listings keyed by root directory mtime so live dashboard refreshes avoid
//! walking thousands of unchanged session folders every few seconds, while probing recently
//! created session folders that do not yet contain a transcript.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::phase2::benchmark::{
    SkippedTranscriptFile, collect_transcript_files_with_real_paths, is_brain_child_dir_skipped,
};
use crate::utils::fs_utils::resolve_path;

use super::{RACY_WINDOW, age_at_least_ns, age_within_ns, duration_ms, system_time_to_epoch_ns};

/// Periodic safety resync for cached `brain/` root listings.
const BRAIN_FULL_WALK_INTERVAL: Duration = Duration::from_secs(60);
/// Newly created session subdirectories without a transcript yet are probed until this age.
const PENDING_SESSION_WINDOW: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
struct CachedBrainRoot {
    dir_mtime_ns: Option<i128>,
    settled: bool,
    root_canon: Option<PathBuf>,
    files: Vec<(String, PathBuf)>,
    walk_skipped: Vec<SkippedTranscriptFile>,
    probe_skipped: HashMap<PathBuf, Vec<SkippedTranscriptFile>>,
    pending_session_dirs: Vec<PathBuf>,
    last_full_walk: Instant,
}

/// Result of discovering transcript files across configured roots.
#[derive(Debug, Clone)]
pub(crate) struct DiscoveredCorpus {
    pub files: Vec<String>,
    pub expected_real: Vec<PathBuf>,
    pub skipped: Vec<SkippedTranscriptFile>,
    pub walk_ms: f64,
    pub used_cache: bool,
}

/// Caches `brain/` directory listings keyed by root directory mtime so live refreshes avoid
/// walking thousands of unchanged session folders every few seconds.
#[derive(Debug, Default)]
pub(crate) struct CorpusDiscoveryCache {
    brain_roots: HashMap<PathBuf, CachedBrainRoot>,
}

impl CorpusDiscoveryCache {
    pub(crate) fn invalidate(&mut self) {
        self.brain_roots.clear();
    }

    pub(crate) fn discover(&mut self, roots: &[PathBuf], now_ns: u128) -> DiscoveredCorpus {
        let walk_start = Instant::now();
        if roots.is_empty() {
            return DiscoveredCorpus {
                files: Vec::new(),
                expected_real: Vec::new(),
                skipped: Vec::new(),
                walk_ms: duration_ms(walk_start),
                used_cache: false,
            };
        }

        let mut seen_real_files: HashSet<PathBuf> = HashSet::new();
        let mut seen_skipped: HashSet<(String, Option<String>, String)> = HashSet::new();
        let mut file_pairs: Vec<(String, PathBuf)> = Vec::new();
        let mut skipped: Vec<SkippedTranscriptFile> = Vec::new();
        let mut used_cache = false;

        for root in roots {
            let (root_files, root_skipped, hit) = if root.file_name() == Some(OsStr::new("brain")) {
                self.discover_brain_root(root, now_ns)
            } else {
                let mut root_skipped = Vec::new();
                let root_str = root.to_string_lossy().into_owned();
                let found =
                    collect_transcript_files_with_real_paths(&[root_str], &mut root_skipped);
                (found, root_skipped, false)
            };
            used_cache |= hit;
            for (file, real_path) in root_files {
                if seen_real_files.insert(real_path.clone()) {
                    file_pairs.push((file, real_path));
                }
            }
            for sk in root_skipped {
                if seen_skipped.insert((sk.path.clone(), sk.code.clone(), sk.reason.clone())) {
                    skipped.push(sk);
                }
            }
        }

        file_pairs.sort_by(|a, b| a.0.cmp(&b.0));
        let (files, expected_real): (Vec<String>, Vec<PathBuf>) = file_pairs.into_iter().unzip();
        DiscoveredCorpus {
            files,
            expected_real,
            skipped,
            walk_ms: duration_ms(walk_start),
            used_cache,
        }
    }

    fn discover_brain_root(
        &mut self,
        root: &Path,
        now_ns: u128,
    ) -> (Vec<(String, PathBuf)>, Vec<SkippedTranscriptFile>, bool) {
        let resolved_root = resolve_path(&root.to_string_lossy(), None);
        let Ok(meta) = fs::metadata(&resolved_root) else {
            self.brain_roots.remove(&resolved_root);
            let mut skipped = Vec::new();
            let root_str = resolved_root.to_string_lossy().into_owned();
            let found = collect_transcript_files_with_real_paths(&[root_str], &mut skipped);
            return (found, skipped, false);
        };
        if !meta.is_dir() {
            self.brain_roots.remove(&resolved_root);
            let mut skipped = Vec::new();
            let root_str = resolved_root.to_string_lossy().into_owned();
            let found = collect_transcript_files_with_real_paths(&[root_str], &mut skipped);
            return (found, skipped, false);
        }

        let dir_mtime_ns = meta.modified().ok().map(system_time_to_epoch_ns);

        if let Some(cached) = self.brain_roots.get_mut(&resolved_root)
            && cached.settled
            && dir_mtime_ns.is_some()
            && cached.dir_mtime_ns == dir_mtime_ns
            && cached.last_full_walk.elapsed() < BRAIN_FULL_WALK_INTERVAL
        {
            if !cached.pending_session_dirs.is_empty() {
                let mut seen_real: HashSet<PathBuf> =
                    cached.files.iter().map(|(_, rp)| rp.clone()).collect();
                let mut still_pending = Vec::new();
                let mut added_any = false;
                for pdir in cached.pending_session_dirs.drain(..) {
                    // Re-verify canonical containment before probing so a redirected intermediate
                    // symlink under a cached brain root can never escape outside `root_canon`.
                    match (&cached.root_canon, fs::canonicalize(&pdir)) {
                        (Some(rc), Ok(real)) if real.starts_with(rc) => {}
                        (Some(_), Ok(_)) | (None, _) => {
                            cached
                                .walk_skipped
                                .retain(|sk| !Path::new(&sk.path).starts_with(&pdir));
                            cached.probe_skipped.remove(&pdir);
                            continue;
                        }
                        (Some(_), Err(err)) => {
                            cached
                                .walk_skipped
                                .retain(|sk| !Path::new(&sk.path).starts_with(&pdir));
                            if err.kind() == std::io::ErrorKind::NotFound {
                                cached.probe_skipped.remove(&pdir);
                            } else {
                                let code = (err.kind() == std::io::ErrorKind::PermissionDenied)
                                    .then(|| "EACCES".to_owned());
                                cached.probe_skipped.insert(
                                    pdir.clone(),
                                    vec![SkippedTranscriptFile {
                                        path: pdir.to_string_lossy().into_owned(),
                                        reason: err.to_string(),
                                        code,
                                    }],
                                );
                                if err.kind() == std::io::ErrorKind::PermissionDenied
                                    || is_recent_dir(&pdir, now_ns)
                                {
                                    still_pending.push(pdir);
                                }
                            }
                            continue;
                        }
                    }
                    let pdir_str = pdir.to_string_lossy().into_owned();
                    let mut probe_skipped = Vec::new();
                    let found =
                        collect_transcript_files_with_real_paths(&[pdir_str], &mut probe_skipped);
                    // Replace any prior full-walk errors under `pdir` with this probe's current errors.
                    cached
                        .walk_skipped
                        .retain(|sk| !Path::new(&sk.path).starts_with(&pdir));
                    let had_probe_error = !probe_skipped.is_empty();
                    if had_probe_error {
                        cached.probe_skipped.insert(pdir.clone(), probe_skipped);
                    } else {
                        cached.probe_skipped.remove(&pdir);
                    }
                    for (file, real_path) in &found {
                        if seen_real.insert(real_path.clone()) {
                            cached.files.push((file.clone(), real_path.clone()));
                            added_any = true;
                        }
                    }
                    if (found.is_empty() || had_probe_error) && is_recent_dir(&pdir, now_ns) {
                        still_pending.push(pdir);
                    }
                }
                if added_any {
                    cached.files.sort_by(|a, b| a.0.cmp(&b.0));
                }
                cached.pending_session_dirs = still_pending;
            }
            let mut combined_skipped = cached.walk_skipped.clone();
            if !cached.probe_skipped.is_empty() {
                let mut seen: HashSet<(&str, Option<&str>, &str)> = cached
                    .walk_skipped
                    .iter()
                    .map(|sk| (sk.path.as_str(), sk.code.as_deref(), sk.reason.as_str()))
                    .collect();
                for list in cached.probe_skipped.values() {
                    for sk in list {
                        if seen.insert((sk.path.as_str(), sk.code.as_deref(), sk.reason.as_str())) {
                            combined_skipped.push(sk.clone());
                        }
                    }
                }
            }
            return (cached.files.clone(), combined_skipped, true);
        }

        let mut root_skipped = Vec::new();
        let root_str = resolved_root.to_string_lossy().into_owned();
        let root_files = collect_transcript_files_with_real_paths(&[root_str], &mut root_skipped);
        let pending_session_dirs =
            collect_pending_session_dirs(&resolved_root, &root_files, now_ns);
        let settled = age_at_least_ns(now_ns, dir_mtime_ns, RACY_WINDOW);
        self.brain_roots.insert(
            resolved_root.clone(),
            CachedBrainRoot {
                dir_mtime_ns,
                settled,
                root_canon: fs::canonicalize(&resolved_root).ok(),
                files: root_files.clone(),
                walk_skipped: root_skipped.clone(),
                probe_skipped: HashMap::new(),
                pending_session_dirs,
                last_full_walk: Instant::now(),
            },
        );
        (root_files, root_skipped, false)
    }
}

fn is_recent_dir(dir: &Path, now_ns: u128) -> bool {
    let Ok(meta) = fs::metadata(dir) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    let mtime_ns = meta.modified().ok().map(system_time_to_epoch_ns);
    age_within_ns(now_ns, mtime_ns, PENDING_SESSION_WINDOW)
}

fn collect_pending_session_dirs(
    root: &Path,
    found_files: &[(String, PathBuf)],
    now_ns: u128,
) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let represented: HashSet<std::ffi::OsString> = found_files
        .iter()
        .filter_map(|(f, _)| {
            Path::new(f)
                .strip_prefix(root)
                .ok()
                .and_then(|rel| rel.components().next())
                .map(|c| c.as_os_str().to_os_string())
        })
        .collect();
    let root_canon = fs::canonicalize(root).ok();
    let mut dir_entries: Vec<(std::ffi::OsString, PathBuf)> = Vec::new();
    let mut has_system_generated_child = false;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let os_name = entry.file_name();
        let path = entry.path();
        if ft.is_dir() {
            if os_name == OsStr::new(".system_generated") {
                has_system_generated_child = true;
            }
            dir_entries.push((os_name, path));
        } else if ft.is_symlink()
            && os_name == OsStr::new(".system_generated")
            && let Some(ref rc) = root_canon
            && fs::canonicalize(&path).is_ok_and(|real| {
                real.starts_with(rc) && fs::metadata(&real).is_ok_and(|m| m.is_dir())
            })
        {
            has_system_generated_child = true;
            dir_entries.push((os_name, path));
        }
    }
    let mut pending = Vec::new();
    for (os_name, path) in dir_entries {
        let name = os_name.to_string_lossy();
        if is_brain_child_dir_skipped(&name)
            || (has_system_generated_child && name != ".system_generated")
            || represented.contains(&os_name)
        {
            continue;
        }
        if is_recent_dir(&path, now_ns) {
            pending.push(path);
        }
    }
    pending
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::path::Path;
    use std::time::{Duration, UNIX_EPOCH};

    use super::{CorpusDiscoveryCache, RACY_WINDOW};

    const MTIME_SECS: u64 = 1_700_000_000;

    fn planner_line(input_tokens: u64) -> String {
        format!(
            "{{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\
             \"created_at\":\"2026-12-19T12:00:00Z\",\"input_tokens\":{input_tokens},\
             \"cache_read_tokens\":0,\"output_tokens\":1}}\n"
        )
    }

    fn write_at_fixed_mtime(path: &Path, body: &str) -> std::io::Result<()> {
        fs::write(path, body)?;
        File::options()
            .write(true)
            .open(path)?
            .set_modified(UNIX_EPOCH + Duration::from_secs(MTIME_SECS))
    }

    #[test]
    fn discovery_cache_excludes_scratch_dedups_symlinks_and_clears_recovered_probe_errors()
    -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let brain = tmp.path().join("brain");
        let s1 = brain.join("sess-1");
        let scratch = brain.join("scratch");
        fs::create_dir_all(&s1)?;
        fs::create_dir_all(&scratch)?;
        write_at_fixed_mtime(&s1.join("transcript.jsonl"), &planner_line(100))?;

        let brain_mtime_ns = fs::metadata(&brain)?
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let clock = brain_mtime_ns + RACY_WINDOW.as_nanos() + 1_000_000_000;

        // F7: `brain/scratch` must never be queued as a pending session dir or probed as a root.
        let mut discovery = CorpusDiscoveryCache::default();
        let d1 = discovery.discover(std::slice::from_ref(&brain), clock);
        assert_eq!(d1.files.len(), 1);
        fs::write(scratch.join("transcript.jsonl"), planner_line(999))?;
        let d2 = discovery.discover(std::slice::from_ref(&brain), clock);
        assert!(d2.used_cache);
        assert_eq!(
            d2.files.len(),
            1,
            "brain/scratch transcript must stay excluded on cache hit: {:?}",
            d2.files
        );

        // F5: symlink-aliased brain roots must deduplicate by canonical physical file.
        #[cfg(unix)]
        {
            let alias_parent = tmp.path().join("alias-host");
            fs::create_dir_all(&alias_parent)?;
            let alias_brain = alias_parent.join("brain");
            std::os::unix::fs::symlink(&brain, &alias_brain)?;
            let mut multi = CorpusDiscoveryCache::default();
            let dm = multi.discover(&[brain.clone(), alias_brain], clock);
            assert_eq!(
                dm.files.len(),
                1,
                "symlink-aliased brain roots must not double-count transcripts: {:?}",
                dm.files
            );
        }

        // F6: pending-dir probe permission errors are returned and cleared on recovery.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let pending = brain.join("sess-pending");
            fs::create_dir_all(&pending)?;
            let clock_p = fs::metadata(&brain)?
                .modified()?
                .duration_since(UNIX_EPOCH)
                .map_or(clock, |d| d.as_nanos())
                + RACY_WINDOW.as_nanos()
                + 1_000_000_000;
            let mut probe_cache = CorpusDiscoveryCache::default();
            let _ = probe_cache.discover(std::slice::from_ref(&brain), clock_p);

            fs::set_permissions(&pending, fs::Permissions::from_mode(0o000))?;
            let blocked_enforced = fs::read_dir(&pending).is_err();
            if blocked_enforced {
                let d_err = probe_cache.discover(std::slice::from_ref(&brain), clock_p);
                assert!(d_err.used_cache);
                assert!(
                    d_err
                        .skipped
                        .iter()
                        .any(|sk| Path::new(&sk.path).starts_with(&pending)),
                    "unreadable pending dir must report skipped error: {:?}",
                    d_err.skipped
                );

                fs::set_permissions(&pending, fs::Permissions::from_mode(0o755))?;
                let d_ok = probe_cache.discover(std::slice::from_ref(&brain), clock_p);
                assert!(d_ok.used_cache);
                assert!(
                    !d_ok
                        .skipped
                        .iter()
                        .any(|sk| Path::new(&sk.path).starts_with(&pending)),
                    "recovered pending dir must clear prior probe error: {:?}",
                    d_ok.skipped
                );
            } else {
                fs::set_permissions(&pending, fs::Permissions::from_mode(0o755))?;
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn pending_session_dir_probe_rejects_redirected_intermediate_symlink_escape()
    -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let brain = tmp.path().join("brain");
        let sub = brain.join("sub");
        let safe_empty = sub.join("empty");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&safe_empty)?;
        fs::create_dir_all(&outside)?;
        write_at_fixed_mtime(&outside.join("transcript.jsonl"), &planner_line(999))?;

        let mid_link = sub.join("mid_link");
        std::os::unix::fs::symlink(&safe_empty, &mid_link)?;
        let sysgen = brain.join(".system_generated");
        std::os::unix::fs::symlink(&mid_link, &sysgen)?;

        let clock = fs::metadata(&brain)?
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
            + RACY_WINDOW.as_nanos()
            + 1_000_000_000;
        let mut discovery = CorpusDiscoveryCache::default();
        let d1 = discovery.discover(std::slice::from_ref(&brain), clock);
        assert_eq!(d1.files.len(), 0);

        // Redirect intermediate symlink outside brain without touching brain's own mtime.
        fs::remove_file(&mid_link)?;
        std::os::unix::fs::symlink(&outside, &mid_link)?;

        let d2 = discovery.discover(std::slice::from_ref(&brain), clock);
        assert!(d2.used_cache);
        assert!(
            d2.files.is_empty(),
            "escaped pending_session_dir symlink must never be probed: {:?}",
            d2.files
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn pending_session_dir_probe_reports_canonicalize_permission_denied_and_recovers()
    -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir()?;
        let brain = tmp.path().join("brain");
        let pending = brain.join("sess-pending");
        fs::create_dir_all(&pending)?;

        let clock = fs::metadata(&brain)?
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
            + RACY_WINDOW.as_nanos()
            + 1_000_000_000;
        let mut discovery = CorpusDiscoveryCache::default();
        let d1 = discovery.discover(std::slice::from_ref(&brain), clock);
        assert_eq!(d1.files.len(), 0);

        // Remove execute bit on `brain` while keeping metadata readable and mtime unchanged.
        fs::set_permissions(&brain, fs::Permissions::from_mode(0o644))?;
        let canon_blocked = fs::canonicalize(&pending).is_err();
        if canon_blocked {
            let d_err = discovery.discover(std::slice::from_ref(&brain), clock);
            assert!(d_err.used_cache);
            assert!(
                d_err.skipped.iter().any(
                    |sk| sk.code.as_deref() == Some("EACCES") && Path::new(&sk.path) == pending
                ),
                "permission-denied canonicalize must report EACCES skipped entry: {:?}",
                d_err.skipped
            );

            fs::set_permissions(&brain, fs::Permissions::from_mode(0o755))?;
            let d_ok = discovery.discover(std::slice::from_ref(&brain), clock);
            assert!(d_ok.used_cache);
            assert!(
                !d_ok.skipped.iter().any(|sk| Path::new(&sk.path) == pending),
                "restoring execute bit must clear prior canonicalize EACCES entry: {:?}",
                d_ok.skipped
            );
        } else {
            fs::set_permissions(&brain, fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }
}
