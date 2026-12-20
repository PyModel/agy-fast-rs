//! Runtime asset copy and atomic in-place sync helpers for `install`.

use std::fs;
use std::io;
use std::path::Path;

use super::super::{OPTIONAL_DOC_FILES, RUNTIME_FILES, bundle, path_exists};

pub fn assert_source_files_present(src_root: &Path) -> Result<(), String> {
    for rel in RUNTIME_FILES {
        if !path_exists(&src_root.join(rel)) {
            return Err(format!(
                "Missing required file: {rel}. Ensure the pure-Rust repository files are intact before installing from source."
            ));
        }
    }
    Ok(())
}

pub fn copy_runtime_files(src_root: &Path, dst_root: &Path) -> Result<(), String> {
    assert_source_files_present(src_root)?;
    fs::create_dir_all(dst_root)
        .map_err(|e| format!("Failed to create target dir {}: {e}", dst_root.display()))?;
    let mut to_copy: Vec<&str> = RUNTIME_FILES.to_vec();
    for opt in OPTIONAL_DOC_FILES {
        if path_exists(&src_root.join(opt)) {
            to_copy.push(opt);
        }
    }
    for rel in to_copy {
        let src = src_root.join(rel);
        let dst = dst_root.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create dir {}: {e}", parent.display()))?;
        }
        fs::copy(&src, &dst)
            .map_err(|e| format!("Failed to copy {} to {}: {e}", src.display(), dst.display()))?;
    }
    bundle::install_native_binary_atomically(Some(src_root), dst_root).map_err(|e| {
        format!(
            "Failed to install native binary into {}: {e}",
            dst_root.display()
        )
    })?;
    Ok(())
}

pub(super) fn collect_staged_sync_rel_paths(stage_root: &Path) -> io::Result<Vec<String>> {
    fn walk_dir(root: &Path, dir: &Path, out: &mut Vec<String>) -> io::Result<()> {
        let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let rel = path.strip_prefix(root).map_err(io::Error::other)?;
            let first = rel
                .components()
                .next()
                .and_then(|c| c.as_os_str().to_str())
                .unwrap_or("");
            if first == "bin" || first == ".agy-fast-orig" {
                continue;
            }
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                walk_dir(root, &path, out)?;
            } else if meta.is_file() {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
        Ok(())
    }

    let mut all = Vec::new();
    walk_dir(stage_root, stage_root, &mut all)?;
    let mut ordered: Vec<String> = all
        .iter()
        .filter(|r| !matches!(r.as_str(), "mcp_config.json" | "hooks.json" | "plugin.json"))
        .cloned()
        .collect();
    for tail in ["mcp_config.json", "hooks.json", "plugin.json"] {
        if all.iter().any(|r| r == tail) {
            ordered.push(tail.to_string());
        }
    }
    Ok(ordered)
}

pub(crate) fn sync_staged_dir_in_place_atomically(
    stage_root: &Path,
    dst_root: &Path,
    binary_src_root: Option<&Path>,
    rels: &[&str],
) -> io::Result<()> {
    bundle::validate_sync_destination_layout(dst_root, rels)?;
    let guard = bundle::swap_native_binary_with_backup(binary_src_root, dst_root)?;
    let backup_root = stage_root.join(".agy-fast-orig");
    let mut runtime_rollback = bundle::RuntimeRollback::new();
    let pid = std::process::id();
    let mut seq = 0usize;
    for rel in rels {
        if let Err(write_err) = bundle::write_staged_runtime_file(
            stage_root,
            dst_root,
            rel,
            pid,
            &mut seq,
            &backup_root,
            &mut runtime_rollback,
        ) {
            let runtime_res = runtime_rollback.rollback();
            let binary_res = guard.rollback();
            return Err(bundle::combine_rollback_results(
                write_err,
                runtime_res,
                binary_res,
            ));
        }
    }
    guard.commit();
    Ok(())
}

/// Atomically sync runtime files in-place, writing `plugin.json` LAST so a partial failure
/// never advances the installed version marker prematurely.
pub fn sync_runtime_files_atomically(src_root: &Path, dst_root: &Path) -> io::Result<()> {
    if let Err(msg) = assert_source_files_present(src_root) {
        return Err(io::Error::new(io::ErrorKind::NotFound, msg));
    }
    fs::create_dir_all(dst_root)?;
    let mut to_copy: Vec<&str> = RUNTIME_FILES
        .iter()
        .copied()
        .filter(|rel| *rel != "plugin.json")
        .collect();
    for opt in OPTIONAL_DOC_FILES {
        if path_exists(&src_root.join(opt)) {
            to_copy.push(opt);
        }
    }
    to_copy.push("plugin.json");

    // Stage and validate all runtime assets before touching live files or the binary.
    let parent = dst_root
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stage = tempfile::Builder::new()
        .prefix(".agy-fast-sync-")
        .tempdir_in(parent)?;
    for rel in &to_copy {
        let src = src_root.join(rel);
        let dst = stage.path().join(rel);
        if let Some(dir) = dst.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::copy(&src, &dst)?;
    }
    sync_staged_dir_in_place_atomically(stage.path(), dst_root, Some(src_root), &to_copy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::phase2::installer::NATIVE_BIN_NAME;

    #[test]
    fn staged_in_place_sync_orders_plugin_json_last_and_rolls_back_on_error()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let stage = tmp.path().join("stage");
        let dst = tmp.path().join("live");
        fs::create_dir_all(stage.join("rules"))?;
        fs::create_dir_all(stage.join("bin"))?;
        fs::create_dir_all(dst.join("rules"))?;
        fs::create_dir_all(dst.join("bin"))?;

        let stage_bin = stage.join("bin").join(NATIVE_BIN_NAME);
        fs::write(&stage_bin, b"new-bin")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stage_bin, fs::Permissions::from_mode(0o755))?;
        }
        fs::write(stage.join("rules/AGENTS.md"), b"new-rules")?;
        fs::write(stage.join("rules/AGENTS.local.md"), b"local-rules")?;
        fs::write(stage.join("mcp_config.json"), b"{\"new\":true}")?;
        fs::write(stage.join("hooks.json"), b"{\"new\":true}")?;
        fs::write(stage.join("plugin.json"), b"{\"version\":\"0.9.9\"}")?;

        fs::write(dst.join("bin").join(NATIVE_BIN_NAME), b"old-bin")?;
        fs::write(dst.join("rules/AGENTS.md"), b"old-rules")?;
        fs::write(dst.join("mcp_config.json"), b"{\"old\":true}")?;
        fs::write(dst.join("plugin.json"), b"{\"version\":\"0.1.0\"}")?;
        // Force a failure before plugin.json is written by making hooks.json a directory.
        fs::create_dir_all(dst.join("hooks.json"))?;

        let rels = collect_staged_sync_rel_paths(&stage)?;
        assert_eq!(rels.last().map(String::as_str), Some("plugin.json"));
        assert!(rels.iter().any(|r| r == "rules/AGENTS.local.md"));

        let rel_refs: Vec<&str> = rels.iter().map(String::as_str).collect();
        let err = sync_staged_dir_in_place_atomically(&stage, &dst, Some(&stage), &rel_refs);
        assert!(
            err.is_err(),
            "expected sync to fail when hooks.json is a dir"
        );
        // Live plugin.json, rules, mcp_config, and binary must remain at the prior version.
        assert_eq!(
            fs::read(dst.join("plugin.json"))?,
            b"{\"version\":\"0.1.0\"}"
        );
        assert_eq!(fs::read(dst.join("rules/AGENTS.md"))?, b"old-rules");
        assert_eq!(fs::read(dst.join("mcp_config.json"))?, b"{\"old\":true}");
        assert_eq!(fs::read(dst.join("bin").join(NATIVE_BIN_NAME))?, b"old-bin");
        assert!(!dst.join("rules/AGENTS.local.md").exists());

        // Remove the directory obstacle and verify full staged sync (including local rules) succeeds.
        fs::remove_dir(dst.join("hooks.json"))?;
        sync_staged_dir_in_place_atomically(&stage, &dst, Some(&stage), &rel_refs)?;
        assert_eq!(
            fs::read(dst.join("plugin.json"))?,
            b"{\"version\":\"0.9.9\"}"
        );
        assert_eq!(fs::read(dst.join("rules/AGENTS.local.md"))?, b"local-rules");
        let synced_bin = fs::read(dst.join("bin").join(NATIVE_BIN_NAME))?;
        assert!(
            synced_bin != b"old-bin" && !synced_bin.is_empty(),
            "expected native binary to advance on successful sync"
        );
        Ok(())
    }
}
