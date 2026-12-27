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
use agy_fast::utils::telemetry::{
    HOOK_ATTRIBUTION_SEGMENT_NAME, HOOK_ATTRIBUTION_TOOL, TelemetryEvent, hash_workspace,
};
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
        "CDPATH",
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

/// F3 follow-up: `looks_like_regex_glob_pattern` and `build_glob_fallback_plan` must not
/// false-positive on valid `.*` filename globs, Windows backslash segments (`\src`, `\web`,
/// `.\.env`, `.\s*.ts`, `src\s{a,b}.ts`), or Next.js route-group parentheses (`app/(auth)`),
/// while still hinting on unambiguous regex patterns (`foo\d+\.ts`, `src/.*\.rs`, `*.(ts|tsx)`).
#[tokio::test]
async fn f3_glob_does_not_false_positive_on_star_ext_or_windows_paths() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let src = tmp.path().join("src");
    let routes = src.join("routes");
    let web = tmp.path().join("apps/web");
    let auth_group = tmp.path().join("app/(auth)");
    let public_group = tmp.path().join("app/(public)");
    fs::create_dir_all(&routes)?;
    fs::create_dir_all(&web)?;
    fs::create_dir_all(&auth_group)?;
    fs::create_dir_all(&public_group)?;
    fs::write(src.join("index.ts"), "export const i = 1;\n")?;
    fs::write(src.join("app.tsx"), "export const a = 2;\n")?;
    fs::write(src.join("a.rs"), "pub const A: usize = 1;\n")?;
    fs::write(routes.join("+page.svelte"), "<main>page</main>\n")?;
    fs::write(routes.join("+layout.svelte"), "<slot />\n")?;
    fs::write(web.join("page.ts"), "export const p = 3;\n")?;
    fs::write(web.join("view.tsx"), "export const v = 4;\n")?;
    fs::write(auth_group.join("login.tsx"), "export const l = 5;\n")?;
    fs::write(public_group.join("home.tsx"), "export const h = 6;\n")?;
    fs::write(tmp.path().join("s_root.ts"), "export const s = 7;\n")?;
    fs::write(tmp.path().join("w_root.ts"), "export const w = 8;\n")?;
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
            { "type": "glob", "path": "src", "pattern": "foo\\d+\\.ts" },
            { "type": "glob", "pattern": ".\\s*.ts|.\\w*.ts" },
            { "type": "glob", "pattern": "src\\s{a,b}.ts" },
            { "type": "glob", "pattern": "app/(auth)/*.tsx|app/(public)/*.tsx" },
            { "type": "glob", "pattern": "src/.*\\.rs" },
            { "type": "glob", "path": "src", "pattern": "*.(ts|tsx)" },
            { "type": "glob", "pattern": "src\\?.rs|src\\*.tsx" },
            { "type": "glob", "pattern": "app\\(auth)\\*.tsx|app\\(public)\\*.tsx" },
            { "type": "glob", "pattern": "src\\routes\\+page.svelte|src\\routes\\+layout.svelte" },
            { "type": "glob", "path": "src", "pattern": "src\\?.rs|src\\*.tsx" },
            { "type": "glob", "path": "src", "pattern": "src" }
        ]
    });
    let res = run_batch_search(args.as_object().ok_or("args")?, tmp.path()).await;
    assert!(!res.is_error, "{}", res.text);

    let sections: Vec<&str> = res.text.split("## Query ").skip(1).collect();
    assert_eq!(sections.len(), 17, "{}", res.text);
    let body_of = |idx: usize| -> &str {
        sections
            .get(idx)
            .copied()
            .and_then(|s| s.split_once('\n').map(|(_, b)| b))
            .unwrap_or("")
    };

    // 1. `index.*|app.*` expands `|` and matches both files.
    let q1 = body_of(0);
    assert!(
        q1.contains("src/index.ts") && q1.contains("src/app.tsx"),
        "{q1}"
    );
    assert!(!q1.contains("not regex syntax"), "{q1}");

    // 2. Valid 0-match `missing.*` returns plain `(no files matched)` without regex hint.
    let q2 = body_of(1);
    assert!(q2.contains("(no files matched)"), "{q2}");
    assert!(!q2.contains("not regex syntax"), "{q2}");

    // 3. Windows `.\src\*.ts|.\src\*.tsx` is NOT mistaken for `\s` regex shorthand.
    let q3 = body_of(2);
    assert!(
        q3.contains("src/index.ts") && q3.contains("src/app.tsx"),
        "{q3}"
    );
    assert!(!q3.contains("not regex syntax"), "{q3}");

    // 4. Windows `apps\web\*.ts|apps\web\*.tsx` is NOT mistaken for `\w` regex shorthand.
    let q4 = body_of(3);
    assert!(
        q4.contains("apps/web/page.ts") && q4.contains("apps/web/view.tsx"),
        "{q4}"
    );
    assert!(!q4.contains("not regex syntax"), "{q4}");

    // 5. Windows dotfiles `.\.env|.\.gitignore` must actually match `.env` and `.gitignore`
    //    in the result body (not merely echo them in the query header).
    let q5 = body_of(4);
    assert!(q5.contains("auto-expanded regex '|'"), "{q5}");
    assert!(q5.lines().any(|l| l == ".env"), "{q5}");
    assert!(q5.lines().any(|l| l == ".gitignore"), "{q5}");
    assert!(!q5.contains("(no files matched"), "{q5}");

    // 6. Mixed-separator dotdir glob returns plain `(no files matched)`, not regex hint.
    let q6 = body_of(5);
    assert!(q6.contains("(no files matched)"), "{q6}");
    assert!(!q6.contains("not regex syntax"), "{q6}");

    // 7. Real regex `foo\d+\.ts` still emits the actionable regex hint.
    let q7 = body_of(6);
    assert!(q7.contains("not regex syntax"), "{q7}");

    // 8. 1-letter Windows glob prefix `.\s*.ts|.\w*.ts` expands `|` and matches both files.
    let q8 = body_of(7);
    assert!(q8.contains("auto-expanded regex '|'"), "{q8}");
    assert!(q8.lines().any(|l| l == "s_root.ts"), "{q8}");
    assert!(q8.lines().any(|l| l == "w_root.ts"), "{q8}");
    assert!(!q8.contains("not regex syntax"), "{q8}");

    // 9. Valid 0-match Windows brace glob `src\s{a,b}.ts` returns plain `(no files matched)`.
    let q9 = body_of(8);
    assert!(q9.contains("(no files matched)"), "{q9}");
    assert!(!q9.contains("not regex syntax"), "{q9}");

    // 10. Next.js route-group parentheses `app/(auth)/*.tsx|app/(public)/*.tsx` expand `|`.
    let q10 = body_of(9);
    assert!(q10.contains("auto-expanded regex '|'"), "{q10}");
    assert!(q10.lines().any(|l| l == "app/(auth)/login.tsx"), "{q10}");
    assert!(q10.lines().any(|l| l == "app/(public)/home.tsx"), "{q10}");
    assert!(!q10.contains("not regex syntax"), "{q10}");

    // 11. Bare regex `src/.*\.rs` emits the actionable regex hint.
    let q11 = body_of(10);
    assert!(q11.contains("not regex syntax"), "{q11}");

    // 12. Parenthesized regex alternation `*.(ts|tsx)` emits the actionable regex hint.
    let q12 = body_of(11);
    assert!(q12.contains("not regex syntax"), "{q12}");

    // 13. Windows `\` + `?` glob wildcard (`src\?.rs|src\*.tsx`) expands `|` cleanly.
    let q13 = body_of(12);
    assert!(q13.contains("auto-expanded regex '|'"), "{q13}");
    assert!(q13.lines().any(|l| l == "src/a.rs"), "{q13}");
    assert!(q13.lines().any(|l| l == "src/app.tsx"), "{q13}");
    assert!(!q13.contains("not regex syntax"), "{q13}");

    // 14. Windows `\` + Next.js route-group `(` (`app\(auth)\*.tsx|app\(public)\*.tsx`) expands `|`.
    let q14 = body_of(13);
    assert!(q14.contains("auto-expanded regex '|'"), "{q14}");
    assert!(q14.lines().any(|l| l == "app/(auth)/login.tsx"), "{q14}");
    assert!(q14.lines().any(|l| l == "app/(public)/home.tsx"), "{q14}");
    assert!(!q14.contains("not regex syntax"), "{q14}");

    // 15. Windows `\` + SvelteKit `+` (`src\routes\+page.svelte|src\routes\+layout.svelte`) expands `|`.
    let q15 = body_of(14);
    assert!(q15.contains("auto-expanded regex '|'"), "{q15}");
    assert!(q15.lines().any(|l| l == "src/routes/+page.svelte"), "{q15}");
    assert!(
        q15.lines().any(|l| l == "src/routes/+layout.svelte"),
        "{q15}"
    );
    assert!(!q15.contains("not regex syntax"), "{q15}");

    // 16. Glob-term `|` fallback matches cwd-relative paths under scoped `path: "src"`.
    let q16 = body_of(15);
    assert!(q16.contains("auto-expanded regex '|'"), "{q16}");
    assert!(q16.lines().any(|l| l == "src/a.rs"), "{q16}");
    assert!(q16.lines().any(|l| l == "src/app.tsx"), "{q16}");
    assert!(!q16.contains("not regex syntax"), "{q16}");

    // 17. Bare keyword fallback stays root-relative (`path: "src"` + `"src"` must not match all files).
    let q17 = body_of(16);
    assert!(q17.contains("(no files matched)"), "{q17}");
    assert!(!q17.contains("src/index.ts"), "{q17}");
    Ok(())
}

/// F4: `routing-hook` hashes the tool call's effective target `cwd` (from MCP `Arguments.cwd`,
/// direct `mcp_agy-fast_*` `args.cwd`, or `--cli` `cd` / `env -C` / `--cwd`) so
/// hook observations match primary events for cross-workspace calls.
#[test]
fn f4_routing_hook_hashes_effective_tool_cwd_for_mcp_and_cli() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws_session = home.join("workspace_session");
    let ws_target = ws_session.join("target_repo");
    let ws_nested = ws_target.join("nested_pkg");
    let literal_tilde_dir = ws_session.join("~");
    fs::create_dir_all(&ws_nested)?;
    fs::create_dir_all(&literal_tilde_dir)?;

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

    // 8. Single `env` wrapper with multiple `-C` flags applies only its last `-C` (matches GNU env).
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c8",
            "name": "run_command",
            "args": {
                "CommandLine": "env -C target_repo -C . agy-fast-mcp --cli search --text foo"
            }
        })),
    )?;

    // 9. Nested `env -C` wrappers compose their directory changes in order.
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c9",
            "name": "run_command",
            "args": {
                "CommandLine": "env -C target_repo env -C nested_pkg agy-fast-mcp --cli search --text foo"
            }
        })),
    )?;

    // 10. `env HOME=<alt>` resolves `--cwd "~"` against the child's HOME, not the hook's HOME.
    // Use POSIX slashes inside double quotes so Windows runners with `RUNNER~1` or spaces in TEMP
    // pass the strict cross-shell hook tokenizer.
    let ws_target_posix = ws_target.to_string_lossy().replace('\\', "/");
    let alt_home_cmd = format!(
        "env HOME=\"{ws_target_posix}\" USERPROFILE=\"{ws_target_posix}\" agy-fast-mcp --cli search --cwd \"~\" --text foo"
    );
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c10",
            "name": "run_command",
            "args": {
                "CommandLine": alt_home_cmd
            }
        })),
    )?;

    // 11. Empty primary home assignment (`HOME=` on Unix, `USERPROFILE=` on Windows) suppresses
    // `~` expansion without falling back to the secondary variable (matches `fs_utils::home_dir`).
    let empty_primary_cmd = if cfg!(windows) {
        format!(
            "env USERPROFILE= HOME=\"{ws_target_posix}\" agy-fast-mcp --cli search --cwd \"~\" --text foo"
        )
    } else {
        format!(
            "env HOME= USERPROFILE=\"{ws_target_posix}\" agy-fast-mcp --cli search --cwd \"~\" --text foo"
        )
    };
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c11",
            "name": "run_command",
            "args": {
                "CommandLine": empty_primary_cmd
            }
        })),
    )?;

    // 12. `env -i` clears both HOME and USERPROFILE so `--cwd "~"` stays literal `<cwd>/~`.
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c12",
            "name": "run_command",
            "args": {
                "CommandLine": "env -i agy-fast-mcp --cli search --cwd \"~\" --text foo"
            }
        })),
    )?;

    // 13. `env -u` unsets the primary variable so `fs_utils::home_dir()` falls back to the secondary.
    let unset_primary_cmd = if cfg!(windows) {
        format!(
            "env -u USERPROFILE HOME=\"{ws_target_posix}\" agy-fast-mcp --cli search --cwd \"~\" --text foo"
        )
    } else {
        format!(
            "env -u HOME USERPROFILE=\"{ws_target_posix}\" agy-fast-mcp --cli search --cwd \"~\" --text foo"
        )
    };
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c13",
            "name": "run_command",
            "args": {
                "CommandLine": unset_primary_cmd
            }
        })),
    )?;

    // 14. Relative MCP `Arguments.cwd` is NOT applied to `payload.cwd` (MCP resolves relative
    // paths against its `roots/list` directory, which `PostToolUse` does not receive).
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c14",
            "name": "call_mcp_tool",
            "args": {
                "ServerName": "agy-fast_fast",
                "ToolName": "batch_search",
                "Arguments": {
                    "cwd": "target_repo",
                    "queries": [{ "type": "text", "pattern": "foo" }]
                }
            }
        })),
    )?;

    // 15. Explicit `~`-prefixed MCP `Arguments.cwd` resolves independently of `roots/list`.
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c15",
            "name": "call_mcp_tool",
            "args": {
                "ServerName": "agy-fast_fast",
                "ToolName": "batch_search",
                "Arguments": {
                    "cwd": "~/workspace_session/target_repo",
                    "queries": [{ "type": "text", "pattern": "foo" }]
                }
            }
        })),
    )?;

    // 16-19. Quoted `~` operands in `cd` and `env -C` stay literal `./~` (never expand `$HOME`).
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c16",
            "name": "run_command",
            "args": {
                "CommandLine": "cd \"~\" && agy-fast-mcp --cli search --text foo"
            }
        })),
    )?;
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c17",
            "name": "run_command",
            "args": {
                "CommandLine": "cd \"~\" && agy-fast-mcp --cli search --cwd .. --text foo"
            }
        })),
    )?;
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c18",
            "name": "run_command",
            "args": {
                "CommandLine": "env -C \"~\" agy-fast-mcp --cli search --text foo"
            }
        })),
    )?;
    post_hook(
        &home,
        &base_payload(json!({
            "id": "c19",
            "name": "run_command",
            "args": {
                "CommandLine": "env -C \"~\" agy-fast-mcp --cli search --cwd .. --text foo"
            }
        })),
    )?;

    let attr_file = home
        .join(".gemini")
        .join("cache")
        .join("agy-fast")
        .join("telemetry")
        .join(HOOK_ATTRIBUTION_SEGMENT_NAME);
    let raw = fs::read_to_string(&attr_file)?;
    let events: Vec<TelemetryEvent> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(
        events.len(),
        19,
        "expected 19 hook attribution events: {raw}"
    );

    let ws_session_hash = hash_workspace(&ws_session);
    let ws_target_hash = hash_workspace(&ws_target);
    let ws_nested_hash = hash_workspace(&ws_nested);
    let literal_tilde_hash = hash_workspace(&literal_tilde_dir);
    assert_ne!(ws_session_hash, ws_target_hash);
    assert_ne!(ws_target_hash, ws_nested_hash);
    assert_ne!(literal_tilde_hash, ws_session_hash);
    assert_ne!(literal_tilde_hash, ws_target_hash);

    let expected: [(&str, &str); 19] = [
        ("batch_search", &ws_target_hash),
        ("quick_outline", &ws_target_hash),
        ("read_slices", &ws_target_hash),
        ("batch_search", &ws_target_hash),
        ("batch_search", &ws_nested_hash),
        ("quick_outline", &ws_target_hash),
        ("batch_search", &ws_nested_hash),
        ("batch_search", &ws_session_hash),
        ("batch_search", &ws_nested_hash),
        ("batch_search", &ws_target_hash),
        ("batch_search", &literal_tilde_hash),
        ("batch_search", &literal_tilde_hash),
        ("batch_search", &ws_target_hash),
        ("batch_search", &ws_session_hash),
        ("batch_search", &ws_target_hash),
        ("batch_search", &literal_tilde_hash),
        ("batch_search", &ws_session_hash),
        ("batch_search", &literal_tilde_hash),
        ("batch_search", &ws_session_hash),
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

    #[cfg(unix)]
    {
        // 20-26. Symlink transitions: physical `args.Cwd`/`env -C` resolve `symlink/..` against
        // the symlink's physical parent, while shell `cd` collapses `..` logically first before
        // canonicalizing the resulting directory to match the spawned CLI child's `current_dir()`.
        let ws_holder = ws_session.join("holder");
        let nested_holder = ws_holder.join("deep");
        fs::create_dir_all(&nested_holder)?;
        let link_path = nested_holder.join("to_target");
        std::os::unix::fs::symlink(&ws_target, &link_path)?;
        let ws_holder_hash = hash_workspace(&ws_holder);
        let ws_holder_deep_hash = hash_workspace(&nested_holder);
        let symlink_base_payload = |tool_call: Value| {
            json!({
                "hookEventName": "PostToolUse",
                "conversationId": conv,
                "cwd": link_path.to_string_lossy(),
                "modelName": "gemini-4-neon-xhigh",
                "toolCall": tool_call,
            })
        };

        // 20. `cd <symlink> && ... --cwd ..` -> enters physical target_repo, then `--cwd ..` -> ws_session
        post_hook(
            &home,
            &base_payload(json!({
                "id": "c20",
                "name": "run_command",
                "args": {
                    "CommandLine": "cd holder/deep/to_target && agy-fast-mcp --cli search --cwd .. --text foo"
                }
            })),
        )?;
        // 21. Symlink `base_workspace` + `--cwd ..` -> ws_session
        post_hook(
            &home,
            &symlink_base_payload(json!({
                "id": "c21",
                "name": "run_command",
                "args": {
                    "CommandLine": "agy-fast-mcp --cli search --cwd .. --text foo"
                }
            })),
        )?;
        // 22. Symlink `base_workspace` + `args.Cwd: ".."` -> ws_session
        post_hook(
            &home,
            &symlink_base_payload(json!({
                "id": "c22",
                "name": "run_command",
                "args": {
                    "Cwd": "..",
                    "CommandLine": "agy-fast-mcp --cli search --text foo"
                }
            })),
        )?;
        // 23. `env -C holder/deep/to_target/..` (physical chdir before lexical `..`) -> ws_session
        post_hook(
            &home,
            &base_payload(json!({
                "id": "c23",
                "name": "run_command",
                "args": {
                    "CommandLine": "env -C holder/deep/to_target/.. agy-fast-mcp --cli search --text foo"
                }
            })),
        )?;
        // 24. `args.Cwd: "holder/deep/to_target/.."` (physical chdir before lexical `..`) -> ws_session
        post_hook(
            &home,
            &base_payload(json!({
                "id": "c24",
                "name": "run_command",
                "args": {
                    "Cwd": "holder/deep/to_target/..",
                    "CommandLine": "agy-fast-mcp --cli search --text foo"
                }
            })),
        )?;
        // 25. Logical `cd holder/deep/to_target/..` collapses `to_target/..` logically -> holder/deep
        post_hook(
            &home,
            &base_payload(json!({
                "id": "c25",
                "name": "run_command",
                "args": {
                    "CommandLine": "cd holder/deep/to_target/.. && agy-fast-mcp --cli search --text foo"
                }
            })),
        )?;
        // 26. Logical `cd holder/deep/to_target/..` followed by `--cwd ..` -> holder
        post_hook(
            &home,
            &base_payload(json!({
                "id": "c26",
                "name": "run_command",
                "args": {
                    "CommandLine": "cd holder/deep/to_target/.. && agy-fast-mcp --cli search --cwd .. --text foo"
                }
            })),
        )?;

        let updated = fs::read_to_string(&attr_file)?;
        let all_events: Vec<TelemetryEvent> = updated
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(all_events.len(), 26, "expected 26 total events: {updated}");
        let expected_unix: [&str; 7] = [
            &ws_session_hash,
            &ws_session_hash,
            &ws_session_hash,
            &ws_session_hash,
            &ws_session_hash,
            &ws_holder_deep_hash,
            &ws_holder_hash,
        ];
        for (offset, (ev, exp_ws)) in all_events.iter().skip(19).zip(expected_unix).enumerate() {
            assert_eq!(
                ev.ws,
                exp_ws,
                "symlink case {} hashed wrong workspace",
                offset + 20
            );
        }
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
