//! Offline regression tests for `doctor` checks on Antigravity's global
//! `~/.gemini/config/mcp_config.json` and git-clone plugin installs.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct ScratchHome {
    tmp: tempfile::TempDir,
}

impl ScratchHome {
    fn empty() -> std::io::Result<Self> {
        let this = Self {
            tmp: tempfile::tempdir()?,
        };
        for dir in ["home", "path", "work", "temp"] {
            fs::create_dir_all(this.tmp.path().join(dir))?;
        }
        Ok(this)
    }

    fn installed() -> Result<Self, Box<dyn std::error::Error>> {
        let this = Self::empty()?;
        let out = this.run(&["install"], &[])?;
        assert!(out.status.success(), "install failed: {}", text(&out));
        Ok(this)
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }

    fn plugin_dir(&self) -> PathBuf {
        self.home()
            .join(".gemini")
            .join("config")
            .join("plugins")
            .join("agy-fast")
    }

    fn global_mcp_config(&self) -> PathBuf {
        self.home()
            .join(".gemini")
            .join("config")
            .join("mcp_config.json")
    }

    fn command(&self, args: &[&str], extra_env: &[(&str, &Path)]) -> Command {
        let (home, temp) = (self.home(), self.tmp.path().join("temp"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"));
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy().to_ascii_uppercase();
            if ["AGY_", "GEMINI_", "PLUGIN_", "ANTIGRAVITY_"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
            {
                cmd.env_remove(&key);
            }
        }
        cmd.args(args)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("LOCALAPPDATA", home.join("AppData").join("Local"))
            .env("PATH", self.tmp.path().join("path"))
            .env("TMPDIR", &temp)
            .env("TEMP", &temp)
            .env("TMP", &temp)
            .current_dir(self.tmp.path().join("work"));
        for &(key, val) in extra_env {
            cmd.env(key, val);
        }
        cmd
    }

    fn run(&self, args: &[&str], extra_env: &[(&str, &Path)]) -> std::io::Result<Output> {
        self.command(args, extra_env).output()
    }

    fn doctor_json(
        &self,
        extra_args: &[&str],
        extra_env: &[(&str, &Path)],
    ) -> Result<(bool, Value), Box<dyn std::error::Error>> {
        let mut args = vec!["doctor", "--json"];
        args.extend_from_slice(extra_args);
        let out = self.run(&args, extra_env)?;
        let report: Value =
            serde_json::from_slice(&out.stdout).map_err(|e| format!("{e}: {}", text(&out)))?;
        assert_eq!(
            report["ok"],
            out.status.success(),
            "exit status and report.ok must agree: {report}"
        );
        Ok((out.status.success(), report))
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn write_json(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)
}

#[test]
fn doctor_fails_when_global_mcp_config_disables_server_and_leaves_file_untouched() -> TestResult {
    let env = ScratchHome::installed()?;
    let mcp_path = env.global_mcp_config();
    let disabled_body = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "agy-fast_fast": {
                "disabled": true
            }
        }
    }))?;
    write_json(&mcp_path, &disabled_body)?;

    let (ok, report) = env.doctor_json(&[], &[])?;
    assert!(!ok, "expected doctor to fail when server is disabled");
    assert_eq!(report["ok"], false, "{report}");
    let problems = report["problems"]
        .as_array()
        .ok_or("missing problems array")?;
    assert!(
        problems.iter().any(|item| {
            let msg = item.as_str().unwrap_or_default();
            msg.contains("mcp_config.json")
                && msg.contains("agy-fast_fast")
                && msg.contains("\"disabled\": true")
        }),
        "problems did not name mcp_config.json, agy-fast_fast, and \"disabled\": true: {problems:?}"
    );
    assert_eq!(
        fs::read_to_string(&mcp_path)?,
        disabled_body,
        "doctor must never modify global mcp_config.json"
    );

    let enabled_body = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "agy-fast_fast": {}
        }
    }))?;
    write_json(&mcp_path, &enabled_body)?;

    let (ok, report) = env.doctor_json(&[], &[])?;
    assert!(
        ok,
        "removing disabled flag should restore health: {}",
        report["error"]
    );
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["problems"], json!([]));
    Ok(())
}

#[test]
fn doctor_checks_gemini_home_override_for_global_mcp_config() -> TestResult {
    let env = ScratchHome::installed()?;
    let custom_gemini = env.tmp.path().join("custom-gemini-home");
    let custom_mcp = custom_gemini.join("config").join("mcp_config.json");
    let disabled_body = json!({
        "mcpServers": {
            "agy-fast_fast": { "disabled": true }
        }
    })
    .to_string();
    write_json(&custom_mcp, &disabled_body)?;

    let (ok, report) = env.doctor_json(&[], &[("GEMINI_HOME", custom_gemini.as_path())])?;
    assert!(!ok, "expected GEMINI_HOME mcp_config.json to fail doctor");
    let problems_text = report["problems"].to_string();
    assert!(
        problems_text.contains(custom_mcp.to_string_lossy().as_ref())
            || problems_text.contains("custom-gemini-home"),
        "expected problem to reference GEMINI_HOME mcp_config.json: {problems_text}"
    );
    assert!(problems_text.contains("agy-fast_fast"), "{problems_text}");
    assert_eq!(
        fs::read_to_string(&custom_mcp)?,
        disabled_body,
        "doctor must never modify GEMINI_HOME mcp_config.json"
    );

    // Without GEMINI_HOME, the default ~/.gemini/config/mcp_config.json is absent so doctor passes.
    let (ok, report) = env.doctor_json(&[], &[])?;
    assert!(
        ok,
        "default home should remain healthy: {}",
        report["error"]
    );
    Ok(())
}

#[test]
fn doctor_warns_on_global_mcp_config_disabled_tools_while_remaining_ok() -> TestResult {
    let env = ScratchHome::installed()?;
    let mcp_path = env.global_mcp_config();
    write_json(
        &mcp_path,
        &json!({
            "mcpServers": {
                "agy-fast_fast": {
                    "disabledTools": ["apply_edits", "batch_search"]
                }
            }
        })
        .to_string(),
    )?;

    let (ok, report) = env.doctor_json(&[], &[])?;
    assert!(ok, "disabledTools should warn without failing: {report}");
    assert_eq!(report["ok"], true, "{report}");
    let warnings = report["warnings"]
        .as_array()
        .ok_or("missing warnings array")?;
    assert!(
        warnings.iter().any(|item| {
            let msg = item.as_str().unwrap_or_default();
            msg.contains("mcp_config.json")
                && msg.contains("agy-fast_fast")
                && msg.contains("apply_edits")
                && msg.contains("batch_search")
        }),
        "expected warning naming disabled tools and mcp_config.json: {warnings:?}"
    );
    Ok(())
}

#[test]
fn install_no_enable_succeeds_and_warns_when_global_mcp_config_disables_server() -> TestResult {
    let env = ScratchHome::empty()?;
    let mcp_path = env.global_mcp_config();
    let disabled_body = json!({
        "mcpServers": {
            "agy-fast_fast": { "disabled": true }
        }
    })
    .to_string();
    write_json(&mcp_path, &disabled_body)?;

    let out = env.run(&["install", "--no-enable"], &[])?;
    let shown = text(&out);
    assert!(
        out.status.success(),
        "install --no-enable must succeed despite disabled server: {shown}"
    );
    assert!(shown.contains("Warning"), "expected warning line: {shown}");
    assert!(shown.contains("mcp_config.json"), "{shown}");
    assert!(shown.contains("agy-fast_fast"), "{shown}");
    assert!(shown.contains("\"disabled\": true"), "{shown}");
    assert_eq!(
        fs::read_to_string(&mcp_path)?,
        disabled_body,
        "install must never modify global mcp_config.json"
    );
    Ok(())
}

#[test]
fn doctor_custom_target_ignores_global_mcp_config() -> TestResult {
    let env = ScratchHome::empty()?;
    let mcp_path = env.global_mcp_config();
    write_json(
        &mcp_path,
        &json!({
            "mcpServers": {
                "agy-fast_fast": {
                    "disabled": true,
                    "disabledTools": ["apply_edits"]
                }
            }
        })
        .to_string(),
    )?;

    let custom_target = env.tmp.path().join("custom-plugin-dir");
    let target_arg = custom_target.to_string_lossy().into_owned();
    let install_out = env.run(&["install", "--target", &target_arg], &[])?;
    assert!(
        install_out.status.success(),
        "custom target install failed: {}",
        text(&install_out)
    );

    let (ok, report) = env.doctor_json(&["--target", &target_arg], &[])?;
    assert!(
        ok,
        "custom --target doctor must not fail due to global mcp_config.json: {report}"
    );
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["problems"], json!([]));
    assert_eq!(report["warnings"], json!([]));
    Ok(())
}

#[test]
fn doctor_project_scope_ignores_global_mcp_config() -> TestResult {
    let env = ScratchHome::empty()?;
    let mcp_path = env.global_mcp_config();
    write_json(
        &mcp_path,
        &json!({
            "mcpServers": {
                "agy-fast_fast": {
                    "disabled": true,
                    "disabledTools": ["apply_edits"]
                }
            }
        })
        .to_string(),
    )?;

    let project = env.tmp.path().join("workspace-project");
    fs::create_dir_all(&project)?;
    let project_arg = project.to_string_lossy().into_owned();
    let install_out = env.run(&["install", "--project", &project_arg], &[])?;
    assert!(
        install_out.status.success(),
        "project install failed: {}",
        text(&install_out)
    );

    let (ok, report) = env.doctor_json(&["--project", &project_arg], &[])?;
    assert!(
        ok,
        "project doctor must not fail due to global mcp_config.json: {report}"
    );
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["problems"], json!([]));
    assert_eq!(report["warnings"], json!([]));
    Ok(())
}

#[test]
fn doctor_warns_when_plugin_dir_is_a_git_clone() -> TestResult {
    let env = ScratchHome::installed()?;
    let (ok, baseline) = env.doctor_json(&[], &[])?;
    assert!(ok, "baseline should be healthy: {}", baseline["error"]);
    assert_eq!(baseline["installKind"], "copied");
    assert_eq!(baseline["warnings"], json!([]));

    fs::create_dir_all(env.plugin_dir().join(".git"))?;

    let (ok, report) = env.doctor_json(&[], &[])?;
    assert!(ok, "git clone warning must keep exit 0: {report}");
    assert_eq!(report["ok"], true, "{report}");
    let kind = report["installKind"].as_str().unwrap_or_default();
    assert!(
        matches!(kind, "git-clone" | "git-dirty"),
        "expected git-clone or git-dirty installKind, got {kind:?}: {report}"
    );
    let warnings = report["warnings"]
        .as_array()
        .ok_or("missing warnings array")?;
    assert!(
        warnings.iter().any(|item| {
            let msg = item.as_str().unwrap_or_default();
            if kind == "git-clone" {
                msg.contains("git clone") && msg.contains("agy-fast update")
            } else {
                msg.contains("local changes") && msg.contains("agy plugin uninstall agy-fast")
            }
        }),
        "expected git install warning for kind={kind}: {warnings:?}"
    );

    let text_out = env.run(&["doctor"], &[])?;
    let shown = text(&text_out);
    assert!(text_out.status.success(), "{shown}");
    assert!(
        shown.contains(kind),
        "text report must show install kind {kind}: {shown}"
    );
    assert!(shown.contains("Warning"), "{shown}");
    Ok(())
}

fn run_git(cwd: &Path, args: &[&str]) -> TestResult {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "commit.gpgsign=false", "-c", "tag.gpgSign=false"])
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_TERMINAL_PROMPT", "0");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CEILING_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_SYSTEM",
    ] {
        cmd.env_remove(key);
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(format!("git {args:?} failed: {}", text(&out)).into());
    }
    Ok(())
}

#[test]
fn doctor_distinguishes_clean_git_clone_from_dirty_git_clone() -> TestResult {
    let env = ScratchHome::empty()?;
    // Put agy-fast-mcp on the test PATH alongside system tools (including git) so doctor can
    // execute both the bare MCP command and hardened git cleanliness checks offline.
    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let git_name = if cfg!(windows) { "git.exe" } else { "git" };
    let path_dir = env.tmp.path().join("path");
    fs::copy(env!("CARGO_BIN_EXE_agy-fast-mcp"), path_dir.join(bin_name))?;
    let mut path_entries = vec![path_dir];
    if let Some(existing) = std::env::var_os("PATH")
        && let Some(git_dir) =
            std::env::split_paths(&existing).find(|dir| dir.join(git_name).is_file())
    {
        path_entries.push(git_dir);
    }
    let joined_path = std::env::join_paths(path_entries)?;

    // Build a local bare origin repository containing the source-repo plugin files.
    let bare = env.tmp.path().join("origin.git");
    let seed = env.tmp.path().join("seed");
    fs::create_dir_all(&bare)?;
    fs::create_dir_all(seed.join("rules"))?;
    fs::create_dir_all(seed.join("src"))?;
    run_git(&bare, &["init", "--bare"])?;
    run_git(&seed, &["init"])?;
    run_git(&seed, &["remote", "add", "origin", &bare.to_string_lossy()])?;
    let version = env!("CARGO_PKG_VERSION");
    fs::write(
        seed.join("plugin.json"),
        json!({"name": "agy-fast", "version": version}).to_string(),
    )?;
    fs::write(
        seed.join("mcp_config.json"),
        json!({"mcpServers": {"fast": {"command": "agy-fast-mcp", "args": []}}}).to_string(),
    )?;
    fs::write(seed.join("hooks.json"), include_str!("../hooks.json"))?;
    fs::write(seed.join("rules/AGENTS.md"), "# rules\n")?;
    fs::write(
        seed.join("Cargo.toml"),
        "[package]\nname = \"agy-fast-rs\"\n",
    )?;
    fs::write(seed.join("src/main.rs"), "fn main() {}\n")?;
    run_git(&seed, &["add", "."])?;
    run_git(&seed, &["commit", "-m", "initial"])?;
    run_git(&seed, &["push", "origin", "HEAD"])?;

    let plugin = env.plugin_dir();
    if let Some(parent) = plugin.parent() {
        fs::create_dir_all(parent)?;
    }
    run_git(
        env.tmp.path(),
        &["clone", &bare.to_string_lossy(), &plugin.to_string_lossy()],
    )?;

    let run_doctor_with_path = || -> Result<Value, Box<dyn std::error::Error>> {
        let mut cmd = env.command(&["doctor", "--json", "--no-acp"], &[]);
        cmd.env("PATH", &joined_path);
        let out = cmd.output()?;
        let report: Value =
            serde_json::from_slice(&out.stdout).map_err(|e| format!("{e}: {}", text(&out)))?;
        assert!(
            out.status.success(),
            "expected doctor exit 0 on git clone: {report}"
        );
        Ok(report)
    };

    let clean = run_doctor_with_path()?;
    assert_eq!(clean["installKind"], "git-clone", "{clean}");
    let clean_warnings = clean["warnings"].to_string();
    assert!(
        clean_warnings.contains("git clone") && clean_warnings.contains("agy-fast update"),
        "expected git-clone conversion warning: {clean_warnings}"
    );

    fs::write(plugin.join("src/main.rs"), "fn main() { /* edited */ }\n")?;
    let dirty = run_doctor_with_path()?;
    assert_eq!(dirty["installKind"], "git-dirty", "{dirty}");
    let dirty_warnings = dirty["warnings"].to_string();
    assert!(
        dirty_warnings.contains("local changes")
            && dirty_warnings.contains("agy plugin uninstall agy-fast"),
        "expected git-dirty protection warning: {dirty_warnings}"
    );
    Ok(())
}
