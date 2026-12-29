//! Track 1 & Track 2 Zap property tests and refuted-invariant regressions:
//! - Wire-byte clamping & Markdown fence integrity
//! - Mixed-EOL + literal `\r` round-trip (R5) & strict-schema JSON `null` fields (R4)
//! - ANSI / truncated OSC & DCS stripping idempotence + log template folding oracle
//! - Fused vs solo `batch_search` parity, negated glob complement, symlink confinement (R3),
//!   and read-only git `--merged --all` / `--no-merged --list` (R13)
//! - Outliner semantic invariants & comment/string/block-scalar hiding oracle
//! - Snapshot extreme budgets & empty-static-section header preservation (R9)
//! - Tar verbose listing security & budget validation oracle
//! - Trigram index churn ID reuse (R10), rapid skeleton cache invalidation (R11)
//! - MCP `roots/list` callback ordering & `list_changed` refresh (R1), same-batch cancel (R2)

#![forbid(unsafe_code)]

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use agy_fast::outliners::extract_symbols;
use agy_fast::phase2::native_update::validate_tar_verbose_listing_budget;
use agy_fast::protocol::mcp::{
    McpServerOptions, McpStdioServer, McpToolDefinition, McpToolDefinitionProvider, McpToolResult,
};
use agy_fast::tools::apply_edits::run_apply_edits;
use agy_fast::tools::batch_search::git::validate_readonly_git_args;
use agy_fast::tools::batch_search::run_batch_search;
use agy_fast::tools::read_slices::run_quick_outline;
use agy_fast::utils::output_filter::{
    FenceTracker, clamp_text_to_wire_bytes, fold_repetitive_log_templates, json_string_encoded_len,
    normalize_terminal_output, strip_ansi,
};
use agy_fast::utils::snapshot::{SnapshotOptions, build_workspace_snapshot_with_options};
use agy_fast::utils::trigram::{
    WorkspaceTrigramIndex, extract_literal_query_trigrams, extract_unique_trigrams,
};
use agy_fast::utils::utf16::utf16_len;
use agy_fast::utils::workspace_cache::{FILE_INDEX_MAX_FILES, clear_workspace_caches};
use proptest::prelude::*;
use serde_json::{Map, Value, json};

type TestRes = Result<(), Box<dyn std::error::Error>>;

fn make_args(v: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match v {
        Value::Object(m) => Ok(m),
        _ => Err("expected JSON object".into()),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    // Track 1 Gap #1: wire-byte clamping & Markdown fence integrity.
    #[test]
    fn prop_wire_clamp_and_fence_integrity(
        chunks in proptest::collection::vec(
            prop_oneof![
                "[a-zA-Z0-9 _\"\\\\\n\t\r]{1,40}",
                Just("```rust\nfn x() {}\n".to_owned()),
                Just("```\n".to_owned()),
                Just("~~~py\ndef f(): pass\n".to_owned()),
                Just("~~~\n".to_owned()),
                Just("emoji 🚀🔥\u{0007}\u{001b}\n".to_owned()),
            ],
            1..24,
        ),
        limit in 256usize..2048usize,
        overhead in 64usize..180usize,
    ) {
        let input = chunks.concat();
        let encoded_exact = serde_json::to_string(&input).map_or(0, |s| s.len());
        prop_assert_eq!(json_string_encoded_len(&input), encoded_exact);

        let clamped = clamp_text_to_wire_bytes(&input, limit, overhead);
        let clamped_json_len = serde_json::to_string(&clamped).map_or(usize::MAX, |s| s.len());
        let total = overhead + clamped_json_len;
        prop_assert!(
            total <= limit,
            "wire bytes {total} exceeded limit {limit} (overhead={overhead})"
        );
        if overhead + encoded_exact <= limit {
            prop_assert_eq!(&clamped, &input);
        } else if !FenceTracker::scan(&input).is_open() {
            prop_assert!(
                !FenceTracker::scan(&clamped).is_open(),
                "clamped output left unclosed fence: {clamped:?}"
            );
        }
    }

    // Track 1 Gap #2 + R5: mixed-EOL and literal `\r` round-trip (including trailing `\r` before `\n`).
    #[test]
    fn prop_mixed_eol_and_literal_cr_roundtrip(
        eols in proptest::collection::vec(prop::bool::ANY, 3..8),
        has_bom in prop::bool::ANY,
        edit_idx in 0usize..3usize,
        insert_trailing_cr in prop::bool::ANY,
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| TestCaseError::fail(e.to_string()))?;

        let tmp = tempfile::tempdir().map_err(|e| TestCaseError::fail(e.to_string()))?;
        let file = tmp.path().join("mixed.txt");

        let mut raw = String::new();
        if has_bom {
            raw.push('\u{feff}');
        }
        for (i, &crlf) in eols.iter().enumerate() {
            let _ = write!(raw, "LINE_{i}_VAL");
            raw.push_str(if crlf { "\r\n" } else { "\n" });
        }
        fs::write(&file, raw.as_bytes()).map_err(|e| TestCaseError::fail(e.to_string()))?;

        let target = format!("LINE_{edit_idx}_VAL");
        let replacement = if insert_trailing_cr {
            format!("REPL_{edit_idx}\r")
        } else {
            format!("REPL_{edit_idx}\rMID\nEXTRA_{edit_idx}")
        };
        let expected_norm = raw
            .strip_prefix('\u{feff}')
            .unwrap_or(&raw)
            .replace("\r\n", "\n")
            .replacen(&target, &replacement, 1);

        let args = make_args(json!({
            "cwd": tmp.path().to_string_lossy(),
            "edits": [{
                "path": "mixed.txt",
                "expectedRev": null,
                "hunks": [{"target": target, "replacement": replacement}]
            }],
            "rollbackOnVerifyFail": null
        }))
        .map_err(|e| TestCaseError::fail(e.to_string()))?;

        let res = rt.block_on(run_apply_edits(&args, tmp.path()));
        prop_assert!(!res.is_error, "apply_edits failed: {}", res.text);

        let after_bytes = fs::read(&file).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(after_bytes.starts_with(&[0xEF, 0xBB, 0xBF]), has_bom);
        let after_str = String::from_utf8(after_bytes)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let after_norm = after_str
            .strip_prefix('\u{feff}')
            .unwrap_or(&after_str)
            .replace("\r\n", "\n");
        prop_assert_eq!(after_norm, expected_norm);
    }

    // Track 1 Gap #3a: ANSI + truncated OSC/DCS stripping never leaks payload and is idempotent.
    #[test]
    fn prop_ansi_and_truncated_osc_dcs_no_leak_and_idempotent(
        prefix in "[a-zA-Z0-9 ]{0,20}",
        sentinel in "[A-Z]{6,12}",
        suffix in "[a-zA-Z0-9 ]{0,20}",
        kind in 0u8..6u8,
    ) {
        let seq = match kind {
            0 => format!("\x1b]0;{sentinel}\x07"),
            1 => format!("\x1b]8;;https://{sentinel}.example\x1b\\"),
            2 => format!("\x1b]0;{sentinel}\n"),
            3 => format!("\x1b]0;{sentinel}"),
            4 => format!("\x1bP{sentinel}\x1b\\"),
            _ => format!("\x1bP{sentinel}"),
        };
        let raw = format!("{prefix}{seq}{suffix}");
        let stripped = strip_ansi(&raw);
        prop_assert!(!stripped.contains(&sentinel), "sentinel leaked in strip_ansi: {stripped:?}");
        prop_assert!(!stripped.contains('\x1b'), "raw ESC survived: {stripped:?}");
        prop_assert_eq!(strip_ansi(&stripped), stripped);

        let norm = normalize_terminal_output(&raw);
        prop_assert!(!norm.contains(&sentinel), "sentinel leaked in normalize: {norm:?}");
        prop_assert!(!norm.contains('\x1b'), "raw ESC survived in normalize: {norm:?}");
    }

    // Track 1 Gap #3b: repetitive log template folding protects diagnostics & tail and strictly shrinks.
    #[test]
    fn prop_log_template_folding_protects_diagnostics_and_shrinks(
        repeat_count in 12usize..40usize,
        diag_tag in "[A-Z0-9]{4,8}",
    ) {
        let mut lines = Vec::new();
        for i in 0..repeat_count {
            lines.push(format!("downloading artifact chunk {i} of {repeat_count} from cache"));
        }
        let diag_line = format!("error[E0425]: cannot find value `{diag_tag}` in src/main.rs:42");
        lines.push(diag_line.clone());
        let mut tail = Vec::new();
        for i in 0..15 {
            let t = format!("final summary line {i}");
            tail.push(t.clone());
            lines.push(t);
        }
        let before_u16: usize = lines.iter().map(|l| utf16_len(l)).sum::<usize>() + lines.len();
        let (folded, count) = fold_repetitive_log_templates(lines);
        prop_assert!(folded.iter().any(|l| l == &diag_line), "diagnostic line dropped");
        for t in &tail {
            prop_assert!(folded.iter().any(|l| l == t), "tail line dropped: {t}");
        }
        if count > 0 {
            let after_u16: usize =
                folded.iter().map(|l| utf16_len(l)).sum::<usize>() + folded.len();
            prop_assert!(after_u16 < before_u16, "folding did not shrink output");
        }
    }

    // Track 1 Gap #5: outliners hide fake declarations inside comments/strings/f-strings/YAML scalars.
    #[test]
    fn prop_outliner_comment_and_string_hiding_oracle(
        fake in "[a-z]{5,10}",
        real_name in "[a-z]{5,10}",
    ) {
        prop_assume!(fake != real_name);
        // Rust nested block comments + multiline string
        let rs_src = format!(
            "/* outer /* fn {fake}() {{}} */ still comment */\nconst S: &str = \"\nfn {fake}_str() {{}}\n\";\npub fn {real_name}() -> usize {{ 1 }}\n"
        );
        let rs_syms = extract_symbols("sample.rs", &rs_src);
        let rs_names: HashSet<&str> = rs_syms.iter().map(|s| s.name.as_str()).collect();
        prop_assert!(!rs_names.contains(fake.as_str()));
        prop_assert!(rs_names.contains(real_name.as_str()));
        for s in &rs_syms {
            prop_assert!(s.start_line >= 1 && s.start_line <= s.end_line && s.end_line <= 5);
        }

        // Go non-nested block comments (`/* /* */` closes at first `*/`)
        let go_src = format!(
            "package p\n/* /* func {fake}() */\nfunc {real_name}() int {{ return 1 }}\n"
        );
        let go_syms = extract_symbols("sample.go", &go_src);
        let go_names: HashSet<&str> = go_syms.iter().map(|s| s.name.as_str()).collect();
        prop_assert!(!go_names.contains(fake.as_str()));
        prop_assert!(go_names.contains(real_name.as_str()));

        // Python f-string format spec + real top-level def
        let py_src = format!(
            "x = f\"{{val:{{<10}}\"\n# def {fake}(): pass\ndef {real_name}(a):\n    return a\n"
        );
        let py_syms = extract_symbols("sample.py", &py_src);
        let py_names: HashSet<&str> = py_syms.iter().map(|s| s.name.as_str()).collect();
        prop_assert!(!py_names.contains(fake.as_str()));
        prop_assert!(py_names.contains(real_name.as_str()));

        // YAML quoted colon key starting block scalar
        let yaml_src = format!(
            "\"http://a:b\": |\n  {fake}: 1\n{real_name}: 2\n"
        );
        let yaml_syms = extract_symbols("sample.yaml", &yaml_src);
        let yaml_names: HashSet<&str> = yaml_syms.iter().map(|s| s.name.as_str()).collect();
        prop_assert!(!yaml_names.contains(fake.as_str()));
        prop_assert!(yaml_names.contains(real_name.as_str()));
    }

    // Track 1 Gap #10: tar verbose listing budget & path-safety rejection oracle.
    #[test]
    fn prop_tar_verbose_listing_rejects_unsafe_entries(
        bad_kind in 0u8..5u8,
        seg in "[a-z0-9]{3,10}",
    ) {
        let line = match bad_kind {
            0 => format!("-rw-r--r-- 0 root root 100 2026-01-01 00:00 ../{seg}.txt"),
            1 => format!("-rw-r--r-- 0 root root 100 2026-01-01 00:00 /{seg}.txt"),
            2 => format!("-rw-r--r-- 0 root root 100 2026-01-01 00:00 C:/{seg}.txt"),
            3 => format!("lrwxrwxrwx 0 root root 0 2026-01-01 00:00 {seg} -> /etc/passwd"),
            _ => format!("-rw-r--r-- 0 root root 300000000 2026-01-01 00:00 {seg}.bin"),
        };
        prop_assert!(
            validate_tar_verbose_listing_budget(&line).is_err(),
            "unsafe tar listing unexpectedly accepted: {line}"
        );
    }

    // Track 1 Gap #4: fused vs solo batch_search parity & negated glob complement oracle.
    #[test]
    fn prop_fused_vs_solo_batch_search_and_negated_glob_parity(
        needle_a in "[A-Z]{4,7}",
        needle_b in "[A-Z]{4,7}",
        use_crlf in prop::bool::ANY,
    ) {
        prop_assume!(needle_a != needle_b);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let tmp = tempfile::tempdir().map_err(|e| TestCaseError::fail(e.to_string()))?;
        let eol = if use_crlf { "\r\n" } else { "\n" };
        fs::write(
            tmp.path().join("alpha.rs"),
            format!("pub const A: &str = \"{needle_a}\";{eol}"),
        )
        .map_err(|e| TestCaseError::fail(e.to_string()))?;
        fs::write(
            tmp.path().join("beta.ts"),
            format!("export const B = \"{needle_b}\";{eol}export const A2 = \"{needle_a}\";{eol}"),
        )
        .map_err(|e| TestCaseError::fail(e.to_string()))?;

        let cwd = tmp.path().to_string_lossy().into_owned();
        let fused_args = make_args(json!({
            "cwd": cwd,
            "queries": [
                {"type": "text", "pattern": needle_a, "outputMode": "files_with_matches"},
                {"type": "text", "pattern": needle_b, "outputMode": "files_with_matches"}
            ]
        }))
        .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let solo_a_args = make_args(json!({
            "cwd": cwd,
            "queries": [{"type": "text", "pattern": needle_a, "outputMode": "files_with_matches"}]
        }))
        .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let neg_glob_args = make_args(json!({
            "cwd": cwd,
            "queries": [{"type": "text", "pattern": needle_a, "glob": "!*.ts", "outputMode": "files_with_matches"}]
        }))
        .map_err(|e| TestCaseError::fail(e.to_string()))?;

        let (fused, solo_a, neg) = rt.block_on(async {
            (
                run_batch_search(&fused_args, tmp.path()).await,
                run_batch_search(&solo_a_args, tmp.path()).await,
                run_batch_search(&neg_glob_args, tmp.path()).await,
            )
        });
        prop_assert!(!fused.is_error && !solo_a.is_error && !neg.is_error);
        prop_assert!(fused.text.contains("alpha.rs") && fused.text.contains("beta.ts"));
        prop_assert!(solo_a.text.contains("alpha.rs") && solo_a.text.contains("beta.ts"));
        prop_assert!(neg.text.contains("alpha.rs") && !neg.text.contains("beta.ts"));
    }
}

async fn send_json(w: &mut tokio::io::DuplexStream, v: &Value) {
    let mut s = serde_json::to_string(v).unwrap_or_default();
    s.push('\n');
    let _ = w.write_all(s.as_bytes()).await;
    let _ = w.flush().await;
}

// R1: roots/list callback completes before waiting tool executes, and list_changed refreshes stale in-flight roots.
#[tokio::test]
async fn r1_roots_callback_order_and_list_changed_refresh() -> TestRes {
    let observed_roots = Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
    let latest_root = Arc::new(std::sync::Mutex::new(String::new()));

    let latest_for_cb = Arc::clone(&latest_root);
    let observed_for_tool = Arc::clone(&observed_roots);
    let latest_for_tool = Arc::clone(&latest_root);

    let server = McpStdioServer::new(McpServerOptions {
        name: "test-r1".to_owned(),
        version: "0.1.0".to_owned(),
        roots_timeout_ms: Some(2_000),
        on_workspace_roots: Some(Arc::new(move |roots: Vec<String>| {
            if let Ok(mut g) = latest_for_cb.lock() {
                *g = roots.first().cloned().unwrap_or_default();
            }
        })),
        ..McpServerOptions::default()
    });
    server.register_tool(
        McpToolDefinitionProvider::Static(McpToolDefinition {
            name: "echo_root".to_owned(),
            description: "echo root".to_owned(),
            input_schema: Map::new(),
            annotations: None,
            meta: None,
        }),
        Arc::new(move |_args| {
            let obs = Arc::clone(&observed_for_tool);
            let lr = Arc::clone(&latest_for_tool);
            Box::pin(async move {
                let cur = lr.lock().map_or_default(|g| g.clone());
                if let Ok(mut o) = obs.lock() {
                    o.push(vec![cur.clone()]);
                }
                Ok(McpToolResult {
                    text: cur,
                    is_error: false,
                })
            })
        }),
    );

    let (client_read, server_write) = tokio::io::duplex(64 * 1024);
    let (server_read, mut client_write) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move { server.listen(server_read, server_write).await });

    let mut lines = BufReader::new(client_read).lines();

    send_json(
        &mut client_write,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{"roots":{"listChanged":true}}}}),
    )
    .await;
    let _ = lines.next_line().await?;

    // Trigger call 1 -> server emits roots/list seq=1.
    send_json(
        &mut client_write,
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo_root","arguments":{}}}),
    )
    .await;
    let req1_line = lines.next_line().await?.ok_or("missing roots/list 1")?;
    let req1: Value = serde_json::from_str(&req1_line)?;
    assert_eq!(req1["method"], "roots/list");
    let roots_id_1 = req1["id"].as_str().ok_or("roots id 1")?.to_owned();

    // Before replying to seq=1, emit list_changed + call 2 -> server MUST emit a fresh roots/list seq=2.
    send_json(
        &mut client_write,
        &json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed"}),
    )
    .await;
    send_json(
        &mut client_write,
        &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"echo_root","arguments":{}}}),
    )
    .await;
    let req2_line = lines.next_line().await?.ok_or("missing roots/list 2")?;
    let req2: Value = serde_json::from_str(&req2_line)?;
    assert_eq!(req2["method"], "roots/list");
    let roots_id_2 = req2["id"].as_str().ok_or("roots id 2")?.to_owned();
    assert_ne!(roots_id_1, roots_id_2);

    #[cfg(windows)]
    let (old_uri, old_expected, new_uri, new_expected) =
        ("file:///C:/old", "C:\\old", "file:///C:/new", "C:\\new");
    #[cfg(not(windows))]
    let (old_uri, old_expected, new_uri, new_expected) =
        ("file:///old", "/old", "file:///new", "/new");

    // Reply to seq=1 with old root, then seq=2 with new root.
    send_json(
        &mut client_write,
        &json!({"jsonrpc":"2.0","id":roots_id_1,"result":{"roots":[{"uri":old_uri}]}}),
    )
    .await;
    let resp1_line = lines.next_line().await?.ok_or("missing tool resp 1")?;
    let resp1: Value = serde_json::from_str(&resp1_line)?;
    assert_eq!(resp1["id"], 2);
    assert_eq!(resp1["result"]["content"][0]["text"], old_expected);

    send_json(
        &mut client_write,
        &json!({"jsonrpc":"2.0","id":roots_id_2,"result":{"roots":[{"uri":new_uri}]}}),
    )
    .await;
    let resp2_line = lines.next_line().await?.ok_or("missing tool resp 2")?;
    let resp2: Value = serde_json::from_str(&resp2_line)?;
    assert_eq!(resp2["id"], 3);
    assert_eq!(resp2["result"]["content"][0]["text"], new_expected);

    drop(client_write);
    let _ = server_task.await;
    Ok(())
}

// R2: same-batch notifications/cancelled must prevent the tool call from executing.
#[tokio::test]
async fn r2_same_batch_cancel_prevents_execution() -> TestRes {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);
    let server = McpStdioServer::new(McpServerOptions {
        name: "test-r2".to_owned(),
        version: "0.1.0".to_owned(),
        ..McpServerOptions::default()
    });
    server.register_tool(
        McpToolDefinitionProvider::Static(McpToolDefinition {
            name: "count_me".to_owned(),
            description: "counts calls".to_owned(),
            input_schema: Map::new(),
            annotations: None,
            meta: None,
        }),
        Arc::new(move |_args| {
            let c = Arc::clone(&calls_cb);
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(McpToolResult {
                    text: "ran".to_owned(),
                    is_error: false,
                })
            })
        }),
    );

    let batch = json!([
        {"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"count_me","arguments":{}}},
        {"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":42}}
    ]);
    let mut input = serde_json::to_string(&batch)?;
    input.push('\n');
    let mut out = Vec::new();
    server.listen(input.as_bytes(), &mut out).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    Ok(())
}

// R3: batch_search(type: "related") must block symlinks escaping workspace cwd.
#[cfg(unix)]
#[tokio::test]
async fn r3_related_blocks_symlink_escaping_cwd() -> TestRes {
    let outer = tempfile::tempdir()?;
    let ws = outer.path().join("ws");
    fs::create_dir_all(&ws)?;
    let secret = outer.path().join("secret.ts");
    fs::write(&secret, "import './other';\nexport const SECRET = 1;\n")?;
    std::os::unix::fs::symlink(&secret, ws.join("escape.ts"))?;

    let args = make_args(json!({
        "cwd": ws.to_string_lossy(),
        "queries": [{"type": "related", "pattern": "escape.ts"}]
    }))?;
    let res = run_batch_search(&args, &ws).await;
    assert!(
        res.text.contains("must be inside cwd"),
        "expected containment rejection, got: {}",
        res.text
    );
    Ok(())
}

// R9: empty static sections + git repo preserves `[agy-fast startup snapshot]` header first.
#[tokio::test]
async fn r9_snapshot_extreme_budgets_and_empty_static_header() -> TestRes {
    let tmp = tempfile::tempdir()?;
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(tmp.path())
        .status_busy_retry()?;
    assert!(status.success());

    for budget in [0usize, 64, 512, 1500, usize::MAX / 2, usize::MAX] {
        let opts = SnapshotOptions {
            max_chars: Some(budget),
            max_bytes: Some(budget),
            ..SnapshotOptions::default()
        };
        let snap = build_workspace_snapshot_with_options(tmp.path(), &opts)
            .await
            .unwrap_or_default();
        if budget > 0 && budget <= 1500 {
            assert!(snap.len() <= budget, "budget={budget}, len={}", snap.len());
        }
        if budget >= 128 && !snap.is_empty() {
            assert!(
                snap.starts_with("[agy-fast startup snapshot] Workspace:"),
                "missing leading header for budget={budget}: {snap:?}"
            );
        }
    }
    Ok(())
}

// R10: trigram index recycles IDs across heavy edit churn past FILE_INDEX_MAX_FILES.
#[test]
fn r10_trigram_index_recycles_ids_under_churn() -> TestRes {
    let mut idx = WorkspaceTrigramIndex::default();
    let needle = "UNIQUE_REUSE_TOKEN";
    let body = format!("pub const X: &str = \"{needle}\";\n");
    let q_tris = extract_literal_query_trigrams(needle, true).ok_or("missing query trigrams")?;
    let file_tris = extract_unique_trigrams(body.as_bytes());

    let cycles = FILE_INDEX_MAX_FILES + 500;
    for i in 0..cycles {
        let path = format!("src/f{}.rs", i % 4);
        idx.upsert_file(path.clone(), file_tris.clone());
        idx.invalidate_path(&path);
    }
    idx.upsert_file("src/final.rs".to_owned(), file_tris);
    assert!(idx.contains_path("src/final.rs"));
    assert!(idx.candidate_paths(&q_tris).contains("src/final.rs"));
    Ok(())
}

// R11: skeleton cache invalidates immediately on rapid same-size content rewrite.
#[test]
fn r11_skeleton_cache_invalidates_on_same_size_write() -> TestRes {
    clear_workspace_caches();
    let tmp = tempfile::tempdir()?;
    let file = tmp.path().join("mod.rs");
    fs::write(&file, "pub fn alpha_one() -> i32 { 1 }\n")?;

    let args = make_args(json!({
        "cwd": tmp.path().to_string_lossy(),
        "paths": ["mod.rs"],
        "mode": "skeleton"
    }))?;
    let r1 = run_quick_outline(&args, tmp.path());
    assert!(!r1.is_error && r1.text.contains("alpha_one"));

    // Overwrite with identical byte length.
    fs::write(&file, "pub fn bravo_two() -> i32 { 2 }\n")?;
    let r2 = run_quick_outline(&args, tmp.path());
    assert!(
        !r2.is_error && r2.text.contains("bravo_two") && !r2.text.contains("alpha_one"),
        "stale skeleton cache returned old symbol: {}",
        r2.text
    );
    Ok(())
}

// R13: read-only git validator accepts `--merged --all` and `--no-merged --list`.
#[test]
fn r13_git_readonly_allows_optional_commit_filter_flags() {
    assert!(validate_readonly_git_args("branch --merged --all").is_ok());
    assert!(validate_readonly_git_args("branch --no-merged --remotes").is_ok());
    assert!(validate_readonly_git_args("tag --no-merged --list").is_ok());
    assert!(validate_readonly_git_args("tag --merged --list").is_ok());
    // Mandatory commit-value flags must still require a non-flag commit ref.
    assert!(validate_readonly_git_args("branch --contains --all").is_err());
    assert!(validate_readonly_git_args("tag --points-at --list").is_err());
}

#[test]
fn s1_non_native_update_fails_closed_when_checksums_missing()
-> Result<(), Box<dyn std::error::Error>> {
    use agy_fast::phase2::updater::{
        EnvMap, HttpClient, HttpResponse, UpdateChannel, UpdateRunOptions, UpdateRunStatus,
        run_plugin_update,
    };

    struct MockReleaseHttp;
    impl HttpClient for MockReleaseHttp {
        fn get(
            &self,
            url: &str,
            _headers: &[(&str, &str)],
            _timeout_ms: u64,
        ) -> Result<HttpResponse, String> {
            if url == "https://api.github.com/repos/PyModel/agy-fast-rs/releases/latest" {
                Ok(HttpResponse {
                    status: 200,
                    body: r#"{"tag_name":"v0.9.9","html_url":"https://github.com/PyModel/agy-fast-rs/releases/tag/v0.9.9"}"#.to_string(),
                })
            } else {
                Ok(HttpResponse {
                    status: 404,
                    body: String::new(),
                })
            }
        }
    }

    let tmp = tempfile::tempdir()?;
    let plugin_dir = tmp.path().join("plugin");
    fs::create_dir_all(plugin_dir.join("rules"))?;
    fs::write(
        plugin_dir.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.1.0"}"#,
    )?;
    fs::write(
        plugin_dir.join("mcp_config.json"),
        r#"{"mcpServers":{"fast":{"command":"/usr/bin/non-native-server","args":[]}}}"#,
    )?;
    fs::write(plugin_dir.join("hooks.json"), r#"{"hooks":{}}"#)?;

    let mut env = EnvMap::new();
    env.insert(
        "AGY_FAST_CACHE_DIR".to_string(),
        tmp.path().join("cache").to_string_lossy().into_owned(),
    );
    env.insert(
        "HOME".to_string(),
        tmp.path().to_string_lossy().into_owned(),
    );
    let client = MockReleaseHttp;
    let res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin_dir.clone(),
        check_only: false,
        force: true,
        background: false,
        is_custom_target: false,
        is_project: false,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs".to_string()),
        timeout_ms: Some(15_000),
        env: Some(&env),
        http_client: Some(&client),
        checksums_text: None,
    });
    assert_eq!(
        res.status,
        UpdateRunStatus::Error,
        "expected fail-closed: {res:?}"
    );
    assert!(
        res.message
            .contains("Refusing to update non-native plugin directory")
            || res
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Refusing to update non-native plugin directory")),
        "unexpected error: {res:?}"
    );
    assert!(fs::read_to_string(plugin_dir.join("plugin.json"))?.contains("\"0.1.0\""));

    // Native plugin directory also fails closed when release checksums are missing/mismatched.
    let native_dir = tmp.path().join("native-plugin");
    fs::create_dir_all(native_dir.join("bin"))?;
    fs::create_dir_all(native_dir.join("rules"))?;
    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    fs::write(native_dir.join("bin").join(bin_name), b"fake-binary")?;
    fs::write(
        native_dir.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.1.0"}"#,
    )?;
    fs::write(
        native_dir.join("mcp_config.json"),
        r#"{"mcpServers":{"fast":{"command":"agy-fast-mcp","args":[]}}}"#,
    )?;
    fs::write(native_dir.join("hooks.json"), r#"{"hooks":{}}"#)?;
    let native_res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: native_dir.clone(),
        check_only: false,
        force: true,
        background: false,
        is_custom_target: false,
        is_project: false,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs".to_string()),
        timeout_ms: Some(15_000),
        env: Some(&env),
        http_client: Some(&client),
        checksums_text: None,
    });
    assert_eq!(
        native_res.status,
        UpdateRunStatus::Error,
        "native update without checksums must fail closed: {native_res:?}"
    );
    assert!(fs::read_to_string(native_dir.join("plugin.json"))?.contains("\"0.1.0\""));
    Ok(())
}

#[cfg(unix)]
#[test]
fn s1_updater_lock_releases_under_concurrent_child_spawn() -> Result<(), Box<dyn std::error::Error>>
{
    use agy_fast::phase2::updater::{
        EnvMap, HttpClient, HttpResponse, UpdateChannel, UpdateRunOptions, UpdateRunStatus,
        run_plugin_update,
    };

    struct MockReleaseHttp;
    impl HttpClient for MockReleaseHttp {
        fn get(
            &self,
            url: &str,
            _headers: &[(&str, &str)],
            _timeout_ms: u64,
        ) -> Result<HttpResponse, String> {
            if url == "https://api.github.com/repos/PyModel/agy-fast-rs/releases/latest" {
                Ok(HttpResponse {
                    status: 200,
                    body: r#"{"tag_name":"v0.9.9","html_url":"https://github.com/PyModel/agy-fast-rs/releases/tag/v0.9.9"}"#.to_string(),
                })
            } else {
                Ok(HttpResponse {
                    status: 404,
                    body: String::new(),
                })
            }
        }
    }

    let tmp = tempfile::tempdir()?;
    let plugin_dir = tmp.path().join("plugin");
    fs::create_dir_all(plugin_dir.join("rules"))?;
    fs::write(
        plugin_dir.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.1.0"}"#,
    )?;
    fs::write(
        plugin_dir.join("mcp_config.json"),
        r#"{"mcpServers":{"fast":{"command":"/usr/bin/non-native-server","args":[]}}}"#,
    )?;
    fs::write(plugin_dir.join("hooks.json"), r#"{"hooks":{}}"#)?;

    let mut env = EnvMap::new();
    env.insert(
        "AGY_FAST_CACHE_DIR".to_string(),
        tmp.path().join("cache").to_string_lossy().into_owned(),
    );
    env.insert(
        "HOME".to_string(),
        tmp.path().to_string_lossy().into_owned(),
    );

    let cwd = tmp.path().to_path_buf();
    let spawner = std::thread::spawn(move || -> bool {
        (0..20).all(|_| {
            std::process::Command::new("/bin/sh")
                .args(["-c", ":"])
                .current_dir(&cwd)
                .status_busy_retry()
                .is_ok_and(|s| s.success())
        })
    });

    let client = MockReleaseHttp;
    for i in 0..10 {
        let res = run_plugin_update(&UpdateRunOptions {
            plugin_dir: plugin_dir.clone(),
            check_only: false,
            force: true,
            background: false,
            is_custom_target: false,
            is_project: false,
            channel: Some(UpdateChannel::Release),
            repo_url: Some("https://github.com/PyModel/agy-fast-rs".to_string()),
            timeout_ms: Some(15_000),
            env: Some(&env),
            http_client: Some(&client),
            checksums_text: None,
        });
        assert_eq!(
            res.status,
            UpdateRunStatus::Error,
            "iteration {i} must not hit SkippedLocked: {res:?}"
        );
    }

    assert!(spawner.join().is_ok_and(|ok| ok));
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Windows `.cmd` shim rendering and `encode_powershell_command` round-trip
    /// safely across spaces, parentheses, `%`, `&`, `^`, `!`, single quotes, and Unicode.
    #[test]
    fn prop_windows_cmd_quoting_roundtrip(
        dir_seg in "[A-Za-z0-9 _()!^&'%+-]{1,18}",
        file_stem in "[A-Za-z0-9 _()!^&'%+-]{1,16}",
        invoke_installer in any::<bool>(),
        ps_body in "[A-Za-z0-9 _()$'\"!@#%^&*+=/\\\\:-]{1,64}",
    ) {
        use agy_fast::phase2::installer::shims::{
            extract_windows_shim_target, render_windows_cmd_shim,
        };
        use agy_fast::utils::exec_utils::windows::{
            build_windows_cmd_batch_script, encode_powershell_command,
        };
        use base64::Engine as _;

        let raw_path = format!("C:\\Users\\{dir_seg}\\{file_stem}.exe");
        let path = std::path::Path::new(&raw_path);

        let cmd_txt = render_windows_cmd_shim(path, invoke_installer)
            .map_err(|e| TestCaseError::fail(format!("cmd shim failed: {e}")))?;
        let extracted_cmd = extract_windows_shim_target(&cmd_txt)
            .ok_or_else(|| TestCaseError::fail(format!("cmd target extract failed:\n{cmd_txt}")))?;
        prop_assert_eq!(extracted_cmd.to_string_lossy(), raw_path.as_str());

        // Base64 UTF-16LE PowerShell command encoding round-trips losslessly.
        let encoded = encode_powershell_command(&ps_body);
        let decoded_bytes = base64::engine::general_purpose::STANDARD
            .decode(&encoded)
            .map_err(|e| TestCaseError::fail(format!("b64 decode failed: {e}")))?;
        prop_assert_eq!(decoded_bytes.len() % 2, 0);
        let utf16: Vec<u16> = decoded_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        let roundtripped = String::from_utf16(&utf16)
            .map_err(|e| TestCaseError::fail(format!("utf16 decode failed: {e}")))?;
        prop_assert_eq!(roundtripped, ps_body);

        // Batch script generator always starts with @echo off and contains no NUL bytes.
        let batch = build_windows_cmd_batch_script(
            &format!("echo {dir_seg}\necho {file_stem}"),
            None,
        );
        prop_assert!(batch.starts_with("@echo off"));
        prop_assert!(!batch.contains('\0'));
    }

    /// Bin shim install/uninstall state machine preserves foreign user files and cleans
    /// only shims owned by the target plugin directory.
    #[test]
    fn prop_bin_shim_ownership_isolation(
        foreign_body in "[A-Za-z0-9 _\n-]{4,40}",
        keep_foreign_main in any::<bool>(),
    ) {
        use agy_fast::phase2::installer::shims::{
            has_owned_bin_shims, remove_bin_shims, sync_bin_shims,
        };

        let tmp = tempfile::tempdir()
            .map_err(|e| TestCaseError::fail(format!("tempdir failed: {e}")))?;
        let plugin_dir = tmp.path().join("plugin");
        let shim_dir = tmp.path().join("bin");
        fs::create_dir_all(plugin_dir.join("bin"))
            .map_err(|e| TestCaseError::fail(format!("mkdir plugin/bin failed: {e}")))?;
        fs::create_dir_all(&shim_dir)
            .map_err(|e| TestCaseError::fail(format!("mkdir bin failed: {e}")))?;

        let bin_name = if cfg!(windows) {
            "agy-fast-mcp.exe"
        } else {
            "agy-fast-mcp"
        };
        let target_bin = plugin_dir.join("bin").join(bin_name);
        fs::write(&target_bin, b"#!/bin/sh\necho managed\n")
            .map_err(|e| TestCaseError::fail(format!("write target bin failed: {e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target_bin, fs::Permissions::from_mode(0o755))
                .map_err(|e| TestCaseError::fail(format!("chmod failed: {e}")))?;
        }

        let foreign_name = if cfg!(windows) {
            "agy-fast.cmd"
        } else {
            "agy-fast"
        };
        let foreign_path = shim_dir.join(foreign_name);
        if keep_foreign_main {
            fs::write(&foreign_path, &foreign_body)
                .map_err(|e| TestCaseError::fail(format!("write foreign failed: {e}")))?;
        }

        let shim_dir_str = shim_dir.to_string_lossy().into_owned();
        let sync_res = sync_bin_shims(&plugin_dir, &shim_dir, true);
        if keep_foreign_main {
            // Foreign user file must NEVER be overwritten or deleted!
            prop_assert_eq!(
                fs::read_to_string(&foreign_path).unwrap_or_default(),
                foreign_body.as_str()
            );
            let _ = remove_bin_shims(&plugin_dir, &shim_dir_str, true);
            prop_assert_eq!(
                fs::read_to_string(&foreign_path).unwrap_or_default(),
                foreign_body.as_str()
            );
        } else {
            prop_assert!(sync_res.is_ok(), "sync_bin_shims failed: {:?}", sync_res);
            prop_assert!(has_owned_bin_shims(&plugin_dir, &shim_dir_str));
            let removed = remove_bin_shims(&plugin_dir, &shim_dir_str, true)
                .map_err(|e| TestCaseError::fail(format!("remove_bin_shims failed: {e}")))?;
            prop_assert!(!removed.is_empty());
            prop_assert!(!has_owned_bin_shims(&plugin_dir, &shim_dir_str));
        }
    }
}
