//! Integration tests for Wave 0 utilities, all 13 outliners, and MCP protocol framing.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use agy_fast::outliners::{extract_skeleton, extract_symbols};
use agy_fast::protocol::mcp::{
    McpServerOptions, McpStdioServer, McpToolDefinition, McpToolDefinitionProvider, McpToolResult,
};
use agy_fast::utils::fs_utils::{WalkOptions, walk_files_sync};
use agy_fast::utils::gitignore::{
    EntryKind, ignore_priority_for_filename, is_gitignored, load_dir_ignore_rules_sync,
    parse_gitignore_rules,
};
use agy_fast::utils::host_compat::{
    EditsFormatMode, HostSignals, HostSurface, compare_host_semver, detect_host_identity,
    parse_edits_format_mode, parse_host_override, parse_host_semver, resolve_host_compat,
};
use agy_fast::utils::output_filter::{
    FormatCompactCommandOutputParams, compute_water_fill_budgets, format_compact_command_output,
    normalize_terminal_output, strip_ansi, truncate_head_tail_with_byte_notice,
    truncate_with_notice,
};
use agy_fast::utils::rules_profile::{
    COMPACT_RULES_MARKER, RulesProfile, detect_installed_rules_profile, parse_rules_profile,
    render_compact_plugin_rules,
};
use agy_fast::utils::spill::{
    ReserveSpillOptions, SpillToolName, cap_spill_content, is_spill_enabled, reserve_spill,
    write_spill_file,
};
use agy_fast::utils::utf16::{js_trim, utf16_len};
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn outliners_cover_all_supported_languages_and_skeleton() {
    let cases: &[(&str, &str, &str)] = &[
        (
            "sample.ts",
            "export function greet(name: string): string {\n  return `hi ${name}`;\n}\n",
            "greet",
        ),
        (
            "sample.py",
            "def compute(x):\n    return x * 2\n\nclass Worker:\n    def run(self):\n        pass\n",
            "Worker",
        ),
        (
            "sample.go",
            "package main\nfunc Build(n int) int {\n\treturn n + 1\n}\n",
            "Build",
        ),
        (
            "sample.rs",
            "pub struct Engine {\n    id: usize,\n}\nimpl Engine {\n    pub fn start(&self) -> usize { self.id }\n}\n",
            "start",
        ),
        (
            "sample.java",
            "public class App {\n    public static void main(String[] args) {}\n}\n",
            "App",
        ),
        (
            "sample.cs",
            "namespace Demo {\n    public class Runner { public void Go() {} }\n}\n",
            "Runner",
        ),
        (
            "sample.cpp",
            "class Buffer {\npublic:\n    int size() const { return 0; }\n};\n",
            "Buffer",
        ),
        (
            "sample.vue",
            "<script setup lang=\"ts\">\nfunction onClick() { return 1; }\n</script>\n<template><div/></template>\n",
            "onClick",
        ),
        (
            "sample.gd",
            "class_name Player\nfunc _ready():\n\tpass\n",
            "_ready",
        ),
        (
            "sample.sql",
            "CREATE TABLE users (\n  id INT PRIMARY KEY\n);\nCREATE VIEW active_users AS SELECT * FROM users;\n",
            "users",
        ),
        (
            "config.yaml",
            "server:\n  host: 127.0.0.1\n  port: 8080\n",
            "server",
        ),
        (
            "deploy.sh",
            "#!/usr/bin/env bash\nrun_build() {\n  echo ok\n}\n",
            "run_build",
        ),
        (
            "schema.json",
            "{\n  \"name\": \"agy-fast\",\n  \"scripts\": {\n    \"build\": \"tsc\"\n  }\n}\n",
            "scripts",
        ),
        (
            "styles.css",
            ".card {\n  display: flex;\n}\n@media (min-width: 600px) {\n  .card { gap: 8px; }\n}\n",
            ".card",
        ),
        ("README.md", "# Title\n\n## Usage\n\nHello\n", "Usage"),
        (
            "Dockerfile",
            "FROM rust:1.88 AS builder\nRUN cargo build\n",
            "builder",
        ),
    ];

    for &(path, src, expected) in cases {
        let syms = extract_symbols(path, src);
        assert!(
            syms.iter().any(|s| s.name.contains(expected)),
            "expected symbol containing '{expected}' for {path}, got {syms:?}"
        );
    }

    let rust_src = concat!(
        "pub fn heavy(a: i32, b: i32) -> i32 {\n",
        "    let x = a + 1;\n",
        "    let y = b + 2;\n",
        "    let z = x * y;\n",
        "    let w = z - 3;\n",
        "    let q = w + 4;\n",
        "    let r = q * 5;\n",
        "    r\n",
        "}\n",
    );
    let skel = extract_skeleton("src/heavy.rs", rust_src);
    assert!(skel.contains("pub fn heavy"));

    // NBSP + UTF-16 surrogate pair safety (no panic on multi-byte boundaries).
    let unicode = "\u{00A0}hello 🚀 world\u{FEFF}";
    assert_eq!(js_trim(unicode), "hello 🚀 world");
    assert_eq!(utf16_len("🚀"), 2);
}

#[test]
fn output_filter_ansi_compact_and_dual_budgets() {
    let colored = "\x1b[32mPASS\x1b[0m src/a.test.ts\r\x1b[2K\x1b[31mFAIL\x1b[0m src/b.test.ts";
    assert_eq!(strip_ansi("\x1b[31merr\x1b[0m"), "err");
    let norm = normalize_terminal_output(colored);
    assert!(norm.contains("FAIL src/b.test.ts"));
    assert!(!norm.contains("PASS"));

    let mut build_lines = Vec::new();
    for i in 0..40 {
        build_lines.push(format!("   Compiling crate-{i} v0.1.0"));
    }
    build_lines.push("error[E0308]: mismatched types".to_owned());
    let compact = format_compact_command_output(&FormatCompactCommandOutputParams {
        stdout: String::new(),
        stderr: build_lines.join("\n"),
        exit_code: Some(101),
        signal: None,
        timed_out: false,
        error: None,
        max_chars: 1200,
    });
    assert!(compact.contains("error[E0308]"));
    assert!(utf16_len(&compact) <= 1200);

    // Dual UTF-16 and UTF-8 budgets preserve valid UTF-8 and avoid splitting emojis.
    let emojis = "🚀".repeat(500);
    let by_chars = truncate_with_notice(&emojis, 120);
    assert!(utf16_len(&by_chars) <= 120);
    let by_bytes = truncate_head_tail_with_byte_notice(&emojis, 200);
    assert!(by_bytes.len() <= 200);

    let budgets = compute_water_fill_budgets(&[10, 500, 20], 200);
    assert_eq!(budgets.len(), 3);
    assert_eq!(budgets.first().copied(), Some(10));
    assert_eq!(budgets.get(2).copied(), Some(20));
    assert!(budgets.iter().sum::<usize>() <= 200);
}

#[test]
fn spill_reservation_commit_and_kill_switches() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut env = HashMap::new();
    env.insert(
        "AGY_FAST_SPILL_DIR".to_owned(),
        tmp.path().to_string_lossy().into_owned(),
    );
    assert!(is_spill_enabled(Some(&env)));

    let mut disabled = env.clone();
    disabled.insert("AGY_FAST_SPILL".to_owned(), "0".to_owned());
    assert!(!is_spill_enabled(Some(&disabled)));

    let capped = cap_spill_content("hello world", 5);
    assert!(capped.capped, "expected spill payload to be capped");
    assert_eq!(capped.original_bytes, 11);
    assert_eq!(capped.bytes, 5);
    assert_eq!(capped.payload, "hello");
    let uncapped = cap_spill_content("hi", 5);
    assert!(!uncapped.capped);
    assert_eq!(uncapped.bytes, 2);
    assert_eq!(uncapped.payload, "hi");

    let raw = "line\n".repeat(200);
    let mut res = reserve_spill(&ReserveSpillOptions {
        tool: SpillToolName::RunChecks,
        raw_content: &raw,
        total_max_chars: 8800,
        total_max_bytes: 8800,
        available_body_chars: 4000,
        available_body_bytes: 4000,
        min_body_chars: None,
        min_body_bytes: None,
        max_footer_share: None,
        env: Some(&env),
        now_ms: Some(1_700_000_000_000),
    })
    .ok_or("expected spill reservation")?;
    let footer = res.commit().ok_or("expected spill commit footer")?;
    assert!(footer.contains("Full output saved:"));
    assert!(res.commit().is_none(), "double commit must return None");

    // Under `cargo test`, default spill with no explicit override stays off to protect ~/.gemini.
    let empty_env = HashMap::new();
    assert!(
        !is_spill_enabled(Some(&empty_env)),
        "default spill with no explicit env overrides must stay off under cargo test"
    );

    let written = write_spill_file(
        SpillToolName::BatchSearch,
        "payload",
        Some(&env),
        Some(4096),
    )
    .ok_or("expected write_spill_file result")?;
    assert!(written.footer.contains("Full output saved:"));
    assert!(
        written.file_path.starts_with(tmp.path()),
        "AGY_FAST_SPILL_DIR must isolate spill writes into temp dir, got {}",
        written.file_path.display()
    );
    Ok(())
}

#[test]
fn host_compat_and_rules_profile_delegate_cleanly() {
    assert_eq!(parse_host_semver("v2.36.1"), Some((2, 36, 1)));
    assert!(compare_host_semver("2.36.0", "2.35.9").is_gt());
    assert_eq!(
        parse_edits_format_mode(Some("string")),
        Some(EditsFormatMode::String)
    );
    assert_eq!(
        parse_host_override(Some("desktop@2.35.0")),
        Some((HostSurface::Desktop, Some("2.35.0".to_owned())))
    );

    let signals = HostSignals::default();
    let ident = detect_host_identity(&signals);
    let compat = resolve_host_compat(&HostSignals {
        client_name: Some("antigravity".to_owned()),
        client_version: ident.version,
        ..HostSignals::default()
    });
    assert!(
        !compat.edits_format_source.is_empty(),
        "edits_format_source must be populated"
    );

    assert_eq!(
        parse_rules_profile(Some("compact")),
        Some(RulesProfile::Compact)
    );
    assert_eq!(
        parse_rules_profile(Some(" DEFAULT ")),
        Some(RulesProfile::Default)
    );
    assert_eq!(parse_rules_profile(Some("unknown")), None);
    let rendered = render_compact_plugin_rules();
    assert!(rendered.contains(COMPACT_RULES_MARKER));
    assert_eq!(
        detect_installed_rules_profile(Some(&rendered)),
        RulesProfile::Compact
    );
    assert_eq!(
        detect_installed_rules_profile(Some("# full")),
        RulesProfile::Default
    );
}

#[test]
fn gitignore_precedence_and_walk_files_sync() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join(".gitignore"), "*.log\nbuild/\n[!a].tmp\n")?;
    fs::write(tmp.path().join(".ignore"), "!keep.log\n")?;
    fs::write(tmp.path().join(".rgignore"), "secret.txt\n")?;
    fs::create_dir_all(tmp.path().join("build"))?;
    fs::create_dir_all(tmp.path().join("src"))?;
    fs::write(tmp.path().join("drop.log"), "x")?;
    fs::write(tmp.path().join("keep.log"), "x")?;
    fs::write(tmp.path().join("secret.txt"), "x")?;
    fs::write(tmp.path().join("a.tmp"), "x")?;
    fs::write(tmp.path().join("b.tmp"), "x")?;
    fs::write(tmp.path().join("build/out.js"), "x")?;
    fs::write(tmp.path().join("src/main.rs"), "fn main() {}")?;

    let rules = parse_gitignore_rules(
        "*.log\n[!a].tmp\n",
        "",
        ignore_priority_for_filename(".gitignore"),
    );
    assert!(is_gitignored("x.log", EntryKind::File, &rules, ""));
    assert!(!is_gitignored("a.tmp", EntryKind::File, &rules, ""));
    assert!(is_gitignored("b.tmp", EntryKind::File, &rules, ""));

    let present: HashSet<String> = [".gitignore", ".ignore", ".rgignore"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let loaded = load_dir_ignore_rules_sync(tmp.path(), "", &present, None, None);
    assert!(!is_gitignored("keep.log", EntryKind::File, &loaded, ""));
    assert!(is_gitignored("drop.log", EntryKind::File, &loaded, ""));
    assert!(is_gitignored("secret.txt", EntryKind::File, &loaded, ""));

    let walked = walk_files_sync(
        tmp.path(),
        &WalkOptions {
            respect_gitignore: true,
            ..WalkOptions::default()
        },
    );
    assert!(walked.files.iter().any(|f| f.ends_with("src/main.rs")));
    assert!(walked.files.iter().any(|f| f.ends_with("keep.log")));
    assert!(!walked.files.iter().any(|f| f.ends_with("drop.log")));
    assert!(!walked.files.iter().any(|f| f.ends_with("secret.txt")));
    assert!(!walked.files.iter().any(|f| f.ends_with("build/out.js")));
    Ok(())
}

#[tokio::test]
async fn mcp_protocol_handles_ndjson_content_length_batch_and_errors() -> TestResult {
    let initialized = Arc::new(AtomicBool::new(false));
    let init_flag = Arc::clone(&initialized);
    let server = McpStdioServer::new(McpServerOptions {
        name: "test-server".to_owned(),
        version: "0.4.0".to_owned(),
        on_initialize: Some(Arc::new(move |_| {
            init_flag.store(true, Ordering::SeqCst);
        })),
        ..McpServerOptions::default()
    });
    server.register_tool(
        McpToolDefinitionProvider::Static(McpToolDefinition {
            name: "echo".to_owned(),
            description: "Echo input".to_owned(),
            input_schema: serde_json::from_value::<Map<String, Value>>(json!({
                "type": "object",
                "properties": { "msg": { "type": "string" } },
                "required": ["msg"]
            }))?,
            annotations: None,
            meta: None,
        }),
        Arc::new(|args| {
            Box::pin(async move {
                let msg = args
                    .get("msg")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(McpToolResult {
                    text: msg,
                    is_error: false,
                })
            })
        }),
    );

    // NDJSON: initialize + invalid JSON (-32700) + empty batch (-32600) + unknown method (-32601) + unknown tool (-32602)
    let ndjson_input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"t\",\"version\":\"1\"}}}\n",
        "{bad json\n",
        "[]\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"no/such\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"missing\",\"arguments\":{}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"echo\",\"arguments\":{\"msg\":\"ok\"}}}\n",
    );
    let mut out = Vec::new();
    server.listen(ndjson_input.as_bytes(), &mut out).await;
    assert!(initialized.load(Ordering::SeqCst));
    let text = String::from_utf8(out)?;
    assert!(text.contains("-32700"));
    assert!(text.contains("-32600"));
    assert!(text.contains("-32601"));
    assert!(text.contains("-32602"));
    assert!(text.contains("\"ok\""));

    // Content-Length framing
    let body = "{\"jsonrpc\":\"2.0\",\"id\":\"cl-1\",\"method\":\"tools/list\"}";
    let framed = format!("Content-Length: {}\r\n\r\n{body}", body.len());
    let mut cl_out = Vec::new();
    server.listen(framed.as_bytes(), &mut cl_out).await;
    let cl_text = String::from_utf8(cl_out)?;
    assert!(cl_text.starts_with("Content-Length:"));
    assert!(cl_text.contains("\"cl-1\""));
    assert!(cl_text.contains("\"echo\""));
    Ok(())
}

#[test]
fn public_types_are_send_sync_and_debug_and_jiff_parses_offsets() {
    use agy_fast::phase2::benchmark::{ParseTimeFilterOptions, parse_time_filter, parse_time_ms};
    const fn assert_send_sync<T: Send + Sync + std::fmt::Debug>() {}
    assert_send_sync::<McpStdioServer>();
    assert_send_sync::<McpToolDefinition>();
    assert_send_sync::<McpToolResult>();
    assert_send_sync::<agy_fast::protocol::mcp::McpFraming>();
    assert_send_sync::<agy_fast::protocol::mcp::McpServerOptions>();
    assert_send_sync::<agy_fast::protocol::mcp::McpToolDefinitionProvider>();
    assert_send_sync::<agy_fast::runtime::mcp_server_core::AgyFastServerOptions>();
    assert_send_sync::<agy_fast::phase2::updater::UreqHttpClient>();
    assert_send_sync::<agy_fast::phase2::updater::UpdateState>();
    assert_send_sync::<agy_fast::phase2::benchmark::BenchmarkMetrics>();
    assert_send_sync::<agy_fast::utils::spill::SpillReservation>();

    let utc = parse_time_ms(Some("2026-06-15T12:00:00.000Z"));
    let plus2 = parse_time_ms(Some("2026-06-15T14:00:00+02:00"));
    assert_eq!(utc, plus2);
    assert!(utc.is_some());
    assert!(parse_time_filter("today", ParseTimeFilterOptions::default()).is_some());
    assert!(parse_time_filter("yesterday", ParseTimeFilterOptions::default()).is_some());
    assert!(parse_time_filter("7d", ParseTimeFilterOptions::default()).is_some());
    assert_eq!(
        parse_time_filter("2026-06-15", ParseTimeFilterOptions::default()),
        parse_time_ms(Some("2026-06-15T00:00:00Z"))
    );
    assert_eq!(
        parse_time_filter(
            "2026-06-15T14:00:00+02:00",
            ParseTimeFilterOptions::default()
        ),
        utc
    );

    // ExecOptions Debug must redact env secrets.
    let mut secret_env = HashMap::new();
    secret_env.insert("API_TOKEN".to_owned(), "SUPER_SECRET_VALUE".to_owned());
    let exec_opts = agy_fast::utils::exec_utils::ExecOptions {
        env: Some(secret_env),
        ..Default::default()
    };
    assert!(!format!("{exec_opts:?}").contains("SUPER_SECRET_VALUE"));

    // IgnoreCache::default() must be usable (not a zero-capacity no-op).
    let cache = agy_fast::utils::gitignore::IgnoreCache::default();
    cache.insert("k".to_owned(), Arc::from([]));
    assert!(cache.get("k").is_some());
}
