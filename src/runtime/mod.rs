//! Wave 2 runtime entrypoints: unified CLI/MCP dispatch (`src/mcp-server.ts`),
//! `MCP` server core (`src/mcp-server-core.ts`), `--cli` runner (`src/cli-runner.ts`),
//! and `SessionStart` hook (`src/session-start.ts`).

pub mod cli_runner;
mod context_notice;
pub mod mcp_server_core;
pub mod routing_hook;
pub mod session_start;

use std::ffi::OsString;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use crate::tools::apply_edits::{drain_active_edits, refuse_new_edits};
use crate::utils::exec_utils::shutdown_children;

pub use cli_runner::{
    CliCanonicalTool, format_cli_usage, resolve_cli_tool_alias, run_agy_fast_cli,
};
pub use mcp_server_core::{
    ALL_MCP_TOOLS, AgyFastServerOptions, AgyFastToolName, ParsedServerCliArgs, SERVER_VERSION,
    SchemaCompatMode, create_agy_fast_server, format_mcp_server_help, parse_mcp_server_cli_args,
    parse_schema_compat_mode, parse_tool_filter, print_mcp_server_help,
    sanitize_schema_to_minimal_subset,
};
pub use session_start::run_session_start;

const CLI_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// Bound for file writes and rollbacks that have already started. An idle server does not wait.
const EDIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const HOOK_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(250);
/// `PreInvocation` runs before every model call, so the payload read stays short.
const ROUTING_STDIN_TIMEOUT_MS: u64 = 1000;

fn build_tokio_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("Failed to initialize async runtime: {err}"))
}

fn build_current_thread_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("Failed to initialize async runtime: {err}"))
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Primary binary entrypoint dispatching `argv` across installer, `--cli`,
/// `session-start`, Phase 2 utilities, and the `MCP` stdio server.
pub fn run_argv(argv: &[OsString]) -> ExitCode {
    let rest_args: Vec<String> = argv
        .get(1..)
        .unwrap_or(&[])
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let first_arg = rest_args.first().map(String::as_str);

    let bin_stem = argv
        .first()
        .and_then(|arg0| Path::new(arg0).file_stem())
        .and_then(|stem| stem.to_str())
        .map(str::to_ascii_lowercase);

    let is_front_door_arg = matches!(
        first_arg,
        Some(
            "--cli"
                | "--schema-compat"
                | "--tools"
                | "session-start"
                | "routing-hook"
                | "updater"
                | "benchmark"
                | "telemetry"
                | "dashboard"
        )
    ) || first_arg
        .is_some_and(|arg| arg.starts_with("--schema-compat=") || arg.starts_with("--tools="));

    let invoked_as_installer = bin_stem.as_deref() == Some("agy-fast")
        || std::env::var("AGY_FAST_INVOKED_AS")
            .ok()
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("agy-fast"));

    if invoked_as_installer && !is_front_door_arg {
        return ExitCode::from(crate::phase2::installer::run_installer_cli(&rest_args));
    }

    match first_arg {
        Some("--cli") => {
            let cli_args = rest_args.get(1..).unwrap_or(&[]);
            let first_cli = cli_args.first().map_or("", String::as_str);
            let is_meta = first_cli.is_empty()
                || matches!(first_cli, "-h" | "--help" | "help" | "-V" | "--version");
            let _oneshot_cli_guard =
                crate::utils::workspace_cache::content_index::enter_oneshot_cli();
            let telemetry_paths = (!is_meta && crate::utils::telemetry::is_telemetry_enabled(None))
                .then(|| crate::utils::telemetry::resolve_telemetry_paths(None))
                .flatten();
            let started = telemetry_paths.as_ref().map(|_| std::time::Instant::now());
            let stats = telemetry_paths
                .as_ref()
                .map(|_| std::sync::Arc::new(crate::utils::telemetry::CallStats::default()));
            let sync_outcome = {
                let _guard = stats.as_ref().map(|s| {
                    crate::utils::telemetry::SyncCallStatsGuard::enter(std::sync::Arc::clone(s))
                });
                cli_runner::try_run_sync_cli_with_meta(cli_args)
            };
            let outcome = if let Some(outcome) = sync_outcome {
                outcome
            } else {
                let rt = match build_current_thread_runtime() {
                    Ok(rt) => rt,
                    Err(msg) => {
                        let _ = writeln!(std::io::stderr(), "Error: {msg}");
                        return ExitCode::from(1);
                    }
                };
                let outcome = if let Some(ref s) = stats {
                    rt.block_on(crate::utils::telemetry::scope_call_stats(
                        std::sync::Arc::clone(s),
                        cli_runner::run_agy_fast_cli_with_meta(cli_args),
                    ))
                } else {
                    rt.block_on(cli_runner::run_agy_fast_cli_with_meta(cli_args))
                };
                if cli_runner::take_stdin_read_timed_out() {
                    rt.shutdown_timeout(Duration::from_millis(5));
                } else {
                    rt.shutdown_timeout(CLI_SHUTDOWN_TIMEOUT);
                }
                outcome
            };
            let code = outcome.exit_code;
            if !outcome.is_help
                && let (Some(paths), Some(started), Some(stats)) = (telemetry_paths, started, stats)
            {
                let input_bytes: u64 = cli_args
                    .iter()
                    .map(|a| u64::try_from(a.len()).unwrap_or(0))
                    .sum();
                let cwd = outcome.effective_cwd.unwrap_or_else(|| {
                    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
                });
                let total_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                let err_hint = if code == 0 {
                    String::new()
                } else if !outcome.error_text.is_empty() {
                    outcome.error_text
                } else {
                    format!("exit code {code}")
                };
                let mut ev = crate::utils::telemetry::build_event(
                    crate::utils::telemetry::TelemetrySurface::Cli,
                    first_cli,
                    &cwd,
                    total_us,
                    outcome.batch_size,
                    input_bytes,
                    0,
                    &err_hint,
                    code != 0,
                    &stats,
                );
                let trace_ctx = crate::utils::telemetry::TraceContext::from_env_map(None);
                if !trace_ctx.is_empty() {
                    let attr =
                        crate::utils::telemetry::EventAttribution::from_trace_context(&trace_ctx);
                    ev.apply_attribution(&attr);
                }
                crate::utils::telemetry::write_oneshot_event(&ev, &paths);
            }
            ExitCode::from(code)
        }
        Some("session-start") => {
            let Ok(rt) = build_current_thread_runtime() else {
                let _ = writeln!(std::io::stdout(), "{{}}");
                let _ = std::io::stdout().flush();
                return ExitCode::SUCCESS;
            };
            let code = if let Ok(code) = catch_unwind(AssertUnwindSafe(|| {
                rt.block_on(session_start::run_session_start())
            })) {
                code
            } else {
                let _ = writeln!(std::io::stdout(), "{{}}");
                let _ = std::io::stdout().flush();
                0
            };
            if session_start::take_stdin_read_timed_out() {
                rt.shutdown_timeout(Duration::from_millis(5));
            } else {
                rt.shutdown_timeout(HOOK_SHUTDOWN_TIMEOUT);
            }
            ExitCode::from(code)
        }
        Some("routing-hook") => {
            if let [_, flag, lease] = rest_args.as_slice()
                && flag == "--finish-sweep"
            {
                routing_hook::finish_sweep(lease);
                return ExitCode::SUCCESS;
            }
            let started = std::time::Instant::now();
            let line = catch_unwind(AssertUnwindSafe(|| {
                let read = build_current_thread_runtime().ok().map(|rt| {
                    let read = rt.block_on(session_start::read_stdin_payload_with_timeout(
                        ROUTING_STDIN_TIMEOUT_MS,
                    ));
                    rt.shutdown_timeout(Duration::from_millis(5));
                    read
                });
                if let Some(ref read) = read {
                    routing_hook::emit_stdin_failure_telemetry(read, started);
                }
                let payload = read.as_ref().and_then(|read| read.payload().ok());
                routing_hook::routing_hook_response(payload, started)
            }))
            .unwrap_or_else(|_| "{}\n".to_owned());
            let mut stdout = std::io::stdout().lock();
            let _ = stdout.write_all(line.as_bytes());
            let _ = stdout.flush();
            ExitCode::SUCCESS
        }
        Some("updater") => {
            let sub = rest_args.get(1..).unwrap_or(&[]);
            ExitCode::from(crate::phase2::updater::run_updater_cli(sub))
        }
        Some("benchmark") => {
            let sub = rest_args.get(1..).unwrap_or(&[]);
            ExitCode::from(crate::phase2::benchmark::run_benchmark_cli(sub))
        }
        Some("telemetry") => {
            let sub = rest_args.get(1..).unwrap_or(&[]);
            ExitCode::from(crate::phase2::telemetry::run_telemetry_cli(sub))
        }
        Some("dashboard") => {
            let sub = rest_args.get(1..).unwrap_or(&[]);
            ExitCode::from(crate::phase2::dashboard::run_dashboard_cli(sub))
        }
        Some(
            "install" | "update" | "uninstall" | "config" | "swarm-brief" | "status" | "doctor",
        ) => ExitCode::from(crate::phase2::installer::run_installer_cli(&rest_args)),
        _ => {
            enum ServerExit {
                StdinClosed,
                Signal,
            }

            let parsed = match parse_mcp_server_cli_args(&rest_args, None) {
                Ok(parsed) => parsed,
                Err(msg) => {
                    let _ = writeln!(std::io::stderr(), "Error: {msg}");
                    return ExitCode::from(1);
                }
            };
            let (schema_compat, tools) = match parsed {
                ParsedServerCliArgs::Help => {
                    print_mcp_server_help();
                    return ExitCode::SUCCESS;
                }
                ParsedServerCliArgs::Version => {
                    let mut stdout = std::io::stdout().lock();
                    if writeln!(stdout, "agy-fast-mcp {SERVER_VERSION}").is_err()
                        || stdout.flush().is_err()
                    {
                        return ExitCode::from(1);
                    }
                    return ExitCode::SUCCESS;
                }
                ParsedServerCliArgs::Run {
                    schema_compat,
                    tools,
                } => (schema_compat, tools),
            };
            let server_opts = AgyFastServerOptions {
                schema_compat,
                tools: tools.map(|set| set.into_iter().collect()),
                ..AgyFastServerOptions::default()
            };
            let server = match create_agy_fast_server(server_opts) {
                Ok(server) => server,
                Err(msg) => {
                    let _ = writeln!(std::io::stderr(), "Error: {msg}");
                    return ExitCode::from(1);
                }
            };
            let rt = match build_tokio_runtime() {
                Ok(rt) => rt,
                Err(msg) => {
                    let _ = writeln!(std::io::stderr(), "Error: {msg}");
                    return ExitCode::from(1);
                }
            };

            let exit = rt.block_on(async move {
                let exit = tokio::select! {
                    () = server.listen(tokio::io::stdin(), tokio::io::stdout()) => ServerExit::StdinClosed,
                    () = wait_for_shutdown_signal() => ServerExit::Signal,
                };
                // Do not flush stdout here. `listen` flushes each reply, and a flush blocks for as long
                // as the host does not read.
                //
                // The order matters. First no new write, then no new command, so that an edit still
                // waiting for its verify rolls back. Then only file writes and rollbacks remain.
                refuse_new_edits();
                shutdown_children();
                drain_active_edits(EDIT_DRAIN_TIMEOUT).await;
                exit
            });
            crate::utils::telemetry::flush_on_shutdown();
            // When a signal interrupts an open stdin pipe, `tokio::io::stdin()`'s blocking
            // worker stays in `read(0)` until shutdown expires; do not stall exit for 2 s.
            let shutdown_timeout = match exit {
                ServerExit::Signal => Duration::from_millis(5),
                ServerExit::StdinClosed => CLI_SHUTDOWN_TIMEOUT,
            };
            rt.shutdown_timeout(shutdown_timeout);
            ExitCode::SUCCESS
        }
    }
}
