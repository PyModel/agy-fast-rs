//! Installs and uninstalls that run at the same time.

use super::*;
use rustix::fs::{FlockOperation, flock};

fn hold(lock: &Path) -> Result<fs::File, Box<dyn std::error::Error>> {
    let file = fs::OpenOptions::new().write(true).open(lock)?;
    flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    Ok(file)
}

#[test]
fn an_install_waits_for_the_install_that_holds_the_lock() -> TestResult {
    let install = Install::new()?;
    let lock = hold(&install.home().join(".gemini/cache/agy-fast/update.lock"))?;
    let child = WaitingInstall::start(&install, &["install"])?;
    // What the other install writes at its end must survive this one.
    let rule = install.plugin().join("rules").join("mine.local.md");
    fs::write(&rule, "written under the lock")?;
    drop(lock);
    child.finish()?;
    assert_eq!(fs::read_to_string(&rule)?, "written under the lock");
    Ok(())
}

/// An install with an isolated profile as its target has another lock than a global one.
#[test]
fn a_global_install_waits_for_an_install_into_an_isolated_profile() -> TestResult {
    let install = Install::empty()?;
    let plugins = install
        .home()
        .join(".t3/userdata/providers/antigravity/abcd1234-0000/config/plugins");
    fs::create_dir_all(&plugins)?;
    let profile = plugins.join("agy-fast");
    let out = install.run(&["install", "--target", &profile.to_string_lossy()])?;
    assert!(out.status.success(), "{}", text(&out));
    let locks = install.home().join(".gemini/cache/agy-fast/installs");
    let own = fs::read_dir(locks)?.next().ok_or("no lock directory")??;
    let lock = hold(&own.path().join("update.lock"))?;
    let stage = plugins.join(".agy-fast.agy-stage-live01");
    fs::create_dir_all(stage.join("bin"))?;

    let child = WaitingInstall::start(&install, &["install"])?;
    assert!(stage.exists(), "the stage of a live install is gone");
    fs::remove_dir_all(&stage)?;
    drop(lock);
    child.finish()?;
    assert!(install.doctor()?.0);
    Ok(())
}

/// A global install replaces the directory of a profile with a link to its own. The next
/// install into that profile replaces the link, so both must still use one lock.
#[test]
fn a_linked_profile_keeps_its_own_lock() -> TestResult {
    let install = Install::empty()?;
    let plugins = install
        .home()
        .join(".t3/userdata/providers/antigravity/abcd1234-0000/config/plugins");
    fs::create_dir_all(&plugins)?;
    let profile = plugins.join("agy-fast");
    let out = install.run(&["install", "--target", &profile.to_string_lossy()])?;
    assert!(out.status.success(), "{}", text(&out));
    let out = install.run(&["install"])?;
    assert!(out.status.success(), "{}", text(&out));
    assert!(fs::symlink_metadata(&profile)?.is_symlink());

    let locks = install.home().join(".gemini/cache/agy-fast/installs");
    let own = fs::read_dir(locks)?.next().ok_or("no lock directory")??;
    let lock = hold(&own.path().join("update.lock"))?;
    let child = WaitingInstall::start(&install, &["install"])?;
    drop(lock);
    child.finish()
}

#[test]
fn an_uninstall_removes_what_the_install_before_it_added() -> TestResult {
    let install = Install::new()?;
    let lock = hold(&install.home().join(".gemini/cache/agy-fast/update.lock"))?;
    let child = WaitingInstall::start(&install, &["uninstall"])?;
    let plugins = install
        .home()
        .join(".t3/userdata/providers/antigravity/abcd1234-0000/config/plugins");
    fs::create_dir_all(&plugins)?;
    std::os::unix::fs::symlink(install.plugin(), plugins.join("agy-fast"))?;
    drop(lock);
    child.finish()?;
    assert_eq!(fs::read_dir(&plugins)?.count(), 0, "a dangling link stayed");
    Ok(())
}

/// An update writes to the files behind a link and has the lock of those files, not the one of the
/// directory entry.
#[test]
fn an_install_into_the_directory_behind_a_link_waits_for_an_update() -> TestResult {
    let install = Install::empty()?;
    let real = install.home().join("dotfiles").join("agy-fast");
    let target = real.to_string_lossy().into_owned();
    let out = install.run(&["install", "--target", &target])?;
    assert!(out.status.success(), "{}", text(&out));
    fs::create_dir_all(install.plugin().parent().ok_or("no parent")?)?;
    std::os::unix::fs::symlink(&real, install.plugin())?;

    let update_lock = install.home().join(".gemini/cache/agy-fast/update.lock");
    fs::write(&update_lock, "")?;
    let lock = hold(&update_lock)?;
    let child = WaitingInstall::start(&install, &["install", "--target", &target])?;
    drop(lock);
    child.finish()
}

/// With this variable every directory has the same lock, which a process holds only once.
#[test]
fn one_cache_directory_for_all_profiles_does_not_block_an_install() -> TestResult {
    let install = Install::empty()?;
    let profile = ".t3/userdata/providers/antigravity/abcd1234-0000/config";
    fs::create_dir_all(install.home().join(profile))?;
    for command in ["install", "install", "uninstall"] {
        let out = install
            .command(&[command])
            .env("AGY_FAST_CACHE_DIR", install.tmp.path().join("cache"))
            .output()?;
        assert!(out.status.success(), "{command}: {}", text(&out));
        let shown = text(&out);
        assert!(!shown.contains("Waiting for another"), "{command}: {shown}");
    }
    assert!(
        !install
            .home()
            .join(profile)
            .join("plugins/agy-fast")
            .exists()
    );
    Ok(())
}
