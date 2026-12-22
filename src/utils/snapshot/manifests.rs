use super::{
    DirEntryInfo, GO_MOD_RE, GitignoreRule, HashMap, HashSet, IndexSet, MAKEFILE_TARGET_RE,
    MANIFEST_SKIP_SUBDIRS_LOWER, MAX_ENV_ANCHOR_CHARS, MAX_WORKSPACE_ANCHOR_BYTES, Map,
    PKG_SCOPE_RE, POM_ARTIFACT_RE, POM_PARENT_RE, PYPROJECT_PYTEST_DEP_RE, PYPROJECT_PYTEST_EQ_RE,
    Path, RaceOutcome, SCRIPT_PRIORITY, SIMPLE_WS_GLOB_RE, SNAPSHOT_CONFIG_MAX_BYTES,
    SNAPSHOT_MANIFEST_MAX_BYTES, SubdirCache, Value, WORD_BUN_RE, WORD_JEST_RE, WORD_MOCHA_RE,
    WORD_NODE_TEST_EXPLICIT_RE, WORD_PYTEST_RE, WORD_SCRIPTS_TEST_RE, WORD_VITEST_RE,
    is_gitignored, is_regular_workspace_file, is_strictly_inside_dir, join_with_count,
    parse_gitignore_rules, parse_pnpm_workspace_packages, parse_snapshot_jsonc, race_with_deadline,
    read_bounded_text_file, resolve_path, sanitize_workspace_pattern, should_skip_snapshot_entry,
    slice_safe_chars, utf16_len,
};

// --- Manifest, Env, Workspaces & Paths ---

const MAX_PROJECT_HINTS: usize = 6;
const MAX_MAKEFILE_TARGETS: usize = 128;

#[derive(Default)]
pub(super) struct RootManifestMeta {
    pkg_type: Option<&'static str>,
    pkg_test_runner: Option<&'static str>,
    pkg_workspaces: Vec<String>,
    ts_path_keys: Vec<String>,
    ts_path_total: usize,
    pyproject_has_pytest: bool,
}

/// One manifest line of the `Project:` section. `names` are its scripts or targets, best first.
pub(super) struct ManifestHint {
    label: String,
    names: Vec<String>,
}

impl From<String> for ManifestHint {
    fn from(label: String) -> Self {
        Self {
            label,
            names: Vec::new(),
        }
    }
}

impl ManifestHint {
    fn render(&self, max_names: usize) -> String {
        if max_names == 0 || self.names.is_empty() {
            self.label.clone()
        } else {
            format!(
                "{}: {}",
                self.label,
                join_with_count(&self.names, max_names)
            )
        }
    }
}

/// Renders the `Project:` line in as much detail as `budget` bytes allow.
pub(super) fn fit_project(hints: &[ManifestHint], budget: usize) -> Option<String> {
    if hints.is_empty() {
        return None;
    }
    let detail = [8, 5, 3, 0].map(|max_names| (hints.len(), max_names));
    let fewer = (1..hints.len()).rev().map(|max_hints| (max_hints, 0));
    detail
        .into_iter()
        .chain(fewer)
        .map(|(max_hints, max_names)| {
            let shown: Vec<String> = hints
                .iter()
                .take(max_hints)
                .map(|hint| hint.render(max_names))
                .collect();
            let hidden = hints.len() - shown.len();
            let more = if hidden > 0 {
                format!("; +{hidden}")
            } else {
                String::new()
            };
            format!("Project: {}{more}", shown.join("; "))
        })
        .find(|line| line.len() <= budget)
}

/// Moves the scripts that an agent runs most to the front and keeps the order of the others.
fn prioritize_scripts(mut names: Vec<String>) -> Vec<String> {
    names.sort_by_key(|name| {
        SCRIPT_PRIORITY
            .iter()
            .position(|known| known == name)
            .unwrap_or(SCRIPT_PRIORITY.len())
    });
    names
}

struct SubprojectEnvCue {
    name: String,
    managers: Vec<&'static str>,
    test_runners: Vec<&'static str>,
    pkg_type: Option<&'static str>,
}

fn detect_pkg_test_runner(pkg: &Map<String, Value>) -> Option<&'static str> {
    if let Some(test_cmd) = pkg
        .get("scripts")
        .and_then(Value::as_object)
        .and_then(|s| s.get("test"))
        .and_then(Value::as_str)
    {
        if WORD_VITEST_RE
            .as_ref()
            .is_some_and(|r| r.is_match(test_cmd))
        {
            return Some("vitest");
        }
        if WORD_JEST_RE.as_ref().is_some_and(|r| r.is_match(test_cmd)) {
            return Some("jest");
        }
        if WORD_MOCHA_RE.as_ref().is_some_and(|r| r.is_match(test_cmd)) {
            return Some("mocha");
        }
        if WORD_NODE_TEST_EXPLICIT_RE
            .as_ref()
            .is_some_and(|r| r.is_match(test_cmd))
        {
            return Some("node:test");
        }
        if WORD_BUN_RE.as_ref().is_some_and(|r| r.is_match(test_cmd)) {
            return Some("bun");
        }
        if WORD_SCRIPTS_TEST_RE
            .as_ref()
            .is_some_and(|r| r.is_match(test_cmd))
        {
            return Some("node:test");
        }
        if WORD_PYTEST_RE
            .as_ref()
            .is_some_and(|r| r.is_match(test_cmd))
        {
            return Some("pytest");
        }
    }
    let has_dep = |name: &str| -> bool {
        ["devDependencies", "dependencies"].iter().any(|bag| {
            pkg.get(*bag)
                .and_then(Value::as_object)
                .is_some_and(|obj| obj.contains_key(name))
        })
    };
    if has_dep("vitest") {
        Some("vitest")
    } else if has_dep("jest") {
        Some("jest")
    } else if has_dep("mocha") {
        Some("mocha")
    } else {
        None
    }
}

fn detect_package_managers(known_files: Option<&HashSet<String>>) -> Vec<&'static str> {
    let Some(files) = known_files else {
        return Vec::new();
    };
    let mut managers = Vec::new();
    if files.contains("pnpm-lock.yaml") {
        managers.push("pnpm");
    } else if files.contains("bun.lockb") || files.contains("bun.lock") {
        managers.push("bun");
    } else if files.contains("yarn.lock") {
        managers.push("yarn");
    } else if files.contains("package-lock.json") {
        managers.push("npm");
    }
    if files.contains("uv.lock") {
        managers.push("uv");
    } else if files.contains("poetry.lock") {
        managers.push("poetry");
    }
    managers
}

fn detect_test_runners_from_files(
    known_files: Option<&HashSet<String>>,
    meta: &RootManifestMeta,
) -> Vec<&'static str> {
    let mut runners: Vec<&'static str> = Vec::new();
    let mut add = |r: &'static str| {
        if !runners.contains(&r) {
            runners.push(r);
        }
    };
    if let Some(r) = meta.pkg_test_runner {
        add(r);
    }
    if let Some(files) = known_files {
        if [
            "vitest.config.ts",
            "vitest.config.mts",
            "vitest.config.js",
            "vitest.config.mjs",
        ]
        .iter()
        .any(|f| files.contains(*f))
        {
            add("vitest");
        }
        if [
            "jest.config.ts",
            "jest.config.js",
            "jest.config.mjs",
            "jest.config.cjs",
        ]
        .iter()
        .any(|f| files.contains(*f))
        {
            add("jest");
        }
        if files.contains("pytest.ini") {
            add("pytest");
        }
    }
    if meta.pyproject_has_pytest {
        add("pytest");
    }
    if runners.is_empty() && known_files.is_some_and(|files| files.contains("bunfig.toml")) {
        runners.push("bun");
    }
    runners
}

fn format_env_anchor(
    root_known_files: Option<&HashSet<String>>,
    root_meta: &RootManifestMeta,
    sub_cues: &[SubprojectEnvCue],
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let managers = detect_package_managers(root_known_files);
    if !managers.is_empty() {
        parts.push(managers.join(", "));
    }
    if let Some(pt) = root_meta.pkg_type {
        parts.push(pt.to_owned());
    }
    let test_runners = detect_test_runners_from_files(root_known_files, root_meta);
    if !test_runners.is_empty() {
        parts.push(format!("test: {}", test_runners.join(", ")));
    }

    let mut sub_parts: Vec<String> = Vec::new();
    if managers.is_empty() || test_runners.is_empty() {
        for cue in sub_cues {
            let mut tokens: Vec<&str> = Vec::new();
            for &m in &cue.managers {
                if !tokens.contains(&m) {
                    tokens.push(m);
                }
            }
            for &t in &cue.test_runners {
                if !tokens.contains(&t) {
                    tokens.push(t);
                }
            }
            if tokens.is_empty()
                && let Some(pt) = cue.pkg_type
            {
                tokens.push(pt);
            }
            if !tokens.is_empty() {
                let shown: Vec<&str> = tokens.into_iter().take(2).collect();
                sub_parts.push(format!("{}({})", cue.name, shown.join(", ")));
            }
            if sub_parts.len() >= 3 {
                break;
            }
        }
    }

    if parts.is_empty() && sub_parts.is_empty() {
        return None;
    }

    let mut line = "Env: ".to_owned();
    let mut count = 0usize;
    let mut try_append = |seg: &str| -> bool {
        let candidate = if count == 0 {
            format!("{line}{seg}")
        } else {
            format!("{line} | {seg}")
        };
        if utf16_len(&candidate) <= MAX_ENV_ANCHOR_CHARS {
            line = candidate;
            count += 1;
            true
        } else {
            false
        }
    };

    for p in &parts {
        let _ = try_append(p);
    }
    for sp in &sub_parts {
        let _ = try_append(sp);
    }
    if count > 0 {
        Some(slice_safe_chars(&line, MAX_ENV_ANCHOR_CHARS).to_owned())
    } else {
        None
    }
}

fn has_pyproject_tool(raw: &str, tool: &str) -> bool {
    let needle = format!("tool.{tool}");
    raw.lines().any(|line| {
        let t = line.trim_start();
        let Some(rest) = t.strip_prefix('[') else {
            return false;
        };
        let rest = rest.strip_prefix('[').unwrap_or(rest);
        let Some(after) = rest.strip_prefix(&needle) else {
            return false;
        };
        after.starts_with(']') || after.starts_with('.') || after.starts_with(char::is_whitespace)
    })
}

fn cargo_manifest_meta(raw: &str) -> (Option<String>, bool) {
    let mut section = "";
    let mut pkg_name: Option<String> = None;
    let mut is_ws = false;
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some(rest) = t.strip_prefix('[') {
            section = if rest.starts_with('[') {
                ""
            } else {
                rest.split(']').next().unwrap_or("").trim()
            };
            if section == "workspace" {
                is_ws = true;
            }
            continue;
        }
        if section == "package"
            && pkg_name.is_none()
            && let Some((k, v)) = t.split_once('=')
            && k.trim() == "name"
        {
            let val = v.split('#').next().unwrap_or("").trim();
            let unquoted = val
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| val.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(name) = unquoted {
                pkg_name = Some(name.to_owned());
            }
        }
    }
    (pkg_name, is_ws)
}

pub(super) async fn detect_manifests_in_dir(
    workspace_canon: &Path,
    dir_path: &Path,
    prefix: &str,
    known_files: Option<&HashSet<String>>,
    deadline: tokio::time::Instant,
) -> (Vec<ManifestHint>, RootManifestMeta) {
    let mut hints = Vec::new();
    let mut meta = RootManifestMeta::default();
    let mut pkg_json_ws: Vec<String> = Vec::new();
    let mut pnpm_ws: Vec<String> = Vec::new();
    let has_file = |name: &str| -> bool { known_files.is_none_or(|s| s.contains(name)) };

    if has_file("package.json")
        && let Some(raw) = read_bounded_text_file(
            workspace_canon,
            &dir_path.join("package.json"),
            deadline,
            SNAPSHOT_MANIFEST_MAX_BYTES,
        )
        .await
        && let Ok(Value::Object(pkg)) =
            serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
    {
        let pkg_name = pkg
            .get("name")
            .and_then(Value::as_str)
            .map_or("", str::trim);
        let all_scripts: Vec<String> = pkg
            .get("scripts")
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        let label = if pkg_name.is_empty() {
            format!("{prefix}package.json")
        } else {
            format!("{prefix}package.json ({pkg_name})")
        };
        hints.push(ManifestHint {
            label,
            names: prioritize_scripts(all_scripts),
        });
        match pkg.get("type").and_then(Value::as_str) {
            Some("module") => meta.pkg_type = Some("ESM"),
            Some("commonjs") => meta.pkg_type = Some("CJS"),
            _ => {}
        }
        meta.pkg_test_runner = detect_pkg_test_runner(&pkg);
        if prefix.is_empty()
            && let Some(ws) = pkg.get("workspaces")
        {
            let arr = ws.as_array().or_else(|| {
                ws.as_object()
                    .and_then(|o| o.get("packages"))
                    .and_then(Value::as_array)
            });
            if let Some(items) = arr {
                pkg_json_ws = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect();
            }
        }
    }

    if prefix.is_empty() {
        for name in ["Makefile", "makefile"] {
            if !has_file(name) {
                continue;
            }
            if let Some(raw) = read_bounded_text_file(
                workspace_canon,
                &dir_path.join(name),
                deadline,
                SNAPSHOT_MANIFEST_MAX_BYTES,
            )
            .await
            {
                let mut targets: Vec<String> = Vec::new();
                for line in raw.lines() {
                    if let Some(caps) = MAKEFILE_TARGET_RE.as_ref().and_then(|r| r.captures(line))
                        && let (Some(full), Some(name_m)) = (caps.get(0), caps.get(1))
                    {
                        if line.as_bytes().get(full.end()) == Some(&b'=') {
                            continue;
                        }
                        let t = name_m.as_str();
                        if !t.starts_with('.') && !targets.iter().any(|x| x == t) {
                            targets.push(t.to_owned());
                            if targets.len() >= MAX_MAKEFILE_TARGETS {
                                break;
                            }
                        }
                    }
                }
                hints.push(ManifestHint {
                    label: name.to_owned(),
                    names: prioritize_scripts(targets),
                });
                break;
            }
        }
    }

    if has_file("pom.xml")
        && let Some(raw) = read_bounded_text_file(
            workspace_canon,
            &dir_path.join("pom.xml"),
            deadline,
            SNAPSHOT_MANIFEST_MAX_BYTES,
        )
        .await
    {
        let stripped = POM_PARENT_RE
            .as_ref()
            .map_or(std::borrow::Cow::Borrowed(raw.as_str()), |r| {
                r.replace(&raw, "")
            });
        if let Some(m) = POM_ARTIFACT_RE
            .as_ref()
            .and_then(|r| r.captures(&stripped))
            .and_then(|c| c.get(1))
        {
            hints.push(format!("{prefix}pom.xml ({}, maven)", m.as_str()).into());
        } else {
            hints.push(format!("{prefix}pom.xml (maven)").into());
        }
    }

    for name in ["build.gradle.kts", "build.gradle"] {
        if has_file(name)
            && is_regular_workspace_file(workspace_canon, &dir_path.join(name), deadline).await
        {
            hints.push(format!("{prefix}{name} (gradle)").into());
            break;
        }
    }

    if has_file("pyproject.toml")
        && let Some(raw) = read_bounded_text_file(
            workspace_canon,
            &dir_path.join("pyproject.toml"),
            deadline,
            SNAPSHOT_MANIFEST_MAX_BYTES,
        )
        .await
    {
        let tools: Vec<&str> = ["pytest", "ruff", "mypy", "poetry", "uv"]
            .into_iter()
            .filter(|t| has_pyproject_tool(&raw, t))
            .collect();
        if tools.contains(&"pytest")
            || PYPROJECT_PYTEST_EQ_RE
                .as_ref()
                .is_some_and(|r| r.is_match(&raw))
            || PYPROJECT_PYTEST_DEP_RE
                .as_ref()
                .is_some_and(|r| r.is_match(&raw))
        {
            meta.pyproject_has_pytest = true;
        }
        if tools.is_empty() {
            hints.push(format!("{prefix}pyproject.toml").into());
        } else {
            hints.push(format!("{prefix}pyproject.toml ({})", tools.join(", ")).into());
        }
    }

    if has_file("Cargo.toml")
        && let Some(raw) = read_bounded_text_file(
            workspace_canon,
            &dir_path.join("Cargo.toml"),
            deadline,
            SNAPSHOT_MANIFEST_MAX_BYTES,
        )
        .await
    {
        let (pkg_name, is_ws) = cargo_manifest_meta(&raw);
        let hint = match (pkg_name.as_deref(), is_ws) {
            (Some(name), true) => format!("{prefix}Cargo.toml ({name}, workspace)"),
            (None, true) => format!("{prefix}Cargo.toml (workspace)"),
            (Some(name), false) => format!("{prefix}Cargo.toml ({name})"),
            (None, false) => format!("{prefix}Cargo.toml"),
        };
        hints.push(hint.into());
    }

    if prefix.is_empty() {
        for name in [
            "go.work",
            ".golangci.yml",
            ".golangci.yaml",
            "rust-toolchain.toml",
            "ruff.toml",
            ".ruff.toml",
            "pyrightconfig.json",
            "biome.json",
            "biome.jsonc",
            "turbo.json",
            "nx.json",
            "justfile",
            "Justfile",
        ] {
            if has_file(name) {
                hints.push(format!("{prefix}{name}").into());
            }
        }
        if known_files.is_some_and(|s| {
            s.iter().any(|n| {
                n.starts_with("playwright.config.")
                    || n.starts_with("vitest.config.")
                    || n.starts_with("jest.config.")
            })
        }) {
            hints.push(format!("{prefix}test-runner config").into());
        }
        if dir_path.join(".venv").is_dir() {
            hints.push(format!("{prefix}.venv").into());
        }
    }

    if has_file("go.mod")
        && let Some(raw) = read_bounded_text_file(
            workspace_canon,
            &dir_path.join("go.mod"),
            deadline,
            SNAPSHOT_MANIFEST_MAX_BYTES,
        )
        .await
    {
        if let Some(m) = GO_MOD_RE
            .as_ref()
            .and_then(|r| r.captures(&raw))
            .and_then(|c| c.get(1))
        {
            hints.push(format!("{prefix}go.mod ({})", m.as_str()).into());
        } else {
            hints.push(format!("{prefix}go.mod").into());
        }
    }

    if prefix.is_empty()
        && has_file("pnpm-workspace.yaml")
        && let Some(raw) = read_bounded_text_file(
            workspace_canon,
            &dir_path.join("pnpm-workspace.yaml"),
            deadline,
            SNAPSHOT_CONFIG_MAX_BYTES,
        )
        .await
    {
        pnpm_ws = parse_pnpm_workspace_packages(&raw);
    }

    if prefix.is_empty() {
        for cfg_name in ["tsconfig.json", "tsconfig.base.json", "jsconfig.json"] {
            if !has_file(cfg_name) {
                continue;
            }
            if let Some(raw) = read_bounded_text_file(
                workspace_canon,
                &dir_path.join(cfg_name),
                deadline,
                SNAPSHOT_CONFIG_MAX_BYTES,
            )
            .await
                && let Some(parsed) = parse_snapshot_jsonc(&raw)
                && let Some(paths) = parsed
                    .get("compilerOptions")
                    .and_then(Value::as_object)
                    .and_then(|co| co.get("paths"))
                    .and_then(Value::as_object)
            {
                let all_keys: Vec<String> = paths
                    .keys()
                    .map(|k| k.trim().to_owned())
                    .filter(|k| !k.is_empty())
                    .collect();
                if !all_keys.is_empty() {
                    meta.ts_path_total = all_keys.len();
                    meta.ts_path_keys = all_keys.into_iter().take(6).collect();
                    break;
                }
            }
        }
    }

    let mut combined: IndexSet<String> = IndexSet::new();
    combined.extend(pkg_json_ws);
    combined.extend(pnpm_ws);
    meta.pkg_workspaces = combined.into_iter().collect();

    (hints, meta)
}

fn fit_paths_segment(
    ts_paths: &[String],
    ts_path_total: usize,
    max_bytes: usize,
) -> Option<String> {
    if ts_paths.is_empty() || max_bytes == 0 {
        return None;
    }
    let max_show = ts_paths.len().min(4);
    for count in (1..=max_show).rev() {
        let shown = ts_paths.get(..count).unwrap_or(&[]).join(", ");
        let remaining = ts_path_total.saturating_sub(count);
        let seg = if remaining > 0 {
            format!("Paths: {shown}, +{remaining}")
        } else {
            format!("Paths: {shown}")
        };
        if seg.len() <= max_bytes {
            return Some(seg);
        }
    }
    None
}

fn fit_workspaces_segment(
    ws_patterns: &[String],
    details: &[String],
    max_bytes: usize,
) -> Option<String> {
    let first = ws_patterns.first()?;
    if max_bytes == 0 {
        return None;
    }
    let detail_suffix = if details.is_empty() {
        String::new()
    } else {
        format!(" ({})", details.join(", "))
    };
    let mut candidates = Vec::new();
    if ws_patterns.len() > 2 {
        candidates.push(format!(
            "Workspaces: {}, ...{detail_suffix}",
            ws_patterns.get(..2).unwrap_or(&[]).join(", ")
        ));
    } else {
        candidates.push(format!(
            "Workspaces: {}{detail_suffix}",
            ws_patterns.join(", ")
        ));
    }
    if ws_patterns.len() > 1 {
        candidates.push(format!(
            "Workspaces: {first}, +{}{detail_suffix}",
            ws_patterns.len() - 1
        ));
    }
    if !details.is_empty() {
        let dots = if ws_patterns.len() > 1 { ", ..." } else { "" };
        candidates.push(format!("Workspaces: {first}{dots}"));
    }
    candidates.into_iter().find(|c| c.len() <= max_bytes)
}

async fn format_workspaces_and_paths_summary(
    workspace_dir: &Path,
    root_meta: &RootManifestMeta,
    cache: &SubdirCache,
    deadline: tokio::time::Instant,
) -> Option<String> {
    let resolved_ws = resolve_path(&workspace_dir.to_string_lossy(), None);
    let mut includes: IndexSet<String> = IndexSet::new();
    let mut excludes: Vec<String> = Vec::new();
    for raw_pat in &root_meta.pkg_workspaces {
        let (neg, body) = match raw_pat.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, raw_pat.as_str()),
        };
        let Some(clean) = sanitize_workspace_pattern(body) else {
            continue;
        };
        if neg {
            excludes.push(format!("/{clean}"));
        } else {
            includes.insert(clean);
        }
    }
    let exclusions = parse_gitignore_rules(&excludes.join("\n"), "", 0);
    let safe_ws: Vec<String> = includes
        .into_iter()
        .filter(|p| {
            p.contains('*')
                || !is_gitignored(p, crate::utils::gitignore::EntryKind::Dir, &exclusions, "")
        })
        .collect();

    let mut ws_details: Vec<String> = Vec::new();
    if !safe_ws.is_empty() {
        let mut pkg_dirs: IndexSet<String> = IndexSet::new();
        for clean in safe_ws.iter().take(4) {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            if let Some(m) = SIMPLE_WS_GLOB_RE
                .as_ref()
                .and_then(|r| r.captures(clean))
                .and_then(|c| c.get(1))
            {
                let parent_name = m.as_str();
                let parent_abs = resolve_path(parent_name, Some(&resolved_ws));
                if !is_strictly_inside_dir(&parent_abs, &resolved_ws) {
                    continue;
                }
                if let RaceOutcome::Ok(entries) = cache.read(parent_name).await {
                    let mut sub_dirs: Vec<&DirEntryInfo> = entries
                        .iter()
                        .filter(|e| {
                            e.is_dir
                                && !e.is_symlink
                                && !e.name.starts_with('.')
                                && e.name != "node_modules"
                        })
                        .collect();
                    sub_dirs.sort_by(|a, b| {
                        a.name
                            .to_lowercase()
                            .cmp(&b.name.to_lowercase())
                            .then_with(|| a.name.cmp(&b.name))
                    });
                    for d in sub_dirs {
                        if tokio::time::Instant::now() >= deadline {
                            break;
                        }
                        let rel = format!("{parent_name}/{}", d.name);
                        if !is_gitignored(
                            &rel,
                            crate::utils::gitignore::EntryKind::Dir,
                            &exclusions,
                            "",
                        ) {
                            pkg_dirs.insert(rel);
                        }
                    }
                }
            } else if !clean.contains('*') {
                let direct_abs = resolve_path(clean, Some(&resolved_ws));
                if !is_strictly_inside_dir(&direct_abs, &resolved_ws) {
                    continue;
                }
                if let RaceOutcome::Ok(meta) =
                    race_with_deadline(tokio::fs::symlink_metadata(&direct_abs), deadline).await
                    && !meta.file_type().is_symlink()
                    && meta.is_dir()
                {
                    pkg_dirs.insert(clean.clone());
                }
            }
        }

        let pkg_count = pkg_dirs.len();
        let mut scopes: HashMap<String, usize> = HashMap::new();
        if pkg_count > 0 && tokio::time::Instant::now() < deadline {
            for rel in pkg_dirs.iter().take(3) {
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                let pkg_path = resolve_path(rel, Some(&resolved_ws)).join("package.json");
                if let Some(raw) =
                    read_bounded_text_file(&cache.workspace_canon, &pkg_path, deadline, 16 * 1024)
                        .await
                    && let Ok(val) = serde_json::from_str::<Value>(&raw)
                    && let Some(name) = val.get("name").and_then(Value::as_str)
                    && let Some(m) = PKG_SCOPE_RE
                        .as_ref()
                        .and_then(|r| r.captures(name.trim()))
                        .and_then(|c| c.get(1))
                {
                    *scopes.entry(m.as_str().to_owned()).or_insert(0) += 1;
                }
            }
        }
        let mut scope_list: Vec<(String, usize)> = scopes.into_iter().collect();
        scope_list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        if pkg_count > 0 {
            let s = if pkg_count == 1 { "" } else { "s" };
            ws_details.push(format!("{pkg_count} pkg{s}"));
        }
        if let Some((top_scope, _)) = scope_list.first() {
            ws_details.push(format!("{top_scope}/*"));
        }
    }

    let ts_paths = &root_meta.ts_path_keys;
    let ts_total = if root_meta.ts_path_total > 0 {
        root_meta.ts_path_total
    } else {
        ts_paths.len()
    };

    if let Some(ws_seg) = fit_workspaces_segment(&safe_ws, &ws_details, MAX_WORKSPACE_ANCHOR_BYTES)
    {
        if !ts_paths.is_empty() {
            let rem = MAX_WORKSPACE_ANCHOR_BYTES.saturating_sub(ws_seg.len() + 3);
            if let Some(paths_seg) = fit_paths_segment(ts_paths, ts_total, rem) {
                return Some(format!("{ws_seg} | {paths_seg}"));
            }
        }
        return Some(ws_seg);
    }
    fit_paths_segment(ts_paths, ts_total, MAX_WORKSPACE_ANCHOR_BYTES)
}

pub(super) async fn get_project_and_env_summary(
    workspace_dir: &Path,
    top_res: &RaceOutcome<Vec<DirEntryInfo>>,
    root_manifest: Option<(Vec<ManifestHint>, RootManifestMeta)>,
    is_home_root: bool,
    deadline: tokio::time::Instant,
    cache: &SubdirCache,
    root_ignore_rules: &[GitignoreRule],
) -> (Vec<ManifestHint>, Option<String>, Option<String>) {
    let root_known_files: Option<HashSet<String>> = match top_res {
        RaceOutcome::Ok(entries) => Some(
            entries
                .iter()
                .filter(|e| e.is_file && !e.is_symlink)
                .map(|e| e.name.clone())
                .collect(),
        ),
        RaceOutcome::TimedOut | RaceOutcome::Err => None,
    };

    let (mut root_hints, root_meta) = root_manifest.unwrap_or_default();
    root_hints.sort_by(|a, b| a.label.cmp(&b.label));
    let mut sub_hints: Vec<ManifestHint> = Vec::new();
    let mut sub_cues: Vec<SubprojectEnvCue> = Vec::new();

    if !is_home_root
        && tokio::time::Instant::now() < deadline
        && let RaceOutcome::Ok(entries) = top_res
    {
        let mut subdirs: Vec<&DirEntryInfo> = entries
            .iter()
            .filter(|e| {
                e.is_dir
                    && !e.is_symlink
                    && !should_skip_snapshot_entry(&e.name, true, false, is_home_root)
                    && !MANIFEST_SKIP_SUBDIRS_LOWER.contains(e.name.to_ascii_lowercase().as_str())
                    && (root_ignore_rules.is_empty()
                        || !is_gitignored(
                            &e.name,
                            crate::utils::gitignore::EntryKind::Dir,
                            root_ignore_rules,
                            "",
                        ))
            })
            .collect();
        subdirs.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });
        subdirs.truncate(8);

        for d in subdirs {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let RaceOutcome::Ok(sub_entries) = cache.read(&d.name).await else {
                continue;
            };
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let sub_known: HashSet<String> = sub_entries
                .iter()
                .filter(|e| e.is_file && !e.is_symlink)
                .map(|e| e.name.clone())
                .collect();
            let sub_path = workspace_dir.join(&d.name);
            let prefix = format!("{}/", d.name);
            let Ok((hints, sub_meta)) = tokio::time::timeout_at(
                deadline,
                detect_manifests_in_dir(
                    &cache.workspace_canon,
                    &sub_path,
                    &prefix,
                    Some(&sub_known),
                    deadline,
                ),
            )
            .await
            else {
                break;
            };
            sub_hints.extend(hints);
            let managers = detect_package_managers(Some(&sub_known));
            let runners = detect_test_runners_from_files(Some(&sub_known), &sub_meta);
            if !managers.is_empty() || !runners.is_empty() || sub_meta.pkg_type.is_some() {
                sub_cues.push(SubprojectEnvCue {
                    name: d.name.clone(),
                    managers,
                    test_runners: runners,
                    pkg_type: sub_meta.pkg_type,
                });
            }
        }
    }

    sub_hints.sort_by(|a, b| a.label.cmp(&b.label));
    sub_cues.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    let project_hints: Vec<ManifestHint> = root_hints
        .into_iter()
        .chain(sub_hints)
        .take(MAX_PROJECT_HINTS)
        .collect();
    let env_summary = if is_home_root {
        None
    } else {
        format_env_anchor(root_known_files.as_ref(), &root_meta, &sub_cues)
    };
    let ws_summary = if is_home_root {
        None
    } else {
        format_workspaces_and_paths_summary(workspace_dir, &root_meta, cache, deadline).await
    };
    (project_hints, env_summary, ws_summary)
}
