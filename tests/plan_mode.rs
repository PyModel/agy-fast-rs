//! Plan-mode CLI sessions: `agy` ends a headless one at its first refused agy-fast call, and none of
//! them may change the workspace.

#![forbid(unsafe_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agy_fast::phase2::installer::hygiene::inspect_host_context_hygiene;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");
const CONV: &str = "c0ffee00-0000-4000-8000-000000000002";
const PLAN: &str = "/plan Review the change";
const RULES: [&str; 3] = [
    "mcp(agy-fast_fast/batch_search)",
    "mcp(agy-fast_fast/read_slices)",
    "mcp(agy-fast_fast/quick_outline)",
];

/// A home with an `agy` CLI profile, and a workspace beside it.
struct Host {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    workspace: PathBuf,
}

impl Host {
    fn new() -> std::io::Result<Self> {
        let tmp = tempfile::tempdir()?;
        // The strict cache checks reject a path with a symlink. On Windows, `canonicalize` gives a
        // verbatim path, which no real home has.
        let root = if cfg!(windows) {
            tmp.path().to_path_buf()
        } else {
            fs::canonicalize(tmp.path())?
        };
        let (home, workspace) = (root.join("home"), root.join("ws"));
        fs::create_dir_all(home.join(".gemini").join("antigravity-cli"))?;
        fs::create_dir_all(&workspace)?;
        fs::write(workspace.join("a.txt"), "alpha\n")?;
        Ok(Self {
            _tmp: tmp,
            home,
            workspace,
        })
    }

    fn cli_app(&self) -> PathBuf {
        self.home.join(".gemini").join("antigravity-cli")
    }

    fn allow(&self, rules: &[&str]) -> std::io::Result<()> {
        fs::write(
            self.cli_app().join("settings.json"),
            json!({ "permissions": { "allow": rules } }).to_string(),
        )
    }

    fn hook(&self, command: &str, event: &Value) -> Result<String, Box<dyn std::error::Error>> {
        let mut payload = json!({
            "conversationId": CONV,
            "cwd": self.workspace.to_string_lossy(),
            "workspacePaths": [self.workspace.to_string_lossy()],
            "transcriptPath": self
                .cli_app()
                .join("brain")
                .join(CONV)
                .join(".system_generated")
                .join("logs")
                .join("transcript_full.jsonl")
                .to_string_lossy(),
        });
        if let (Some(all), Some(own)) = (payload.as_object_mut(), event.as_object()) {
            all.extend(own.clone());
        }
        let mut cmd = Command::new(BIN);
        for key in [
            "GEMINI_HOME",
            "AGY_FAST_CACHE_DIR",
            "AGY_FAST_TOOL_LOADING",
            "AGY_FAST_TELEMETRY_DIR",
            "AGY_FAST_ROUTING_REMINDERS",
            "AGY_FAST_SWARM_RULES",
            "AGY_FAST_STABLE_PREFIX_ONLY",
            "AGY_FAST_INVOKED_AS",
            "ANTIGRAVITY_LS_VERSION",
        ] {
            cmd.env_remove(key);
        }
        let mut child = cmd
            .arg(command)
            .current_dir(&self.workspace)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("AGY_FAST_AUTO_UPDATE", "off")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(payload.to_string().as_bytes())?;
        }
        let out = child.wait_with_output()?;
        assert!(out.status.success(), "{command} failed: {out:?}");
        Ok(String::from_utf8(out.stdout)?)
    }

    fn session_start(&self, prompt: &str) -> Result<String, Box<dyn std::error::Error>> {
        self.hook(
            "session-start",
            &json!({ "hookEventName": "SessionStart", "lastUserInput": prompt }),
        )
    }

    /// Runs three shell searches, which make a reminder due, and returns the next reply.
    fn reply_after_searches(&self, prompt: &str) -> Result<String, Box<dyn std::error::Error>> {
        for _ in 0..3 {
            self.hook(
                "routing-hook",
                &json!({
                    "hookEventName": "PostToolUse",
                    "toolCall": { "name": "run_command", "args": { "CommandLine": "rg -n alpha ." } },
                }),
            )?;
        }
        self.next_reply(prompt)
    }

    fn next_reply(&self, prompt: &str) -> Result<String, Box<dyn std::error::Error>> {
        self.hook(
            "routing-hook",
            &json!({ "hookEventName": "PreInvocation", "lastUserInput": prompt }),
        )
    }
}

fn warns(reply: &str) -> bool {
    reply.contains("do not approve agy-fast calls")
}

fn limits(reply: &str) -> bool {
    reply.contains("call only batch_search, read_slices and quick_outline")
}

#[test]
fn a_plan_session_hears_about_missing_approval_only() -> TestResult {
    let host = Host::new()?;
    let reply = host.session_start(PLAN)?;
    assert!(warns(&reply), "no settings file: {reply}");
    host.allow(&["read_file(*)", RULES[0]])?;
    let reply = host.session_start(PLAN)?;
    assert!(warns(&reply), "two tools lack a rule: {reply}");

    // `run_checks` and `apply_edits` still have no rule.
    host.allow(&RULES)?;
    let reply = host.session_start(PLAN)?;
    assert!(
        reply.contains("startup snapshot") && !warns(&reply) && limits(&reply),
        "{reply}"
    );

    host.allow(&["mcp(agy-fast_fast/*)"])?;
    let reply = host.session_start(PLAN)?;
    assert!(
        reply.contains("startup snapshot") && !warns(&reply) && !limits(&reply),
        "{reply}"
    );
    Ok(())
}

#[test]
fn rules_shared_by_all_apps_approve_calls_too() -> TestResult {
    let host = Host::new()?;
    let config = host.home.join(".gemini").join("config");
    fs::create_dir_all(&config)?;
    fs::write(
        config.join("config.json"),
        json!({ "userSettings": { "globalPermissionGrants": { "allow": RULES } } }).to_string(),
    )?;
    let reply = host.session_start(PLAN)?;
    assert!(!warns(&reply) && limits(&reply), "{reply}");
    Ok(())
}

#[test]
fn other_sessions_get_no_plan_notice() -> TestResult {
    let host = Host::new()?;
    let reply = host.session_start("Review the change")?;
    assert!(
        reply.contains("startup snapshot") && !warns(&reply) && !limits(&reply),
        "{reply}"
    );
    Ok(())
}

#[test]
fn unreadable_settings_prove_nothing() -> TestResult {
    let host = Host::new()?;
    fs::write(host.cli_app().join("settings.json"), "{ not json")?;
    let reply = host.session_start(PLAN)?;
    assert!(!warns(&reply), "{reply}");
    assert_eq!(host.reply_after_searches(PLAN)?, "{}\n");
    Ok(())
}

#[test]
fn a_plan_session_that_can_be_refused_gets_no_reminder() -> TestResult {
    let host = Host::new()?;
    // A call from an earlier turn outside plan mode proves no approval.
    host.hook(
        "routing-hook",
        &json!({
            "hookEventName": "PostToolUse",
            "toolCall": {
                "name": "call_mcp_tool",
                "args": { "ServerName": "agy-fast_fast", "ToolName": "batch_search" }
            },
        }),
    )?;
    assert_eq!(host.reply_after_searches(PLAN)?, "{}\n");
    // The silent turn must not use up the reminder.
    host.allow(&RULES)?;
    let reply = host.next_reply(PLAN)?;
    assert!(reply.contains("batch_search"), "{reply}");
    Ok(())
}

#[test]
fn a_plan_session_does_not_change_an_assignment() -> TestResult {
    let host = Host::new()?;
    let add_worker = |prompt: &str| {
        host.hook(
            "routing-hook",
            &json!({
                "hookEventName": "PreToolUse",
                "lastUserInput": prompt,
                "toolCall": { "name": "swarm", "args": { "action": "add", "brief": "Fix it." } },
            }),
        )
    };
    assert_eq!(add_worker(PLAN)?, "{}\n");
    assert!(add_worker("Fix the bug")?.contains("--cli search"));
    Ok(())
}

#[test]
fn doctor_lists_the_rules_that_plan_mode_needs() -> TestResult {
    let host = Host::new()?;
    let plan = || {
        inspect_host_context_hygiene(None, &host.home, None)
            .get("cliPlanMode")
            .cloned()
            .unwrap_or(Value::Null)
    };
    assert_eq!(plan()["missingRules"], json!(RULES));
    assert_eq!(
        plan()["settings"].as_str().map(Path::new),
        Some(host.cli_app().join("settings.json").as_path())
    );
    host.allow(&RULES)?;
    assert_eq!(plan()["missingRules"], json!([]));

    let no_cli = tempfile::tempdir()?;
    assert_eq!(
        inspect_host_context_hygiene(None, no_cli.path(), None)["cliPlanMode"],
        Value::Null,
        "a home without an agy CLI profile"
    );
    Ok(())
}

#[test]
fn lazy_discovery_respects_plan_permissions() -> TestResult {
    let host = Host::new()?;
    let dir = host.home.join(".gemini/cache/agy-fast");
    fs::create_dir_all(&dir)?;
    let settings = dir.join("config.json");
    fs::write(
        &settings,
        r#"{"toolLoading":"lazy","editsFormat":"string"}"#,
    )?;
    let blocked = host.session_start(PLAN)?;
    assert!(
        !blocked.contains("ServerName") && !blocked.contains("apply_edits.edits"),
        "{blocked}"
    );
    assert!(!blocked.contains("--cli"), "{blocked}");
    host.allow(&RULES)?;
    for prompt in [PLAN, "Review the change"] {
        let text = host.session_start(prompt)?;
        for field in [
            "call_mcp_tool",
            "ServerName",
            "agy-fast_fast",
            "ToolName",
            "Arguments",
        ] {
            assert!(text.contains(field), "{text}");
        }
        if prompt == PLAN {
            assert!(
                !text.contains("apply_edits.edits") && !text.contains("--cli"),
                "{text}"
            );
        }
    }
    fs::write(settings, r#"{"toolLoading":"eager"}"#)?;
    assert!(!host.session_start("Review")?.contains("ServerName"));
    Ok(())
}
