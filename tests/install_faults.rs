//! Damaged installs: `doctor` must not call a plugin healthy that the host cannot load, and it
//! must name the damaged file and the command that repairs it.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Damage = fn(&Path) -> std::io::Result<()>;

struct Install {
    tmp: tempfile::TempDir,
}

impl Install {
    /// Installs the built plugin into an empty home directory.
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let this = Self {
            tmp: tempfile::tempdir()?,
        };
        for dir in ["home", "path", "work"] {
            fs::create_dir_all(this.tmp.path().join(dir))?;
        }
        let out = this.run(&["install"])?;
        assert!(out.status.success(), "install: {}", text(&out));
        Ok(this)
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }

    fn plugin(&self) -> PathBuf {
        self.home()
            .join(".gemini")
            .join("config")
            .join("plugins")
            .join("agy-fast")
    }

    /// Runs the CLI with a scratch home and a `PATH` that has only the `path` directory.
    fn run(&self, args: &[&str]) -> std::io::Result<Output> {
        let home = self.home();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"));
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy().to_ascii_uppercase();
            if ["AGY_", "GEMINI_", "PLUGIN_", "ANTIGRAVITY_"]
                .iter()
                .any(|p| name.starts_with(p))
            {
                cmd.env_remove(&key);
            }
        }
        cmd.args(args)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("LOCALAPPDATA", home.join("AppData").join("Local"))
            .env("PATH", self.tmp.path().join("path"))
            .current_dir(self.tmp.path().join("work"))
            .output()
    }

    fn doctor(&self) -> Result<(bool, Value), Box<dyn std::error::Error>> {
        let out = self.run(&["doctor", "--json"])?;
        let report: Value =
            serde_json::from_slice(&out.stdout).map_err(|e| format!("{e}: {}", text(&out)))?;
        assert_eq!(report["ok"], out.status.success(), "exit code and ok agree");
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

fn cut_in_half(path: &Path) -> std::io::Result<()> {
    let bytes = fs::read(path)?;
    fs::write(path, &bytes[..bytes.len() / 2])
}

/// Each state stops the host from loading the server, the hooks or the plugin.
const HOST_CANNOT_LOAD: &[(&str, &str, Damage)] = &[
    ("mcp cut", "mcp_config.json", |p| {
        cut_in_half(&p.join("mcp_config.json"))
    }),
    ("mcp empty", "mcp_config.json", |p| {
        fs::write(p.join("mcp_config.json"), "")
    }),
    ("mcp missing", "mcp_config.json", |p| {
        fs::remove_file(p.join("mcp_config.json"))
    }),
    ("mcp without server", "mcp_config.json", |p| {
        fs::write(p.join("mcp_config.json"), r#"{"mcpServers":{}}"#)
    }),
    ("mcp command not on PATH", "mcp_config.json", |p| {
        fs::write(
            p.join("mcp_config.json"),
            r#"{"mcpServers":{"fast":{"command":"agy-fast-mcp","args":[]}}}"#,
        )
    }),
    ("hooks cut", "hooks.json", |p| {
        cut_in_half(&p.join("hooks.json"))
    }),
    ("hooks missing", "hooks.json", |p| {
        fs::remove_file(p.join("hooks.json"))
    }),
    ("hooks empty", "hooks.json", |p| {
        fs::write(p.join("hooks.json"), "{}")
    }),
    ("manifest cut", "plugin.json", |p| {
        cut_in_half(&p.join("plugin.json"))
    }),
    ("manifest missing", "plugin.json", |p| {
        fs::remove_file(p.join("plugin.json"))
    }),
];

#[test]
fn doctor_is_never_healthy_when_the_host_cannot_load_the_plugin() -> TestResult {
    let install = Install::new()?;
    assert!(install.doctor()?.0, "healthy before the damage");
    let plugin = install.plugin();
    let mut good = Vec::new();
    for file in ["plugin.json", "mcp_config.json", "hooks.json"] {
        good.push((plugin.join(file), fs::read(plugin.join(file))?));
    }
    for (name, file, damage) in HOST_CANNOT_LOAD {
        for (path, bytes) in &good {
            fs::write(path, bytes)?;
        }
        damage(&plugin)?;
        let (ok, report) = install.doctor()?;
        assert!(!ok, "{name}: doctor called a broken plugin healthy");
        let error = report["error"].as_str().unwrap_or_default();
        assert!(error.contains(file), "{name}: names the file: {error}");
        assert!(
            error.contains("agy-fast install"),
            "{name}: names the repair: {error}"
        );
    }
    Ok(())
}

#[test]
fn a_byte_order_mark_is_not_damage() -> TestResult {
    let install = Install::new()?;
    let path = install.plugin().join("mcp_config.json");
    let mut bytes = b"\xef\xbb\xbf".to_vec();
    bytes.extend(fs::read(&path)?);
    fs::write(&path, bytes)?;
    let (ok, report) = install.doctor()?;
    assert!(ok, "agy accepts a byte order mark: {}", report["error"]);
    Ok(())
}

#[test]
fn doctor_warns_about_lost_rules_and_unreadable_settings() -> TestResult {
    let install = Install::new()?;
    let (_, report) = install.doctor()?;
    assert_eq!(report["warnings"], serde_json::json!([]), "{report}");

    fs::remove_file(install.plugin().join("rules").join("AGENTS.md"))?;
    let cache = install
        .home()
        .join(".gemini")
        .join("cache")
        .join("agy-fast");
    fs::create_dir_all(&cache)?;
    fs::write(cache.join("config.json"), "{not json")?;
    let (ok, report) = install.doctor()?;
    assert!(ok, "the tools still work: {}", report["error"]);
    let warnings = report["warnings"].to_string();
    assert!(warnings.contains("rules/AGENTS.md"), "{warnings}");
    assert!(warnings.contains("config.json"), "{warnings}");
    let shown = text(&install.run(&["doctor"])?);
    assert!(shown.contains("rules/AGENTS.md is missing"), "{shown}");
    Ok(())
}

#[cfg(unix)]
mod with_agy {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Puts an `agy` on PATH that answers `--version` and runs `body` for everything else.
    fn stub_agy(install: &Install, body: &str) -> std::io::Result<()> {
        let path = install.tmp.path().join("path").join("agy");
        fs::write(
            &path,
            format!("#!/bin/sh\n[ \"$1\" = --version ] && {{ echo 1.6.1; exit 0; }}\n{body}\n"),
        )?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
    }

    fn plugin_list(enabled: bool) -> String {
        format!(
            "case \"$2\" in\n list) echo '[{{\"name\":\"agy-fast\",\"enabled\":{enabled}}}]' ;;\n \
             validate) echo '{{\"findings\":[]}}' ;;\n esac"
        )
    }

    #[test]
    fn a_disabled_plugin_is_not_healthy() -> TestResult {
        let install = Install::new()?;
        stub_agy(&install, &plugin_list(true))?;
        let (ok, report) = install.doctor()?;
        assert!(ok, "enabled plugin: {}", report["error"]);
        stub_agy(&install, &plugin_list(false))?;
        let (ok, report) = install.doctor()?;
        assert!(!ok, "a disabled plugin gives no session its tools");
        let error = report["error"].as_str().unwrap_or_default();
        assert!(error.contains("agy plugin enable agy-fast"), "{error}");
        // The user can disable the plugin on purpose, so an install still succeeds.
        let out = install.run(&["install", "--no-enable"])?;
        assert!(out.status.success(), "{}", text(&out));
        Ok(())
    }

    #[test]
    fn an_agy_without_a_verdict_does_not_fail_a_working_plugin() -> TestResult {
        for body in [
            "echo 'unknown flag: --strict' >&2; exit 2",
            "echo '<html>'; exit 1",
        ] {
            let install = Install::new()?;
            stub_agy(&install, body)?;
            let (ok, report) = install.doctor()?;
            assert!(ok, "{body}: {}", report["error"]);
            assert_eq!(report["agyValidated"], Value::Null, "{body}");
            let warnings = report["warnings"].to_string();
            assert!(warnings.contains("agy plugin validate"), "{warnings}");
            let out = install.run(&["install"])?;
            assert!(out.status.success(), "{body}: {}", text(&out));
        }
        Ok(())
    }

    #[test]
    fn a_plugin_that_agy_rejects_is_not_healthy() -> TestResult {
        let install = Install::new()?;
        stub_agy(
            &install,
            r#"echo '{"findings":[{"severity":"error","message":"bad"}]}'; exit 1"#,
        )?;
        let (ok, report) = install.doctor()?;
        assert!(!ok);
        assert_eq!(report["agyValidated"], false);
        Ok(())
    }
}
