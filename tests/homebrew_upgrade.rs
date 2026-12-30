//! `brew upgrade` replaces its own copy only, so the next session start must notice that the
//! plugin is older and look for the release, also before the normal check interval ends.

#![forbid(unsafe_code)]
#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agy_fast::phase2::updater::{
    EnvMap, HttpBytesResponse, HttpClient, HttpResponse, UpdateRunOptions, UpdateRunStatus,
    UpdateState, UpdateStatePatch, claim_background_check, due_background_check, read_update_state,
    resolve_updater_settings, run_plugin_update, skip_update_version, write_update_state,
};
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use jiff::Timestamp;
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");
const MINUTE_MS: i64 = 60 * 1000;

struct Setup {
    root: tempfile::TempDir,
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
            root,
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

    fn env(&self, extra: &[(&str, &str)]) -> EnvMap {
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let mut env = EnvMap::new();
        env.insert("HOME".into(), text(&self.home));
        env.insert("USERPROFILE".into(), text(&self.home));
        env.insert("HOMEBREW_PREFIX".into(), text(&self.prefix));
        env.insert("AGY_FAST_AUTO_UPDATE".into(), "auto".into());
        for (key, value) in extra {
            env.insert((*key).into(), (*value).into());
        }
        env
    }

    fn is_due(&self, installed: &str, extra: &[(&str, &str)], state: &UpdateState) -> bool {
        let env = self.env(extra);
        let settings = resolve_updater_settings(&env);
        let now = Timestamp::now();
        due_background_check(state, &settings, &self.plugin, installed, &env, now).is_some()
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
    for official in [
        "https://github.com/PyModel/agy-fast-rs",
        "https://github.com/pymodel/agy-fast-rs.git",
        "git@github.com:PyModel/agy-fast-rs.git",
    ] {
        let repo = [("AGY_FAST_REPO", official)];
        assert!(setup.is_due("0.9.2", &repo, &state), "{official}");
    }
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

/// GitHub allows only a few requests per hour without a login, and a check can end without an
/// update: the download failed, the user skipped a later release, or the mode is `notify`.
#[test]
fn each_homebrew_release_gets_one_early_check() -> TestResult {
    let setup = Setup::new()?;
    setup.brew_link("0.9.3")?;
    let fresh = checked_an_hour_ago(Some("0.9.3"))?;
    let looked_at = UpdateState {
        homebrew_checked_version: Some("0.9.3".into()),
        ..fresh.clone()
    };
    for mode in ["auto", "notify"] {
        let mode = [("AGY_FAST_AUTO_UPDATE", mode)];
        assert!(setup.is_due("0.9.2", &mode, &fresh), "{mode:?} first");
        assert!(!setup.is_due("0.9.2", &mode, &looked_at), "{mode:?} again");
    }
    let long_ago = UpdateState {
        last_check_at: Some(minutes_ago(5 * 60)?),
        ..looked_at.clone()
    };
    assert!(setup.is_due("0.9.2", &[], &long_ago), "normal interval");
    let just_tried = UpdateState {
        last_check_attempt_at: Some(minutes_ago(1)?),
        ..fresh
    };
    assert!(!setup.is_due("0.9.2", &[], &just_tried), "tried just now");
    setup.brew_link("0.10.0")?;
    assert!(setup.is_due("0.9.2", &[], &looked_at), "next release");
    Ok(())
}

#[test]
fn a_plugin_that_the_updater_cannot_replace_gets_no_early_check() -> TestResult {
    let setup = Setup::new()?;
    setup.brew_link("0.9.3")?;
    let state = checked_an_hour_ago(None)?;
    assert!(setup.is_due("0.9.2", &[], &state), "copied native plugin");

    let (program, parked) = (
        setup.plugin.join("bin/agy-fast-mcp"),
        setup.home.join("parked"),
    );
    fs::rename(&program, &parked)?;
    assert!(!setup.is_due("0.9.2", &[], &state), "not a native plugin");
    fs::rename(&parked, &program)?;

    let real = setup.home.join("checkout");
    fs::rename(&setup.plugin, &real)?;
    std::os::unix::fs::symlink(&real, &setup.plugin)?;
    assert!(!setup.is_due("0.9.2", &[], &state), "linked plugin");
    Ok(())
}

#[test]
fn a_clean_git_clone_gets_the_early_homebrew_check_and_a_dirty_clone_does_not() -> TestResult {
    let setup = Setup::new()?;
    setup.brew_link("0.9.3")?;
    let state = checked_an_hour_ago(None)?;

    let origin = setup.root.path().join("origin");
    fs::create_dir_all(&origin)?;
    let run_git = |cwd: &Path, args: &[&str]| -> TestResult {
        let mut cmd = Command::new("git");
        cmd.args(["-c", "commit.gpgsign=false", "-c", "tag.gpgSign=false"])
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "")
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
        let out = cmd.output_busy_retry()?;
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    };
    run_git(&origin, &["init", "-b", "main"])?;
    run_git(&origin, &["config", "user.email", "test@example.com"])?;
    run_git(&origin, &["config", "user.name", "Test"])?;
    fs::write(
        origin.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.9.2"}"#,
    )?;
    run_git(&origin, &["add", "."])?;
    run_git(&origin, &["commit", "-m", "init"])?;

    let bare = setup.root.path().join("origin.git");
    run_git(
        setup.root.path(),
        &[
            "clone",
            "--bare",
            &origin.to_string_lossy(),
            &bare.to_string_lossy(),
        ],
    )?;

    fs::remove_dir_all(&setup.plugin)?;
    run_git(
        setup.root.path(),
        &[
            "clone",
            &bare.to_string_lossy(),
            &setup.plugin.to_string_lossy(),
        ],
    )?;
    assert!(
        setup.is_due("0.9.2", &[], &state),
        "clean git clone should trigger early Homebrew check"
    );

    fs::write(setup.plugin.join("local-note.txt"), "dirty")?;
    assert!(
        !setup.is_due("0.9.2", &[], &state),
        "dirty git clone must not trigger early Homebrew check"
    );
    Ok(())
}

/// The hook of a session writes the state while the user saves a choice.
#[test]
fn parallel_writers_do_not_lose_the_changes_of_each_other() -> TestResult {
    let home = tempfile::tempdir()?;
    let mut env = EnvMap::new();
    let text = home.path().to_string_lossy().into_owned();
    env.insert("HOME".into(), text.clone());
    env.insert("USERPROFILE".into(), text);
    std::thread::scope(|scope| {
        let attempts = scope.spawn(|| {
            (0..60).try_for_each(|i| {
                let patch = UpdateStatePatch {
                    last_check_attempt_at: Some(Some(i.to_string())),
                    ..UpdateStatePatch::default()
                };
                // Longer than the poll of a waiting writer, so that both get their turn.
                std::thread::sleep(std::time::Duration::from_millis(6));
                write_update_state(patch, &env, None).map(drop)
            })
        });
        for minor in 0..60 {
            let version = format!("0.{minor}.0");
            skip_update_version(&version, &env, None)?;
            let saved = read_update_state(&env, None).skipped_version;
            assert_eq!(saved.as_deref(), Some(version.as_str()), "lost at once");
        }
        attempts.join().map_err(|_| "a writer panicked")??;
        Ok::<_, Box<dyn std::error::Error>>(())
    })?;
    let state = read_update_state(&env, None);
    assert_eq!(state.skipped_version.as_deref(), Some("0.59.0"));
    assert_eq!(state.last_check_attempt_at.as_deref(), Some("59"));
    Ok(())
}

/// Hosts can start several sessions at once, and each of them reads the same old state.
#[test]
fn only_one_of_many_session_starts_may_check() -> TestResult {
    let setup = Setup::new()?;
    setup.brew_link("0.9.3")?;
    let env = setup.env(&[]);
    let old = checked_an_hour_ago(Some("0.9.2"))?;
    for round in 0..20 {
        let patch = UpdateStatePatch {
            last_check_at: Some(old.last_check_at.clone()),
            last_check_attempt_at: Some(old.last_check_attempt_at.clone()),
            ..UpdateStatePatch::default()
        };
        write_update_state(patch, &env, Some(&setup.plugin))?;
        let settings = resolve_updater_settings(&env);
        let gate = std::sync::Barrier::new(8);
        let claims = std::thread::scope(|scope| {
            let starts: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        gate.wait();
                        claim_background_check(&settings, &setup.plugin, "0.9.2", &env)
                    })
                })
                .collect();
            starts
                .into_iter()
                .map(|start| usize::from(start.join().unwrap_or(false)))
                .sum::<usize>()
        });
        assert_eq!(claims, 1, "round {round}");
    }
    Ok(())
}

struct NoNetwork;

impl HttpClient for NoNetwork {
    fn get(&self, _: &str, _: &[(&str, &str)], _: u64) -> Result<HttpResponse, String> {
        Err("no network".into())
    }

    fn get_bytes(
        &self,
        _: &str,
        _: &[(&str, &str)],
        _: u64,
        _: usize,
    ) -> Result<HttpBytesResponse, String> {
        Err("no network".into())
    }
}

/// An updater that finds another one at work has looked at nothing, so the early check stays.
#[test]
fn only_an_updater_that_works_uses_up_the_early_check() -> TestResult {
    let setup = Setup::new()?;
    setup.brew_link("0.9.3")?;
    fs::write(
        setup.plugin.join("plugin.json"),
        json!({"name": "agy-fast", "version": "0.9.2"}).to_string(),
    )?;
    // Git must not find the release either.
    let env = setup.env(&[("PATH", "/nonexistent")]);
    let check = |background| {
        let status = run_plugin_update(&UpdateRunOptions {
            plugin_dir: setup.plugin.clone(),
            background,
            env: Some(&env),
            http_client: Some(&NoNetwork),
            ..UpdateRunOptions::default()
        })
        .status;
        let state = read_update_state(&env, Some(&setup.plugin));
        (status, state.homebrew_checked_version)
    };
    let lock = setup.home.join(".gemini/cache/agy-fast/update.lock");
    // This creates the private directory of the lock file.
    write_update_state(UpdateStatePatch::default(), &env, Some(&setup.plugin))?;
    let other = fs::File::create(&lock)?;
    flock(&other, FlockOperation::LockExclusive)?;
    assert_eq!(check(true), (UpdateRunStatus::SkippedLocked, None));
    // A child process of another test can still have a copy of the open file.
    flock(&other, FlockOperation::Unlock)?;
    assert_eq!(check(false), (UpdateRunStatus::Error, None), "by hand");
    let done = Some("0.9.3".to_owned());
    assert_eq!(check(true), (UpdateRunStatus::Error, done));
    Ok(())
}

/// Runs the real hook and reads what it records before it starts the updater. The lock file is a
/// directory, so that updater stops before it uses the network and leaves nothing to check here.
#[test]
fn session_start_records_the_attempt_for_a_homebrew_upgrade() -> TestResult {
    let setup = Setup::new()?;
    let cache = setup.home.join("cache");
    fs::create_dir_all(cache.join("update.lock"))?;
    fs::write(
        setup.plugin.join("plugin.json"),
        json!({"name": "agy-fast", "version": "0.9.2"}).to_string(),
    )?;
    let before = checked_an_hour_ago(Some("0.9.2"))?;
    let state_file = cache.join("update-state.json");
    let recorded = || -> Result<(Value, Value), Box<dyn std::error::Error>> {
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
        Ok((
            state["lastCheckAttemptAt"].clone(),
            state["homebrewCheckedVersion"].clone(),
        ))
    };
    let old_attempt = json!(before.last_check_attempt_at);
    setup.brew_link("0.9.2")?;
    assert_eq!(recorded()?, (old_attempt.clone(), Value::Null));
    setup.brew_link("0.9.3")?;
    let (attempt, version) = recorded()?;
    assert_ne!(attempt, old_attempt, "no attempt was recorded");
    assert_eq!(version, Value::Null, "this updater could not work");
    Ok(())
}
