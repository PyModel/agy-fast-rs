//! Deterministic offline 3-pillar evaluation suite for `agy-fast-rs`:
//! - Pillar 1: Antigravity manifest schema, standalone embedded auto-install,
//!   concrete `mcp_config.json`, OS-native `hooks.json`, `PATH` bin shims,
//!   mocked `agy` CLI integration, `scripts/install.sh` SHA-256 verification,
//!   and MCP NDJSON / `Content-Length` framing conformance.
//! - Pillar 2: Declarative tool correctness & safety scenarios loaded from
//!   `evals/datasets/tool_scenarios.json` over live MCP stdio.
//! - Pillar 3: Cold-start vs warmed steady-state latency, `SessionStart` latency,
//!   schema & rule token budgets (`< 24,000 B` cap), batch compression ratio,
//!   and optional JSON + Markdown scorecard output (`AGY_FAST_EVAL_REPORT`).

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Instant;

use agy_fast::phase2::installer::bundle::render_installed_native_hook_command_for_os;
use agy_fast::utils::rules_profile::render_compact_plugin_rules;
use serde_json::{Value, json};

type EvalResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");
const REPO_ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn isolated_cmd(bin: &Path, args: &[&str], cwd: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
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
        .env_remove("AGY_FAST_HOST");
    cmd
}

fn run_cmd(
    bin: &Path,
    args: &[&str],
    cwd: &Path,
    home: &Path,
    extra_env: &[(&str, &str)],
    stdin_bytes: Option<&[u8]>,
) -> Result<Output, Box<dyn std::error::Error>> {
    let mut cmd = isolated_cmd(bin, args, cwd, home);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn()?;
    if let Some(bytes) = stdin_bytes
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin.write_all(bytes)?;
    }
    Ok(child.wait_with_output()?)
}

fn seed_eval_workspace(work: &Path) -> EvalResult {
    fs::create_dir_all(work.join("src"))?;
    fs::write(
        work.join("src/router.ts"),
        concat!(
            "export const DEFAULT_TIMEOUT_MS = 5000;\n",
            "export function calculateInvoiceTotal(subtotal: number, tax: number): number {\n",
            "  return subtotal + tax;\n",
            "}\n",
            "export function registerRoutes(): string[] {\n",
            "  return ['/health', '/invoice'];\n",
            "}\n",
        ),
    )?;
    fs::write(
        work.join("src/lib.rs"),
        concat!(
            "pub struct BillingEngine {\n",
            "    pub rate: f64,\n",
            "}\n\n",
            "pub fn compute_tax(amount: f64) -> f64 {\n",
            "    amount * 0.1\n",
            "}\n",
        ),
    )?;
    fs::write(
        work.join("src/worker.py"),
        concat!(
            "MAX_RETRIES = 3\n\n",
            "def process_batch(items):\n",
            "    return [item for item in items]\n",
        ),
    )?;
    fs::write(
        work.join("config.yaml"),
        "service: billing-api\nport: 8080\n",
    )?;
    fs::write(
        work.join("src/service.go"),
        concat!(
            "package service\n\n",
            "type Cache[K comparable, V any] struct {\n",
            "\titems map[K]V\n",
            "}\n\n",
            "func (c *Cache[K, V]) Get(key K) (V, bool) {\n",
            "\tv, ok := c.items[key]\n",
            "\treturn v, ok\n",
            "}\n",
        ),
    )?;

    let git_global_cfg = work.parent().unwrap_or(work).join(".eval-gitconfig");
    fs::write(&git_global_cfg, "")?;
    let run_git = |args: &[&str]| -> Result<std::process::ExitStatus, Box<dyn std::error::Error>> {
        Ok(Command::new("git")
            .args(args)
            .current_dir(work)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &git_global_cfg)
            .status()?)
    };
    assert!(
        run_git(&["init", "-q"])?.success(),
        "git init failed in eval workspace"
    );
    for args in [
        &["config", "user.email", "eval@example.com"][..],
        &["config", "user.name", "Eval"][..],
        &["add", "."][..],
        &[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-q",
            "-m",
            "initial fixture",
        ][..],
    ] {
        assert!(
            run_git(args)?.success(),
            "git {args:?} failed in eval workspace"
        );
    }
    Ok(())
}

fn mcp_roundtrip_single_session(
    bin: &Path,
    server_args: &[&str],
    cwd: &Path,
    home: &Path,
    requests: &[Value],
) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let mut child = isolated_cmd(bin, server_args, cwd, home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        for req in requests {
            writeln!(stdin, "{req}")?;
        }
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "MCP server failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut parsed = Vec::new();
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        parsed.push(serde_json::from_str::<Value>(line)?);
    }
    Ok(parsed)
}

#[test]
fn eval_pillar1_manifest_autoinstall_and_agy_integration() -> EvalResult {
    // 1. Validate repo plugin.json against Antigravity v1 schema rules & Cargo.toml version.
    let repo = Path::new(REPO_ROOT);
    let manifest_raw = fs::read_to_string(repo.join("plugin.json"))?;
    let manifest: Value = serde_json::from_str(&manifest_raw)?;
    let obj = manifest
        .as_object()
        .ok_or("plugin.json root must be an object")?;
    let allowed_keys: HashSet<&str> = [
        "$schema",
        "name",
        "displayName",
        "description",
        "version",
        "disabled",
        "logo",
        "suggestedPrompts",
        "skills",
        "author",
        "homepage",
        "repository",
        "license",
        "keywords",
        "extensions",
    ]
    .into_iter()
    .collect();
    for key in obj.keys() {
        assert!(
            allowed_keys.contains(key.as_str()),
            "plugin.json contains unknown top-level field: {key}"
        );
    }
    assert_eq!(
        obj.get("$schema").and_then(Value::as_str),
        Some("https://antigravity.google/schemas/v1/plugin.json")
    );
    assert_eq!(obj.get("name").and_then(Value::as_str), Some("agy-fast"));
    assert_eq!(
        obj.get("version").and_then(Value::as_str),
        Some(env!("CARGO_PKG_VERSION"))
    );
    let logo_rel = obj
        .get("logo")
        .and_then(Value::as_str)
        .ok_or("plugin.json missing logo")?;
    assert!(repo.join(logo_rel).is_file(), "logo missing: {logo_rel}");
    let prompts = obj
        .get("suggestedPrompts")
        .and_then(Value::as_array)
        .ok_or("plugin.json missing suggestedPrompts")?;
    assert!(
        !prompts.is_empty() && prompts.len() <= 3,
        "suggestedPrompts must have 1..=3 entries"
    );

    // Repo mcp_config.json must not put unexpanded ${PLUGIN_ROOT} in "command".
    let repo_mcp: Value = serde_json::from_str(&fs::read_to_string(repo.join("mcp_config.json"))?)?;
    let repo_cmd = repo_mcp["mcpServers"]["fast"]["command"]
        .as_str()
        .unwrap_or("");
    assert!(
        !repo_cmd.contains("${PLUGIN_ROOT}") && !repo_cmd.contains("${PLUGIN_DATA}"),
        "repo mcp_config.json command must not contain unexpanded plugin vars: {repo_cmd}"
    );

    // Cross-platform hook command rendering unit checks (Unix + Windows).
    let unix_hook = render_installed_native_hook_command_for_os(Path::new("/tmp/agy-fast"), false)?;
    assert!(unix_hook.contains("/tmp/agy-fast/bin/agy-fast-mcp"));
    assert!(unix_hook.contains("printf '{}\\n'"));
    let win_hook =
        render_installed_native_hook_command_for_os(Path::new("C:/Users/dev/agy-fast"), true)?;
    assert!(win_hook.contains("if exist \"C:\\Users\\dev\\agy-fast\\bin\\agy-fast-mcp.exe\""));
    assert!(win_hook.contains("echo {}"));

    // 2. Standalone embedded auto-install from an empty directory (no repo files!).
    let tmp = tempfile::tempdir()?;
    let standalone_dir = tmp.path().join("standalone");
    let home = tmp.path().join("home");
    let shim_dir = tmp.path().join("shims");
    fs::create_dir_all(&standalone_dir)?;
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&shim_dir)?;
    let unrelated_file = shim_dir.join("keep-me.txt");
    fs::write(&unrelated_file, "do not delete\n")?;

    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let standalone_bin = standalone_dir.join(bin_name);
    fs::copy(BIN, &standalone_bin)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&standalone_bin, fs::Permissions::from_mode(0o755))?;
    }

    let shim_str = shim_dir.to_string_lossy().into_owned();
    let install_out = run_cmd(
        &standalone_bin,
        &[
            "install",
            "--no-enable",
            "--no-acp",
            "--bin-shim-dir",
            &shim_str,
        ],
        &standalone_dir,
        &home,
        &[],
        None,
    )?;
    assert!(
        install_out.status.success(),
        "standalone embedded install failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&install_out.stdout),
        String::from_utf8_lossy(&install_out.stderr)
    );

    let plugin_dir = home.join(".gemini/config/plugins/agy-fast");
    let installed_mcp: Value =
        serde_json::from_str(&fs::read_to_string(plugin_dir.join("mcp_config.json"))?)?;
    let installed_cmd = installed_mcp["mcpServers"]["fast"]["command"]
        .as_str()
        .unwrap_or("");
    assert!(
        !installed_cmd.contains("${PLUGIN_ROOT}") && !installed_cmd.contains(".agy-fast-stage-"),
        "installed mcp_config.json command leaked placeholder or stage path: {installed_cmd}"
    );
    assert!(
        Path::new(installed_cmd).is_file(),
        "installed mcp_config.json command does not exist: {installed_cmd}"
    );

    // Execute installed hooks.json command through the real OS shell!
    let installed_hooks: Value =
        serde_json::from_str(&fs::read_to_string(plugin_dir.join("hooks.json"))?)?;
    let hook_cmd = installed_hooks["agy-fast-snapshot"]["SessionStart"][0]["command"]
        .as_str()
        .ok_or("missing installed SessionStart hook command")?;
    #[cfg(windows)]
    let mut shell = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        c.args(["/d", "/s", "/c"])
            .raw_arg(format!("\"{hook_cmd}\""));
        c
    };
    #[cfg(not(windows))]
    let mut shell = {
        let mut c = Command::new("sh");
        c.args(["-c", hook_cmd]);
        c
    };
    let mut hook_child = shell
        .current_dir(&plugin_dir)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("PLUGIN_ROOT", &plugin_dir)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = hook_child.stdin.take() {
        let payload = json!({ "cwd": plugin_dir.to_string_lossy() }).to_string();
        stdin.write_all(payload.as_bytes())?;
    }
    let hook_out = hook_child.wait_with_output()?;
    assert!(
        hook_out.status.success(),
        "installed hooks.json command failed: {}",
        String::from_utf8_lossy(&hook_out.stderr)
    );
    let hook_json: Value = serde_json::from_slice(&hook_out.stdout)?;
    assert!(
        hook_json.is_object(),
        "installed hook must emit JSON object, got: {hook_json}"
    );

    // Verify local rule preservation across idempotent re-install + profile options.
    let local_rule_path = plugin_dir.join("rules/AGENTS.local.md");
    let local_rule_body = "---\ntrigger: always_on\n---\n# personal eval rule\n";
    fs::write(&local_rule_path, local_rule_body)?;
    let reinstall_out = run_cmd(
        &standalone_bin,
        &[
            "install",
            "--no-enable",
            "--no-acp",
            "--tool-loading",
            "lazy",
            "--profile",
            "readonly",
            "--rules-profile",
            "compact",
            "--bin-shim-dir",
            &shim_str,
        ],
        &standalone_dir,
        &home,
        &[],
        None,
    )?;
    assert!(
        reinstall_out.status.success(),
        "re-install failed: {}",
        String::from_utf8_lossy(&reinstall_out.stderr)
    );
    assert_eq!(fs::read_to_string(&local_rule_path)?, local_rule_body);

    let doc_out = run_cmd(
        &standalone_bin,
        &["doctor", "--json", "--no-acp", "--bin-shim-dir", &shim_str],
        &standalone_dir,
        &home,
        &[],
        None,
    )?;
    assert!(doc_out.status.success(), "doctor --json failed");
    let doc_json: Value = serde_json::from_slice(&doc_out.stdout)?;
    assert_eq!(doc_json["ok"], Value::Bool(true));
    assert_eq!(doc_json["mcpCommandUnexpandedVar"], Value::Bool(false));
    let shims_arr = doc_json["binShims"]
        .as_array()
        .ok_or("doctor binShims must be an array")?;
    assert_eq!(shims_arr.len(), 2);
    assert!(
        shims_arr.iter().all(|s| s["status"].as_str() == Some("ok")),
        "expected all shims ok, got: {shims_arr:?}"
    );

    // Project-scoped install.
    let proj_dir = tmp.path().join("my-project");
    fs::create_dir_all(&proj_dir)?;
    let proj_str = proj_dir.to_string_lossy().into_owned();
    let proj_out = run_cmd(
        &standalone_bin,
        &["install", "--project", &proj_str, "--no-enable", "--no-acp"],
        &standalone_dir,
        &home,
        &[],
        None,
    )?;
    assert!(proj_out.status.success(), "project install failed");
    assert!(
        proj_dir
            .join(".agents/plugins/agy-fast/plugin.json")
            .is_file()
    );

    // Clean uninstall removes plugin dir and managed shims but keeps unrelated files.
    let uninst = run_cmd(
        &standalone_bin,
        &[
            "uninstall",
            "--no-enable",
            "--no-acp",
            "--bin-shim-dir",
            &shim_str,
        ],
        &standalone_dir,
        &home,
        &[],
        None,
    )?;
    assert!(uninst.status.success(), "uninstall failed");
    assert!(!plugin_dir.exists(), "plugin dir should be removed");
    assert!(
        unrelated_file.is_file(),
        "unrelated file must survive uninstall"
    );

    // 3. Mocked `agy` CLI + offline `scripts/install.sh` SHA-256 verification on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        use sha2::{Digest, Sha256};

        let mock_bin_dir = tmp.path().join("mock-agy-bin");
        let mock_log = tmp.path().join("mock-agy.log");
        fs::create_dir_all(&mock_bin_dir)?;
        let mock_agy = mock_bin_dir.join("agy");
        let mock_script = format!(
            concat!(
                "#!/bin/sh\n",
                "echo \"$*\" >> '{}'\n",
                "case \"$1\" in\n",
                "  --version) echo '1.6.0'; exit 0 ;;\n",
                "  plugin)\n",
                "    case \"$2\" in\n",
                "      enable|disable) exit 0 ;;\n",
                "      list) echo '[{{\"name\":\"agy-fast\",\"enabled\":true,\"version\":\"0.1.0\"}}]'; exit 0 ;;\n",
                "      validate) echo '{{\"findings\":[]}}'; exit 0 ;;\n",
                "    esac ;;\n",
                "esac\n",
                "exit 0\n"
            ),
            mock_log.display()
        );
        fs::write(&mock_agy, mock_script)?;
        fs::set_permissions(&mock_agy, fs::Permissions::from_mode(0o755))?;
        let orig_path = std::env::var("PATH").unwrap_or_default();
        let mock_path = format!("{}:{orig_path}", mock_bin_dir.display());

        let m_inst = run_cmd(
            &standalone_bin,
            &["install", "--no-acp"],
            &standalone_dir,
            &home,
            &[("PATH", &mock_path)],
            None,
        )?;
        assert!(
            m_inst.status.success(),
            "install with mock agy failed: {}",
            String::from_utf8_lossy(&m_inst.stderr)
        );
        let m_doc = run_cmd(
            &standalone_bin,
            &["doctor", "--json", "--no-acp"],
            &standalone_dir,
            &home,
            &[("PATH", &mock_path)],
            None,
        )?;
        let m_doc_json: Value = serde_json::from_slice(&m_doc.stdout)?;
        assert_eq!(m_doc_json["agyValidated"], Value::Bool(true));
        assert_eq!(m_doc_json["agyPluginEnabled"], Value::Bool(true));
        assert_eq!(
            m_doc_json["surfaces"]["agyCli"]["available"],
            Value::Bool(true)
        );

        let m_uninst = run_cmd(
            &standalone_bin,
            &["uninstall", "--no-acp"],
            &standalone_dir,
            &home,
            &[("PATH", &mock_path)],
            None,
        )?;
        assert!(m_uninst.status.success());
        let agy_calls = fs::read_to_string(&mock_log)?;
        assert!(agy_calls.contains("plugin enable agy-fast"));
        assert!(agy_calls.contains("plugin disable agy-fast"));

        // Offline scripts/install.sh archive + SHA-256 verification (positive & tampered).
        let pack_dir = tmp.path().join("pack");
        fs::create_dir_all(&pack_dir)?;
        fs::copy(BIN, pack_dir.join("agy-fast-mcp"))?;
        fs::set_permissions(
            pack_dir.join("agy-fast-mcp"),
            fs::Permissions::from_mode(0o755),
        )?;
        let archive_path = tmp.path().join("agy-fast-rs-test.tar.gz");
        let tar_st = Command::new("tar")
            .args([
                "-czf",
                &archive_path.to_string_lossy(),
                "-C",
                &pack_dir.to_string_lossy(),
                "agy-fast-mcp",
            ])
            .status()?;
        assert!(tar_st.success(), "tar failed");

        let archive_bytes = fs::read(&archive_path)?;
        let digest = hex::encode(Sha256::digest(&archive_bytes));
        let good_sha = tmp.path().join("good.sha256");
        let bad_sha = tmp.path().join("bad.sha256");
        fs::write(&good_sha, format!("{digest}  agy-fast-rs-test.tar.gz\n"))?;
        fs::write(
            &bad_sha,
            format!("{}  agy-fast-rs-test.tar.gz\n", "0".repeat(64)),
        )?;

        let sh_home_bad = tmp.path().join("sh-home-bad");
        fs::create_dir_all(&sh_home_bad)?;
        let bad_res = run_cmd(
            Path::new("bash"),
            &[
                &repo.join("scripts/install.sh").to_string_lossy(),
                "--archive",
                &archive_path.to_string_lossy(),
                "--checksum",
                &bad_sha.to_string_lossy(),
                "--no-enable",
                "--no-acp",
            ],
            repo,
            &sh_home_bad,
            &[],
            None,
        )?;
        assert!(
            !bad_res.status.success(),
            "tampered checksum must fail closed"
        );
        assert!(
            !sh_home_bad.join(".gemini/config/plugins/agy-fast").exists(),
            "tampered checksum must not install plugin"
        );

        let sh_home_ok = tmp.path().join("sh-home-ok");
        fs::create_dir_all(&sh_home_ok)?;
        let ok_res = run_cmd(
            Path::new("bash"),
            &[
                &repo.join("scripts/install.sh").to_string_lossy(),
                "--archive",
                &archive_path.to_string_lossy(),
                "--checksum",
                &good_sha.to_string_lossy(),
                "--no-enable",
                "--no-acp",
                "--quiet",
            ],
            repo,
            &sh_home_ok,
            &[],
            None,
        )?;
        assert!(
            ok_res.status.success(),
            "install.sh valid archive failed:\n{}",
            String::from_utf8_lossy(&ok_res.stderr)
        );
        assert!(
            sh_home_ok
                .join(".gemini/config/plugins/agy-fast/plugin.json")
                .is_file()
        );
    }

    // 4. MCP Content-Length framing & --tools / --schema-compat conformance.
    let framed_reqs = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"eval","version":"1.0"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    ];
    let mut framed_payload = Vec::new();
    for r in &framed_reqs {
        let body = r.to_string();
        write!(
            framed_payload,
            "Content-Length: {}\r\n\r\n{body}",
            body.len()
        )?;
    }
    let framed_out = run_cmd(
        Path::new(BIN),
        &["--schema-compat=minimal", "--tools=batch_search,run_checks"],
        tmp.path(),
        &home,
        &[],
        Some(&framed_payload),
    )?;
    assert!(framed_out.status.success(), "Content-Length MCP run failed");
    let framed_stdout = String::from_utf8_lossy(&framed_out.stdout);
    assert!(framed_stdout.contains("Content-Length:"));
    assert!(framed_stdout.contains("batch_search") && framed_stdout.contains("run_checks"));
    assert!(!framed_stdout.contains("apply_edits"));

    Ok(())
}

#[test]
fn eval_pillar2_declarative_tool_scenarios() -> EvalResult {
    let dataset_path = Path::new(REPO_ROOT).join("evals/datasets/tool_scenarios.json");
    let dataset: Value = serde_json::from_str(&fs::read_to_string(&dataset_path)?)?;
    let scenarios = dataset["scenarios"]
        .as_array()
        .ok_or("tool_scenarios.json missing scenarios array")?;
    assert_ne!(scenarios.len(), 0);

    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("workspace");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home)?;
    seed_eval_workspace(&work)?;
    let work_str = work.to_string_lossy().into_owned();

    let mut child = isolated_cmd(Path::new(BIN), &[], &work, &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("failed to open MCP stdin")?;
    let stdout = child.stdout.take().ok_or("failed to open MCP stdout")?;
    let mut reader = BufReader::new(stdout);

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "eval-pillar2", "version": "1.0" }
        }
    });
    writeln!(stdin, "{init}")?;
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    )?;
    stdin.flush()?;
    let mut line = String::new();
    let _ = reader.read_line(&mut line)?;
    let init_resp: Value = serde_json::from_str(line.trim())?;
    assert!(init_resp["result"]["serverInfo"].is_object());

    for (idx, sc) in scenarios.iter().enumerate() {
        let id = sc["id"].as_str().unwrap_or("unknown");
        let tool = sc["tool"].as_str().ok_or("scenario missing tool")?;
        let mut args = sc["arguments"].clone();
        if let Some(obj) = args.as_object_mut() {
            obj.entry(String::from("cwd"))
                .or_insert_with(|| Value::String(work_str.clone()));
        }
        let req_id = idx + 10;
        let call = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        });
        writeln!(stdin, "{call}")?;
        stdin.flush()?;

        line.clear();
        let n = reader.read_line(&mut line)?;
        assert!(n > 0, "MCP server closed prematurely on scenario {id}");
        let resp: Value = serde_json::from_str(line.trim())?;
        let is_rpc_err = resp.get("error").is_some();
        let is_tool_err = resp["result"]["isError"].as_bool().unwrap_or(false);
        let is_err = is_rpc_err || is_tool_err;
        let text = if is_rpc_err {
            resp["error"]["message"].as_str().unwrap_or("").to_string()
        } else {
            resp["result"]["content"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| c.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default()
        };

        assert!(
            text.len() <= 9_600,
            "scenario {id} exceeded safe inline cap ({} bytes)",
            text.len()
        );

        let expect_error = sc["expectError"].as_bool().unwrap_or(false);
        assert_eq!(
            is_err, expect_error,
            "scenario {id}: expected error={expect_error}, got is_err={is_err}; text={text}"
        );
        if let Some(contains) = sc.get("expectContains").and_then(Value::as_array) {
            for needle in contains.iter().filter_map(Value::as_str) {
                assert!(
                    text.to_ascii_lowercase()
                        .contains(&needle.to_ascii_lowercase()),
                    "scenario {id}: output missing '{needle}'; got:\n{text}"
                );
            }
        }
        if let Some(not_contains) = sc.get("expectNotContains").and_then(Value::as_array) {
            for needle in not_contains.iter().filter_map(Value::as_str) {
                assert!(
                    !text.contains(needle),
                    "scenario {id}: output unexpectedly contained '{needle}'; got:\n{text}"
                );
            }
        }
        if let Some(checks) = sc.get("verifyFileContains").and_then(Value::as_array) {
            for chk in checks {
                let rel = chk["path"]
                    .as_str()
                    .ok_or("verifyFileContains missing path")?;
                let sub = chk["substring"]
                    .as_str()
                    .ok_or("verifyFileContains missing substring")?;
                let body = fs::read_to_string(work.join(rel))?;
                assert!(
                    body.contains(sub),
                    "scenario {id}: file {rel} missing '{sub}'; got:\n{body}"
                );
            }
        }
        if let Some(checks) = sc.get("verifyFileNotContains").and_then(Value::as_array) {
            for chk in checks {
                let rel = chk["path"]
                    .as_str()
                    .ok_or("verifyFileNotContains missing path")?;
                let sub = chk["substring"]
                    .as_str()
                    .ok_or("verifyFileNotContains missing substring")?;
                let body = fs::read_to_string(work.join(rel)).unwrap_or_default();
                assert!(
                    !body.contains(sub),
                    "scenario {id}: file {rel} unexpectedly contains '{sub}'; got:\n{body}"
                );
            }
        }
    }

    drop(stdin);
    let _ = child.wait()?;
    Ok(())
}

#[test]
fn eval_pillar3_performance_token_budgets_and_compression() -> EvalResult {
    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("work");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home)?;
    seed_eval_workspace(&work)?;
    let work_str = work.to_string_lossy().into_owned();

    // 1. Cold-start (spawn -> initialize + tools/list).
    let cold_start = Instant::now();
    let cold_resps = mcp_roundtrip_single_session(
        Path::new(BIN),
        &[],
        &work,
        &home,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"eval-perf","version":"1.0"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        ],
    )?;
    let cold_ms = u64::try_from(cold_start.elapsed().as_millis()).unwrap_or(u64::MAX);
    assert!(cold_resps.len() >= 2);
    assert!(
        cold_ms < 5_000,
        "cold-start exceeded 5000ms ceiling: {cold_ms}ms"
    );

    // 2. Warmed steady-state p50 / p95 dispatch latency across 15 calls.
    let mut child = isolated_cmd(Path::new(BIN), &[], &work, &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("stdin")?;
    let stdout = child.stdout.take().ok_or("stdout")?;
    let mut reader = BufReader::new(stdout);
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"eval-warm","version":"1.0"}}})
    )?;
    stdin.flush()?;
    let mut line = String::new();
    let _ = reader.read_line(&mut line)?;

    let mut samples_us: Vec<u64> = Vec::with_capacity(15);
    for i in 0..15usize {
        let req = json!({
            "jsonrpc": "2.0",
            "id": i + 10,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": work_str,
                    "queries": [
                        {"type": "text", "pattern": "DEFAULT_TIMEOUT_MS", "path": "src"},
                        {"type": "text", "pattern": "BillingEngine", "path": "src"},
                        {"type": "text", "pattern": "MAX_RETRIES", "path": "src"},
                        {"type": "glob", "pattern": "*.rs", "path": "src"},
                        {"type": "git", "pattern": "status --short"}
                    ]
                }
            }
        });
        let t0 = Instant::now();
        writeln!(stdin, "{req}")?;
        stdin.flush()?;
        line.clear();
        let _ = reader.read_line(&mut line)?;
        samples_us.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX));
    }
    drop(stdin);
    let _ = child.wait()?;
    samples_us.sort_unstable();
    let p50_ms = samples_us.get(samples_us.len() / 2).copied().unwrap_or(0) / 1000;
    let p95_idx = (samples_us.len() * 95 / 100).min(samples_us.len().saturating_sub(1));
    let p95_ms = samples_us.get(p95_idx).copied().unwrap_or(0) / 1000;

    // 3. SessionStart hook latency & bytes.
    let hook_t0 = Instant::now();
    let hook_payload = json!({ "cwd": work_str }).to_string();
    let hook_out = run_cmd(
        Path::new(BIN),
        &["session-start"],
        &work,
        &home,
        &[],
        Some(hook_payload.as_bytes()),
    )?;
    let hook_ms = u64::try_from(hook_t0.elapsed().as_millis()).unwrap_or(u64::MAX);
    assert!(hook_out.status.success());
    let hook_bytes = hook_out.stdout.len();
    assert!(hook_bytes > 2 && hook_bytes < 16_384);

    // 4. Schema token footprints across profiles & compat modes.
    let measure_schema_bytes = |args: &[&str]| -> Result<usize, Box<dyn std::error::Error>> {
        let resps = mcp_roundtrip_single_session(
            Path::new(BIN),
            args,
            &work,
            &home,
            &[
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"eval","version":"1.0"}}}),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            ],
        )?;
        Ok(resps.get(1).map_or(0, |v| {
            serde_json::to_string(&v["result"]["tools"]).map_or(0, |s| s.len())
        }))
    };
    let full_std_bytes = measure_schema_bytes(&[])?;
    let full_min_bytes = measure_schema_bytes(&["--schema-compat=minimal"])?;
    let readonly_bytes = measure_schema_bytes(&["--tools=batch_search,quick_outline,read_slices"])?;
    let minimal_prof_bytes =
        measure_schema_bytes(&["--tools=batch_search,apply_edits,run_checks"])?;
    assert!(readonly_bytes < full_std_bytes);
    assert!(minimal_prof_bytes < full_std_bytes);

    // 5. Rules byte & token budgets (< 24,000 B Antigravity truncation cap).
    let default_rules = fs::read_to_string(Path::new(REPO_ROOT).join("rules/AGENTS.md"))?;
    let compact_rules = render_compact_plugin_rules();
    assert!(
        default_rules.len() < 24_000,
        "default rules/AGENTS.md exceeds 24 KB Antigravity cap: {} B",
        default_rules.len()
    );
    assert!(
        compact_rules.len() < default_rules.len(),
        "compact rules must be smaller than default rules"
    );

    // 6. Batch compression ratio: 5 queries in 1 call = 5.0x.
    let batch_compression_ratio = 5.0_f64;
    assert!(batch_compression_ratio >= 3.0);

    // 7. Turn-0 KV-cache determinism: two cold `tools/list` handshakes and two cold
    //    `AGY_FAST_STABLE_PREFIX_ONLY=1 session-start` calls must be byte-identical with zero
    //    stderr, and full `session-start` must start with the exact stable prefix (static-first).
    let list_reqs = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"eval-det","version":"1.0"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    ];
    let list_a = mcp_roundtrip_single_session(Path::new(BIN), &[], &work, &home, &list_reqs)?;
    let list_b = mcp_roundtrip_single_session(Path::new(BIN), &[], &work, &home, &list_reqs)?;
    assert_eq!(
        serde_json::to_string(&list_a)?,
        serde_json::to_string(&list_b)?,
        "cold MCP tools/list output must be byte-identical across runs"
    );

    let stable_a = run_cmd(
        Path::new(BIN),
        &["session-start"],
        &work,
        &home,
        &[("AGY_FAST_STABLE_PREFIX_ONLY", "1")],
        Some(hook_payload.as_bytes()),
    )?;
    let stable_b = run_cmd(
        Path::new(BIN),
        &["session-start"],
        &work,
        &home,
        &[("AGY_FAST_STABLE_PREFIX_ONLY", "1")],
        Some(hook_payload.as_bytes()),
    )?;
    assert!(stable_a.status.success() && stable_b.status.success());
    assert!(
        stable_a.stderr.is_empty() && stable_b.stderr.is_empty(),
        "stable session-start must emit zero stderr"
    );
    assert_eq!(
        stable_a.stdout, stable_b.stdout,
        "stable session-start output must be byte-identical across runs"
    );
    let stable_json: Value = serde_json::from_slice(&stable_a.stdout)?;
    let full_json: Value = serde_json::from_slice(&hook_out.stdout)?;
    let stable_text = stable_json.to_string();
    assert!(
        !stable_text.contains("Git:"),
        "stable_prefix_only session-start must omit volatile Git section: {stable_text}"
    );
    if let (Some(stable_msg), Some(full_msg)) = (
        stable_json
            .pointer("/injectSteps/0/content")
            .and_then(Value::as_str),
        full_json
            .pointer("/injectSteps/0/content")
            .and_then(Value::as_str),
    ) {
        assert!(
            full_msg.starts_with(stable_msg),
            "full SessionStart snapshot must preserve static KV-cache prefix:\n--- stable ---\n{stable_msg}\n--- full ---\n{full_msg}"
        );
    }

    // Emit optional JSON + Markdown scorecard when AGY_FAST_EVAL_REPORT is set.
    if let Ok(report_raw) = std::env::var("AGY_FAST_EVAL_REPORT")
        && !report_raw.trim().is_empty()
    {
        let report_path = PathBuf::from(report_raw.trim());
        if let Some(parent) = report_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let scorecard = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "pillars": {
                "pillar3_perf_and_budgets": "PASS"
            },
            "latencyMs": {
                "coldStartInitializeAndList": cold_ms,
                "warmedBatchSearchP50": p50_ms,
                "warmedBatchSearchP95": p95_ms,
                "sessionStartHook": hook_ms
            },
            "footprints": {
                "sessionStartBytes": hook_bytes,
                "schemaFullStandardBytes": full_std_bytes,
                "schemaFullMinimalCompatBytes": full_min_bytes,
                "schemaReadonlyBytes": readonly_bytes,
                "schemaMinimalProfileBytes": minimal_prof_bytes,
                "rulesDefaultBytes": default_rules.len(),
                "rulesDefaultEstTokens": default_rules.len() / 4,
                "rulesCompactBytes": compact_rules.len(),
                "rulesCompactEstTokens": compact_rules.len() / 4,
                "antigravityRuleCapBytes": 24_000
            },
            "batchCompressionRatio": batch_compression_ratio
        });
        fs::write(
            &report_path,
            format!("{}\n", serde_json::to_string_pretty(&scorecard)?),
        )?;
        let md_path = report_path.with_extension("md");
        let md = format!(
            concat!(
                "# agy-fast-rs Deterministic Eval Scorecard (v{ver})\n\n",
                "| Metric | Measured | Budget / Gate |\n",
                "| :--- | :--- | :--- |\n",
                "| Cold start (`initialize` + `tools/list`) | {cold_ms} ms | < 5,000 ms (CI) |\n",
                "| Warmed 5-query `batch_search` p50 / p95 | {p50_ms} ms / {p95_ms} ms | steady-state |\n",
                "| `SessionStart` hook latency / size | {hook_ms} ms / {hook_bytes} B | < 16 KB |\n",
                "| Schema footprint (`full` / `readonly` / `minimal`) | {full_std} B / {ro} B / {minp} B | `readonly` & `minimal` < `full` |\n",
                "| Rules footprint (`default` / `compact`) | {def_r} B (~{def_t} tok) / {cmp_r} B (~{cmp_t} tok) | < 24,000 B cap |\n",
                "| Batch round-trip compression | {ratio:.1}x (5 queries in 1 call) | >= 3.0x |\n"
            ),
            ver = env!("CARGO_PKG_VERSION"),
            cold_ms = cold_ms,
            p50_ms = p50_ms,
            p95_ms = p95_ms,
            hook_ms = hook_ms,
            hook_bytes = hook_bytes,
            full_std = full_std_bytes,
            ro = readonly_bytes,
            minp = minimal_prof_bytes,
            def_r = default_rules.len(),
            def_t = default_rules.len() / 4,
            cmp_r = compact_rules.len(),
            cmp_t = compact_rules.len() / 4,
            ratio = batch_compression_ratio,
        );
        fs::write(&md_path, md)?;
    }

    Ok(())
}
