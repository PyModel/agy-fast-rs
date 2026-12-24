//! Regression test for D15: preferences saved with `agy-fast config` in `~/.gemini` must hold for
//! a server that runs under another `GEMINI_HOME`, such as a T3 Code ACP profile.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agy_fast::utils::host_compat::{EditsFormatMode, read_saved_edits_format_sync};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

/// A temporary home whose path has no symlink, as the strict cache checks require. On Windows,
/// `canonicalize` gives a verbatim `\\?\` path, which no real home has, and the plain path has no
/// symlink.
fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        Ok(tmp.path().to_path_buf())
    } else {
        fs::canonicalize(tmp.path())
    }
}

/// `agy-fast-mcp` confined to a synthetic home so no test reads or writes the real one.
fn agy(home: &Path) -> Command {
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
        "AGY_FAST_SPILL",
        "AGY_FAST_SPILL_DIR",
        "AGY_FAST_SWARM_RULES",
        "AGY_FAST_TOOL_LOADING",
        "AGY_FAST_EDITS_FORMAT",
        "AGY_FAST_HOST",
        "ANTIGRAVITY_APP_DATA_DIR",
        "ANTIGRAVITY_LS_VERSION",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

/// Run the session-start hook under `gemini_home` for `workspace`.
fn session_start(home: &Path, gemini_home: &Path, workspace: &Path) -> TestResult {
    let mut child = agy(home)
        .current_dir(workspace)
        .env("GEMINI_HOME", gemini_home)
        .env_remove("AGY_FAST_SWARM_RULES")
        // The hook writes the rules only after `git` shows them untracked, within 350 ms. The `git`
        // that created the repository answers in time; a cold one on a CI runner may not.
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .arg("session-start")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(
            json!({ "cwd": workspace.to_string_lossy() })
                .to_string()
                .as_bytes(),
        )?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn d15_saved_preferences_hold_in_an_isolated_gemini_home() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let acp = home.join(".t3/userdata/providers/antigravity/abcd1234-0000");
    fs::create_dir_all(acp.join("config"))?;
    let workspace = home.join("work");
    fs::create_dir_all(&workspace)?;
    fs::write(workspace.join("demo.rs"), "pub fn demo() {}\n")?;
    let git = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&workspace)
        .status()?;
    assert!(git.success());
    let config = |args: &[&str]| -> TestResult {
        let out = agy(&home).arg("config").args(args).output()?;
        assert!(out.status.success(), "{out:?}");
        Ok(())
    };
    let outline = || -> TestResult {
        let out = agy(&home)
            .current_dir(&workspace)
            .env("GEMINI_HOME", &acp)
            .env_remove("AGY_FAST_TELEMETRY")
            // Test runners set these variables, and the server then keeps telemetry off.
            .env_remove("CARGO_MANIFEST_DIR")
            .env_remove("NEXTEST_RUN_ID")
            .env_remove("PYTEST_CURRENT_TEST")
            .env_remove("AGY_FAST_TEST_MODE")
            .args(["--cli", "outline", "demo.rs"])
            .output()?;
        assert!(out.status.success(), "{out:?}");
        Ok(())
    };
    let events = acp.join("cache/agy-fast/telemetry");

    // The opt-out is saved once, in the main home. It must hold below every `GEMINI_HOME`.
    config(&["--telemetry", "off"])?;
    outline()?;
    assert!(!events.exists(), "telemetry was off, but {events:?} exists");
    config(&["--telemetry", "on"])?;
    outline()?;
    assert!(
        events.is_dir(),
        "telemetry was on, but nothing was recorded"
    );

    config(&["--edits-format", "string", "--swarm-rules", "on"])?;
    let env = HashMap::from([
        ("HOME".to_owned(), home.to_string_lossy().into_owned()),
        (
            "USERPROFILE".to_owned(),
            home.to_string_lossy().into_owned(),
        ),
        ("GEMINI_HOME".to_owned(), acp.to_string_lossy().into_owned()),
    ]);
    assert_eq!(
        read_saved_edits_format_sync(Some(&env)),
        Some(EditsFormatMode::String)
    );
    let rules = workspace.join("GEMINI.md");
    session_start(&home, &acp, &workspace)?;
    assert!(
        rules.is_file(),
        "swarm rules were on, but {rules:?} is missing"
    );

    // Each home tracks the blocks that it wrote, so one switch-off has to clean them all.
    config(&["--swarm-rules", "off"])?;
    assert!(!rules.exists(), "switch-off left {rules:?} behind");
    session_start(&home, &acp, &workspace)?;
    assert!(!rules.exists(), "swarm rules came back after switch-off");

    // `uninstall` cleans the rules even when the plugin directory was deleted by hand.
    config(&["--swarm-rules", "on"])?;
    session_start(&home, &acp, &workspace)?;
    assert!(rules.is_file());
    let out = agy(&home).args(["uninstall", "--no-enable"]).output()?;
    assert!(out.status.success(), "{out:?}");
    assert!(!rules.exists(), "uninstall left {rules:?} behind");

    // A config with a byte order mark counts too.
    let own = acp.join("cache/agy-fast/config.json");
    fs::write(&own, "\u{feff}{\"telemetry\": false}")?;
    fs::remove_dir_all(&events)?;
    outline()?;
    assert!(!events.exists(), "telemetry off behind a BOM was ignored");

    // A preference saved in the isolated home itself still wins.
    fs::write(&own, json!({ "editsFormat": "array" }).to_string())?;
    assert_eq!(
        read_saved_edits_format_sync(Some(&env)),
        Some(EditsFormatMode::Array)
    );
    Ok(())
}

#[test]
fn config_spill_off_purges_main_and_isolated_acp_spill_files() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let main_spills = home.join(".gemini/cache/agy-fast/spills");
    let acp_root = home.join(".t3/userdata/providers/antigravity/abcd1234-0000");
    let acp_spills = acp_root.join("cache/agy-fast/spills");
    // Seed an isolated ACP profile plugin dir so `discover_isolated_plugin_dirs` finds it.
    fs::create_dir_all(acp_root.join("config/plugins/agy-fast"))?;
    fs::create_dir_all(&main_spills)?;
    fs::create_dir_all(&acp_spills)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [
            home.join(".gemini/cache"),
            home.join(".gemini/cache/agy-fast"),
            main_spills.clone(),
            acp_root.join("cache"),
            acp_root.join("cache/agy-fast"),
            acp_spills.clone(),
        ] {
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
    }

    let main_spill = main_spills.join("spill-1700000000000-read_slices-aabbccddeeff.txt");
    let acp_spill = acp_spills.join("spill-1700000000001-quick_outline-112233445566.txt");
    let main_note = main_spills.join("notes.txt");
    let acp_note = acp_spills.join("notes.txt");
    fs::write(&main_spill, "main spill excerpt")?;
    fs::write(&acp_spill, "acp spill excerpt")?;
    fs::write(&main_note, "keep main")?;
    fs::write(&acp_note, "keep acp")?;

    // Explicit `config --spill off` purges spills in both `~/.gemini` and isolated ACP profiles
    // even when invoked under test-runner env vars (`CARGO_MANIFEST_DIR` / `NEXTEST_RUN_ID`).
    let out = agy(&home)
        .args(["config", "--spill", "off", "--json"])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(
        parsed.get("spillCleanupNote").and_then(|v| v.as_str()),
        Some("Removed 2 cached spill file(s).")
    );
    assert!(!main_spill.exists(), "main spill file must be purged");
    assert!(
        !acp_spill.exists(),
        "isolated ACP spill file must be purged"
    );
    assert!(main_note.is_file(), "unrelated main file must stay");
    assert!(acp_note.is_file(), "unrelated ACP file must stay");

    // Invoking from inside an isolated `GEMINI_HOME` also purges `~/.gemini/cache/agy-fast/spills`.
    fs::write(&main_spill, "main spill excerpt 2")?;
    let out2 = agy(&home)
        .env("GEMINI_HOME", &acp_root)
        .args(["config", "--spill", "off", "--json"])
        .output()?;
    assert!(out2.status.success(), "{out2:?}");
    assert!(
        !main_spill.exists(),
        "config --spill off under GEMINI_HOME must also purge ~/.gemini spills"
    );

    // Passing `--no-acp` must purge `~/.gemini` spills while leaving isolated ACP spills intact.
    fs::write(&main_spill, "main spill excerpt 3")?;
    fs::write(&acp_spill, "acp spill excerpt 3")?;
    let out_no_acp = agy(&home)
        .args(["config", "--no-acp", "--spill", "off", "--json"])
        .output()?;
    assert!(out_no_acp.status.success(), "{out_no_acp:?}");
    let parsed_no_acp: serde_json::Value = serde_json::from_slice(&out_no_acp.stdout)?;
    assert_eq!(
        parsed_no_acp
            .get("spillCleanupNote")
            .and_then(|v| v.as_str()),
        Some("Removed 1 cached spill file(s).")
    );
    assert!(
        !main_spill.exists(),
        "main spill file must still be purged under --no-acp"
    );
    assert!(
        acp_spill.is_file(),
        "isolated ACP spill file must be preserved under --no-acp"
    );
    Ok(())
}
