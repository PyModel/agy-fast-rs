//! `brew upgrade` replaces its own copy only, so the next session start must notice that the
//! plugin is older and look for the release, also before the normal check interval ends.

#![forbid(unsafe_code)]
#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agy_fast::phase2::updater::{
    EnvMap, UpdateState, is_background_check_due, resolve_updater_settings,
};
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use jiff::Timestamp;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");
const MINUTE_MS: i64 = 60 * 1000;

struct Setup {
    _root: tempfile::TempDir,
    home: PathBuf,
    prefix: PathBuf,
    plugin: PathBuf,
}

impl Setup {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let plugin = home.join(".gemini/config/plugins/agy-fast");
        // The hook takes the plugin directory from the place of its own program.
        fs::create_dir_all(plugin.join("bin"))?;
        fs::copy(BIN, plugin.join("bin/agy-fast-mcp"))?;
        Ok(Self {
            home,
            prefix: root.path().join("brew"),
            plugin,
            _root: root,
        })
    }

    /// Creates the keg and links it as `brew upgrade` does.
    fn brew_link(&self, version: &str) -> TestResult {
        let bin = self.prefix.join("Cellar/agy-fast-rs").join(version);
        fs::create_dir_all(bin.join("bin"))?;
        fs::write(bin.join("bin/agy-fast-mcp"), "")?;
        let opt = self.prefix.join("opt");
        fs::create_dir_all(&opt)?;
        let link = opt.join("agy-fast-rs");
        if fs::symlink_metadata(&link).is_ok() {
            fs::remove_file(&link)?;
        }
        std::os::unix::fs::symlink(Path::new("../Cellar/agy-fast-rs").join(version), link)?;
        Ok(())
    }

    fn is_due(&self, installed: &str, extra: &[(&str, &str)], state: &UpdateState) -> bool {
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let mut env = EnvMap::new();
        env.insert("HOME".into(), text(&self.home));
        env.insert("USERPROFILE".into(), text(&self.home));
        env.insert("HOMEBREW_PREFIX".into(), text(&self.prefix));
        env.insert("AGY_FAST_AUTO_UPDATE".into(), "auto".into());
        for (key, value) in extra {
            env.insert((*key).into(), (*value).into());
        }
        let settings = resolve_updater_settings(&env);
        let now = Timestamp::now().as_millisecond();
        is_background_check_due(state, &settings, &self.plugin, installed, &env, now)
    }
}

fn minutes_ago(minutes: i64) -> Result<String, jiff::Error> {
    let at = Timestamp::now().as_millisecond() - minutes * MINUTE_MS;
    Ok(Timestamp::from_millisecond(at)?.to_string())
}

/// The last check was inside the interval of four hours, but not a moment ago.
fn checked_an_hour_ago(latest: Option<&str>) -> Result<UpdateState, jiff::Error> {
    Ok(UpdateState {
        last_check_at: Some(minutes_ago(60)?),
        last_check_attempt_at: Some(minutes_ago(60)?),
        latest_version: latest.map(str::to_owned),
        ..UpdateState::default()
    })
}

#[test]
fn a_homebrew_upgrade_ends_the_check_interval_early() -> TestResult {
    let setup = Setup::new()?;
    let state = checked_an_hour_ago(Some("0.9.2"))?;
    assert!(!setup.is_due("0.9.2", &[], &state), "no Homebrew copy");

    setup.brew_link("0.9.2")?;
    assert!(!setup.is_due("0.9.2", &[], &state), "same version");
    setup.brew_link("0.9.3")?;
    assert!(setup.is_due("0.9.2", &[], &state), "newer version");
    assert!(!setup.is_due("0.9.3", &[], &state), "already updated");
    assert!(!setup.is_due("0.10.0", &[], &state), "plugin is ahead");
    setup.brew_link("0.9.3_1")?;
    assert!(setup.is_due("0.9.2", &[], &state), "rebuilt keg");
    setup.brew_link("0.10.0")?;
    assert!(setup.is_due("0.9.3", &[], &state), "numeric order");
    Ok(())
}

#[test]
fn a_broken_homebrew_copy_is_no_reason_to_check() -> TestResult {
    let state = checked_an_hour_ago(None)?;
    let setup = Setup::new()?;
    setup.brew_link("HEAD-62350ed")?;
    assert!(!setup.is_due("0.9.2", &[], &state), "build without release");

    setup.brew_link("0.9.3")?;
    let keg = setup.prefix.join("Cellar/agy-fast-rs/0.9.3");
    fs::remove_file(keg.join("bin/agy-fast-mcp"))?;
    assert!(!setup.is_due("0.9.2", &[], &state), "keg has no program");
    fs::remove_dir_all(&keg)?;
    assert!(!setup.is_due("0.9.2", &[], &state), "dangling link");
    Ok(())
}

#[test]
fn the_settings_of_the_user_still_decide() -> TestResult {
    let setup = Setup::new()?;
    setup.brew_link("0.9.3")?;
    let state = checked_an_hour_ago(Some("0.9.2"))?;
    for (key, value) in [
        ("AGY_FAST_AUTO_UPDATE", "off"),
        ("AGY_FAST_UPDATE_CHANNEL", "main"),
        ("AGY_FAST_REPO", "https://github.com/example/agy-fast"),
    ] {
        assert!(!setup.is_due("0.9.2", &[(key, value)], &state), "{key}");
    }
    let skipped = UpdateState {
        skipped_version: Some("0.9.3".into()),
        ..state
    };
    assert!(!setup.is_due("0.9.2", &[], &skipped), "skipped release");
    Ok(())
}

/// GitHub allows only a few requests per hour without a login.
#[test]
fn a_release_that_stays_uninstalled_does_not_cause_a_check_at_every_start() -> TestResult {
    let setup = Setup::new()?;
    setup.brew_link("0.9.3")?;
    let (unknown, known) = (
        checked_an_hour_ago(Some("0.9.2"))?,
        checked_an_hour_ago(Some("0.9.3"))?,
    );
    let notify = [("AGY_FAST_AUTO_UPDATE", "notify")];
    assert!(setup.is_due("0.9.2", &notify, &unknown), "notice is new");
    assert!(!setup.is_due("0.9.2", &notify, &known), "notice was given");
    assert!(setup.is_due("0.9.2", &[], &known), "auto can install it");

    let just_tried = UpdateState {
        last_check_attempt_at: Some(minutes_ago(1)?),
        ..known.clone()
    };
    assert!(!setup.is_due("0.9.2", &[], &just_tried), "tried just now");

    let program = setup.plugin.join("bin/agy-fast-mcp");
    let parked = setup.home.join("parked");
    fs::rename(&program, &parked)?;
    assert!(!setup.is_due("0.9.2", &[], &known), "not a native plugin");
    fs::rename(&parked, &program)?;
    assert!(setup.is_due("0.9.2", &[], &known), "native again");

    let real = setup.home.join("checkout");
    fs::rename(&setup.plugin, &real)?;
    std::os::unix::fs::symlink(&real, &setup.plugin)?;
    assert!(!setup.is_due("0.9.2", &[], &known), "linked plugin");
    Ok(())
}

/// Runs the real hook. The lock file is a directory, so the updater that the hook starts stops
/// before it uses the network.
#[test]
fn session_start_acts_on_the_homebrew_upgrade() -> TestResult {
    let setup = Setup::new()?;
    let cache = setup.home.join("cache");
    fs::create_dir_all(cache.join("update.lock"))?;
    fs::write(
        setup.plugin.join("plugin.json"),
        json!({"name": "agy-fast", "version": "0.9.2"}).to_string(),
    )?;
    let before = checked_an_hour_ago(Some("0.9.2"))?;
    let state_file = cache.join("update-state.json");
    let attempt_after_start = || -> Result<Value, Box<dyn std::error::Error>> {
        fs::write(&state_file, serde_json::to_string(&before)?)?;
        let mut child = Command::new(setup.plugin.join("bin/agy-fast-mcp"))
            .arg("session-start")
            .current_dir(&setup.home)
            .env("HOME", &setup.home)
            .env("USERPROFILE", &setup.home)
            .env_remove("PLUGIN_ROOT")
            .env_remove("AGY_PLUGIN_ROOT")
            .env("HOMEBREW_PREFIX", &setup.prefix)
            .env("AGY_FAST_CACHE_DIR", &cache)
            .env("AGY_FAST_AUTO_UPDATE", "auto")
            .env("AGY_FAST_SWARM_RULES", "off")
            .env_remove("AGY_FAST_REPO")
            .env_remove("AGY_FAST_UPDATE_CHANNEL")
            .env_remove("AGY_FAST_UPDATE_INTERVAL_HOURS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_busy_retry()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(json!({ "cwd": setup.home }).to_string().as_bytes())?;
        }
        let out = child.wait_with_output()?;
        assert!(out.status.success(), "session-start failed: {out:?}");
        let state: Value = serde_json::from_slice(&fs::read(&state_file)?)?;
        Ok(state["lastCheckAttemptAt"].clone())
    };
    let old_attempt = json!(before.last_check_attempt_at);
    setup.brew_link("0.9.2")?;
    assert_eq!(attempt_after_start()?, old_attempt, "nothing to do");
    setup.brew_link("0.9.3")?;
    assert_ne!(attempt_after_start()?, old_attempt, "no update was started");
    Ok(())
}
