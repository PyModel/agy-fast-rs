use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant as StdInstant;

use indexmap::IndexMap;
use serde_json::Value;

use crate::utils::fs_utils::{
    is_likely_binary, read_regular_file_nofollow_bounded, relative_path, resolve_path,
    to_posix_path,
};
use crate::utils::utf16::{cmp_utf16, js_trim};

use super::{
    ANY_CALL_SPEC_RE, ANY_FROM_SPEC_RE, ANY_IMPORT_SIDE_RE, C_EXTS, C_INCLUDE_RE, EXT_CANDS,
    GO_IMPORT_BLOCK_RE, GO_PACKAGE_RE, GO_QUOTED_PATH_RE, GO_SINGLE_IMPORT_RE, IDX_CANDS,
    JS_TS_EXTS, MAX_AUX_CONFIG_BYTES, MAX_FILE_BYTES, MAX_GO_PACKAGE_PROBE_BYTES, PY_AS_RE,
    PY_FROM_ABS_RE, PY_FROM_REL_RE, PY_IDENT_RE, PY_IMPORT_ABS_RE, QUERY_HASH_RE, REL_AT_IMPORT_RE,
    RUST_MOD_DECL_RE, RUST_USE_STMT_RE, is_inside_dir, strip_comments_preserving_strings,
};

fn esm_alternatives(ext: &str) -> &'static [&'static str] {
    match ext {
        ".js" => &[".ts", ".tsx", ".mts", ".cts"],
        ".jsx" => &[".tsx", ".ts"],
        ".mjs" => &[".mts", ".ts"],
        ".cjs" => &[".cts", ".ts"],
        _ => &[],
    }
}

fn extension_candidates(base: &Path) -> Vec<PathBuf> {
    let base = base.to_path_buf();
    let mut cands = vec![base.clone()];
    let ext = base
        .extension()
        .and_then(|e| e.to_str())
        .map_or_else(String::new, |e| format!(".{}", e.to_ascii_lowercase()));
    let base_str = base.to_string_lossy();
    let alts = esm_alternatives(&ext);
    if !alts.is_empty() && base_str.len() >= ext.len() {
        let stem = &base_str[..base_str.len() - ext.len()];
        for alt in alts {
            cands.push(PathBuf::from(format!("{stem}{alt}")));
        }
    }
    if !EXT_CANDS.contains(&ext.as_str()) {
        for s in EXT_CANDS {
            cands.push(PathBuf::from(format!("{base_str}{s}")));
        }
    }
    for idx in IDX_CANDS {
        cands.push(base.join(idx));
    }
    cands
}

#[derive(Clone)]
pub(super) struct ImportWorkspace {
    pub(super) cwd: PathBuf,
    canon_cwd: PathBuf,
}

impl ImportWorkspace {
    pub(super) fn new(cwd: &Path) -> Self {
        let cwd = cwd.to_path_buf();
        let canon_cwd = std::fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
        Self { cwd, canon_cwd }
    }

    fn contained_existing(&self, cand: &Path) -> Option<PathBuf> {
        if !is_inside_dir(&self.cwd, cand) {
            return None;
        }
        let real = std::fs::canonicalize(cand).ok()?;
        if !is_inside_dir(&self.canon_cwd, &real) {
            return None;
        }
        Some(cand.to_path_buf())
    }

    pub(super) fn contained_dir(&self, dir: &Path) -> Option<PathBuf> {
        if !is_inside_dir(&self.cwd, dir) {
            return None;
        }
        let real = std::fs::canonicalize(dir).ok()?;
        if !is_inside_dir(&self.canon_cwd, &real) {
            return None;
        }
        std::fs::metadata(&real)
            .ok()?
            .is_dir()
            .then(|| dir.to_path_buf())
    }

    fn contained_regular_file(&self, cand: &Path) -> Option<PathBuf> {
        self.contained_existing(cand)?;
        std::fs::metadata(cand)
            .ok()?
            .is_file()
            .then(|| cand.to_path_buf())
    }
}

fn first_existing_inside(cands: Vec<PathBuf>, ws: &ImportWorkspace) -> Option<PathBuf> {
    cands.into_iter().find(|c| {
        ws.contained_existing(c).is_some() && std::fs::metadata(c).is_ok_and(|m| m.is_file())
    })
}

fn resolve_existing_candidate(base: &Path, ws: &ImportWorkspace) -> Option<PathBuf> {
    if !is_inside_dir(&ws.cwd, base) {
        return None;
    }
    first_existing_inside(extension_candidates(base), ws)
}

pub(super) fn resolve_local_import_sync(
    spec: &str,
    from_dir: &Path,
    ws: &ImportWorkspace,
) -> Option<PathBuf> {
    let trimmed = js_trim(spec);
    let cleaned = QUERY_HASH_RE.as_ref().map_or_else(
        || trimmed.to_string(),
        |re| re.replace(trimmed, "").into_owned(),
    );
    if cleaned.is_empty() {
        return None;
    }
    resolve_existing_candidate(&resolve_path(&cleaned, Some(from_dir)), ws)
}

/// Finds `name` in `start_dir` or its ancestors, stopping at the workspace root.
pub(super) fn find_ancestor_manifest(
    start_dir: &Path,
    ws: &ImportWorkspace,
    name: &str,
) -> Option<PathBuf> {
    let mut cur = Some(start_dir);
    while let Some(dir) = cur {
        let cand = dir.join(name);
        if ws.contained_existing(&cand).is_some() && cand.is_file() {
            return Some(cand);
        }
        if dir == ws.cwd || dir == ws.canon_cwd {
            break;
        }
        cur = dir.parent().filter(|p| is_inside_dir(&ws.cwd, p));
    }
    None
}

fn strip_jsonc_trailing_commas(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string: Option<char> = None;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if let Some(quote) = in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == quote {
                in_string = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_string = Some(ch);
            out.push(ch);
            continue;
        }
        if ch == ',' {
            let mut lookahead = chars.clone();
            loop {
                match lookahead.next() {
                    Some(c) if c.is_whitespace() => {}
                    Some('}' | ']') => break,
                    _ => {
                        out.push(',');
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn parse_jsonc_value(raw: &str) -> Option<Value> {
    let cleaned = strip_comments_preserving_strings(raw, false);
    let cleaned = strip_jsonc_trailing_commas(&cleaned);
    serde_json::from_str(&cleaned).ok()
}

struct TsAliasConfig {
    cfg_dir: PathBuf,
    base_url: Option<PathBuf>,
    paths: Vec<(String, Vec<String>)>,
}

fn load_ts_alias_config(from_dir: &Path, ws: &ImportWorkspace) -> Option<TsAliasConfig> {
    let cfg_path = find_ancestor_manifest(from_dir, ws, "tsconfig.json")
        .or_else(|| find_ancestor_manifest(from_dir, ws, "jsconfig.json"))?;
    ws.contained_existing(&cfg_path)?;
    let cfg_dir = cfg_path.parent()?.to_path_buf();
    let bytes = read_regular_file_nofollow_bounded(&cfg_path, MAX_AUX_CONFIG_BYTES, false).ok()?;
    let raw = String::from_utf8_lossy(&bytes);
    let value = parse_jsonc_value(&raw)?;
    let compiler = value.get("compilerOptions");
    let base_url = compiler
        .and_then(|c| c.get("baseUrl"))
        .and_then(Value::as_str)
        .map(|b| cfg_dir.join(b));
    let mut paths: Vec<(String, Vec<String>)> = Vec::new();
    if let Some(obj) = compiler
        .and_then(|c| c.get("paths"))
        .and_then(Value::as_object)
    {
        for (alias, subs_val) in obj {
            let subs: Vec<String> = subs_val
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            if !subs.is_empty() {
                paths.push((alias.clone(), subs));
            }
        }
    }
    Some(TsAliasConfig {
        cfg_dir,
        base_url,
        paths,
    })
}

/// Resolves a bare (non-relative) TS/JS specifier through a preloaded
/// `tsconfig.json`/`jsconfig.json` `compilerOptions.baseUrl` and `compilerOptions.paths`.
fn resolve_ts_alias_specifier(
    spec: &str,
    config: Option<&TsAliasConfig>,
    ws: &ImportWorkspace,
) -> Option<PathBuf> {
    if spec.starts_with('.') || spec.starts_with('/') {
        return None;
    }
    let config = config?;
    let root = config
        .base_url
        .clone()
        .unwrap_or_else(|| config.cfg_dir.clone());
    for (alias, subs) in &config.paths {
        if alias.contains('*') || alias != spec {
            continue;
        }
        for sub in subs {
            let mapped = sub.replace('*', "");
            if let Some(hit) = resolve_existing_candidate(&root.join(mapped), ws) {
                return Some(hit);
            }
        }
    }
    for (alias, subs) in &config.paths {
        let Some(star) = alias.find('*') else {
            continue;
        };
        let (pre, post_raw) = alias.split_at(star);
        let post = post_raw.get(1..).unwrap_or("");
        if !spec.starts_with(pre)
            || !spec.ends_with(post)
            || spec.len() < pre.len().saturating_add(post.len())
        {
            continue;
        }
        let middle = spec.get(pre.len()..spec.len() - post.len()).unwrap_or("");
        for sub in subs {
            let mapped = sub.replace('*', middle);
            if let Some(hit) = resolve_existing_candidate(&root.join(mapped), ws) {
                return Some(hit);
            }
        }
    }
    if let Some(base) = config.base_url.as_ref()
        && let Some(hit) = resolve_existing_candidate(&base.join(spec), ws)
    {
        return Some(hit);
    }
    None
}

/// Finds the nearest `go.mod` module root and module path.
fn find_go_module(start_dir: &Path, ws: &ImportWorkspace) -> Option<(PathBuf, String)> {
    let go_mod = find_ancestor_manifest(start_dir, ws, "go.mod")?;
    ws.contained_existing(&go_mod)?;
    let bytes = read_regular_file_nofollow_bounded(&go_mod, MAX_AUX_CONFIG_BYTES, false).ok()?;
    let raw = String::from_utf8_lossy(&bytes);
    let module = raw.lines().find_map(|line| {
        line.trim()
            .strip_prefix("module ")
            .map(|rest| rest.trim().trim_matches('"').to_string())
            .filter(|s| !s.is_empty())
    })?;
    Some((go_mod.parent()?.to_path_buf(), module))
}

fn go_files_in_dir(dir: &Path, deadline: StdInstant, complete: &mut bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in entries {
        if StdInstant::now() >= deadline {
            *complete = false;
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if entry.file_type().is_ok_and(|t| t.is_file()) {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("go"))
            {
                files.push(path);
            }
        }
    }
    files.sort_by_key(|p| to_posix_path(p));
    files
}

fn go_package_name(path: &Path, ws: &ImportWorkspace) -> Option<String> {
    ws.contained_existing(path)?;
    let bytes =
        crate::utils::fs_utils::read_regular_file_nofollow_prefix(path, MAX_GO_PACKAGE_PROBE_BYTES)
            .ok()?;
    let raw = String::from_utf8_lossy(&bytes);
    let caps = GO_PACKAGE_RE.as_ref()?.captures(&raw)?;
    Some(caps.get(1)?.as_str().to_string())
}

/// Resolves a Go import path against preloaded `go.mod` module metadata.
fn resolve_go_import(
    import_path: &str,
    module_info: Option<&(PathBuf, String)>,
    ws: &ImportWorkspace,
    deadline: StdInstant,
    complete: &mut bool,
) -> Vec<PathBuf> {
    if StdInstant::now() >= deadline {
        *complete = false;
        return Vec::new();
    }
    let Some((root, module)) = module_info else {
        return Vec::new();
    };
    let rel = if import_path == module {
        ""
    } else {
        let prefix = format!("{module}/");
        match import_path.strip_prefix(&prefix) {
            Some(rest) => rest,
            None => return Vec::new(),
        }
    };
    let dir = if rel.is_empty() {
        root.clone()
    } else {
        root.join(rel)
    };
    if StdInstant::now() >= deadline {
        *complete = false;
        return Vec::new();
    }
    let Some(dir) = ws.contained_dir(&dir) else {
        return Vec::new();
    };
    if StdInstant::now() >= deadline {
        *complete = false;
        return Vec::new();
    }
    go_files_in_dir(&dir, deadline, complete)
}

fn extract_go_import_paths(content: &str) -> Vec<String> {
    let mut paths = IndexMap::<String, ()>::new();
    if let Some(re) = GO_SINGLE_IMPORT_RE.as_ref() {
        for caps in re.captures_iter(content) {
            if let Some(m) = caps.get(1) {
                paths.insert(m.as_str().to_string(), ());
            }
        }
    }
    if let (Some(block_re), Some(path_re)) =
        (GO_IMPORT_BLOCK_RE.as_ref(), GO_QUOTED_PATH_RE.as_ref())
    {
        for block in block_re.captures_iter(content) {
            let Some(body) = block.get(1) else {
                continue;
            };
            for caps in path_re.captures_iter(body.as_str()) {
                if let Some(m) = caps.get(1) {
                    paths.insert(m.as_str().to_string(), ());
                }
            }
        }
    }
    paths.into_keys().collect()
}

/// Resolves a dotted Python module against the workspace root and common source layouts.
fn resolve_python_module(spec: &str, ws: &ImportWorkspace) -> Option<PathBuf> {
    let cleaned = js_trim(spec);
    if cleaned.is_empty() || cleaned.starts_with('.') {
        return None;
    }
    let rel = cleaned.replace('.', "/");
    for root in [
        ws.cwd.clone(),
        ws.cwd.join("src"),
        ws.cwd.join("lib"),
        ws.cwd.join("app"),
        ws.cwd.join("pkg"),
    ] {
        let base = root.join(&rel);
        for cand in [base.with_extension("py"), base.join("__init__.py")] {
            if ws.contained_regular_file(&cand).is_some() {
                return Some(cand);
            }
        }
    }
    None
}

fn extract_python_absolute_modules(content: &str) -> Vec<String> {
    let mut mods = IndexMap::<String, ()>::new();
    if let Some(re) = PY_FROM_ABS_RE.as_ref() {
        for caps in re.captures_iter(content) {
            if let Some(m) = caps.get(1) {
                mods.insert(m.as_str().to_string(), ());
            }
        }
    }
    if let Some(re) = PY_IMPORT_ABS_RE.as_ref() {
        for caps in re.captures_iter(content) {
            let Some(list) = caps.get(1) else {
                continue;
            };
            for part in list.as_str().split(',') {
                let first = PY_AS_RE
                    .as_ref()
                    .and_then(|as_re| as_re.split(js_trim(part)).next())
                    .unwrap_or("");
                let id = js_trim(first);
                if id.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
                    mods.insert(id.to_string(), ());
                }
            }
        }
    }
    mods.into_keys().collect()
}

fn rust_module_dir(target_abs: &Path) -> PathBuf {
    let parent = target_abs.parent().unwrap_or_else(|| Path::new("."));
    let stem = target_abs
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if matches!(stem, "lib" | "main" | "mod") {
        parent.to_path_buf()
    } else {
        parent.join(stem)
    }
}

fn rust_crate_src_root(target_abs: &Path, ws: &ImportWorkspace) -> Option<PathBuf> {
    let mut cur = target_abs.parent();
    while let Some(dir) = cur {
        if !is_inside_dir(&ws.cwd, dir) && !is_inside_dir(&ws.canon_cwd, dir) {
            break;
        }
        if dir.join("Cargo.toml").is_file() {
            ws.contained_dir(dir)?;
            let src = dir.join("src");
            if src.is_dir() {
                return ws.contained_dir(&src);
            }
            return ws.contained_dir(dir);
        }
        cur = dir.parent();
    }
    None
}

fn resolve_rust_mod_decl(target_abs: &Path, name: &str, ws: &ImportWorkspace) -> Option<PathBuf> {
    let dir = rust_module_dir(target_abs);
    [
        dir.join(format!("{name}.rs")),
        dir.join(name).join("mod.rs"),
    ]
    .into_iter()
    .find(|c| ws.contained_existing(c).is_some() && c.is_file())
}

fn split_top_level_rust_use_items(inner: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in inner.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                let item = js_trim(inner.get(start..idx).unwrap_or(""));
                if !item.is_empty() {
                    items.push(item.to_string());
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = js_trim(inner.get(start..).unwrap_or(""));
    if !tail.is_empty() {
        items.push(tail.to_string());
    }
    items
}

fn expand_rust_use_branches(stmt: &str) -> Vec<String> {
    fn expand_use(prefix: &str, stmt: &str, out: &mut Vec<String>, depth: usize) {
        let trimmed = js_trim(stmt);
        if trimmed.is_empty() {
            return;
        }
        if depth > 8 {
            out.push(if prefix.is_empty() {
                trimmed.to_string()
            } else {
                format!("{prefix}::{trimmed}")
            });
            return;
        }
        if let Some(open) = trimmed.find('{') {
            let head = js_trim(trimmed.get(..open).unwrap_or(""));
            let head = head.strip_suffix("::").unwrap_or(head);
            let combined_prefix = match (prefix.is_empty(), head.is_empty()) {
                (true, true) => String::new(),
                (true, false) => head.to_string(),
                (false, true) => prefix.to_string(),
                (false, false) => format!("{prefix}::{head}"),
            };
            let close = trimmed.rfind('}').unwrap_or(trimmed.len());
            let inner = trimmed.get(open + 1..close).unwrap_or("");
            for item in split_top_level_rust_use_items(inner) {
                expand_use(&combined_prefix, &item, out, depth + 1);
            }
            return;
        }
        let base = js_trim(trimmed.split(" as ").next().unwrap_or(trimmed));
        if base.is_empty() {
            return;
        }
        if base == "self" {
            if !prefix.is_empty() {
                out.push(prefix.to_string());
            }
            return;
        }
        if prefix.is_empty() {
            out.push(base.to_string());
        } else if let Some(rest) = base.strip_prefix("self::") {
            out.push(format!("{prefix}::{rest}"));
        } else {
            out.push(format!("{prefix}::{base}"));
        }
    }
    let mut out = Vec::new();
    expand_use("", stmt, &mut out, 0);
    if out.is_empty() {
        out.push(stmt.to_string());
    }
    out
}

fn resolve_rust_use_stmt(target_abs: &Path, stmt: &str, ws: &ImportWorkspace) -> Vec<PathBuf> {
    let head = stmt.split('{').next().unwrap_or(stmt);
    let head = head.split(" as ").next().unwrap_or(head);
    let segs: Vec<&str> = head
        .split("::")
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .collect();
    let Some(first) = segs.first().copied() else {
        return Vec::new();
    };
    let (mut base, rest) = match first {
        "crate" => match rust_crate_src_root(target_abs, ws) {
            Some(root) => (root, segs.get(1..).unwrap_or(&[])),
            None => return Vec::new(),
        },
        "self" => (rust_module_dir(target_abs), segs.get(1..).unwrap_or(&[])),
        "super" => match rust_module_dir(target_abs).parent() {
            Some(parent) => (parent.to_path_buf(), segs.get(1..).unwrap_or(&[])),
            None => return Vec::new(),
        },
        _ => match rust_crate_src_root(target_abs, ws) {
            Some(root) => (root, segs.as_slice()),
            None => return Vec::new(),
        },
    };
    let mut found = Vec::new();
    for seg in rest {
        if !is_inside_dir(&ws.cwd, &base) && !is_inside_dir(&ws.canon_cwd, &base) {
            break;
        }
        let hit = [
            base.join(format!("{seg}.rs")),
            base.join(seg).join("mod.rs"),
        ]
        .into_iter()
        .find(|c| ws.contained_existing(c).is_some() && c.is_file());
        if let Some(file) = hit {
            found.push(file);
        }
        base = base.join(seg);
    }
    found
}

pub(super) fn extract_relative_specifiers(content: &str, ext: &str) -> Vec<String> {
    let mut specs = IndexMap::<String, ()>::new();
    if ext == ".py" || ext == ".pyi" {
        if let Some(re) = PY_FROM_REL_RE.as_ref() {
            for caps in re.captures_iter(content) {
                let dots = caps.get(1).map_or("", |m| m.as_str());
                let module = caps.get(2).map_or("", |m| m.as_str());
                let imports = caps.get(3).map_or("", |m| m.as_str());
                let pfx = if dots.len() == 1 {
                    ".".to_string()
                } else {
                    vec![".."; dots.len() - 1].join("/")
                };
                if module.is_empty() {
                    let cleaned = imports.replace(['(', ')'], "");
                    for part in cleaned.split(',') {
                        let first = PY_AS_RE
                            .as_ref()
                            .and_then(|as_re| as_re.split(js_trim(part)).next())
                            .unwrap_or("");
                        let id = js_trim(first);
                        if !id.is_empty() && PY_IDENT_RE.as_ref().is_some_and(|ir| ir.is_match(id))
                        {
                            specs.insert(format!("{pfx}/{id}"), ());
                        }
                    }
                } else {
                    specs.insert(format!("{pfx}/{}", module.replace('.', "/")), ());
                }
            }
        }
        return specs.into_keys().collect();
    }

    let clean = strip_comments_preserving_strings(content, JS_TS_EXTS.contains(&ext));
    for re in [
        &*ANY_FROM_SPEC_RE,
        &*ANY_IMPORT_SIDE_RE,
        &*ANY_CALL_SPEC_RE,
        &*REL_AT_IMPORT_RE,
    ]
    .into_iter()
    .flatten()
    {
        for caps in re.captures_iter(&clean) {
            if let Some(m) = caps.get(1) {
                specs.insert(m.as_str().to_string(), ());
            }
        }
    }
    if C_EXTS.contains(&ext)
        && let Some(re) = C_INCLUDE_RE.as_ref()
    {
        for caps in re.captures_iter(&clean) {
            if let Some(m) = caps.get(1) {
                let s = m.as_str();
                if s.starts_with('.') {
                    specs.insert(s.to_string(), ());
                } else {
                    specs.insert(format!("./{s}"), ());
                }
            }
        }
    }
    specs.into_keys().collect()
}

fn extract_any_module_specifiers(content: &str) -> Vec<String> {
    let clean = strip_comments_preserving_strings(content, true);
    let mut specs = IndexMap::<String, ()>::new();
    for re in [&*ANY_FROM_SPEC_RE, &*ANY_IMPORT_SIDE_RE, &*ANY_CALL_SPEC_RE]
        .into_iter()
        .flatten()
    {
        for caps in re.captures_iter(&clean) {
            if let Some(m) = caps.get(1) {
                specs.insert(m.as_str().to_string(), ());
            }
        }
    }
    specs.into_keys().collect()
}

/// Why an import list can lack entries.
pub(super) const SCAN_BUDGET_GAP: &str = "scan budget reached";

pub(super) fn find_local_imports_sync(
    target_abs: &Path,
    cwd: &Path,
    deadline: StdInstant,
) -> (Vec<String>, Option<&'static str>) {
    let ws = ImportWorkspace::new(cwd);
    let mut complete = true;
    if StdInstant::now() >= deadline {
        return (Vec::new(), Some(SCAN_BUDGET_GAP));
    }
    let Some(canon_target) = std::fs::canonicalize(target_abs)
        .ok()
        .filter(|p| is_inside_dir(&ws.canon_cwd, p))
    else {
        return (Vec::new(), None);
    };
    let buf = match read_regular_file_nofollow_bounded(&canon_target, MAX_FILE_BYTES, false) {
        Ok(buf) => buf,
        Err(err) if err.kind() == std::io::ErrorKind::FileTooLarge => {
            return (Vec::new(), Some("the file is too large"));
        }
        Err(_) => return (Vec::new(), Some("the file cannot be read")),
    };
    if is_likely_binary(&buf) {
        return (Vec::new(), None);
    }
    let content = String::from_utf8_lossy(&buf);
    let ext = target_abs
        .extension()
        .and_then(|e| e.to_str())
        .map_or_else(String::new, |e| format!(".{}", e.to_ascii_lowercase()));
    let is_js_ts = JS_TS_EXTS.contains(&ext.as_str());
    let specs = if is_js_ts {
        extract_any_module_specifiers(&content)
    } else {
        extract_relative_specifiers(&content, &ext)
    };
    let from_dir = target_abs.parent().unwrap_or(&ws.cwd);
    let mut resolved = HashSet::new();
    for s in &specs {
        if StdInstant::now() >= deadline {
            complete = false;
            break;
        }
        if is_js_ts && !s.starts_with('.') {
            continue;
        }
        if let Some(p) = resolve_local_import_sync(s, from_dir, &ws)
            && p != target_abs
        {
            resolved.insert(to_posix_path(&relative_path(&ws.cwd, &p)));
        }
    }

    let mut extra: Vec<PathBuf> = Vec::new();
    match ext.as_str() {
        ".ts" | ".tsx" | ".mts" | ".cts" | ".js" | ".jsx" | ".mjs" | ".cjs" => {
            let ts_config = if StdInstant::now() < deadline {
                load_ts_alias_config(from_dir, &ws)
            } else {
                complete = false;
                None
            };
            for s in &specs {
                if StdInstant::now() >= deadline {
                    complete = false;
                    break;
                }
                if s.starts_with('.') || s.starts_with('/') {
                    continue;
                }
                if let Some(p) = resolve_ts_alias_specifier(s, ts_config.as_ref(), &ws) {
                    extra.push(p);
                }
            }
        }
        ".go" => {
            let go_module = if StdInstant::now() < deadline {
                find_go_module(from_dir, &ws)
            } else {
                complete = false;
                None
            };
            for import_path in extract_go_import_paths(&content) {
                if StdInstant::now() >= deadline {
                    complete = false;
                    break;
                }
                extra.extend(resolve_go_import(
                    &import_path,
                    go_module.as_ref(),
                    &ws,
                    deadline,
                    &mut complete,
                ));
            }
            if let Some(dir) = target_abs.parent() {
                if StdInstant::now() >= deadline {
                    complete = false;
                } else if ws.contained_dir(dir).is_some()
                    && let Some(pkg) = go_package_name(target_abs, &ws)
                {
                    let files = go_files_in_dir(dir, deadline, &mut complete);
                    for f in files {
                        if StdInstant::now() >= deadline {
                            complete = false;
                            break;
                        }
                        if f != target_abs
                            && go_package_name(&f, &ws).as_deref() == Some(pkg.as_str())
                        {
                            extra.push(f);
                        }
                    }
                }
            }
        }
        ".py" | ".pyi" => {
            for module in extract_python_absolute_modules(&content) {
                if StdInstant::now() >= deadline {
                    complete = false;
                    break;
                }
                if let Some(p) = resolve_python_module(&module, &ws) {
                    extra.push(p);
                }
            }
        }
        ".rs" => {
            if let Some(re) = RUST_MOD_DECL_RE.as_ref() {
                for caps in re.captures_iter(&content) {
                    if StdInstant::now() >= deadline {
                        complete = false;
                        break;
                    }
                    if let Some(name) = caps.get(1)
                        && let Some(p) = resolve_rust_mod_decl(target_abs, name.as_str(), &ws)
                    {
                        extra.push(p);
                    }
                }
            }
            if let Some(re) = RUST_USE_STMT_RE.as_ref() {
                for caps in re.captures_iter(&content) {
                    if StdInstant::now() >= deadline {
                        complete = false;
                        break;
                    }
                    if let Some(stmt) = caps.get(1) {
                        for branch in expand_rust_use_branches(stmt.as_str()) {
                            if StdInstant::now() >= deadline {
                                complete = false;
                                break;
                            }
                            extra.extend(resolve_rust_use_stmt(target_abs, &branch, &ws));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    for p in extra {
        if p != target_abs {
            resolved.insert(to_posix_path(&relative_path(&ws.cwd, &p)));
        }
    }

    let mut list: Vec<String> = resolved.into_iter().collect();
    list.sort_by(|a, b| cmp_utf16(a, b));
    (list, (!complete).then_some(SCAN_BUDGET_GAP))
}
