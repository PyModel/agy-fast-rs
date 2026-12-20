//! `agy-fast dashboard` CLI entrypoint.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::phase2::benchmark::{
    MAX_DAYS_VALUE, ParseTimeFilterOptions, discover_local_brain_dirs, parse_positive_int,
    parse_time_filter,
};
use crate::phase2::telemetry::read_all_sources;
use crate::utils::telemetry::is_telemetry_enabled;

use super::export::write_offline_export_file;
use super::ledger::{
    DashboardSnapshot, StageTimings, TranscriptCorpusCache, TranscriptStatus,
    build_dashboard_snapshot, serialize_snapshot_compact,
};
use super::server::{DashboardServer, DashboardServerConfig};
use super::{DashboardDataSources, DashboardQueryFilter, DashboardTimeWindow};

fn print_dashboard_help() {
    println!(
        "{}",
        [
            "agy-fast dashboard — zero-dependency live local telemetry & token ledger",
            "",
            "Usage:",
            "  agy-fast dashboard [--port <N>] [--days <N> | --since <TIME>] [--until <TIME>] [--no-open]",
            "  agy-fast dashboard --export <FILE.html> [--days <N> | --since <TIME>] [--until <TIME>]",
            "  agy-fast dashboard --json [--days <N> | --since <TIME>] [--until <TIME>]",
            "",
            "Options:",
            "  --port <N>          Loopback port on 127.0.0.1 (default: 4878, fallback ephemeral)",
            "  --days <N>          Rolling window in days (1..3650; default: 7; cannot combine with --since)",
            "  --since <TIME>      ISO-8601 date/timestamp or relative window (e.g. 24h, 7d, today)",
            "  --until <TIME>      Inclusive upper time bound",
            "  --no-open           Do not attempt to open the system browser",
            "  --export <FILE>     Write a self-contained offline HTML report and exit",
            "  --json              Emit the unified DashboardSnapshot JSON and exit",
            "  -h, --help          Show this help text",
        ]
        .join("\n")
    );
}

#[derive(Debug, Default)]
struct DashboardCliArgs {
    show_help: bool,
    port: Option<u16>,
    days: Option<u64>,
    has_days: bool,
    since_ms: Option<i64>,
    has_since: bool,
    until_ms: Option<i64>,
    no_open: bool,
    export_path: Option<PathBuf>,
    json_mode: bool,
}

fn take_arg<'a>(
    args: &'a [String],
    i: &mut usize,
    eq: Option<&'a str>,
    flag: &str,
) -> Result<&'a str, String> {
    if let Some(val) = eq {
        if val.trim().is_empty() {
            return Err(format!("missing value for {flag}"));
        }
        return Ok(val);
    }
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("missing value after {flag}"))
}

fn now_epoch_ms_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn parse_cli_args(args: &[String]) -> Result<DashboardCliArgs, String> {
    let mut parsed = DashboardCliArgs::default();
    let now_ms = now_epoch_ms_i64();
    let mut i = 0usize;

    while i < args.len() {
        let raw = args[i].as_str();
        let (flag, eq) = raw
            .split_once('=')
            .map_or((raw, None), |(f, v)| (f, Some(v)));
        match flag {
            "-h" | "--help" if eq.is_none() => parsed.show_help = true,
            "--no-open" if eq.is_none() => parsed.no_open = true,
            "--json" if eq.is_none() => parsed.json_mode = true,
            "--port" => {
                let val = take_arg(args, &mut i, eq, flag)?;
                let port = val
                    .trim()
                    .parse::<u16>()
                    .map_err(|_| format!("invalid --port '{val}' (expected 0..=65535)"))?;
                parsed.port = Some(port);
            }
            "--days" => {
                let val = take_arg(args, &mut i, eq, flag)?;
                let days = parse_positive_int(val.trim(), MAX_DAYS_VALUE).ok_or_else(|| {
                    format!("invalid --days '{val}' (expected 1..={MAX_DAYS_VALUE})")
                })?;
                parsed.days = Some(days);
                parsed.has_days = true;
            }
            "--since" => {
                let val = take_arg(args, &mut i, eq, flag)?;
                let ms = parse_time_filter(
                    val,
                    ParseTimeFilterOptions {
                        end_of_day_if_date_only: false,
                        now_ms: Some(now_ms),
                    },
                )
                .ok_or_else(|| format!("invalid --since '{val}'"))?;
                parsed.since_ms = Some(ms);
                parsed.has_since = true;
            }
            "--until" => {
                let val = take_arg(args, &mut i, eq, flag)?;
                let ms = parse_time_filter(
                    val,
                    ParseTimeFilterOptions {
                        end_of_day_if_date_only: true,
                        now_ms: Some(now_ms),
                    },
                )
                .ok_or_else(|| format!("invalid --until '{val}'"))?;
                parsed.until_ms = Some(ms);
            }
            "--export" => {
                let val = take_arg(args, &mut i, eq, flag)?;
                parsed.export_path = Some(PathBuf::from(val));
            }
            other => {
                return Err(format!(
                    "unknown argument '{other}'. Run `agy-fast dashboard --help`."
                ));
            }
        }
        i += 1;
    }

    if parsed.has_days && parsed.has_since {
        return Err("--days cannot be combined with --since".to_owned());
    }
    if parsed.json_mode && parsed.export_path.is_some() {
        return Err("--json cannot be combined with --export".to_owned());
    }
    Ok(parsed)
}

fn resolve_window(parsed: &DashboardCliArgs) -> Result<DashboardTimeWindow, String> {
    let now_ms = now_epoch_ms_i64();
    let (days, since_ms) = if parsed.has_days {
        let d = parsed.days.unwrap_or(7);
        let delta = i64::try_from(d)
            .ok()
            .and_then(|v| v.checked_mul(86_400_000))
            .ok_or_else(|| "window overflow".to_owned())?;
        (Some(d), Some(now_ms.saturating_sub(delta)))
    } else if parsed.has_since {
        (None, parsed.since_ms)
    } else {
        (None, None)
    };
    if let (Some(s), Some(u)) = (since_ms, parsed.until_ms)
        && s > u
    {
        return Err("--since must be earlier than or equal to --until".to_owned());
    }
    Ok(DashboardTimeWindow {
        since_ms,
        until_ms: parsed.until_ms,
        days,
    })
}

fn build_sync_snapshot(window: DashboardTimeWindow) -> DashboardSnapshot {
    let telem_start = Instant::now();
    let stores = read_all_sources();
    let telemetry_ms = (telem_start.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
    let enabled = is_telemetry_enabled(None);
    let telemetry_dir_display = stores.first().map_or_else(String::new, |s| {
        s.source.paths.telemetry_dir.display().to_string()
    });

    let env_map: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    let roots = discover_local_brain_dirs(&env_map);
    let mut cache = TranscriptCorpusCache::new();
    let refreshed = cache.refresh_corpus(&roots, window, None);
    let filter = DashboardQueryFilter {
        window,
        ..DashboardQueryFilter::default()
    };

    build_dashboard_snapshot(
        &stores,
        enabled,
        &telemetry_dir_display,
        &refreshed.sessions,
        &refreshed.skipped_files,
        &filter,
        StageTimings {
            telemetry_ms,
            walk_ms: refreshed.walk_ms,
            parse_ms: refreshed.parse_ms,
            aggregate_ms: 0.0,
            total_ms: 0.0,
        },
        TranscriptStatus::Ready,
        refreshed.progress,
    )
}

fn try_open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("cmd")
            .args(["/C", "start", "", url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

fn wait_for_exit_signal() {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    rt.block_on(async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            } else {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    });
}

/// Execute `agy-fast dashboard`.
pub fn run_dashboard_cli(args: &[String]) -> u8 {
    let parsed = match parse_cli_args(args) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("Error: {msg}");
            return 1;
        }
    };
    if parsed.show_help {
        print_dashboard_help();
        return 0;
    }
    let window = match resolve_window(&parsed) {
        Ok(w) => w,
        Err(msg) => {
            eprintln!("Error: {msg}");
            return 1;
        }
    };

    if parsed.json_mode {
        let snapshot = build_sync_snapshot(window);
        let text = match serialize_snapshot_compact(&snapshot)
            .and_then(|compact| {
                serde_json::from_str::<serde_json::Value>(&compact)
                    .map_err(|e| format!("failed to re-parse snapshot: {e}"))
            })
            .and_then(|val| {
                serde_json::to_string_pretty(&val)
                    .map_err(|err| format!("failed to serialize dashboard snapshot: {err}"))
            }) {
            Ok(text) => text,
            Err(err) => {
                eprintln!("Error: {err}");
                return 1;
            }
        };
        println!("{text}");
        return 0;
    }

    if let Some(export_path) = parsed.export_path {
        let snapshot = build_sync_snapshot(window);
        return match write_offline_export_file(&export_path, &snapshot) {
            Ok(bytes) => {
                println!(
                    "Exported self-contained dashboard ({bytes} B) to {}",
                    export_path.display()
                );
                0
            }
            Err(err) => {
                eprintln!("Error: {err}");
                1
            }
        };
    }

    let server_window =
        if window.days.is_none() && window.since_ms.is_none() && window.until_ms.is_none() {
            let now_ms = now_epoch_ms_i64();
            DashboardTimeWindow {
                since_ms: Some(now_ms.saturating_sub(7 * 86_400_000)),
                until_ms: None,
                days: Some(7),
            }
        } else {
            window
        };

    let mut server = match DashboardServer::start(DashboardServerConfig {
        port: parsed.port,
        initial_window: server_window,
        sources: DashboardDataSources::default(),
        poll_interval_ms: 50,
    }) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("Error: {err}");
            return 1;
        }
    };

    let url = server.url();
    println!("agy-fast dashboard listening on {url}");
    println!(
        "Window: {} | Loopback-only, read-only, zero external requests. Press Ctrl-C to stop.",
        super::build_window_summary(server_window).label
    );
    if !parsed.no_open {
        try_open_browser(&url);
    }
    wait_for_exit_signal();
    server.shutdown();
    0
}
