//! Integration tests for Fixes 8, 9, and 10b (connections, routing prune lock,
//! and updater `installs/` directory permissions).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use agy_fast::utils::telemetry::TelemetryPaths;
use agy_fast::utils::telemetry::connections::ConnectionSummary;
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

pub(super) fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        Ok(tmp.path().to_path_buf())
    } else {
        fs::canonicalize(tmp.path())
    }
}

fn telemetry_paths(root: &Path) -> TelemetryPaths {
    TelemetryPaths {
        cache_dir: root.to_owned(),
        telemetry_dir: root.join("store"),
        strict_dirs: vec![root.to_owned()],
    }
}

#[test]
fn connection_scan_handles_future_mtimes_and_skips_stray_files() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = real_home(&tmp)?;
    let paths = telemetry_paths(&root);
    let dir = paths.telemetry_dir.join("connections");
    fs::create_dir_all(&dir)?;

    let write_marker = |name: &str, len: u64, mtime: SystemTime| -> std::io::Result<()> {
        let file = fs::File::create(dir.join(name))?;
        file.set_len(len)?;
        file.set_modified(mtime)?;
        Ok(())
    };

    let future = SystemTime::now() + Duration::from_secs(30);
    write_marker(&format!("{:032x}.live", 1), 1, future)?;
    write_marker(&format!("{:032x}.live", 2), 2, future)?;
    for i in 2..512 {
        let file = fs::File::create(dir.join(format!("{:032x}.live", i + 1)))?;
        file.set_len(0)?;
    }
    fs::write(dir.join(".DS_Store"), b"stray")?;
    fs::write(dir.join("note.txt"), b"ignore")?;

    let counts = ConnectionSummary::collect([&paths]);
    assert_eq!(counts.read_errors, 0);
    assert_eq!(counts.stale, 0);
    assert_eq!(counts.ready, 1);
    assert_eq!(counts.used, 1);
    assert_eq!(counts.loaded, 510);
    assert!(!counts.truncated);

    // One more valid `.live` file exceeds MAX_ENTRIES (512).
    write_marker(&format!("{:032x}.live", 999), 0, SystemTime::now())?;
    assert!(ConnectionSummary::collect([&paths]).truncated);
    Ok(())
}

#[test]
fn connection_scan_rejects_markers_more_than_30_seconds_ahead() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let paths = telemetry_paths(&real_home(&tmp)?);
    let dir = paths.telemetry_dir.join("connections");
    fs::create_dir_all(&dir)?;
    let marker = dir.join(format!("{:032x}.live", 1));
    // The limit is 30 seconds. 45 leaves this test 15 seconds to read the marker.
    for ahead in [Duration::from_secs(45), Duration::from_secs(365 * 86_400)] {
        let file = fs::File::create(&marker)?;
        file.set_len(2)?;
        file.set_modified(SystemTime::now() + ahead)?;
        drop(file);

        let counts = ConnectionSummary::collect([&paths]);
        assert_eq!(counts.used, 0, "{ahead:?}");
        assert_eq!(counts.stale, 0, "{ahead:?}");
        assert_eq!(counts.read_errors, 1, "{ahead:?}");
        assert!(marker.is_file());
    }
    Ok(())
}

#[test]
fn connection_scan_bounds_large_directories_of_stray_files() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = real_home(&tmp)?;
    let paths = telemetry_paths(&root);
    let dir = paths.telemetry_dir.join("connections");
    fs::create_dir_all(&dir)?;

    // MAX_DIR_SCAN is MAX_ENTRIES * 4 = 2048.
    for i in 0..=2048 {
        fs::File::create(dir.join(format!("stray-{i:04}.tmp")))?;
    }
    let counts = ConnectionSummary::collect([&paths]);
    assert!(counts.truncated);
    assert_eq!(counts.loaded, 0);
    assert_eq!(counts.read_errors, 0);
    Ok(())
}

#[cfg(unix)]
pub(super) fn hold_exclusive_lock(path: &Path) -> std::io::Result<fs::File> {
    use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = fs::File::from(open(path, flags, Mode::RUSR | Mode::WUSR)?);
    flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    Ok(file)
}

#[cfg(windows)]
pub(super) fn hold_exclusive_lock(path: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(path)
}

fn post_search_hook(home: &Path, conv: &str) -> TestResult {
    let payload = json!({
        "hookEventName": "PostToolUse",
        "conversationId": conv,
        "cwd": home.to_string_lossy(),
        "toolCall": {
            "id": "call_1",
            "name": "run_command",
            "args": { "CommandLine": "rg -n needle src" },
        },
    });
    let mut cmd = Command::new(BIN);
    cmd.arg("routing-hook")
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_CACHE_DIR",
        "AGY_FAST_TELEMETRY_DIR",
        "AGY_FAST_ROUTING_REMINDERS",
    ] {
        cmd.env_remove(key);
    }
    let mut child = cmd.spawn()?;
    if let Some(mut pipe) = child.stdin.take() {
        pipe.write_all(payload.to_string().as_bytes())?;
    }
    let out = child.wait_with_output()?;
    assert!(out.status.success(), "routing-hook exited {:?}", out.status);
    Ok(())
}

#[test]
fn routing_hook_skips_prune_while_prune_lock_is_held() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let routing = home.join(".gemini/cache/agy-fast/routing");
    fs::create_dir_all(&routing)?;
    let stale = routing.join("00000000-0000-4000-8000-000000000099");
    fs::File::create(&stale)?
        .set_modified(SystemTime::now() - Duration::from_secs(10 * 24 * 3600))?;

    let lock = hold_exclusive_lock(&routing.join(".prune-lock"))?;
    let conv1 = "11111111-0000-4000-8000-000000000001";
    post_search_hook(&home, conv1)?;
    assert!(routing.join(conv1).exists(), "hook still records marker");
    assert!(stale.exists(), "held .prune-lock must skip prune");

    drop(lock);
    let conv2 = "11111111-0000-4000-8000-000000000002";
    post_search_hook(&home, conv2)?;
    assert!(routing.join(conv2).exists());
    assert!(!stale.exists(), "free .prune-lock must allow prune");
    Ok(())
}

#[cfg(unix)]
#[test]
fn updater_creates_and_tightens_installs_directories_to_0700() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let root = real_home(&tmp)?;
    let home = root.join("home");
    let custom_plugin = root.join("other-plugin");
    fs::create_dir_all(&custom_plugin)?;

    let mut env = agy_fast::phase2::updater::EnvMap::new();
    let home_str = home.to_string_lossy().into_owned();
    env.insert("HOME".into(), home_str.clone());
    env.insert("USERPROFILE".into(), home_str);

    agy_fast::phase2::updater::skip_update_version("0.9.9", &env, Some(&custom_plugin))?;
    let installs = home.join(".gemini/cache/agy-fast/installs");
    let mut subdirs = fs::read_dir(&installs)?.collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(subdirs.len(), 1);
    let hash_dir = subdirs.remove(0).path();
    assert_eq!(
        fs::symlink_metadata(&installs)?.permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::symlink_metadata(&hash_dir)?.permissions().mode() & 0o777,
        0o700
    );

    fs::set_permissions(&installs, fs::Permissions::from_mode(0o755))?;
    fs::set_permissions(&hash_dir, fs::Permissions::from_mode(0o755))?;
    agy_fast::phase2::updater::skip_update_version("0.9.10", &env, Some(&custom_plugin))?;
    assert_eq!(
        fs::symlink_metadata(&installs)?.permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::symlink_metadata(&hash_dir)?.permissions().mode() & 0o777,
        0o700
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn custom_cache_dir_named_installs_does_not_include_parent_in_strict_dirs() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let root = real_home(&tmp)?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
    let custom_cache = root.join("installs");
    let mut env = agy_fast::phase2::updater::EnvMap::new();
    let home_str = root.to_string_lossy().into_owned();
    env.insert("HOME".into(), home_str.clone());
    env.insert("USERPROFILE".into(), home_str);
    env.insert(
        "AGY_FAST_CACHE_DIR".into(),
        custom_cache.to_string_lossy().into_owned(),
    );
    agy_fast::phase2::updater::skip_update_version("0.9.11", &env, None)?;
    assert!(custom_cache.join("update-state.json").exists());
    assert_eq!(
        fs::symlink_metadata(&root)?.permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(
        fs::symlink_metadata(&custom_cache)?.permissions().mode() & 0o777,
        0o700
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn custom_cache_dir_with_installs_suffix_keeps_parent_mode_and_symlink() -> TestResult {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = tempfile::tempdir()?;
    let root = real_home(&tmp)?;
    let real_agy_fast = root.join("real-agy-fast");
    let installs = real_agy_fast.join("installs");
    let private_cache = installs.join("private");
    fs::create_dir_all(&installs)?;
    fs::set_permissions(&installs, fs::Permissions::from_mode(0o755))?;
    let cache_dir = root.join("cache");
    fs::create_dir_all(&cache_dir)?;
    let symlink_agy_fast = cache_dir.join("agy-fast");
    symlink(&real_agy_fast, &symlink_agy_fast)?;
    let override_path = symlink_agy_fast.join("installs/private");

    let mut env = agy_fast::phase2::updater::EnvMap::new();
    let home_str = root.to_string_lossy().into_owned();
    env.insert("HOME".into(), home_str.clone());
    env.insert("USERPROFILE".into(), home_str);
    env.insert(
        "AGY_FAST_CACHE_DIR".into(),
        override_path.to_string_lossy().into_owned(),
    );

    agy_fast::phase2::updater::skip_update_version("0.9.12", &env, None)?;
    assert!(private_cache.join("update-state.json").exists());
    assert_eq!(
        fs::symlink_metadata(&installs)?.permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(
        fs::symlink_metadata(&private_cache)?.permissions().mode() & 0o777,
        0o700
    );
    Ok(())
}
