//! Integration tests for `swarm_rules` pruning, canonical path keys, and locking.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use agy_fast::utils::swarm_rules::{
    SWARM_RULES_EXCLUDE_END, SWARM_RULES_EXCLUDE_START, SWARM_RULES_MAX_TRACKED,
    SWARM_RULES_START_MARKER, SWARM_RULES_STATE_FILENAME, SwarmRulesStateFile,
    SwarmRulesSyncOptions, SwarmRulesSyncStatus, SwarmRulesTrackedEntry,
    render_workspace_swarm_rules_block, sync_workspace_swarm_rules,
};

use super::runtime_cache::{hold_exclusive_lock, real_home};

type TestResult = Result<(), Box<dyn std::error::Error>>;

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
        .env("XDG_CONFIG_HOME", home.join(".config"))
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
                user_file: false,
                exclude_path: Some(exclude_str.clone()),
                exclude_entry: Some("/dead/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
            SwarmRulesTrackedEntry {
                workspace_dir: dead_ws_b.to_string_lossy().into_owned(),
                file_path: dead_ws_b.join("GEMINI.md").to_string_lossy().into_owned(),
                created_file: true,
                user_file: false,
                exclude_path: Some(exclude_str.clone()),
                exclude_entry: Some("/shared/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
            SwarmRulesTrackedEntry {
                workspace_dir: dead_ws_c.to_string_lossy().into_owned(),
                file_path: dead_ws_c.join("GEMINI.md").to_string_lossy().into_owned(),
                created_file: true,
                user_file: false,
                exclude_path: Some(exclude_str.clone()),
                exclude_entry: Some("/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
            SwarmRulesTrackedEntry {
                workspace_dir: surviving_ws.to_string_lossy().into_owned(),
                file_path: surviving_file.to_string_lossy().into_owned(),
                created_file: true,
                user_file: false,
                exclude_path: Some(exclude_str),
                exclude_entry: Some("/shared/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
            SwarmRulesTrackedEntry {
                workspace_dir: partial_ws.to_string_lossy().into_owned(),
                file_path: partial_ws.join("GEMINI.md").to_string_lossy().into_owned(),
                created_file: true,
                user_file: false,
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
            user_file: false,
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
                user_file: false,
                exclude_path: Some(link_exclude.clone()),
                exclude_entry: Some("/dead/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
            SwarmRulesTrackedEntry {
                workspace_dir: dead_ws_b.to_string_lossy().into_owned(),
                file_path: dead_ws_b.join("GEMINI.md").to_string_lossy().into_owned(),
                created_file: true,
                user_file: false,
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
    fs::write(&wt_gemini, render_workspace_swarm_rules_block("cli"))?;
    let info_dir = main_repo.join(".git/info");
    fs::create_dir_all(&info_dir)?;
    let exclude_path = info_dir.join("exclude");
    fs::write(
        &exclude_path,
        format!("*.log\n{SWARM_RULES_EXCLUDE_START}\n/GEMINI.md\n{SWARM_RULES_EXCLUDE_END}\n"),
    )?;

    let dead_b = root.join("dead-b");
    let mut seeded = SwarmRulesStateFile {
        version: 1,
        entries: vec![SwarmRulesTrackedEntry {
            workspace_dir: dead_b.to_string_lossy().into_owned(),
            file_path: dead_b.join("GEMINI.md").to_string_lossy().into_owned(),
            created_file: true,
            user_file: false,
            exclude_path: Some(exclude_path.to_string_lossy().into_owned()),
            exclude_entry: Some("/GEMINI.md".into()),
            updated_at: "2026-01-01T00:00:00.000Z".into(),
        }],
    };
    // Fill the list as it would be after another worktree had been evicted.
    for i in 1..SWARM_RULES_MAX_TRACKED {
        let path = root.join(format!("survivor-{i}"));
        fs::create_dir(&path)?;
        seeded.entries.push(SwarmRulesTrackedEntry {
            workspace_dir: path.to_string_lossy().into_owned(),
            file_path: path.join("GEMINI.md").to_string_lossy().into_owned(),
            created_file: true,
            user_file: false,
            exclude_path: None,
            exclude_entry: None,
            updated_at: "2026-01-01T00:00:00.000Z".into(),
        });
    }
    fs::write(
        cache.join(SWARM_RULES_STATE_FILENAME),
        serde_json::to_string_pretty(&seeded)?,
    )?;

    let mut env = HashMap::new();
    let home_str = home.to_string_lossy().into_owned();
    env.insert("HOME".into(), home_str.clone());
    env.insert("USERPROFILE".into(), home_str);

    let full = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
        workspace_dir: other_repo.clone(),
        plugin_dir: plugin.clone(),
        env: Some(env.clone()),
        force_enable: true,
    })
    .await;
    assert_eq!(full.status, SwarmRulesSyncStatus::Error);
    assert!(!other_repo.join("GEMINI.md").exists());
    let still_tracked: SwarmRulesStateFile =
        serde_json::from_slice(&fs::read(cache.join(SWARM_RULES_STATE_FILENAME))?)?;
    assert_eq!(still_tracked, seeded);
    fs::remove_dir(root.join("survivor-1"))?;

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

    // No reseed: the successful sync must remember the deferred cleanup.
    fs::remove_file(&wt_gemini)?;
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
    check_reused_workspace(false).await
}

#[tokio::test]
async fn swarm_rules_reused_workspace_retries_shared_old_exclusion() -> TestResult {
    check_reused_workspace(true).await
}

async fn check_reused_workspace(shared: bool) -> TestResult {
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
    fs::create_dir_all(old_repo.join(".git/info"))?;
    fs::write(
        &old_exclude,
        format!("*.log\n{SWARM_RULES_EXCLUDE_START}\n/GEMINI.md\n{SWARM_RULES_EXCLUDE_END}\n"),
    )?;
    let old_sibling = old_repo.join("GEMINI.md");
    if shared {
        fs::write(&old_sibling, render_workspace_swarm_rules_block("cli"))?;
    }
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
                user_file: false,
                exclude_path: Some(old_exclude.to_string_lossy().into_owned()),
                exclude_entry: Some("/GEMINI.md".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            },
            SwarmRulesTrackedEntry {
                workspace_dir: dead_ws.to_string_lossy().into_owned(),
                file_path: dead_ws.join("GEMINI.md").to_string_lossy().into_owned(),
                created_file: true,
                user_file: false,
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

    let options = SwarmRulesSyncOptions {
        workspace_dir: reused_repo,
        plugin_dir: plugin,
        env: Some(env),
        force_enable: true,
    };
    let res = sync_workspace_swarm_rules(&options).await;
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
    if shared {
        assert!(fs::read_to_string(&old_exclude)?.contains("/GEMINI.md"));
        let new_file = options.workspace_dir.join("GEMINI.md");
        let before = fs::read(&new_file)?;
        assert_eq!(saved.entries.len(), 2);
        assert_eq!(
            saved
                .entries
                .iter()
                .filter(|e| e.file_path == entry.file_path)
                .count(),
            1
        );
        fs::remove_file(old_sibling)?;
        let retry = sync_workspace_swarm_rules(&options).await;
        assert_eq!(retry.status, SwarmRulesSyncStatus::Unchanged);
        assert_eq!(fs::read(new_file)?, before);
    }
    assert_eq!(fs::read_to_string(&old_exclude)?.trim(), "*.log");
    assert_eq!(fs::read_to_string(&new_exclude)?, exclude_text);
    let final_state: SwarmRulesStateFile = serde_json::from_slice(&fs::read(&state_path)?)?;
    assert_eq!(final_state.entries, std::slice::from_ref(entry));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn swarm_rules_symlinked_file_does_not_collide_tracking_keys() -> TestResult {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir()?;
    let root = real_home(&tmp)?;
    let home = root.join("home");
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    let cache = home.join(".gemini/cache/agy-fast");
    let repo_a = root.join("repo-a");
    let repo_b = root.join("repo-b");
    for d in [&plugin, &cache, &repo_a, &repo_b] {
        fs::create_dir_all(d)?;
    }
    assert!(
        git_cmd(&repo_a, &home)
            .args(["init", "-q"])
            .status()?
            .success()
    );
    assert!(
        git_cmd(&repo_b, &home)
            .args(["init", "-q"])
            .status()?
            .success()
    );

    let mut env = HashMap::new();
    let home_str = home.to_string_lossy().into_owned();
    env.insert("HOME".into(), home_str.clone());
    env.insert("USERPROFILE".into(), home_str);

    let res_a = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
        workspace_dir: repo_a.clone(),
        plugin_dir: plugin.clone(),
        env: Some(env.clone()),
        force_enable: true,
    })
    .await;
    assert_eq!(res_a.status, SwarmRulesSyncStatus::Created);
    let res_b = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
        workspace_dir: repo_b.clone(),
        plugin_dir: plugin.clone(),
        env: Some(env.clone()),
        force_enable: true,
    })
    .await;
    assert_eq!(res_b.status, SwarmRulesSyncStatus::Created);

    let gemini_a = repo_a.join("GEMINI.md");
    let gemini_b = repo_b.join("GEMINI.md");
    fs::remove_file(&gemini_b)?;
    symlink(&gemini_a, &gemini_b)?;
    fs::write(
        &gemini_a,
        "<!-- agy-fast:swarm-cli:start -->\noutdated\n<!-- agy-fast:swarm-cli:end -->\n",
    )?;

    let updated = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
        workspace_dir: repo_a.clone(),
        plugin_dir: plugin,
        env: Some(env),
        force_enable: true,
    })
    .await;
    assert_eq!(updated.status, SwarmRulesSyncStatus::Updated);

    let state_path = cache.join(SWARM_RULES_STATE_FILENAME);
    let saved: SwarmRulesStateFile = serde_json::from_str(&fs::read_to_string(&state_path)?)?;
    assert_eq!(saved.entries.len(), 2, "{:?}", saved.entries);
    let a_str = repo_a.to_string_lossy();
    let b_str = repo_b.to_string_lossy();
    let entry_a = saved
        .entries
        .iter()
        .find(|e| e.workspace_dir == a_str.as_ref())
        .ok_or("missing entry for repo-a")?;
    let entry_b = saved
        .entries
        .iter()
        .find(|e| e.workspace_dir == b_str.as_ref())
        .ok_or("missing entry for repo-b")?;
    assert!(
        entry_a
            .exclude_path
            .as_deref()
            .is_some_and(|p| p.contains("repo-a")),
        "{entry_a:?}"
    );
    assert!(
        entry_b
            .exclude_path
            .as_deref()
            .is_some_and(|p| p.contains("repo-b")),
        "{entry_b:?}"
    );
    Ok(())
}

#[tokio::test]
async fn swarm_rules_lock_timeout_leaves_rules_unwritten_and_retryable() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = real_home(&tmp)?;
    let home = root.join("home");
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    let cache = home.join(".gemini/cache/agy-fast");
    let repo = root.join("repo-lock");
    for d in [&plugin, &cache, &repo] {
        fs::create_dir_all(d)?;
    }
    assert!(
        git_cmd(&repo, &home)
            .args(["init", "-q"])
            .status()?
            .success()
    );

    let mut env = HashMap::new();
    let home_str = home.to_string_lossy().into_owned();
    env.insert("HOME".into(), home_str.clone());
    env.insert("USERPROFILE".into(), home_str);

    let lock = hold_exclusive_lock(&cache.join("swarm-rules-state.lock"))?;
    let started = Instant::now();
    let blocked = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
        workspace_dir: repo.clone(),
        plugin_dir: plugin.clone(),
        env: Some(env.clone()),
        force_enable: true,
    })
    .await;
    assert_eq!(blocked.status, SwarmRulesSyncStatus::Error);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "lock wait must leave room in the 5 s hook budget"
    );
    assert!(!repo.join("GEMINI.md").exists());

    drop(lock);
    let retried = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
        workspace_dir: repo.clone(),
        plugin_dir: plugin,
        env: Some(env),
        force_enable: true,
    })
    .await;
    assert_eq!(retried.status, SwarmRulesSyncStatus::Created);
    assert!(repo.join("GEMINI.md").exists());
    let exclude_text = fs::read_to_string(repo.join(".git/info/exclude"))?;
    assert!(
        exclude_text
            .lines()
            .map(str::trim)
            .any(|l| l == "/GEMINI.md"),
        "{exclude_text}"
    );
    let canonical_repo = retried
        .file_path
        .as_ref()
        .and_then(|p| p.parent())
        .ok_or("missing synced file_path")?;
    let canonical_repo_str = canonical_repo.to_string_lossy();
    let saved: SwarmRulesStateFile =
        serde_json::from_str(&fs::read_to_string(cache.join(SWARM_RULES_STATE_FILENAME))?)?;
    assert!(
        saved
            .entries
            .iter()
            .any(|e| e.workspace_dir == canonical_repo_str.as_ref()),
        "{:?}",
        saved.entries
    );
    Ok(())
}

#[path = "swarm_rules/cleanup.rs"]
mod cleanup;
#[path = "swarm_rules/registration.rs"]
mod registration;
#[path = "swarm_rules/replaced_file.rs"]
mod replaced_file;
