use super::*;
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;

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
        obj.get("displayName").and_then(Value::as_str),
        Some("agy-fast-rs")
    );
    assert_eq!(
        obj.get("version").and_then(Value::as_str),
        Some(env!("CARGO_PKG_VERSION"))
    );
    let logo_rel = obj
        .get("logo")
        .and_then(Value::as_str)
        .ok_or("plugin.json missing logo")?;
    assert!(repo.join(logo_rel).is_file(), "logo missing: {logo_rel}");
    assert!(
        repo.join("skills/token-dashboard/SKILL.md").is_file(),
        "bundled /token-dashboard skill missing"
    );
    let prompts = obj
        .get("suggestedPrompts")
        .and_then(Value::as_array)
        .ok_or("plugin.json missing suggestedPrompts")?;
    assert!(
        !prompts.is_empty() && prompts.len() <= 3,
        "suggestedPrompts must have 1..=3 entries"
    );
    // The Antigravity app puts the chip of a plugin's only skill in front of every suggested
    // prompt, so each prompt must be a request that the bundled skill handles.
    for prompt in prompts {
        let prompt = prompt
            .as_str()
            .ok_or("suggestedPrompts entries must be strings")?;
        assert!(
            prompt.to_lowercase().contains("token dashboard"),
            "suggested prompt does not fit the token-dashboard skill: {prompt}"
        );
        assert!(
            !prompt.contains("/token-dashboard"),
            "suggested prompt repeats the skill chip that the app adds: {prompt}"
        );
        // A written report can replace an existing file, so the user must choose its path. A dot
        // inside a word marks a file name, whatever verb the prompt uses.
        assert!(
            !prompt.to_lowercase().contains("export")
                && !prompt
                    .split_whitespace()
                    .any(|word| word.trim_end_matches('.').contains('.')),
            "suggested prompt writes a file that can replace another: {prompt}"
        );
    }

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
    let skill_path = plugin_dir.join("skills/token-dashboard/SKILL.md");
    assert!(
        skill_path.is_file(),
        "installed plugin missing skills/token-dashboard/SKILL.md"
    );
    assert!(
        fs::read_to_string(&skill_path)?.contains("name: token-dashboard"),
        "installed skill missing frontmatter name"
    );
    let installed_readme = fs::read_to_string(plugin_dir.join("README.md"))?;
    assert_eq!(
        installed_readme,
        fs::read_to_string(repo.join("assets/plugin-readme.md"))?,
        "installed plugin README.md must come from assets/plugin-readme.md"
    );
    assert!(
        !installed_readme.contains("<img")
            && !installed_readme.contains("<picture")
            && !installed_readme.contains("img.shields.io"),
        "installed plugin README.md must not include raw HTML or external badge images"
    );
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
    let hook_json = run_installed_hook(
        hook_cmd,
        &plugin_dir,
        &home,
        &json!({ "cwd": plugin_dir.to_string_lossy() }),
    )?;
    assert!(
        hook_json.is_object(),
        "installed hook must emit JSON object, got: {hook_json}"
    );

    // The routing hook counts shell searches on PostToolUse and reminds on PreInvocation.
    let routing = &installed_hooks["agy-fast-routing"];
    assert_eq!(
        routing["PostToolUse"][0]["matcher"].as_str(),
        Some("run_command|call_mcp_tool|mcp_tool|mcp_agy-fast_.*")
    );
    let post_cmd = routing["PostToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .ok_or("missing installed PostToolUse routing command")?;
    let pre_cmd = routing["PreInvocation"][0]["command"]
        .as_str()
        .ok_or("missing installed PreInvocation routing command")?;
    let convo = json!({ "conversationId": "eval-install", "cwd": plugin_dir.to_string_lossy() });
    let event = |name: &str, extra: Value| {
        let mut v = convo.clone();
        if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
            o.insert("hookEventName".into(), json!(name));
            o.extend(e.clone());
        }
        v
    };
    assert_eq!(
        run_installed_hook(
            pre_cmd,
            &plugin_dir,
            &home,
            &event("PreInvocation", json!({}))
        )?,
        json!({}),
        "no reminder before any search"
    );
    let search = event(
        "PostToolUse",
        json!({ "toolCall": { "name": "run_command", "args": { "CommandLine": "rg -n foo src" } } }),
    );
    for _ in 0..3 {
        assert_eq!(
            run_installed_hook(post_cmd, &plugin_dir, &home, &search)?,
            json!({})
        );
    }
    let reminder = run_installed_hook(
        pre_cmd,
        &plugin_dir,
        &home,
        &event("PreInvocation", json!({})),
    )?;
    let text = reminder["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .ok_or_else(|| format!("expected an injected reminder, got: {reminder}"))?;
    assert!(text.contains("batch_search"), "reminder text: {text}");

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
    assert_eq!(
        doc_json["routingReminders"],
        json!({ "enabled": true, "hookInstalled": true })
    );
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
                "DST=\"${{GEMINI_HOME:-$HOME/.gemini}}/config/plugins/agy-fast\"\n",
                "case \"$1\" in\n",
                "  --version) echo '1.6.0'; exit 0 ;;\n",
                "  plugin)\n",
                "    case \"$2\" in\n",
                "      install) rm -rf \"$DST\" && mkdir -p \"$(dirname \"$DST\")\" && cp -Rp \"$3\" \"$DST\"; exit $? ;;\n",
                "      uninstall) rm -rf \"$DST\"; exit 0 ;;\n",
                "      enable|disable) exit 0 ;;\n",
                "      list) if [ -f \"$DST/plugin.json\" ]; then echo '[{{\"name\":\"agy-fast\",\"enabled\":true,\"version\":\"0.7.0\",\"source\":\"antigravity\"}}]'; else echo '[]'; fi; exit 0 ;;\n",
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
        assert_eq!(
            fs::metadata(plugin_dir.join("plugin.json"))?
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(plugin_dir.join("bin/agy-fast-mcp"))?
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert!(
            plugin_dir.join("bin/agy-fast").symlink_metadata().is_err(),
            "installed plugin dir must not contain duplicate bin/agy-fast"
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
        assert_eq!(m_doc_json["agyPluginSource"], "antigravity");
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
        assert!(agy_calls.contains("plugin install "));
        assert!(agy_calls.contains("plugin enable agy-fast"));
        assert!(agy_calls.contains("plugin uninstall agy-fast"));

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
            .status_busy_retry()?;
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

/// Runs an installed `hooks.json` command through the OS shell, as Antigravity does, and parses
/// its stdout.
fn run_installed_hook(
    hook_cmd: &str,
    plugin_dir: &Path,
    home: &Path,
    payload: &Value,
) -> Result<Value, Box<dyn std::error::Error>> {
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
        .current_dir(plugin_dir)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PLUGIN_ROOT", plugin_dir)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env_remove("AGY_FAST_ROUTING_REMINDERS")
        .env_remove("AGY_FAST_CACHE_DIR")
        .env_remove("GEMINI_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_busy_retry()?;
    if let Some(mut stdin) = hook_child.stdin.take() {
        stdin.write_all(payload.to_string().as_bytes())?;
    }
    let hook_out = hook_child.wait_with_output()?;
    if !hook_out.status.success() {
        return Err(format!(
            "installed hooks.json command failed: {}",
            String::from_utf8_lossy(&hook_out.stderr)
        )
        .into());
    }
    Ok(serde_json::from_slice(&hook_out.stdout)?)
}
