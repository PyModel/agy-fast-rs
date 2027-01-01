//! Cleanup of the blocks that versions up to 0.18 wrote into workspace `GEMINI.md` files.
//!
//! A session start cleans its own workspace. `agy-fast config --swarm-rules off` cleans all of them,
//! and says what it could not clean.

#![forbid(unsafe_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use agy_fast::utils::swarm_rules::{
    SWARM_RULES_END_MARKER, SWARM_RULES_EXCLUDE_END, SWARM_RULES_EXCLUDE_START,
    SWARM_RULES_START_MARKER, SWARM_RULES_STATE_FILENAME,
};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Res<T> = Result<T, Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn old_block() -> String {
    format!(
        "{SWARM_RULES_START_MARKER}\nNo MCP? Batch into 1 `agy-fast-mcp --cli` call.\n{SWARM_RULES_END_MARKER}\n"
    )
}

/// A home and a Git repository, in the state that version 0.18 left them.
struct Fixture {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Res<Self> {
        let tmp = tempfile::tempdir()?;
        let root = if cfg!(windows) {
            tmp.path().to_path_buf()
        } else {
            fs::canonicalize(tmp.path())?
        };
        let f = Self {
            _tmp: tmp,
            home: root.join("home"),
            repo: root.join("repo"),
        };
        fs::create_dir_all(f.cache())?;
        fs::write(f.cache().join("config.json"), r#"{"swarmRules":true}"#)?;
        f.init_repo(&f.repo)?;
        Ok(f)
    }

    /// The same, with a rules file that agy-fast created and its exclusion.
    fn with_created_file() -> Res<Self> {
        let f = Self::new()?;
        f.add_old_rules(&f.repo)?;
        Ok(f)
    }

    fn cache(&self) -> PathBuf {
        self.home.join(".gemini/cache/agy-fast")
    }

    fn state(&self) -> PathBuf {
        self.cache().join(SWARM_RULES_STATE_FILENAME)
    }

    fn gemini(&self) -> PathBuf {
        self.repo.join("GEMINI.md")
    }

    fn exclude(&self) -> PathBuf {
        self.repo.join(".git/info/exclude")
    }

    fn excludes(&self) -> std::io::Result<String> {
        fs::read_to_string(self.exclude())
    }

    fn entries(&self) -> Res<Vec<Value>> {
        let state: Value = serde_json::from_slice(&fs::read(self.state())?)?;
        Ok(state["entries"].as_array().ok_or("no entries")?.clone())
    }

    fn save_entries(&self, entries: &[Value]) -> TestResult {
        let state = json!({ "version": 1, "entries": entries });
        fs::write(self.state(), state.to_string())?;
        Ok(())
    }

    fn git(&self, dir: &Path, args: &[&str]) -> Res<String> {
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
        let out = cmd
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()?;
        assert!(out.status.success(), "git {args:?}: {out:?}");
        Ok(String::from_utf8(out.stdout)?)
    }

    fn init_repo(&self, dir: &Path) -> TestResult {
        fs::create_dir_all(dir)?;
        self.git(dir, &["init", "-q"])?;
        Ok(())
    }

    /// Writes the block, its exclusion and its record into `workspace`, as a session of 0.18 did.
    fn add_old_rules(&self, workspace: &Path) -> TestResult {
        let file = workspace.join("GEMINI.md");
        let is_new = !file.exists();
        let before = fs::read_to_string(&file).unwrap_or_default();
        let separator = if before.is_empty() { "" } else { "\n" };
        fs::write(&file, format!("{before}{separator}{}", old_block()))?;
        let common = self.git(workspace, &["rev-parse", "--git-common-dir"])?;
        let exclude = workspace.join(common.trim()).join("info/exclude");
        fs::create_dir_all(exclude.parent().ok_or("no parent")?)?;
        let lines = fs::read_to_string(&exclude).unwrap_or_default();
        if !lines.contains(SWARM_RULES_EXCLUDE_START) {
            fs::write(
                &exclude,
                format!(
                    "{lines}{SWARM_RULES_EXCLUDE_START}\n/GEMINI.md\n{SWARM_RULES_EXCLUDE_END}\n"
                ),
            )?;
        }
        let mut entries = self.entries().unwrap_or_default();
        entries.push(json!({
            "workspaceDir": workspace, "filePath": file, "createdFile": is_new,
            "excludePath": exclude, "excludeEntry": "/GEMINI.md",
            "updatedAt": "2026-12-30T00:00:00.000Z",
        }));
        self.save_entries(&entries)
    }

    /// Adds a linked worktree at `path` that has the rules file of agy-fast too, without a record.
    fn add_worktree(&self, path: &Path) -> TestResult {
        self.git(
            &self.repo,
            &["commit", "-q", "--allow-empty", "-m", "first"],
        )?;
        let root = path.to_string_lossy();
        self.git(&self.repo, &["worktree", "add", "-q", "-b", "other", &root])?;
        fs::copy(self.gemini(), path.join("GEMINI.md"))?;
        Ok(())
    }

    fn agy(&self, dir: &Path) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(dir)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("AGY_FAST_AUTO_UPDATE", "off")
            .env("AGY_FAST_TELEMETRY", "0");
        for key in [
            "GEMINI_HOME",
            "AGY_FAST_CACHE_DIR",
            "AGY_FAST_SPILL_DIR",
            "AGY_FAST_TELEMETRY_DIR",
            "AGY_FAST_SWARM_RULES",
            "AGY_FAST_INVOKED_AS",
        ] {
            cmd.env_remove(key);
        }
        cmd
    }

    /// Runs `agy-fast config --swarm-rules off --json` in this home, as a user does.
    fn disable(&self) -> std::io::Result<Output> {
        self.agy(&self.home)
            .args(["config", "--swarm-rules", "off", "--json"])
            .output()
    }

    /// Starts a session in `workspace`.
    fn session(&self, workspace: &Path, prompt: &str) -> TestResult {
        let mut child = self
            .agy(workspace)
            .arg("session-start")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            let payload = json!({ "cwd": workspace, "lastUserInput": prompt });
            stdin.write_all(payload.to_string().as_bytes())?;
        }
        assert!(child.wait()?.success());
        Ok(())
    }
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

/// Whether `note` names a path that ends in `tail`. The start of a recorded path and its
/// separators differ between platforms, so compare the end with `/` as the separator.
fn names_path(note: &str, tail: &str) -> bool {
    note.replace('\\', "/").contains(tail)
}

/// The `swarmRulesCleanupNote` of a `config --json` reply.
fn cleanup_note(out: &Output) -> Res<String> {
    let json: Value = serde_json::from_slice(&out.stdout)?;
    Ok(json["swarmRulesCleanupNote"]
        .as_str()
        .ok_or_else(|| format!("no swarmRulesCleanupNote in {json}"))?
        .to_owned())
}

#[test]
fn a_session_removes_the_block_of_its_own_workspace_only() -> TestResult {
    let f = Fixture::with_created_file()?;
    let other = f.home.join("other-repo");
    f.init_repo(&other)?;
    fs::write(other.join("GEMINI.md"), "my notes\n")?;
    f.add_old_rules(&other)?;

    f.session(&f.repo, "Fix the bug")?;
    assert!(!f.gemini().exists(), "agy-fast created this file");
    assert!(!f.excludes()?.contains("/GEMINI.md"));
    assert!(fs::read_to_string(other.join("GEMINI.md"))?.contains(SWARM_RULES_START_MARKER));
    assert_eq!(
        f.entries()?.len(),
        1,
        "the other workspace keeps its record"
    );

    f.session(&other, "Fix the bug")?;
    assert_eq!(fs::read_to_string(other.join("GEMINI.md"))?, "my notes\n");
    assert!(!f.state().exists());
    // The setting is still on, and nothing comes back.
    f.session(&f.repo, "Fix the bug")?;
    assert!(!f.gemini().exists() && !f.state().exists());
    Ok(())
}

#[test]
fn a_session_leaves_a_tracked_file_and_plan_mode_leaves_everything() -> TestResult {
    let f = Fixture::with_created_file()?;
    f.session(&f.repo, "/plan Review the change")?;
    assert_eq!(fs::read_to_string(f.gemini())?, old_block());

    f.git(&f.repo, &["add", "-f", "GEMINI.md"])?;
    f.session(&f.repo, "Fix the bug")?;
    assert_eq!(fs::read_to_string(f.gemini())?, old_block());
    assert_eq!(f.entries()?.len(), 1);

    // The user asks for the cleanup here, so it also covers the tracked file.
    let out = f.disable()?;
    assert!(out.status.success(), "{out:?}");
    assert!(!f.gemini().exists() && !f.state().exists());
    Ok(())
}

/// A cleanup can delete the file and then fail to change the exclusions. An old record does not name
/// them, so the next session has to find them without the file.
#[test]
fn a_session_finishes_the_cleanup_of_an_old_record_without_its_file() -> TestResult {
    let f = Fixture::with_created_file()?;
    let mut entries = f.entries()?;
    for key in ["excludePath", "excludeEntry"] {
        entries[0].as_object_mut().ok_or("no record")?.remove(key);
    }
    f.save_entries(&entries)?;
    fs::remove_file(f.gemini())?;
    f.session(&f.repo, "Fix the bug")?;
    assert!(!f.excludes()?.contains("/GEMINI.md"));
    assert!(!f.state().exists());
    Ok(())
}

/// `git init --separate-git-dir` does not say in the Git folder where the worktree is.
#[test]
fn a_session_finishes_the_cleanup_in_a_repository_with_a_separate_git_folder() -> TestResult {
    let f = Fixture::with_created_file()?;
    let (repo, metadata) = (f.home.join("separate"), f.home.join("metadata"));
    fs::create_dir(&repo)?;
    let folder = metadata.to_string_lossy();
    f.git(&repo, &["init", "-q", "--separate-git-dir", &folder])?;
    for names_the_exclusion in [true, false] {
        f.add_old_rules(&repo)?;
        if !names_the_exclusion {
            let mut entries = f.entries()?;
            let last = entries.last_mut().and_then(Value::as_object_mut);
            last.ok_or("no record")?.remove("excludePath");
            f.save_entries(&entries)?;
        }
        fs::remove_file(repo.join("GEMINI.md"))?;
        f.session(&repo, "Fix the bug")?;
        let lines = fs::read_to_string(metadata.join("info/exclude"))?;
        assert!(
            !lines.contains("/GEMINI.md"),
            "{names_the_exclusion}: {lines}"
        );
        assert_eq!(f.entries()?.len(), 1, "{names_the_exclusion}");
    }
    Ok(())
}

/// An old record does not name the exclusion. Without the record, nothing would remove the line.
#[test]
fn a_session_keeps_an_old_record_while_the_exclusions_are_unreadable() -> TestResult {
    let f = Fixture::with_created_file()?;
    let mut entries = f.entries()?;
    for key in ["excludePath", "excludeEntry"] {
        entries[0].as_object_mut().ok_or("no record")?.remove(key);
    }
    f.save_entries(&entries)?;
    let readable = fs::read(f.exclude())?;
    fs::write(f.exclude(), [b"# \xff\n".as_slice(), &readable].concat())?;
    f.session(&f.repo, "Fix the bug")?;
    assert!(f.gemini().exists());
    assert_eq!(f.entries()?.len(), 1);

    fs::write(f.exclude(), &readable)?;
    f.session(&f.repo, "Fix the bug")?;
    assert!(!f.gemini().exists() && !f.state().exists());
    assert!(!f.excludes()?.contains("/GEMINI.md"));
    Ok(())
}

/// Without an answer of Git, the file can be one that the user committed.
#[test]
fn a_session_leaves_the_file_when_git_gives_no_answer() -> TestResult {
    let f = Fixture::with_created_file()?;
    let mut child = f
        .agy(&f.repo)
        .env("PATH", "")
        .arg("session-start")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(json!({ "cwd": f.repo }).to_string().as_bytes())?;
    }
    assert!(child.wait()?.success());
    assert_eq!(fs::read_to_string(f.gemini())?, old_block());
    assert_eq!(f.entries()?.len(), 1);
    Ok(())
}

/// The line stays for the other worktree. When that one is deleted, no session starts in it again.
#[test]
fn a_session_removes_the_exclusion_that_a_deleted_worktree_left() -> TestResult {
    let f = Fixture::with_created_file()?;
    let other = f.home.join("other");
    f.add_worktree(&other)?;
    fs::remove_file(other.join("GEMINI.md"))?;
    f.add_old_rules(&other)?;
    f.session(&f.repo, "Fix the bug")?;
    assert!(!f.gemini().exists());
    assert!(
        f.excludes()?.contains("/GEMINI.md"),
        "the other one needs it"
    );
    assert_eq!(f.entries()?.len(), 1);

    fs::remove_dir_all(&other)?;
    f.session(&f.repo, "Fix the bug")?;
    assert!(!f.excludes()?.contains("/GEMINI.md"));
    assert!(!f.state().exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_session_in_a_read_only_workspace_keeps_the_record() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::with_created_file()?;
    fs::set_permissions(&f.repo, fs::Permissions::from_mode(0o555))?;
    let bypasses_modes = fs::write(f.repo.join("probe"), "").is_ok();
    let run = f.session(&f.repo, "Fix the bug");
    fs::set_permissions(&f.repo, fs::Permissions::from_mode(0o755))?;
    run?;
    if bypasses_modes {
        eprintln!("skipping: this process bypasses directory permissions");
        return Ok(());
    }
    assert_eq!(f.entries()?.len(), 1);
    assert!(f.excludes()?.contains("/GEMINI.md"));
    f.session(&f.repo, "Fix the bug")?;
    assert!(!f.gemini().exists() && !f.state().exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_cleanup_names_a_linked_rules_file_and_stops_tracking_it() -> TestResult {
    check_replaced_rules_file("symbolic link", |f| {
        let moved = f.repo.join("AGENTS.md");
        fs::rename(f.gemini(), &moved)?;
        std::os::unix::fs::symlink("AGENTS.md", f.gemini())?;
        Ok(moved)
    })
}

#[test]
fn a_cleanup_names_a_directory_in_place_of_the_rules_file() -> TestResult {
    check_replaced_rules_file("directory", |f| {
        let moved = f.repo.join("AGENTS.md");
        fs::rename(f.gemini(), &moved)?;
        fs::create_dir(f.gemini())?;
        Ok(moved)
    })
}

/// A rules file that is no longer a regular file can never be cleaned by a retry: agy-fast
/// does not write through a link. The first run says so and names the path. The next one is
/// clean, because nothing is left that agy-fast could do.
fn check_replaced_rules_file(
    kind: &str,
    replace: impl FnOnce(&Fixture) -> std::io::Result<PathBuf>,
) -> TestResult {
    let f = Fixture::with_created_file()?;
    let moved = replace(&f)?;
    let replaced = fs::symlink_metadata(f.gemini())?.file_type();
    // A session cannot tell the user, so it leaves the record for the command.
    f.session(&f.repo, "Fix the bug")?;
    assert_eq!(f.entries()?.len(), 1);

    let first = f.disable()?;
    assert_eq!(first.status.code(), Some(1), "{first:?}");
    let note = cleanup_note(&first)?;
    assert!(names_path(&note, "repo/GEMINI.md"), "{note}");
    assert!(note.contains(kind), "{note}");
    // No retry can clean this, so the note must not ask for one.
    assert!(!note.contains("--swarm-rules off"), "{note}");
    // The user's files are as they left them.
    assert_eq!(fs::read_to_string(&moved)?, old_block());
    assert_eq!(fs::symlink_metadata(f.gemini())?.file_type(), replaced);
    // The exclusion stays, because another worktree of the repository can still need it.
    // The note names it, and no record is left to retry.
    assert!(f.excludes()?.contains("/GEMINI.md"));
    assert!(names_path(&note, "repo/.git/info/exclude"), "{note}");
    assert!(!f.state().exists());

    let second = f.disable()?;
    assert!(second.status.success(), "{second:?}");
    Ok(())
}

#[test]
fn a_cleanup_ends_when_the_workspace_became_a_file() -> TestResult {
    let f = Fixture::with_created_file()?;
    fs::remove_dir_all(&f.repo)?;
    fs::write(&f.repo, "not a folder any more\n")?;

    let out = f.disable()?;
    assert!(out.status.success(), "{out:?}");
    assert!(!f.state().exists());
    assert_eq!(fs::read_to_string(&f.repo)?, "not a folder any more\n");
    Ok(())
}

/// `git submodule absorbgitdirs` moves the Git folder away and leaves a file named `.git`.
/// The exclusion moved with it, to a place that the record does not name.
#[test]
fn a_cleanup_names_an_exclusion_that_moved_with_the_git_folder() -> TestResult {
    let f = Fixture::with_created_file()?;
    let git = f.repo.join(".git");
    let moved = f.home.join("moved-git");
    fs::rename(&git, &moved)?;
    fs::write(&git, format!("gitdir: {}\n", moved.display()))?;

    let first = f.disable()?;
    assert_eq!(first.status.code(), Some(1), "{first:?}");
    let note = cleanup_note(&first)?;
    assert!(names_path(&note, "repo/.git/info/exclude"), "{note}");
    assert!(note.contains("/GEMINI.md"), "{note}");
    assert!(!note.contains("--swarm-rules off"), "{note}");
    // The block is gone. The line that agy-fast could not reach is as it was.
    assert!(!f.gemini().exists());
    assert!(fs::read_to_string(moved.join("info/exclude"))?.contains("/GEMINI.md"));
    assert!(!f.state().exists());

    let second = f.disable()?;
    assert!(second.status.success(), "{second:?}");
    Ok(())
}

#[test]
fn a_cleanup_names_a_state_file_that_it_cannot_use() -> TestResult {
    let f = Fixture::new()?;
    for (state, cause) in [
        (r#"{"version":2,"entries":[]}"#, "newer agy-fast"),
        (r#"{"version":1,"entr"#, "not valid"),
    ] {
        fs::write(f.state(), state)?;
        let out = f.disable()?;
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let note = cleanup_note(&out)?;
        assert!(
            names_path(&note, ".gemini/cache/agy-fast/swarm-rules-state.json"),
            "{note}"
        );
        assert!(note.contains(cause), "{note}");
        // The records in it may still matter. Leave it for the user or a newer agy-fast.
        assert_eq!(fs::read_to_string(f.state())?, state);
    }
    Ok(())
}

#[test]
fn a_partial_cleanup_reports_the_saved_setting_and_can_be_repeated() -> TestResult {
    let f = Fixture::with_created_file()?;
    let lock = hold_exclusive_lock(&f.cache().join("swarm-rules-state.lock"))?;
    let busy = f.disable()?;
    drop(lock);
    assert_eq!(busy.status.code(), Some(1), "{busy:?}");
    let json: Value = serde_json::from_slice(&busy.stdout)?;
    assert_eq!(json["ok"], false);
    assert_eq!(json["saved"]["swarmRules"], false);
    let note = cleanup_note(&busy)?;
    assert!(note.contains("--swarm-rules off"), "{note}");
    // A busy lock is named as one, so the user knows that waiting is enough.
    assert!(note.contains("swarm-rules-state.lock"), "{note}");
    assert!(note.contains("another agy-fast process"), "{note}");
    assert!(f.state().exists() && f.gemini().exists());

    let original = fs::read(f.exclude())?;
    let repo_lock = hold_exclusive_lock(&f.repo.join(".git/agy-fast-swarm-rules.lock"))?;
    let repo_busy = f.disable()?;
    drop(repo_lock);
    assert_eq!(repo_busy.status.code(), Some(1), "{repo_busy:?}");
    let note = cleanup_note(&repo_busy)?;
    assert!(names_path(&note, "repo/.git/info/exclude"), "{note}");
    assert!(note.contains("another agy-fast process"), "{note}");
    assert!(f.state().exists() && f.gemini().exists());
    assert_eq!(fs::read(f.exclude())?, original);

    fs::write(f.exclude(), [0xff])?;
    let partial = f.disable()?;
    assert_eq!(partial.status.code(), Some(1), "{partial:?}");
    let note = cleanup_note(&partial)?;
    assert!(names_path(&note, "repo/.git/info/exclude"), "{note}");
    assert!(note.contains("could not be read"), "{note}");
    assert!(!f.gemini().exists());
    assert!(f.state().exists());

    fs::write(f.exclude(), original)?;
    let retry = f.disable()?;
    assert!(retry.status.success(), "{retry:?}");
    assert!(!f.state().exists());
    assert!(!f.excludes()?.contains("/GEMINI.md"));
    Ok(())
}

/// All worktrees of a repository share one exclusion. A cleanup in one home must not show the
/// file of another home.
#[test]
fn a_cleanup_keeps_an_exclusion_that_another_home_uses() -> TestResult {
    for is_own in [false, true] {
        let f = Fixture::with_created_file()?;
        let other = f.home.join("other");
        f.add_worktree(&other)?;
        if is_own {
            fs::remove_file(other.join("GEMINI.md"))?;
            f.add_old_rules(&other)?;
        }
        let out = f.disable()?;
        assert!(out.status.success(), "own: {is_own}: {out:?}");
        assert!(!f.gemini().exists());
        assert_eq!(f.excludes()?.contains("/GEMINI.md"), !is_own);
        assert!(!f.state().exists(), "own: {is_own}");
    }
    Ok(())
}

/// The record of the user's file does not name the line that the other worktree added later.
#[test]
fn a_cleanup_removes_a_line_that_another_worktree_added() -> TestResult {
    for is_other_file_gone in [false, true] {
        let f = Fixture::with_created_file()?;
        let other = f.home.join("other");
        f.add_worktree(&other)?;
        fs::remove_file(other.join("GEMINI.md"))?;
        f.add_old_rules(&other)?;
        fs::write(f.gemini(), format!("my notes\n\n{}", old_block()))?;
        let mut entries = f.entries()?;
        entries[0]["createdFile"] = json!(false);
        for key in ["excludePath", "excludeEntry"] {
            entries[0].as_object_mut().ok_or("no object")?.remove(key);
        }
        f.save_entries(&entries)?;
        if is_other_file_gone {
            fs::remove_file(other.join("GEMINI.md"))?;
        }

        let out = f.disable()?;
        assert!(out.status.success(), "gone: {is_other_file_gone}: {out:?}");
        assert!(!f.excludes()?.contains("/GEMINI.md"), "hidden");
        assert_eq!(fs::read_to_string(f.gemini())?, "my notes\n");
        assert!(!other.join("GEMINI.md").exists());
        assert!(!f.state().exists());
    }
    Ok(())
}

/// An exclusion does nothing for a file that Git tracks.
#[test]
fn a_committed_file_in_another_worktree_needs_no_exclusion() -> TestResult {
    let f = Fixture::with_created_file()?;
    let other = f.home.join("other");
    f.add_worktree(&other)?;
    f.git(&other, &["add", "-f", "GEMINI.md"])?;
    fs::write(f.gemini(), "my notes\n")?;
    let out = f.disable()?;
    assert!(out.status.success(), "{out:?}");
    assert!(!f.excludes()?.contains("/GEMINI.md"));
    assert!(other.join("GEMINI.md").exists());
    Ok(())
}

#[test]
fn a_cleanup_removes_every_block_of_a_file() -> TestResult {
    let f = Fixture::with_created_file()?;
    let block = old_block();
    fs::write(f.gemini(), format!("{block}\nmy notes\n\n{block}"))?;
    let out = f.disable()?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read_to_string(f.gemini())?, "my notes\n");
    assert!(!f.excludes()?.contains("/GEMINI.md"));
    Ok(())
}

/// A start or end marker alone, such as after an edit by hand, is not the edge of a block.
#[test]
fn a_cleanup_keeps_the_text_next_to_a_stray_marker() -> TestResult {
    let (start, end) = (SWARM_RULES_START_MARKER, SWARM_RULES_END_MARKER);
    for text in [
        format!("{start}\nmy notes\n"),
        format!("{start}\nmy notes\n\n{start}\nold\n{end}\n\nmore\n{end}\n"),
        format!("{end}\nmy notes\n{start}\n"),
    ] {
        let f = Fixture::new()?;
        fs::write(f.gemini(), &text)?;
        f.add_old_rules(&f.repo)?;
        for _ in 0..2 {
            let out = f.disable()?;
            assert!(out.status.success(), "{out:?}");
            let left = fs::read_to_string(f.gemini())?;
            assert!(left.contains("my notes"), "{text:?} became {left:?}");
            assert_eq!(left.contains("more"), text.contains("more"), "{left:?}");
            assert!(!left.contains("agy-fast-mcp"), "{left:?}");
        }
    }
    Ok(())
}

#[test]
fn a_cleanup_keeps_the_exclusions_below_a_stray_marker() -> TestResult {
    let f = Fixture::with_created_file()?;
    let stray = format!("{SWARM_RULES_EXCLUDE_START}\n\n/mine\n\n");
    fs::write(f.exclude(), stray.clone() + &f.excludes()?)?;
    let out = f.disable()?;
    assert!(out.status.success(), "{out:?}");
    let left = f.excludes()?;
    assert!(left.starts_with(stray.trim_end()), "{left:?}");
    assert!(!left.contains("/GEMINI.md"), "{left:?}");
    assert!(!left.contains(SWARM_RULES_EXCLUDE_END), "{left:?}");
    Ok(())
}

/// The worktree of the created file is gone. The file in the main one is not from agy-fast.
#[test]
fn a_cleanup_ends_when_only_files_of_the_user_are_left() -> TestResult {
    for (is_tracked, name) in [
        (true, "GEMINI.md"),
        (true, "gemini.md"),
        (false, "GEMINI.md"),
    ] {
        // The other name is the same file only where names are not case-sensitive.
        if name == "gemini.md" && !cfg!(any(windows, target_os = "macos")) {
            continue;
        }
        let f = Fixture::new()?;
        fs::write(f.repo.join(name), "my notes\n")?;
        let other = f.home.join("other");
        f.add_worktree(&other)?;
        fs::remove_file(other.join("GEMINI.md"))?;
        f.add_old_rules(&other)?;
        if is_tracked {
            f.git(&f.repo, &["add", "-f", name])?;
        }
        assert!(f.excludes()?.contains("/GEMINI.md"));

        fs::remove_dir_all(&other)?;
        let out = f.disable()?;
        assert!(out.status.success(), "{is_tracked} {name}: {out:?}");
        assert!(!f.excludes()?.contains("/GEMINI.md"));
        assert!(!f.state().exists());
        assert_eq!(fs::read_to_string(f.repo.join(name))?, "my notes\n");
    }
    Ok(())
}

/// Without an answer of Git, the file of the other worktree can need the line or not. The record has
/// to stay, or nothing removes a line that hides the next `GEMINI.md` of the user.
#[test]
fn a_cleanup_keeps_the_record_while_git_gives_no_answer() -> TestResult {
    let f = Fixture::with_created_file()?;
    let other = f.home.join("other");
    f.add_worktree(&other)?;
    f.git(&other, &["add", "-f", "GEMINI.md"])?;
    let out = f
        .agy(&f.home)
        .env("PATH", "")
        .args(["config", "--swarm-rules", "off", "--json"])
        .output()?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let note = cleanup_note(&out)?;
    assert!(names_path(&note, "repo/.git/info/exclude"), "{note}");
    assert!(note.contains("could not tell"), "{note}");
    assert!(!f.gemini().exists());
    assert!(f.excludes()?.contains("/GEMINI.md"));
    assert_eq!(f.entries()?.len(), 1);

    let retry = f.disable()?;
    assert!(retry.status.success(), "{retry:?}");
    assert!(!f.excludes()?.contains("/GEMINI.md"));
    assert!(!f.state().exists());
    Ok(())
}

/// A separate Git folder does not say where the main worktree is, and the record is of a linked one
/// that was deleted. The file in the main worktree belongs to another home.
#[test]
fn a_cleanup_keeps_a_line_that_an_unknown_main_worktree_can_need() -> TestResult {
    let f = Fixture::new()?;
    let (main, metadata) = (f.home.join("separate"), f.home.join("metadata"));
    let linked = f.home.join("linked");
    fs::create_dir(&main)?;
    let folder = metadata.to_string_lossy();
    f.git(&main, &["init", "-q", "--separate-git-dir", &folder])?;
    f.git(&main, &["commit", "-q", "--allow-empty", "-m", "first"])?;
    let root = linked.to_string_lossy();
    f.git(&main, &["worktree", "add", "-q", "-b", "other", &root])?;
    f.add_old_rules(&linked)?;
    fs::remove_dir_all(&linked)?;
    fs::write(main.join("GEMINI.md"), old_block())?;
    let has_line = || -> std::io::Result<bool> {
        Ok(fs::read_to_string(metadata.join("info/exclude"))?.contains("/GEMINI.md"))
    };

    // A setting of the user says nothing about this repository.
    fs::write(f.home.join(".gitconfig"), "[core]\n\tbare = true\n")?;
    let mut config = fs::read_to_string(metadata.join("config"))?;
    config = config.replace("bare = false", "");
    fs::write(metadata.join("config"), config)?;

    let out = f.disable()?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let note = cleanup_note(&out)?;
    assert!(names_path(&note, "metadata/info/exclude"), "{note}");
    assert!(note.contains("by hand"), "{note}");
    assert!(has_line()?);
    // A session in the main worktree shows where it is. The line goes when its file is gone.
    f.session(&main, "Fix the bug")?;
    assert!(has_line()?);
    assert_eq!(f.entries()?.len(), 1);
    fs::remove_file(main.join("GEMINI.md"))?;
    f.session(&main, "Fix the bug")?;
    assert!(!has_line()?);
    assert!(!f.state().exists());
    Ok(())
}

/// The Git folder does not name the main worktree here either, but the record of its file does.
#[test]
fn a_cleanup_finds_the_main_worktree_through_its_record() -> TestResult {
    for is_linked_git in [false, true] {
        if is_linked_git && cfg!(windows) {
            continue;
        }
        let f = Fixture::new()?;
        let (main, metadata) = (f.home.join("separate"), f.home.join("metadata"));
        let linked = f.home.join("linked");
        fs::create_dir(&main)?;
        let folder = metadata.to_string_lossy();
        f.git(&main, &["init", "-q", "--separate-git-dir", &folder])?;
        #[cfg(unix)]
        if is_linked_git {
            fs::remove_file(main.join(".git"))?;
            std::os::unix::fs::symlink(&metadata, main.join(".git"))?;
        }
        f.git(&main, &["commit", "-q", "--allow-empty", "-m", "first"])?;
        let root = linked.to_string_lossy();
        f.git(&main, &["worktree", "add", "-q", "-b", "other", &root])?;
        f.add_old_rules(&linked)?;
        f.add_old_rules(&main)?;
        if is_linked_git {
            // Version 0.18 added no exclusion through a linked `.git`.
            let mut entries = f.entries()?;
            let last = entries.last_mut().and_then(Value::as_object_mut);
            let last = last.ok_or("no record")?;
            last.remove("excludePath");
            last.remove("excludeEntry");
            f.save_entries(&entries)?;
        }

        let out = f.disable()?;
        assert!(out.status.success(), "{is_linked_git}: {out:?}");
        let lines = fs::read_to_string(metadata.join("info/exclude"))?;
        assert!(!lines.contains("/GEMINI.md"), "{is_linked_git}: {lines}");
        assert!(!main.join("GEMINI.md").exists() && !linked.join("GEMINI.md").exists());
        assert!(!f.state().exists());
    }
    Ok(())
}

/// Each session cleans its own file. The record of the main worktree is gone before the linked one
/// needs it, so the next session in the main worktree has to finish the record of the linked one.
#[test]
fn sessions_in_each_worktree_finish_the_cleanup_together() -> TestResult {
    for notes in ["", "my notes\n"] {
        let f = Fixture::new()?;
        let (main, metadata) = (f.home.join("separate"), f.home.join("metadata"));
        let linked = f.home.join("linked");
        fs::create_dir(&main)?;
        let folder = metadata.to_string_lossy();
        f.git(&main, &["init", "-q", "--separate-git-dir", &folder])?;
        f.git(&main, &["commit", "-q", "--allow-empty", "-m", "first"])?;
        let root = linked.to_string_lossy();
        f.git(&main, &["worktree", "add", "-q", "-b", "other", &root])?;
        if !notes.is_empty() {
            fs::write(linked.join("GEMINI.md"), notes)?;
        }
        f.add_old_rules(&main)?;
        f.add_old_rules(&linked)?;

        // The line stays while the linked worktree has the block.
        f.session(&main, "Fix the bug")?;
        assert!(!main.join("GEMINI.md").exists());
        assert!(fs::read_to_string(linked.join("GEMINI.md"))?.contains(SWARM_RULES_START_MARKER));
        assert_eq!(f.entries()?.len(), 1, "{notes:?}");
        f.session(&linked, "Fix the bug")?;
        let left = fs::read_to_string(linked.join("GEMINI.md")).unwrap_or_default();
        assert_eq!(left, notes);
        f.session(&main, "Fix the bug")?;
        let lines = fs::read_to_string(metadata.join("info/exclude"))?;
        assert!(!lines.contains("/GEMINI.md"), "{notes:?}: {lines}");
        assert!(!f.state().exists(), "{notes:?}");
    }
    Ok(())
}

/// `git sparse-checkout` moves `core.bare` to another file of the Git folder.
#[test]
fn a_cleanup_ends_in_a_worktree_of_a_bare_repository() -> TestResult {
    for is_sparse in [false, true] {
        let f = Fixture::new()?;
        f.git(&f.repo, &["commit", "-q", "--allow-empty", "-m", "first"])?;
        let (bare, linked) = (f.home.join("bare"), f.home.join("linked"));
        let (from, to) = (f.repo.to_string_lossy(), bare.to_string_lossy());
        f.git(&f.home, &["clone", "-q", "--bare", &from, &to])?;
        let root = linked.to_string_lossy();
        f.git(&bare, &["worktree", "add", "-q", "-b", "other", &root])?;
        if is_sparse {
            f.git(&linked, &["sparse-checkout", "set", "src"])?;
            assert!(!fs::read_to_string(bare.join("config"))?.contains("bare = true"));
        }
        f.add_old_rules(&linked)?;
        let out = f.disable()?;
        assert!(out.status.success(), "{is_sparse}: {out:?}");
        assert!(!fs::read_to_string(bare.join("info/exclude"))?.contains("/GEMINI.md"));
        assert!(!f.state().exists());
    }
    Ok(())
}

/// The line is for a worktree of another home, and its volume is away.
#[test]
fn a_cleanup_keeps_a_line_for_a_volume_that_is_away() -> TestResult {
    for is_recorded in [true, false] {
        let f = Fixture::with_created_file()?;
        let volume = f.home.join("volume");
        fs::create_dir(&volume)?;
        f.add_worktree(&volume.join("other"))?;
        fs::rename(&volume, f.home.join("away"))?;
        if !is_recorded {
            let mut entries = f.entries()?;
            for key in ["excludePath", "excludeEntry"] {
                entries[0].as_object_mut().ok_or("no object")?.remove(key);
            }
            f.save_entries(&entries)?;
        }
        let out = f.disable()?;
        assert!(out.status.success(), "{out:?}");
        assert!(f.excludes()?.contains("/GEMINI.md"), "{is_recorded}");
        assert!(!f.gemini().exists());
    }
    Ok(())
}

/// The volume is the worktree itself. Without it, an empty folder is left where it was mounted.
#[test]
fn a_session_keeps_the_record_of_a_volume_that_is_away() -> TestResult {
    let f = Fixture::with_created_file()?;
    let volume = f.home.join("volume");
    f.add_worktree(&volume)?;
    fs::remove_file(volume.join("GEMINI.md"))?;
    f.add_old_rules(&volume)?;
    fs::rename(&volume, f.home.join("away"))?;
    fs::create_dir(&volume)?;
    for _ in 0..2 {
        f.session(&f.repo, "Fix the bug")?;
        assert!(!f.gemini().exists());
        assert!(f.excludes()?.contains("/GEMINI.md"));
        assert_eq!(f.entries()?.len(), 1);
    }
    Ok(())
}

/// Each home tracks the blocks that it wrote, so one command has to clean them all. An uninstall
/// does that even when the plugin directory was deleted by hand.
#[test]
fn the_commands_clean_the_blocks_of_an_isolated_profile() -> TestResult {
    for args in [
        &["config", "--swarm-rules", "off"][..],
        &["uninstall", "--no-enable"],
    ] {
        let f = Fixture::with_created_file()?;
        let acp = f
            .home
            .join(".t3/userdata/providers/antigravity/abcd1234-0000");
        fs::create_dir_all(acp.join("config"))?;
        let cache = acp.join("cache/agy-fast");
        fs::create_dir_all(&cache)?;
        fs::rename(f.state(), cache.join(SWARM_RULES_STATE_FILENAME))?;
        let out = f.agy(&f.home).args(args).output()?;
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert!(!f.gemini().exists(), "{args:?}");
        assert!(!cache.join(SWARM_RULES_STATE_FILENAME).exists());
    }
    Ok(())
}
