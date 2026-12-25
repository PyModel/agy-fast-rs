//! Regression tests for defects observed during live Antigravity Desktop + `agy-fast` sessions.

#![forbid(unsafe_code)]

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agy_fast::runtime::mcp_server_core::{AgyFastServerOptions, create_agy_fast_server};
use agy_fast::tools::batch_search::run_batch_search;
use agy_fast::tools::read_slices::run_quick_outline;
use agy_fast::utils::snapshot::format_rule_limit_notice_with_limit;
use agy_fast::utils::telemetry::{HOOK_ATTRIBUTION_TOOL, TelemetryEvent, hash_workspace};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");
const MAX_REPLY_BYTES: usize = 9_600;

fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        Ok(tmp.path().to_path_buf())
    } else {
        fs::canonicalize(tmp.path())
    }
}

fn agy_hook_cmd(home: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", if cfg!(windows) { "" } else { "/usr/bin:/bin" })
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY", "1");
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_CACHE_DIR",
        "AGY_FAST_TELEMETRY_DIR",
        "AGY_FAST_ROUTING_REMINDERS",
        "AGY_FAST_INVOKED_AS",
        "ANTIGRAVITY_LS_VERSION",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn post_hook(home: &Path, payload: &Value) -> TestResult {
    let mut child = agy_hook_cmd(home)
        .arg("routing-hook")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut pipe) = child.stdin.take() {
        pipe.write_all(payload.to_string().as_bytes())?;
    }
    let out = child.wait_with_output()?;
    assert!(out.status.success(), "routing-hook exited {:?}", out.status);
    Ok(())
}

/// F2: An overflowing sibling query must not starve smaller queries in the same `batch_search`
/// down to `0 of N matches shown with text`.
#[tokio::test]
async fn f2_overflowing_query_does_not_starve_small_sibling_queries() -> TestResult {
    let tmp = tempfile::tempdir()?;
    // Create a large corpus for the noisy query (hundreds of matches across long paths so its
    // complete_size alone exceeds the 9,600-byte reply cap, forcing truncation and spill).
    for i in 0..220usize {
        let dir = tmp
            .path()
            .join(format!("packages/module_{i:03}/nested/handlers"));
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join(format!("service_handler_impl_{i:03}.ts")),
            format!(
                "export function handle_{i}() {{ return NOISY_TOKEN_{i} + \"{}\"; }}\n\
                 export function handle_{i}_b() {{ return NOISY_TOKEN_{i}_b; }}\n",
                "x".repeat(80)
            ),
        )?;
    }

    // Medium query (20 matches) and small query (6 matches) that should keep real match text.
    let mut medium_src = String::new();
    for i in 1..=20usize {
        writeln!(
            medium_src,
            "export const medium_entry_{i} = MEDIUM_NEEDLE({i});"
        )?;
    }
    fs::write(tmp.path().join("medium.ts"), medium_src)?;

    let mut small_src = String::new();
    for i in 1..=6usize {
        writeln!(small_src, "export const auth_flag_{i} = SMALL_NEEDLE({i});")?;
    }
    fs::write(tmp.path().join("small.ts"), small_src)?;

    let args = json!({
        "cwd": tmp.path(),
        "queries": [
            { "type": "text", "pattern": "NOISY_TOKEN_" },
            { "type": "text", "pattern": "MEDIUM_NEEDLE" },
            { "type": "text", "pattern": "SMALL_NEEDLE" }
        ]
    });
    let res = run_batch_search(args.as_object().ok_or("args")?, tmp.path()).await;
    assert!(!res.is_error, "{}", res.text);
    assert!(
        res.text.len() <= MAX_REPLY_BYTES,
        "reply exceeded 9600B: {}",
        res.text.len()
    );

    // The small query must retain all 6 match text lines and never starve to `0 of 6`.
    assert!(
        !res.text.contains("0 of 6 matches shown with text"),
        "small query was starved:\n{}",
        res.text
    );
    for i in 1..=6usize {
        assert!(
            res.text.contains(&format!("SMALL_NEEDLE({i})")),
            "missing small match text {i}:\n{}",
            res.text
        );
    }

    // The medium query must also retain match text lines rather than starving to 0 text matches.
    assert!(
        !res.text.contains("0 of 20 matches shown with text"),
        "medium query was starved:\n{}",
        res.text
    );
    assert!(
        res.text.contains("MEDIUM_NEEDLE(1)"),
        "medium query lost its text snippets:\n{}",
        res.text
    );
    Ok(())
}

/// F3: `./*.{ts,tsx}` and `.\*.ts` match top-level files only (without descending into subdirs),
/// bare `*.ts` stays recursive, regex syntax in glob returns an actionable hint, and the tool
/// schema documents `./*=top-level`.
#[tokio::test]
async fn f3_glob_top_level_prefix_windows_sep_regex_hint_and_schema() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let src = tmp.path().join("apps/auth-api/src");
    let nested = src.join("routes/v1/deep");
    fs::create_dir_all(&nested)?;
    fs::write(src.join("index.ts"), "export const root = 1;\n")?;
    fs::write(src.join("app.tsx"), "export const app = 2;\n")?;
    fs::write(src.join("notes.md"), "# notes\n")?;
    fs::write(nested.join("nested.ts"), "export const deep = 3;\n")?;

    let args = json!({
        "cwd": tmp.path(),
        "queries": [
            { "type": "glob", "path": "apps/auth-api/src", "pattern": "./*.{ts,tsx}" },
            { "type": "glob", "path": "apps/auth-api/src", "pattern": ".\\*.ts" },
            { "type": "glob", "path": "apps/auth-api/src", "pattern": "*.ts" },
            { "type": "glob", "path": "apps/auth-api/src", "pattern": "^[^/]+\\.(ts|tsx)$" },
            { "type": "glob", "path": "apps/auth-api/src", "pattern": "*.ts|*.tsx" }
        ]
    });
    let res = run_batch_search(args.as_object().ok_or("args")?, tmp.path()).await;
    assert!(!res.is_error, "{}", res.text);

    let sections: Vec<&str> = res.text.split("## Query ").skip(1).collect();
    assert_eq!(sections.len(), 5, "{}", res.text);

    // Query 1: `./*.{ts,tsx}` matches only top-level index.ts and app.tsx.
    let q1 = sections.first().copied().unwrap_or("");
    assert!(q1.contains("apps/auth-api/src/index.ts"), "{q1}");
    assert!(q1.contains("apps/auth-api/src/app.tsx"), "{q1}");
    assert!(
        !q1.contains("nested.ts"),
        "top-level glob leaked nested file: {q1}"
    );

    // Query 2: Windows `.\*.ts` matches only top-level index.ts (not nested.ts).
    let q2 = sections.get(1).copied().unwrap_or("");
    assert!(q2.contains("apps/auth-api/src/index.ts"), "{q2}");
    assert!(
        !q2.contains("nested.ts"),
        "Windows .\\*.ts leaked nested file: {q2}"
    );

    // Query 3: bare `*.ts` remains recursive (backward compatibility).
    let q3 = sections.get(2).copied().unwrap_or("");
    assert!(q3.contains("apps/auth-api/src/index.ts"), "{q3}");
    assert!(
        q3.contains("apps/auth-api/src/routes/v1/deep/nested.ts"),
        "{q3}"
    );

    // Query 4: regex syntax `^[^/]+\.(ts|tsx)$` returns actionable glob + ./pattern hint.
    let q4 = sections.get(3).copied().unwrap_or("");
    assert!(
        q4.contains("./pattern for top-level only") && q4.contains("not regex syntax"),
        "missing regex glob hint: {q4}"
    );

    // Query 5: simple `*.ts|*.tsx` alternation still auto-expands.
    let q5 = sections.get(4).copied().unwrap_or("");
    assert!(q5.contains("auto-expanded regex '|'"), "{q5}");
    assert!(q5.contains("apps/auth-api/src/app.tsx"), "{q5}");

    // Tool schema description returned by `tools/list` documents top-level syntax.
    let server = create_agy_fast_server(AgyFastServerOptions::default())?;
    let list_req = format!(
        "{}\n",
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })
    );
    let mut out = Vec::new();
    server.listen(list_req.as_bytes(), &mut out).await;
    let resp: Value = serde_json::from_slice(&out)?;
    let desc = resp
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .and_then(|tools| {
            tools
                .iter()
                .find(|t| t.get("name").and_then(Value::as_str) == Some("batch_search"))
        })
        .and_then(|t| t.get("description"))
        .and_then(Value::as_str)
        .ok_or("batch_search description missing from tools/list")?;
    assert!(
        desc.contains("./*=top-level"),
        "batch_search schema description missing ./*=top-level: {desc}"
    );
    Ok(())
}

/// F3 follow-up: `looks_like_regex_glob_pattern` must not false-positive on valid `.*` filename
/// globs or Windows backslash segments (`\src`, `\docs`, `\web`, `\build`, `.\.env`), while
/// still hinting on unambiguous regex escapes like `foo\d+\.ts`.
#[tokio::test]
async fn f3_glob_does_not_false_positive_on_star_ext_or_windows_paths() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let src = tmp.path().join("src");
    let web = tmp.path().join("apps/web");
    fs::create_dir_all(&src)?;
    fs::create_dir_all(&web)?;
    fs::write(src.join("index.ts"), "export const i = 1;\n")?;
    fs::write(src.join("app.tsx"), "export const a = 2;\n")?;
    fs::write(web.join("page.ts"), "export const p = 3;\n")?;
    fs::write(web.join("view.tsx"), "export const v = 4;\n")?;
    fs::write(tmp.path().join(".env"), "KEY=1\n")?;
    fs::write(tmp.path().join(".gitignore"), "node_modules/\n")?;

    let args = json!({
        "cwd": tmp.path(),
        "queries": [
            { "type": "glob", "path": "src", "pattern": "index.*|app.*" },
            { "type": "glob", "path": "src", "pattern": "missing.*" },
            { "type": "glob", "pattern": ".\\src\\*.ts|.\\src\\*.tsx" },
            { "type": "glob", "pattern": "apps\\web\\*.ts|apps\\web\\*.tsx" },
            { "type": "glob", "pattern": ".\\.env|.\\.gitignore" },
            { "type": "glob", "pattern": ".\\.github/workflows/*.yml" },
            { "type": "glob", "path": "src", "pattern": "foo\\d+\\.ts" }
        ]
    });
    let res = run_batch_search(args.as_object().ok_or("args")?, tmp.path()).await;
    assert!(!res.is_error, "{}", res.text);

    let sections: Vec<&str> = res.text.split("## Query ").skip(1).collect();
    assert_eq!(sections.len(), 7, "{}", res.text);

    // 1. `index.*|app.*` expands `|` and matches both files.
    let q1 = sections.first().copied().unwrap_or("");
    assert!(
        q1.contains("src/index.ts") && q1.contains("src/app.tsx"),
        "{q1}"
    );
    assert!(!q1.contains("not regex syntax"), "{q1}");

    // 2. Valid 0-match `missing.*` returns plain `(no files matched)` without regex hint.
    let q2 = sections.get(1).copied().unwrap_or("");
    assert!(q2.contains("(no files matched)"), "{q2}");
    assert!(!q2.contains("not regex syntax"), "{q2}");

    // 3. Windows `.\src\*.ts|.\src\*.tsx` is NOT mistaken for `\s` regex shorthand.
    let q3 = sections.get(2).copied().unwrap_or("");
    assert!(
        q3.contains("src/index.ts") && q3.contains("src/app.tsx"),
        "{q3}"
    );
    assert!(!q3.contains("not regex syntax"), "{q3}");

    // 4. Windows `apps\web\*.ts|apps\web\*.tsx` is NOT mistaken for `\w` regex shorthand.
    let q4 = sections.get(3).copied().unwrap_or("");
    assert!(
        q4.contains("apps/web/page.ts") && q4.contains("apps/web/view.tsx"),
        "{q4}"
    );
    assert!(!q4.contains("not regex syntax"), "{q4}");

    // 5. Windows dotfiles `.\.env|.\.gitignore` is NOT mistaken for regex `\.`.
    let q5 = sections.get(4).copied().unwrap_or("");
    assert!(q5.contains(".env") && q5.contains(".gitignore"), "{q5}");
    assert!(!q5.contains("not regex syntax"), "{q5}");

    // 6. Mixed-separator dotdir glob returns plain `(no files matched)`, not regex hint.
    let q6 = sections.get(5).copied().unwrap_or("");
    assert!(q6.contains("(no files matched)"), "{q6}");
    assert!(!q6.contains("not regex syntax"), "{q6}");

    // 7. Real regex `foo\d+\.ts` still emits the actionable regex hint.
    let q7 = sections.get(6).copied().unwrap_or("");
    assert!(q7.contains("not regex syntax"), "{q7}");
    Ok(())
}

/// F4: `routing-hook` hashes the tool call's effective target `cwd` (from MCP `Arguments.cwd`,
/// direct `mcp_agy-fast_*` `args.cwd`, or `--cli` `cd` / `env -C` / `--cwd`) so
/// `hook-attributions.jsonl` matches `events.jsonl` for cross-workspace calls.
#[test]
fn f4_routing_hook_hashes_effective_tool_cwd_for_mcp_and_cli() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws_session = home.join("workspace_session");
    let ws_target = ws_session.join("target_repo");
    let ws_nested = ws_target.join("nested_pkg");
    fs::create_dir_all(&ws_nested)?;

    let conv = "c0ffee00-0000-4000-8000-0000000000f4";
    let base_payload = |tool_call: Value| {
        json!({
            "hookEventName": "PostToolUse",
            "conversationId": conv,
            "cwd": ws_session.to_string_lossy(),
            "modelName": "gemini-4-neon-xhigh",
            "toolCall": tool_call,
        })
    };

    // 1. `call_mcp_tool` with object `Arguments.cwd` pointing to `ws_target`.
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c1",
            "name": "call_mcp_tool",
            "args": {
                "ServerName": "agy-fast_fast",
                "ToolName": "batch_search",
                "Arguments": {
                    "cwd": ws_target.to_string_lossy(),
                    "queries": [{ "type": "text", "pattern": "foo" }]
                }
            }
        })),
    )?;

    // 2. `call_mcp_tool` with JSON-stringified `Arguments` containing `cwd`.
    let stringified_args = json!({
        "cwd": ws_target.to_string_lossy(),
        "paths": ["src/index.ts"]
    })
    .to_string();
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c2",
            "name": "call_mcp_tool",
            "args": {
                "ServerName": "agy-fast_fast",
                "ToolName": "quick_outline",
                "Arguments": stringified_args
            }
        })),
    )?;

    // 3. Direct eager `mcp_agy-fast_fast_read_slices` with `args.cwd`.
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c3",
            "name": "mcp_agy-fast_fast_read_slices",
            "args": {
                "cwd": ws_target.to_string_lossy(),
                "lineRanges": ["src/lib.rs:1-10"]
            }
        })),
    )?;

    // 4. `--cli` with relative `--cwd target_repo`.
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c4",
            "name": "run_command",
            "args": {
                "CommandLine": "agy-fast-mcp --cli search --cwd target_repo --text foo"
            }
        })),
    )?;

    // 5. `--cli` with `cd target_repo && ...` and relative `--cwd nested_pkg` (chaining).
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c5",
            "name": "run_command",
            "args": {
                "CommandLine": "cd target_repo && agy-fast-mcp --cli search --cwd nested_pkg --text foo"
            }
        })),
    )?;

    // 6. `--cli` with `env -C target_repo ...`.
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c6",
            "name": "run_command",
            "args": {
                "CommandLine": "env -C target_repo agy-fast-mcp --cli outline src/lib.rs"
            }
        })),
    )?;

    // 7. Antigravity Desktop `run_command` with explicit `Cwd` argument + relative `--cwd`.
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c7",
            "name": "run_command",
            "args": {
                "Cwd": ws_target.to_string_lossy(),
                "CommandLine": "agy-fast-mcp --cli search --cwd nested_pkg --text foo"
            }
        })),
    )?;

    let attr_file = home
        .join(".gemini")
        .join("cache")
        .join("agy-fast")
        .join("telemetry")
        .join("hook-attributions.jsonl");
    let raw = fs::read_to_string(&attr_file)?;
    let events: Vec<TelemetryEvent> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(events.len(), 7, "expected 7 hook attribution events: {raw}");

    let ws_session_hash = hash_workspace(&ws_session);
    let ws_target_hash = hash_workspace(&ws_target);
    let ws_nested_hash = hash_workspace(&ws_nested);
    assert_ne!(ws_session_hash, ws_target_hash);
    assert_ne!(ws_target_hash, ws_nested_hash);

    let expected: [(&str, &str); 7] = [
        ("batch_search", &ws_target_hash),
        ("quick_outline", &ws_target_hash),
        ("read_slices", &ws_target_hash),
        ("batch_search", &ws_target_hash),
        ("batch_search", &ws_nested_hash),
        ("quick_outline", &ws_target_hash),
        ("batch_search", &ws_nested_hash),
    ];
    for (idx, (ev, (exp_tool, exp_ws))) in events.iter().zip(expected).enumerate() {
        assert_eq!(ev.tool, HOOK_ATTRIBUTION_TOOL, "event {idx}");
        assert_eq!(
            ev.observed_tool.as_deref(),
            Some(exp_tool),
            "event {idx} tool mismatch"
        );
        assert_eq!(
            ev.ws, exp_ws,
            "event {idx} ({exp_tool}) hashed wrong workspace (session={ws_session_hash})"
        );
    }
    Ok(())
}

/// F5: `quick_outline` truncation on `<= 8` files recommends half the batch, never `<=5-8 files`.
#[test]
fn f5_quick_outline_small_batch_truncation_adapts_tip() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut paths = Vec::new();
    for file_idx in 0..6usize {
        let rel = format!("mod_{file_idx}.ts");
        let mut src = String::new();
        for fn_idx in 0..35usize {
            writeln!(
                src,
                "export async function handleRequest_{file_idx}_{fn_idx}(req: Request, opts: Record<string, unknown>): Promise<Response> {{\n  return new Response('ok');\n}}"
            )?;
        }
        fs::write(tmp.path().join(&rel), src)?;
        paths.push(Value::String(rel));
    }

    let args = json!({
        "paths": paths,
        "mode": "skeleton",
        "maxChars": 1200
    });
    let res = run_quick_outline(args.as_object().ok_or("args")?, tmp.path());
    assert!(!res.is_error, "{}", res.text);
    assert!(
        res.text.contains("omitted symbols; budget reached"),
        "expected outline truncation footer:\n{}",
        res.text
    );
    assert!(
        res.text.contains("batch <=3 files"),
        "expected adaptive <=3 files tip for 6-file batch:\n{}",
        res.text
    );
    assert!(
        !res.text.contains("<=5-8"),
        "must not tell a 6-file batch to batch <=5-8 files:\n{}",
        res.text
    );
    Ok(())
}

/// F6: Rule-limit notice does not embed stale Antigravity version numbers.
#[test]
fn f6_rule_limit_notice_omits_stale_version_pin() -> TestResult {
    let notice = format_rule_limit_notice_with_limit(&[("AGENTS.md".to_owned(), 18_432)], 12_288)
        .ok_or("expected rule-limit notice")?;
    assert!(
        notice.contains("Antigravity Desktop / CLI"),
        "unexpected notice wording: {notice}"
    );
    assert!(
        !notice.contains("v2.34") && !notice.contains("v1.5"),
        "stale version pin remains in notice: {notice}"
    );
    Ok(())
}
