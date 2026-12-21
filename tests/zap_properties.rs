//! Zap property & polyglot regression suite: bounded glob compilation,
//! multi-line string/comment state, generic symbol indexing, JS/TS arrow
//! spans, MCP framing fragmentation, and compact diagnostics survival.
//! All tests run strictly offline inside temporary directories.

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

use agy_fast::outliners::extract_symbols;
#[cfg(unix)]
use agy_fast::tools::apply_edits::run_apply_edits;
use agy_fast::utils::fs_utils::glob_to_regex;
use agy_fast::utils::output_filter::{
    FormatCompactCommandOutputParams, format_compact_command_output, normalize_terminal_output,
};
use proptest::prelude::*;
#[cfg(unix)]
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn compact(stdout: &str, exit: i64) -> String {
    format_compact_command_output(&FormatCompactCommandOutputParams {
        stdout: stdout.to_owned(),
        exit_code: Some(exit),
        max_chars: 1500,
        ..FormatCompactCommandOutputParams::default()
    })
}

#[cfg(unix)]
fn obj(value: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match value {
        Value::Object(map) => Ok(map),
        _ => Err("expected JSON object".into()),
    }
}

#[test]
fn glob_brace_nesting_is_bounded_instead_of_overflowing_the_process() {
    let deep = format!("{}{}", "{".repeat(5000), "}".repeat(5000));
    assert!(
        glob_to_regex(&deep).is_err(),
        "5000-deep brace nesting must be rejected"
    );
    assert!(glob_to_regex("{a,b}/**/*.rs").is_ok());
    assert!(glob_to_regex("{a,{b,c}}/*.ts").is_ok());
}

#[test]
fn glob_bracket_class_escapes_inner_bracket() -> TestResult {
    let re = match glob_to_regex("a[x[]b") {
        Ok(re) => re,
        Err(e) => return Err(format!("a[x[]b must compile: {e}").into()),
    };
    assert!(re.is_match("a[b"), "a[x[]b must match literal a[b");
    Ok(())
}

#[test]
fn rust_multiline_string_emits_no_phantom_symbols() {
    let src = concat!(
        "pub fn real_fn() -> &'static str {\n",
        "    let s = \"first\n",
        "fn phantom_fn() {}\n",
        "struct PhantomStruct;\n",
        "\";\n",
        "    s\n",
        "}\n",
    );
    let syms = extract_symbols("f.rs", src);
    assert!(
        syms.iter().any(|s| s.name == "real_fn"),
        "real function must be outlined: {syms:?}"
    );
    assert!(
        !syms
            .iter()
            .any(|s| s.name.contains("phantom") || s.name.contains("Phantom")),
        "multi-line Rust string must not emit phantom symbols: {syms:?}"
    );
}

#[test]
fn rust_nested_block_comment_hides_inner_items() {
    let src = concat!(
        "/* outer\n",
        "/* inner */\n",
        "fn hidden() {}\n",
        "*/\n",
        "pub fn visible() {}\n",
    );
    let syms = extract_symbols("f.rs", src);
    assert!(
        !syms.iter().any(|s| s.name == "hidden"),
        "item inside nested block comment must stay hidden: {syms:?}"
    );
    assert!(
        syms.iter().any(|s| s.name == "visible"),
        "item after nested block comment must be outlined: {syms:?}"
    );
}

#[test]
fn rust_generic_fn_is_indexed_by_bare_name() -> TestResult {
    let src = "pub fn parse<T: Clone>(x: T) -> T {\n    x\n}\n";
    let syms = extract_symbols("f.rs", src);
    let Some(sym) = syms.iter().find(|s| s.name == "parse") else {
        return Err(format!("generic fn must be indexed as 'parse': {syms:?}").into());
    };
    assert_eq!(sym.end_line, 3, "generic fn body end must be line 3");
    Ok(())
}

#[test]
fn go_generic_struct_is_indexed_by_bare_name() -> TestResult {
    let src = concat!(
        "package p\n\n",
        "type Cache[K comparable, V any] struct {\n",
        "\titems map[K]V\n",
        "}\n",
    );
    let syms = extract_symbols("f.go", src);
    let Some(sym) = syms.iter().find(|s| s.name == "Cache") else {
        return Err(format!("generic Go struct must be indexed as 'Cache': {syms:?}").into());
    };
    assert_eq!(sym.end_line, 5, "Go struct body end must be line 5");
    Ok(())
}

#[test]
fn ts_generic_and_typed_arrows_are_outlined() -> TestResult {
    let src = concat!(
        "export const f = <T>(x: T) => x;\n",
        "export const h: (r: Request) => Promise<void> = async (r) => {\n",
        "  await r;\n",
        "};\n",
    );
    let syms = extract_symbols("f.ts", src);
    for expected in ["f", "h"] {
        if !syms.iter().any(|s| s.name == expected) {
            return Err(format!("missing TS arrow {expected}: {syms:?}").into());
        }
    }
    Ok(())
}

#[test]
fn ts_expression_arrow_does_not_swallow_next_function() -> TestResult {
    let src = concat!(
        "export const d = (x: number) => x * 2\n",
        "export function next() {\n",
        "  return 1;\n",
        "}\n",
    );
    let syms = extract_symbols("f.ts", src);
    let Some(d) = syms.iter().find(|s| s.name == "d") else {
        return Err(format!("missing arrow d: {syms:?}").into());
    };
    let Some(next) = syms.iter().find(|s| s.name == "next") else {
        return Err(format!("missing next(): {syms:?}").into());
    };
    assert!(
        d.end_line < next.start_line,
        "expression arrow d={:?} must not overlap next()={:?}",
        (d.start_line, d.end_line),
        (next.start_line, next.end_line)
    );
    assert_eq!(next.start_line, 2);
    Ok(())
}

#[test]
fn ts_namespace_and_cjs_exports_are_outlined() {
    let src = concat!(
        "export namespace Auth {\n",
        "  export const token = 1;\n",
        "}\n",
        "module.exports = { Auth };\n",
    );
    let syms = extract_symbols("f.ts", src);
    assert!(
        syms.iter().any(|s| s.name == "Auth"),
        "TS namespace must be outlined: {syms:?}"
    );
    assert!(
        syms.iter().any(|s| s.start_line == 4),
        "CJS module.exports line must be outlined: {syms:?}"
    );
}

#[test]
fn mcp_content_length_framing_survives_arbitrary_chunk_splits() -> TestResult {
    let requests = [
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"zap","version":"1"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    ];
    let mut payload = Vec::new();
    for req in &requests {
        let body = req.to_string();
        payload
            .extend_from_slice(format!("Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
    }

    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("work");
    let home = tmp.path().join("home");
    fs::create_dir_all(&work)?;
    fs::create_dir_all(&home)?;
    let mut child = Command::new(BIN)
        .current_dir(&work)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env_remove("PLUGIN_ROOT")
        .env_remove("AGY_PLUGIN_ROOT")
        .env_remove("GEMINI_HOME")
        .env_remove("AGY_FAST_CACHE_DIR")
        .env_remove("AGY_FAST_INVOKED_AS")
        .env_remove("AGY_FAST_TOOLS")
        .env_remove("AGY_FAST_SCHEMA_COMPAT")
        .env_remove("AGY_FAST_EDITS_FORMAT")
        .env_remove("AGY_FAST_SPILL")
        .env_remove("AGY_FAST_SWARM_RULES")
        .env_remove("AGY_FAST_HOST")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn_busy_retry()?;
    let Some(mut stdin) = child.stdin.take() else {
        return Err("missing child stdin".into());
    };
    let sizes = [1usize, 2, 3, 5, 7, 11];
    let mut offset = 0usize;
    let mut step = 0usize;
    while offset < payload.len() {
        let take = sizes.get(step % sizes.len()).copied().unwrap_or(1);
        let end = (offset + take).min(payload.len());
        stdin.write_all(payload.get(offset..end).unwrap_or(&[]))?;
        stdin.flush()?;
        offset = end;
        step += 1;
    }
    drop(stdin);

    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "MCP server rejected fragmented frames"
    );
    let text = String::from_utf8(out.stdout)?;
    let mut ids = Vec::new();
    let mut rest = text.as_str();
    while let Some(header_end) = rest.find("\r\n\r\n") {
        let header = rest.get(..header_end).unwrap_or("");
        let len: usize = header
            .strip_prefix("Content-Length:")
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or(0);
        let body_start = header_end + 4;
        let body = rest.get(body_start..body_start + len).unwrap_or("");
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
            ids.push(value.get("id").and_then(serde_json::Value::as_i64));
        }
        rest = rest.get(body_start + len..).unwrap_or("");
    }
    assert_eq!(ids, vec![Some(1), Some(2)], "responses: {text}");
    Ok(())
}

#[test]
fn truncated_osc_sequence_does_not_leak_payload() {
    let raw = "\x1b]8;;https://evil.example/payload\x1b";
    let out = normalize_terminal_output(raw);
    assert!(
        !out.contains("evil.example"),
        "truncated OSC payload leaked: {out:?}"
    );
}

#[test]
fn compact_survives_rust_panic() {
    let out = compact(
        "thread 'main' panicked at src/main.rs:2:5:\nboom\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n",
        101,
    );
    assert!(
        out.to_ascii_lowercase().contains("panicked"),
        "rust panic line dropped: {out}"
    );
}

#[test]
fn compact_survives_go_data_race() {
    let out = compact(
        "==================\nWARNING: DATA RACE\nWrite at 0x00c000014000 by goroutine 7:\n  main.main()\n      /tmp/main.go:10 +0x1d\n==================\n",
        66,
    );
    assert!(out.contains("DATA RACE"), "go race header dropped: {out}");
}

#[test]
fn compact_survives_ruff_codes() {
    let out = compact(
        "src/a.py:3:1: F401 [*] `os` imported but unused\nsrc/a.py:4:80: E501 Line too long (100 > 79)\nFound 2 errors.\n",
        1,
    );
    assert!(out.contains("F401"), "ruff F401 dropped: {out}");
    assert!(out.contains("E501"), "ruff E501 dropped: {out}");
}

#[test]
fn compact_keeps_go_test_assertion_before_fail_header() {
    let out = compact(
        "=== RUN   TestX\n    x_test.go:10: got 1, want 2\n--- FAIL: TestX (0.00s)\nFAIL\nexit status 1\n",
        1,
    );
    assert!(
        out.contains("x_test.go:10"),
        "go test assertion above --- FAIL dropped: {out}"
    );
}

#[test]
fn compact_warns_when_zero_tests_run() {
    for log in [
        "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored\n",
        "?   \texample/pkg\t[no test files]\n",
    ] {
        let out = compact(log, 0);
        assert!(
            out.contains("WARNING: 0 tests ran"),
            "0-test warning missing for {log:?}: {out}"
        );
    }
}

#[test]
fn compact_sums_bun_skip_counts() {
    let out = compact(" 3 skip\n 10 pass\n", 0);
    assert!(out.contains("3 skipped"), "bun skip count dropped: {out}");
}

#[test]
fn go_block_comment_closes_at_first_terminator() {
    let src = "package p\n\n/* glob pattern /* */\nfunc Visible() {}\n";
    let syms = extract_symbols("f.go", src);
    assert!(
        syms.iter().any(|s| s.name == "Visible"),
        "Go block comments must not nest: {syms:?}"
    );
}

#[test]
fn ts_multiline_generic_method_overload_does_not_mistake_constraint_for_body() {
    let src = concat!(
        "class Box {\n",
        "  put<\n",
        "    T extends { a: number }\n",
        "  >(x: T): void;\n",
        "  put(x: unknown) {\n",
        "    return x;\n",
        "  }\n",
        "}\n",
    );
    let syms = extract_symbols("f.ts", src);
    let puts: Vec<_> = syms.iter().filter(|s| s.name == "put").collect();
    assert_eq!(puts.len(), 1, "expected only impl put, got {puts:?}");
    assert_eq!(puts[0].start_line, 5);
    assert_eq!(puts[0].end_line, 7);
}

#[test]
fn yaml_quoted_key_with_colon_block_scalar_hides_inner_keys() {
    let src = "\"http://example.com\": |\n  fake_key: 1\nreal_key: 2\n";
    let syms = extract_symbols("f.yaml", src);
    assert!(
        !syms.iter().any(|s| s.name == "fake_key"),
        "block scalar body under quoted key leaked: {syms:?}"
    );
    assert!(
        syms.iter().any(|s| s.name == "real_key"),
        "sibling key missing after quoted block scalar: {syms:?}"
    );
}

#[cfg(unix)]
#[test]
fn doctor_trusts_explicit_upgraded_project_binary_only_when_allowed() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let project = tmp.path().join("repo");
    let plugin = project.join(".agents/plugins/agy-fast");
    std::fs::create_dir_all(plugin.join("bin"))?;
    std::fs::create_dir_all(plugin.join("rules"))?;

    // Copy real binary and append a harmless trailing byte so its bytes differ from current_exe(),
    // simulating an upgraded release binary installed by an older `agy-fast` process.
    let bin_dst = plugin.join("bin/agy-fast-mcp");
    let mut bin_bytes = std::fs::read(BIN)?;
    bin_bytes.push(0);
    std::fs::write(&bin_dst, bin_bytes)?;
    std::fs::set_permissions(&bin_dst, std::fs::Permissions::from_mode(0o755))?;
    std::fs::write(
        plugin.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.4.0"}"#,
    )?;
    std::fs::write(
        plugin.join("mcp_config.json"),
        format!(
            r#"{{"mcpServers":{{"fast":{{"command":"{}","args":[]}}}}}}"#,
            bin_dst.display()
        ),
    )?;
    let hook_cmd =
        agy_fast::phase2::installer::bundle::render_installed_native_hook_command(&plugin)?;
    std::fs::write(
        plugin.join("hooks.json"),
        serde_json::json!({
            "agy-fast-snapshot": {
                "SessionStart": [{ "type": "command", "command": hook_cmd, "timeout": 5 }]
            }
        })
        .to_string(),
    )?;
    std::fs::write(plugin.join("rules/AGENTS.md"), "# rules\n")?;

    // Standalone read-only doctor (trusted_target_bin = None) must refuse the project-local binary.
    let untrusted_opts = agy_fast::phase2::installer::doctor::DoctorOptions {
        workspace_dir: project.clone(),
        project_dir: Some(project.clone()),
        trusted_target_bin: None,
        skip_bin_shims: true,
        ..agy_fast::phase2::installer::doctor::DoctorOptions::default()
    };
    let untrusted_res =
        agy_fast::phase2::installer::doctor::run_doctor(&plugin, true, &untrusted_opts)?;
    assert!(
        !untrusted_res.ok,
        "standalone doctor --project must reject an unverified project-local binary"
    );

    // Post-update doctor with a mismatched SHA-256 pin must refuse a swapped binary.
    let bad_pin_opts = agy_fast::phase2::installer::doctor::DoctorOptions {
        workspace_dir: project.clone(),
        project_dir: Some(project.clone()),
        trusted_target_bin: Some(bin_dst.clone()),
        trusted_target_sha256: Some("0".repeat(64)),
        skip_bin_shims: true,
        ..agy_fast::phase2::installer::doctor::DoctorOptions::default()
    };
    let bad_pin_res =
        agy_fast::phase2::installer::doctor::run_doctor(&plugin, true, &bad_pin_opts)?;
    assert!(
        !bad_pin_res.ok,
        "mismatched SHA-256 pin must reject a swapped binary"
    );

    // Post-update doctor explicitly trusts the binary it just installed.
    let trusted_opts = agy_fast::phase2::installer::doctor::DoctorOptions {
        workspace_dir: project.clone(),
        project_dir: Some(project),
        trusted_target_bin: Some(bin_dst),
        trusted_target_sha256: None,
        skip_bin_shims: true,
        ..agy_fast::phase2::installer::doctor::DoctorOptions::default()
    };
    let trusted_res =
        agy_fast::phase2::installer::doctor::run_doctor(&plugin, true, &trusted_opts)?;
    assert!(
        trusted_res.ok,
        "post-update doctor must accept the binary it just installed: {:?}",
        trusted_res.report
    );
    Ok(())
}

proptest! {
    #[cfg(unix)]
    #[test]
    fn apply_edits_preserves_bom_and_line_endings(
        prefix in "[a-z ]{0,48}",
        suffix in "[a-z ]{0,48}",
        crlf in any::<bool>(),
        bom in any::<bool>(),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build();
        prop_assert!(rt.is_ok(), "failed to build test runtime");
        let Ok(rt) = rt else { return Ok(()); };
        let tmp = tempfile::tempdir();
        prop_assert!(tmp.is_ok(), "failed to create temp dir");
        let Ok(tmp) = tmp else { return Ok(()); };

        let eol = if crlf { "\r\n" } else { "\n" };
        let mut content = String::new();
        if bom {
            content.push('\u{feff}');
        }
        content.push_str(&prefix);
        content.push_str(eol);
        content.push_str("const VALUE = TOKEN_A;");
        content.push_str(eol);
        content.push_str(&suffix);
        let seeded = std::fs::write(tmp.path().join("sample.txt"), &content);
        prop_assert!(seeded.is_ok(), "seed write failed");
        let Ok(args) = obj(json!({
            "edits": [{
                "path": "sample.txt",
                "hunks": [{ "target": "TOKEN_A", "replacement": "TOKEN_B" }]
            }]
        })) else {
            prop_assert!(false, "bad args");
            return Ok(());
        };

        let res = rt.block_on(run_apply_edits(&args, tmp.path()));
        prop_assert!(!res.is_error, "apply_edits failed: {}", res.text);
        let body = std::fs::read_to_string(tmp.path().join("sample.txt"));
        prop_assert!(body.is_ok(), "read failed");
        let Ok(body) = body else { return Ok(()); };
        prop_assert!(body.contains("TOKEN_B"));
        prop_assert!(!body.contains("TOKEN_A"));
        prop_assert_eq!(body.starts_with('\u{feff}'), bom, "BOM presence must be preserved");
        if crlf {
            prop_assert!(!body.replace("\r\n", "").contains('\n'), "CRLF must be preserved");
        }
    }

    #[cfg(unix)]
    #[test]
    fn apply_edits_failure_leaves_file_unchanged(prefix in "[a-z ]{0,48}") {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build();
        prop_assert!(rt.is_ok(), "failed to build test runtime");
        let Ok(rt) = rt else { return Ok(()); };
        let tmp = tempfile::tempdir();
        prop_assert!(tmp.is_ok(), "failed to create temp dir");
        let Ok(tmp) = tmp else { return Ok(()); };

        let content = format!("{prefix}\nkeep me\n");
        let seeded = std::fs::write(tmp.path().join("sample.txt"), &content);
        prop_assert!(seeded.is_ok(), "seed write failed");
        let Ok(args) = obj(json!({
            "edits": [{
                "path": "sample.txt",
                "hunks": [{ "target": "MISSING_SENTINEL", "replacement": "X" }]
            }]
        })) else {
            prop_assert!(false, "bad args");
            return Ok(());
        };

        let res = rt.block_on(run_apply_edits(&args, tmp.path()));
        prop_assert!(res.is_error, "missing target must fail");
        let body = std::fs::read_to_string(tmp.path().join("sample.txt"));
        prop_assert!(body.is_ok(), "read failed");
        let Ok(body) = body else { return Ok(()); };
        prop_assert_eq!(body, content);
    }

    #[test]
    fn outliners_never_panic_across_all_languages(input in ".*") {
        for ext in [
            "rs", "ts", "tsx", "js", "jsx", "go", "py", "gd", "java", "kt", "swift",
            "c", "cpp", "h", "cs", "md", "json", "jsonc", "yaml", "sql", "proto",
            "graphql", "tf", "sh", "html", "vue", "svelte", "astro", "css", "toml",
            "dockerfile",
        ] {
            let name = format!("f.{ext}");
            let _ = extract_symbols(&name, &input);
        }
    }

    #[test]
    fn glob_to_regex_never_panics(input in ".*") {
        let _ = glob_to_regex(&input);
    }

    #[test]
    fn terminal_normalization_never_panics(input in ".*") {
        let _ = normalize_terminal_output(&input);
    }
}
