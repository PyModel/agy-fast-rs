#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use serde_json::{Value, json};

use super::{
    BIN, CLI_VERSION, TestResult, agy, global_plugin_dir, real_home, run_json, write_json,
};

fn set_exec(path: &Path) -> TestResult {
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// Shell stand-in for an installed `agy-fast-mcp` that reports an arbitrary version.
fn fake_server(version: &str) -> String {
    let tools: Vec<Value> = [
        "batch_search",
        "apply_edits",
        "read_slices",
        "quick_outline",
        "run_checks",
    ]
    .iter()
    .map(|name| {
        json!({"name": name, "description": "t", "inputSchema": {
            "type": "object", "properties": {"edits": {"type": "array"}}
        }})
    })
    .collect();
    let init = json!({"jsonrpc": "2.0", "id": 1, "result": {
        "protocolVersion": "2025-03-26", "capabilities": {"tools": {}},
        "serverInfo": {"name": "agy-fast", "version": version}
    }});
    let list = json!({"jsonrpc": "2.0", "id": 2, "result": {"tools": tools}});
    let call = json!({"jsonrpc": "2.0", "id": 3, "result": {
        "content": [{"type": "text", "text": "ok"}]
    }});
    format!(
        "#!/bin/sh\nif [ \"$1\" = session-start ]; then cat >/dev/null; echo '{{\"ok\":1}}'; exit 0; fi\n\
         while IFS= read -r line; do\n  case \"$line\" in\n\
         *'\"id\":1'*) printf '%s\\n' '{init}';;\n\
         *'\"id\":2'*) printf '%s\\n' '{list}';;\n\
         *'\"id\":3'*) printf '%s\\n' '{call}';;\n  esac\ndone\n"
    )
}

fn install_plugin(dir: &Path, manifest: &str, server: Option<&str>) -> TestResult {
    fs::create_dir_all(dir.join("bin"))?;
    fs::create_dir_all(dir.join("rules"))?;
    let bin = dir.join("bin/agy-fast-mcp");
    match server {
        Some(version) => fs::write(&bin, fake_server(version))?,
        None => {
            fs::copy(BIN, &bin)?;
        }
    }
    set_exec(&bin)?;
    write_json(
        &dir.join("plugin.json"),
        &json!({"name": "agy-fast", "version": manifest}),
    )?;
    write_json(
        &dir.join("mcp_config.json"),
        &json!({"mcpServers": {"fast": {"command": bin.to_string_lossy(), "args": []}}}),
    )?;
    write_json(
        &dir.join("hooks.json"),
        &json!({"agy-fast-snapshot": {"SessionStart": [{
            "type": "command",
            "command": format!("\"{}\" session-start", bin.to_string_lossy()),
            "timeout": 5
        }]}}),
    )?;
    fs::write(dir.join("rules/AGENTS.md"), "# rules\n")?;
    Ok(())
}

fn doctor(home: &Path) -> Result<Value, Box<dyn std::error::Error>> {
    run_json(agy(home).args(["doctor", "--json"]))
}

#[test]
fn d1_doctor_fails_when_the_configured_mcp_binary_is_older_than_the_cli() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    install_plugin(&global_plugin_dir(&home), "0.0.1", Some("0.0.1"))?;

    let rep = doctor(&home)?;
    assert_eq!(rep["mcpError"], Value::Null, "probe must run: {rep}");
    assert_eq!(rep["ok"], json!(false), "stale binary reported ok: {rep}");
    assert_eq!(
        rep["runtime"],
        json!("rust-0.0.1"),
        "runtime must name the probed mcpCommand binary, not the CLI"
    );
    assert_eq!(rep["versions"]["binary"], json!("0.0.1"));
    assert_eq!(rep["versions"]["cli"], json!(CLI_VERSION));
    assert_eq!(rep["versions"]["status"], json!("stale-binary"));

    let text = agy(&home).arg("doctor").output_busy_retry()?;
    let text = String::from_utf8_lossy(&text.stdout).into_owned();
    assert!(
        text.contains("rust v0.0.1") && text.contains("install --force"),
        "text report must show the drift and its remedy:\n{text}"
    );
    Ok(())
}

#[test]
fn d1_doctor_detects_a_stale_binary_behind_a_fresh_manifest() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    install_plugin(&global_plugin_dir(&home), CLI_VERSION, Some("0.0.1"))?;
    let rep = doctor(&home)?;
    assert_eq!(rep["ok"], json!(false), "{rep}");
    assert_eq!(rep["versions"]["status"], json!("stale-binary"));
    assert_eq!(rep["versions"]["manifest"], json!(CLI_VERSION));
    Ok(())
}

#[test]
fn d1_doctor_accepts_matching_and_newer_binaries() -> TestResult {
    for (server, expect) in [(None, "in-sync"), (Some("999.0.0"), "newer-binary")] {
        let tmp = tempfile::tempdir()?;
        let home = real_home(&tmp)?;
        let manifest = server.unwrap_or(CLI_VERSION);
        install_plugin(&global_plugin_dir(&home), manifest, server)?;
        let rep = doctor(&home)?;
        assert_eq!(rep["ok"], json!(true), "{rep}");
        assert_eq!(rep["versions"]["status"], json!(expect), "{rep}");
    }
    Ok(())
}

#[test]
fn d1_doctor_probes_copied_acp_profile_binaries() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    install_plugin(&global_plugin_dir(&home), CLI_VERSION, None)?;
    let acp = home.join(".t3/userdata/providers/antigravity/abcd1234-0000");
    install_plugin(
        &acp.join("config/plugins/agy-fast"),
        CLI_VERSION,
        Some("0.0.1"),
    )?;

    let rep = doctor(&home)?;
    let iso = &rep["isolatedProfiles"][0];
    assert_eq!(iso["status"], json!("stale"), "{rep}");
    assert_eq!(iso["binaryVersion"], json!("0.0.1"), "{rep}");
    assert_eq!(rep["ok"], json!(false), "stale ACP target reported ok");
    Ok(())
}

#[test]
fn d1_doctor_reports_an_acp_profile_whose_command_cannot_run() -> TestResult {
    for command in [
        "/opt/missing/agy-fast-mcp",
        "${PLUGIN_ROOT}/bin/agy-fast-mcp",
    ] {
        let tmp = tempfile::tempdir()?;
        let home = real_home(&tmp)?;
        install_plugin(&global_plugin_dir(&home), CLI_VERSION, None)?;
        let profile =
            home.join(".t3/userdata/providers/antigravity/abcd1234-0000/config/plugins/agy-fast");
        install_plugin(&profile, CLI_VERSION, None)?;
        write_json(
            &profile.join("mcp_config.json"),
            &json!({"mcpServers": {"fast": {"command": command, "args": []}}}),
        )?;

        let rep = doctor(&home)?;
        let iso = &rep["isolatedProfiles"][0];
        assert_eq!(iso["status"], json!("broken"), "{command}: {rep}");
        assert_eq!(iso["binaryVersion"], Value::Null, "{command}: {rep}");
        assert_eq!(rep["ok"], json!(false), "{command}: {rep}");
    }
    Ok(())
}

#[test]
fn d1_doctor_stops_every_process_of_a_probe_that_hangs() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    install_plugin(&global_plugin_dir(&home), CLI_VERSION, None)?;
    let profile =
        home.join(".t3/userdata/providers/antigravity/abcd1234-0000/config/plugins/agy-fast");
    install_plugin(&profile, CLI_VERSION, Some(CLI_VERSION))?;
    let pid_file = home.join("helper.pid");
    fs::write(
        profile.join("bin/agy-fast-mcp"),
        format!(
            "#!/bin/sh\n(while :; do sleep 1; done) &\necho $! > '{}'\nwhile :; do sleep 1; done\n",
            pid_file.display()
        ),
    )?;

    let rep = doctor(&home)?;
    assert_eq!(
        rep["isolatedProfiles"][0]["status"],
        json!("broken"),
        "{rep}"
    );
    let pid = fs::read_to_string(&pid_file)?.trim().to_owned();
    // A killed process keeps its id until the system reaps it, which takes time on a busy
    // machine. The helper never ends on its own, so one that nobody killed outlives this limit.
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let is_alive = || -> std::io::Result<bool> {
        let status = Command::new("kill").args(["-0", &pid]).status_busy_retry();
        Ok(status?.success())
    };
    let mut alive = is_alive()?;
    while alive && std::time::Instant::now() < limit {
        std::thread::sleep(std::time::Duration::from_millis(50));
        alive = is_alive()?;
    }
    if alive {
        let _ = Command::new("kill").args(["-9", &pid]).status_busy_retry();
    }
    assert!(!alive, "the probe left process {pid} running");
    Ok(())
}

#[test]
fn d1_doctor_reuses_the_global_probe_for_a_linked_acp_profile() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let global = global_plugin_dir(&home);
    install_plugin(&global, CLI_VERSION, None)?;
    let plugins = home.join(".t3/userdata/providers/antigravity/abcd1234-0000/config/plugins");
    fs::create_dir_all(&plugins)?;
    std::os::unix::fs::symlink(&global, plugins.join("agy-fast"))?;

    let rep = doctor(&home)?;
    let iso = &rep["isolatedProfiles"][0];
    assert_eq!(iso["status"], json!("ok"), "{rep}");
    assert_eq!(iso["binaryVersion"], json!(CLI_VERSION), "{rep}");
    assert_eq!(rep["ok"], json!(true), "{rep}");
    Ok(())
}
