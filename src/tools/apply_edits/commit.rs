use std::future::Future;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::Notify;

use crate::protocol::mcp::McpToolResult;

use super::{
    DEFAULT_INLINE_MAX_BYTES, DEFAULT_MAX_FILE_BYTES, Digest, ErrorKind, File, HASH_CHUNK_BYTES,
    HashSet, OVERWRITE_HEADER_PEEK_BYTES, PENDING_EDIT_COMMIT, Path, PathBuf, PlannedWrite, Read,
    Sha256, Write, detect_utf16_bom, format_error_bullets_within_bytes, fs,
    invalidate_caches_after_write, is_likely_binary, read_regular_file_nofollow_bounded,
    relative_path, resolve_path,
};

static ACTIVE_ATOMIC_EDITS: AtomicUsize = AtomicUsize::new(0);
static ATOMIC_EDIT_DONE: LazyLock<Notify> = LazyLock::new(Notify::new);

struct ActiveAtomicEditGuard;

impl ActiveAtomicEditGuard {
    fn enter() -> Self {
        ACTIVE_ATOMIC_EDITS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for ActiveAtomicEditGuard {
    fn drop(&mut self) {
        if ACTIVE_ATOMIC_EDITS.fetch_sub(1, Ordering::AcqRel) == 1 {
            ATOMIC_EDIT_DONE.notify_waiters();
        }
    }
}

pub(super) fn spawn_tracked_atomic_edit<F>(fut: F) -> tokio::task::JoinHandle<McpToolResult>
where
    F: Future<Output = McpToolResult> + Send + 'static,
{
    let guard = ActiveAtomicEditGuard::enter();
    tokio::spawn(async move {
        let _guard = guard;
        fut.await
    })
}

pub(super) async fn join_tracked_atomic_edit(
    handle: tokio::task::JoinHandle<McpToolResult>,
) -> McpToolResult {
    handle.await.unwrap_or_else(|err| McpToolResult {
        text: format!("Edit interrupted; inspect files before retrying: {err}"),
        is_error: true,
    })
}

/// Waits up to `timeout` for any in-flight atomic `apply_edits` commit, rollback, or
/// `PENDING_EDIT_COMMIT` blocking worker to finish before process shutdown.
/// Returns immediately when no edit write or rollback is active.
pub(crate) async fn wait_for_pending_edit_commit(timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    while ACTIVE_ATOMIC_EDITS.load(Ordering::Acquire) > 0 {
        let notified = ATOMIC_EDIT_DONE.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if ACTIVE_ATOMIC_EDITS.load(Ordering::Acquire) == 0 {
            break;
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            return;
        }
    }
    let _ = tokio::time::timeout_at(deadline, PENDING_EDIT_COMMIT.lock()).await;
}

fn open_regular_file_nofollow(path: &Path) -> Result<File, std::io::Error> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags};
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = rustix::fs::open(path, flags, Mode::empty()).map_err(std::io::Error::from)?;
        Ok(File::from(fd))
    }
    #[cfg(not(unix))]
    {
        let smeta = fs::symlink_metadata(path)?;
        if smeta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "refusing to follow symlink",
            ));
        }
        File::open(path)
    }
}

fn read_file_header_bytes(file_path: &Path, max_bytes: usize) -> Result<Vec<u8>, std::io::Error> {
    let mut file = open_regular_file_nofollow(file_path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut buf = vec![0u8; max_bytes];
    let n = file.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

fn hash_bytes_sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

// Older, stable files are common in large batches. Compare bytes directly to avoid
// hashing both buffers. Age alone cannot detect a same-length rewrite.
fn matches_bytes(path: &Path, expected: &[u8]) -> bool {
    let Ok(mut file) = open_regular_file_nofollow(path) else {
        return false;
    };
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() == expected.len() as u64)
    {
        return false;
    }
    let mut buf = vec![0; HASH_CHUNK_BYTES.min(expected.len())];
    for chunk in expected.chunks(HASH_CHUNK_BYTES) {
        let Some(dst) = buf.get_mut(..chunk.len()) else {
            return false;
        };
        if file.read_exact(dst).is_err() || dst != chunk {
            return false;
        }
    }
    matches!(file.read(&mut [0]), Ok(0))
}

fn hash_file_nofollow_exact(path: &Path, expected_len: u64) -> Option<[u8; 32]> {
    let file = open_regular_file_nofollow(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() != expected_len {
        return None;
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_CHUNK_BYTES].into_boxed_slice();
    let mut reader = file.take(expected_len.saturating_add(1));
    let mut total: u64 = 0;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        let chunk = buf.get(..n)?;
        hasher.update(chunk);
        total = total.saturating_add(u64::try_from(n).ok()?);
        if total > expected_len {
            return None;
        }
    }
    if total != expected_len {
        return None;
    }
    Some(hasher.finalize().into())
}

fn classify_non_text_overwrite_buffer(buf: &[u8], rel_path: &str) -> Option<String> {
    if let Some(utf16_bom) = detect_utf16_bom(buf) {
        return Some(format!(
            "{rel_path}: UTF-16 encoded file is not supported (convert to UTF-8 first) [{}]",
            utf16_bom.label()
        ));
    }
    if is_likely_binary(buf) {
        return Some(format!(
            "{rel_path}: Cannot overwrite binary file with text content"
        ));
    }
    None
}

pub(super) fn read_overwrite_original(
    write_target_path: &Path,
    size: u64,
    rel_path: &str,
) -> Result<Vec<u8>, String> {
    if size > DEFAULT_MAX_FILE_BYTES {
        return Err(format!(
            "{rel_path}: File exceeds maximum size ({size} bytes > {DEFAULT_MAX_FILE_BYTES} bytes)"
        ));
    }
    if size > OVERWRITE_HEADER_PEEK_BYTES as u64 {
        let header = read_file_header_bytes(write_target_path, OVERWRITE_HEADER_PEEK_BYTES)
            .map_err(|e| format!("{rel_path}: {e}"))?;
        if let Some(err) = classify_non_text_overwrite_buffer(&header, rel_path) {
            return Err(err);
        }
    }
    let buffer =
        read_regular_file_nofollow_bounded(write_target_path, DEFAULT_MAX_FILE_BYTES, false)
            .map_err(|e| format!("{rel_path}: {e}"))?;
    if let Some(err) = classify_non_text_overwrite_buffer(&buffer, rel_path) {
        return Err(err);
    }
    Ok(buffer)
}

/// Returns true if any path segment targets Git internal metadata (`.git`).
#[must_use]
pub fn is_git_internal_path(file_path: &str) -> bool {
    for raw_seg in file_path.split(['/', '\\']) {
        if raw_seg.is_empty() {
            continue;
        }
        let mut seg = raw_seg.to_lowercase();
        if cfg!(windows) {
            seg = seg.trim_end_matches(['.', ' ']).to_string();
            if let Some((before_colon, _)) = seg.split_once(':') {
                seg = before_colon.trim_end_matches(['.', ' ']).to_string();
            }
        }
        if seg == ".git"
            || (cfg!(windows)
                && seg.strip_prefix("git~").is_some_and(|n| {
                    !n.is_empty() && n.len() <= 4 && n.bytes().all(|b| b.is_ascii_digit())
                }))
        {
            return true;
        }
    }
    false
}

/// Returns true if `target_path` lies within (or equals) `base_dir`.
#[must_use]
pub fn is_path_within_dir(target_path: &Path, base_dir: &Path) -> bool {
    let norm_base = resolve_path(&base_dir.to_string_lossy(), None);
    let norm_target = resolve_path(&target_path.to_string_lossy(), None);
    let rel = if cfg!(windows) {
        let b = PathBuf::from(norm_base.to_string_lossy().to_lowercase());
        let t = PathBuf::from(norm_target.to_string_lossy().to_lowercase());
        relative_path(&b, &t)
    } else {
        relative_path(&norm_base, &norm_target)
    };
    let rel_str = rel.to_string_lossy();
    if rel_str.is_empty() {
        return true;
    }
    if rel.is_absolute() || rel_str == ".." {
        return false;
    }
    let sep = std::path::MAIN_SEPARATOR;
    !rel_str.starts_with(&format!("..{sep}")) && !rel_str.starts_with("../")
}

pub(super) fn is_outside_cwd_write_allowed() -> bool {
    crate::utils::env_flags::env_var_is_truthy("AGY_FAST_ALLOW_OUTSIDE_CWD")
}

pub(super) fn canonicalize_target_path(abs_path: &Path) -> PathBuf {
    if let Ok(real) = fs::canonicalize(abs_path) {
        return real;
    }
    let mut trailing: Vec<std::ffi::OsString> = Vec::new();
    let mut current = abs_path.to_path_buf();
    loop {
        let Some(parent) = current.parent() else {
            return abs_path.to_path_buf();
        };
        if parent == current {
            return abs_path.to_path_buf();
        }
        if let Some(name) = current.file_name() {
            trailing.push(name.to_os_string());
        }
        current = parent.to_path_buf();
        if let Ok(mut real_ancestor) = fs::canonicalize(&current) {
            for seg in trailing.into_iter().rev() {
                real_ancestor.push(seg);
            }
            return real_ancestor;
        }
    }
}

fn find_missing_ancestor_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut current = resolve_path(&dir.to_string_lossy(), None);
    loop {
        match fs::symlink_metadata(&current) {
            Err(err) if err.kind() == ErrorKind::NotFound => {
                missing.push(current.clone());
                let Some(parent) = current.parent() else {
                    break;
                };
                if parent == current {
                    break;
                }
                current = parent.to_path_buf();
            }
            Ok(_) | Err(_) => break,
        }
    }
    missing
}

#[cfg(unix)]
fn apply_file_mode(file: &File, mode: u32) -> Result<(), std::io::Error> {
    use std::os::unix::fs::PermissionsExt;
    if file.metadata().ok().map(|meta| metadata_mode(&meta)) != Some(mode) {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches unix apply_file_mode signature"
)]
fn apply_file_mode(_file: &File, _mode: u32) -> Result<(), std::io::Error> {
    Ok(())
}

fn write_staged_temp_file(
    dir: &Path,
    bytes: &[u8],
    mode: Option<u32>,
) -> Result<tempfile::NamedTempFile, std::io::Error> {
    let mut named = tempfile::Builder::new()
        .prefix(".agy-edit-")
        .make_in(dir, |path| {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            if let Some(m) = mode {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(m);
            }
            opts.open(path)
        })?;
    named.write_all(bytes)?;
    if let Some(m) = mode {
        apply_file_mode(named.as_file(), m)?;
    }
    Ok(named)
}

fn open_write_nofollow(path: &Path, mode: Option<u32>) -> Result<File, std::io::Error> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed());
        if let Some(m) = mode {
            opts.mode(m);
        }
    }
    #[cfg(not(unix))]
    let _ = mode;
    opts.open(path)
}

#[cfg(unix)]
pub(super) fn metadata_mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
pub(super) fn metadata_mode(_meta: &fs::Metadata) -> u32 {
    0o644
}

#[cfg(unix)]
fn restore_symlink(target: &Path, link_path: &Path) -> Result<(), std::io::Error> {
    std::os::unix::fs::symlink(target, link_path)
}

#[cfg(not(unix))]
fn restore_symlink(_target: &Path, _link_path: &Path) -> Result<(), std::io::Error> {
    Err(std::io::Error::new(
        ErrorKind::Unsupported,
        "symlink restoration unsupported on this platform",
    ))
}

fn write_bytes_with_fallback(
    target: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    allow_replace_symlink: bool,
    no_clobber: bool,
    disallow_dir_set: Option<&HashSet<PathBuf>>,
    on_started_mutation: &mut dyn FnMut(),
) -> Result<File, std::io::Error> {
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp_path = write_staged_temp_file(dir, bytes, mode)?;
    if no_clobber {
        return match tmp_path.persist_noclobber(target) {
            Ok(file) => {
                on_started_mutation();
                Ok(file)
            }
            Err(err) => {
                let kind = err.error.kind();
                let message = if kind == ErrorKind::AlreadyExists {
                    format!(
                        "Edit conflict: {} appeared after planning; re-read and retry",
                        target.display()
                    )
                } else {
                    err.error.to_string()
                };
                drop(err);
                Err(std::io::Error::new(kind, message))
            }
        };
    }
    let persist_err = match tmp_path.persist(target) {
        Ok(file) => {
            on_started_mutation();
            return Ok(file);
        }
        Err(err) => err,
    };
    let rename_err = persist_err.error;
    drop(persist_err.file);
    if disallow_dir_set.is_some_and(|s| s.contains(target)) {
        return Err(rename_err);
    }
    if allow_replace_symlink {
        match fs::remove_file(target) {
            Ok(()) => on_started_mutation(),
            Err(rm_err) if rm_err.kind() == ErrorKind::NotFound => {}
            Err(rm_err) => return Err(rm_err),
        }
    } else {
        match fs::symlink_metadata(target) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    "refusing to overwrite unexpected symlink on rename fallback",
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let mut file = open_write_nofollow(target, mode)?;
    on_started_mutation();
    file.write_all(bytes)?;
    if let Some(m) = mode {
        let _ = apply_file_mode(&file, m);
    }
    Ok(file)
}

#[derive(Default)]
pub(super) struct Receipt {
    files: Vec<(usize, Option<FileIdentity>)>,
    dirs: Vec<(PathBuf, Option<FileIdentity>)>,
}

#[cfg(unix)]
type FileIdentity = File;
#[cfg(not(unix))]
type FileIdentity = std::time::SystemTime;

fn same_file(original: Option<&FileIdentity>, current: &fs::Metadata) -> bool {
    let Some(original) = original else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        original
            .metadata()
            .is_ok_and(|m| m.dev() == current.dev() && m.ino() == current.ino())
    }
    #[cfg(not(unix))]
    {
        current.created().ok() == Some(*original)
    }
}

fn directory_identity(path: &Path) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        File::open(path).ok()
    }
    #[cfg(not(unix))]
    {
        fs::symlink_metadata(path).ok()?.created().ok()
    }
}

fn same_directory(path: &Path, original: Option<&FileIdentity>) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    meta.is_dir() && canonicalize_target_path(path) == path && same_file(original, &meta)
}

fn write_planned_files(plans: &[PlannedWrite], rollback: bool) -> Result<Receipt, String> {
    let mut written: Vec<usize> = Vec::new();
    let mut receipt = Receipt::default();
    let mut created_dir_set: HashSet<PathBuf> = HashSet::new();
    let mut failed_path = "";

    let write_res: Result<(), std::io::Error> = (|| {
        for (idx, plan) in plans.iter().enumerate() {
            if plan.is_no_op {
                continue;
            }
            failed_path = &plan.rel_path;
            let target = &plan.write_target_path;
            let dir = target
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            for d in find_missing_ancestor_dirs(dir).into_iter().rev() {
                match fs::create_dir(&d) {
                    Ok(()) => {
                        created_dir_set.insert(d.clone());
                        let identity = directory_identity(&d);
                        receipt.dirs.push((d, identity));
                    }
                    Err(e) if e.kind() == ErrorKind::AlreadyExists && d.is_dir() => {}
                    Err(e) => return Err(e),
                }
            }
            if fs::canonicalize(dir)? != dir {
                return Err(std::io::Error::other(
                    "Edit conflict: parent directory changed",
                ));
            }
            let mut pushed = false;
            let file = write_bytes_with_fallback(
                target,
                plan.new_content.as_bytes(),
                plan.original_mode,
                plan.original_symlink_target.is_some(),
                plan.created,
                Some(&created_dir_set),
                &mut || {
                    if !pushed {
                        written.push(idx);
                        pushed = true;
                    }
                },
            )?;
            if rollback {
                #[cfg(unix)]
                let identity = Some(file);
                // A live write handle can block Windows shell redirection during verification.
                #[cfg(not(unix))]
                let identity = file.metadata().and_then(|m| m.created()).ok();
                receipt.files.push((idx, identity));
            }
        }
        Ok(())
    })();

    let Err(err) = write_res else {
        return Ok(receipt);
    };

    let mut failures = restore_writes(written.iter().rev().map(|&idx| &plans[idx]));
    cleanup_directories(&receipt, &mut failures);
    if !written.is_empty() || !receipt.dirs.is_empty() {
        invalidate_plans(plans);
    }
    if !failures.is_empty() {
        failures.insert(0, format!("Original write error: {failed_path}: {err}"));
        return Err(format_error_bullets_within_bytes(
            "Write failed (rollback incomplete; inspect affected files before retrying):",
            &failures,
            DEFAULT_INLINE_MAX_BYTES,
        ));
    }
    Err(format!(
        "Write failed (changes rolled back): {failed_path}: {err}"
    ))
}

fn restore_writes<'a>(writes: impl Iterator<Item = &'a PlannedWrite>) -> Vec<String> {
    let mut rollback_failures: Vec<String> = Vec::new();
    for item in writes {
        let target = &item.write_target_path;
        let rb_res: Result<(), std::io::Error> =
            if let Some(ref sym_target) = item.original_symlink_target {
                if cfg!(unix) {
                    let _ = fs::remove_file(target);
                }
                restore_symlink(sym_target, target)
            } else if item.existed {
                if let Some(ref orig_buf) = item.original_buffer {
                    write_bytes_with_fallback(
                        target,
                        orig_buf,
                        item.original_mode,
                        false,
                        false,
                        None,
                        &mut || {},
                    )
                    .map(drop)
                } else {
                    Ok(())
                }
            } else {
                match fs::remove_file(target) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                }
            };
        if let Err(rb_err) = rb_res {
            rollback_failures.push(format!("{}: {rb_err}", item.rel_path));
        }
    }

    rollback_failures
}

fn cleanup_directories(receipt: &Receipt, rollback_failures: &mut Vec<String>) {
    for (d, original) in receipt.dirs.iter().rev() {
        if !same_directory(d, original.as_ref()) {
            rollback_failures.push(format!(
                "{}: directory changed during verification",
                d.display()
            ));
            continue;
        }
        if let Err(cleanup_err) = fs::remove_dir(d)
            && cleanup_err.kind() != ErrorKind::NotFound
        {
            rollback_failures.push(format!("{}: {cleanup_err}", d.display()));
        }
    }
}

fn restore_verified(item: &PlannedWrite, original: Option<&FileIdentity>) -> std::io::Result<()> {
    let target = &item.write_target_path;
    let dir = target
        .parent()
        .ok_or_else(|| std::io::Error::other("missing parent"))?;
    let unchanged = |path: &Path| {
        fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && same_file(original, &m))
            && matches_bytes(path, item.new_content.as_bytes())
    };
    if canonicalize_target_path(target) != *target || !unchanged(target) {
        return Err(std::io::Error::other(
            "changed during verification; left untouched",
        ));
    }
    let staged = item
        .original_buffer
        .as_deref()
        .map(|bytes| write_staged_temp_file(dir, bytes, item.original_mode))
        .transpose()?;
    // Claim the path before checking it again. Never overwrite a concurrent save.
    let hold = tempfile::Builder::new()
        .prefix(".agy-recovery-")
        .tempdir_in(dir)?;
    let saved = hold.path().join("saved");
    fs::rename(target, &saved)?;
    let recovery = hold.keep();
    let result = if !unchanged(&saved) {
        Err(std::io::Error::other("changed during recovery"))
    } else if let Some(link) = &item.original_symlink_target {
        restore_symlink(link, target)
    } else if let Some(file) = staged {
        file.persist_noclobber(target)
            .map(drop)
            .map_err(|err| err.error)
    } else {
        Ok(())
    };
    if let Err(err) = &result
        && fs::hard_link(&saved, target).is_err()
    {
        return Err(std::io::Error::other(format!(
            "{err}; retained at {}",
            saved.display()
        )));
    }
    fs::remove_file(&saved)?;
    fs::remove_dir(recovery)?;
    result
}

pub(super) async fn rollback_verified_edits(plans: Vec<PlannedWrite>, receipt: Receipt) -> String {
    let guard = PENDING_EDIT_COMMIT.lock().await;
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let mut failures = Vec::new();
        for (index, identity) in receipt.files.iter().rev() {
            let item = &plans[*index];
            if let Err(err) = restore_verified(item, identity.as_ref()) {
                failures.push(format!("#{} skipped: {err}: {}", index + 1, item.rel_path));
            }
        }
        cleanup_directories(&receipt, &mut failures);
        invalidate_plans(&plans);
        if failures.is_empty() {
            "Changes rolled back.".to_owned()
        } else {
            format_error_bullets_within_bytes("Rollback incomplete:", &failures, 1500)
        }
    })
    .await
    .unwrap_or_else(|e| format!("Rollback incomplete: {e}"))
}

fn commit_planned_writes_sync(plans: &[PlannedWrite], rollback: bool) -> Result<Receipt, String> {
    for plan in plans {
        if cfg!(not(unix)) && rollback && plan.original_symlink_target.is_some() {
            return Err("Verification rollback cannot restore a dangling symlink on this platform (0 files modified)".to_owned());
        }
        let target = &plan.write_target_path;
        let current = match fs::symlink_metadata(target) {
            Ok(meta) => Some(meta),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        };
        let matches = if let Some(ref orig_sym) = plan.original_symlink_target {
            current.as_ref().is_some_and(|m| m.file_type().is_symlink())
                && fs::read_link(target).ok().as_ref() == Some(orig_sym)
        } else if !plan.existed {
            current.is_none()
        } else if let (Some(meta), Some(orig_buf)) =
            (current.as_ref(), plan.original_buffer.as_ref())
            && !meta.file_type().is_symlink()
            && meta.is_file()
            && let Ok(expected_len) = u64::try_from(orig_buf.len())
        {
            meta.len() == expected_len
                && expected_len <= DEFAULT_MAX_FILE_BYTES
                && if meta
                    .modified()
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age.as_secs() >= 2)
                {
                    matches_bytes(target, orig_buf)
                } else {
                    hash_file_nofollow_exact(target, expected_len)
                        == Some(hash_bytes_sha256(orig_buf))
                }
        } else {
            false
        };
        if !matches {
            return Err(format!(
                "Edit conflict: {} changed after planning; re-read and retry",
                plan.rel_path
            ));
        }
    }

    write_planned_files(plans, rollback)
}

pub(super) async fn commit_planned_writes(
    plans: Vec<PlannedWrite>,
    rollback: bool,
) -> Result<(Vec<PlannedWrite>, Receipt), String> {
    let guard = PENDING_EDIT_COMMIT.lock().await;
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let dirs = commit_planned_writes_sync(&plans, rollback)?;
        invalidate_plans(&plans);
        Ok((plans, dirs))
    })
    .await
    .map_err(|err| format!("Write failed (commit task panicked or cancelled): {err}"))?
}

fn invalidate_plans(plans: &[PlannedWrite]) {
    let mut affected_paths: Vec<PathBuf> = Vec::new();
    for plan in plans {
        if plan.is_no_op {
            continue;
        }
        affected_paths.push(plan.abs_path.clone());
        if plan.write_target_path != plan.abs_path {
            affected_paths.push(plan.write_target_path.clone());
        }
    }
    if !affected_paths.is_empty() {
        invalidate_caches_after_write(&affected_paths);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn wait_for_pending_edit_commit_blocks_while_commit_lock_held() {
        let idle_start = tokio::time::Instant::now();
        wait_for_pending_edit_commit(Duration::from_millis(500)).await;
        assert!(
            idle_start.elapsed() < Duration::from_millis(100),
            "idle wait must return promptly"
        );

        let guard = PENDING_EDIT_COMMIT.lock().await;
        let holder = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            std::thread::sleep(Duration::from_millis(80));
        });
        let held_start = tokio::time::Instant::now();
        wait_for_pending_edit_commit(Duration::from_secs(2)).await;
        assert!(
            held_start.elapsed() >= Duration::from_millis(60),
            "shutdown wait must let active commit worker finish"
        );
        let _ = holder.await;
    }
}
