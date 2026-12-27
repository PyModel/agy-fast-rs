use super::core::{
    AnalyzeOptions, CompareLabels, analyze_paths, analyze_paths_by_usage, format_compare_markdown,
    format_metrics_markdown, format_usage_split_markdown,
};
use super::stress;
use super::suggest;
use super::time_filter::{
    AnalyzeZeroSessionHintOptions, ConsumeWindowFlagResult, EnvMap, SharedWindowState,
    SurfacesZeroSessionHintOptions, assert_paths_exist, current_env, discover_local_brain_dirs,
    finalize_time_window, format_analyze_zero_session_hint, format_surfaces_zero_session_hint,
    now_epoch_ms, resolve_surface_brain_dirs, try_consume_shared_window_flag,
    warn_invalid_env_dirs, warn_skipped_files,
};

fn print_usage() {
    let lines = [
        "Usage:",
        "  agy-fast benchmark analyze <path...> [--recent <N>] [--since <TIME>] [--until <TIME>] [--days <N>] [--split-usage] [--json]",
        "  agy-fast benchmark analyze --local [--recent <N>] [--since <TIME>] [--until <TIME>] [--days <N>] [--split-usage] [--json]",
        "  agy-fast benchmark compare --before <path> --after <path> [--recent <N>] [--since <TIME>] [--until <TIME>] [--days <N>] [--json]",
        "  agy-fast benchmark compare --surfaces [--recent <N>] [--since <TIME>] [--until <TIME>] [--days <N>] [--json]",
        "  agy-fast benchmark stress [--scale=quick|standard|heavy] [--json]",
        "  agy-fast benchmark suggest [--local | <path...>] [--recent <N>] [--since <TIME>] [--until <TIME>] [--days <N>] [--json]",
        "",
        "Options:",
        "  --local         Scan local Antigravity brain dirs (Desktop 2.0, CLI, IDE, and ACP)",
        "  --surfaces      Compare local Desktop 2.0 (~/.gemini/antigravity/brain) vs. CLI (~/.gemini/antigravity-cli/brain)",
        "  --recent <N>    Analyze only the N most recently modified transcripts",
        "  --since <TIME>  Include only steps at or after an ISO-8601 date/timestamp or relative time",
        "                  (e.g. 2026-11-19T12:51:00+08:00, 2026-11-19, 7d, 24h, 30m, 2w, today, yesterday, now)",
        "  --until <TIME>  Include only steps at or before an ISO-8601 date/timestamp or relative time",
        "  --days <N>      Shorthand for --since <N>d (positive integer 1..3650; cannot combine with --since)",
        "  --split-usage   Split metrics into sessions with vs. without agy-fast tool calls",
        "  --json          Output raw JSON metrics",
    ];
    println!("{}", lines.join("\n"));
}

fn run_analyze(args: &[String], now_ms: i64, env: &EnvMap) -> u8 {
    let mut explicit_targets: Vec<String> = Vec::new();
    let mut use_local = false;
    let mut split_usage = false;
    let mut as_json = false;
    let mut after_double_dash = false;
    let mut window_state = SharedWindowState::default();

    let mut i = 1usize;
    while i < args.len() {
        let a = args.get(i).map_or("", String::as_str);
        if !after_double_dash && a == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if !after_double_dash && a == "--json" {
            as_json = true;
            i += 1;
            continue;
        }
        if !after_double_dash && a == "--split-usage" {
            split_usage = true;
            i += 1;
            continue;
        }
        if !after_double_dash && a == "--local" {
            use_local = true;
            i += 1;
            continue;
        }
        if !after_double_dash {
            match try_consume_shared_window_flag(args, i, &mut window_state, now_ms) {
                ConsumeWindowFlagResult::Error => return 1,
                ConsumeWindowFlagResult::Consumed(next_idx) => {
                    i = next_idx + 1;
                    continue;
                }
                ConsumeWindowFlagResult::Unmatched => {}
            }
        }
        if !after_double_dash && a.starts_with('-') {
            eprintln!("Error: unknown option: {a}");
            return 1;
        }
        explicit_targets.push(a.to_string());
        i += 1;
    }

    let Some(window_opts) = finalize_time_window(&window_state, now_ms) else {
        return 1;
    };
    if !use_local && explicit_targets.is_empty() {
        print_usage();
        return 1;
    }
    if !explicit_targets.is_empty() && !assert_paths_exist(&explicit_targets) {
        return 1;
    }

    let mut targets: Vec<String> = Vec::new();
    if use_local {
        warn_invalid_env_dirs(env);
        for d in discover_local_brain_dirs(env) {
            targets.push(d.to_string_lossy().into_owned());
        }
    }
    targets.extend(explicit_targets.iter().cloned());
    if targets.is_empty() {
        print_usage();
        return 1;
    }

    let mut opts = AnalyzeOptions {
        recent: window_opts.recent,
        since_ms: window_opts.since_ms,
        until_ms: window_opts.until_ms,
        concurrency: None,
        skipped_files: Vec::new(),
    };
    let has_time_filter = window_opts.since_ms.is_some() || window_opts.until_ms.is_some();
    let is_local_only = use_local && explicit_targets.is_empty();

    if split_usage {
        let split = match analyze_paths_by_usage(&targets, &mut opts) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("Error: {err}");
                return 1;
            }
        };
        warn_skipped_files(&opts.skipped_files);
        if split.overall.sessions == 0 {
            eprint!(
                "{}",
                format_analyze_zero_session_hint(&AnalyzeZeroSessionHintOptions {
                    targets: &targets,
                    is_local: is_local_only,
                    has_time_filter,
                })
            );
        }
        if as_json {
            if let Ok(text) = serde_json::to_string_pretty(&split) {
                println!("{text}");
            }
        } else {
            println!("{}", format_usage_split_markdown(&split));
        }
        return 0;
    }

    let metrics = match analyze_paths(&targets, &mut opts) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("Error: {err}");
            return 1;
        }
    };
    warn_skipped_files(&opts.skipped_files);
    if metrics.sessions == 0 {
        eprint!(
            "{}",
            format_analyze_zero_session_hint(&AnalyzeZeroSessionHintOptions {
                targets: &targets,
                is_local: is_local_only,
                has_time_filter,
            })
        );
    }
    if as_json {
        if let Ok(text) = serde_json::to_string_pretty(&metrics) {
            println!("{text}");
        }
    } else {
        println!("{}", format_metrics_markdown(&metrics));
    }
    0
}

fn run_compare(args: &[String], now_ms: i64, env: &EnvMap) -> u8 {
    let mut before_path = String::new();
    let mut after_path = String::new();
    let mut compare_surfaces = false;
    let mut as_json = false;
    let mut window_state = SharedWindowState::default();

    let mut i = 1usize;
    while i < args.len() {
        let a = args.get(i).map_or("", String::as_str);
        if a == "--json" {
            as_json = true;
            i += 1;
        } else if a == "--surfaces" {
            compare_surfaces = true;
            i += 1;
        } else if a == "--before" || a.starts_with("--before=") {
            let from_eq = a.starts_with("--before=");
            let val = if from_eq {
                a.strip_prefix("--before=")
            } else {
                i += 1;
                args.get(i).map(String::as_str)
            };
            let Some(v) = val.filter(|s| !s.is_empty() && (from_eq || !s.starts_with('-'))) else {
                eprintln!("Error: --before requires a path");
                return 1;
            };
            before_path = v.to_string();
            i += 1;
        } else if a == "--after" || a.starts_with("--after=") {
            let from_eq = a.starts_with("--after=");
            let val = if from_eq {
                a.strip_prefix("--after=")
            } else {
                i += 1;
                args.get(i).map(String::as_str)
            };
            let Some(v) = val.filter(|s| !s.is_empty() && (from_eq || !s.starts_with('-'))) else {
                eprintln!("Error: --after requires a path");
                return 1;
            };
            after_path = v.to_string();
            i += 1;
        } else {
            match try_consume_shared_window_flag(args, i, &mut window_state, now_ms) {
                ConsumeWindowFlagResult::Error => return 1,
                ConsumeWindowFlagResult::Consumed(next_idx) => {
                    i = next_idx + 1;
                }
                ConsumeWindowFlagResult::Unmatched => {
                    eprintln!("Error: unknown option: {a}");
                    return 1;
                }
            }
        }
    }

    let Some(window_opts) = finalize_time_window(&window_state, now_ms) else {
        return 1;
    };

    if compare_surfaces {
        if !before_path.is_empty() || !after_path.is_empty() {
            eprintln!("Error: --surfaces cannot be combined with --before/--after");
            return 1;
        }
        let surface_dirs = match resolve_surface_brain_dirs(env) {
            Ok(d) => d,
            Err(err) => {
                eprintln!("Error: {err}");
                return 1;
            }
        };
        let desktop_str = surface_dirs.desktop_brain.to_string_lossy().into_owned();
        let cli_str = surface_dirs.cli_brain.to_string_lossy().into_owned();
        let mut desktop_opts = AnalyzeOptions {
            recent: window_opts.recent,
            since_ms: window_opts.since_ms,
            until_ms: window_opts.until_ms,
            concurrency: None,
            skipped_files: Vec::new(),
        };
        let mut cli_opts = desktop_opts.clone();
        let (desktop_res, cli_res) = std::thread::scope(|s| {
            let h1 =
                s.spawn(|| analyze_paths(std::slice::from_ref(&desktop_str), &mut desktop_opts));
            let r2 = analyze_paths(std::slice::from_ref(&cli_str), &mut cli_opts);
            let r1 = h1
                .join()
                .unwrap_or_else(|_| Err("benchmark thread panicked".to_string()));
            (r1, r2)
        });
        let desktop = match desktop_res {
            Ok(m) => m,
            Err(err) => {
                eprintln!("Error: {err}");
                return 1;
            }
        };
        let cli = match cli_res {
            Ok(m) => m,
            Err(err) => {
                eprintln!("Error: {err}");
                return 1;
            }
        };
        let mut all_skipped = desktop_opts.skipped_files;
        all_skipped.extend(cli_opts.skipped_files);
        warn_skipped_files(&all_skipped);
        if let Some(hint) = format_surfaces_zero_session_hint(&SurfacesZeroSessionHintOptions {
            desktop_brain: &desktop_str,
            cli_brain: &cli_str,
            desktop_sessions: desktop.sessions,
            cli_sessions: cli.sessions,
            has_time_filter: window_opts.since_ms.is_some() || window_opts.until_ms.is_some(),
            from_gemini_home: surface_dirs.from_gemini_home,
        }) {
            eprint!("{hint}");
        }
        if as_json {
            let payload = serde_json::json!({ "desktop": desktop, "cli": cli });
            if let Ok(text) = serde_json::to_string_pretty(&payload) {
                println!("{text}");
            }
        } else {
            println!(
                "{}",
                format_compare_markdown(
                    &desktop,
                    &cli,
                    &CompareLabels {
                        title: Some("# Antigravity Surface Comparison (Desktop 2.0 vs CLI)"),
                        before: Some("Desktop 2.0"),
                        after: Some("CLI"),
                    },
                )
            );
        }
        return 0;
    }

    if before_path.is_empty() || after_path.is_empty() {
        print_usage();
        return 1;
    }
    if !assert_paths_exist(&[before_path.clone(), after_path.clone()]) {
        return 1;
    }

    let mut before_opts = AnalyzeOptions {
        recent: window_opts.recent,
        since_ms: window_opts.since_ms,
        until_ms: window_opts.until_ms,
        concurrency: None,
        skipped_files: Vec::new(),
    };
    let mut after_opts = before_opts.clone();
    let (before_res, after_res) = std::thread::scope(|s| {
        let h1 = s.spawn(|| analyze_paths(std::slice::from_ref(&before_path), &mut before_opts));
        let r2 = analyze_paths(std::slice::from_ref(&after_path), &mut after_opts);
        let r1 = h1
            .join()
            .unwrap_or_else(|_| Err("benchmark thread panicked".to_string()));
        (r1, r2)
    });
    let before = match before_res {
        Ok(m) => m,
        Err(err) => {
            eprintln!("Error: {err}");
            return 1;
        }
    };
    let after = match after_res {
        Ok(m) => m,
        Err(err) => {
            eprintln!("Error: {err}");
            return 1;
        }
    };
    let mut all_skipped = before_opts.skipped_files;
    all_skipped.extend(after_opts.skipped_files);
    warn_skipped_files(&all_skipped);
    if as_json {
        let payload = serde_json::json!({ "before": before, "after": after });
        if let Ok(text) = serde_json::to_string_pretty(&payload) {
            println!("{text}");
        }
    } else {
        println!(
            "{}",
            format_compare_markdown(&before, &after, &CompareLabels::default())
        );
    }
    0
}

fn run_stress(args: &[String]) -> u8 {
    let mut scale = stress::StressScale::Standard;
    let mut as_json = false;
    let mut i = 1usize;
    while i < args.len() {
        let a = args.get(i).map_or("", String::as_str);
        if a == "--json" {
            as_json = true;
            i += 1;
        } else if let Some(val) = a.strip_prefix("--scale=") {
            let Some(parsed) = stress::StressScale::parse(val) else {
                eprintln!(
                    "Error: invalid --scale value '{val}' (expected: quick | standard | heavy)"
                );
                return 1;
            };
            scale = parsed;
            i += 1;
        } else if a == "--scale" {
            let Some(val) = args.get(i + 1).map(String::as_str) else {
                eprintln!("Error: --scale requires quick | standard | heavy");
                return 1;
            };
            let Some(parsed) = stress::StressScale::parse(val) else {
                eprintln!(
                    "Error: invalid --scale value '{val}' (expected: quick | standard | heavy)"
                );
                return 1;
            };
            scale = parsed;
            i += 2;
        } else {
            eprintln!("Error: unknown option for benchmark stress: {a}");
            return 1;
        }
    }
    match stress::run_stress_benchmark(scale) {
        Ok(report) => {
            if as_json {
                match serde_json::to_string_pretty(&report) {
                    Ok(text) => println!("{text}"),
                    Err(err) => {
                        eprintln!("Error: {err}");
                        return 1;
                    }
                }
            } else {
                print!("{}", stress::format_stress_markdown(&report));
            }
            u8::from(!report.passed)
        }
        Err(err) => {
            eprintln!("Error: {err}");
            1
        }
    }
}

fn run_suggest(args: &[String], now_ms: i64, env: &EnvMap) -> u8 {
    let mut explicit_targets: Vec<String> = Vec::new();
    let mut use_local = false;
    let mut as_json = false;
    let mut after_double_dash = false;
    let mut window_state = SharedWindowState::default();

    let mut i = 1usize;
    while i < args.len() {
        let a = args.get(i).map_or("", String::as_str);
        if !after_double_dash && a == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if !after_double_dash && a == "--json" {
            as_json = true;
            i += 1;
            continue;
        }
        if !after_double_dash && a == "--local" {
            use_local = true;
            i += 1;
            continue;
        }
        if !after_double_dash && a.starts_with('-') {
            match try_consume_shared_window_flag(args, i, &mut window_state, now_ms) {
                ConsumeWindowFlagResult::Error => return 1,
                ConsumeWindowFlagResult::Consumed(next_idx) => {
                    i = next_idx + 1;
                    continue;
                }
                ConsumeWindowFlagResult::Unmatched => {
                    eprintln!("Error: unknown option for benchmark suggest: {a}");
                    return 1;
                }
            }
        }
        explicit_targets.push(a.to_owned());
        i += 1;
    }

    let Some(window_opts) = finalize_time_window(&window_state, now_ms) else {
        return 1;
    };
    if !explicit_targets.is_empty() && !assert_paths_exist(&explicit_targets) {
        return 1;
    }
    let mut targets = explicit_targets;
    if use_local || targets.is_empty() {
        targets.extend(
            discover_local_brain_dirs(env)
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned()),
        );
    }

    let mut opts = AnalyzeOptions {
        recent: window_opts.recent,
        since_ms: window_opts.since_ms,
        until_ms: window_opts.until_ms,
        concurrency: None,
        skipped_files: Vec::new(),
    };
    let metrics = if targets.is_empty() {
        None
    } else {
        match analyze_paths(&targets, &mut opts) {
            Ok(m) => Some(m),
            Err(err) => {
                eprintln!("Error: {err}");
                return 1;
            }
        }
    };
    warn_skipped_files(&opts.skipped_files);
    let sessions_analyzed = metrics.as_ref().map_or(0, |m| m.sessions);
    let telemetry_filter = crate::phase2::telemetry::TelemetryFilter {
        since_ms: window_opts
            .since_ms
            .map(|ms| u64::try_from(ms).unwrap_or(0)),
        until_ms: window_opts
            .until_ms
            .map(|ms| u64::try_from(ms).unwrap_or(0)),
        ..crate::phase2::telemetry::TelemetryFilter::default()
    };
    let (recs, coverage) =
        suggest::recommendations_with_coverage(metrics.as_ref(), None, &telemetry_filter);
    if as_json {
        let payload = serde_json::json!({
            "sessionsAnalyzed": sessions_analyzed,
            "telemetryCoverage": coverage,
            "recommendations": recs,
        });
        match serde_json::to_string_pretty(&payload) {
            Ok(text) => println!("{text}"),
            Err(err) => {
                eprintln!("Error: {err}");
                return 1;
            }
        }
    } else {
        if sessions_analyzed == 0 && recs.is_empty() {
            println!("# agy-fast Tuning Advisor");
        } else {
            print!("{}", suggest::format_recommendations_markdown(&recs));
        }
        if sessions_analyzed == 0 {
            println!(
                "\nNo matching sessions analyzed. Pass an explicit transcript path, use --local, or adjust --days / --since / --until (or run `agy-fast doctor --tune` for live config checks)."
            );
        }
        println!("\n{coverage}");
    }
    0
}

pub fn run_benchmark_cli(args: &[String]) -> u8 {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return 0;
    }

    let now_ms = now_epoch_ms();
    let env = current_env();
    match args.first().map(String::as_str) {
        Some("analyze") => run_analyze(args, now_ms, &env),
        Some("compare") => run_compare(args, now_ms, &env),
        Some("stress") => run_stress(args),
        Some("suggest") => run_suggest(args, now_ms, &env),
        _ => {
            print_usage();
            1
        }
    }
}
