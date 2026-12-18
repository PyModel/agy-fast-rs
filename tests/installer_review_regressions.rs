//! Targeted offline regression tests for PR #6 review findings across
//! `shims`, `bundle`, `rules`, `doctor`, `agy_cli`, `mcp_config`, `install`, and `scripts/install.sh`.

use std::fs;
use std::path::Path;
use std::process::Command;

use agy_fast::phase2::installer::agy_cli::{AgyPluginEntry, AgyProbe, detect_antigravity_surfaces};
use agy_fast::phase2::installer::bundle::{
    apply_native_install_paths, render_installed_native_hook_command_for_os,
};
use agy_fast::phase2::installer::mcp_config::{
    apply_tool_loading_to_copied_plugin_dir, resolve_mcp_entry_posix,
};
use agy_fast::phase2::installer::parse_args;
use agy_fast::phase2::installer::rules::apply_rules_profile_to_copied_plugin_dir;
use agy_fast::phase2::installer::shims::{
    extract_windows_shim_target, has_owned_bin_shims, inspect_bin_shims, remove_bin_shims,
    render_windows_cmd_shim, sync_bin_shims,
};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn place_fake_native_binary(plugin_dir: &Path) -> TestResult {
    let bin_dir = plugin_dir.join("bin");
    fs::create_dir_all(&bin_dir)?;
    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let dst = bin_dir.join(bin_name);
    fs::copy(BIN, &dst)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

#[test]
fn windows_cmd_shim_escapes_percent_signs_and_roundtrips() -> TestResult {
    for raw in [
        r"C:\Users\100%dev\agy-fast\bin\agy-fast-mcp.exe",
        r"C:\Users\%TEMP%\agy-fast\bin\agy-fast-mcp.exe",
    ] {
        let p = Path::new(raw);
        for invoke_as_installer in [false, true] {
            let rendered = render_windows_cmd_shim(p, invoke_as_installer)?;
            let expected_escaped = raw.replace('%', "%%");
            assert!(
                rendered.contains(&format!("\"{expected_escaped}\" %*")),
                "missing escaped path in rendered shim:\n{rendered}"
            );
            let extracted = extract_windows_shim_target(&rendered)
                .ok_or("failed to extract target from rendered shim")?;
            assert_eq!(extracted, p);
        }
    }
    Ok(())
}

#[test]
fn shims_enforce_ownership_preflight_and_sibling_isolation() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let plugin_a = tmp.path().join("agy-fast");
    let plugin_b = tmp.path().join("agy-fast-2");
    let shim_dir = tmp.path().join("shims");
    fs::create_dir_all(&shim_dir)?;
    place_fake_native_binary(&plugin_a)?;
    place_fake_native_binary(&plugin_b)?;

    // Install shims for plugin_a.
    let installed_a = sync_bin_shims(&plugin_a, &shim_dir, true)?;
    assert_eq!(installed_a.len(), 2);
    assert!(has_owned_bin_shims(&plugin_a, &shim_dir.to_string_lossy()));
    assert!(!has_owned_bin_shims(&plugin_b, &shim_dir.to_string_lossy()));

    // Installing plugin_b into the same shim dir must refuse (not steal plugin_a's shims).
    let steal = sync_bin_shims(&plugin_b, &shim_dir, true);
    assert!(steal.is_err(), "plugin_b must not steal plugin_a's shims");

    // Inspecting from plugin_b must report unmanaged (never stale).
    let inspect_b = inspect_bin_shims(&plugin_b, &shim_dir.to_string_lossy());
    assert!(
        inspect_b
            .iter()
            .all(|item| item["status"].as_str() == Some("unmanaged")),
        "expected unmanaged for foreign shims, got: {inspect_b:?}"
    );

    // Removing shims for plugin_b must not touch plugin_a's shims.
    let removed_b = remove_bin_shims(&plugin_b, &shim_dir.to_string_lossy(), true)?;
    assert_eq!(removed_b.len(), 0);
    assert!(has_owned_bin_shims(&plugin_a, &shim_dir.to_string_lossy()));

    // Preflight conflict on the second shim prevents partial write of the first shim.
    let shim_dir_2 = tmp.path().join("shims-preflight");
    fs::create_dir_all(&shim_dir_2)?;
    let second_name = if cfg!(windows) {
        "agy-fast.cmd"
    } else {
        "agy-fast"
    };
    let first_name = if cfg!(windows) {
        "agy-fast-mcp.cmd"
    } else {
        "agy-fast-mcp"
    };
    fs::write(shim_dir_2.join(second_name), "unmanaged user tool\n")?;
    let conflict = sync_bin_shims(&plugin_a, &shim_dir_2, true);
    assert!(conflict.is_err(), "preflight must reject conflict");
    assert!(
        !shim_dir_2.join(first_name).exists(),
        "first shim must not be written when second shim conflicts"
    );

    Ok(())
}

#[test]
fn bundle_apply_native_paths_fails_closed_and_unix_hook_has_no_path_fallback() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let bad_dir = tmp.path().join("bad");
    fs::create_dir_all(&bad_dir)?;
    fs::write(bad_dir.join("mcp_config.json"), r#"{"mcpServers":{}}"#)?;
    fs::write(bad_dir.join("hooks.json"), "{}")?;
    assert!(
        apply_native_install_paths(&bad_dir, &bad_dir, None).is_err(),
        "missing mcpServers.fast must fail closed"
    );

    fs::write(
        bad_dir.join("mcp_config.json"),
        r#"{"mcpServers":{"fast":{"command":"agy-fast-mcp","args":[]}}}"#,
    )?;
    fs::write(bad_dir.join("hooks.json"), "{invalid json")?;
    assert!(
        apply_native_install_paths(&bad_dir, &bad_dir, None).is_err(),
        "malformed hooks.json must fail closed"
    );

    let unix_hook = render_installed_native_hook_command_for_os(Path::new("/opt/agy-fast"), false)?;
    assert!(
        !unix_hook.contains("command -v"),
        "installed Unix hook must not fall back to arbitrary PATH binaries: {unix_hook}"
    );
    assert!(unix_hook.contains("[ -f \"$d/plugin.json\" ]"));
    Ok(())
}

#[test]
fn rules_preserve_unreadable_default_backup_and_report_error() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let plugin = tmp.path().join("plugin");
    fs::create_dir_all(plugin.join("rules"))?;
    fs::create_dir_all(plugin.join("scripts"))?;
    fs::write(plugin.join("plugin.json"), r#"{"name":"agy-fast"}"#)?;
    fs::write(
        plugin.join("rules/AGENTS.md"),
        "<!-- agy-fast:rules-profile=compact -->\n# compact\n",
    )?;
    // Invalid UTF-8 bytes make the existing backup unreadable as UTF-8 text.
    let backup = plugin.join("scripts/.rules-default.md");
    fs::write(&backup, [0xff_u8, 0xfe_u8, 0x00_u8])?;

    let res = apply_rules_profile_to_copied_plugin_dir(&plugin, "default", None);
    assert!(
        res.is_err(),
        "unreadable .rules-default.md must return error instead of substituting embedded rules"
    );
    assert!(
        backup.is_file(),
        "unreadable .rules-default.md backup must be preserved"
    );
    Ok(())
}

#[test]
fn surfaces_distinguish_failed_or_skipped_query_from_unregistered() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let probe = AgyProbe {
        available: true,
        version: Some(String::from("1.6.0")),
    };

    let skipped = detect_antigravity_surfaces(tmp.path(), &probe, None, &[]);
    assert_eq!(skipped["agyCli"]["pluginRegistered"], Value::Null);

    let failed_q: Result<Option<AgyPluginEntry>, String> = Err(String::from("timeout"));
    let failed = detect_antigravity_surfaces(tmp.path(), &probe, Some(&failed_q), &[]);
    assert_eq!(failed["agyCli"]["pluginRegistered"], Value::Null);

    let absent_q: Result<Option<AgyPluginEntry>, String> = Ok(None);
    let absent = detect_antigravity_surfaces(tmp.path(), &probe, Some(&absent_q), &[]);
    assert_eq!(absent["agyCli"]["pluginRegistered"], Value::Bool(false));

    let present_q: Result<Option<AgyPluginEntry>, String> = Ok(Some(AgyPluginEntry {
        name: String::from("agy-fast"),
        enabled: true,
        version: Some(String::from("0.1.0")),
        path: None,
    }));
    let present = detect_antigravity_surfaces(tmp.path(), &probe, Some(&present_q), &[]);
    assert_eq!(present["agyCli"]["pluginRegistered"], Value::Bool(true));
    assert_eq!(present["agyCli"]["pluginEnabled"], Value::Bool(true));
    Ok(())
}

#[test]
fn mcp_config_rejects_directory_as_binary_and_safely_migrates_legacy_node_args() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let plugin = tmp.path().join("plugin");
    fs::create_dir_all(plugin.join("bin"))?;
    fs::write(plugin.join("plugin.json"), r#"{"name":"agy-fast"}"#)?;

    // Directory at native binary path must not count as an executable file.
    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    fs::create_dir_all(plugin.join("bin").join(bin_name))?;
    let opts = parse_args(&[
        String::from("mcp-config"),
        String::from("--target"),
        plugin.to_string_lossy().into_owned(),
    ])?;
    let (_, exists) = resolve_mcp_entry_posix(&opts);
    assert!(
        !exists,
        "directory at binary path must not be treated as executable"
    );

    // Replace directory with real binary to test legacy node arg migration.
    fs::remove_dir(plugin.join("bin").join(bin_name))?;
    place_fake_native_binary(&plugin)?;

    // (a) Recognized .mjs entry script is stripped when switching from node -> native binary.
    fs::write(
        plugin.join("mcp_config.json"),
        json!({
            "mcpServers": {
                "fast": {
                    "command": "node",
                    "args": ["${PLUGIN_ROOT}/dist/mcp-server.mjs"]
                }
            }
        })
        .to_string(),
    )?;
    let res = apply_tool_loading_to_copied_plugin_dir(&plugin, "lazy", "full", None)?;
    assert!(res.applied);
    let after: Value = serde_json::from_str(&fs::read_to_string(plugin.join("mcp_config.json"))?)?;
    assert_ne!(after["mcpServers"]["fast"]["command"], "node");
    assert_eq!(after["mcpServers"]["fast"]["args"], json!([]));

    // (b) Unrecognized positional script keeps node command & args intact.
    fs::write(
        plugin.join("mcp_config.json"),
        json!({
            "mcpServers": {
                "fast": {
                    "command": "node",
                    "args": ["/custom/wrapper.cjs", "--flag"]
                }
            }
        })
        .to_string(),
    )?;
    let res2 = apply_tool_loading_to_copied_plugin_dir(&plugin, "lazy", "full", None)?;
    assert!(res2.applied);
    let after2: Value = serde_json::from_str(&fs::read_to_string(plugin.join("mcp_config.json"))?)?;
    assert_eq!(after2["mcpServers"]["fast"]["command"], "node");
    assert_eq!(
        after2["mcpServers"]["fast"]["args"],
        json!(["/custom/wrapper.cjs", "--flag"])
    );

    Ok(())
}

#[test]
fn uninstall_cleans_owned_shims_even_when_plugin_dir_is_already_absent() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let plugin = tmp.path().join("custom-plugin");
    let shim_dir = tmp.path().join("shims");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&shim_dir)?;
    place_fake_native_binary(&plugin)?;

    sync_bin_shims(&plugin, &shim_dir, true)?;
    assert!(has_owned_bin_shims(&plugin, &shim_dir.to_string_lossy()));

    // Remove the plugin directory manually first; uninstall must still remove owned shims.
    fs::remove_dir_all(&plugin)?;
    let out = Command::new(BIN)
        .args([
            "uninstall",
            "--target",
            &plugin.to_string_lossy(),
            "--bin-shim-dir",
            &shim_dir.to_string_lossy(),
            "--no-enable",
            "--no-acp",
        ])
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env_remove("AGY_FAST_INVOKED_AS")
        .output()?;
    assert!(
        out.status.success(),
        "uninstall failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!has_owned_bin_shims(&plugin, &shim_dir.to_string_lossy()));
    Ok(())
}

#[cfg(unix)]
#[test]
fn install_sh_from_source_dry_run_skips_cargo_build() -> TestResult {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Command::new("/bin/bash")
        .args([
            &repo.join("scripts/install.sh").to_string_lossy(),
            "--from-source",
            "--dry-run",
        ])
        .current_dir(repo)
        .output()?;
    assert!(
        out.status.success(),
        "install.sh --from-source --dry-run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("[dry-run] Would run: cargo build"));
    Ok(())
}
