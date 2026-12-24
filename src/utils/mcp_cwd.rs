//! Port of `src/utils/mcp-cwd.ts`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::utils::fs_utils::{normalize_lexical, resolve_path};
use crate::utils::session_workspace::{
    canonicalize_dir_sync, is_full_absolute_path, is_same_or_subdir, resolve_home_from_env,
};
use crate::utils::symbol_shorthand::split_symbol_shorthand_spec;

static LINE_RANGE_SUFFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[0-9]+(?:-[0-9]+)?(?:\s*,\s*[0-9]+(?:-[0-9]+)?)*$").ok());

const PROJECT_ROOT_MANIFESTS: &[&str] = &[
    "package.json",
    "pyproject.toml",
    "Cargo.toml",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "composer.json",
    "Gemfile",
    "Package.swift",
    "CMakeLists.txt",
    "Makefile",
    ".hg",
    ".svn",
];

#[must_use]
pub fn is_explicit_absolute_or_home_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
        return true;
    }
    is_full_absolute_path(trimmed)
}

#[derive(Debug, Clone)]
pub struct NonWorkspaceCwd {
    pub dir: PathBuf,
    pub place: &'static str,
}

#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn detect_non_workspace_cwd(
    env: Option<&HashMap<String, String>>,
    current_cwd: &Path,
) -> Option<NonWorkspaceCwd> {
    let canon_cwd = canonicalize_dir_sync(current_cwd);
    if canon_cwd.parent().is_none() {
        return Some(NonWorkspaceCwd {
            dir: canon_cwd,
            place: "the filesystem root",
        });
    }
    if let Some(home) = resolve_home_from_env(env) {
        let canon_home = canonicalize_dir_sync(&home);
        if canon_home.parent().is_some() {
            if canon_cwd == canon_home {
                return Some(NonWorkspaceCwd {
                    dir: canon_cwd,
                    place: "the home directory",
                });
            }
            if is_same_or_subdir(&canon_home, &canon_cwd) {
                return Some(NonWorkspaceCwd {
                    dir: canon_cwd,
                    place: "an ancestor of the home directory",
                });
            }
        }
    }
    None
}

fn expand_home_if_needed(raw: &str, env: Option<&HashMap<String, String>>) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
        let home = resolve_home_from_env(env)?;
        return if trimmed == "~" {
            Some(home)
        } else {
            Some(normalize_lexical(&home.join(trimmed.get(2..)?)))
        };
    }
    Some(resolve_path(trimmed, None))
}

fn extract_line_range_spec_path(spec: &str) -> Option<String> {
    let trimmed = spec.trim();
    let colon_idx = trimmed.rfind(':')?;
    if colon_idx == 0 {
        return None;
    }
    let suffix = trimmed.get(colon_idx + 1..)?;
    if !LINE_RANGE_SUFFIX_RE
        .as_ref()
        .is_some_and(|r| r.is_match(suffix))
    {
        return None;
    }
    let prefix = trimmed.get(..colon_idx)?.trim();
    if prefix.is_empty() {
        None
    } else {
        Some(prefix.to_string())
    }
}

fn parse_array_or_json_string(raw: &Value, allow_bare_string: bool) -> Option<Vec<Value>> {
    if let Some(arr) = raw.as_array() {
        return Some(arr.clone());
    }
    if let Some(s) = raw.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.starts_with('[') {
            return serde_json::from_str::<Value>(trimmed)
                .ok()?
                .as_array()
                .cloned();
        }
        if allow_bare_string {
            return Some(vec![Value::String(trimmed.to_string())]);
        }
    }
    None
}

fn nearest_existing_dir_sync(target: &Path) -> Option<PathBuf> {
    let mut cur = resolve_path(&target.to_string_lossy(), None);
    for _ in 0..64 {
        if cur.is_dir() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
    None
}

fn common_ancestor_path(dirs: &[PathBuf]) -> Option<PathBuf> {
    let first = normalize_lexical(dirs.first()?);
    let mut common: Vec<std::ffi::OsString> = first
        .components()
        .map(|c| c.as_os_str().to_os_string())
        .collect();
    for dir in dirs.iter().skip(1) {
        let norm = normalize_lexical(dir);
        let comps: Vec<std::ffi::OsString> = norm
            .components()
            .map(|c| c.as_os_str().to_os_string())
            .collect();
        let mut shared = 0usize;
        while shared < common.len()
            && shared < comps.len()
            && common.get(shared) == comps.get(shared)
        {
            shared += 1;
        }
        common.truncate(shared);
    }
    if common.is_empty() {
        return None;
    }
    let mut out = PathBuf::new();
    for c in common {
        out.push(c);
    }
    Some(out)
}

fn infer_project_root_sync(
    target: &Path,
    env: Option<&HashMap<String, String>>,
) -> Option<PathBuf> {
    let start_dir = nearest_existing_dir_sync(target)?;
    if detect_non_workspace_cwd(env, &start_dir).is_some() {
        return None;
    }
    let mut cur = start_dir.clone();
    let mut nearest_manifest: Option<PathBuf> = None;
    for _ in 0..32 {
        if detect_non_workspace_cwd(env, &cur).is_some() {
            break;
        }
        if cur.join(".git").exists() {
            return Some(cur);
        }
        if nearest_manifest.is_none() && PROJECT_ROOT_MANIFESTS.iter().any(|m| cur.join(m).exists())
        {
            nearest_manifest = Some(cur.clone());
        }
        if !cur.pop() {
            break;
        }
    }
    Some(nearest_manifest.unwrap_or(start_dir))
}

#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn infer_cwd_from_all_absolute_tool_args(
    tool_name: &str,
    args: &Map<String, Value>,
    env: Option<&HashMap<String, String>>,
) -> Option<PathBuf> {
    let mut abs_targets: Vec<PathBuf> = Vec::new();
    let mut related_targets: Vec<PathBuf> = Vec::new();
    let push_target = |list: &mut Vec<PathBuf>, raw: Option<&Value>| -> bool {
        let Some(s) = raw.and_then(Value::as_str) else {
            return false;
        };
        if !is_explicit_absolute_or_home_path(s) {
            return false;
        }
        let Some(expanded) = expand_home_if_needed(s, env) else {
            return false;
        };
        list.push(expanded);
        true
    };

    match tool_name {
        "quick_outline" => {
            let raw = args
                .get("paths")
                .or_else(|| args.get("outlines"))
                .or_else(|| args.get("files"))?;
            let list = parse_array_or_json_string(raw, true)?;
            if list.is_empty() {
                return None;
            }
            for item in &list {
                if !push_target(&mut abs_targets, Some(item)) {
                    return None;
                }
            }
        }
        "read_slices" => {
            let outlines = match args.get("outlines") {
                Some(v) => parse_array_or_json_string(v, true)?,
                None => Vec::new(),
            };
            let slices = match args.get("slices") {
                Some(v) => parse_array_or_json_string(v, false)?,
                None => Vec::new(),
            };
            let line_ranges = match args.get("lineRanges") {
                Some(v) => parse_array_or_json_string(v, true)?,
                None => Vec::new(),
            };
            let symbols = match args.get("symbols") {
                Some(v) => parse_array_or_json_string(v, true)?,
                None => Vec::new(),
            };
            let pack_path = args
                .get("pack")
                .and_then(Value::as_object)
                .and_then(|obj| obj.get("path"));
            if outlines.is_empty()
                && slices.is_empty()
                && line_ranges.is_empty()
                && symbols.is_empty()
                && pack_path.is_none()
            {
                return None;
            }
            if let Some(pp) = pack_path
                && !push_target(&mut abs_targets, Some(pp))
            {
                return None;
            }
            for p in &outlines {
                if !push_target(&mut abs_targets, Some(p)) {
                    return None;
                }
            }
            for s in &slices {
                if let Some(st) = s.as_str() {
                    let sp = extract_line_range_spec_path(st)?;
                    if !push_target(&mut abs_targets, Some(&Value::String(sp))) {
                        return None;
                    }
                } else {
                    let obj = s.as_object()?;
                    if !push_target(&mut abs_targets, obj.get("path")) {
                        return None;
                    }
                }
            }
            for lr in &line_ranges {
                let sp = extract_line_range_spec_path(lr.as_str()?)?;
                if !push_target(&mut abs_targets, Some(&Value::String(sp))) {
                    return None;
                }
            }
            for sym in &symbols {
                if let Some(st) = sym.as_str() {
                    let split = split_symbol_shorthand_spec(st)?;
                    if !push_target(&mut abs_targets, Some(&Value::String(split.file_path))) {
                        return None;
                    }
                } else {
                    let obj = sym.as_object()?;
                    if !push_target(&mut abs_targets, obj.get("path")) {
                        return None;
                    }
                }
            }
        }
        "apply_edits" => {
            if let Some(v) = args.get("verify")
                && !v.is_null()
                && v.as_str().is_none_or(|s| !s.trim().is_empty())
            {
                let obj = v.as_object()?;
                if !push_target(&mut abs_targets, obj.get("cwd")) {
                    return None;
                }
            }
            let edits = parse_array_or_json_string(args.get("edits")?, false)?;
            if edits.is_empty() {
                return None;
            }
            for item in &edits {
                if !push_target(&mut abs_targets, item.as_object()?.get("path")) {
                    return None;
                }
            }
        }
        "batch_search" => {
            let queries = parse_array_or_json_string(args.get("queries")?, false)?;
            if queries.is_empty() {
                return None;
            }
            for q in &queries {
                let obj = q.as_object()?;
                let p = obj
                    .get("path")
                    .and_then(Value::as_str)
                    .map_or("", str::trim);
                let c = obj.get("cwd").and_then(Value::as_str).map_or("", str::trim);
                let eff = if p.is_empty() { c } else { p };
                if !eff.is_empty() {
                    if !push_target(&mut abs_targets, Some(&Value::String(eff.to_string()))) {
                        return None;
                    }
                } else if obj.get("type").and_then(Value::as_str) == Some("related") {
                    if !push_target(&mut related_targets, obj.get("pattern")) {
                        return None;
                    }
                } else {
                    return None;
                }
            }
        }
        "run_checks" => {
            let commands = parse_array_or_json_string(args.get("commands")?, false)?;
            if commands.is_empty() {
                return None;
            }
            for c in &commands {
                if !push_target(&mut abs_targets, c.as_object()?.get("cwd")) {
                    return None;
                }
            }
        }
        _ => return None,
    }

    if !related_targets.is_empty() {
        let mut inferred: Option<PathBuf> = None;
        for target in &related_targets {
            let root = infer_project_root_sync(target, env)?;
            if inferred.is_none() {
                inferred = Some(root);
            }
        }
        return inferred;
    }

    if abs_targets.is_empty() {
        return None;
    }

    if tool_name == "apply_edits" {
        let mut dirs = Vec::new();
        for t in &abs_targets {
            let d = nearest_existing_dir_sync(t)?;
            if detect_non_workspace_cwd(env, &d).is_some() {
                return None;
            }
            dirs.push(d);
        }
        let anc = common_ancestor_path(&dirs)?;
        if detect_non_workspace_cwd(env, &anc).is_none() {
            return Some(anc);
        }
        return None;
    }

    for t in &abs_targets {
        if let Some(d) = nearest_existing_dir_sync(t)
            && detect_non_workspace_cwd(env, &d).is_none()
        {
            return Some(d);
        }
    }
    None
}
