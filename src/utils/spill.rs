//! Port of `src/utils/spill.ts`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::Value;

use crate::utils::fs_utils::{
    create_strict_dir_0700, home_dir, random_hex_bytes, read_regular_file_nofollow_bounded,
    resolve_path, verify_real_dir_owned,
};
use crate::utils::utf16::{slice_utf8_bytes, utf16_len};

static SPILL_SECRET_TOKEN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?-u:\b)(?:",
        r"gh[pousr]_[A-Za-z0-9]{20,}",
        r"|github_pat_[A-Za-z0-9_]{20,}",
        r"|sk-(?:proj-|ant-|live-|test-)?[A-Za-z0-9_-]{20,}",
        r"|AKIA[0-9A-Z]{16}",
        r"|xox[baprs]-[A-Za-z0-9-]{10,}",
        r")(?-u:\b)",
    ))
    .ok()
});

static SPILL_BEARER_SECRET_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(?-u:\b)(Bearer\s+)[A-Za-z0-9._~+/=-]{20,}").ok());

fn scrub_spill_secrets(raw: &str) -> Cow<'_, str> {
    let after_tokens = SPILL_SECRET_TOKEN_RE
        .as_ref()
        .map_or(Cow::Borrowed(raw), |re| re.replace_all(raw, "[REDACTED]"));
    match SPILL_BEARER_SECRET_RE.as_ref() {
        Some(re) => match re.replace_all(&after_tokens, "${1}[REDACTED]") {
            Cow::Borrowed(_) => after_tokens,
            Cow::Owned(owned) => Cow::Owned(owned),
        },
        None => after_tokens,
    }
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
}

impl SpillToolName {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RunChecks => "run_checks",
            Self::ApplyEdits => "apply_edits",
            Self::BatchSearch => "batch_search",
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
}

fn resolve_default_spill_paths(
    env: Option<&HashMap<String, String>>,
) -> Option<ResolvedSpillPaths> {
    let home_str = env_get(env, "HOME")
        .or_else(|| env_get(env, "USERPROFILE"))
        .or_else(|| home_dir().map(|p| p.to_string_lossy().into_owned()))?;
    let trimmed = home_str.trim();
    if trimmed.is_empty() || has_unsafe_control_chars(trimmed) {
        return None;
    }
    let base = resolve_path(trimmed, None).join(".gemini");
    let cache_parent = base.join("cache");
    let cache_dir = cache_parent.join("agy-fast");
    let spill_dir = cache_dir.join("spills");
    Some(ResolvedSpillPaths {
        strict_dirs: vec![cache_parent, cache_dir.clone(), spill_dir.clone()],
        cache_dir,
        spill_dir,
    })
}

fn resolve_spill_paths(env: Option<&HashMap<String, String>>) -> Option<ResolvedSpillPaths> {
    if let Some(custom) = env_get(env, "AGY_FAST_CACHE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            if has_unsafe_control_chars(trimmed) {
                return None;
            }
            let cache_dir = resolve_path(trimmed, None);
            let spill_dir = cache_dir.join("spills");
            return Some(ResolvedSpillPaths {
                strict_dirs: vec![cache_dir.clone(), spill_dir.clone()],
                cache_dir,
                spill_dir,
            });
        }
    }
    if let Some(gh) = env_get(env, "GEMINI_HOME") {
        let trimmed = gh.trim();
        if !trimmed.is_empty() {
            if has_unsafe_control_chars(trimmed) {
                return None;
            }
            let base = resolve_path(trimmed, None);
            let cache_parent = base.join("cache");
            let cache_dir = cache_parent.join("agy-fast");
            let spill_dir = cache_dir.join("spills");
            return Some(ResolvedSpillPaths {
                strict_dirs: vec![base, cache_parent, cache_dir.clone(), spill_dir.clone()],
                cache_dir,
                spill_dir,
            });
        }
    }
    resolve_default_spill_paths(env)
}

#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn resolve_spill_dir(env: Option<&HashMap<String, String>>) -> Option<PathBuf> {
    resolve_spill_paths(env).map(|p| p.spill_dir)
}

fn read_safe_spill_flag(cache_dir: &Path, strict_dirs: &[PathBuf]) -> Option<bool> {
    for d in strict_dirs {
        if !verify_real_dir_owned(d) {
            return None;
        }
    }
    let real_cache = std::fs::canonicalize(cache_dir).ok()?;
    if !verify_real_dir_owned(&real_cache) {
        return None;
    }
    let cfg_path = real_cache.join("config.json");
    let bytes = read_regular_file_nofollow_bounded(&cfg_path, SPILL_CONFIG_MAX_BYTES, true).ok()?;
    let raw = std::str::from_utf8(&bytes).ok()?;
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let parsed: Value = serde_json::from_str(stripped).ok()?;
    parse_spill_bool(parsed.get("spill")?)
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
    let paths = resolve_spill_paths(env);
    if let Some(ref p) = paths {
        let parent_strict = p
            .strict_dirs
            .get(..p.strict_dirs.len().saturating_sub(1))
            .unwrap_or(&[]);
        if let Some(flag) = read_safe_spill_flag(&p.cache_dir, parent_strict) {
            return flag;
        }
    }
    let has_custom_cache = env_get(env, "AGY_FAST_CACHE_DIR").is_some_and(|v| !v.trim().is_empty());
    let has_gemini_home = env_get(env, "GEMINI_HOME").is_some_and(|v| !v.trim().is_empty());
    if !has_custom_cache
        && has_gemini_home
        && let Some(default_paths) = resolve_default_spill_paths(env)
        && paths
            .as_ref()
            .is_none_or(|p| p.cache_dir != default_paths.cache_dir)
    {
        let mut default_strict = Vec::with_capacity(default_paths.strict_dirs.len());
        if let Some(gemini_dir) = default_paths.cache_dir.parent().and_then(Path::parent) {
            default_strict.push(gemini_dir.to_path_buf());
        }
        if let Some(parent_strict) = default_paths
            .strict_dirs
            .get(..default_paths.strict_dirs.len().saturating_sub(1))
        {
            default_strict.extend_from_slice(parent_strict);
        }
        if let Some(flag) = read_safe_spill_flag(&default_paths.cache_dir, &default_strict) {
            return flag;
        }
    }
    true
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
    format!(
        "\n... [Full output saved: {} ({}); inspect with read_file(StartLine, EndLine) or batch_search]",
        file_path.display(),
        format_spill_byte_size(byte_length)
    )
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
    if real_spill.file_name() != Some(std::ffi::OsStr::new("spills"))
        || !verify_real_dir_owned(&real_spill)
    {
        return None;
    }
    for d in &paths.strict_dirs {
        if !verify_real_dir_owned(d) {
            return None;
        }
    }
    let real_cache = std::fs::canonicalize(&paths.cache_dir).ok()?;
    if !verify_real_dir_owned(&real_cache) || real_spill.parent() != Some(real_cache.as_path()) {
        return None;
    }
    Some(real_spill)
}

fn is_spill_filename(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("spill-") else {
        return false;
    };
    let Some(body) = rest.strip_suffix(".txt") else {
        return false;
    };
    let mut parts = body.splitn(2, '-');
    let Some(ts) = parts.next() else {
        return false;
    };
    if ts.is_empty() || !ts.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Some(tail) = parts.next() else {
        return false;
    };
    let Some((tool, hex_part)) = tail.rsplit_once('-') else {
        return false;
    };
    !tool.is_empty() && !hex_part.is_empty() && hex_part.bytes().all(|b| b.is_ascii_hexdigit())
}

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
    let mut survivors: Vec<(String, PathBuf, u64)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_spill_filename(&name) {
            continue;
        }
        let full = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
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
        survivors.push((name, full, mtime_ms));
    }
    let limit = max_files.max(1);
    if survivors.len() <= limit {
        return;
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
    pub fn commit(&mut self) -> Option<String> {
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
        Some(format_spill_footer(
            &self.paths.spill_dir.join(written_name),
            self.capped.bytes,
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
    let cand_footer = format_spill_footer(&paths.spill_dir.join(cand_name), capped.bytes);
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
    let footer = format_spill_footer(&file_path, capped.bytes);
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
    tokio::task::spawn_blocking(move || {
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
        let footer = reservation.commit()?;
        Some((reservation.footer_chars, reservation.footer_bytes, footer))
    })
    .await
    .ok()
    .flatten()
}
