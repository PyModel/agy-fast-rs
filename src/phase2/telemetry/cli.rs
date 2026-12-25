//! `agy-fast telemetry` / `agy-fast-mcp telemetry` CLI implementation.

use std::fmt::Write as _;

use serde_json::json;

use crate::phase2::benchmark::suggest::{TuningRecommendation, format_recommendations_markdown};
use crate::phase2::benchmark::{ParseTimeFilterOptions, parse_time_filter};
use crate::phase2::host_tuning::HostTuning;
use crate::utils::telemetry::{
    PruneReport, TelemetrySurface, is_telemetry_enabled, prune_telemetry, resolve_telemetry_paths,
};

use super::{
    SourceSummary, TelemetryFilter, TelemetrySummary, aggregate_events, discover_telemetry_sources,
    evaluate_telemetry_decisions_with_context, merge_source_events, read_all_sources,
    summarize_sources,
};

const MS_PER_DAY: u64 = 24 * 60 * 60 * 1000;

fn print_telemetry_help() {
    println!(
        "{}",
        [
            "agy-fast telemetry — local-only performance, token savings, and error flight recorder",
            "",
            "Usage:",
            "  agy-fast telemetry [summary] [--since <TIME>] [--until <TIME>] [--days <N>] [--tool <NAME>] [--surface <mcp|cli|hook>] [--json]",
            "  agy-fast telemetry errors    [--since <TIME>] [--days <N>] [--tool <NAME>] [--limit <N>] [--json]",
            "  agy-fast telemetry slow      [--since <TIME>] [--days <N>] [--tool <NAME>] [--limit <N>] [--json]",
            "  agy-fast telemetry tail      [--limit <N>] [--tool <NAME>] [--surface <mcp|cli|hook>] [--json]",
            "  agy-fast telemetry prune     [--days <N> | --all] [--json]",
            "  agy-fast telemetry export    [--since <TIME>] [--days <N>] [--tool <NAME>] [--surface <mcp|cli|hook>]",
            "",
            "Every command covers ~/.gemini and each isolated GEMINI_HOME (T3 Code ACP) store.",
            "",
            "Environment / Config:",
            "  AGY_FAST_TELEMETRY=0|1       Disable or force-enable local telemetry (default: on)",
            "  AGY_FAST_TELEMETRY_DIR       Override local telemetry storage (restricts commands to it)",
            "  agy-fast config --telemetry on|off",
        ]
        .join("\n")
    );
}

fn parse_surface(raw: &str) -> Result<TelemetrySurface, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mcp" => Ok(TelemetrySurface::Mcp),
        "cli" => Ok(TelemetrySurface::Cli),
        "hook" => Ok(TelemetrySurface::Hook),
        other => Err(format!(
            "Invalid --surface '{other}' (expected: mcp | cli | hook)"
        )),
    }
}

fn format_ms_from_us(us: u64) -> String {
    #[expect(
        clippy::cast_precision_loss,
        reason = "display-only microsecond to millisecond conversion"
    )]
    let ms = (us as f64) / 1000.0;
    format!("{ms:.2} ms")
}

#[must_use]
pub fn format_summary_markdown(
    summary: &TelemetrySummary,
    enabled: bool,
    dir_display: &str,
    sources: &[SourceSummary],
    recs: &[TuningRecommendation],
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# agy-fast Local Telemetry Summary");
    let _ = writeln!(
        out,
        "Status: {} | Storage: `{}` ({} files, {} B, {} corrupt skipped, {} dropped)\n",
        if enabled { "enabled" } else { "disabled" },
        dir_display,
        summary.files_read,
        summary.storage_bytes,
        summary.corrupt_lines,
        summary.dropped_events,
    );
    if sources.len() > 1 {
        for s in sources {
            let _ = writeln!(
                out,
                "- **{}:** {} calls, {} errors (`{}`)",
                s.label, s.calls, s.errors, s.dir
            );
        }
        out.push('\n');
    }
    if summary.calls == 0 {
        out.push_str("No matching telemetry events recorded yet.\n");
        append_attribution_markdown(&mut out, &summary.attribution);
        return out;
    }

    let _ = writeln!(
        out,
        "- **Calls:** {} ({} errors, {:.1}% error rate)",
        summary.calls,
        summary.errors,
        summary.error_rate * 100.0,
    );
    let _ = writeln!(
        out,
        "- **Tokens:** in ~{} | out ~{} | **saved ~{}** ({:.2}x overall compression)",
        summary.tokens_in,
        summary.tokens_out,
        summary.tokens_saved,
        summary.overall_compression_ratio,
    );
    let _ = writeln!(
        out,
        "- **Batching & Speed:** {} round-trips saved | {:.1} ms concurrency saved | {} wire-clamped",
        summary.round_trips_saved, summary.concurrency_saved_ms, summary.wire_clamped_total,
    );
    if let Some(rate) = summary.cache_hit_rate {
        let _ = writeln!(
            out,
            "- **Caches:** {:.1}% hit rate ({} hits / {} misses)",
            rate * 100.0,
            summary.cache_hits_total,
            summary.cache_misses_total,
        );
    }
    let checks_failed_total: u64 = summary.by_tool.iter().map(|t| t.checks_failed_total).sum();
    if checks_failed_total > 0 {
        let _ = writeln!(
            out,
            "- **Check Failures:** {checks_failed_total} failed check/verify runs",
        );
    }

    out.push_str(
        "\n| Tool | Calls | Errors | p50 | p95 | Avg Batch | Tokens Saved | Comp. | Cache Hit |\n",
    );
    out.push_str("| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for t in &summary.by_tool {
        let cache_str = t
            .cache_hit_rate
            .map_or_else(|| "-".to_owned(), |r| format!("{:.0}%", r * 100.0));
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} | {:.2} | ~{} | {:.2}x | {} |",
            t.tool,
            t.calls,
            t.errors,
            format_ms_from_us(t.p50_us),
            format_ms_from_us(t.p95_us),
            t.avg_batch_size,
            t.tokens_saved,
            t.compression_ratio,
            cache_str,
        );
    }

    append_attribution_markdown(&mut out, &summary.attribution);

    if !summary.error_counts.is_empty() {
        out.push_str("\n## Error Breakdown\n");
        for (code, count) in &summary.error_counts {
            let _ = writeln!(out, "- `{code}`: {count}");
        }
    }

    if !recs.is_empty() {
        out.push('\n');
        out.push_str(&format_recommendations_markdown(recs));
    }
    out
}

fn md_code_span(raw: &str) -> String {
    let cleaned = raw.replace(['\r', '\n'], " ");
    if cleaned.is_empty() {
        return "`(empty)`".to_owned();
    }
    let mut max_run = 0usize;
    let mut run = 0usize;
    for ch in cleaned.chars() {
        if ch == '`' {
            run += 1;
            max_run = max_run.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat(max_run + 1);
    let needs_pad = cleaned.starts_with('`')
        || cleaned.ends_with('`')
        || (cleaned.starts_with(' ')
            && cleaned.ends_with(' ')
            && cleaned.bytes().any(|b| b != b' '));
    if needs_pad {
        format!("{fence} {cleaned} {fence}")
    } else {
        format!("{fence}{cleaned}{fence}")
    }
}

fn append_attribution_markdown(out: &mut String, attr: &super::TelemetryAttributionSummary) {
    if attr.attributed_calls == 0 && attr.hook_attributed_calls == 0 {
        return;
    }
    out.push_str("\n## Attribution\n");
    if attr.attributed_calls > 0 || attr.unattributed_calls > 0 {
        let _ = writeln!(
            out,
            "- **Direct:** {} attributed / {} unattributed ({} traced, {} session-correlated)",
            attr.attributed_calls,
            attr.unattributed_calls,
            attr.traced_calls,
            attr.session_correlated_calls,
        );
    }
    if !attr.by_model.is_empty() {
        let items: Vec<String> = attr
            .by_model
            .iter()
            .take(8)
            .map(|m| format!("{} ({})", md_code_span(&m.model), m.calls))
            .collect();
        let _ = writeln!(out, "- **By Model:** {}", items.join(", "));
    }
    if !attr.by_effort.is_empty() {
        let items: Vec<String> = attr
            .by_effort
            .iter()
            .map(|e| format!("{} ({})", md_code_span(&e.effort), e.calls))
            .collect();
        let _ = writeln!(out, "- **By Effort:** {}", items.join(", "));
    }
    if attr.hook_attributed_calls > 0 {
        let items: Vec<String> = attr
            .by_hook_tool
            .iter()
            .take(8)
            .map(|h| {
                format!(
                    "{} / {} ({})",
                    md_code_span(&h.tool),
                    md_code_span(&h.model),
                    h.calls
                )
            })
            .collect();
        let suffix = if items.is_empty() {
            String::new()
        } else {
            format!(" — {}", items.join(", "))
        };
        let _ = writeln!(
            out,
            "- **Hook Tool Calls:** {}{suffix}",
            attr.hook_attributed_calls
        );
    }
}

/// CLI entrypoint for `agy-fast telemetry`.
pub fn run_telemetry_cli(args: &[String]) -> u8 {
    let mut idx = 0usize;
    let subcmd = match args.first().map(String::as_str) {
        Some("-h" | "--help" | "help") => {
            print_telemetry_help();
            return 0;
        }
        Some(cmd @ ("summary" | "errors" | "slow" | "tail" | "prune" | "export")) => {
            idx = 1;
            cmd
        }
        _ => "summary",
    };

    let mut filter = TelemetryFilter::default();
    let mut json_mode = false;
    let mut limit = 20usize;
    let mut prune_all = false;
    let mut prune_days: Option<u64> = None;

    while idx < args.len() {
        let arg = args[idx].as_str();
        match arg {
            "-h" | "--help" => {
                print_telemetry_help();
                return 0;
            }
            "--json" => {
                json_mode = true;
                idx += 1;
            }
            "--all" => {
                prune_all = true;
                idx += 1;
            }
            "--since" | "--until" | "--days" | "--tool" | "--surface" | "--limit" => {
                let Some(val) = args.get(idx + 1) else {
                    eprintln!("Error: missing value after {arg}");
                    return 1;
                };
                match arg {
                    "--since" => {
                        if let Some(ms) = parse_time_filter(val, ParseTimeFilterOptions::default())
                        {
                            filter.since_ms = u64::try_from(ms.max(0)).ok();
                        } else {
                            eprintln!("Error: invalid --since '{val}'");
                            return 1;
                        }
                    }
                    "--until" => {
                        if let Some(ms) = parse_time_filter(
                            val,
                            ParseTimeFilterOptions {
                                end_of_day_if_date_only: true,
                                ..ParseTimeFilterOptions::default()
                            },
                        ) {
                            filter.until_ms = u64::try_from(ms.max(0)).ok();
                        } else {
                            eprintln!("Error: invalid --until '{val}'");
                            return 1;
                        }
                    }
                    "--days" => match val.trim().parse::<u64>() {
                        Ok(days) if days > 0 => {
                            prune_days = Some(days);
                            let now = crate::utils::telemetry::storage::now_epoch_ms();
                            filter.since_ms =
                                Some(now.saturating_sub(days.saturating_mul(MS_PER_DAY)));
                        }
                        _ => {
                            eprintln!("Error: invalid --days '{val}' (expected positive integer)");
                            return 1;
                        }
                    },
                    "--tool" => filter.tool = Some(val.trim().to_owned()),
                    "--surface" => match parse_surface(val) {
                        Ok(s) => filter.surface = Some(s),
                        Err(e) => {
                            eprintln!("Error: {e}");
                            return 1;
                        }
                    },
                    "--limit" => match val.trim().parse::<usize>() {
                        Ok(n) if n > 0 => limit = n.min(500),
                        _ => {
                            eprintln!("Error: invalid --limit '{val}' (expected positive integer)");
                            return 1;
                        }
                    },
                    _ => {}
                }
                idx += 2;
            }
            other => {
                eprintln!("Error: unknown argument '{other}'. Run `agy-fast telemetry --help`.");
                return 1;
            }
        }
    }

    let Some(paths) = resolve_telemetry_paths(None) else {
        eprintln!("Error: unable to resolve local telemetry directory.");
        return 1;
    };
    let enabled = is_telemetry_enabled(None);

    if subcmd == "prune" {
        let max_age_ms = prune_days.map(|d| d.saturating_mul(MS_PER_DAY));
        let mut report = PruneReport::default();
        for source in discover_telemetry_sources() {
            let r = prune_telemetry(&source.paths, max_age_ms, prune_all);
            report.removed_files += r.removed_files;
            report.freed_bytes += r.freed_bytes;
            report.remaining_files += r.remaining_files;
            report.remaining_bytes += r.remaining_bytes;
        }
        if json_mode {
            if let Ok(s) = serde_json::to_string_pretty(&report) {
                println!("{s}");
            }
        } else {
            println!(
                "Pruned {} telemetry file(s) (freed {} B); {} file(s) remaining ({} B).",
                report.removed_files,
                report.freed_bytes,
                report.remaining_files,
                report.remaining_bytes,
            );
        }
        return 0;
    }

    let stores = read_all_sources();
    let read = merge_source_events(&stores);
    if subcmd == "export" {
        for ev in read.events.iter().filter(|e| filter.matches(e)) {
            if let Ok(line) = serde_json::to_string(ev) {
                println!("{line}");
            }
        }
        return 0;
    }

    if subcmd == "tail" {
        let matched: Vec<_> = read.events.iter().filter(|e| filter.matches(e)).collect();
        let start = matched.len().saturating_sub(limit);
        let slice = matched.get(start..).unwrap_or(&[]);
        if json_mode {
            if let Ok(s) = serde_json::to_string_pretty(&slice) {
                println!("{s}");
            }
        } else if slice.is_empty() {
            println!("No matching telemetry events.");
        } else {
            for ev in slice {
                let status = if ev.ok {
                    "OK".to_owned()
                } else {
                    ev.error_code.clone().unwrap_or_else(|| "ERR".to_owned())
                };
                println!(
                    "[{}] {:4} {:13} {:>9} batch={} tok_out={} tok_saved={} {}",
                    ev.ts_ms,
                    ev.surface.as_str(),
                    ev.tool,
                    format_ms_from_us(ev.total_us),
                    ev.batch_size,
                    ev.tokens_out,
                    ev.tokens_saved,
                    status,
                );
            }
        }
        return 0;
    }

    let summary = aggregate_events(&read, &filter);
    match subcmd {
        "errors" => {
            let errs: Vec<_> = summary.recent_errors.iter().take(limit).collect();
            if json_mode {
                let payload = json!({
                    "errors": summary.errors,
                    "errorCounts": summary.error_counts,
                    "recentErrors": errs,
                });
                if let Ok(s) = serde_json::to_string_pretty(&payload) {
                    println!("{s}");
                }
            } else if errs.is_empty() {
                println!("No telemetry errors recorded for the selected window.");
            } else {
                println!("# agy-fast Telemetry Errors ({} total)\n", summary.errors);
                for (code, count) in &summary.error_counts {
                    println!("- `{code}`: {count}");
                }
                println!();
                for e in errs {
                    println!(
                        "- [{}] `{}` ({}, {}, {}): {}",
                        e.ts_ms,
                        e.error_code,
                        e.tool,
                        e.surface.as_str(),
                        format_ms_from_us(e.total_us),
                        e.error_summary,
                    );
                }
            }
        }
        "slow" => {
            let slow: Vec<_> = summary.slowest.iter().take(limit).collect();
            if json_mode {
                if let Ok(s) = serde_json::to_string_pretty(&slow) {
                    println!("{s}");
                }
            } else if slow.is_empty() {
                println!("No telemetry events recorded for the selected window.");
            } else {
                println!("# agy-fast Slowest Invocations\n");
                for s in slow {
                    let verify_note = if s.verify_us > 0 {
                        format!(" (verify={})", format_ms_from_us(s.verify_us))
                    } else {
                        String::new()
                    };
                    println!(
                        "- {:>10}{verify_note} | `{}` ({}) batch={} emitted={}B ok={}",
                        format_ms_from_us(s.total_us),
                        s.tool,
                        s.surface.as_str(),
                        s.batch_size,
                        s.emitted_bytes,
                        s.ok,
                    );
                }
            }
        }
        _ => {
            let recs = evaluate_telemetry_decisions_with_context(
                &summary,
                &HostTuning::from_local_config().decision_context(""),
            );
            let sources = summarize_sources(&stores, &filter);
            if json_mode {
                let payload = json!({
                    "enabled": enabled,
                    "telemetryDir": paths.telemetry_dir.display().to_string(),
                    "sources": sources,
                    "summary": summary,
                    "recommendations": recs,
                });
                if let Ok(s) = serde_json::to_string_pretty(&payload) {
                    println!("{s}");
                }
            } else {
                print!(
                    "{}",
                    format_summary_markdown(
                        &summary,
                        enabled,
                        &paths.telemetry_dir.display().to_string(),
                        &sources,
                        &recs,
                    )
                );
            }
        }
    }
    0
}
