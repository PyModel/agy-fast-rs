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
    extract_windows_shim_target, has_owned_bin_shims, inspect_bin_shims,
    probe_windows_powershell_execution_policy, remove_bin_shims, render_windows_cmd_shim,
    sync_bin_shims,
};
use agy_fast::runtime::{ParsedServerCliArgs, SERVER_VERSION, parse_mcp_server_cli_args};
use serde_json::{Value, json};
#[cfg(unix)]
use sha2::{Digest, Sha256};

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
    let expected_shim_count =
        if cfg!(windows) && probe_windows_powershell_execution_policy(None).allowed {
            4
        } else {
            2
        };
    assert_eq!(installed_a.len(), expected_shim_count);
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

#[cfg(unix)]
#[test]
fn install_sh_detects_rosetta_apple_silicon() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let mock_bin = tmp.path().join("bin");
    fs::create_dir_all(&mock_bin)?;

    let mock_uname = mock_bin.join("uname");
    fs::write(
        &mock_uname,
        "#!/bin/sh\nif [ \"$1\" = \"-s\" ]; then echo Darwin; elif [ \"$1\" = \"-m\" ]; then echo x86_64; else /usr/bin/uname \"$@\"; fi\n",
    )?;
    fs::set_permissions(&mock_uname, fs::Permissions::from_mode(0o755))?;

    let mock_sysctl = mock_bin.join("sysctl");
    fs::write(&mock_sysctl, "#!/bin/sh\necho 1\n")?;
    fs::set_permissions(&mock_sysctl, fs::Permissions::from_mode(0o755))?;

    let base_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    let path_env = format!("{}:{base_path}", mock_bin.display());
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));

    let out = Command::new("/bin/bash")
        .args([
            &repo.join("scripts/install.sh").to_string_lossy(),
            "--dry-run",
        ])
        .env("PATH", path_env)
        .current_dir(repo)
        .output()?;
    assert!(
        out.status.success(),
        "install.sh --dry-run failed under Rosetta mock: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("agy-fast-rs-aarch64-apple-darwin.tar.gz"),
        "expected native arm64 archive under Rosetta 2, got:\n{stdout}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn install_sh_404_diagnostics_and_releases_api_fallback_with_embedded_bundle() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let triple = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        _ => return Ok(()),
    };
    let archive_name = format!("agy-fast-rs-{triple}.tar.gz");
    let checksum_name = format!("{archive_name}.sha256");

    let tmp = tempfile::tempdir()?;
    let mock_bin = tmp.path().join("mock-bin");
    fs::create_dir_all(&mock_bin)?;

    // Keep Rosetta detection deterministic when an x86_64 test binary runs on Apple Silicon.
    let mock_sysctl = mock_bin.join("sysctl");
    fs::write(&mock_sysctl, "#!/bin/sh\necho 0\n")?;
    fs::set_permissions(&mock_sysctl, fs::Permissions::from_mode(0o755))?;

    // Pack the compiled agy-fast-mcp binary into a real tar.gz + matching .sha256.
    let stage = tmp
        .path()
        .join("stage")
        .join(format!("agy-fast-rs-{triple}"));
    fs::create_dir_all(&stage)?;
    let staged_bin = stage.join("agy-fast-mcp");
    fs::copy(BIN, &staged_bin)?;
    fs::set_permissions(&staged_bin, fs::Permissions::from_mode(0o755))?;
    let archive_path = tmp.path().join(&archive_name);
    let tar_status = Command::new("tar")
        .args([
            "-czf",
            &archive_path.to_string_lossy(),
            "-C",
            &tmp.path().join("stage").to_string_lossy(),
            &format!("agy-fast-rs-{triple}"),
        ])
        .status()?;
    assert!(tar_status.success(), "failed to pack test archive");

    let archive_bytes = fs::read(&archive_path)?;
    let sha_hex = hex::encode(Sha256::digest(&archive_bytes));
    let checksum_path = tmp.path().join(&checksum_name);
    fs::write(&checksum_path, format!("{sha_hex} *{archive_name}\n"))?;

    // Write a mock curl that serves 404 on /releases/latest/download/ and handles API + fallback.
    let mock_curl = mock_bin.join("curl");
    fs::write(
        &mock_curl,
        r#"#!/bin/sh
OUT=""
WRITE_OUT=""
URL=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) OUT="$2"; shift 2 ;;
    -w) WRITE_OUT="$2"; shift 2 ;;
    -H|--proto|--retry|--retry-delay|--connect-timeout|--max-time) shift 2 ;;
    -*) shift ;;
    *) URL="$1"; shift ;;
  esac
done
case "$URL" in
  *"/releases?per_page="*)
    if [ "$MOCK_MODE" = "empty" ]; then
      printf '[]'
    else
      printf '[{"tag_name":"v0.2.0","draft":false,"prerelease":false,"assets":[{"name":"%s"},{"name":"%s"}]}]' "$MOCK_ARCHIVE_NAME" "$MOCK_CHECKSUM_NAME"
    fi
    exit 0
    ;;
  *"/releases/latest/download/"*)
    [ -n "$WRITE_OUT" ] && printf '404'
    exit 0
    ;;
  *"/releases/download/v0.2.0/"*.sha256)
    cp "$MOCK_CHECKSUM_PATH" "$OUT"
    [ -n "$WRITE_OUT" ] && printf '200'
    exit 0
    ;;
  *"/releases/download/v0.2.0/"*)
    cp "$MOCK_ARCHIVE_PATH" "$OUT"
    [ -n "$WRITE_OUT" ] && printf '200'
    exit 0
    ;;
  *)
    [ -n "$WRITE_OUT" ] && printf '404'
    exit 0
    ;;
esac
"#,
    )?;
    fs::set_permissions(&mock_curl, fs::Permissions::from_mode(0o755))?;

    let base_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    let path_env = format!("{}:{base_path}", mock_bin.display());
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = repo.join("scripts/install.sh");

    // Case A: latest returns 404 and no published release has the asset -> actionable error.
    let empty_out = Command::new("/bin/bash")
        .arg(&script)
        .env("PATH", &path_env)
        .env("MOCK_MODE", "empty")
        .env("MOCK_ARCHIVE_NAME", &archive_name)
        .env("MOCK_CHECKSUM_NAME", &checksum_name)
        .output()?;
    assert!(
        !empty_out.status.success(),
        "expected failure when no release exists"
    );
    let stderr_a = String::from_utf8_lossy(&empty_out.stderr);
    assert!(
        stderr_a.contains("HTTP 404")
            && stderr_a.contains("https://github.com/PyModel/agy-fast-rs/releases"),
        "expected actionable 404 diagnostic, got:\n{stderr_a}"
    );

    // Case B: latest returns 404, API fallback resolves v0.2.0, and stale CWD plugin.json is ignored.
    let stale_cwd = tmp.path().join("stale-checkout");
    fs::create_dir_all(stale_cwd.join("rules"))?;
    fs::create_dir_all(stale_cwd.join("assets"))?;
    fs::write(
        stale_cwd.join("plugin.json"),
        serde_json::to_string_pretty(&json!({ "name": "agy-fast", "version": "0.0.1-stale" }))?,
    )?;
    fs::write(
        stale_cwd.join("mcp_config.json"),
        r#"{"mcpServers":{"fast":{"command":"agy-fast-mcp","args":[]}}}"#,
    )?;
    fs::write(stale_cwd.join("hooks.json"), r#"{"hooks":{}}"#)?;
    fs::write(stale_cwd.join("rules/AGENTS.md"), "# stale rules\n")?;
    fs::write(stale_cwd.join("assets/logo.svg"), "<svg/>")?;
    fs::write(stale_cwd.join("LICENSE"), "MIT\n")?;
    fs::write(stale_cwd.join("README.md"), "# stale\n")?;

    let home = tmp.path().join("home");
    let gemini_home = home.join(".gemini");
    fs::create_dir_all(&home)?;

    let fallback_out = Command::new("/bin/bash")
        .args([&script.to_string_lossy(), "--no-enable", "--no-acp"])
        .current_dir(&stale_cwd)
        .env("PATH", &path_env)
        .env("HOME", &home)
        .env("GEMINI_HOME", &gemini_home)
        .env("MOCK_MODE", "fallback")
        .env("MOCK_ARCHIVE_NAME", &archive_name)
        .env("MOCK_CHECKSUM_NAME", &checksum_name)
        .env("MOCK_ARCHIVE_PATH", &archive_path)
        .env("MOCK_CHECKSUM_PATH", &checksum_path)
        .output()?;
    assert!(
        fallback_out.status.success(),
        "expected fallback install to succeed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&fallback_out.stdout),
        String::from_utf8_lossy(&fallback_out.stderr)
    );
    let stdout_b = String::from_utf8_lossy(&fallback_out.stdout);
    assert!(
        stdout_b.contains("falling back to v0.2.0"),
        "expected fallback log message, got:\n{stdout_b}"
    );
    let installed_manifest: Value = serde_json::from_str(&fs::read_to_string(
        gemini_home.join("config/plugins/agy-fast/plugin.json"),
    )?)?;
    assert_eq!(
        installed_manifest.get("version").and_then(Value::as_str),
        Some(SERVER_VERSION),
        "expected embedded version rather than stale CWD plugin.json"
    );
    Ok(())
}

#[test]
fn mcp_server_cli_supports_version_flag() -> TestResult {
    assert_eq!(
        parse_mcp_server_cli_args(&["--version".to_string()], None),
        Ok(ParsedServerCliArgs::Version)
    );
    assert_eq!(
        parse_mcp_server_cli_args(&["-V".to_string()], None),
        Ok(ParsedServerCliArgs::Version)
    );
    let out = Command::new(BIN).arg("--version").output()?;
    assert!(
        out.status.success(),
        "agy-fast-mcp --version failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(SERVER_VERSION),
        "expected version {SERVER_VERSION} in output, got: {stdout}"
    );
    Ok(())
}
