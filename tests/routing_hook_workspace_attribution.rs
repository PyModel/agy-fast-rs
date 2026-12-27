//! End-to-end subprocess regression tests for `routing-hook` workspace-attribution boundaries:
//! external `--file`/`--from-file` request files, shell `CDPATH`, missing local `cd` targets,
//! symlink-valued `PWD` divergence, and explicit absolute/`~` re-anchoring.

#![forbid(unsafe_code)]

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agy_fast::utils::telemetry::{
    HOOK_ATTRIBUTION_SEGMENT_NAME, HOOK_ATTRIBUTION_TOOL, TelemetryEvent, hash_workspace,
};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        Ok(tmp.path().to_path_buf())
    } else {
        fs::canonicalize(tmp.path())
    }
}

fn post_hook_with_env(home: &Path, payload: &Value, extra_env: &[(&str, &str)]) -> TestResult {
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
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd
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

#[test]
fn routing_hook_fails_closed_on_opaque_input_file_cdpath_and_symlink_pwd() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws_session = home.join("workspace_session");
    let ws_target = ws_session.join("target_repo");
    let ws_nested = ws_target.join("nested_pkg");
    let ws_elsewhere = home.join("cdpath_root").join("target_repo");
    fs::create_dir_all(&ws_nested)?;
    fs::create_dir_all(&ws_elsewhere)?;

    let req_file = ws_target.join("req.json");
    fs::write(
        &req_file,
        json!({
            "cwd": ws_session.to_string_lossy(),
            "queries": [{ "type": "text", "pattern": "foo" }]
        })
        .to_string(),
    )?;

    let conv = "c0ffee00-0000-4000-8000-0000000000a4";
    let base_payload = |id: &str, cmd: String| {
        json!({
            "hookEventName": "PostToolUse",
            "conversationId": conv,
            "cwd": ws_session.to_string_lossy(),
            "modelName": "gemini-4-neon-xhigh",
            "toolCall": {
                "id": id,
                "name": "run_command",
                "args": { "CommandLine": cmd }
            }
        })
    };

    let ws_nested_posix = ws_nested.to_string_lossy().replace('\\', "/");
    let ws_target_posix = ws_target.to_string_lossy().replace('\\', "/");
    let cdpath_root = home.join("cdpath_root").to_string_lossy().into_owned();
    let home_var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };

    // 1. `--file` without `--cwd` after `cd`: file may override `cwd`, so stay on session workspace.
    post_hook_with_env(
        &home,
        &base_payload(
            "b1",
            "cd target_repo && agy-fast-mcp --cli search --file req.json".to_owned(),
        ),
        &[],
    )?;

    // 2. `--file` WITH explicit `--cwd`: `--cwd` takes precedence over file `"cwd"` in `exec.rs`.
    post_hook_with_env(
        &home,
        &base_payload(
            "b2",
            "cd target_repo && agy-fast-mcp --cli search --cwd nested_pkg --file req.json"
                .to_owned(),
        ),
        &[],
    )?;

    // 3. `--from-file` without `--cwd` after `cd` also falls back to session workspace.
    post_hook_with_env(
        &home,
        &base_payload(
            "b2b",
            "cd target_repo && agy-fast-mcp --cli edit --from-file req.json".to_owned(),
        ),
        &[],
    )?;

    // 4. `--from-file` WITH explicit `--cwd`: `--cwd` takes precedence over file `"cwd"`.
    post_hook_with_env(
        &home,
        &base_payload(
            "b2c",
            "cd target_repo && agy-fast-mcp --cli edit --cwd nested_pkg --from-file req.json"
                .to_owned(),
        ),
        &[],
    )?;

    // 5. Bare relative `cd` under non-empty `CDPATH` stays on session workspace.
    post_hook_with_env(
        &home,
        &base_payload(
            "b3",
            "cd target_repo && agy-fast-mcp --cli search --text foo".to_owned(),
        ),
        &[("CDPATH", &cdpath_root)],
    )?;

    // 6. Bare relative `cd` under `CDPATH` + relative `--cwd` stays on session workspace.
    post_hook_with_env(
        &home,
        &base_payload(
            "b4",
            "cd target_repo && agy-fast-mcp --cli search --cwd nested_pkg --text foo".to_owned(),
        ),
        &[("CDPATH", &cdpath_root)],
    )?;

    // 7. Bare relative `cd` under `CDPATH` + explicit absolute `--cwd` re-anchors cleanly.
    post_hook_with_env(
        &home,
        &base_payload(
            "b5",
            format!(
                "cd target_repo && agy-fast-mcp --cli search --cwd \"{ws_nested_posix}\" --text foo"
            ),
        ),
        &[("CDPATH", &cdpath_root)],
    )?;

    // 8. Bare relative `cd` under `CDPATH` + `~/nested_pkg` with absolute `HOME`/`USERPROFILE` re-anchors.
    post_hook_with_env(
        &home,
        &base_payload(
            "b5b",
            format!(
                "cd target_repo && env {home_var}=\"{ws_target_posix}\" agy-fast-mcp --cli search --cwd \"~/nested_pkg\" --text foo"
            ),
        ),
        &[("CDPATH", &cdpath_root)],
    )?;

    // 9. Bare relative `cd` under `CDPATH` + `~/nested_pkg` with relative `HOME`/`USERPROFILE` stays on session workspace.
    post_hook_with_env(
        &home,
        &base_payload(
            "b5c",
            format!(
                "cd target_repo && env {home_var}=rel_home agy-fast-mcp --cli search --cwd \"~/nested_pkg\" --text foo"
            ),
        ),
        &[("CDPATH", &cdpath_root)],
    )?;

    // 10. Dot-prefixed `cd ./target_repo` bypasses POSIX `CDPATH` and resolves cleanly.
    post_hook_with_env(
        &home,
        &base_payload(
            "b6",
            "cd ./target_repo && agy-fast-mcp --cli search --text foo".to_owned(),
        ),
        &[("CDPATH", &cdpath_root)],
    )?;

    // 11. `cd` to a directory absent under `payload.cwd` (e.g. shell-startup `CDPATH` redirect)
    // falls back to session workspace.
    post_hook_with_env(
        &home,
        &base_payload(
            "b7",
            "cd only_in_shell_cdpath && agy-fast-mcp --cli search --text foo".to_owned(),
        ),
        &[],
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
    assert_eq!(events.len(), 11, "expected 11 events: {raw}");

    let ws_session_hash = hash_workspace(&ws_session);
    let ws_target_hash = hash_workspace(&ws_target);
    let ws_nested_hash = hash_workspace(&ws_nested);

    let expected: [&str; 11] = [
        &ws_session_hash,
        &ws_nested_hash,
        &ws_session_hash,
        &ws_nested_hash,
        &ws_session_hash,
        &ws_session_hash,
        &ws_nested_hash,
        &ws_nested_hash,
        &ws_session_hash,
        &ws_target_hash,
        &ws_session_hash,
    ];
    for (idx, (ev, exp_ws)) in events.iter().zip(expected).enumerate() {
        assert_eq!(ev.tool, HOOK_ATTRIBUTION_TOOL, "event {idx}");
        assert_eq!(ev.ws, exp_ws, "event {} hashed wrong workspace", idx + 1);
    }

    #[cfg(unix)]
    {
        // 12. On Unix `\` is a literal filename character, so `cd ".\sub"` consults `CDPATH` and
        // must fall back to `ws_session` even when `<ws_session>/.\sub` exists locally.
        let literal_backslash_dir = ws_session.join(r".\sub");
        fs::create_dir_all(&literal_backslash_dir)?;
        post_hook_with_env(
            &home,
            &base_payload(
                "b7b",
                r#"cd ".\sub" && agy-fast-mcp --cli search --text foo"#.to_owned(),
            ),
            &[("CDPATH", &cdpath_root)],
        )?;

        // Symlink-valued `PWD` boundary: if `payload.cwd` is a symlink `/ws/holder/deep/to_target`
        // pointing to `/ws/target_repo`, `cd ..` diverges between logical `PWD` (`holder/deep`)
        // and physical `PWD` (`ws_session`), so attribution falls back safely to `ws_target`
        // unless re-anchored by an absolute override; `cd nested_pkg` agrees on both and resolves.
        let holder_deep = ws_session.join("holder").join("deep");
        fs::create_dir_all(&holder_deep)?;
        let link_path = holder_deep.join("to_target");
        std::os::unix::fs::symlink(&ws_target, &link_path)?;
        let symlink_payload = |id: &str, cmd: String| {
            json!({
                "hookEventName": "PostToolUse",
                "conversationId": conv,
                "cwd": link_path.to_string_lossy(),
                "modelName": "gemini-4-neon-xhigh",
                "toolCall": {
                    "id": id,
                    "name": "run_command",
                    "args": { "CommandLine": cmd }
                }
            })
        };

        // 13. Ambiguous `cd ..` + relative `--cwd ../target_repo` falls back to physical base (`ws_target`).
        post_hook_with_env(
            &home,
            &symlink_payload(
                "b8",
                "cd .. && agy-fast-mcp --cli search --cwd ../target_repo --text foo".to_owned(),
            ),
            &[],
        )?;

        // 14. Non-diverging `cd nested_pkg` from symlink base agrees under both logical and physical PWD.
        post_hook_with_env(
            &home,
            &symlink_payload(
                "b9",
                "cd nested_pkg && agy-fast-mcp --cli search --text foo".to_owned(),
            ),
            &[],
        )?;

        // 15. Ambiguous `cd ..` re-anchored by explicit absolute `--cwd` resolves to `ws_nested`.
        post_hook_with_env(
            &home,
            &symlink_payload(
                "b10",
                format!(
                    "cd .. && agy-fast-mcp --cli search --cwd \"{ws_nested_posix}\" --text foo"
                ),
            ),
            &[],
        )?;

        // Shell-ambiguous unquoted backslashes on Unix vs double-quoted literal POSIX filenames:
        // With both `subdir` and literal `sub\dir` under `ws_session`, POSIX unescapes unquoted
        // `sub\dir` to `subdir`, whereas `"sub\dir"` stays literal `sub\dir`.
        let ws_subdir = ws_session.join("subdir");
        let ws_literal_bs = ws_session.join(r"sub\dir");
        fs::create_dir_all(&ws_subdir)?;
        fs::create_dir_all(&ws_literal_bs)?;
        let ws_literal_bs_hash = hash_workspace(&ws_literal_bs);

        // 16. Unquoted `cd sub\dir` is shell-ambiguous on Unix -> falls back to `ws_session`.
        post_hook_with_env(
            &home,
            &base_payload(
                "b11",
                r"cd sub\dir && agy-fast-mcp --cli search --text foo".to_owned(),
            ),
            &[],
        )?;

        // 17. Double-quoted `cd "sub\dir"` preserves literal backslash -> resolves to `sub\dir`.
        post_hook_with_env(
            &home,
            &base_payload(
                "b12",
                r#"cd "sub\dir" && agy-fast-mcp --cli search --text foo"#.to_owned(),
            ),
            &[],
        )?;

        // 18. Unquoted `env -C sub\dir` -> falls back to `ws_session`.
        post_hook_with_env(
            &home,
            &base_payload(
                "b13",
                r"env -C sub\dir agy-fast-mcp --cli search --text foo".to_owned(),
            ),
            &[],
        )?;

        // 19. Double-quoted `env -C "sub\dir"` -> resolves to literal `sub\dir`.
        post_hook_with_env(
            &home,
            &base_payload(
                "b14",
                r#"env -C "sub\dir" agy-fast-mcp --cli search --text foo"#.to_owned(),
            ),
            &[],
        )?;

        // 20. Unquoted `--cwd sub\dir` -> falls back to `ws_session`.
        post_hook_with_env(
            &home,
            &base_payload(
                "b15",
                r"agy-fast-mcp --cli search --cwd sub\dir --text foo".to_owned(),
            ),
            &[],
        )?;

        // 21. Unquoted `--cwd=sub\dir` -> falls back to `ws_session`.
        post_hook_with_env(
            &home,
            &base_payload(
                "b16",
                r"agy-fast-mcp --cli search --cwd=sub\dir --text foo".to_owned(),
            ),
            &[],
        )?;

        // 22. Double-quoted `--cwd "sub\dir"` -> resolves to literal `sub\dir`.
        post_hook_with_env(
            &home,
            &base_payload(
                "b17",
                r#"agy-fast-mcp --cli search --cwd "sub\dir" --text foo"#.to_owned(),
            ),
            &[],
        )?;

        // 23. Double-quoted `--cwd="sub\dir"` -> resolves to literal `sub\dir`.
        post_hook_with_env(
            &home,
            &base_payload(
                "b18",
                r#"agy-fast-mcp --cli search --cwd="sub\dir" --text foo"#.to_owned(),
            ),
            &[],
        )?;

        let updated = fs::read_to_string(&attr_file)?;
        let all_events: Vec<TelemetryEvent> = updated
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(all_events.len(), 23, "expected 23 total events: {updated}");
        let expected_unix: [&str; 12] = [
            &ws_session_hash,
            &ws_target_hash,
            &ws_nested_hash,
            &ws_nested_hash,
            &ws_session_hash,
            &ws_literal_bs_hash,
            &ws_session_hash,
            &ws_literal_bs_hash,
            &ws_session_hash,
            &ws_session_hash,
            &ws_literal_bs_hash,
            &ws_literal_bs_hash,
        ];
        for (offset, (ev, exp_ws)) in all_events.iter().skip(11).zip(expected_unix).enumerate() {
            assert_eq!(
                ev.ws,
                exp_ws,
                "unix case {} hashed wrong workspace",
                offset + 12
            );
        }
    }

    Ok(())
}

#[test]
fn routing_hook_guards_non_absolute_host_tilde_cwd_and_unix_env_unset_escapes() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws_session = home.join("workspace_session");
    let ws_target = ws_session.join("target_repo");
    let telem_dir = home.join("isolated_telemetry");
    fs::create_dir_all(&ws_target)?;
    fs::create_dir_all(&telem_dir)?;

    let conv = "c0ffee00-0000-4000-8000-0000000000a5";
    let telem_str = telem_dir.to_string_lossy().into_owned();
    let ws_session_hash = hash_workspace(&ws_session);
    let ws_target_hash = hash_workspace(&ws_target);

    let host_cwd_payload = |id: &str, host_cwd: &str| {
        json!({
            "hookEventName": "PostToolUse",
            "conversationId": conv,
            "cwd": ws_session.to_string_lossy(),
            "modelName": "gemini-4-neon-xhigh",
            "toolCall": {
                "id": id,
                "name": "run_command",
                "args": {
                    "Cwd": host_cwd,
                    "CommandLine": "agy-fast-mcp --cli search --text foo"
                }
            }
        })
    };

    // 1. Control: absolute HOME/USERPROFILE expands `run_command` `Cwd: "~/..."` cleanly.
    post_hook_with_env(
        &home,
        &host_cwd_payload("h1", "~/workspace_session/target_repo"),
        &[("AGY_FAST_TELEMETRY_DIR", &telem_str)],
    )?;

    // 2. Relative HOME/USERPROFILE: `run_command` `Cwd: "~/..."` must stay Uncertain (`ws_session`)
    // rather than joining `rel_home/workspace_session/target_repo` under `ws_session`.
    post_hook_with_env(
        &home,
        &host_cwd_payload("h2", "~/workspace_session/target_repo"),
        &[
            ("HOME", "rel_home"),
            ("USERPROFILE", "rel_home"),
            ("AGY_FAST_TELEMETRY_DIR", &telem_str),
        ],
    )?;

    // 3. Empty HOME/USERPROFILE: `run_command` `Cwd: "~/..."` must stay Uncertain (`ws_session`)
    // rather than joining literal `~/workspace_session/target_repo` under `ws_session`.
    post_hook_with_env(
        &home,
        &host_cwd_payload("h3", "~/workspace_session/target_repo"),
        &[
            ("HOME", ""),
            ("USERPROFILE", ""),
            ("AGY_FAST_TELEMETRY_DIR", &telem_str),
        ],
    )?;

    #[cfg(unix)]
    {
        let cli_payload = |id: &str, cmd: &str| {
            json!({
                "hookEventName": "PostToolUse",
                "conversationId": conv,
                "cwd": ws_session.to_string_lossy(),
                "modelName": "gemini-4-neon-xhigh",
                "toolCall": {
                    "id": id,
                    "name": "run_command",
                    "args": { "CommandLine": cmd }
                }
            })
        };

        // 4. Unix unquoted backslash in `env -u HO\ME` unescapes to `HOME` in POSIX shells, so
        // `~` expansion must fail closed to `ws_session`.
        post_hook_with_env(
            &home,
            &cli_payload(
                "h4",
                r#"env -u HO\ME agy-fast-mcp --cli search --cwd "~/workspace_session/target_repo" --text foo"#,
            ),
            &[("AGY_FAST_TELEMETRY_DIR", &telem_str)],
        )?;

        // 5. Control: double-quoted `env -u "HO\ME"` stays literal `HO\ME` (does not unset `HOME`),
        // so `~/workspace_session/target_repo` resolves cleanly to `ws_target`.
        post_hook_with_env(
            &home,
            &cli_payload(
                "h5",
                r#"env -u "HO\ME" agy-fast-mcp --cli search --cwd "~/workspace_session/target_repo" --text foo"#,
            ),
            &[("AGY_FAST_TELEMETRY_DIR", &telem_str)],
        )?;
    }

    let attr_file = telem_dir.join(HOOK_ATTRIBUTION_SEGMENT_NAME);
    let raw = fs::read_to_string(&attr_file)?;
    let events: Vec<TelemetryEvent> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let expected: Vec<&str> = if cfg!(unix) {
        vec![
            &ws_target_hash,
            &ws_session_hash,
            &ws_session_hash,
            &ws_session_hash,
            &ws_target_hash,
        ]
    } else {
        vec![&ws_target_hash, &ws_session_hash, &ws_session_hash]
    };
    assert_eq!(events.len(), expected.len(), "unexpected events: {raw}");
    for (idx, (ev, exp_ws)) in events.iter().zip(expected).enumerate() {
        assert_eq!(ev.tool, HOOK_ATTRIBUTION_TOOL, "case {}", idx + 1);
        assert_eq!(ev.ws, exp_ws, "case {} hashed wrong workspace", idx + 1);
    }
    Ok(())
}
