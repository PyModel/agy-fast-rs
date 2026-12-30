use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::phase2::installer::{PLUGIN_NAME, agy_cli, is_executable_file, lstat_safe};
use crate::utils::fs_utils::{HARDENED_GIT_CONFIG_ARGS, is_owned_by_current_user, resolve_path};

use super::super::state::read_json_map;
use super::super::types::EnvMap;
use super::super::{current_env, get_env};

const GIT_CLEAN_TIMEOUT: Duration = Duration::from_secs(3);

/// Ambient Git variables that could redirect repository discovery or hook/config execution away
/// from the explicit `-C <plugin_dir>` target.
const STRIPPED_GIT_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_SUPER_PREFIX",
    "GIT_CONFIG",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_ATTR_NOSYSTEM",
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_EXEC_PATH",
    "GIT_NO_LAZY_FETCH",
    "XDG_CONFIG_HOME",
];

/// Git metadata entries under `.git/` that indicate an in-progress merge, rebase, cherry-pick,
/// revert, bisect, or linked worktree layout.
const IN_PROGRESS_GIT_ENTRIES: &[&str] = &[
    "commondir",
    "MERGE_HEAD",
    "REBASE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "rebase-merge",
    "rebase-apply",
];

/// Matches `rules::is_valid_local_name`: flat `rules/<name>.local.md` without leading dot or
/// path separators, so only local rules that the swap preserves are treated as benign untracked
/// files.
fn is_valid_local_rule_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name.to_ascii_lowercase().ends_with(".local.md")
        && name.len() > ".local.md".len()
        && !name.contains(['/', '\\', '\0'])
        && Path::new(name)
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            == Some(name)
}

/// Parses `git status --porcelain=v1 -z --untracked-files=all --ignored --ignore-submodules=none`
/// output. Returns `true` only when the working tree and index are completely clean except for
/// optional untracked/ignored `rules/<name>.local.md` files (which are preserved) or macOS
/// `.DS_Store` metadata files.
pub(super) fn is_clean_porcelain_z_status(stdout: &[u8]) -> bool {
    if stdout.is_empty() {
        return true;
    }
    if !stdout.ends_with(&[0]) {
        return false;
    }
    let Some(body) = stdout.get(..stdout.len() - 1) else {
        return false;
    };
    for record in body.split(|&b| b == 0) {
        let Ok(text) = std::str::from_utf8(record) else {
            return false;
        };
        if let Some(rel) = text.strip_prefix("?? ") {
            let Some(name) = rel.strip_prefix("rules/") else {
                return false;
            };
            if !is_valid_local_rule_name(name) {
                return false;
            }
            continue;
        }
        if let Some(rel) = text.strip_prefix("!! ") {
            if rel == ".DS_Store" || rel.ends_with("/.DS_Store") {
                continue;
            }
            let Some(name) = rel.strip_prefix("rules/") else {
                return false;
            };
            if !is_valid_local_rule_name(name) {
                return false;
            }
            continue;
        }
        return false;
    }
    true
}

fn resolve_git_executable(env: &EnvMap) -> Option<PathBuf> {
    let path_val: OsString = env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
        .map(|(_, v)| OsString::from(v))
        .or_else(|| std::env::var_os("PATH"))?;
    for dir in std::env::split_paths(&path_val).filter(|d| !d.as_os_str().is_empty()) {
        #[cfg(windows)]
        {
            for name in ["git.exe", "git.cmd", "git.bat"] {
                let candidate = dir.join(name);
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
        #[cfg(not(windows))]
        {
            let candidate = dir.join("git");
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_stripped_git_env_var(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with("GIT_CONFIG_")
        || upper.starts_with("GIT_ATTR_")
        || STRIPPED_GIT_ENV_VARS
            .iter()
            .any(|bad| name.eq_ignore_ascii_case(bad))
}

fn build_git_command(
    git_exe: &Path,
    plugin_dir: &Path,
    env: &EnvMap,
    subcommand_args: &[&str],
) -> Command {
    let mut cmd = Command::new(git_exe);
    cmd.args(HARDENED_GIT_CONFIG_ARGS)
        .args([
            "-c",
            "core.attributesFile=",
            "-c",
            "core.ignorecase=false",
            "-c",
            "core.sshCommand=false",
            "-c",
            "protocol.allow=never",
        ])
        .arg("-C")
        .arg(plugin_dir)
        .args(subcommand_args)
        .env_clear();

    let has_path = env.keys().any(|k| k.eq_ignore_ascii_case("PATH"));
    for (k, v) in env {
        if !is_stripped_git_env_var(k) {
            cmd.env(k, v);
        }
    }
    if !has_path && let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    #[cfg(windows)]
    for key in ["SystemRoot", "WINDIR", "PATHEXT", "COMSPEC"] {
        if get_env(env, key).is_none()
            && let Some(val) = std::env::var_os(key)
        {
            cmd.env(key, val);
        }
    }
    #[cfg(not(windows))]
    let _ = get_env;
    // Git maps `/dev/null` to the null device on both POSIX and Git for Windows (avoiding both
    // empty-value stripping in Windows `.cmd`/`.bat` wrappers and Git for Windows `NUL` regressions).
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("LC_ALL", "C")
        .env("LANG", "C");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

/// Parses `git ls-files -v --stage -z` output (`<tag> <mode> <oid> <stage>\t<path>\0`) and
/// returns `true` only when at least one tracked file is present and every index entry has:
/// - normal `H` state (rejecting `h` assume-unchanged, `S` skip-worktree, etc.),
/// - a regular file or symlink mode (`100644`, `100755`, `120000` — explicitly rejecting `160000`
///   submodule gitlinks whose nested ignored/untracked files parent `git status` does not report),
/// - a hex object ID, stage `0` (no unmerged index entries), and non-empty path.
pub(super) fn is_clean_ls_files_v_stage_z(stdout: &[u8]) -> bool {
    if stdout.is_empty() || !stdout.ends_with(&[0]) {
        return false;
    }
    let Some(body) = stdout.get(..stdout.len() - 1) else {
        return false;
    };
    if body.is_empty() {
        return false;
    }
    body.split(|&b| b == 0).all(|record| {
        let Some(tab) = record.iter().position(|&b| b == b'\t') else {
            return false;
        };
        let (meta, path) = (&record[..tab], &record[tab + 1..]);
        if path.is_empty() {
            return false;
        }
        let mut fields = meta.split(|&b| b == b' ');
        let Some(tag) = fields.next() else {
            return false;
        };
        let Some(mode) = fields.next() else {
            return false;
        };
        let Some(oid) = fields.next() else {
            return false;
        };
        let Some(stage) = fields.next() else {
            return false;
        };
        fields.next().is_none()
            && tag == b"H"
            && matches!(mode, b"100644" | b"100755" | b"120000")
            && !oid.is_empty()
            && oid.iter().all(u8::is_ascii_hexdigit)
            && stage == b"0"
    })
}

fn run_hardened_git_checked(
    plugin_dir: &Path,
    env: &EnvMap,
    subcommand_args: &[&str],
    require_empty_stderr: bool,
) -> Option<Vec<u8>> {
    let git_exe = resolve_git_executable(env)?;
    let mut cmd = build_git_command(&git_exe, plugin_dir, env, subcommand_args);
    let cap = agy_cli::spawn_and_capture(&mut cmd, None, GIT_CLEAN_TIMEOUT, "git").ok()?;
    if !cap.status.success()
        || cap.stdout_truncated
        || cap.stderr_truncated
        || (require_empty_stderr && !cap.stderr.is_empty())
    {
        return None;
    }
    Some(cap.stdout)
}

fn run_hardened_git(plugin_dir: &Path, env: &EnvMap, subcommand_args: &[&str]) -> Option<Vec<u8>> {
    run_hardened_git_checked(plugin_dir, env, subcommand_args, false)
}

fn has_no_linked_worktrees(dot_git: &Path) -> bool {
    let worktrees = dot_git.join("worktrees");
    match lstat_safe(&worktrees) {
        None => true,
        Some(meta) if meta.file_type().is_symlink() || !meta.is_dir() => false,
        Some(_) => fs::read_dir(&worktrees).is_ok_and(|mut it| it.next().is_none()),
    }
}

fn has_no_local_only_commits(resolved: &Path, env: &EnvMap) -> bool {
    let Some(remotes_ref_out) = run_hardened_git(
        resolved,
        env,
        &["for-each-ref", "--count=1", "refs/remotes"],
    ) else {
        return false;
    };
    if String::from_utf8_lossy(&remotes_ref_out).trim().is_empty() {
        // Without remote-tracking refs (for example a detached tag-only clone), offline Git
        // cannot prove that local tags or HEAD were fetched from a remote rather than created
        // locally. Fail closed so local commits or tags are never deleted.
        return false;
    }
    let Some(unpushed) = run_hardened_git(
        resolved,
        env,
        &[
            "rev-list",
            "HEAD",
            "--all",
            "--reflog",
            "--not",
            "--remotes",
            "--max-count=1",
        ],
    ) else {
        return false;
    };
    String::from_utf8_lossy(&unpushed).trim().is_empty()
}

/// Authoritative fail-closed check proving `plugin_dir` is a clean `agy-fast` git clone that can
/// be safely converted into a native bundle without losing user work.
#[must_use]
pub(crate) fn is_clean_plugin_git_clone_with_env(plugin_dir: &Path, env: &EnvMap) -> bool {
    let resolved = resolve_path(&plugin_dir.to_string_lossy(), None);
    let Some(dir_meta) = lstat_safe(&resolved) else {
        return false;
    };
    if dir_meta.file_type().is_symlink()
        || !dir_meta.is_dir()
        || !is_owned_by_current_user(&dir_meta)
    {
        return false;
    }

    let dot_git = resolved.join(".git");
    let Some(git_meta) = lstat_safe(&dot_git) else {
        return false;
    };
    if git_meta.file_type().is_symlink()
        || !git_meta.is_dir()
        || !is_owned_by_current_user(&git_meta)
    {
        return false;
    }
    if !lstat_safe(&dot_git.join("HEAD"))
        .is_some_and(|m| !m.file_type().is_symlink() && m.is_file())
    {
        return false;
    }
    if IN_PROGRESS_GIT_ENTRIES
        .iter()
        .any(|entry| lstat_safe(&dot_git.join(entry)).is_some())
    {
        return false;
    }
    if !has_no_linked_worktrees(&dot_git) {
        return false;
    }
    if !super::git_config_guard::is_safe_git_config(&dot_git) {
        return false;
    }

    let manifest_name = read_json_map(&resolved.join("plugin.json"), false)
        .and_then(|m| m.get("name")?.as_str().map(str::to_string));
    if manifest_name.as_deref() != Some(PLUGIN_NAME) {
        return false;
    }

    // Confirm `<plugin_dir>` itself is the exact top-level worktree of `<plugin_dir>/.git`.
    let Some(rev_parse) = run_hardened_git(
        &resolved,
        env,
        &[
            "rev-parse",
            "--git-dir",
            "--is-inside-work-tree",
            "--show-prefix",
        ],
    ) else {
        return false;
    };
    if String::from_utf8_lossy(&rev_parse).replace("\r\n", "\n") != ".git\ntrue\n\n" {
        return false;
    }

    let Some(status_out) = run_hardened_git_checked(
        &resolved,
        env,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored",
            "--ignore-submodules=none",
        ],
        true,
    ) else {
        return false;
    };
    if !is_clean_porcelain_z_status(&status_out) {
        return false;
    }

    let Some(ls_out) =
        run_hardened_git_checked(&resolved, env, &["ls-files", "-v", "--stage", "-z"], true)
    else {
        return false;
    };
    if !is_clean_ls_files_v_stage_z(&ls_out) {
        return false;
    }

    let Some(stash_out) = run_hardened_git(&resolved, env, &["stash", "list"]) else {
        return false;
    };
    if !String::from_utf8_lossy(&stash_out).trim().is_empty() {
        return false;
    }

    has_no_local_only_commits(&resolved, env)
}

/// Authoritative fail-closed check proving `plugin_dir` is a clean `agy-fast` git clone using the
/// current process environment.
#[must_use]
pub fn is_clean_plugin_git_clone(plugin_dir: &Path) -> bool {
    is_clean_plugin_git_clone_with_env(plugin_dir, &current_env())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_z_status_accepts_only_empty_or_flat_untracked_local_rules() {
        assert!(is_clean_porcelain_z_status(b""));
        assert!(is_clean_porcelain_z_status(b"?? rules/AGENTS.local.md\0"));
        assert!(is_clean_porcelain_z_status(b"!! rules/AGENTS.local.md\0"));
        assert!(is_clean_porcelain_z_status(
            b"!! .DS_Store\0!! rules/.DS_Store\0!! rules/AGENTS.local.md\0"
        ));
        assert!(is_clean_porcelain_z_status(
            b"?? rules/AGENTS.local.md\0?? rules/my team.LOCAL.MD\0"
        ));

        for dirty in [
            &b"?? rules/AGENTS.local.md"[..],
            b"A  rules/AGENTS.local.md\0",
            b" M plugin.json\0",
            b"?? notes.txt\0",
            b"?? .DS_Store\0",
            b"!! .env\0",
            b"!! target/\0",
            b"!! rules/.hidden.local.md\0",
            b"?? rules/extra.md\0",
            b"?? rules/.hidden.local.md\0",
            b"?? rules/.local.md\0",
            b"?? rules/nested/a.local.md\0",
            b"R  a\0b\0",
        ] {
            assert!(
                !is_clean_porcelain_z_status(dirty),
                "must reject status: {:?}",
                String::from_utf8_lossy(dirty)
            );
        }
    }

    #[test]
    fn ls_files_v_stage_z_rejects_flags_submodules_and_unmerged_stages() {
        let oid = "8bf5062527a6222cf32057211dc9f4db89b38048";
        let ok = format!("H 100644 {oid} 0\tplugin.json\0H 100755 {oid} 0\tscripts/check.sh\0");
        assert!(is_clean_ls_files_v_stage_z(ok.as_bytes()));
        let bad_cases = [
            String::new(),
            "\0".to_owned(),
            format!("H 100644 {oid} 0\tplugin.json"),
            format!("H 100644 {oid} 0\t\0"),
            format!("h 100644 {oid} 0\tREADME.md\0"),
            format!("S 100644 {oid} 0\tREADME.md\0"),
            format!("M 100644 {oid} 0\tREADME.md\0"),
            format!("H 160000 {oid} 0\tvendor\0"),
            format!("H 100644 {oid} 0\tplugin.json\0H 160000 {oid} 0\tvendor\0"),
            format!("H 100644 {oid} 1\tREADME.md\0"),
            format!("H 100644 {oid} 2\tREADME.md\0"),
            "H 100644 not-hex 0\tREADME.md\0".to_owned(),
            "H plugin.json\0".to_owned(),
        ];
        for bad in &bad_cases {
            assert!(
                !is_clean_ls_files_v_stage_z(bad.as_bytes()),
                "must reject ls-files output: {bad:?}"
            );
        }
    }
}
