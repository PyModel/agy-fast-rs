use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use jiff::tz::{Offset, TimeZone};
use regex::Regex;

use crate::utils::fs_utils::{home_dir, resolve_path};

use super::core::SkippedTranscriptFile;

pub const MAX_RELATIVE_TIME_VALUE: u64 = 36_500;
pub const MAX_DAYS_VALUE: u64 = 3_650;
const MAX_TIME_FILTER_LENGTH: usize = 64;

pub type EnvMap = BTreeMap<String, String>;

#[derive(Debug, Clone, Copy, Default)]
pub struct ParseTimeFilterOptions {
    pub end_of_day_if_date_only: bool,
    pub now_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceBrainDirsResult {
    pub desktop_brain: PathBuf,
    pub cli_brain: PathBuf,
    pub from_gemini_home: bool,
}

#[derive(Debug, Clone)]
pub struct AnalyzeZeroSessionHintOptions<'a> {
    pub targets: &'a [String],
    pub is_local: bool,
    pub has_time_filter: bool,
}

#[derive(Debug, Clone)]
pub struct SurfacesZeroSessionHintOptions<'a> {
    pub desktop_brain: &'a str,
    pub cli_brain: &'a str,
    pub desktop_sessions: u64,
    pub cli_sessions: u64,
    pub has_time_filter: bool,
    pub from_gemini_home: bool,
}

static POSITIVE_INT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^\d{1,16}$").ok());
static RELATIVE_TIME_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(\d{1,5})([mhdw])$").ok());
static ISO_DATE_PREFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(\d{4})-(\d{2})-(\d{2})(?:[T ](.+))?$").ok());
static ISO_TIME_PART_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(\d{2}):(\d{2})(?::(\d{2})(?:\.(\d{1,9}))?)?(?: ?(?:(z)|([+-])(\d{2}):?(\d{2})))?$",
    )
    .ok()
});
static PERM_CODE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\b(EACCES|EPERM)\b").ok());

#[must_use]
pub fn has_unsafe_control_chars(value: &str) -> bool {
    value.contains('\0') || value.contains('\r') || value.contains('\n')
}

pub(super) fn current_env() -> EnvMap {
    std::env::vars().collect()
}

fn get_env_value<'a>(env: &'a EnvMap, key: &str) -> Option<&'a str> {
    if let Some(val) = env.get(key) {
        return Some(val.as_str());
    }
    if cfg!(windows) {
        for (k, v) in env {
            if k.eq_ignore_ascii_case(key) {
                return Some(v.as_str());
            }
        }
    }
    None
}

pub(super) fn now_epoch_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    i64::try_from(millis).unwrap_or(i64::MAX)
}

pub fn parse_positive_int(raw: &str, max: u64) -> Option<u64> {
    if !POSITIVE_INT_RE.as_ref()?.is_match(raw) {
        return None;
    }
    let n = raw.parse::<u64>().ok()?;
    let js_max_safe = (1u64 << 53) - 1;
    let limit = max.min(js_max_safe);
    if n < 1 || n > limit {
        return None;
    }
    Some(n)
}

const fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

const fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

#[must_use]
pub const fn is_valid_calendar_date(year: i32, month: u32, day: u32) -> bool {
    if month < 1 || month > 12 {
        return false;
    }
    day >= 1 && day <= days_in_month(year, month)
}

/// Returns `true` when `raw` is a clock-dependent expression (`"now"`, `"today"`, `"yesterday"`,
/// or relative `<N>[mhdw]`) whose parsed epoch timestamp shifts as wall-clock time advances.
#[must_use]
pub(crate) fn is_clock_dependent_time_expr(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_TIME_FILTER_LENGTH {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "now" | "today" | "yesterday") {
        return true;
    }
    RELATIVE_TIME_RE
        .as_ref()
        .is_some_and(|re| re.is_match(trimmed))
}

pub fn parse_time_filter(raw: &str, opts: ParseTimeFilterOptions) -> Option<i64> {
    if has_unsafe_control_chars(raw) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_TIME_FILTER_LENGTH {
        return None;
    }

    let now_ms = opts.now_ms.unwrap_or_else(now_epoch_ms);
    let end_of_day = opts.end_of_day_if_date_only;
    let lower = trimmed.to_ascii_lowercase();

    if lower == "now" {
        return Some(now_ms);
    }

    if lower == "today" || lower == "yesterday" {
        let local_tz = TimeZone::system();
        let local_dt = Timestamp::from_millisecond(now_ms)
            .ok()?
            .to_zoned_datetime(local_tz.clone());
        let base_date = local_dt.date();
        let target_date = if lower == "yesterday" {
            base_date.yesterday().ok()?
        } else {
            base_date
        };
        let dt = if end_of_day {
            target_date.at(23, 59, 59, 999_000_000)
        } else {
            target_date.at(0, 0, 0, 0)
        };
        return local_tz
            .to_timestamp(dt)
            .ok()
            .map(Timestamp::as_millisecond);
    }

    if let Some(caps) = RELATIVE_TIME_RE.as_ref()?.captures(trimmed) {
        let amount = caps.get(1)?.as_str().parse::<u64>().ok()?;
        if !(1..=MAX_RELATIVE_TIME_VALUE).contains(&amount) {
            return None;
        }
        let unit = caps.get(2)?.as_str().to_ascii_lowercase();
        let unit_ms: i64 = match unit.as_str() {
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            "w" => 7 * 86_400_000,
            _ => return None,
        };
        let delta = i64::try_from(amount).ok()?.checked_mul(unit_ms)?;
        return now_ms.checked_sub(delta);
    }

    let iso_caps = ISO_DATE_PREFIX_RE.as_ref()?.captures(trimmed)?;
    let year = iso_caps.get(1)?.as_str().parse::<i32>().ok()?;
    let month = iso_caps.get(2)?.as_str().parse::<u32>().ok()?;
    let day = iso_caps.get(3)?.as_str().parse::<u32>().ok()?;
    if !is_valid_calendar_date(year, month, day) {
        return None;
    }
    let date = Date::new(
        i16::try_from(year).ok()?,
        i8::try_from(month).ok()?,
        i8::try_from(day).ok()?,
    )
    .ok()?;

    let Some(time_part) = iso_caps.get(4).map(|m| m.as_str()) else {
        let dt = if end_of_day {
            date.at(23, 59, 59, 999_000_000)
        } else {
            date.at(0, 0, 0, 0)
        };
        return Offset::UTC
            .to_timestamp(dt)
            .ok()
            .map(Timestamp::as_millisecond);
    };

    let time_caps = ISO_TIME_PART_RE.as_ref()?.captures(time_part)?;
    let hour = time_caps.get(1)?.as_str().parse::<u32>().ok()?;
    let min = time_caps.get(2)?.as_str().parse::<u32>().ok()?;
    let sec = time_caps
        .get(3)
        .map_or(Some(0u32), |m| m.as_str().parse::<u32>().ok())?;
    if hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let milli: u32 = if let Some(frac) = time_caps.get(4).map(|m| m.as_str()) {
        let mut padded = String::with_capacity(3);
        for ch in frac.chars().take(3) {
            padded.push(ch);
        }
        while padded.len() < 3 {
            padded.push('0');
        }
        padded.parse::<u32>().ok()?
    } else {
        0
    };

    let dt = DateTime::new(
        date.year(),
        date.month(),
        date.day(),
        i8::try_from(hour).ok()?,
        i8::try_from(min).ok()?,
        i8::try_from(sec).ok()?,
        i32::try_from(milli.saturating_mul(1_000_000)).ok()?,
    )
    .ok()?;
    if time_caps.get(5).is_some() {
        return Offset::UTC
            .to_timestamp(dt)
            .ok()
            .map(Timestamp::as_millisecond);
    }
    if let (Some(sign), Some(tz_h), Some(tz_m)) =
        (time_caps.get(6), time_caps.get(7), time_caps.get(8))
    {
        let th = tz_h.as_str().parse::<i32>().ok()?;
        let tm = tz_m.as_str().parse::<i32>().ok()?;
        if th > 23 || tm > 59 {
            return None;
        }
        let total_secs = (th * 3600 + tm * 60) * if sign.as_str() == "-" { -1 } else { 1 };
        let offset = Offset::from_seconds(total_secs).ok()?;
        return offset.to_timestamp(dt).ok().map(Timestamp::as_millisecond);
    }

    TimeZone::system()
        .to_timestamp(dt)
        .ok()
        .map(Timestamp::as_millisecond)
}

pub(crate) fn get_home_dir(env: &EnvMap) -> PathBuf {
    if cfg!(windows) {
        if let Some(profile) = get_env_value(env, "USERPROFILE").map(str::trim)
            && !profile.is_empty()
        {
            return PathBuf::from(profile);
        }
        if let (Some(drive), Some(home_path)) = (
            get_env_value(env, "HOMEDRIVE"),
            get_env_value(env, "HOMEPATH"),
        ) {
            let d = drive.trim();
            let p = home_path.trim();
            if !d.is_empty() && !p.is_empty() {
                return PathBuf::from(format!("{d}{p}"));
            }
        }
        if let Some(home) = get_env_value(env, "HOME").map(str::trim)
            && !home.is_empty()
        {
            return PathBuf::from(home);
        }
    } else {
        if let Some(home) = env.get("HOME").map(String::as_str).map(str::trim)
            && !home.is_empty()
        {
            return PathBuf::from(home);
        }
        if let Some(profile) = env.get("USERPROFILE").map(String::as_str).map(str::trim)
            && !profile.is_empty()
        {
            return PathBuf::from(profile);
        }
    }
    home_dir().unwrap_or_else(|| PathBuf::from("."))
}

#[must_use]
pub fn expand_home_path(raw_path: &str, env: &EnvMap) -> Option<PathBuf> {
    if has_unsafe_control_chars(raw_path) {
        return None;
    }
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" {
        let home = get_home_dir(env);
        return (!has_unsafe_control_chars(&home.to_string_lossy())).then_some(home);
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        let home = get_home_dir(env);
        if has_unsafe_control_chars(&home.to_string_lossy()) {
            return None;
        }
        return Some(if rest.is_empty() {
            home
        } else {
            home.join(rest)
        });
    }
    Some(PathBuf::from(trimmed))
}

fn is_permission_denied_io(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied
}

fn io_err_code_label(err: &std::io::Error) -> Option<&'static str> {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        #[cfg(unix)]
        {
            match err.raw_os_error() {
                Some(13) => return Some("EACCES"),
                Some(1) => return Some("EPERM"),
                _ => {}
            }
        }
        return Some("EACCES");
    }
    None
}

#[must_use]
pub fn discover_local_brain_dirs(env: &EnvMap) -> Vec<PathBuf> {
    let home = get_home_dir(env);
    let home_str = home.to_string_lossy().into_owned();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut dirs: Vec<PathBuf> = Vec::new();

    if !home_str.is_empty() && !has_unsafe_control_chars(&home_str) {
        for sub in [
            "antigravity",
            "antigravity-acp",
            "antigravity-cli",
            "antigravity-ide",
        ] {
            let p = home.join(".gemini").join(sub).join("brain");
            add_brain_dir(&p, &mut seen, &mut dirs);
        }

        let t3_providers = home
            .join(".t3")
            .join("userdata")
            .join("providers")
            .join("antigravity");
        if let Ok(entries) = fs::read_dir(&t3_providers) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    let brain = entry.path().join("antigravity-acp").join("brain");
                    add_brain_dir_if_existing(&brain, &mut seen, &mut dirs);
                }
            }
        }
    }

    if let Some(raw_gemini_home) = get_env_value(env, "GEMINI_HOME")
        && let Some(expanded) = expand_home_path(raw_gemini_home, env)
    {
        let resolved_home = resolve_path(&expanded.to_string_lossy(), None);
        for sub in [
            "antigravity",
            "antigravity-acp",
            "antigravity-cli",
            "antigravity-ide",
        ] {
            let p = resolved_home.join(sub).join("brain");
            add_brain_dir_if_existing(&p, &mut seen, &mut dirs);
        }
    }

    if let Some(raw_app_data) = get_env_value(env, "ANTIGRAVITY_APP_DATA_DIR")
        && let Some(expanded) = expand_home_path(raw_app_data, env)
    {
        let resolved_app = resolve_path(&expanded.to_string_lossy(), None);
        add_brain_dir_if_existing(&resolved_app.join("brain"), &mut seen, &mut dirs);
    }

    dirs
}

fn add_brain_dir(p: &Path, seen: &mut BTreeSet<String>, dirs: &mut Vec<PathBuf>) {
    let resolved = resolve_path(&p.to_string_lossy(), None);
    let key = if cfg!(any(windows, target_os = "macos")) {
        resolved.to_string_lossy().to_lowercase()
    } else {
        resolved.to_string_lossy().into_owned()
    };
    if seen.insert(key) {
        dirs.push(resolved);
    }
}

fn add_brain_dir_if_existing(p: &Path, seen: &mut BTreeSet<String>, dirs: &mut Vec<PathBuf>) {
    match fs::metadata(p) {
        Ok(meta) if meta.is_dir() => add_brain_dir(p, seen, dirs),
        Err(err) if is_permission_denied_io(&err) => add_brain_dir(p, seen, dirs),
        _ => {}
    }
}

pub fn resolve_surface_brain_dirs(env: &EnvMap) -> Result<SurfaceBrainDirsResult, String> {
    if let Some(raw_gemini_home) = get_env_value(env, "GEMINI_HOME") {
        if has_unsafe_control_chars(raw_gemini_home) {
            return Err("GEMINI_HOME contains invalid control characters".to_string());
        }
        if let Some(expanded) = expand_home_path(raw_gemini_home, env) {
            let gemini_root = resolve_path(&expanded.to_string_lossy(), None);
            return Ok(SurfaceBrainDirsResult {
                desktop_brain: gemini_root.join("antigravity").join("brain"),
                cli_brain: gemini_root.join("antigravity-cli").join("brain"),
                from_gemini_home: true,
            });
        }
    }

    let home = get_home_dir(env);
    if has_unsafe_control_chars(&home.to_string_lossy()) {
        return Err("Home directory path contains invalid control characters".to_string());
    }
    let gemini_root = home.join(".gemini");
    Ok(SurfaceBrainDirsResult {
        desktop_brain: gemini_root.join("antigravity").join("brain"),
        cli_brain: gemini_root.join("antigravity-cli").join("brain"),
        from_gemini_home: false,
    })
}

#[must_use]
pub fn format_analyze_zero_session_hint(opts: &AnalyzeZeroSessionHintOptions<'_>) -> String {
    let max_paths = 3usize;
    let line1 = if opts.is_local && !opts.targets.is_empty() {
        format!(
            "Hint: no matching sessions found across {} scanned local brain dir(s).",
            opts.targets.len()
        )
    } else if opts.targets.len() <= max_paths {
        format!(
            "Hint: no matching sessions found in {}.",
            opts.targets.join(", ")
        )
    } else {
        let sample = opts
            .targets
            .get(..max_paths)
            .unwrap_or(opts.targets)
            .join(", ");
        format!(
            "Hint: no matching sessions found across {} scanned path(s) (e.g. {sample}).",
            opts.targets.len()
        )
    };

    let line2 = if opts.has_time_filter {
        "Active time filter (--since/--until/--days) may have excluded older sessions; try a wider window or omit it."
    } else if opts.is_local {
        "Verify transcripts exist under ~/.gemini/*/brain (or pass an explicit transcript path)."
    } else {
        "Verify the target contains Antigravity transcript.jsonl or transcript_full.jsonl files."
    };

    format!("{line1}\n{line2}\n")
}

#[must_use]
pub fn format_surfaces_zero_session_hint(
    opts: &SurfacesZeroSessionHintOptions<'_>,
) -> Option<String> {
    if opts.desktop_sessions > 0 && opts.cli_sessions > 0 {
        return None;
    }
    let mut missing: Vec<String> = Vec::new();
    if opts.desktop_sessions == 0 {
        missing.push(format!("Desktop 2.0 ({})", opts.desktop_brain));
    }
    if opts.cli_sessions == 0 {
        missing.push(format!("CLI ({})", opts.cli_brain));
    }
    let line1 = format!(
        "Hint: 0 matching sessions found for {}.",
        missing.join(" and ")
    );
    let mut details: Vec<&str> = Vec::new();
    if opts.has_time_filter {
        details
            .push("Active time filter (--since/--until/--days) may have excluded older sessions");
    }
    if opts.from_gemini_home {
        details.push("GEMINI_HOME is explicitly set (unset GEMINI_HOME to scan ~/.gemini)");
    }
    if details.is_empty() {
        Some(format!("{line1}\n"))
    } else {
        Some(format!("{line1}\n{}.\n", details.join("; ")))
    }
}

pub fn is_permission_denied_skipped(item: &SkippedTranscriptFile) -> bool {
    if matches!(item.code.as_deref(), Some("EACCES" | "EPERM")) {
        return true;
    }
    PERM_CODE_RE
        .as_ref()
        .is_some_and(|re| re.is_match(&item.reason))
}

pub fn format_skipped_files_warning(skipped_files: &[SkippedTranscriptFile]) -> Option<String> {
    if skipped_files.is_empty() {
        return None;
    }
    let max_shown = 10usize;
    let mut lines = vec![format!(
        "Warning: skipped {} unreadable/corrupted transcript file(s):",
        skipped_files.len()
    )];
    for item in skipped_files.iter().take(max_shown) {
        lines.push(format!("  - {}: {}", item.path, item.reason));
    }
    if skipped_files.len() > max_shown {
        lines.push(format!(
            "  ... and {} more",
            skipped_files.len() - max_shown
        ));
    }
    let perm_denied: Vec<&SkippedTranscriptFile> = skipped_files
        .iter()
        .filter(|item| is_permission_denied_skipped(item))
        .collect();
    if !perm_denied.is_empty() {
        let mut codes: BTreeSet<&str> = BTreeSet::new();
        for item in &perm_denied {
            if let Some(code) = item.code.as_deref()
                && matches!(code, "EACCES" | "EPERM")
            {
                codes.insert(code);
            } else if let Some(caps) = PERM_CODE_RE
                .as_ref()
                .and_then(|re| re.captures(&item.reason))
                && let Some(m) = caps.get(1)
            {
                codes.insert(m.as_str());
            } else {
                codes.insert("EACCES/EPERM");
            }
        }
        let code_label = if codes.len() == 1 {
            codes.iter().next().copied().unwrap_or("EACCES/EPERM")
        } else {
            "EACCES/EPERM"
        };
        lines.push(format!(
            "Hint: {} skipped path(s) blocked by permission denied ({code_label}) — check agent/OS sandbox read access to the brain directory or run outside sandbox.",
            perm_denied.len()
        ));
    }
    Some(format!("{}\n", lines.join("\n")))
}

// ---------------------------------------------------------------------------
// CLI entrypoint (port of src/benchmark.ts)
// ---------------------------------------------------------------------------

pub(super) fn warn_skipped_files(skipped_files: &[SkippedTranscriptFile]) {
    if let Some(warning) = format_skipped_files_warning(skipped_files) {
        eprint!("{warning}");
    }
}

pub(super) fn assert_paths_exist(paths: &[String]) -> bool {
    for p in paths {
        let resolved = resolve_path(p, None);
        if let Err(err) = fs::metadata(&resolved) {
            if let Some(code) = io_err_code_label(&err) {
                eprintln!(
                    "Error: permission denied ({code}) accessing path: {p} — check agent/OS sandbox read access to the brain directory or run outside sandbox"
                );
            } else {
                eprintln!("Error: path does not exist: {p}");
            }
            return false;
        }
    }
    true
}

pub(super) fn warn_invalid_env_dirs(env: &EnvMap) {
    for name in ["GEMINI_HOME", "ANTIGRAVITY_APP_DATA_DIR"] {
        if let Some(val) = env.get(name)
            && has_unsafe_control_chars(val)
        {
            eprintln!("Warning: ignoring {name} because it contains invalid control characters");
        }
    }
}

fn parse_time_option(
    flag_name: &str,
    raw: Option<&str>,
    from_equals: bool,
    end_of_day_if_date_only: bool,
    now_ms: i64,
) -> Option<i64> {
    let Some(val) = raw else {
        eprintln!(
            "Error: {flag_name} requires a value (ISO-8601 date/timestamp or relative window like 7d, 24h, today, yesterday)"
        );
        return None;
    };
    if !from_equals && val.starts_with("--") {
        eprintln!(
            "Error: {flag_name} requires a value (ISO-8601 date/timestamp or relative window like 7d, 24h, today, yesterday)"
        );
        return None;
    }
    let parsed = parse_time_filter(
        val,
        ParseTimeFilterOptions {
            end_of_day_if_date_only,
            now_ms: Some(now_ms),
        },
    );
    if parsed.is_none() {
        eprintln!(
            "Error: {flag_name} must be a valid ISO-8601 date/timestamp or relative window (e.g. 2026-11-19, 7d, 24h, 30m, 2w, today, yesterday, now)"
        );
    }
    parsed
}

#[derive(Default)]
pub(super) struct SharedWindowState {
    recent: Option<usize>,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    days: Option<u64>,
    has_since: bool,
    has_days: bool,
}

#[derive(Default, Clone, Copy)]
pub(super) struct ResolvedWindowOptions {
    pub(super) recent: Option<usize>,
    pub(super) since_ms: Option<i64>,
    pub(super) until_ms: Option<i64>,
}

pub(super) enum ConsumeWindowFlagResult {
    Unmatched,
    Consumed(usize),
    Error,
}

pub(super) fn try_consume_shared_window_flag(
    args: &[String],
    index: usize,
    state: &mut SharedWindowState,
    now_ms: i64,
) -> ConsumeWindowFlagResult {
    let a = args.get(index).map_or("", String::as_str);
    if a == "--recent" || a.starts_with("--recent=") {
        let from_equals = a.starts_with("--recent=");
        let next_index = if from_equals { index } else { index + 1 };
        let raw = if from_equals {
            a.strip_prefix("--recent=")
        } else {
            args.get(next_index).map(String::as_str)
        };
        let parsed = raw
            .and_then(|r| parse_positive_int(r, u64::MAX))
            .and_then(|n| usize::try_from(n).ok());
        let Some(val) = parsed else {
            eprintln!("Error: --recent must be a positive integer");
            return ConsumeWindowFlagResult::Error;
        };
        state.recent = Some(val);
        return ConsumeWindowFlagResult::Consumed(next_index);
    }
    if a == "--since" || a.starts_with("--since=") {
        let from_equals = a.starts_with("--since=");
        let next_index = if from_equals { index } else { index + 1 };
        let raw = if from_equals {
            a.strip_prefix("--since=")
        } else {
            args.get(next_index).map(String::as_str)
        };
        let Some(parsed) = parse_time_option("--since", raw, from_equals, false, now_ms) else {
            return ConsumeWindowFlagResult::Error;
        };
        state.since_ms = Some(parsed);
        state.has_since = true;
        return ConsumeWindowFlagResult::Consumed(next_index);
    }
    if a == "--until" || a.starts_with("--until=") {
        let from_equals = a.starts_with("--until=");
        let next_index = if from_equals { index } else { index + 1 };
        let raw = if from_equals {
            a.strip_prefix("--until=")
        } else {
            args.get(next_index).map(String::as_str)
        };
        let Some(parsed) = parse_time_option("--until", raw, from_equals, true, now_ms) else {
            return ConsumeWindowFlagResult::Error;
        };
        state.until_ms = Some(parsed);
        return ConsumeWindowFlagResult::Consumed(next_index);
    }
    if a == "--days" || a.starts_with("--days=") {
        let from_equals = a.starts_with("--days=");
        let next_index = if from_equals { index } else { index + 1 };
        let raw = if from_equals {
            a.strip_prefix("--days=")
        } else {
            args.get(next_index).map(String::as_str)
        };
        let parsed = raw.and_then(|r| parse_positive_int(r, MAX_DAYS_VALUE));
        let Some(val) = parsed else {
            eprintln!("Error: --days must be a positive integer between 1 and {MAX_DAYS_VALUE}");
            return ConsumeWindowFlagResult::Error;
        };
        state.days = Some(val);
        state.has_days = true;
        return ConsumeWindowFlagResult::Consumed(next_index);
    }
    ConsumeWindowFlagResult::Unmatched
}

pub(super) fn finalize_time_window(
    state: &SharedWindowState,
    now_ms: i64,
) -> Option<ResolvedWindowOptions> {
    if state.has_days && state.has_since {
        eprintln!("Error: --days cannot be combined with --since");
        return None;
    }
    let since_ms = if let Some(days) = state.days {
        let delta = i64::try_from(days).ok()?.checked_mul(86_400_000)?;
        Some(now_ms.saturating_sub(delta))
    } else {
        state.since_ms
    };
    if let (Some(s), Some(u)) = (since_ms, state.until_ms)
        && s > u
    {
        if state.has_days {
            eprintln!("Error: --days window starts after --until");
        } else {
            eprintln!("Error: --since must be earlier than or equal to --until");
        }
        return None;
    }
    Some(ResolvedWindowOptions {
        recent: state.recent,
        since_ms,
        until_ms: state.until_ms,
    })
}
