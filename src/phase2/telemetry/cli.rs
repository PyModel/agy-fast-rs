//! `agy-fast telemetry` / `agy-fast-mcp telemetry` CLI implementation.

use std::fmt::Write as _;

use serde_json::json;

use crate::phase2::benchmark::suggest::{TuningRecommendation, format_recommendations_markdown};
use crate::phase2::benchmark::{ParseTimeFilterOptions, parse_time_filter};
use crate::phase2::host_tuning::HostTuning;
use crate::utils::telemetry::{
    PruneReport, TelemetrySurface, is_telemetry_enabled, prune_legacy_telemetry, prune_telemetry,
    resolve_telemetry_paths,
};

use super::sources::read_all_sources_with_legacy_count;
use super::{
    SourceSummary, TelemetryFilter, TelemetrySummary, aggregate_events, aggregate_with_samples,
    discover_telemetry_sources, evaluate_telemetry_decisions_with_context, merge_source_events,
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
            "  agy-fast telemetry prune     [--days <N> | --all | --legacy] [--json]",
            "  agy-fast telemetry export    [--since <TIME>] [--days <N>] [--tool <NAME>] [--surface <mcp|cli|hook>]",
            "",
            "Every command covers ~/.gemini and each isolated GEMINI_HOME (T3 Code ACP) store.",
            "Reads exit 1 on incomplete coverage. Check stderr before using counts or exports.",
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
        "Status: {} | Coverage: {} | Storage: `{}` ({} files, {} B, {} unsupported, {} corrupt, {} read errors, {} dropped)\n",
        if enabled { "enabled" } else { "disabled" },
        summary.coverage.as_str(),
        dir_display,
        summary.files_read,
        summary.storage_bytes,
        summary.unsupported_lines,
        summary.corrupt_lines,
        summary.read_errors,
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
        out.push_str(if summary.coverage.is_complete() {
            "No matching telemetry events recorded yet.\n"
        } else {
            "Incomplete telemetry. No usable calls matched the selection.\n"
        });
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
    let h = &attr.session_health;
    let observed = h.hook_success + h.hook_failed + h.hook_unknown;
    if h.tool_calls > 0 || observed > 0 {
        let _ = writeln!(
            out,
            "\n## Session coverage\n- Tool calls with session keys {}/{} and root keys {}/{}. Distinct sessions {}, known children {}, roots with recorded starts {}/{}.",
            h.calls_with_session,
            h.tool_calls,
            h.calls_with_root,
            h.tool_calls,
            h.sessions,
            h.children,
            h.roots_with_start,
            h.roots
        );
        let _ = writeln!(
            out,
            "- Hook observations {} successful, {} failed, {} unknown. Exact matches {}, unmatched calls {}, unmatched observations {}.",
            h.hook_success,
            h.hook_failed,
            h.hook_unknown,
            h.matched_requests,
            h.unmatched_calls,
            h.unmatched_observations
        );
        let _ = writeln!(
            out,
            "- Failed checks {} across {} calls. Other tool errors {}.",
            h.failed_checks, h.check_failure_calls, h.other_tool_errors
        );
    }
    if attr.session_correlated_calls == 0
        && attr.traced_calls == 0
        && attr.attributed_calls == 0
        && attr.hook_attributed_calls == 0
        && attr.hook_session_correlated_calls == 0
    {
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
    if attr.hook_session_correlated_calls > 0 {
        let _ = writeln!(
            out,
            "- Session keys on {} hook observations",
            attr.hook_session_correlated_calls
        );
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
#[optimize(size)]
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
    let mut prune_legacy = false;
    let mut max_age_ms: Option<u64> = None;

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
            "--all" if subcmd == "prune" && !prune_all && !prune_legacy && max_age_ms.is_none() => {
                prune_all = true;
                idx += 1;
            }
            "--legacy"
                if subcmd == "prune" && !prune_all && !prune_legacy && max_age_ms.is_none() =>
            {
                prune_legacy = true;
                idx += 1;
            }
            "--days"
                if subcmd == "prune" && !prune_all && !prune_legacy && max_age_ms.is_none() =>
            {
                let Some(age_ms) = args
                    .get(idx + 1)
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .filter(|&n| n > 0)
                    .and_then(|n| n.checked_mul(MS_PER_DAY))
                else {
                    eprintln!("Error: --days needs a positive, representable number of days.");
                    return 1;
                };
                max_age_ms = Some(age_ms);
                idx += 2;
            }
            _ if subcmd == "prune" => {
                eprintln!(
                    "Error: prune accepts only one of --days <N>, --all, or --legacy, plus optional --json."
                );
                return 1;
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

    if let (Some(start), Some(end)) = (filter.since_ms, filter.until_ms)
        && start > end
    {
        eprintln!("Error: --since must not be later than --until.");
        return 1;
    }
    let Some(paths) = resolve_telemetry_paths(None) else {
        eprintln!("Error: unable to resolve local telemetry directory.");
        return 1;
    };
    let enabled = is_telemetry_enabled(None);

    if subcmd == "prune" {
        // Empty overrides are unset for ordinary reads, but pruning must never
        // widen an explicitly selected store to every profile on the machine.
        if ["AGY_FAST_TELEMETRY_DIR", "AGY_FAST_CACHE_DIR"]
            .into_iter()
            .find_map(std::env::var_os)
            .is_some_and(|raw| {
                raw.to_str()
                    .is_none_or(|s| s.trim().is_empty() || s.chars().any(char::is_control))
            })
        {
            eprintln!("Error: invalid telemetry store override. No files removed.");
            return 1;
        }
        let mut report = PruneReport::default();
        for source in discover_telemetry_sources() {
            let r = if prune_legacy {
                prune_legacy_telemetry(&source.paths)
            } else {
                prune_telemetry(&source.paths, max_age_ms, prune_all)
            };
            report.removed_files += r.removed_files;
            report.freed_bytes = report.freed_bytes.saturating_add(r.freed_bytes);
            report.remaining_files += r.remaining_files;
            report.remaining_bytes = report.remaining_bytes.saturating_add(r.remaining_bytes);
            report.read_errors += r.read_errors;
            report.failed_removals += r.failed_removals;
            report.compacted_files += r.compacted_files;
            report.removed_legacy_lines += r.removed_legacy_lines;
        }
        if json_mode {
            if let Ok(s) = serde_json::to_string_pretty(&report) {
                println!("{s}");
            }
        } else if prune_legacy {
            println!(
                "Pruned {} legacy telemetry record(s) across {} compacted and {} removed file(s) (freed {} B); {} file(s) remaining ({} B).",
                report.removed_legacy_lines,
                report.compacted_files,
                report.removed_files,
                report.freed_bytes,
                report.remaining_files,
                report.remaining_bytes,
            );
        } else {
            println!(
                "Pruned {} telemetry file(s) (freed {} B); {} file(s) remaining ({} B).",
                report.removed_files,
                report.freed_bytes,
                report.remaining_files,
                report.remaining_bytes,
            );
        }
        if report.read_errors > 0 || report.failed_removals > 0 {
            eprintln!(
                "Error: incomplete prune ({} read errors, {} failed removals). Counts cover verified files only.",
                report.read_errors, report.failed_removals
            );
            return 1;
        }
        return 0;
    }

    let (mut source_views, legacy_count) = read_all_sources_with_legacy_count();
    let connections = if subcmd == "summary" {
        crate::utils::telemetry::connections::ConnectionSummary::collect(
            source_views.iter().map(|s| &s.source.paths),
        )
    } else {
        crate::utils::telemetry::connections::ConnectionSummary::default()
    };
    let read_errors: usize = source_views.iter().map(|s| s.read.read_errors).sum();
    // An unreadable segment invalidates that store for CLI totals. Preserve the
    // error count and source entry while excluding its records from aggregates.
    let readable_stores: Vec<_> = source_views
        .iter()
        .filter(|s| s.read.read_errors == 0)
        .cloned()
        .collect();
    for s in &mut source_views {
        if s.read.read_errors > 0 {
            s.read.events.clear();
            s.read.hook_attributions.clear();
        }
    }
    let mut read = merge_source_events(&readable_stores);
    read.read_errors = read_errors;
    let health = super::ReadHealth::new(&read, &filter);
    let status = u8::from(!health.coverage.is_complete());
    if status != 0 {
        let schemas_only =
            read.corrupt_lines == 0 && read_errors == 0 && health.dropped_events == 0;
        let upgrade = if schemas_only && read.unsupported_lines > legacy_count {
            " Upgrade agy-fast to read newer schema records."
        } else {
            ""
        };
        let prune = if schemas_only && legacy_count > 0 {
            " Reload older MCP sessions, then run `agy-fast telemetry prune --legacy` to remove older schema records (newer schema records are preserved)."
        } else {
            ""
        };
        eprintln!(
            "Error: incomplete telemetry ({} unsupported schema records, {} malformed records, {read_errors} read errors, {} dropped events). Only readable records are included.{upgrade}{prune}",
            read.unsupported_lines, read.corrupt_lines, health.dropped_events
        );
        if read_errors > 0 && read.files_read == 0 && !matches!(subcmd, "summary" | "errors") {
            return status;
        }
    }
    if subcmd == "export" {
        for ev in read.events.iter().filter(|e| filter.matches(e)) {
            if let Ok(line) = serde_json::to_string(ev) {
                println!("{line}");
            }
        }
        return status;
    }

    if subcmd == "tail" {
        let mut slice: Vec<_> = read
            .events
            .iter()
            .rev()
            .filter(|e| filter.matches(e))
            .take(limit)
            .collect();
        slice.reverse();
        if json_mode {
            if let Ok(s) = serde_json::to_string_pretty(&slice) {
                println!("{s}");
            }
        } else if slice.is_empty() && status != 0 {
            println!("Incomplete telemetry. No usable records matched the selection.");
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
        return status;
    }

    let summary = match subcmd {
        "errors" => aggregate_with_samples(&read, &filter, limit, 0),
        "slow" => aggregate_with_samples(&read, &filter, 0, limit),
        _ => aggregate_events(&read, &filter),
    };
    match subcmd {
        "errors" => {
            let errs = &summary.recent_errors;
            if json_mode {
                let payload = json!({
                    "readErrors": read_errors,
                    "coverage": summary.coverage,
                    "unsupportedLines": summary.unsupported_lines,
                    "corruptLines": summary.corrupt_lines,
                    "droppedEvents": summary.dropped_events,
                    "errors": summary.errors,
                    "errorCounts": summary.error_counts,
                    "recentErrors": errs,
                });
                if let Ok(s) = serde_json::to_string_pretty(&payload) {
                    println!("{s}");
                }
            } else if errs.is_empty() && status != 0 {
                println!("Incomplete telemetry. The error count is unknown.");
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
            let slow = &summary.slowest;
            if json_mode {
                if let Ok(s) = serde_json::to_string_pretty(&slow) {
                    println!("{s}");
                }
            } else if slow.is_empty() && status != 0 {
                println!("Incomplete telemetry. No usable records matched the selection.");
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
            let recs = if enabled && summary.coverage.is_complete() {
                evaluate_telemetry_decisions_with_context(
                    &summary,
                    &HostTuning::from_local_config().decision_context(""),
                )
            } else {
                Vec::new()
            };
            let sources = summarize_sources(&source_views, &filter);
            if json_mode {
                let payload = json!({
                    "enabled": enabled,
                    "readErrors": read_errors,
                    "telemetryDir": paths.telemetry_dir.display().to_string(),
                    "connections": connections,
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
                println!(
                    "\nMCP connections now — loaded {}, ready {}, used {}, idle {}, stale {}{}",
                    connections.loaded,
                    connections.ready,
                    connections.used,
                    connections.idle,
                    connections.stale,
                    if connections.read_errors > 0 || connections.truncated {
                        " (incomplete scan)"
                    } else {
                        ""
                    }
                );
            }
        }
    }
    status
}
