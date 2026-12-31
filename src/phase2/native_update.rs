//! Native pure-Rust release self-updater (`agy-fast update`).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use super::installer::{
    NATIVE_BIN_NAME, TOOL_PROFILE_FULL, agy_cli, bundle, lstat_safe, mcp_config, rules,
    tool_profile_tools_or_default,
};
pub use super::updater::parse_archive_checksums;
use super::updater::{
    EnvMap, HttpClient, InstallKind, PROMPT_HOLD, RemoteVersionInfo, SKIPPED_BY_USER,
    UpdateRunResult, UpdateRunStatus, UpdateStatePatch, change_update_state, constant_time_eq,
    hold_update_state, merge_known_tag_commits, percent_encode_component, ver_eq,
    write_update_state,
};

use crate::utils::fs_utils::read_regular_file_nofollow_bounded;

pub const MAX_NATIVE_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_NATIVE_EXTRACTED_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_NATIVE_ARCHIVE_ENTRIES: usize = 256;

const RULES_DEFAULT_BACKUP_REL: &str = "scripts/.rules-default.md";
const RUNTIME_BUNDLE_FILES: &[&str] = &[
    "rules/AGENTS.md",
    "assets/logo.svg",
    "assets/logo-light.svg",
    "assets/logo-dark.svg",
    "README.md",
    "skills/token-dashboard/SKILL.md",
    "mcp_config.json",
    "hooks.json",
    "plugin.json",
];

/// The files whose text agy puts into the prompt of a session, together with the tool list.
const PROMPT_FILES: &[&str] = &["rules/AGENTS.md", "skills/token-dashboard/SKILL.md"];
const MAX_PROMPT_FILE_BYTES: u64 = 1024 * 1024;

mod archive;
mod git_clone_swap;
use archive::extract_archive;
pub use archive::validate_tar_verbose_listing_budget;
#[cfg(windows)]
pub(super) use archive::win_sys32_bin;
pub(crate) use git_clone_swap::remove_dir_all_clearing_readonly;

#[must_use]
pub fn candidate_release_archive_names_for(os: &str, arch: &str) -> Vec<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => vec!["agy-fast-rs-aarch64-apple-darwin.tar.gz"],
        ("macos", "x86_64") => vec!["agy-fast-rs-x86_64-apple-darwin.tar.gz"],
        ("linux", "aarch64") => vec![
            "agy-fast-rs-aarch64-unknown-linux-musl.tar.gz",
            "agy-fast-rs-aarch64-unknown-linux-gnu.tar.gz",
        ],
        ("linux", "x86_64") => vec![
            "agy-fast-rs-x86_64-unknown-linux-musl.tar.gz",
            "agy-fast-rs-x86_64-unknown-linux-gnu.tar.gz",
        ],
        ("windows", "aarch64") => vec![
            "agy-fast-rs-aarch64-pc-windows-msvc.zip",
            "agy-fast-rs-x86_64-pc-windows-msvc.zip",
        ],
        ("windows", "x86_64") => vec!["agy-fast-rs-x86_64-pc-windows-msvc.zip"],
        _ => Vec::new(),
    }
}

#[must_use]
pub fn candidate_release_archive_names() -> Vec<&'static str> {
    candidate_release_archive_names_for(std::env::consts::OS, std::env::consts::ARCH)
}

#[must_use]
pub fn select_archive_and_digest(
    checksums: &BTreeMap<String, String>,
    candidates: &[&str],
) -> Option<(String, String)> {
    candidates
        .iter()
        .find_map(|&c| checksums.get(c).map(|d| (c.into(), d.clone())))
}

fn fetch_native_checksums(
    slug: &str,
    tag: &str,
    cands: &[&str],
    explicit: Option<&str>,
    timeout_ms: u64,
    client: &dyn HttpClient,
) -> Result<BTreeMap<String, String>, String> {
    if let Some(text) = explicit {
        return parse_archive_checksums(text);
    }
    let hdr = [
        ("Accept", "application/octet-stream, text/plain;q=0.9"),
        ("User-Agent", "agy-fast-updater"),
    ];
    let enc = percent_encode_component(tag);
    let url = format!("https://github.com/{slug}/releases/download/{enc}/sha256.sum");
    if let Ok(r) = client.get(&url, &hdr, timeout_ms)
        && (200..300).contains(&r.status)
    {
        let parsed = parse_archive_checksums(&r.body)?;
        if select_archive_and_digest(&parsed, cands).is_some() {
            return Ok(parsed);
        }
    }
    for &c in cands {
        let u = format!("https://github.com/{slug}/releases/download/{enc}/{c}.sha256");
        let Ok(r) = client.get(&u, &hdr, timeout_ms) else {
            continue;
        };
        if !(200..300).contains(&r.status) {
            continue;
        }
        let t = r.body.trim();
        if t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(BTreeMap::from([(c.into(), t.to_ascii_lowercase())]));
        }
        let parsed = parse_archive_checksums(t)?;
        if select_archive_and_digest(&parsed, &[c]).is_some() {
            return Ok(parsed);
        }
    }
    Err(format!(
        "Security check failed: could not fetch SHA-256 checksums (sha256.sum) for release '{tag}'."
    ))
}

fn checked_extracted_file(path: PathBuf, canon_root: &Path) -> Option<PathBuf> {
    (fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
        && fs::canonicalize(&path).is_ok_and(|c| c.starts_with(canon_root)))
    .then_some(path)
}

fn find_safe_extracted_file(
    root: &Path,
    canon_root: &Path,
    rel: &str,
    depth: usize,
) -> Option<PathBuf> {
    if depth > 2 {
        return None;
    }
    if rel.contains('/')
        && let Some(found) = checked_extracted_file(root.join(rel), canon_root)
    {
        return Some(found);
    }
    let mut subdirs = Vec::new();
    for entry in fs::read_dir(root).ok()?.flatten() {
        let path = entry.path();
        let Ok(m) = fs::symlink_metadata(&path) else {
            continue;
        };
        if m.file_type().is_symlink() {
            continue;
        }
        if !rel.contains('/')
            && m.is_file()
            && entry.file_name().to_string_lossy() == rel
            && fs::canonicalize(&path).is_ok_and(|c| c.starts_with(canon_root))
        {
            return Some(path);
        }
        if m.is_dir() {
            subdirs.push(path);
        }
    }
    subdirs.sort();
    subdirs
        .into_iter()
        .find_map(|d| find_safe_extracted_file(&d, canon_root, rel, depth + 1))
}

fn find_runtime_asset(root: &Path, canon_root: &Path, binary: &Path, rel: &str) -> Option<PathBuf> {
    // cargo-dist places individual includes beside the executable. Only these assets have
    // flat aliases, and the repository README is never the plugin overview.
    let (nested, flat) = match rel {
        "README.md" => (bundle::PLUGIN_README_SOURCE_REL, "plugin-readme.md"),
        "rules/AGENTS.md" => (rel, "AGENTS.md"),
        "assets/logo.svg" => (rel, "logo.svg"),
        "assets/logo-light.svg" => (rel, "logo-light.svg"),
        "assets/logo-dark.svg" => (rel, "logo-dark.svg"),
        _ => return find_safe_extracted_file(root, canon_root, rel, 0),
    };
    find_safe_extracted_file(root, canon_root, nested, 0)
        .or_else(|| checked_extracted_file(binary.with_file_name(flat), canon_root))
}

fn copy_staged_file(src: &Path, dst: &Path, executable: bool) -> Result<(), String> {
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p).map_err(|e| format!("Failed to create dir {}: {e}", p.display()))?;
    }
    fs::copy(src, dst)
        .map_err(|e| format!("Failed to copy {} -> {}: {e}", src.display(), dst.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(
            dst,
            fs::Permissions::from_mode(if executable { 0o755 } else { 0o644 }),
        );
    }
    #[cfg(not(unix))]
    let _ = executable;
    Ok(())
}

/// Starts the MCP server `target` and returns its tool list, or `None` when it does not work.
fn probe_tools(target: &Path, env: &EnvMap) -> Option<Vec<Value>> {
    let mut cmd = Command::new(target);
    cmd.env_clear()
        .envs(env.iter().filter(|(k, _)| {
            !k.eq_ignore_ascii_case("AGY_FAST_TOOLS")
                && !k.eq_ignore_ascii_case("AGY_FAST_INVOKED_AS")
                && !k.eq_ignore_ascii_case("AGY_FAST_TELEMETRY")
        }))
        .env("AGY_FAST_TELEMETRY", "0");
    let payload = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"updater","version":"1"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        "\n",
    );
    let cap = agy_cli::spawn_and_capture(
        &mut cmd,
        Some(payload.as_bytes()),
        agy_cli::PROBE_TIMEOUT,
        "updater smoke",
    )
    .ok()
    .filter(|cap| cap.status.success())?;
    String::from_utf8_lossy(&cap.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter(|reply| reply.get("id").and_then(Value::as_i64) == Some(2))
        .find_map(|reply| reply.pointer("/result/tools")?.as_array().cloned())
        .filter(|tools| tools.len() >= 4)
}

/// Whether the staged release gives agy another prompt text than the installed plugin, which
/// makes every open session send its whole context again.
///
/// `enabled` names the tools that the settings of the user offer to agy.
///
/// An installed plugin that lost a file or does not start needs the release, so it gives `false`.
/// So does a file or a server that is a link, which the update then refuses to replace.
fn changes_prompt(
    stage: &Path,
    staged_tools: &[Value],
    live: &Path,
    install_kind: InstallKind,
    enabled: &[&str],
    env: &EnvMap,
) -> bool {
    let read = |root: &Path, rel: &str| {
        read_regular_file_nofollow_bounded(&root.join(rel), MAX_PROMPT_FILE_BYTES, false).ok()
    };
    let mut has_other_file = false;
    for rel in PROMPT_FILES {
        let Some(installed) = read(live, rel) else {
            return false;
        };
        has_other_file |= read(stage, rel).as_ref() != Some(&installed);
    }
    let Ok(root) = fs::canonicalize(live) else {
        return false;
    };
    let bin_dir = root.join("bin");
    let server = bin_dir.join(NATIVE_BIN_NAME);
    if install_kind == InstallKind::GitClone
        && lstat_safe(&bin_dir).is_none_or(|m| m.is_dir() && !m.file_type().is_symlink())
        && lstat_safe(&server).is_none()
    {
        return has_other_file;
    }
    if !fs::canonicalize(&server).is_ok_and(|real| real == server) {
        return false;
    }
    probe_tools(&server, env)
        .is_some_and(|tools| has_other_file || !are_same_tools(&tools, staged_tools, enabled))
}

fn are_same_tools(installed: &[Value], staged: &[Value], enabled: &[&str]) -> bool {
    // The full profile also offers a tool that this version does not know yet.
    let is_full = enabled == TOOL_PROFILE_FULL;
    let is_offered = |tool: &&Value| {
        let name = tool.get("name").and_then(Value::as_str);
        is_full || name.is_some_and(|name| enabled.contains(&name))
    };
    installed
        .iter()
        .filter(is_offered)
        .eq(staged.iter().filter(is_offered))
}

pub(crate) struct NativeUpdateContext<'a> {
    pub plugin_dir: &'a Path,
    pub staging_dir: &'a Path,
    pub slug: &'a str,
    pub remote: &'a RemoteVersionInfo,
    pub current_version: &'a str,
    pub install_kind: InstallKind,
    pub updated_known_tags: Option<BTreeMap<String, String>>,
    pub compare_url: Option<String>,
    pub explicit_checksums: Option<&'a str>,
    /// Nobody asked for this update, so a release that the user skips must not be installed.
    pub obey_skip: bool,
    /// The last update is recent, so a release that changes the prompt of open sessions waits.
    pub hold_prompt_changes: bool,
    pub timeout_ms: u64,
    pub timestamp: &'a str,
    pub env: &'a EnvMap,
    pub client: &'a dyn HttpClient,
}

/// Leaves the installed plugin as it is and records why the release was not installed.
fn leave_available(
    ctx: &NativeUpdateContext<'_>,
    version: &str,
    reason: &str,
) -> Result<UpdateRunResult, String> {
    let patch = UpdateStatePatch::for_check(
        ctx.timestamp,
        Some(version.to_owned()),
        ctx.remote,
        ctx.updated_known_tags.clone(),
        Some((ctx.install_kind, Some(reason))),
        false,
    );
    write_update_state(patch, ctx.env, Some(ctx.plugin_dir))?;
    Ok(UpdateRunResult::from_remote(
        UpdateRunStatus::Available,
        ctx.current_version.to_owned(),
        Some(version.to_owned()),
        ctx.remote,
        ctx.compare_url.clone(),
        ctx.install_kind,
        format!(
            "Update available: v{} -> v{version} ({reason}).",
            ctx.current_version
        ),
    ))
}

#[optimize(size)]
pub(crate) fn apply_native_release_update(
    ctx: &NativeUpdateContext<'_>,
) -> Result<UpdateRunResult, String> {
    let cands = candidate_release_archive_names();
    if cands.is_empty() {
        return Err(format!(
            "No prebuilt native release archive available for {}/{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    }
    let sums = fetch_native_checksums(
        ctx.slug,
        &ctx.remote.git_ref,
        &cands,
        ctx.explicit_checksums,
        ctx.timeout_ms,
        ctx.client,
    )?;
    let Some((arc_name, exp_sha)) = select_archive_and_digest(&sums, &cands) else {
        return Err(format!(
            "Security check failed: release '{}' checksum manifest does not contain an entry for this platform ({}).",
            ctx.remote.git_ref,
            cands.join(", ")
        ));
    };
    let url = format!(
        "https://github.com/{}/releases/download/{}/{arc_name}",
        ctx.slug,
        percent_encode_component(&ctx.remote.git_ref)
    );
    fs::create_dir_all(ctx.staging_dir)
        .map_err(|e| format!("Failed to create staging dir: {e}"))?;
    let mut tmp_arc = tempfile::Builder::new()
        .prefix(".agy-archive-")
        .tempfile_in(ctx.staging_dir)
        .map_err(|e| format!("Failed to create temporary archive file: {e}"))?;
    let (status, actual_sha) = ctx.client.download_to_writer(
        &url,
        &[
            ("Accept", "application/octet-stream"),
            ("User-Agent", "agy-fast-updater"),
        ],
        ctx.timeout_ms.max(60_000),
        MAX_NATIVE_ARCHIVE_BYTES,
        tmp_arc.as_file_mut(),
    )?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "Failed to download native release archive '{arc_name}' (HTTP {status})"
        ));
    }
    tmp_arc
        .as_file_mut()
        .flush()
        .map_err(|e| format!("Failed to flush staged archive: {e}"))?;
    if !constant_time_eq(actual_sha.as_bytes(), exp_sha.as_bytes()) {
        return Err(format!(
            "Security check failed: SHA-256 mismatch for '{arc_name}' (expected {exp_sha}, got {actual_sha})."
        ));
    }

    let arc_path = ctx.staging_dir.join(&arc_name);
    tmp_arc
        .persist(&arc_path)
        .map_err(|e| format!("Failed to write staged archive: {}", e.error))?;
    let ext_dir = ctx.staging_dir.join("extracted");
    extract_archive(&arc_path, &arc_name, &ext_dir, ctx.timeout_ms, ctx.env)?;
    let canon_ext = fs::canonicalize(&ext_dir)
        .map_err(|e| format!("Failed to canonicalize extract dir: {e}"))?;
    let Some(ext_bin) = find_safe_extracted_file(&ext_dir, &canon_ext, NATIVE_BIN_NAME, 0) else {
        return Err(format!(
            "Release archive '{arc_name}' does not contain native binary '{NATIVE_BIN_NAME}'."
        ));
    };

    let stage = ctx.staging_dir.join("bundle");
    bundle::materialize_runtime_files(&bundle::PluginSource::Embedded, &stage)?;
    let staged_bin = stage.join("bin").join(NATIVE_BIN_NAME);
    copy_staged_file(&ext_bin, &staged_bin, true)?;
    for rel in RUNTIME_BUNDLE_FILES {
        if let Some(found) = find_runtime_asset(&ext_dir, &canon_ext, &ext_bin, rel) {
            copy_staged_file(&found, &stage.join(rel), false)?;
        }
    }
    if let Some(found) = find_safe_extracted_file(&ext_dir, &canon_ext, "LICENSE", 0) {
        copy_staged_file(&found, &stage.join("LICENSE"), false)?;
    }
    let staged_ver = super::updater::read_installed_version(&stage);
    if let Some(exp) = ctx.remote.version.as_deref()
        && super::updater::compare_semver(&staged_ver, exp) != std::cmp::Ordering::Equal
    {
        return Err(format!(
            "Security check failed: staged plugin.json version '{staged_ver}' does not match expected release version '{exp}'."
        ));
    }

    let live = super::updater::resolve_updater_settings(ctx.env);
    bundle::apply_native_install_paths(&stage, ctx.plugin_dir, None)?;
    let _ = mcp_config::apply_tool_loading_to_copied_plugin_dir(
        &stage,
        live.tool_loading.as_str(),
        live.tool_profile.as_str(),
        None,
    )?;
    let _ =
        rules::apply_rules_profile_to_copied_plugin_dir(&stage, live.rules_profile.as_str(), None)?;
    let Some(staged_tools) = probe_tools(&staged_bin, ctx.env) else {
        return Err(format!(
            "Staged native binary from release '{}' failed MCP smoke check (initialize + tools/list).",
            ctx.remote.git_ref
        ));
    };
    if ctx.hold_prompt_changes
        && let Some(version) = &ctx.remote.version
        && changes_prompt(
            &stage,
            &staged_tools,
            ctx.plugin_dir,
            ctx.install_kind,
            tool_profile_tools_or_default(live.tool_profile.as_str()),
            ctx.env,
        )
    {
        return leave_available(ctx, version, PROMPT_HOLD);
    }

    let post_warn = if ctx.install_kind == InstallKind::GitClone {
        match git_clone_swap::swap_git_clone_bundle(&stage, ctx)? {
            git_clone_swap::SwapOutcome::Skipped(res) => return Ok(res),
            git_clone_swap::SwapOutcome::Swapped { post_warn } => post_warn,
        }
    } else {
        let mut rels: Vec<&str> = RUNTIME_BUNDLE_FILES
            .iter()
            .copied()
            .filter(|&r| r != "plugin.json")
            .collect();
        if stage.join(RULES_DEFAULT_BACKUP_REL).is_file() {
            rels.push(RULES_DEFAULT_BACKUP_REL);
        }
        rels.push("plugin.json");
        for &rel in rels
            .iter()
            .chain(std::iter::once(&RULES_DEFAULT_BACKUP_REL))
        {
            let lf = ctx.plugin_dir.join(rel);
            match fs::symlink_metadata(&lf) {
                Ok(m) if m.file_type().is_symlink() || !m.is_file() => {
                    return Err(format!(
                        "Refusing to overwrite non-regular live file {}",
                        lf.display()
                    ));
                }
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    return Err(format!("Failed to inspect live file {}: {e}", lf.display()));
                }
                _ => {}
            }
        }
        // The user can skip the release while it downloads. With this turn, a skip is saved either
        // before the check or after the release is installed.
        let turn = if ctx.obey_skip {
            let (turn, saved) = hold_update_state(ctx.env, Some(ctx.plugin_dir))?;
            if let (Some(skipped), Some(version)) = (&saved.skipped_version, &ctx.remote.version)
                && ver_eq(skipped, version)
            {
                drop(turn);
                return leave_available(ctx, version, SKIPPED_BY_USER);
            }
            Some(turn)
        } else {
            None
        };
        bundle::sync_staged_dir_in_place_atomically(
            &stage,
            ctx.plugin_dir,
            Some(&staged_bin),
            &rels,
        )
        .map_err(|err| format!("Failed while updating live plugin dir: {err}"))?;
        drop(turn);
        let mut warn = String::new();
        if !stage.join(RULES_DEFAULT_BACKUP_REL).is_file() {
            let old_backup = ctx.plugin_dir.join(RULES_DEFAULT_BACKUP_REL);
            if let Err(err) = fs::remove_file(&old_backup)
                && err.kind() != io::ErrorKind::NotFound
            {
                warn = format!(
                    " (warning: failed to remove stale backup {}: {err})",
                    old_backup.display()
                );
            }
        }
        warn
    };

    let next_ver = ctx
        .remote
        .version
        .clone()
        .unwrap_or_else(|| ctx.current_version.to_string());
    let known = merge_known_tag_commits(
        ctx.updated_known_tags.as_ref(),
        &ctx.remote.git_ref,
        ctx.remote.commit_sha.as_deref(),
    );
    let applied_from = if ctx.install_kind == InstallKind::GitClone {
        if ver_eq(ctx.current_version, &next_ver) {
            "git-clone".to_owned()
        } else {
            format!("git-clone:{}", ctx.current_version)
        }
    } else {
        ctx.current_version.to_owned()
    };
    let receipt = change_update_state(ctx.env, Some(ctx.plugin_dir), |saved| {
        Some(UpdateStatePatch::for_applied(
            ctx.timestamp,
            &applied_from,
            &next_ver,
            ctx.remote,
            known.clone(),
            saved.skip_is_spent(&next_ver, false),
        ))
    });
    let warn = match receipt {
        Ok(()) => post_warn,
        Err(err) => format!(
            "{post_warn} (warning: failed to persist update receipt: {err}; reload Desktop/IDE manually if MCP was running)"
        ),
    };
    let (final_kind, message) = if ctx.install_kind == InstallKind::GitClone {
        let msg = if ver_eq(ctx.current_version, &next_ver) {
            format!(
                "Converted git clone to native agy-fast bundle v{next_ver} (SHA-256 verified: {arc_name}).{warn}"
            )
        } else {
            format!(
                "Updated and converted git clone to native agy-fast bundle v{} -> v{next_ver} (SHA-256 verified: {arc_name}).{warn}",
                ctx.current_version
            )
        };
        (InstallKind::Copied, msg)
    } else {
        (
            ctx.install_kind,
            format!(
                "Updated native agy-fast v{} -> v{next_ver} (SHA-256 verified: {arc_name}).{warn}",
                ctx.current_version
            ),
        )
    };
    let mut outcome = UpdateRunResult::from_remote(
        UpdateRunStatus::Updated,
        next_ver.clone(),
        Some(next_ver),
        ctx.remote,
        ctx.compare_url.clone(),
        final_kind,
        message,
    );
    outcome.checksum_verified = Some(true);
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_bundle_prefers_nested_assets_and_excludes_the_repository_readme()
    -> Result<(), Box<dyn std::error::Error>> {
        let readme_pos = RUNTIME_BUNDLE_FILES
            .iter()
            .position(|&r| r == "README.md")
            .ok_or("README.md missing from RUNTIME_BUNDLE_FILES")?;
        let manifest_pos = RUNTIME_BUNDLE_FILES
            .iter()
            .position(|&r| r == "plugin.json")
            .ok_or("plugin.json missing from RUNTIME_BUNDLE_FILES")?;
        assert!(
            readme_pos < manifest_pos,
            "README.md must sync before plugin.json"
        );

        let tmp = tempfile::tempdir()?;
        let ext = tmp.path().join("extracted");
        let top = ext.join("release/agy-fast-rs-target");
        fs::create_dir_all(top.join("assets"))?;
        fs::create_dir_all(top.join("rules"))?;
        let binary = top.join(NATIVE_BIN_NAME);
        let canon = fs::canonicalize(&ext)?;
        let find = |rel| find_runtime_asset(&ext, &canon, &binary, rel);

        fs::write(top.join("plugin.json"), "{}")?;
        assert_eq!(find("plugin.json"), Some(top.join("plugin.json")));
        fs::write(top.join("README.md"), "<img src=\"assets/banners/x.png\"/>")?;
        let skill = "skills/token-dashboard/SKILL.md";
        fs::write(top.join("SKILL.md"), "unrelated")?;
        assert!(find(skill).is_none());
        fs::create_dir_all(top.join("skills/token-dashboard"))?;
        fs::write(top.join(skill), "packaged")?;
        assert_eq!(find(skill), Some(top.join(skill)));

        for (rel, nested, flat) in [
            ("README.md", "assets/plugin-readme.md", "plugin-readme.md"),
            ("rules/AGENTS.md", "rules/AGENTS.md", "AGENTS.md"),
            ("assets/logo.svg", "assets/logo.svg", "logo.svg"),
            (
                "assets/logo-dark.svg",
                "assets/logo-dark.svg",
                "logo-dark.svg",
            ),
        ] {
            fs::write(ext.join(flat), "outside the package")?;
            assert!(find(rel).is_none(), "{rel}");
            fs::write(top.join(flat), "packaged")?;
            assert_eq!(find(rel), Some(top.join(flat)));
            fs::write(top.join(nested), "nested")?;
            assert_eq!(find(rel), Some(top.join(nested)));
        }
        Ok(())
    }

    #[test]
    fn only_a_tool_that_the_user_has_changes_the_prompt() {
        let tools = |edit: &str| {
            vec![
                serde_json::json!({"name": "batch_search", "description": "search"}),
                serde_json::json!({"name": "apply_edits", "description": edit}),
            ]
        };
        let (installed, staged) = (tools("old"), tools("new"));
        for (profile, is_same) in [("readonly", true), ("minimal", false), ("full", false)] {
            let enabled = tool_profile_tools_or_default(profile);
            assert_eq!(
                are_same_tools(&installed, &staged, enabled),
                is_same,
                "{profile}"
            );
        }

        let mut extended = installed.clone();
        extended.push(serde_json::json!({"name": "new_tool"}));
        for (profile, is_same) in [("readonly", true), ("full", false)] {
            let enabled = tool_profile_tools_or_default(profile);
            assert_eq!(
                are_same_tools(&installed, &extended, enabled),
                is_same,
                "{profile}"
            );
        }
    }

    /// The update refuses to replace a linked server, so the check must not start it.
    #[cfg(unix)]
    #[test]
    fn a_linked_server_is_not_started() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir()?;
        let live = tmp.path().join("live");
        for rel in PROMPT_FILES {
            let path = live.join(rel);
            fs::create_dir_all(path.parent().ok_or("no parent")?)?;
            fs::write(path, "installed")?;
        }
        let marker = tmp.path().join("started");
        let script = tmp.path().join("script");
        fs::write(&script, format!("#!/bin/sh\n: > '{}'\n", marker.display()))?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        let stage = tmp.path().join("stage");
        let bin = live.join("bin");

        fs::create_dir(&bin)?;
        std::os::unix::fs::symlink(&script, bin.join(NATIVE_BIN_NAME))?;
        assert!(!changes_prompt(
            &stage,
            &[],
            &live,
            InstallKind::Copied,
            &[],
            &EnvMap::new()
        ));
        assert!(!marker.exists(), "linked file");

        fs::remove_dir_all(&bin)?;
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside)?;
        fs::copy(&script, outside.join(NATIVE_BIN_NAME))?;
        std::os::unix::fs::symlink(&outside, &bin)?;
        assert!(!changes_prompt(
            &stage,
            &[],
            &live,
            InstallKind::Copied,
            &[],
            &EnvMap::new()
        ));
        assert!(!marker.exists(), "linked folder");
        Ok(())
    }

    #[test]
    fn source_only_git_clone_preserves_prompt_file_change_detection()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let live = tmp.path().join("live-clone");
        let stage = tmp.path().join("stage");
        for rel in PROMPT_FILES {
            for (root, text) in [(&live, "v1"), (&stage, "v1")] {
                let p = root.join(rel);
                fs::create_dir_all(p.parent().ok_or("no parent")?)?;
                fs::write(p, text)?;
            }
        }
        assert!(
            !changes_prompt(
                &stage,
                &[],
                &live,
                InstallKind::GitClone,
                &[],
                &EnvMap::new()
            ),
            "unchanged prompt files in a source-only clone must not trigger prompt hold"
        );
        fs::write(stage.join("rules/AGENTS.md"), "v2 changed rules")?;
        assert!(
            changes_prompt(
                &stage,
                &[],
                &live,
                InstallKind::GitClone,
                &[],
                &EnvMap::new()
            ),
            "changed rules/AGENTS.md in a source-only clone must trigger prompt hold"
        );
        Ok(())
    }

    /// An update keeps the old copy of a file that the release archive does not contain.
    #[test]
    fn the_release_archive_contains_every_file_that_an_update_installs()
    -> Result<(), Box<dyn std::error::Error>> {
        let config = include_str!("../../dist-workspace.toml");
        let include = config
            .lines()
            .find_map(|line| line.strip_prefix("include = "))
            .ok_or("no include list")?;
        let packed: Vec<String> = serde_json::from_str(include)?;
        for rel in RUNTIME_BUNDLE_FILES {
            let source = match *rel {
                "README.md" => bundle::PLUGIN_README_SOURCE_REL,
                rel => rel,
            };
            assert!(
                packed
                    .iter()
                    .any(|entry| Path::new(source).starts_with(entry)),
                "{source} is not in the include list of dist-workspace.toml"
            );
        }
        for rel in bundle::EXTRA_BUNDLE_ASSETS {
            assert!(RUNTIME_BUNDLE_FILES.contains(rel), "{rel} is not updated");
        }
        Ok(())
    }
}
