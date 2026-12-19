//! Port of `src/utils/fs-utils.ts`.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::utils::utf16::utf16_len;
use encoding_rs::GB18030;

mod walk;
pub use walk::{
    DirCache, DirUnignoreFn, WalkDirEntry, WalkOptions, WalkResult, glob_to_regex, walk_files_sync,
};

pub const DEFAULT_IGNORE_DIR_LIST: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "dist",
    "build",
    "out",
    "target",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".cache",
    ".turbo",
    "coverage",
    "__pycache__",
    ".venv",
    "venv",
    ".tox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".gradle",
    ".idea",
    "vendor",
];

pub static DEFAULT_IGNORE_DIRS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| DEFAULT_IGNORE_DIR_LIST.iter().copied().collect());

#[must_use]
pub fn home_dir() -> Option<PathBuf> {
    let raw = if cfg!(windows) {
        std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
    } else {
        std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    }?;
    if raw.is_empty() {
        None
    } else {
        Some(PathBuf::from(raw))
    }
}

#[must_use]
pub fn expand_home(input: &str) -> PathBuf {
    if input == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from(input));
    }
    if let Some(rest) = input
        .strip_prefix("~/")
        .or_else(|| input.strip_prefix("~\\"))
        && let Some(h) = home_dir()
    {
        return h.join(rest);
    }
    PathBuf::from(input)
}

/// Hardened `git` configuration flags to prevent hooks, external diff/GPG helpers,
/// fsmonitor daemons, alternate-refs commands, and fallback-to-no-index when invoking
/// `git` inside untrusted repositories.
pub(crate) const HARDENED_GIT_CONFIG_ARGS: &[&str] = &[
    "--no-optional-locks",
    "-c",
    "core.alternateRefsCommand=",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.quotePath=false",
    "-c",
    "diff.external=",
    "-c",
    "gpg.program=false",
    "-c",
    "gpg.openpgp.program=false",
    "-c",
    "gpg.ssh.program=false",
    "-c",
    "gpg.x509.program=false",
    "-c",
    "grep.fallbackToNoIndex=false",
];

/// Returns `true` when `meta` is owned by the current effective user on Unix.
pub(crate) fn is_owned_by_current_user(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.uid() == rustix::process::geteuid().as_raw()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

/// Returns `true` when `dir` exists as a non-symlink directory owned by the current user.
pub(crate) fn verify_real_dir_owned(dir: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    !meta.file_type().is_symlink() && meta.is_dir() && is_owned_by_current_user(&meta)
}

/// Reads a regular file without following symlinks (using `O_NOFOLLOW | O_NONBLOCK` on Unix),
/// enforcing a hard byte cap and optional current-user ownership check via `fstat`.
pub(crate) fn read_regular_file_nofollow_bounded(
    path: &Path,
    max_bytes: u64,
    require_current_user: bool,
) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind, Read};

    let file = {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags};
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let fd = rustix::fs::open(path, flags, Mode::empty()).map_err(Error::from)?;
            std::fs::File::from(fd)
        }
        #[cfg(not(unix))]
        {
            let smeta = std::fs::symlink_metadata(path)?;
            if smeta.file_type().is_symlink() {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "refusing to follow symlink",
                ));
            }
            std::fs::File::open(path)?
        }
    };

    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    if require_current_user && !is_owned_by_current_user(&meta) {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "file is not owned by current user",
        ));
    }
    if meta.len() > max_bytes {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "file exceeds maximum allowed size",
        ));
    }

    let limit = max_bytes.saturating_add(1);
    let mut buf = Vec::new();
    file.take(limit).read_to_end(&mut buf)?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "file exceeds maximum allowed size",
        ));
    }
    Ok(buf)
}

/// Reads at most `max_bytes` from the start of a regular file without following symlinks.
pub(crate) fn read_regular_file_nofollow_prefix(
    path: &Path,
    max_bytes: u64,
) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind, Read};

    let file = {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags};
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let fd = rustix::fs::open(path, flags, Mode::empty()).map_err(Error::from)?;
            std::fs::File::from(fd)
        }
        #[cfg(not(unix))]
        {
            let smeta = std::fs::symlink_metadata(path)?;
            if smeta.file_type().is_symlink() {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "refusing to follow symlink",
                ));
            }
            std::fs::File::open(path)?
        }
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    let mut buf = Vec::new();
    file.take(max_bytes).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Reads a regular file (following symlinks) with a single non-blocking open (`O_NONBLOCK | O_CLOEXEC`
/// on Unix) and a hard byte cap via `fstat` + `Read::take(max_bytes + 1)`.
pub(crate) fn read_regular_file_bounded(
    path: &Path,
    max_bytes: u64,
) -> std::io::Result<(Vec<u8>, std::fs::File, std::fs::Metadata)> {
    use std::io::{Error, ErrorKind, Read};

    let file = {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags};
            let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let fd = rustix::fs::open(path, flags, Mode::empty()).map_err(Error::from)?;
            std::fs::File::from(fd)
        }
        #[cfg(not(unix))]
        {
            std::fs::File::open(path)?
        }
    };

    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    if meta.len() > max_bytes {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "file exceeds maximum allowed size",
        ));
    }

    let cap_hint = usize::try_from(meta.len().min(max_bytes)).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap_hint);
    let limit = max_bytes.saturating_add(1);
    (&file).take(limit).read_to_end(&mut buf)?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "file exceeds maximum allowed size",
        ));
    }
    Ok((buf, file, meta))
}

#[cfg(unix)]
fn verify_and_chmod_dir_0700(path: &Path) -> bool {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::ACCESS) => {
            // Heal a user-owned non-symlink directory missing read permission (e.g., 0o300)
            // then re-open with O_DIRECTORY | O_NOFOLLOW and verify ownership on the fd.
            let Ok(meta) = std::fs::symlink_metadata(path) else {
                return false;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() || !is_owned_by_current_user(&meta) {
                return false;
            }
            if rustix::fs::chmod(path, Mode::RWXU).is_err() {
                return false;
            }
            let Ok(reopened) = rustix::fs::open(path, flags, Mode::empty()) else {
                return false;
            };
            reopened
        }
        Err(_) => return false,
    };
    let Ok(stat) = rustix::fs::fstat(&fd) else {
        return false;
    };
    if stat.st_uid != rustix::process::geteuid().as_raw() {
        return false;
    }
    rustix::fs::fchmod(&fd, Mode::RWXU).is_ok()
}

/// Verifies existing `strict_ancestors` are non-symlink owned directories before creating
/// missing components of `target_dir` step-wise with mode `0o700` on Unix. Fails closed on
/// permission or symlink errors and returns the canonicalized directory path.
pub(crate) fn create_strict_dir_0700(
    target_dir: &Path,
    strict_ancestors: &[PathBuf],
) -> Option<PathBuf> {
    let target_norm = normalize_lexical(target_dir);
    let strict_set: HashSet<PathBuf> = strict_ancestors
        .iter()
        .map(|p| normalize_lexical(p))
        .collect();

    // First verify every already-existing strict ancestor before mutating the filesystem.
    for anc in &strict_set {
        match std::fs::symlink_metadata(anc) {
            Ok(meta) => {
                if meta.file_type().is_symlink()
                    || !meta.is_dir()
                    || !is_owned_by_current_user(&meta)
                {
                    return None;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }

    let mut cur = PathBuf::new();
    let mut inside_strict = false;
    for comp in target_norm.components() {
        cur.push(comp.as_os_str());
        if strict_set.contains(&cur) || cur == target_norm {
            inside_strict = true;
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if inside_strict
                    && (meta.file_type().is_symlink()
                        || !meta.is_dir()
                        || !is_owned_by_current_user(&meta))
                {
                    return None;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    let mut builder = std::fs::DirBuilder::new();
                    builder.mode(0o700);
                    match builder.create(&cur) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(_) => return None,
                    }
                }
                #[cfg(not(unix))]
                {
                    match std::fs::create_dir(&cur) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(_) => return None,
                    }
                }
                #[cfg(unix)]
                {
                    if inside_strict {
                        if !verify_and_chmod_dir_0700(&cur) {
                            return None;
                        }
                    } else if !verify_real_dir_owned(&cur) {
                        return None;
                    }
                }
                #[cfg(not(unix))]
                if !verify_real_dir_owned(&cur) {
                    return None;
                }
                inside_strict = true;
            }
            Err(_) => return None,
        }
    }

    #[cfg(unix)]
    if !verify_and_chmod_dir_0700(&target_norm) {
        return None;
    }
    #[cfg(not(unix))]
    if !verify_real_dir_owned(&target_norm) {
        return None;
    }
    std::fs::canonicalize(&target_norm)
        .ok()
        .filter(|p| verify_real_dir_owned(p))
}

/// Generates `byte_len` cryptographically random bytes encoded as lowercase hex.
pub(crate) fn random_hex_bytes(byte_len: usize) -> String {
    let mut buf = vec![0u8; byte_len];
    if getrandom::fill(&mut buf).is_err() {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(std::process::id().to_le_bytes());
        if let Ok(dur) = SystemTime::now().duration_since(UNIX_EPOCH) {
            hasher.update(dur.as_nanos().to_le_bytes());
        }
        let digest = hasher.finalize();
        for (idx, slot) in buf.iter_mut().enumerate() {
            *slot = digest.get(idx % digest.len()).copied().unwrap_or(0);
        }
    }
    hex::encode(buf)
}

/// Returns `true` when `plugin_dir` contains a native pure-Rust `agy-fast-mcp` installation.
pub(crate) fn is_native_rust_plugin_install(plugin_dir: &Path) -> bool {
    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let bin_path = plugin_dir.join("bin").join(bin_name);
    if let Ok(meta) = std::fs::symlink_metadata(&bin_path)
        && !meta.file_type().is_symlink()
        && meta.is_file()
    {
        return true;
    }
    let mcp_cfg = plugin_dir.join("mcp_config.json");
    if let Ok(bytes) = read_regular_file_nofollow_bounded(&mcp_cfg, 256 * 1024, false)
        && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Some(cmd) = val
            .get("mcpServers")
            .and_then(|s| s.get("fast"))
            .and_then(|f| f.get("command"))
            .and_then(serde_json::Value::as_str)
    {
        let trimmed = cmd.trim();
        let file_name = Path::new(trimmed)
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if file_name == "agy-fast-mcp"
            || file_name == "agy-fast-mcp.exe"
            || file_name == "agy-fast"
            || file_name == "agy-fast.exe"
        {
            return true;
        }
    }
    false
}

/// Normalize `.` and `..` components without touching the filesystem (matches `path.resolve`).
#[must_use]
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir) => {}
                Some(Component::Prefix(p)) if !matches!(p.kind(), std::path::Prefix::Disk(_)) => {}
                None | Some(Component::ParentDir | Component::Prefix(_)) => {
                    stack.push(Component::ParentDir);
                }
                Some(Component::CurDir) => {
                    stack.pop();
                    stack.push(Component::ParentDir);
                }
            },
            Component::RootDir => {
                if !matches!(stack.last(), Some(Component::Prefix(_))) {
                    stack.clear();
                }
                stack.push(Component::RootDir);
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        PathBuf::from(".")
    } else {
        stack.iter().collect()
    }
}

#[must_use]
pub fn resolve_path(input_path: &str, base_dir: Option<&Path>) -> PathBuf {
    let expanded = expand_home(input_path.trim());
    if expanded.is_absolute() {
        return normalize_lexical(&expanded);
    }
    let root = match base_dir {
        Some(b) => {
            let b_str = b.to_string_lossy();
            let b_exp = expand_home(&b_str);
            if b_exp.is_absolute() {
                normalize_lexical(&b_exp)
            } else {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                normalize_lexical(&cwd.join(b_exp))
            }
        }
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    normalize_lexical(&root.join(expanded))
}

#[must_use]
pub fn to_posix_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s.into_owned()
    }
}

#[must_use]
pub fn relative_path(from: &Path, to: &Path) -> PathBuf {
    let from_norm = normalize_lexical(from);
    let to_norm = normalize_lexical(to);
    let from_comps: Vec<Component<'_>> = if from_norm == Path::new(".") {
        Vec::new()
    } else {
        from_norm.components().collect()
    };
    let to_comps: Vec<Component<'_>> = if to_norm == Path::new(".") {
        Vec::new()
    } else {
        to_norm.components().collect()
    };
    let mut common = 0usize;
    while common < from_comps.len()
        && common < to_comps.len()
        && from_comps.get(common) == to_comps.get(common)
    {
        common += 1;
    }
    let mut rel = PathBuf::new();
    for _ in common..from_comps.len() {
        rel.push("..");
    }
    for comp in to_comps.iter().skip(common) {
        rel.push(comp.as_os_str());
    }
    rel
}

#[must_use]
pub fn is_likely_binary(buf: &[u8]) -> bool {
    let limit = buf.len().min(8192);
    memchr::memchr(0, buf.get(..limit).unwrap_or(buf)).is_some()
}

#[must_use]
pub fn has_utf8_bom(buf: &[u8]) -> bool {
    buf.len() >= 3 && buf.get(..3) == Some(&[0xef, 0xbb, 0xbf])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Utf16Bom {
    Le,
    Be,
}

impl Utf16Bom {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Le => "UTF-16 LE",
            Self::Be => "UTF-16 BE",
        }
    }
}

#[must_use]
pub fn detect_utf16_bom(buf: &[u8]) -> Option<Utf16Bom> {
    if buf.len() < 2 {
        return None;
    }
    if buf.get(..2) == Some(&[0xff, 0xfe]) {
        if buf.len() >= 4 && buf.get(2..4) == Some(&[0x00, 0x00]) {
            return None; // UTF-32 LE BOM
        }
        return Some(Utf16Bom::Le);
    }
    if buf.get(..2) == Some(&[0xfe, 0xff]) {
        return Some(Utf16Bom::Be);
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextFileEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Gb18030,
}

impl TextFileEncoding {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16Le => "utf-16le",
            Self::Utf16Be => "utf-16be",
            Self::Gb18030 => "gb18030",
        }
    }
}

#[must_use]
pub fn try_decode_gb18030_buffer(buf: &[u8]) -> Option<String> {
    let (cow, had_errors) = GB18030.decode_without_bom_handling(buf);
    if had_errors || cow.contains('\0') {
        return None;
    }
    Some(cow.into_owned())
}

#[must_use]
pub fn decode_gb18030_prefix_length(buf: &[u8], byte_length: usize) -> usize {
    let clamped = byte_length.min(buf.len());
    if clamped == 0 {
        return 0;
    }
    let slice = buf.get(..clamped).unwrap_or(&[]);
    let (cow, _, _) = GB18030.decode(slice);
    utf16_len(&cow)
}

#[derive(Debug, Clone, Default)]
pub struct DecodeTextBufferOptions<'a> {
    pub decode_utf16: bool,
    pub allow_legacy_encoding: bool,
    pub file_path: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct DecodedTextBuffer {
    pub content: String,
    pub encoding: TextFileEncoding,
    pub has_bom: bool,
}

fn decode_utf16_payload(payload: &[u8], bom: Utf16Bom, label: &str) -> Result<String, String> {
    if !payload.len().is_multiple_of(2) {
        return Err(format!(
            "Malformed UTF-16 file cannot be read as text: {label} [{}]",
            bom.label()
        ));
    }
    let units = payload.as_chunks::<2>().0.iter().map(|pair| {
        let b0 = pair.first().copied().unwrap_or(0);
        let b1 = pair.get(1).copied().unwrap_or(0);
        match bom {
            Utf16Bom::Le => u16::from_le_bytes([b0, b1]),
            Utf16Bom::Be => u16::from_be_bytes([b0, b1]),
        }
    });
    let mut out = String::with_capacity(payload.len() / 2);
    for res in char::decode_utf16(units) {
        match res {
            Ok('\0') => return Err(format!("Binary file cannot be read as text: {label}")),
            Ok(ch) => out.push(ch),
            Err(_) => {
                return Err(format!(
                    "Malformed UTF-16 file cannot be read as text: {label} [{}]",
                    bom.label()
                ));
            }
        }
    }
    Ok(out)
}

pub fn decode_text_buffer(
    buf: &[u8],
    options: &DecodeTextBufferOptions<'_>,
) -> Result<DecodedTextBuffer, String> {
    let label = options.file_path.unwrap_or("<buffer>");
    let utf16_bom = detect_utf16_bom(buf);
    if let Some(bom) = utf16_bom
        && !options.decode_utf16
    {
        return Err(format!(
            "UTF-16 encoded file is not supported (convert to UTF-8 first): {label} [{}]",
            bom.label()
        ));
    }
    if utf16_bom.is_none() && is_likely_binary(buf) {
        return Err(format!("Binary file cannot be read as text: {label}"));
    }
    if let Some(bom) = utf16_bom {
        let content = decode_utf16_payload(buf.get(2..).unwrap_or(&[]), bom, label)?;
        return Ok(DecodedTextBuffer {
            content,
            encoding: match bom {
                Utf16Bom::Le => TextFileEncoding::Utf16Le,
                Utf16Bom::Be => TextFileEncoding::Utf16Be,
            },
            has_bom: false,
        });
    }

    let has_bom = has_utf8_bom(buf);
    let payload = if has_bom {
        buf.get(3..).unwrap_or(&[])
    } else {
        buf
    };
    if let Ok(text) = std::str::from_utf8(payload) {
        return Ok(DecodedTextBuffer {
            content: text.to_string(),
            encoding: TextFileEncoding::Utf8,
            has_bom,
        });
    }

    if !options.allow_legacy_encoding {
        if try_decode_gb18030_buffer(buf).is_some() {
            return Err(format!(
                "File is not valid UTF-8 (detected gb18030 / legacy encoding; convert to UTF-8 first): {label}"
            ));
        }
        return Err(format!(
            "File is not valid UTF-8 (convert to UTF-8 first): {label}"
        ));
    }

    if let Some(decoded) = try_decode_gb18030_buffer(buf) {
        return Ok(DecodedTextBuffer {
            content: decoded,
            encoding: TextFileEncoding::Gb18030,
            has_bom: false,
        });
    }
    Err(format!(
        "File is not valid UTF-8 or gb18030 (cannot decode legacy/corrupt bytes): {label}"
    ))
}

fn decode_text_vec(
    mut buf: Vec<u8>,
    options: &DecodeTextBufferOptions<'_>,
) -> Result<DecodedTextBuffer, String> {
    let label = options.file_path.unwrap_or("<buffer>");
    let utf16_bom = detect_utf16_bom(&buf);
    if let Some(bom) = utf16_bom
        && !options.decode_utf16
    {
        return Err(format!(
            "UTF-16 encoded file is not supported (convert to UTF-8 first): {label} [{}]",
            bom.label()
        ));
    }
    if utf16_bom.is_none() && is_likely_binary(&buf) {
        return Err(format!("Binary file cannot be read as text: {label}"));
    }
    if let Some(bom) = utf16_bom {
        let content = decode_utf16_payload(buf.get(2..).unwrap_or(&[]), bom, label)?;
        return Ok(DecodedTextBuffer {
            content,
            encoding: match bom {
                Utf16Bom::Le => TextFileEncoding::Utf16Le,
                Utf16Bom::Be => TextFileEncoding::Utf16Be,
            },
            has_bom: false,
        });
    }

    let has_bom = has_utf8_bom(&buf);
    if !has_bom {
        match String::from_utf8(buf) {
            Ok(content) => {
                return Ok(DecodedTextBuffer {
                    content,
                    encoding: TextFileEncoding::Utf8,
                    has_bom: false,
                });
            }
            Err(err) => {
                buf = err.into_bytes();
            }
        }
    } else if std::str::from_utf8(buf.get(3..).unwrap_or(&[])).is_ok() {
        buf.drain(..3);
        if let Ok(content) = String::from_utf8(buf) {
            return Ok(DecodedTextBuffer {
                content,
                encoding: TextFileEncoding::Utf8,
                has_bom: true,
            });
        }
        return Err(format!(
            "File is not valid UTF-8 (convert to UTF-8 first): {label}"
        ));
    }

    if !options.allow_legacy_encoding {
        if try_decode_gb18030_buffer(&buf).is_some() {
            return Err(format!(
                "File is not valid UTF-8 (detected gb18030 / legacy encoding; convert to UTF-8 first): {label}"
            ));
        }
        return Err(format!(
            "File is not valid UTF-8 (convert to UTF-8 first): {label}"
        ));
    }

    if let Some(decoded) = try_decode_gb18030_buffer(&buf) {
        return Ok(DecodedTextBuffer {
            content: decoded,
            encoding: TextFileEncoding::Gb18030,
            has_bom: false,
        });
    }
    Err(format!(
        "File is not valid UTF-8 or gb18030 (cannot decode legacy/corrupt bytes): {label}"
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileFingerprint {
    pub mtime_ms: u128,
    pub ctime_ms: u128,
    pub size: u64,
    pub ino: u64,
    pub dev: u64,
}

fn system_time_ms(t: std::io::Result<SystemTime>) -> u128 {
    t.ok()
        .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis())
}

#[must_use]
pub fn fingerprint_from_meta(meta: &std::fs::Metadata) -> FileFingerprint {
    #[cfg(unix)]
    let (ino, dev, ctime_ms) = {
        use std::os::unix::fs::MetadataExt;
        let secs = meta.ctime();
        let nsecs = meta.ctime_nsec();
        let ms = if secs >= 0 {
            let sec_ms = u128::try_from(secs).unwrap_or(0).saturating_mul(1000);
            let nsec_ms = u128::try_from(nsecs.max(0)).unwrap_or(0) / 1_000_000;
            sec_ms.saturating_add(nsec_ms)
        } else {
            0
        };
        (meta.ino(), meta.dev(), ms)
    };
    #[cfg(not(unix))]
    let (ino, dev, ctime_ms) = (0u64, 0u64, system_time_ms(meta.created()));
    FileFingerprint {
        mtime_ms: system_time_ms(meta.modified()),
        ctime_ms,
        size: meta.len(),
        ino,
        dev,
    }
}

#[derive(Debug, Clone)]
pub struct TextFileContent {
    pub content: String,
    pub encoding: TextFileEncoding,
    pub eol: &'static str,
    pub mixed_eol: bool,
    pub has_bom: bool,
    pub size: u64,
    pub mode: u32,
    pub raw_buffer: Vec<u8>,
    pub fingerprint: FileFingerprint,
}

pub(crate) fn read_text_file_sync(
    file_path: &Path,
    max_bytes: u64,
    decode_utf16: bool,
    allow_legacy_encoding: bool,
) -> Result<TextFileContent, String> {
    read_text_file_sync_with_options(
        file_path,
        max_bytes,
        decode_utf16,
        allow_legacy_encoding,
        true,
    )
}

pub(crate) fn read_text_file_sync_with_options(
    file_path: &Path,
    max_bytes: u64,
    decode_utf16: bool,
    allow_legacy_encoding: bool,
    keep_raw_buffer: bool,
) -> Result<TextFileContent, String> {
    use std::io::Read;

    let label = file_path.display().to_string();
    let file = {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags};
            let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let fd = rustix::fs::open(file_path, flags, Mode::empty())
                .map_err(|e| format!("{}: {label}", std::io::Error::from(e)))?;
            std::fs::File::from(fd)
        }
        #[cfg(not(unix))]
        {
            std::fs::File::open(file_path).map_err(|e| format!("{e}: {label}"))?
        }
    };
    let meta = file.metadata().map_err(|e| format!("{e}: {label}"))?;
    if !meta.is_file() {
        return Err(format!("Not a regular file: {label}"));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "File exceeds maximum size ({} bytes > {max_bytes} bytes): {label}",
            meta.len()
        ));
    }
    let cap_hint = usize::try_from(meta.len().min(max_bytes)).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap_hint);
    let limit = max_bytes.saturating_add(1);
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{e}: {label}"))?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(format!(
            "File exceeds maximum size ({} bytes > {max_bytes} bytes): {label}",
            buf.len()
        ));
    }
    let read_size = u64::try_from(buf.len()).unwrap_or(meta.len());
    let decode_opts = DecodeTextBufferOptions {
        decode_utf16,
        allow_legacy_encoding,
        file_path: Some(&label),
    };
    let (decoded, raw_buffer) = if keep_raw_buffer {
        let decoded = decode_text_buffer(&buf, &decode_opts)?;
        (decoded, buf)
    } else {
        let decoded = decode_text_vec(buf, &decode_opts)?;
        (decoded, Vec::new())
    };
    let bytes = decoded.content.as_bytes();
    let mut crlf_count = 0usize;
    let mut lf_only_count = 0usize;
    for nl_idx in memchr::memchr_iter(b'\n', bytes) {
        if nl_idx > 0 && bytes.get(nl_idx - 1).copied() == Some(b'\r') {
            crlf_count += 1;
        } else {
            lf_only_count += 1;
        }
    }
    let eol = if crlf_count > lf_only_count {
        "\r\n"
    } else {
        "\n"
    };
    let mixed_eol = crlf_count > 0 && lf_only_count > 0;
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o7777
    };
    #[cfg(not(unix))]
    let mode = 0o644;
    Ok(TextFileContent {
        content: decoded.content,
        encoding: decoded.encoding,
        eol,
        mixed_eol,
        has_bom: decoded.has_bom,
        size: read_size,
        mode,
        raw_buffer,
        fingerprint: fingerprint_from_meta(&meta),
    })
}
