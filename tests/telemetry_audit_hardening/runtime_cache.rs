//! Integration tests for Fixes 8, 9, 10a, and 10b (connections, routing prune lock,
//! swarm-rules stale pruning, and updater `installs/` directory permissions).

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use agy_fast::utils::swarm_rules::{
    SWARM_RULES_EXCLUDE_END, SWARM_RULES_EXCLUDE_START, SWARM_RULES_STATE_FILENAME,
    SwarmRulesStateFile, SwarmRulesSyncOptions, SwarmRulesSyncStatus, SwarmRulesTrackedEntry,
    sync_workspace_swarm_rules,
};
use agy_fast::utils::telemetry::TelemetryPaths;
use agy_fast::utils::telemetry::connections::ConnectionSummary;
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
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
fn hold_exclusive_lock(path: &Path) -> std::io::Result<fs::File> {
    use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = fs::File::from(open(path, flags, Mode::RUSR | Mode::WUSR)?);
    flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    Ok(file)
}

#[cfg(windows)]
fn hold_exclusive_lock(path: &Path) -> std::io::Result<fs::File> {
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

fn git_cmd(cwd: &Path, home: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", home)
        .env("USERPROFILE", home);
    cmd
}

#[tokio::test]
async fn swarm_rules_prunes_dead_entries_and_orphaned_excludes() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = real_home(&tmp)?;
    let home = root.join("home");
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    let cache = home.join(".gemini/cache/agy-fast");
    let repo = root.join("repo");
    let surviving_ws = root.join("surviving");
    let partial_ws = root.join("partial");
    fs::create_dir_all(&plugin)?;
    fs::create_dir_all(&cache)?;
    fs::create_dir_all(&repo)?;
    fs::create_dir_all(&surviving_ws)?;
    fs::create_dir_all(&partial_ws)?;

    let status = git_cmd(&repo, &home).args(["init", "-q"]).status()?;
    assert!(status.success(), "git init failed");
    let info_dir = repo.join(".git/info");
    fs::create_dir_all(&info_dir)?;
    let exclude_path = info_dir.join("exclude");
    fs::write(
        &exclude_path,
        format!(
            "*.log\n{SWARM_RULES_EXCLUDE_START}\n/dead/GEMINI.md\n/shared/GEMINI.md\n/GEMINI.md\n{SWARM_RULES_EXCLUDE_END}\n"
        ),
    )?;

    let surviving_file = surviving_ws.join("GEMINI.md");
    fs::write(&surviving_file, "# keep\n")?;
    let dead_ws_a = root.join("gone-a");
    let dead_ws_b = root.join("gone-b");
    let dead_ws_c = root.join("gone-c");
    let exclude_str = exclude_path.to_string_lossy().into_owned();
    let seeded = SwarmRulesStateFile {
        version: 1,
        entries: vec![
            SwarmRulesTrackedEntry {
                workspace_dir: dead_ws_a.to_string_lossy().into_owned(),
                file_path: dead_ws_a.join("GEMINI.md").to_string_lossy().into_owned(),
                created_file: true,
                exclude_path: Some(exclude_str.clone()),
                exclude_entry: Some("/dead/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
            SwarmRulesTrackedEntry {
                workspace_dir: dead_ws_b.to_string_lossy().into_owned(),
                file_path: dead_ws_b.join("GEMINI.md").to_string_lossy().into_owned(),
                created_file: true,
                exclude_path: Some(exclude_str.clone()),
                exclude_entry: Some("/shared/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
            SwarmRulesTrackedEntry {
                workspace_dir: dead_ws_c.to_string_lossy().into_owned(),
                file_path: dead_ws_c.join("GEMINI.md").to_string_lossy().into_owned(),
                created_file: true,
                exclude_path: Some(exclude_str.clone()),
                exclude_entry: Some("/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
            SwarmRulesTrackedEntry {
                workspace_dir: surviving_ws.to_string_lossy().into_owned(),
                file_path: surviving_file.to_string_lossy().into_owned(),
                created_file: true,
                exclude_path: Some(exclude_str),
                exclude_entry: Some("/shared/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
            SwarmRulesTrackedEntry {
                workspace_dir: partial_ws.to_string_lossy().into_owned(),
                file_path: partial_ws.join("GEMINI.md").to_string_lossy().into_owned(),
                created_file: true,
                exclude_path: None,
                exclude_entry: None,
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
        ],
    };
    let state_path = cache.join(SWARM_RULES_STATE_FILENAME);
    fs::write(&state_path, serde_json::to_string_pretty(&seeded)?)?;

    let mut env = HashMap::new();
    let home_str = home.to_string_lossy().into_owned();
    env.insert("HOME".into(), home_str.clone());
    env.insert("USERPROFILE".into(), home_str);
    let res = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
        workspace_dir: repo.clone(),
        plugin_dir: plugin,
        env: Some(env),
        force_enable: true,
    })
    .await;
    assert_eq!(res.status, SwarmRulesSyncStatus::Created);

    let saved: SwarmRulesStateFile = serde_json::from_str(&fs::read_to_string(&state_path)?)?;
    let paths: Vec<&str> = saved
        .entries
        .iter()
        .map(|e| e.workspace_dir.as_str())
        .collect();
    // Use the canonical workspace path reported by sync (Windows tempfile returns 8.3 short paths).
    let canonical_repo = res
        .file_path
        .as_ref()
        .and_then(|p| p.parent())
        .ok_or("missing synced file_path")?;
    assert!(
        paths.contains(&canonical_repo.to_string_lossy().as_ref()),
        "paths={paths:?} canonical_repo={canonical_repo:?}"
    );
    assert!(paths.contains(&surviving_ws.to_string_lossy().as_ref()));
    assert!(paths.contains(&partial_ws.to_string_lossy().as_ref()));
    assert!(!paths.contains(&dead_ws_a.to_string_lossy().as_ref()));
    assert!(!paths.contains(&dead_ws_b.to_string_lossy().as_ref()));
    assert!(!paths.contains(&dead_ws_c.to_string_lossy().as_ref()));

    let exclude_text = fs::read_to_string(&exclude_path)?;
    let exclude_lines: Vec<&str> = exclude_text.lines().map(str::trim).collect();
    assert!(exclude_lines.contains(&"*.log"), "{exclude_text}");
    assert!(
        exclude_lines.contains(&"/shared/GEMINI.md"),
        "{exclude_text}"
    );
    assert!(exclude_lines.contains(&"/GEMINI.md"), "{exclude_text}");
    assert!(
        !exclude_lines.contains(&"/dead/GEMINI.md"),
        "{exclude_text}"
    );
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

#[cfg(unix)]
#[tokio::test]
async fn swarm_rules_prune_refuses_symlinked_git_info_parent() -> TestResult {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir()?;
    let root = real_home(&tmp)?;
    let home = root.join("home");
    let plugin = root.join("plugin");
    let repo = root.join("repo");
    let victim_repo = root.join("victim");
    let outside_info = root.join("outside-info");
    let cache = home.join(".gemini/cache/agy-fast");
    fs::create_dir_all(&plugin)?;
    fs::create_dir_all(&repo)?;
    fs::create_dir_all(victim_repo.join(".git"))?;
    fs::write(victim_repo.join(".git/HEAD"), "ref: refs/heads/main\n")?;
    fs::create_dir_all(&outside_info)?;
    fs::create_dir_all(&cache)?;

    let outside_exclude = outside_info.join("exclude");
    let original = "# agy-fast:swarm-cli:start\n/dead/GEMINI.md\n# agy-fast:swarm-cli:end\n";
    fs::write(&outside_exclude, original)?;
    symlink(&outside_info, victim_repo.join(".git/info"))?;

    let status = git_cmd(&repo, &home).args(["init", "-q"]).status()?;
    assert!(status.success());

    let dead_ws = root.join("deleted-ws");
    let seeded = SwarmRulesStateFile {
        version: 1,
        entries: vec![SwarmRulesTrackedEntry {
            workspace_dir: dead_ws.to_string_lossy().into_owned(),
            file_path: dead_ws.join("GEMINI.md").to_string_lossy().into_owned(),
            created_file: true,
            exclude_path: Some(
                victim_repo
                    .join(".git/info/exclude")
                    .to_string_lossy()
                    .into_owned(),
            ),
            exclude_entry: Some("/dead/GEMINI.md".into()),
            updated_at: "2026-01-01T00:00:00.000Z".into(),
        }],
    };
    fs::write(
        cache.join(SWARM_RULES_STATE_FILENAME),
        serde_json::to_string_pretty(&seeded)?,
    )?;

    let mut env = HashMap::new();
    let home_str = home.to_string_lossy().into_owned();
    env.insert("HOME".into(), home_str.clone());
    env.insert("USERPROFILE".into(), home_str);
    let res = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
        workspace_dir: repo,
        plugin_dir: plugin,
        env: Some(env),
        force_enable: true,
    })
    .await;
    assert_eq!(res.status, SwarmRulesSyncStatus::Created);
    assert_eq!(fs::read_to_string(&outside_exclude)?, original);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn swarm_rules_prune_protects_live_exclude_across_symlinked_repo_path() -> TestResult {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir()?;
    let root = real_home(&tmp)?;
    let home = root.join("home");
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    let cache = home.join(".gemini/cache/agy-fast");
    let real_repo = root.join("real-repo");
    let link_repo = root.join("link-repo");
    fs::create_dir_all(&plugin)?;
    fs::create_dir_all(&cache)?;
    fs::create_dir_all(&real_repo)?;
    symlink(&real_repo, &link_repo)?;

    let status = git_cmd(&real_repo, &home).args(["init", "-q"]).status()?;
    assert!(status.success(), "git init failed");

    let info_dir = real_repo.join(".git/info");
    fs::create_dir_all(&info_dir)?;
    let exclude_path = info_dir.join("exclude");
    fs::write(
        &exclude_path,
        format!(
            "*.log\n{SWARM_RULES_EXCLUDE_START}\n/dead/GEMINI.md\n/GEMINI.md\n{SWARM_RULES_EXCLUDE_END}\n"
        ),
    )?;

    let link_exclude = link_repo
        .join(".git/info/exclude")
        .to_string_lossy()
        .into_owned();
    let dead_ws_a = root.join("gone-a");
    let dead_ws_b = root.join("gone-b");
    let seeded = SwarmRulesStateFile {
        version: 1,
        entries: vec![
            SwarmRulesTrackedEntry {
                workspace_dir: dead_ws_a.to_string_lossy().into_owned(),
                file_path: dead_ws_a.join("GEMINI.md").to_string_lossy().into_owned(),
                created_file: true,
                exclude_path: Some(link_exclude.clone()),
                exclude_entry: Some("/dead/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
            SwarmRulesTrackedEntry {
                workspace_dir: dead_ws_b.to_string_lossy().into_owned(),
                file_path: dead_ws_b.join("GEMINI.md").to_string_lossy().into_owned(),
                created_file: true,
                exclude_path: Some(link_exclude),
                exclude_entry: Some("/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
        ],
    };
    let state_path = cache.join(SWARM_RULES_STATE_FILENAME);
    fs::write(&state_path, serde_json::to_string_pretty(&seeded)?)?;

    let mut env = HashMap::new();
    let home_str = home.to_string_lossy().into_owned();
    env.insert("HOME".into(), home_str.clone());
    env.insert("USERPROFILE".into(), home_str);
    let res = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
        workspace_dir: real_repo,
        plugin_dir: plugin,
        env: Some(env),
        force_enable: true,
    })
    .await;
    assert_eq!(res.status, SwarmRulesSyncStatus::Created);

    let saved: SwarmRulesStateFile = serde_json::from_str(&fs::read_to_string(&state_path)?)?;
    let paths: Vec<&str> = saved
        .entries
        .iter()
        .map(|e| e.workspace_dir.as_str())
        .collect();
    assert!(!paths.contains(&dead_ws_a.to_string_lossy().as_ref()));
    assert!(!paths.contains(&dead_ws_b.to_string_lossy().as_ref()));

    let exclude_text = fs::read_to_string(&exclude_path)?;
    let exclude_lines: Vec<&str> = exclude_text.lines().map(str::trim).collect();
    assert!(exclude_lines.contains(&"*.log"), "{exclude_text}");
    assert!(exclude_lines.contains(&"/GEMINI.md"), "{exclude_text}");
    assert!(
        !exclude_lines.contains(&"/dead/GEMINI.md"),
        "{exclude_text}"
    );
    Ok(())
}

#[tokio::test]
async fn swarm_rules_prune_preserves_exclude_for_evicted_live_worktree() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = real_home(&tmp)?;
    let home = root.join("home");
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    let cache = home.join(".gemini/cache/agy-fast");
    let main_repo = root.join("main-repo");
    let wt_a = root.join("wt-a");
    let other_repo = root.join("other-repo");
    let other_repo_2 = root.join("other-repo-2");
    for d in [&plugin, &cache, &main_repo, &other_repo, &other_repo_2] {
        fs::create_dir_all(d)?;
    }

    assert!(
        git_cmd(&main_repo, &home)
            .args(["init", "-q"])
            .status()?
            .success()
    );
    fs::write(main_repo.join("README.md"), "init\n")?;
    assert!(
        git_cmd(&main_repo, &home)
            .args(["add", "README.md"])
            .status()?
            .success()
    );
    assert!(
        git_cmd(&main_repo, &home)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-q",
                "-m",
                "init",
            ])
            .status()?
            .success()
    );
    assert!(
        git_cmd(&main_repo, &home)
            .args(["worktree", "add", "-q", "-b", "wt-a"])
            .arg(&wt_a)
            .status()?
            .success()
    );
    assert!(
        git_cmd(&other_repo, &home)
            .args(["init", "-q"])
            .status()?
            .success()
    );
    assert!(
        git_cmd(&other_repo_2, &home)
            .args(["init", "-q"])
            .status()?
            .success()
    );

    let wt_gemini = wt_a.join("GEMINI.md");
    fs::write(&wt_gemini, "# keep\n")?;
    let info_dir = main_repo.join(".git/info");
    fs::create_dir_all(&info_dir)?;
    let exclude_path = info_dir.join("exclude");
    fs::write(
        &exclude_path,
        format!("*.log\n{SWARM_RULES_EXCLUDE_START}\n/GEMINI.md\n{SWARM_RULES_EXCLUDE_END}\n"),
    )?;

    let dead_b = root.join("dead-b");
    let seed_dead_b = || -> TestResult {
        let seeded = SwarmRulesStateFile {
            version: 1,
            entries: vec![SwarmRulesTrackedEntry {
                workspace_dir: dead_b.to_string_lossy().into_owned(),
                file_path: dead_b.join("GEMINI.md").to_string_lossy().into_owned(),
                created_file: true,
                exclude_path: Some(exclude_path.to_string_lossy().into_owned()),
                exclude_entry: Some("/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            }],
        };
        fs::write(
            cache.join(SWARM_RULES_STATE_FILENAME),
            serde_json::to_string_pretty(&seeded)?,
        )?;
        Ok(())
    };
    seed_dead_b()?;

    let mut env = HashMap::new();
    let home_str = home.to_string_lossy().into_owned();
    env.insert("HOME".into(), home_str.clone());
    env.insert("USERPROFILE".into(), home_str);

    let res = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
        workspace_dir: other_repo,
        plugin_dir: plugin.clone(),
        env: Some(env.clone()),
        force_enable: true,
    })
    .await;
    assert_eq!(res.status, SwarmRulesSyncStatus::Created);
    let text_before = fs::read_to_string(&exclude_path)?;
    assert!(
        text_before
            .lines()
            .map(str::trim)
            .any(|l| l == "/GEMINI.md"),
        "{text_before}"
    );

    fs::remove_file(&wt_gemini)?;
    seed_dead_b()?;
    let res2 = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
        workspace_dir: other_repo_2,
        plugin_dir: plugin,
        env: Some(env),
        force_enable: true,
    })
    .await;
    assert_eq!(res2.status, SwarmRulesSyncStatus::Created);
    let text_after = fs::read_to_string(&exclude_path)?;
    assert!(
        !text_after.lines().map(str::trim).any(|l| l == "/GEMINI.md"),
        "{text_after}"
    );
    assert!(
        text_after.lines().map(str::trim).any(|l| l == "*.log"),
        "{text_after}"
    );
    Ok(())
}

#[tokio::test]
async fn swarm_rules_reused_workspace_path_prefers_new_repo_exclude_over_stale_record() -> TestResult
{
    let tmp = tempfile::tempdir()?;
    let root = real_home(&tmp)?;
    let home = root.join("home");
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    let cache = home.join(".gemini/cache/agy-fast");
    let old_repo = root.join("old-repo");
    let reused_repo = root.join("reused-repo");
    for d in [&plugin, &cache, &old_repo, &reused_repo] {
        fs::create_dir_all(d)?;
    }

    assert!(
        git_cmd(&old_repo, &home)
            .args(["init", "-q"])
            .status()?
            .success()
    );
    assert!(
        git_cmd(&reused_repo, &home)
            .args(["init", "-q"])
            .status()?
            .success()
    );
    let old_exclude = old_repo.join(".git/info/exclude");
    let new_info = reused_repo.join(".git/info");
    fs::create_dir_all(&new_info)?;
    let new_exclude = new_info.join("exclude");
    fs::write(
        &new_exclude,
        format!("{SWARM_RULES_EXCLUDE_START}\n/GEMINI.md\n{SWARM_RULES_EXCLUDE_END}\n"),
    )?;

    let dead_ws = root.join("gone-reused-peer");
    let seeded = SwarmRulesStateFile {
        version: 1,
        entries: vec![
            SwarmRulesTrackedEntry {
                workspace_dir: reused_repo.to_string_lossy().into_owned(),
                file_path: reused_repo.join("GEMINI.md").to_string_lossy().into_owned(),
                created_file: true,
                exclude_path: Some(old_exclude.to_string_lossy().into_owned()),
                exclude_entry: Some("/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
            SwarmRulesTrackedEntry {
                workspace_dir: dead_ws.to_string_lossy().into_owned(),
                file_path: dead_ws.join("GEMINI.md").to_string_lossy().into_owned(),
                created_file: true,
                exclude_path: Some(new_exclude.to_string_lossy().into_owned()),
                exclude_entry: Some("/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
        ],
    };
    let state_path = cache.join(SWARM_RULES_STATE_FILENAME);
    fs::write(&state_path, serde_json::to_string_pretty(&seeded)?)?;

    let mut env = HashMap::new();
    let home_str = home.to_string_lossy().into_owned();
    env.insert("HOME".into(), home_str.clone());
    env.insert("USERPROFILE".into(), home_str);

    let res = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
        workspace_dir: reused_repo,
        plugin_dir: plugin,
        env: Some(env),
        force_enable: true,
    })
    .await;
    assert_eq!(res.status, SwarmRulesSyncStatus::Created);

    let exclude_text = fs::read_to_string(&new_exclude)?;
    assert!(
        exclude_text
            .lines()
            .map(str::trim)
            .any(|l| l == "/GEMINI.md"),
        "{exclude_text}"
    );
    let canonical_repo = res
        .file_path
        .as_ref()
        .and_then(|p| p.parent())
        .ok_or("missing synced file_path")?;
    let canonical_repo_str = canonical_repo.to_string_lossy();
    let saved: SwarmRulesStateFile = serde_json::from_str(&fs::read_to_string(&state_path)?)?;
    let entry = saved
        .entries
        .iter()
        .find(|e| e.workspace_dir == canonical_repo_str.as_ref())
        .ok_or("missing saved entry for reused_repo")?;
    let saved_exclude = entry.exclude_path.as_deref().unwrap_or("");
    assert!(
        !saved_exclude.contains("old-repo"),
        "expected new repo exclude, got {saved_exclude}"
    );
    assert!(
        saved_exclude.contains("reused-repo"),
        "expected reused-repo exclude, got {saved_exclude}"
    );
    Ok(())
}
