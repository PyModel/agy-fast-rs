//! Port of `src/utils/spill.ts`.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::utils::fs_utils::{
    create_strict_dir_0700, is_owned_by_current_user, random_hex_bytes, resolve_agy_fast_cache_dir,
    resolve_path, verify_real_dir_owned,
};
use crate::utils::saved_settings::saved_setting;
use crate::utils::telemetry::scrub_secrets;
use crate::utils::utf16::{slice_utf8_bytes, utf16_len};

fn scrub_spill_secrets(raw: &str) -> Cow<'_, str> {
    scrub_secrets(raw)
}

pub const SPILL_MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
pub const SPILL_MAX_FILES: usize = 20;
pub const SPILL_TTL_MS: u64 = 24 * 60 * 60 * 1000;
pub const SPILL_DEFAULT_MIN_BODY_CHARS: usize = 400;
pub const SPILL_DEFAULT_MIN_BODY_BYTES: usize = 400;
pub const SPILL_HARD_MIN_CONTENT_BYTES: usize = 120;
pub const SPILL_MAX_FOOTER_SHARE: f64 = 0.35;
pub const SPILL_CONFIG_MAX_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpillToolName {
    RunChecks,
    ApplyEdits,
    BatchSearch,
    QuickOutline,
    ReadSlices,
}

impl SpillToolName {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RunChecks => "run_checks",
            Self::ApplyEdits => "apply_edits",
            Self::BatchSearch => "batch_search",
            Self::QuickOutline => "quick_outline",
            Self::ReadSlices => "read_slices",
        }
    }
}

fn env_get(env: Option<&HashMap<String, String>>, key: &str) -> Option<String> {
    match env {
        Some(map) => map.get(key).cloned(),
        None => std::env::var(key).ok(),
    }
}

fn parse_spill_bool(val: &Value) -> Option<bool> {
    if let Some(b) = val.as_bool() {
        return Some(b);
    }
    if let Some(s) = val.as_str() {
        match s.trim().to_ascii_lowercase().as_str() {
            "0" | "off" | "false" | "no" => return Some(false),
            "1" | "on" | "true" | "yes" => return Some(true),
            _ => {}
        }
    }
    None
}

fn has_unsafe_control_chars(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'\n' | b'\r' | 0))
}

#[derive(Debug)]
struct ResolvedSpillPaths {
    cache_dir: PathBuf,
    spill_dir: PathBuf,
    strict_dirs: Vec<PathBuf>,
    custom_spill_dir: bool,
}

fn resolve_spill_paths(env: Option<&HashMap<String, String>>) -> Option<ResolvedSpillPaths> {
    if let Some(raw) = env_get(env, "AGY_FAST_SPILL_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if has_unsafe_control_chars(trimmed) {
                return None;
            }
            let spill_dir = resolve_path(trimmed, None);
            let cache_dir = spill_dir
                .parent()
                .map_or_else(|| spill_dir.clone(), Path::to_path_buf);
            return Some(ResolvedSpillPaths {
                cache_dir,
                strict_dirs: vec![spill_dir.clone()],
                spill_dir,
                custom_spill_dir: true,
            });
        }
    }
    let resolved = resolve_agy_fast_cache_dir(env, Some("spills"), true)?;
    Some(ResolvedSpillPaths {
        cache_dir: resolved.cache_dir,
        spill_dir: resolved.target_dir,
        strict_dirs: resolved.strict_dirs,
        custom_spill_dir: false,
    })
}

#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn resolve_spill_dir(env: Option<&HashMap<String, String>>) -> Option<PathBuf> {
    resolve_spill_paths(env).map(|p| p.spill_dir)
}

fn has_explicit_spill_env_scope(env: Option<&HashMap<String, String>>) -> bool {
    env_get(env, "AGY_FAST_SPILL_DIR").is_some_and(|v| !v.trim().is_empty())
        || env_get(env, "AGY_FAST_CACHE_DIR").is_some_and(|v| !v.trim().is_empty())
        || env_get(env, "GEMINI_HOME").is_some_and(|v| !v.trim().is_empty())
}

#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn is_spill_enabled(env: Option<&HashMap<String, String>>) -> bool {
    if let Some(raw) = env_get(env, "AGY_FAST_SPILL") {
        let norm = raw.trim().to_ascii_lowercase();
        if !norm.is_empty() {
            return !matches!(norm.as_str(), "0" | "off" | "false" | "no");
        }
    }
    let has_custom_spill_dir =
        env_get(env, "AGY_FAST_SPILL_DIR").is_some_and(|v| !v.trim().is_empty());
    // Under a test runner, default spill to off unless an explicit spill/cache/GEMINI_HOME
    // override is supplied so tests never pollute `~/.gemini/cache/agy-fast/spills`.
    if crate::utils::env_flags::is_test_runner_env(env) && !has_explicit_spill_env_scope(env) {
        return false;
    }
    if has_custom_spill_dir {
        return true;
    }
    saved_setting(env, "spill", parse_spill_bool).unwrap_or(true)
}

#[must_use]
pub fn format_spill_byte_size(bytes: usize) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "display formatting for byte sizes"
    )]
    let bf = bytes as f64;
    if bytes < 1024 * 1024 {
        format!("{:.1} KB", bf / 1024.0)
    } else {
        format!("{:.2} MB", bf / (1024.0 * 1024.0))
    }
}

#[must_use]
pub fn format_spill_footer(file_path: &Path, byte_length: usize) -> String {
    format_spill_footer_with_cap(file_path, byte_length, byte_length, false)
}

/// Formats the inline spill footer, explicitly reporting when the spill file hit the per-file
/// byte cap so callers know omitted content must be read from original source files.
#[must_use]
pub fn format_spill_footer_with_cap(
    file_path: &Path,
    byte_length: usize,
    original_bytes: usize,
    capped: bool,
) -> String {
    if capped {
        format!(
            "\n... [Output saved (capped at {} of {}): {}; inspect with read_file(StartLine, EndLine) or batch_search, and read omitted ranges from original source files]",
            format_spill_byte_size(byte_length),
            format_spill_byte_size(original_bytes),
            file_path.display(),
        )
    } else {
        format!(
            "\n... [Full output saved: {} ({}); inspect with read_file(StartLine, EndLine) or batch_search]",
            file_path.display(),
            format_spill_byte_size(byte_length)
        )
    }
}

#[derive(Debug, Clone)]
pub struct CappedSpillPayload {
    pub payload: String,
    pub bytes: usize,
    pub original_bytes: usize,
    pub capped: bool,
}

#[must_use]
pub fn cap_spill_content(raw_content: &str, max_bytes: usize) -> CappedSpillPayload {
    let limit = if max_bytes == 0 {
        SPILL_MAX_FILE_BYTES
    } else {
        max_bytes
    };
    let original_bytes = raw_content.len();
    if original_bytes <= limit {
        return CappedSpillPayload {
            payload: raw_content.to_string(),
            bytes: original_bytes,
            original_bytes,
            capped: false,
        };
    }
    let limit_label = format_spill_byte_size(limit);
    let cap_note =
        format!("\n... [spill capped at {limit_label}; original {original_bytes} bytes]\n");
    if limit <= cap_note.len() {
        let sliced = slice_utf8_bytes(raw_content, limit).to_string();
        let bytes = sliced.len();
        return CappedSpillPayload {
            payload: sliced,
            bytes,
            original_bytes,
            capped: true,
        };
    }
    let sliced = slice_utf8_bytes(raw_content, limit - cap_note.len());
    let payload = format!("{sliced}{cap_note}");
    let bytes = payload.len();
    CappedSpillPayload {
        payload,
        bytes,
        original_bytes,
        capped: true,
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn random_hex_12() -> String {
    random_hex_bytes(6)
}

fn build_spill_filename(tool: SpillToolName, ts_ms: u64, rand_hex: &str) -> String {
    format!("spill-{ts_ms}-{}-{rand_hex}.txt", tool.as_str())
}

fn ensure_safe_spill_dir(paths: &ResolvedSpillPaths) -> Option<PathBuf> {
    let real_spill = create_strict_dir_0700(&paths.spill_dir, &paths.strict_dirs)?;
    if !verify_real_dir_owned(&real_spill) {
        return None;
    }
    for d in &paths.strict_dirs {
        if !verify_real_dir_owned(d) {
            return None;
        }
    }
    if !paths.custom_spill_dir {
        if real_spill.file_name() != Some(std::ffi::OsStr::new("spills")) {
            return None;
        }
        let real_cache = std::fs::canonicalize(&paths.cache_dir).ok()?;
        if !verify_real_dir_owned(&real_cache) || real_spill.parent() != Some(real_cache.as_path())
        {
            return None;
        }
    }
    Some(real_spill)
}

fn verify_existing_safe_spill_dir(paths: &ResolvedSpillPaths) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(&paths.spill_dir).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return None;
    }
    let real_spill = std::fs::canonicalize(&paths.spill_dir).ok()?;
    if !verify_real_dir_owned(&real_spill) {
        return None;
    }
    for d in &paths.strict_dirs {
        if !verify_real_dir_owned(d) {
            return None;
        }
    }
    if !paths.custom_spill_dir {
        if real_spill.file_name() != Some(std::ffi::OsStr::new("spills")) {
            return None;
        }
        let real_cache = std::fs::canonicalize(&paths.cache_dir).ok()?;
        if !verify_real_dir_owned(&real_cache) || real_spill.parent() != Some(real_cache.as_path())
        {
            return None;
        }
    }
    Some(real_spill)
}

fn spill_filename_tool(name: &str) -> Option<&str> {
    let body = name.strip_prefix("spill-")?.strip_suffix(".txt")?;
    let (ts, tail) = body.split_once('-')?;
    if ts.is_empty() || !ts.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (tool, hex_part) = tail.rsplit_once('-')?;
    (!tool.is_empty() && !hex_part.is_empty() && hex_part.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(tool)
}

/// Rotates spill files with TTL cleanup across expired files and owner-scoped count retention so
/// a spill commit from one tool (e.g. `read_slices`/`quick_outline`) never count-evicts unexpired
/// spill files owned by another tool (e.g. an in-flight `batch_search` writer).
pub fn rotate_spill_files(
    spill_dir: &Path,
    keep_file_name: &str,
    now_ms: u64,
    max_files: usize,
    ttl_ms: u64,
) {
    let Ok(entries) = std::fs::read_dir(spill_dir) else {
        return;
    };
    let cutoff = now_ms.saturating_sub(ttl_ms);
    let owner_tool = spill_filename_tool(keep_file_name);
    let mut survivors_by_tool: BTreeMap<String, Vec<(String, PathBuf, u64)>> = BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(tool) = spill_filename_tool(&name).map(str::to_owned) else {
            continue;
        };
        let full = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || !is_owned_by_current_user(&meta) {
            continue;
        }
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        if name != keep_file_name && mtime_ms < cutoff {
            let _ = std::fs::remove_file(&full);
            continue;
        }
        // Only count-rotate the calling tool's bucket when known so concurrent writers in other
        // tool buckets cannot have their unexpired spill files evicted cross-tool.
        if let Some(owner) = owner_tool
            && tool != owner
        {
            continue;
        }
        survivors_by_tool
            .entry(tool)
            .or_default()
            .push((name, full, mtime_ms));
    }
    let limit = max_files.max(1);
    for mut survivors in survivors_by_tool.into_values() {
        if survivors.len() <= limit {
            continue;
        }
        survivors.sort_by(|a, b| {
            if a.0 == keep_file_name && b.0 != keep_file_name {
                return std::cmp::Ordering::Less;
            }
            if b.0 == keep_file_name && a.0 != keep_file_name {
                return std::cmp::Ordering::Greater;
            }
            b.2.cmp(&a.2).then_with(|| b.0.cmp(&a.0))
        });
        for (name, full, _) in survivors.into_iter().skip(limit) {
            if name != keep_file_name {
                let _ = std::fs::remove_file(full);
            }
        }
    }
}

fn sweep_resolved_spill_paths(
    paths: &ResolvedSpillPaths,
    should_remove: impl Fn(u64) -> bool,
) -> usize {
    let Some(real_spill_dir) = verify_existing_safe_spill_dir(paths) else {
        return 0;
    };
    let Ok(entries) = std::fs::read_dir(&real_spill_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if spill_filename_tool(&name).is_none() {
            continue;
        }
        let full = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || !is_owned_by_current_user(&meta) {
            continue;
        }
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        if should_remove(mtime_ms) && std::fs::remove_file(&full).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Prunes recognized regular spill files strictly older than `ttl_ms` without creating any
/// directories. Safe to run opportunistically on session start so idle installations do not retain
/// expired spill copies indefinitely when no new spills are written.
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn prune_expired_spill_files(
    env: Option<&HashMap<String, String>>,
    now_ms: Option<u64>,
    ttl_ms: u64,
) -> usize {
    if crate::utils::env_flags::is_test_runner_env(env) && !has_explicit_spill_env_scope(env) {
        return 0;
    }
    let Some(paths) = resolve_spill_paths(env) else {
        return 0;
    };
    let cutoff = now_ms.unwrap_or_else(now_epoch_ms).saturating_sub(ttl_ms);
    sweep_resolved_spill_paths(&paths, |mtime_ms| mtime_ms < cutoff)
}

/// Removes all recognized regular spill files in the resolved spill directory without touching
/// symlinks or unrelated files. Used when the user explicitly disables spilling (`--spill off`).
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn purge_spill_files(env: Option<&HashMap<String, String>>) -> usize {
    let Some(paths) = resolve_spill_paths(env) else {
        return 0;
    };
    sweep_resolved_spill_paths(&paths, |_| true)
}

/// Removes all recognized regular spill files under a specific resolved `agy-fast` cache
/// directory (`<cache_dir>/spills`) without creating directories or touching symlinks.
pub(crate) fn purge_spill_files_in_cache_dir(cache_dir: &Path, strict_dirs: &[PathBuf]) -> usize {
    let spill_dir = cache_dir.join("spills");
    let mut dirs = strict_dirs.to_vec();
    if dirs.last().map(PathBuf::as_path) != Some(spill_dir.as_path()) {
        dirs.push(spill_dir.clone());
    }
    let paths = ResolvedSpillPaths {
        cache_dir: cache_dir.to_path_buf(),
        spill_dir,
        strict_dirs: dirs,
        custom_spill_dir: false,
    };
    sweep_resolved_spill_paths(&paths, |_| true)
}

fn write_exclusive_spill(
    real_spill_dir: &Path,
    tool: SpillToolName,
    ts_ms: u64,
    initial_hex: &str,
    payload: &str,
) -> Option<String> {
    for attempt in 0..3 {
        let rand_hex = if attempt == 0 {
            initial_hex.to_string()
        } else {
            random_hex_12()
        };
        let file_name = build_spill_filename(tool, ts_ms, &rand_hex);
        let target = real_spill_dir.join(&file_name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&target) {
            Ok(mut file) => {
                if file.write_all(payload.as_bytes()).is_err() {
                    let _ = std::fs::remove_file(&target);
                    return None;
                }
                return Some(file_name);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
    }
    None
}

#[derive(Debug)]
pub struct ReserveSpillOptions<'a> {
    pub tool: SpillToolName,
    pub raw_content: &'a str,
    pub total_max_chars: usize,
    pub total_max_bytes: usize,
    pub available_body_chars: usize,
    pub available_body_bytes: usize,
    pub min_body_chars: Option<usize>,
    pub min_body_bytes: Option<usize>,
    pub max_footer_share: Option<f64>,
    pub env: Option<&'a HashMap<String, String>>,
    pub now_ms: Option<u64>,
}

#[derive(Debug)]
pub struct SpillReservation {
    pub footer_chars: usize,
    pub footer_bytes: usize,
    paths: ResolvedSpillPaths,
    tool: SpillToolName,
    now_ms: u64,
    initial_hex: String,
    capped: CappedSpillPayload,
    committed: bool,
}

impl SpillReservation {
    #[must_use]
    pub(crate) fn capped_bytes(&self) -> u64 {
        u64::try_from(self.capped.bytes).unwrap_or(u64::MAX)
    }

    pub fn commit(&mut self) -> Option<String> {
        self.commit_with_delta(false)
    }

    pub(crate) fn commit_with_delta(&mut self, delta: bool) -> Option<String> {
        if self.committed {
            return None;
        }
        self.committed = true;
        let real_spill_dir = ensure_safe_spill_dir(&self.paths)?;
        let written_name = write_exclusive_spill(
            &real_spill_dir,
            self.tool,
            self.now_ms,
            &self.initial_hex,
            &self.capped.payload,
        )?;
        rotate_spill_files(
            &real_spill_dir,
            &written_name,
            self.now_ms,
            SPILL_MAX_FILES,
            SPILL_TTL_MS,
        );
        let path = self.paths.spill_dir.join(written_name);
        crate::utils::telemetry::record_wire_clamped();
        // Keep this suffix within the standard footer reservation.
        if delta && !self.capped.capped {
            return Some(format!(
                "\n... [Full output saved: {} ({}); delta only, use delta=false for unchanged ranges]",
                path.display(),
                format_spill_byte_size(self.capped.bytes)
            ));
        }
        Some(format_spill_footer_with_cap(
            &path,
            self.capped.bytes,
            self.capped.original_bytes,
            self.capped.capped,
        ))
    }
}

pub fn reserve_spill(options: &ReserveSpillOptions<'_>) -> Option<SpillReservation> {
    if !is_spill_enabled(options.env) {
        return None;
    }
    let paths = resolve_spill_paths(options.env)?;
    let scrubbed = scrub_spill_secrets(options.raw_content);
    let capped = cap_spill_content(&scrubbed, SPILL_MAX_FILE_BYTES);
    let now_ms = options.now_ms.unwrap_or_else(now_epoch_ms);
    let initial_hex = random_hex_12();
    let cand_name = build_spill_filename(options.tool, now_ms, &initial_hex);
    let cand_footer = format_spill_footer_with_cap(
        &paths.spill_dir.join(cand_name),
        capped.bytes,
        capped.original_bytes,
        capped.capped,
    );
    let footer_chars = utf16_len(&cand_footer);
    let footer_bytes = cand_footer.len();

    let min_chars = options
        .min_body_chars
        .unwrap_or(SPILL_DEFAULT_MIN_BODY_CHARS)
        .max(SPILL_HARD_MIN_CONTENT_BYTES);
    let min_bytes = options
        .min_body_bytes
        .unwrap_or(SPILL_DEFAULT_MIN_BODY_BYTES)
        .max(SPILL_HARD_MIN_CONTENT_BYTES);
    let share = options.max_footer_share.unwrap_or(SPILL_MAX_FOOTER_SHARE);
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "budget share ratio calculation"
    )]
    let max_footer_chars = (options.total_max_chars as f64 * share).floor() as usize;
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "budget share ratio calculation"
    )]
    let max_footer_bytes = (options.total_max_bytes as f64 * share).floor() as usize;

    if options.available_body_chars.saturating_sub(footer_chars) < min_chars
        || options.available_body_bytes.saturating_sub(footer_bytes) < min_bytes
        || footer_chars > max_footer_chars
        || footer_bytes > max_footer_bytes
    {
        return None;
    }

    Some(SpillReservation {
        footer_chars,
        footer_bytes,
        paths,
        tool: options.tool,
        now_ms,
        initial_hex,
        capped,
        committed: false,
    })
}

#[derive(Debug, Clone)]
pub struct WriteSpillResult {
    pub file_path: PathBuf,
    pub file_name: String,
    pub bytes: usize,
    pub original_bytes: usize,
    pub capped: bool,
    pub footer: String,
}

#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn write_spill_file(
    tool: SpillToolName,
    raw_content: &str,
    env: Option<&HashMap<String, String>>,
    max_file_bytes: Option<usize>,
) -> Option<WriteSpillResult> {
    if !is_spill_enabled(env) {
        return None;
    }
    let paths = resolve_spill_paths(env)?;
    let real_spill_dir = ensure_safe_spill_dir(&paths)?;
    let scrubbed = scrub_spill_secrets(raw_content);
    let capped = cap_spill_content(&scrubbed, max_file_bytes.unwrap_or(SPILL_MAX_FILE_BYTES));
    let now_ms = now_epoch_ms();
    let initial_hex = random_hex_12();
    let written_name =
        write_exclusive_spill(&real_spill_dir, tool, now_ms, &initial_hex, &capped.payload)?;
    rotate_spill_files(
        &real_spill_dir,
        &written_name,
        now_ms,
        SPILL_MAX_FILES,
        SPILL_TTL_MS,
    );
    let file_path = paths.spill_dir.join(&written_name);
    let footer = format_spill_footer_with_cap(
        &file_path,
        capped.bytes,
        capped.original_bytes,
        capped.capped,
    );
    Some(WriteSpillResult {
        file_path,
        file_name: written_name,
        bytes: capped.bytes,
        original_bytes: capped.original_bytes,
        capped: capped.capped,
        footer,
    })
}

pub(crate) async fn reserve_and_commit_spill_async(
    tool: SpillToolName,
    raw_content: String,
    total_max_chars: usize,
    total_max_bytes: usize,
    available_body_chars: usize,
    available_body_bytes: usize,
    min_body: Option<usize>,
) -> Option<(usize, usize, String)> {
    let raw_len = u64::try_from(raw_content.len()).unwrap_or(u64::MAX);
    let committed = tokio::task::spawn_blocking(move || {
        let mut reservation = reserve_spill(&ReserveSpillOptions {
            tool,
            raw_content: &raw_content,
            total_max_chars,
            total_max_bytes,
            available_body_chars,
            available_body_bytes,
            min_body_chars: min_body,
            min_body_bytes: min_body,
            max_footer_share: None,
            env: None,
            now_ms: None,
        })?;
        let capped_bytes = reservation.capped_bytes();
        let footer = reservation.commit()?;
        Some((
            reservation.footer_chars,
            reservation.footer_bytes,
            footer,
            capped_bytes,
        ))
    })
    .await
    .ok()
    .flatten();
    if let Some((footer_chars, footer_bytes, footer, capped_bytes)) = committed {
        // Search measures its answered sections separately from the diagnostics in the spill.
        if tool != SpillToolName::BatchSearch {
            crate::utils::telemetry::record_raw_bytes_at_least(raw_len);
        }
        crate::utils::telemetry::record_spilled_bytes(capped_bytes);
        crate::utils::telemetry::record_wire_clamped();
        return Some((footer_chars, footer_bytes, footer));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strict_temp_spill_env(tmp: &tempfile::TempDir) -> (PathBuf, HashMap<String, String>) {
        let spill_dir = tmp.path().join("spills");
        let _ = std::fs::create_dir_all(&spill_dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&spill_dir, std::fs::Permissions::from_mode(0o700));
        }
        let env = HashMap::from([
            ("HOME".to_owned(), tmp.path().to_string_lossy().into_owned()),
            (
                "USERPROFILE".to_owned(),
                tmp.path().to_string_lossy().into_owned(),
            ),
            ("AGY_FAST_SPILL".to_owned(), "1".to_owned()),
            (
                "AGY_FAST_SPILL_DIR".to_owned(),
                spill_dir.to_string_lossy().into_owned(),
            ),
        ]);
        (spill_dir, env)
    }

    #[test]
    fn rotate_does_not_evict_concurrent_over_limit_peer_tool_bucket()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let (spill_dir, env) = strict_temp_spill_env(&tmp);
        let now_ms = now_epoch_ms();

        // Simulate a concurrent BatchSearch writer that temporarily left SPILL_MAX_FILES + 3
        // fresh files on disk before its own rotation completed.
        let mut peer_paths = Vec::new();
        for i in 0..(SPILL_MAX_FILES + 3) {
            let name = build_spill_filename(
                SpillToolName::BatchSearch,
                now_ms + u64::try_from(i).unwrap_or(0),
                &format!("{i:012x}"),
            );
            let path = spill_dir.join(name);
            std::fs::write(&path, format!("batch search result {i}"))?;
            peer_paths.push(path);
        }

        // Committing ReadSlices and QuickOutline spills must only count-rotate their own buckets,
        // leaving every unexpired BatchSearch file intact.
        for i in 0..(SPILL_MAX_FILES + 2) {
            let _ = write_spill_file(
                SpillToolName::ReadSlices,
                &format!("slice {i}"),
                Some(&env),
                None,
            )
            .ok_or("expected read_slices spill")?;
        }
        let _ = write_spill_file(
            SpillToolName::QuickOutline,
            "outline payload",
            Some(&env),
            None,
        )
        .ok_or("expected quick_outline spill")?;

        for path in &peer_paths {
            assert!(
                path.is_file(),
                "concurrent over-limit batch_search spill must not be evicted by read_slices/quick_outline: {}",
                path.display()
            );
        }
        let read_slices_count = std::fs::read_dir(&spill_dir)?
            .flatten()
            .filter(|e| {
                spill_filename_tool(&e.file_name().to_string_lossy()) == Some("read_slices")
            })
            .count();
        assert_eq!(read_slices_count, SPILL_MAX_FILES);
        Ok(())
    }

    #[test]
    fn prune_expired_and_purge_only_remove_recognized_regular_spill_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let (spill_dir, env) = strict_temp_spill_env(&tmp);
        let note = spill_dir.join("notes.txt");
        std::fs::write(&note, "keep me")?;
        #[cfg(unix)]
        let symlink_spill = {
            let link = spill_dir.join("spill-1000-read_slices-abcdef012345.txt");
            std::os::unix::fs::symlink(&note, &link)?;
            link
        };

        let first = write_spill_file(SpillToolName::ReadSlices, "old excerpt", Some(&env), None)
            .ok_or("expected first spill")?;
        let now_ms = now_epoch_ms();

        // Fresh file is kept when pruning with current time.
        assert_eq!(
            prune_expired_spill_files(Some(&env), Some(now_ms), SPILL_TTL_MS),
            0
        );
        assert!(first.file_path.is_file());

        // Past-TTL prune removes only the recognized regular spill file.
        let future_ms = now_ms.saturating_add(SPILL_TTL_MS).saturating_add(60_000);
        assert_eq!(
            prune_expired_spill_files(Some(&env), Some(future_ms), SPILL_TTL_MS),
            1
        );
        assert!(!first.file_path.exists());
        assert!(note.is_file());
        #[cfg(unix)]
        assert!(
            std::fs::symlink_metadata(&symlink_spill)?
                .file_type()
                .is_symlink()
        );

        // Explicit purge removes fresh spill files too while preserving unrelated files/symlinks.
        let second = write_spill_file(
            SpillToolName::QuickOutline,
            "fresh outline",
            Some(&env),
            None,
        )
        .ok_or("expected second spill")?;
        assert!(second.file_path.is_file());
        assert_eq!(purge_spill_files(Some(&env)), 1);
        assert!(!second.file_path.exists());
        assert!(note.is_file());
        #[cfg(unix)]
        assert!(
            std::fs::symlink_metadata(&symlink_spill)?
                .file_type()
                .is_symlink()
        );
        Ok(())
    }

    #[test]
    fn default_cache_layout_prune_and_purge_verify_non_custom_spill_dir()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let root = if cfg!(windows) {
            tmp.path().to_path_buf()
        } else {
            std::fs::canonicalize(tmp.path())?
        };
        let gemini_home = root.join("gemini-home");
        let env = HashMap::from([
            ("HOME".to_owned(), root.to_string_lossy().into_owned()),
            (
                "USERPROFILE".to_owned(),
                root.to_string_lossy().into_owned(),
            ),
            (
                "GEMINI_HOME".to_owned(),
                gemini_home.to_string_lossy().into_owned(),
            ),
            ("AGY_FAST_SPILL".to_owned(), "1".to_owned()),
        ]);
        // Missing spill dir returns 0 without creating it.
        assert_eq!(
            prune_expired_spill_files(Some(&env), Some(now_epoch_ms()), SPILL_TTL_MS),
            0
        );
        assert!(!gemini_home.join("cache/agy-fast/spills").exists());

        let first = write_spill_file(
            SpillToolName::ReadSlices,
            "default layout spill",
            Some(&env),
            None,
        )
        .ok_or("expected default-layout spill")?;
        assert!(first.file_path.is_file());
        let future_ms = now_epoch_ms()
            .saturating_add(SPILL_TTL_MS)
            .saturating_add(60_000);
        assert_eq!(
            prune_expired_spill_files(Some(&env), Some(future_ms), SPILL_TTL_MS),
            1
        );
        assert!(!first.file_path.exists());

        // Explicit purge succeeds even when only HOME/USERPROFILE is set under cargo test.
        let second = write_spill_file(
            SpillToolName::QuickOutline,
            "second spill",
            Some(&env),
            None,
        )
        .ok_or("expected second default-layout spill")?;
        assert!(second.file_path.is_file());
        assert_eq!(purge_spill_files(Some(&env)), 1);
        assert!(!second.file_path.exists());
        Ok(())
    }
}
