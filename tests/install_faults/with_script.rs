//! `scripts/install.sh` with a choice of installations and with unsafe archives.

use super::*;
use std::os::unix::fs::PermissionsExt;

fn uninstall(install: &Install, args: &[&str]) -> std::io::Result<Output> {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh");
    let mut all = vec![script, "--uninstall"];
    all.extend(args);
    install
        .command_of(Path::new("/bin/bash"), &all)
        .env("PATH", "/usr/bin:/bin")
        .output()
}

/// A listing that is larger than a pipe once hid the entries that the check looks for.
#[test]
fn an_unsafe_entry_in_a_large_archive_stops_the_install() -> TestResult {
    let install = Install::empty()?;
    let dir = install.tmp.path().join("work");
    fs::write(dir.join("outside"), "x")?;
    let files = dir.join("in").join("files");
    fs::create_dir_all(&files)?;
    std::os::unix::fs::symlink("/etc/hosts", dir.join("in").join("link"))?;
    for i in 0..1500 {
        fs::write(files.join(format!("{}{i}", "long-name-".repeat(10))), "")?;
    }
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh");
    for (entry, cause) in [("../outside", "unsafe path entries"), ("link", "links or")] {
        let sh = "tar -czPf ../bad.tar.gz \"$1\" files && cd .. && \
                  if command -v sha256sum >/dev/null; then sha256sum bad.tar.gz; \
                  else shasum -a 256 bad.tar.gz; fi > bad.sha256 && \
                  exec /bin/bash \"$2\" --archive bad.tar.gz --checksum bad.sha256";
        let out = install
            .command_of(Path::new("/bin/sh"), &["-c", sh, "sh", entry, script])
            .current_dir(dir.join("in"))
            .env("PATH", "/usr/bin:/bin")
            .output()?;
        assert!(!out.status.success(), "{entry}: {}", text(&out));
        assert!(text(&out).contains(cause), "{entry}: {}", text(&out));
    }

    // A check that cannot run is no proof that the archive is safe.
    let tools = install.tmp.path().join("path");
    fs::write(tools.join("grep"), "#!/bin/sh\nexit 2\n")?;
    fs::set_permissions(tools.join("grep"), fs::Permissions::from_mode(0o755))?;
    let out = install
        .command_of(Path::new("/bin/bash"), &[script, "--archive", "bad.tar.gz"])
        .args(["--checksum", "bad.sha256"])
        .env("PATH", format!("{}:/usr/bin:/bin", tools.display()))
        .output()?;
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("unsafe path"), "{}", text(&out));
    Ok(())
}

/// The CLI installs in `~/.gemini` also when this variable names another home.
#[test]
fn an_uninstall_with_another_gemini_home_removes_the_global_plugin() -> TestResult {
    let install = Install::new()?;
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh");
    let out = install
        .command_of(Path::new("/bin/bash"), &[script, "--uninstall"])
        .env("PATH", "/usr/bin:/bin")
        .env("GEMINI_HOME", install.home().join("other"))
        .output()?;
    assert!(out.status.success(), "{}", text(&out));
    assert!(!install.plugin().exists(), "{}", text(&out));
    Ok(())
}

#[test]
fn an_uninstall_finds_the_selected_installation() -> TestResult {
    let install = Install::empty()?;
    let out = uninstall(&install, &[])?;
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("Nothing to remove"), "{}", text(&out));

    let custom = install.home().join("my plugins").join("agy-fast");
    for flag in ["--target", "--dir"] {
        let dir = custom.to_string_lossy();
        let out = install.run(&["install", flag, &dir])?;
        assert!(out.status.success(), "{}", text(&out));
        let out = uninstall(&install, &[&format!("{flag}=~/my plugins/agy-fast")])?;
        assert!(out.status.success(), "{}", text(&out));
        assert!(!custom.exists(), "{flag}: {}", text(&out));
        let out = uninstall(&install, &[flag, &dir])?;
        assert!(out.status.success(), "{}", text(&out));
        assert!(text(&out).contains("Nothing to remove"), "{}", text(&out));
    }
    Ok(())
}

#[test]
fn an_uninstall_does_not_start_the_program_of_a_project() -> TestResult {
    let install = Install::empty()?;
    let project = install.tmp.path().join("work");
    let (plugin, started) = (
        project.join(".agents/plugins/agy-fast"),
        project.join("started"),
    );
    fs::create_dir_all(plugin.join("bin"))?;
    fs::write(
        binary(&plugin),
        format!("#!/bin/sh\n: > '{}'\n", started.display()),
    )?;
    fs::set_permissions(binary(&plugin), fs::Permissions::from_mode(0o755))?;
    let dir = project.to_string_lossy();
    for args in [vec!["--project"], vec!["--project", &dir]] {
        let out = uninstall(&install, &args)?;
        assert!(!out.status.success(), "{args:?}: {}", text(&out));
        assert!(text(&out).contains("--bin"), "{}", text(&out));
        assert!(!started.exists(), "{args:?} started the program");
    }
    let trusted = env!("CARGO_BIN_EXE_agy-fast-mcp");
    fs::write(plugin.join("plugin.json"), r#"{"name":"agy-fast"}"#)?;
    let out = uninstall(&install, &["--project", &dir, "--bin", trusted])?;
    assert!(out.status.success(), "{}", text(&out));
    assert!(!plugin.exists());
    Ok(())
}
