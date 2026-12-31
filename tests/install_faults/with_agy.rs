//! Installs next to an `agy` CLI that answers, fails, hangs or disagrees.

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

/// The first `agy` call that changes something runs under the lock, and never returns here.
#[test]
fn a_killed_install_does_not_hold_the_lock() -> TestResult {
    let install = Install::empty()?;
    let reached = install.tmp.path().join("reached");
    stub_agy(
        &install,
        &format!(
            "[ \"$2\" = install ] && {{ echo \"$$ here\" > '{}'; exec /bin/sleep 60; }}",
            reached.display()
        ),
    )?;
    let mut child = install
        .command(&["install"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let agy = loop {
        assert!(child.try_wait()?.is_none(), "the install ended too early");
        let said = fs::read_to_string(&reached).unwrap_or_default();
        if let Some((pid, _)) = said.split_once(" here") {
            break pid.to_owned();
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    child.kill()?;
    assert!(!child.wait()?.success(), "the install was not interrupted");

    stub_agy(&install, &plugin_list(true))?;
    let out = install.run(&["install"])?;
    // The orphan still runs here, and must not have got the lock from its parent.
    Command::new("/bin/kill").args(["-9", &agy]).status()?;
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        !text(&out).contains("Waiting for another"),
        "{}",
        text(&out)
    );
    Ok(())
}

/// The main plugin is a link to the plugin of a profile, and `agy` writes through it.
#[test]
fn a_profile_that_the_main_plugin_links_to_keeps_its_files() -> TestResult {
    let install = Install::new()?;
    let main = install.plugin();
    let gemini = install.tmp.path().join("profile");
    let profile = gemini.join("config/plugins/agy-fast");
    fs::create_dir_all(gemini.join("config/plugins"))?;
    fs::rename(&main, &profile)?;
    std::os::unix::fs::symlink(&profile, &main)?;
    let body = format!(
        "[ \"$2\" = install ] && {{ /bin/cp -R \"$3/.\" '{}'; exit; }}\n{}",
        main.display(),
        plugin_list(true)
    );
    stub_agy(&install, &body)?;
    let out = install
        .command(&["install"])
        .env("GEMINI_HOME", &gemini)
        .output()?;
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("(via agy plugin install)"), "{said}");
    assert!(fs::symlink_metadata(&main)?.is_symlink());
    assert!(
        fs::symlink_metadata(&profile)?.is_dir(),
        "the profile lost its files"
    );
    assert!(binary(&main).is_file());
    Ok(())
}

/// A running `agy` loads each directory beside the plugin that has a `plugin.json`.
#[test]
fn an_install_shows_agy_no_second_plugin() -> TestResult {
    let install = Install::new()?;
    let main = install.plugin();
    let plugins = main.parent().ok_or("a plugins directory")?;
    let seen = install.tmp.path().join("seen");
    let body = format!(
        "[ \"$2\" = install ] && {{ for f in '{0}'/*/plugin.json '{0}'/.[!.]*/plugin.json; do \
         [ -e \"$f\" ] && echo \"$f\"; done > '{1}'; /bin/cp -R \"$3/.\" '{2}'; exit; }}\n{3}",
        plugins.display(),
        seen.display(),
        main.display(),
        plugin_list(true)
    );
    stub_agy(&install, &body)?;
    let out = install.run(&["install", "--force"])?;
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("(via agy plugin install)"),
        "{}",
        text(&out)
    );
    let expected = format!("{}\n", main.join("plugin.json").display());
    assert_eq!(fs::read_to_string(&seen)?, expected);
    Ok(())
}
