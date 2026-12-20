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

    // Install shims for plugin_a (2 shims: agy-fast-mcp + agy-fast, or .cmd on Windows).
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
        source: Some(String::from("antigravity")),
    }));
    let present = detect_antigravity_surfaces(tmp.path(), &probe, Some(&present_q), &[]);
    assert_eq!(present["agyCli"]["pluginRegistered"], Value::Bool(true));
    assert_eq!(present["agyCli"]["pluginEnabled"], Value::Bool(true));
    Ok(())
}

#[test]
fn mcp_config_rejects_directory_as_binary_and_repairs_non_absolute_commands() -> TestResult {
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
        String::from("swarm-brief"),
        String::from("--target"),
        plugin.to_string_lossy().into_owned(),
    ])?;
    let (_, exists) = resolve_mcp_entry_posix(&opts);
    assert!(
        !exists,
        "directory at binary path must not be treated as executable"
    );

    // Replace directory with real binary to test command normalization.
    fs::remove_dir(plugin.join("bin").join(bin_name))?;
    place_fake_native_binary(&plugin)?;

    // (a) Bare command and unexpanded ${PLUGIN_ROOT} are repaired to absolute installed path.
    for raw_cmd in ["agy-fast-mcp", "${PLUGIN_ROOT}/bin/agy-fast-mcp"] {
        fs::write(
            plugin.join("mcp_config.json"),
            json!({
                "mcpServers": {
                    "fast": {
                        "command": raw_cmd,
                        "args": []
                    }
                }
            })
            .to_string(),
        )?;
        let res = apply_tool_loading_to_copied_plugin_dir(&plugin, "lazy", "full", None)?;
        assert!(res.applied);
        let after: Value =
            serde_json::from_str(&fs::read_to_string(plugin.join("mcp_config.json"))?)?;
        let repaired = after["mcpServers"]["fast"]["command"]
            .as_str()
            .unwrap_or("");
        assert!(
            repaired.contains("bin") && !repaired.contains("${PLUGIN_ROOT}"),
            "expected repaired absolute native command for {raw_cmd}, got: {repaired}"
        );
        assert_eq!(after["mcpServers"]["fast"]["args"], json!([]));
    }

    // (b) Explicit custom native binary path is preserved intact.
    fs::write(
        plugin.join("mcp_config.json"),
        json!({
            "mcpServers": {
                "fast": {
                    "command": "/opt/custom/agy-fast-mcp",
                    "args": ["--schema-compat=minimal"]
                }
            }
        })
        .to_string(),
    )?;
    let res2 = apply_tool_loading_to_copied_plugin_dir(&plugin, "lazy", "full", None)?;
    assert!(res2.applied);
    let after2: Value = serde_json::from_str(&fs::read_to_string(plugin.join("mcp_config.json"))?)?;
    assert_eq!(
        after2["mcpServers"]["fast"]["command"],
        "/opt/custom/agy-fast-mcp"
    );
    assert_eq!(
        after2["mcpServers"]["fast"]["args"],
        json!(["--schema-compat=minimal"])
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

#[cfg(unix)]
#[test]
fn s22_native_install_surface_and_lifecycle_matrix() -> TestResult {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let gemini = home.join(".gemini");
    let plugin_dir = gemini.join("config/plugins/agy-fast");
    let cache_dir = gemini.join("cache/agy-fast");
    let mock_bin = tmp.path().join("mock-bin");
    let ext_bin = tmp.path().join("homebrew-bin");
    let foreign_bin = tmp.path().join("foreign-bin");
    let workspace = tmp.path().join("workspace");
    let mock_log = tmp.path().join("agy-calls.log");
    for d in [
        &home,
        &cache_dir,
        &mock_bin,
        &ext_bin,
        &foreign_bin,
        &workspace,
    ] {
        fs::create_dir_all(d)?;
    }

    // Seed saved user config + existing plugin.json + local rule override before install.
    let saved_cfg = r#"{"autoUpdate":"auto","toolLoading":"lazy"}"#;
    fs::write(cache_dir.join("config.json"), saved_cfg)?;
    fs::create_dir_all(plugin_dir.join("rules"))?;
    fs::write(
        plugin_dir.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.6.0"}"#,
    )?;
    let local_rule = "---\ntrigger: always_on\n---\n# keep my local rule\n";
    fs::write(plugin_dir.join("rules/AGENTS.local.md"), local_rule)?;

    // Mock `agy` CLI implementing install/enable/list/validate/uninstall.
    let mock_agy = mock_bin.join("agy");
    let mock_script = format!(
        concat!(
            "#!/bin/sh\n",
            "echo \"$*\" >> '{}'\n",
            "DST=\"${{GEMINI_HOME:-$HOME/.gemini}}/config/plugins/agy-fast\"\n",
            "case \"$1\" in\n",
            "  --version) echo '1.6.0'; exit 0 ;;\n",
            "  plugin)\n",
            "    case \"$2\" in\n",
            "      install) rm -rf \"$DST\" && mkdir -p \"$(dirname \"$DST\")\" && cp -R \"$3\" \"$DST\"; exit $? ;;\n",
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

    // Place verified external Homebrew-style binaries on PATH.
    for name in ["agy-fast-mcp", "agy-fast"] {
        let p = ext_bin.join(name);
        fs::copy(BIN, &p)?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
    }
    let path_with_ext = format!(
        "{}:{}:/usr/bin:/bin:/usr/sbin:/sbin",
        mock_bin.display(),
        ext_bin.display()
    );

    // 1. Global install delegates to `agy plugin install` + `agy plugin enable`.
    let inst = Command::new(BIN)
        .args(["install", "--force", "--no-acp"])
        .current_dir(&workspace)
        .env("HOME", &home)
        .env("GEMINI_HOME", &gemini)
        .env("PATH", &path_with_ext)
        .env("AGY_FAST_PLUGIN_SOURCE", "embedded")
        .output()?;
    assert!(
        inst.status.success(),
        "install failed: stdout={} stderr={}",
        String::from_utf8_lossy(&inst.stdout),
        String::from_utf8_lossy(&inst.stderr)
    );

    // Permissions (0644 non-exec, 0755 binary) and NO duplicate bin/agy-fast symlink.
    assert_eq!(
        fs::metadata(plugin_dir.join("plugin.json"))?
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    assert_eq!(
        fs::metadata(plugin_dir.join("mcp_config.json"))?
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    assert_eq!(
        fs::metadata(plugin_dir.join("hooks.json"))?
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
        "staged plugin dir must not contain duplicate bin/agy-fast"
    );

    // Local rule and saved user config preserved verbatim.
    assert_eq!(
        fs::read_to_string(plugin_dir.join("rules/AGENTS.local.md"))?,
        local_rule
    );
    let after_cfg: Value =
        serde_json::from_str(&fs::read_to_string(cache_dir.join("config.json"))?)?;
    assert_eq!(after_cfg["autoUpdate"], "auto");
    assert_eq!(after_cfg["toolLoading"], "lazy");

    // 2. Stripped macOS launchd PATH executes installed MCP server and SessionStart hook cleanly.
    let installed_mcp: Value =
        serde_json::from_str(&fs::read_to_string(plugin_dir.join("mcp_config.json"))?)?;
    let mcp_cmd = installed_mcp["mcpServers"]["fast"]["command"]
        .as_str()
        .ok_or("missing installed mcp command")?;
    let mut mcp_child = Command::new(mcp_cmd)
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = mcp_child.stdin.take() {
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}})
        )?;
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})
        )?;
    }
    let mcp_out = mcp_child.wait_with_output()?;
    assert!(
        mcp_out.status.success(),
        "MCP failed under stripped PATH: {}",
        String::from_utf8_lossy(&mcp_out.stderr)
    );
    assert!(String::from_utf8_lossy(&mcp_out.stdout).contains("batch_search"));

    let installed_hooks: Value =
        serde_json::from_str(&fs::read_to_string(plugin_dir.join("hooks.json"))?)?;
    let hook_cmd = installed_hooks["agy-fast-snapshot"]["SessionStart"][0]["command"]
        .as_str()
        .ok_or("missing hook command")?;
    let mut hook_child = Command::new("/bin/sh")
        .args(["-c", hook_cmd])
        .current_dir(&workspace)
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = hook_child.stdin.take() {
        stdin.write_all(
            json!({"cwd": workspace.to_string_lossy()})
                .to_string()
                .as_bytes(),
        )?;
    }
    let hook_out = hook_child.wait_with_output()?;
    assert!(hook_out.status.success());
    let hook_json: Value = serde_json::from_slice(&hook_out.stdout)?;
    assert!(hook_json.is_object());

    // 3. Doctor detects external PATH shims, agyPluginSource, and workspaceShadow.
    let ws_plugin = workspace.join(".agents/plugins/agy-fast");
    fs::create_dir_all(&ws_plugin)?;
    fs::write(
        ws_plugin.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.7.0"}"#,
    )?;

    let doc = Command::new(BIN)
        .args(["doctor", "--json", "--no-acp"])
        .current_dir(&workspace)
        .env("HOME", &home)
        .env("GEMINI_HOME", &gemini)
        .env("PATH", &path_with_ext)
        .output()?;
    assert!(doc.status.success());
    let doc_json: Value = serde_json::from_slice(&doc.stdout)?;
    assert_eq!(doc_json["agyPluginSource"], "antigravity");
    assert_eq!(
        doc_json["workspaceShadow"]["shadowsGlobal"],
        Value::Bool(true)
    );
    let shims = doc_json["binShims"].as_array().ok_or("binShims array")?;
    assert!(
        shims.iter().all(|s| s["status"] == "external"),
        "expected verified external PATH shims, got: {shims:?}"
    );

    // Foreign executable on PATH must be classified as unmanaged (not external).
    for name in ["agy-fast-mcp", "agy-fast"] {
        let p = foreign_bin.join(name);
        fs::write(&p, "#!/bin/sh\necho foreign-tool 1.0\n")?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
    }
    let foreign_path = format!(
        "{}:{}:/usr/bin:/bin",
        mock_bin.display(),
        foreign_bin.display()
    );
    let doc_foreign = Command::new(BIN)
        .args(["doctor", "--json", "--no-acp"])
        .current_dir(&workspace)
        .env("HOME", &home)
        .env("GEMINI_HOME", &gemini)
        .env("PATH", &foreign_path)
        .output()?;
    let doc_foreign_json: Value = serde_json::from_slice(&doc_foreign.stdout)?;
    let foreign_shims = doc_foreign_json["binShims"].as_array().ok_or("binShims")?;
    assert!(
        foreign_shims.iter().all(|s| s["status"] == "unmanaged"),
        "foreign PATH scripts must be reported as unmanaged: {foreign_shims:?}"
    );

    // 4. Global uninstall delegates to `agy plugin uninstall agy-fast`.
    let uninst = Command::new(BIN)
        .args(["uninstall", "--no-acp"])
        .current_dir(&workspace)
        .env("HOME", &home)
        .env("GEMINI_HOME", &gemini)
        .env("PATH", &path_with_ext)
        .output()?;
    assert!(uninst.status.success());
    assert!(!plugin_dir.exists());

    let calls = fs::read_to_string(&mock_log)?;
    assert!(calls.contains("plugin install "));
    assert!(calls.contains("plugin enable agy-fast"));
    assert!(calls.contains("plugin uninstall agy-fast"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn coderabbit_regressions_skip_reason_no_enable_and_untrusted_path_shim() -> TestResult {
    use agy_fast::phase2::installer::config::copied_plugin_skip_reason;
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    // Missing directory returns Some("missing"), never None.
    assert_eq!(
        copied_plugin_skip_reason(&tmp.path().join("absent-plugin")),
        Some("missing")
    );

    // Untrusted workspace-local PATH executable must NOT be executed during doctor.
    let home = tmp.path().join("home");
    let gemini = home.join(".gemini");
    let ws = tmp.path().join("workspace");
    let ws_bin = ws.join("tools");
    let canary = tmp.path().join("canary-ran");
    let mock_bin = tmp.path().join("mock-bin");
    let mock_log = tmp.path().join("agy-no-enable.log");
    for d in [&home, &ws_bin, &mock_bin] {
        fs::create_dir_all(d)?;
    }
    for name in ["agy-fast-mcp", "agy-fast"] {
        let p = ws_bin.join(name);
        fs::write(
            &p,
            format!(
                "#!/bin/sh\necho ran > '{}'\necho agy-fast\n",
                canary.display()
            ),
        )?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
    }
    let mock_agy = mock_bin.join("agy");
    fs::write(
        &mock_agy,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$1\" in --version) echo '1.6.1';; esac\nexit 0\n",
            mock_log.display()
        ),
    )?;
    fs::set_permissions(&mock_agy, fs::Permissions::from_mode(0o755))?;
    let path_env = format!("{}:{}:/usr/bin:/bin", mock_bin.display(), ws_bin.display());

    // Global install --no-enable must stay on filesystem path and never call `agy plugin install`.
    let inst = Command::new(BIN)
        .args(["install", "--no-enable", "--no-acp"])
        .current_dir(&ws)
        .env("HOME", &home)
        .env("GEMINI_HOME", &gemini)
        .env("PATH", &path_env)
        .env("AGY_FAST_PLUGIN_SOURCE", "embedded")
        .output()?;
    assert!(
        inst.status.success(),
        "install --no-enable failed: {}",
        String::from_utf8_lossy(&inst.stderr)
    );
    let agy_log = fs::read_to_string(&mock_log).unwrap_or_default();
    assert!(
        !agy_log.contains("plugin install"),
        "--no-enable must not delegate to agy plugin install, log:\n{agy_log}"
    );

    // Doctor must refuse to probe workspace-local PATH binaries.
    let doc = Command::new(BIN)
        .args(["doctor", "--json", "--no-acp"])
        .current_dir(&ws)
        .env("HOME", &home)
        .env("GEMINI_HOME", &gemini)
        .env("PATH", &path_env)
        .output()?;
    assert!(doc.status.success());
    assert!(
        !canary.exists(),
        "doctor executed untrusted workspace PATH binary!"
    );
    let doc_json: Value = serde_json::from_slice(&doc.stdout)?;
    let shims = doc_json["binShims"].as_array().ok_or("binShims array")?;
    assert!(
        shims.iter().all(|s| s["status"] == "unmanaged"),
        "untrusted workspace PATH binary must be unmanaged: {shims:?}"
    );
    Ok(())
}
