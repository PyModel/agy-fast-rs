use super::{
    AtomicUsize, BuiltSkeletonSection, DEFAULT_MAX_FILE_BYTES, DecodeTextBufferOptions, ErrorKind,
    FileFingerprint, HashMap, Ordering, Path, PathBuf, Read, SymbolEntry, TextFileEncoding,
    build_skeleton_section, content_sha256, decode_text_buffer, extract_symbols_from_lines,
    fingerprint_from_meta, get_cached_outline, get_cached_outline_with_hash, get_cached_skeleton,
    relative_path, set_cached_outline_with_hash, set_cached_skeleton, to_posix_path,
};

pub(super) fn is_stable_outline_read(
    abs_path: &Path,
    before: FileFingerprint,
    raw_bytes: usize,
) -> bool {
    if raw_bytes as u64 != before.size {
        return false;
    }
    let Ok(after_meta) = std::fs::metadata(abs_path) else {
        return false;
    };
    if !after_meta.is_file() {
        return false;
    }
    let after = fingerprint_from_meta(&after_meta);
    after.mtime_ms == before.mtime_ms
        && after.ctime_ms == before.ctime_ms
        && after.mtime_nsec == before.mtime_nsec
        && after.ctime_nsec == before.ctime_nsec
        && after.size == before.size
        && (before.ino == 0 || after.ino == before.ino)
        && (before.dev == 0 || after.dev == before.dev)
}

fn format_io_stat_error(err: &std::io::Error, abs_path: &Path) -> (String, bool) {
    if err.kind() == ErrorKind::NotFound {
        (
            format!(
                "ENOENT: no such file or directory, stat '{}'",
                abs_path.display()
            ),
            true,
        )
    } else {
        (format!("{err}: {}", abs_path.display()), false)
    }
}

fn open_file_for_slice_read(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags};
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = rustix::fs::open(path, flags, Mode::empty()).map_err(std::io::Error::from)?;
        Ok(std::fs::File::from(fd))
    }
    #[cfg(not(unix))]
    {
        std::fs::File::open(path)
    }
}

/// Antigravity's native single `read_file` response cap (45 KiB / 46,080 bytes).
/// Ranged `read_slices` calls cap per-file `raw_bytes` credit here so repeated range reads
/// on multi-megabyte files do not claim savings larger than a native read could emit.
pub(super) const NATIVE_SINGLE_READ_MAX_BYTES: usize = 46_080;

pub(super) struct LoadedFile {
    pub(super) revision: String,
    pub(super) content_rev: String,
    pub(super) lines: Vec<String>,
    pub(super) total_lines: usize,
    raw_bytes: usize,
    credited_bytes: usize,
    pub(super) encoding: TextFileEncoding,
    pub(super) fingerprint: FileFingerprint,
    pub(super) content_hash: Option<[u8; 32]>,
}

impl LoadedFile {
    /// Credit full-file bytes for outline or symbol discovery where a native read would scan
    /// the whole file, deduplicated across sections sharing one preload.
    pub(super) fn record_served_bytes(&mut self) {
        self.record_served_up_to(self.raw_bytes);
    }

    /// Credit ranged slice reads up to Antigravity's native single-read cap (`46_080` bytes),
    /// deduplicated across sections sharing one preload.
    pub(super) fn record_served_slice_bytes(&mut self) {
        self.record_served_up_to(self.raw_bytes.min(NATIVE_SINGLE_READ_MAX_BYTES));
    }

    fn record_served_up_to(&mut self, target: usize) {
        let delta = target.saturating_sub(self.credited_bytes);
        if delta > 0 {
            self.credited_bytes = target;
            crate::utils::telemetry::record_raw_bytes(u64::try_from(delta).unwrap_or(u64::MAX));
        }
    }
}

fn read_text_file_bounded_single_open(
    abs_path: &Path,
    max_bytes: u64,
    stop_after_line: Option<usize>,
    need_revision: bool,
    need_content_hash: bool,
) -> Result<LoadedFile, (String, bool)> {
    let file = open_file_for_slice_read(abs_path).map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            format_io_stat_error(&err, abs_path)
        } else if std::fs::metadata(abs_path).is_ok_and(|m| !m.is_file()) {
            (format!("Not a regular file: {}", abs_path.display()), false)
        } else {
            format_io_stat_error(&err, abs_path)
        }
    })?;
    let meta = file
        .metadata()
        .map_err(|err| format_io_stat_error(&err, abs_path))?;
    if !meta.is_file() {
        return Err((format!("Not a regular file: {}", abs_path.display()), false));
    }
    if meta.len() > max_bytes {
        return Err((
            format!(
                "File exceeds maximum size ({} bytes > {max_bytes} bytes): {}",
                meta.len(),
                abs_path.display()
            ),
            false,
        ));
    }
    let limit = max_bytes.saturating_add(1);
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(1024 * 1024));
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|err| (format!("{err}: {}", abs_path.display()), false))?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err((
            format!(
                "File exceeds maximum size ({} bytes > {max_bytes} bytes): {}",
                buf.len(),
                abs_path.display()
            ),
            false,
        ));
    }
    let label = abs_path.display().to_string();
    let decoded = decode_text_buffer(
        &buf,
        &DecodeTextBufferOptions {
            decode_utf16: true,
            allow_legacy_encoding: true,
            file_path: Some(&label),
        },
    )
    .map_err(|msg| (msg, false))?;

    let content_bytes = decoded.content.as_bytes();
    let total_lines = memchr::memchr_iter(b'\n', content_bytes).count() + 1;
    let mut split = decoded.content.split('\n').peekable();
    let initial_cap = stop_after_line.map_or(total_lines, |cap| cap.min(total_lines));
    let mut lines: Vec<String> = Vec::with_capacity(initial_cap);
    while stop_after_line.is_none_or(|cap| lines.len() < cap) {
        let Some(segment) = split.next() else {
            break;
        };
        let terminated_by_lf = split.peek().is_some();
        let line = if terminated_by_lf {
            segment.strip_suffix('\r').unwrap_or(segment)
        } else {
            segment
        };
        lines.push(line.to_string());
    }
    let content_rev = if need_revision {
        crate::utils::revision::content_rev(&decoded.content)
    } else {
        String::new()
    };
    let revision = if matches!(
        decoded.encoding,
        TextFileEncoding::Utf16Le | TextFileEncoding::Utf16Be
    ) {
        " [read-only]".to_owned()
    } else if need_revision {
        format!(" [rev:{content_rev}]")
    } else {
        String::new()
    };
    Ok(LoadedFile {
        revision,
        content_rev,
        lines,
        total_lines,
        raw_bytes: buf.len(),
        credited_bytes: 0,
        encoding: decoded.encoding,
        fingerprint: fingerprint_from_meta(&meta),
        content_hash: need_content_hash.then(|| content_sha256(&buf)),
    })
}

pub(super) enum PreloadedFile {
    CachedOutline {
        line_count: usize,
        encoding: TextFileEncoding,
        symbols: Vec<SymbolEntry>,
    },
    CachedSkeleton(BuiltSkeletonSection),
    Loaded {
        file: LoadedFile,
        symbols: Option<Vec<SymbolEntry>>,
    },
}

pub(super) struct FileLoadPlan {
    abs_path: PathBuf,
    pub(super) needs_outline_cache_only: bool,
    pub(super) needs_skeleton_cache_rel: Option<String>,
    pub(super) needs_full_lines: bool,
    pub(super) needs_symbols: bool,
    pub(super) needs_revision: bool,
    pub(super) max_slice_end: Option<usize>,
}

type PreloadSlot = Option<(PathBuf, Result<PreloadedFile, (String, bool)>)>;

pub(super) fn ensure_plan<'a>(
    map: &'a mut HashMap<PathBuf, FileLoadPlan>,
    order: &mut Vec<PathBuf>,
    abs_path: PathBuf,
) -> &'a mut FileLoadPlan {
    map.entry(abs_path.clone()).or_insert_with(|| {
        order.push(abs_path.clone());
        FileLoadPlan {
            abs_path,
            needs_outline_cache_only: false,
            needs_skeleton_cache_rel: None,
            needs_full_lines: false,
            needs_symbols: false,
            needs_revision: false,
            max_slice_end: None,
        }
    })
}

fn cached_outline(path: &Path) -> Result<Option<PreloadedFile>, (String, bool)> {
    let meta = std::fs::metadata(path).map_err(|err| format_io_stat_error(&err, path))?;
    if !meta.is_file() {
        return Err((format!("Not a regular file: {}", path.display()), false));
    }
    let hit = get_cached_outline(path, fingerprint_from_meta(&meta)).map(|cached| {
        crate::utils::telemetry::record_raw_bytes(meta.len());
        PreloadedFile::CachedOutline {
            line_count: cached.line_count,
            encoding: cached.encoding,
            symbols: cached.symbols,
        }
    });
    crate::utils::telemetry::record_cache_event(
        crate::utils::telemetry::TelemetryCacheKind::Skeleton,
        hit.is_some(),
    );
    Ok(hit)
}

fn cached_skeleton(path: &Path, rel_path: &str) -> Result<Option<PreloadedFile>, (String, bool)> {
    let meta = std::fs::metadata(path).map_err(|err| format_io_stat_error(&err, path))?;
    if !meta.is_file() {
        return Err((format!("Not a regular file: {}", path.display()), false));
    }
    let hit = get_cached_skeleton(path, fingerprint_from_meta(&meta), rel_path).map(|cached| {
        crate::utils::telemetry::record_raw_bytes(meta.len());
        PreloadedFile::CachedSkeleton(cached)
    });
    crate::utils::telemetry::record_cache_event(
        crate::utils::telemetry::TelemetryCacheKind::Skeleton,
        hit.is_some(),
    );
    Ok(hit)
}

fn execute_file_load_plan(plan: &FileLoadPlan) -> Result<PreloadedFile, (String, bool)> {
    let stop_after = if plan.needs_full_lines || plan.needs_symbols {
        None
    } else {
        plan.max_slice_end
    };
    let mut loaded = read_text_file_bounded_single_open(
        &plan.abs_path,
        DEFAULT_MAX_FILE_BYTES,
        stop_after,
        plan.needs_revision,
        plan.needs_symbols,
    )?;
    let symbols = if plan.needs_symbols {
        let abs_str = plan.abs_path.to_string_lossy();
        let stable = is_stable_outline_read(&plan.abs_path, loaded.fingerprint, loaded.raw_bytes);
        let cached = if !plan.needs_outline_cache_only && stable {
            get_cached_outline_with_hash(&plan.abs_path, loaded.fingerprint, loaded.content_hash)
                .map(|c| c.symbols)
        } else {
            None
        };
        let extracted = if let Some(s) = cached {
            s
        } else {
            let s = extract_symbols_from_lines(&abs_str, &loaded.lines);
            if stable {
                set_cached_outline_with_hash(
                    &plan.abs_path,
                    loaded.fingerprint,
                    loaded.total_lines,
                    loaded.encoding,
                    s.clone(),
                    loaded.content_hash,
                );
            }
            s
        };
        if let Some(ref rel_path) = plan.needs_skeleton_cache_rel {
            let encoding_tag = format_encoding_tag(loaded.encoding);
            let built =
                build_skeleton_section(rel_path, &abs_str, &loaded.lines, &extracted, encoding_tag);
            if stable {
                set_cached_skeleton(
                    &plan.abs_path,
                    loaded.fingerprint,
                    rel_path.clone(),
                    built.clone(),
                    loaded.content_hash,
                );
            }
            loaded.record_served_bytes();
            return Ok(PreloadedFile::CachedSkeleton(built));
        }
        Some(extracted)
    } else {
        None
    };

    Ok(PreloadedFile::Loaded {
        file: loaded,
        symbols,
    })
}

pub(super) fn preload_unique_files(
    mut plans: Vec<FileLoadPlan>,
) -> HashMap<PathBuf, Result<PreloadedFile, (String, bool)>> {
    let mut map = HashMap::with_capacity(plans.len());
    // Keep cache hits off the worker pool. Mixed slice and symbol requests still need file data.
    plans.retain(|plan| {
        if plan.needs_outline_cache_only
            && let Some(hit) = cached_outline(&plan.abs_path).transpose()
        {
            map.insert(plan.abs_path.clone(), hit);
            return false;
        }
        if let Some(ref rel_path) = plan.needs_skeleton_cache_rel
            && let Some(hit) = cached_skeleton(&plan.abs_path, rel_path).transpose()
        {
            map.insert(plan.abs_path.clone(), hit);
            return false;
        }
        true
    });
    if plans.len() <= 1 {
        for plan in plans {
            let res = execute_file_load_plan(&plan);
            map.insert(plan.abs_path, res);
        }
        return map;
    }

    let workers = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .clamp(2, 8)
        .min(plans.len());
    let next_idx = AtomicUsize::new(0);
    let mut results: Vec<PreloadSlot> = (0..plans.len()).map(|_| None).collect();

    let call_stats = crate::utils::telemetry::current_call_stats();
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let plans_ref = &plans;
            let cursor = &next_idx;
            let worker_stats = call_stats.clone();
            handles.push(scope.spawn(move || {
                let _guard = worker_stats.map(crate::utils::telemetry::SyncCallStatsGuard::enter);
                let mut local = Vec::new();
                loop {
                    let idx = cursor.fetch_add(1, Ordering::AcqRel);
                    let Some(plan) = plans_ref.get(idx) else {
                        break;
                    };
                    let res = execute_file_load_plan(plan);
                    local.push((idx, plan.abs_path.clone(), res));
                }
                local
            }));
        }
        for h in handles {
            if let Ok(local) = h.join() {
                for (idx, path, res) in local {
                    if let Some(slot) = results.get_mut(idx) {
                        *slot = Some((path, res));
                    }
                }
            }
        }
    });

    for (idx, item) in results.into_iter().enumerate() {
        if let Some((path, res)) = item {
            map.insert(path, res);
        } else if let Some(plan) = plans.get(idx) {
            let res = execute_file_load_plan(plan);
            map.insert(plan.abs_path.clone(), res);
        }
    }
    map
}

pub(super) fn format_encoding_tag(encoding: TextFileEncoding) -> &'static str {
    if matches!(encoding, TextFileEncoding::Gb18030) {
        " [encoding: gb18030 (read-only)]"
    } else {
        ""
    }
}

pub(super) fn rel_display_path(base_cwd: &Path, abs_path: &Path) -> String {
    let rel = to_posix_path(&relative_path(base_cwd, abs_path));
    if rel.is_empty() {
        abs_path
            .file_name()
            .map_or_default(|n| n.to_string_lossy().into_owned())
    } else {
        rel
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_preload_skips_sha256_and_symbol_preload_computes_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("sample.rs");
        let body = b"line1\nline2\nline3\nline4\n";
        std::fs::write(&path, body)?;

        let range_only = read_text_file_bounded_single_open(
            &path,
            DEFAULT_MAX_FILE_BYTES,
            Some(2),
            false,
            false,
        )
        .map_err(|(msg, _)| msg)?;
        assert_eq!(range_only.content_hash, None);
        assert_eq!(range_only.lines, vec!["line1", "line2"]);
        assert_eq!(range_only.total_lines, 5);

        let with_symbols =
            read_text_file_bounded_single_open(&path, DEFAULT_MAX_FILE_BYTES, None, false, true)
                .map_err(|(msg, _)| msg)?;
        assert_eq!(with_symbols.content_hash, Some(content_sha256(body)));
        assert_eq!(with_symbols.lines.len(), 5);
        Ok(())
    }
}
