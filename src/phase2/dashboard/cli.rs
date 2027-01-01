//! `agy-fast dashboard` CLI entrypoint.

#![forbid(unsafe_code)]

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Instant;

use crate::phase2::benchmark::{
    MAX_DAYS_VALUE, ParseTimeFilterOptions, discover_local_brain_dirs, parse_positive_int,
    parse_time_filter,
};
use crate::phase2::telemetry::read_all_sources;
use crate::utils::telemetry::is_telemetry_enabled;

use super::export::{refuse_existing_export, write_offline_export_file};
use super::ledger::{
    DashboardSnapshot, StageTimings, TranscriptCorpusCache, TranscriptStatus,
    build_dashboard_snapshot_shared, serialize_snapshot_compact,
};
use super::server::{DashboardServer, DashboardServerConfig};
use super::{DashboardDataSources, DashboardQueryFilter, DashboardTimeWindow, now_epoch_ms_i64};

fn write_report(mut out: impl Write, report: &str) -> Result<(), String> {
    match writeln!(out, "{report}").and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(format!("cannot write dashboard output: {err}")),
    }
}

fn print_dashboard_help() -> Result<(), String> {
    write_report(
        io::stdout().lock(),
        "agy-fast dashboard — zero-dependency live local telemetry & token ledger\n\n\
         Usage:\n  \
         agy-fast dashboard [--port <N>] [--days <N> | --since <TIME>] [--until <TIME>] [--no-open]\n  \
         agy-fast dashboard --export <FILE.html> [--force] [--days <N> | --since <TIME>] [--until <TIME>]\n  \
         agy-fast dashboard --json [--days <N> | --since <TIME>] [--until <TIME>]\n\n\
         Options:\n  \
         --port <N>          Loopback port on 127.0.0.1 (default: 4878, fallback ephemeral)\n  \
         --days <N>          Rolling window in days (1..3650; default: 7 live, all-time for --json/--export; not with --since)\n  \
         --since <TIME>      ISO-8601 date/timestamp or relative window (e.g. 24h, 7d, today)\n  \
         --until <TIME>      Inclusive upper time bound\n  \
         --no-open           Do not attempt to open the system browser\n  \
         --export <FILE>     Write a self-contained offline HTML report and exit\n  \
         --force             Let --export replace an existing file\n  \
         --json              Emit the unified DashboardSnapshot JSON and exit\n  \
         -h, --help          Show this help text",
    )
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
    force: bool,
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
            "--force" if eq.is_none() => parsed.force = true,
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
                // `--export --force` has no file name. `--export=--force` still names such a file.
                if eq.is_none() && val.starts_with("--") {
                    return Err(format!("missing value after {flag}"));
                }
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
    if parsed.force && parsed.export_path.is_none() {
        return Err("--force needs --export".to_owned());
    }
    Ok(parsed)
}

fn resolve_window(parsed: &DashboardCliArgs) -> Result<DashboardTimeWindow, String> {
    let window = if parsed.has_days {
        let d = parsed.days.unwrap_or(super::DEFAULT_LIVE_DAYS);
        i64::try_from(d)
            .ok()
            .and_then(|v| v.checked_mul(86_400_000))
            .ok_or_else(|| "window overflow".to_owned())?;
        DashboardTimeWindow::rolling_days_now(d, parsed.until_ms)
    } else if parsed.has_since {
        DashboardTimeWindow {
            since_ms: parsed.since_ms,
            until_ms: parsed.until_ms,
            days: None,
        }
    } else {
        DashboardTimeWindow {
            since_ms: None,
            until_ms: parsed.until_ms,
            days: None,
        }
    };
    window.validate()
}

fn build_sync_snapshot(window: DashboardTimeWindow) -> DashboardSnapshot {
    let telem_start = Instant::now();
    let stores = read_all_sources();
    let connections = crate::utils::telemetry::connections::ConnectionSummary::collect(
        stores.iter().map(|s| &s.source.paths),
    );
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

    build_dashboard_snapshot_shared(
        &stores,
        connections,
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

fn spawn_and_reap_browser(mut cmd: Command) {
    if let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        let _ = std::thread::Builder::new()
            .name("agy-fast-browser-reap".to_owned())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

fn try_open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("open");
        cmd.arg(url);
        spawn_and_reap_browser(cmd);
    }
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "start", "", url]);
        spawn_and_reap_browser(cmd);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(url);
        spawn_and_reap_browser(cmd);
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

fn run_dashboard_inner(args: &[String]) -> Result<(), String> {
    let parsed = parse_cli_args(args)?;
    if parsed.show_help {
        return print_dashboard_help();
    }
    let window = resolve_window(&parsed)?;

    if parsed.json_mode {
        let snapshot = build_sync_snapshot(window);
        let text = serialize_snapshot_compact(&snapshot)?;
        return write_report(io::stdout().lock(), &text);
    }

    if let Some(export_path) = parsed.export_path {
        refuse_existing_export(&export_path, parsed.force)?;
        let snapshot = build_sync_snapshot(window);
        let bytes = write_offline_export_file(&export_path, &snapshot, parsed.force)?;
        return write_report(
            io::stdout().lock(),
            &format!(
                "Exported self-contained dashboard ({bytes} B) to {}",
                export_path.display()
            ),
        );
    }

    let server_window =
        if window.days.is_none() && window.since_ms.is_none() && window.until_ms.is_none() {
            DashboardTimeWindow::rolling_days_now(super::DEFAULT_LIVE_DAYS, None)
        } else {
            window
        };

    let mut server = DashboardServer::start(DashboardServerConfig {
        port: parsed.port,
        initial_window: server_window,
        sources: DashboardDataSources::default(),
        ..DashboardServerConfig::default()
    })?;

    let url = server.url();
    write_report(
        io::stdout().lock(),
        &format!(
            "agy-fast dashboard listening on {url}\nWindow: {} | Loopback-only, read-only, zero external requests. Press Ctrl-C to stop.",
            super::build_window_summary(server_window).label
        ),
    )?;
    if !parsed.no_open {
        try_open_browser(&url);
    }
    wait_for_exit_signal();
    server.shutdown();
    Ok(())
}

/// Execute `agy-fast dashboard`.
#[optimize(size)]
pub fn run_dashboard_cli(args: &[String]) -> u8 {
    match run_dashboard_inner(args) {
        Ok(()) => 0,
        Err(msg) => {
            eprintln!("Error: {msg}");
            1
        }
    }
}

#[cfg(test)]
mod output_tests {
    use super::*;

    #[test]
    fn handles_early_close_and_propagates_other_errors() {
        let mut bytes = Vec::new();
        assert!(write_report(&mut bytes, "{}").is_ok());
        assert_eq!(bytes, b"{}\n");
        assert!(write_report(&mut [0_u8; 1][..], "{}").is_err());
        assert!(write_report(ClosedPipe, "{}").is_ok());
    }

    struct ClosedPipe;

    impl Write for ClosedPipe {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
