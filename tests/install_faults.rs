//! Damaged, interrupted, parallel and blocked installs.
//!
//! `doctor` must not call a plugin healthy that the host cannot load, and it must name the damaged
//! file and the command that repairs it. `install` must then repair every such state.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Damage = fn(&Path) -> std::io::Result<()>;

struct Install {
    tmp: tempfile::TempDir,
}

impl Install {
    /// An empty home directory.
    fn empty() -> std::io::Result<Self> {
        let this = Self {
            tmp: tempfile::tempdir()?,
        };
        for dir in ["home", "path", "work", "temp"] {
            fs::create_dir_all(this.tmp.path().join(dir))?;
        }
        Ok(this)
    }

    /// Installs the built plugin into an empty home directory.
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let this = Self::empty()?;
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

    fn run(&self, args: &[&str]) -> std::io::Result<Output> {
        self.command(args).output()
    }

    /// The CLI with a scratch home and a `PATH` that has only the `path` directory.
    fn command(&self, args: &[&str]) -> Command {
        self.command_of(Path::new(env!("CARGO_BIN_EXE_agy-fast-mcp")), args)
    }

    fn command_of(&self, program: &Path, args: &[&str]) -> Command {
        let (home, temp) = (self.home(), self.tmp.path().join("temp"));
        let mut cmd = Command::new(program);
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
            .env("TMPDIR", &temp)
            .env("TEMP", &temp)
            .env("TMP", &temp)
            .current_dir(self.tmp.path().join("work"));
        cmd
    }

    /// Names beside the plugin directory that only an unfinished install leaves.
    fn leftovers(&self) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(self.plugin().parent().ok_or("no parent")?)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                names.push(name);
            }
        }
        Ok(names)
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

fn binary(plugin: &Path) -> PathBuf {
    plugin.join("bin").join(if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    })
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
    ("binary empty", "MCP server", |p| {
        let mode = fs::metadata(binary(p))?.permissions();
        fs::remove_file(binary(p))?;
        fs::write(binary(p), "")?;
        fs::set_permissions(binary(p), mode)
    }),
    ("binary missing", "agy-fast-mcp", |p| {
        fs::remove_file(binary(p))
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
    ("manifest without name", "plugin.json", |p| {
        fs::write(p.join("plugin.json"), "{}")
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
    // A link and not a copy: macOS scans each new binary for seconds before it runs.
    let spare = install.tmp.path().join("spare-binary");
    fs::hard_link(binary(&plugin), &spare)?;
    for (name, file, damage) in HOST_CANNOT_LOAD {
        for (path, bytes) in &good {
            fs::write(path, bytes)?;
        }
        let _ = fs::remove_file(binary(&plugin));
        fs::hard_link(&spare, binary(&plugin))?;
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

#[test]
fn install_repairs_every_damaged_state_and_keeps_local_rules() -> TestResult {
    let install = Install::new()?;
    let rule = install.plugin().join("rules").join("mine.local.md");
    fs::write(&rule, "my rule")?;
    // An install replaces all files at once, so one round can hold several states.
    let rounds: [&[&str]; 3] = [
        &["mcp cut", "hooks missing", "manifest cut"],
        &["mcp missing", "binary missing", "manifest missing"],
        &["binary empty", "hooks empty", "mcp without server"],
    ];
    for round in rounds {
        for (name, _, damage) in HOST_CANNOT_LOAD {
            if round.contains(name) {
                damage(&install.plugin())?;
            }
        }
        // The install runs doctor on its result, so exit 0 also means healthy.
        let out = install.run(&["install"])?;
        assert!(out.status.success(), "{round:?}: {}", text(&out));
        assert_eq!(fs::read_to_string(&rule)?, "my rule", "{round:?}");
    }
    Ok(())
}

#[test]
fn install_never_deletes_a_directory_with_foreign_files() -> TestResult {
    let install = Install::new()?;
    let note = install.plugin().join("notes.txt");
    fs::write(&note, "mine")?;
    fs::remove_file(install.plugin().join("plugin.json"))?;
    for command in ["install", "uninstall"] {
        let out = install.run(&[command])?;
        assert!(!out.status.success(), "{command} must refuse");
        assert!(text(&out).contains("Move the directory away"), "{command}");
        assert_eq!(fs::read_to_string(&note)?, "mine", "{command}");
    }
    Ok(())
}

#[test]
fn a_copy_of_the_repository_is_kept_and_the_error_names_the_way_out() -> TestResult {
    let install = Install::new()?;
    let source = install.plugin().join("src").join("main.rs");
    fs::create_dir_all(install.plugin().join("src"))?;
    fs::write(&source, "fn main() {}")?;
    fs::write(install.plugin().join("Cargo.toml"), "[package]")?;
    for command in [&["install", "--force"][..], &["uninstall"]] {
        let out = install.run(command)?;
        let shown = text(&out);
        assert!(!out.status.success(), "{command:?} must refuse: {shown}");
        assert!(shown.contains("agy plugin uninstall agy-fast"), "{shown}");
        assert_eq!(fs::read_to_string(&source)?, "fn main() {}", "{command:?}");
    }

    // The `agy` command would remove the global plugin, so it must not appear for another target.
    let other = install.tmp.path().join("other").join("agy-fast");
    fs::create_dir_all(other.join("src"))?;
    fs::write(other.join("Cargo.toml"), "[package]")?;
    let out = install.run(&["install", "--target", &other.to_string_lossy()])?;
    let shown = text(&out);
    assert!(!out.status.success(), "{shown}");
    assert!(shown.contains("Move it away"), "{shown}");
    assert!(!shown.contains("agy plugin uninstall"), "{shown}");
    Ok(())
}

#[test]
fn parallel_first_installs_all_succeed() -> TestResult {
    let install = Install::empty()?;
    let mut running = Vec::new();
    for _ in 0..4 {
        let mut cmd = install.command(&["install", "--bin-shim"]);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        running.push(cmd.spawn()?);
    }
    for child in running {
        let out = child.wait_with_output()?;
        assert!(out.status.success(), "{}", text(&out));
    }
    assert!(install.doctor()?.0);
    assert_eq!(install.leftovers()?, Vec::<String>::new());
    Ok(())
}

/// Windows does not delete a program that runs, and here the program removes its own directory.
#[test]
fn an_uninstall_by_the_installed_program_leaves_nothing() -> TestResult {
    let install = Install::new()?;
    let out = install
        .command_of(&binary(&install.plugin()), &["uninstall"])
        .output()?;
    assert!(out.status.success(), "{}", text(&out));
    assert!(!install.plugin().exists());
    assert_eq!(install.leftovers()?, Vec::<String>::new());
    Ok(())
}

/// A directory that names another plugin is not ours to replace, so `doctor` prints both steps.
#[test]
fn a_directory_of_another_plugin_is_moved_and_not_replaced() -> TestResult {
    let install = Install::new()?;
    let manifest = install.plugin().join("plugin.json");
    fs::write(&manifest, r#"{"name":"someone-else"}"#)?;

    let (ok, report) = install.doctor()?;
    assert!(!ok);
    let problem = report["problems"][0].as_str().ok_or("no problem")?;
    for part in [
        "names the plugin 'someone-else'",
        "move ",
        "/.gemini/config/plugins/agy-fast",
        " away, then run 'agy-fast install --force'",
    ] {
        assert!(problem.contains(part), "{part:?} is not in {problem}");
    }

    assert!(!install.run(&["install", "--force"])?.status.success());
    assert!(fs::read_to_string(&manifest)?.contains("someone-else"));

    fs::rename(install.plugin(), install.home().join("moved"))?;
    assert!(install.run(&["install", "--force"])?.status.success());
    assert!(install.doctor()?.0);
    Ok(())
}

/// The command between "run '" and "' to" in the first problem that `doctor` reports.
fn printed_repair(install: &Install, target: &str) -> Result<String, Box<dyn std::error::Error>> {
    let out = install.run(&["doctor", "--json", "--target", target])?;
    assert!(!out.status.success(), "{}", text(&out));
    let report: Value = serde_json::from_slice(&out.stdout)?;
    let error = report["error"].as_str().ok_or("no error")?;
    let command = error
        .split_once("run '")
        .and_then(|(_, rest)| rest.split_once("' to "))
        .ok_or_else(|| format!("no command in {error}"))?;
    Ok(command.0.to_owned())
}

/// Runs `command` as a person does who pastes it, with `agy-fast` as the built binary.
#[cfg(unix)]
fn paste(install: &Install, command: &str) -> std::io::Result<Output> {
    let dir = install.tmp.path().join("alias");
    fs::create_dir_all(&dir)?;
    if !dir.join("agy-fast").exists() {
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_agy-fast-mcp"), dir.join("agy-fast"))?;
    }
    install
        .command_of(Path::new("/bin/sh"), &["-c", command])
        .env("PATH", dir)
        .output()
}

/// Runs `command` as a person does who pastes it, with `agy-fast` as the built binary.
#[cfg(windows)]
fn paste(install: &Install, command: &str) -> std::io::Result<Output> {
    let shell = Path::new(&std::env::var_os("SystemRoot").unwrap_or_default())
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let script = format!(
        "Set-Alias agy-fast '{}'; {command}; exit $LASTEXITCODE",
        env!("CARGO_BIN_EXE_agy-fast-mcp")
    );
    install
        .command_of(&shell, &["-NoProfile", "-Command", &script])
        .output()
}

/// The shell must hand the printed path to `install` unchanged.
#[test]
fn the_printed_repair_works_for_paths_with_shell_characters() -> TestResult {
    let install = Install::empty()?;
    let name = if cfg!(windows) {
        "a b $HOME `whoami` it's it\u{2019}s \u{201c}x\u{201d} & (more)"
    } else {
        "a b $HOME `whoami` it's \"x\" back\\slash $(exit 7) 50% & (more)"
    };
    let target = install.tmp.path().join("work").join(name).join("agy-fast");
    let target_arg = target.to_string_lossy();
    let out = install.run(&["install", "--target", &target_arg])?;
    assert!(out.status.success(), "{}", text(&out));
    fs::remove_file(target.join("hooks.json"))?;

    let command = printed_repair(&install, &target_arg)?;
    let out = paste(&install, &command)?;
    assert!(out.status.success(), "{command}: {}", text(&out));
    assert!(target.join("hooks.json").is_file(), "{command}");
    assert!(!install.plugin().exists(), "{command} installed globally");
    Ok(())
}

/// An install of the global directory by `--target` does not register the plugin with Antigravity,
/// so its repair must not do that either.
#[test]
fn the_printed_repair_keeps_an_explicit_target() -> TestResult {
    let install = Install::new()?;
    fs::remove_file(install.plugin().join("hooks.json"))?;
    let command = printed_repair(&install, &install.plugin().to_string_lossy())?;
    assert!(command.contains(" --target "), "{command}");

    let (ok, report) = install.doctor()?;
    assert!(!ok);
    let error = report["error"].as_str().ok_or("no error")?;
    assert!(error.contains("run 'agy-fast install --force'"), "{error}");
    Ok(())
}

#[test]
fn a_killed_install_does_not_hold_the_lock() -> TestResult {
    let install = Install::empty()?;
    let mut child = install
        .command(&["install"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // The manifest appears before the health check, and the lock is held until after it.
    let manifest = install.plugin().join("plugin.json");
    while !manifest.exists() {
        assert!(child.try_wait()?.is_none(), "the install ended too early");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    child.kill()?;
    child.wait()?;
    let out = install.run(&["install"])?;
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        !text(&out).contains("Waiting for another"),
        "{}",
        text(&out)
    );
    Ok(())
}

#[test]
fn an_interrupted_install_loses_no_local_rule_and_leaves_no_copies() -> TestResult {
    let install = Install::new()?;
    let plugin = install.plugin();
    let rule = plugin.join("rules").join("mine.local.md");
    fs::write(&rule, "my rule")?;
    let plugins = plugin.parent().ok_or("no parent")?.to_path_buf();
    // The state after a kill between the two renames of an install.
    fs::rename(&plugin, plugins.join(".agy-fast.agy-backup-1-aa"))?;
    fs::create_dir_all(plugins.join(".agy-fast-stage-zz").join("bin"))?;

    let out = install.run(&["install"])?;
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(fs::read_to_string(&rule)?, "my rule");
    assert_eq!(install.leftovers()?, Vec::<String>::new());
    assert!(install.doctor()?.0);
    Ok(())
}

#[test]
fn a_missing_home_directory_never_installs_into_the_current_directory() -> TestResult {
    let install = Install::empty()?;
    for home in [None, Some("relative/home")] {
        for command in ["install", "uninstall"] {
            let mut cmd = install.command(&[command]);
            for key in ["HOME", "USERPROFILE", "HOMEDRIVE", "HOMEPATH"] {
                cmd.env_remove(key);
            }
            if let Some(home) = home {
                cmd.env("HOME", home).env("USERPROFILE", home);
            }
            let out = cmd.output()?;
            assert!(!out.status.success(), "{command} with HOME={home:?}");
            assert!(text(&out).contains("home directory"), "{}", text(&out));
        }
    }
    let work = install.tmp.path().join("work");
    assert_eq!(fs::read_dir(work)?.count(), 0, "nothing was written");
    Ok(())
}

#[test]
fn a_blocked_path_command_does_not_stop_the_plugin() -> TestResult {
    let install = Install::empty()?;
    let blocked = install.tmp.path().join("shims");
    fs::write(&blocked, "a file, not a directory")?;
    let dir = blocked.to_string_lossy().into_owned();
    let out = install.run(&["install", "--bin-shim-dir", &dir, "--tool-loading", "lazy"])?;
    let shown = text(&out);
    assert!(
        !out.status.success(),
        "the lost command is an error: {shown}"
    );
    assert!(shown.contains("installed and works"), "{shown}");
    assert!(
        shown.contains("--bin-shim-dir"),
        "names the repair: {shown}"
    );
    let (ok, report) = install.doctor()?;
    assert!(ok, "{}", report["error"]);
    assert_eq!(report["toolLoading"]["saved"], "lazy", "settings are kept");
    assert_eq!(fs::read_to_string(&blocked)?, "a file, not a directory");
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
            "echo '<html>'",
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
        let error = report["error"].as_str().unwrap_or_default();
        assert!(error.contains("bad"), "names the finding: {error}");
        Ok(())
    }

    /// `agy plugin install <repository>` copies the root AGENTS.md, which strict mode reports.
    #[test]
    fn only_a_strict_warning_about_a_bundle_file_is_a_failure() -> TestResult {
        let install = Install::new()?;
        for (file, healthy) in [
            ("AGENTS.md", true),
            ("rules/AGENTS.md", false),
            ("skills/token-dashboard/SKILL.md", false),
            ("", false),
        ] {
            let body = format!(
                r#"echo '{{"findings":[{{"severity":"warning","file":"{file}","message":"never loaded"}}]}}'; exit 1"#
            );
            stub_agy(&install, &body)?;
            let (ok, report) = install.doctor()?;
            assert_eq!(ok, healthy, "{file}: {}", report["error"]);
            assert_eq!(report["agyValidated"], healthy, "{file}");
        }
        Ok(())
    }

    #[test]
    fn an_install_waits_for_the_install_that_holds_the_lock() -> TestResult {
        use rustix::fs::{FlockOperation, flock};
        let install = Install::new()?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(install.home().join(".gemini/cache/agy-fast/update.lock"))?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let marker = install.plugin().join("rules").join("mine.local.md");
        let mut child = install
            .command(&["install"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        std::thread::sleep(std::time::Duration::from_secs(4));
        let waited = child.try_wait()?.is_none();
        // What the other install writes at its end must survive this one.
        fs::write(&marker, "written under the lock")?;
        flock(&lock, FlockOperation::Unlock)?;
        let out = child.wait_with_output()?;
        assert!(out.status.success(), "{}", text(&out));
        assert!(waited, "the install did not wait");
        assert!(text(&out).contains("Waiting for another"), "{}", text(&out));
        assert_eq!(fs::read_to_string(&marker)?, "written under the lock");
        Ok(())
    }
}
