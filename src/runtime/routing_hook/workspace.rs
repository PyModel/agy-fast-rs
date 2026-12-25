//! Effective workspace resolution for `PostToolUse` `hook-attributions.jsonl` records.
//!
//! Derives the executed workspace only from self-contained, deterministic inputs present in the
//! `PostToolUse` payload (`payload.cwd`, `run_command` `Cwd`, literal `cd`, `env -C`, `--cwd`,
//! inline `--json`/`--json-b64` `"cwd"`, and explicit absolute/`~` MCP `Arguments.cwd`).
//! Whenever a transition depends on host- or shell-private state invisible to `PostToolUse`
//! (MCP `roots/list`, external `--file`/`--from-file` contents without `--cwd`, shell `CDPATH`,
//! a missing local `cd` target, or symlink-valued `PWD` divergence on `cd ..`), resolution
//! transitions to [`DirState::Uncertain`] and falls back to the physical session workspace
//! unless a later absolute or `~` override re-anchors the directory unambiguously.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::phase2::benchmark::core::{
    EnvHomeOverride, EnvVarState, extract_guaranteed_agy_fast_cli_invocation,
};
use crate::runtime::cli_runner::HookCliCwdSource;
use crate::utils::fs_utils::{expand_home, normalize_lexical, resolve_path};
use crate::utils::mcp_cwd::is_explicit_absolute_or_home_path;
use crate::utils::session_workspace::{
    is_full_absolute_path, resolve_tilde_path, strip_verbatim_prefix_path,
};
use crate::utils::utf16::js_trim;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ObservedAgyFastCall {
    pub(super) tool: &'static str,
    pub(super) workspace: PathBuf,
}

pub(super) fn workspace_of(payload: &Value) -> PathBuf {
    payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn canonical_or_lexical_abs(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).map_or_else(
        |_| resolve_path(&path.to_string_lossy(), None),
        |p| strip_verbatim_prefix_path(&p),
    )
}

fn canonical_if_same_physical(candidate: &Path, physical: &Path) -> PathBuf {
    let lex = normalize_lexical(candidate);
    let same_phys = std::fs::canonicalize(&lex)
        .ok()
        .map(|p| strip_verbatim_prefix_path(&p))
        .as_deref()
        == Some(physical);
    if same_phys {
        lex
    } else {
        physical.to_path_buf()
    }
}

/// Resolves an OS `chdir` target (`run_command` `Cwd` or `env -C`) against a physical `base`
/// directory, canonicalizing the joined path before lexical normalization so `symlink/..`
/// resolves against the symlink's physical parent (matching kernel `chdir` and `current_dir()`).
fn resolve_physical_chdir(raw: &str, base: &Path, expand_tilde: bool) -> PathBuf {
    let target = if expand_tilde {
        expand_home(raw)
    } else {
        PathBuf::from(raw)
    };
    let joined = if target.is_absolute() {
        target
    } else {
        base.join(target)
    };
    std::fs::canonicalize(&joined).map_or_else(
        |_| normalize_lexical(&joined),
        |p| strip_verbatim_prefix_path(&p),
    )
}

/// True when POSIX `cd <raw>` consults `CDPATH`: non-absolute operand whose first path component
/// is neither `.` nor `..`.
fn is_cdpath_candidate(raw: &str) -> bool {
    if raw.is_empty()
        || raw == "."
        || raw == ".."
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || raw.starts_with("./")
        || raw.starts_with("../")
        || raw.starts_with(".\\")
        || raw.starts_with("..\\")
        || is_full_absolute_path(raw)
    {
        return false;
    }
    // Windows drive-relative paths (`C:foo`) do not consult POSIX CDPATH either.
    !(cfg!(windows) && raw.as_bytes().get(1) == Some(&b':'))
}

fn has_non_empty_cdpath() -> bool {
    std::env::var_os("CDPATH").is_some_and(|v| !v.is_empty())
}

enum ChildHome {
    /// Home path is fully absolute and independent of the child's current directory.
    Absolute(PathBuf),
    /// Home path is relative (e.g. `env HOME=rel`) and depends on the child's current directory.
    Relative(PathBuf),
    /// Home is unset or explicitly empty (`HOME=` / `env -i`), so `~` stays a literal path.
    None,
}

fn resolve_env_home_for_child(env_home: &EnvHomeOverride) -> ChildHome {
    let order: [(&EnvVarState, &str); 2] = if cfg!(windows) {
        [
            (&env_home.userprofile, "USERPROFILE"),
            (&env_home.home, "HOME"),
        ]
    } else {
        [
            (&env_home.home, "HOME"),
            (&env_home.userprofile, "USERPROFILE"),
        ]
    };
    // Match `fs_utils::home_dir()`: the first present variable (even when empty, e.g. `HOME=`)
    // wins; only an unset primary variable falls back to the secondary variable.
    for (state, key) in order {
        let raw = match state {
            EnvVarState::Set(val) => Some(std::ffi::OsString::from(val)),
            EnvVarState::Inherited => std::env::var_os(key),
            EnvVarState::Unset => None,
        };
        if let Some(val) = raw {
            if val.is_empty() {
                return ChildHome::None;
            }
            let p = PathBuf::from(&val);
            return if is_full_absolute_path(&p.to_string_lossy()) {
                ChildHome::Absolute(normalize_lexical(&p))
            } else {
                ChildHome::Relative(p)
            };
        }
    }
    ChildHome::None
}

enum DirState {
    Known {
        /// Physical process directory (matches OS `current_dir()`).
        physical: PathBuf,
        /// Logical path a shell may inherit via `PWD` when it resolves to `physical`.
        logical: PathBuf,
    },
    Uncertain,
}

struct EffectiveWorkspace {
    session_physical: PathBuf,
    state: DirState,
}

impl EffectiveWorkspace {
    fn new(base_workspace: &Path) -> Self {
        let physical = canonical_or_lexical_abs(base_workspace);
        let logical = if base_workspace.is_absolute() {
            canonical_if_same_physical(base_workspace, &physical)
        } else {
            physical.clone()
        };
        Self {
            session_physical: physical.clone(),
            state: DirState::Known { physical, logical },
        }
    }

    fn apply_host_cwd(&mut self, dir: &str) {
        let DirState::Known { physical, .. } = &self.state else {
            return;
        };
        let target = expand_home(dir);
        let joined = if target.is_absolute() {
            target
        } else {
            physical.join(target)
        };
        let next_phys = std::fs::canonicalize(&joined).map_or_else(
            |_| normalize_lexical(&joined),
            |p| strip_verbatim_prefix_path(&p),
        );
        let next_logical = canonical_if_same_physical(&joined, &next_phys);
        self.state = DirState::Known {
            physical: next_phys,
            logical: next_logical,
        };
    }

    fn apply_shell_cd(&mut self, raw: &str, cdpath_active: bool) {
        if cdpath_active && is_cdpath_candidate(raw) {
            self.state = DirState::Uncertain;
            return;
        }
        let target = PathBuf::from(raw);
        if is_full_absolute_path(raw) {
            let lex = normalize_lexical(&target);
            if !lex.is_dir() {
                self.state = DirState::Uncertain;
                return;
            }
            let canon = std::fs::canonicalize(&lex)
                .map_or_else(|_| lex, |p| strip_verbatim_prefix_path(&p));
            self.state = DirState::Known {
                physical: canon.clone(),
                logical: canon,
            };
            return;
        }
        if cfg!(windows) && (target.has_root() || raw.as_bytes().get(1) == Some(&b':')) {
            self.state = DirState::Uncertain;
            return;
        }
        let DirState::Known { physical, logical } = &self.state else {
            return;
        };
        let lex_from_phys = normalize_lexical(&physical.join(&target));
        if !lex_from_phys.is_dir() {
            self.state = DirState::Uncertain;
            return;
        }
        let canon_from_phys = std::fs::canonicalize(&lex_from_phys)
            .map_or_else(|_| lex_from_phys, |p| strip_verbatim_prefix_path(&p));
        if logical != physical {
            let lex_from_logical = normalize_lexical(&logical.join(&target));
            let canon_from_logical = lex_from_logical.is_dir().then(|| {
                std::fs::canonicalize(&lex_from_logical)
                    .map_or_else(|_| lex_from_logical, |p| strip_verbatim_prefix_path(&p))
            });
            if canon_from_logical.as_ref() != Some(&canon_from_phys) {
                self.state = DirState::Uncertain;
                return;
            }
        }
        self.state = DirState::Known {
            physical: canon_from_phys.clone(),
            logical: canon_from_phys,
        };
    }

    fn apply_env_chdir(&mut self, raw: &str) {
        if is_full_absolute_path(raw) {
            let phys = resolve_physical_chdir(raw, Path::new(""), false);
            self.state = DirState::Known {
                physical: phys.clone(),
                logical: phys,
            };
            return;
        }
        let DirState::Known { physical, .. } = &self.state else {
            return;
        };
        let phys = resolve_physical_chdir(raw, physical, false);
        self.state = DirState::Known {
            physical: phys.clone(),
            logical: phys,
        };
    }

    fn apply_cli_cwd_source(&mut self, source: &HookCliCwdSource, env_home: &EnvHomeOverride) {
        match source {
            HookCliCwdSource::LaunchDir => {}
            HookCliCwdSource::InputFile => {
                // External `--file`/`--from-file` without `--cwd` may specify `"cwd"` inside the
                // file; stay on the session workspace rather than guessing the launch directory
                // or performing a TOCTOU disk read of an arbitrary caller file.
                self.state = DirState::Uncertain;
            }
            HookCliCwdSource::Explicit(raw) => {
                let trimmed = js_trim(raw);
                if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
                    let suffix = if trimmed == "~" {
                        None
                    } else {
                        trimmed.get(2..)
                    };
                    match resolve_env_home_for_child(env_home) {
                        ChildHome::Absolute(home) => {
                            let p = suffix
                                .map_or(home.clone(), |rest| normalize_lexical(&home.join(rest)));
                            self.state = DirState::Known {
                                physical: p.clone(),
                                logical: p,
                            };
                        }
                        ChildHome::Relative(rel_home) => {
                            if let DirState::Known { physical, .. } = &self.state {
                                let home = normalize_lexical(&physical.join(rel_home));
                                let p = suffix.map_or(home.clone(), |rest| {
                                    normalize_lexical(&home.join(rest))
                                });
                                self.state = DirState::Known {
                                    physical: p.clone(),
                                    logical: p,
                                };
                            }
                        }
                        ChildHome::None => {
                            if let DirState::Known { physical, .. } = &self.state {
                                let p = normalize_lexical(&physical.join(trimmed));
                                self.state = DirState::Known {
                                    physical: p.clone(),
                                    logical: p,
                                };
                            }
                        }
                    }
                    return;
                }
                if is_full_absolute_path(trimmed) {
                    let p = resolve_path(trimmed, None);
                    self.state = DirState::Known {
                        physical: p.clone(),
                        logical: p,
                    };
                    return;
                }
                if let DirState::Known { physical, .. } = &self.state {
                    let p = resolve_path(trimmed, Some(physical));
                    self.state = DirState::Known {
                        physical: p.clone(),
                        logical: p,
                    };
                }
            }
        }
    }

    fn finish(self) -> PathBuf {
        match self.state {
            DirState::Known { physical, .. } => physical,
            DirState::Uncertain => self.session_physical,
        }
    }
}

fn canonical_agy_fast_tool(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("mcp_agy-fast_fast_")
        .or_else(|| trimmed.strip_prefix("mcp_agy-fast_"))
        .unwrap_or(trimmed);
    match stripped {
        "batch_search" => Some("batch_search"),
        "apply_edits" => Some("apply_edits"),
        "read_slices" => Some("read_slices"),
        "quick_outline" => Some("quick_outline"),
        "run_checks" => Some("run_checks"),
        _ => None,
    }
}

fn extract_mcp_arguments_map(
    outer: &serde_json::Map<String, Value>,
) -> Option<serde_json::Map<String, Value>> {
    let mut inner = outer
        .get("Arguments")
        .or_else(|| outer.get("arguments"))?
        .clone();
    for _ in 0..2 {
        let Value::String(s) = &inner else {
            break;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(s) else {
            break;
        };
        inner = parsed;
    }
    match inner {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn workspace_from_mcp_args(
    args_map: Option<&serde_json::Map<String, Value>>,
    base_workspace: &Path,
) -> PathBuf {
    let physical_base = canonical_or_lexical_abs(base_workspace);
    // Only override with an explicit absolute or `~` MCP `cwd`. Relative MCP `cwd` values are
    // resolved by the MCP server against its `roots/list` directory (which `PostToolUse` does not
    // receive), so applying a relative `cwd` to `payload.cwd` could attribute to a third unrelated
    // workspace when those bases differ.
    args_map
        .and_then(|map| map.get("cwd"))
        .and_then(Value::as_str)
        .filter(|raw| is_explicit_absolute_or_home_path(js_trim(raw)))
        .and_then(|raw| resolve_tilde_path(raw, None, None))
        .unwrap_or(physical_base)
}

pub(super) fn observed_agy_fast_call(
    tool_call: &Value,
    base_workspace: &Path,
) -> Option<ObservedAgyFastCall> {
    let args = tool_call.get("args");
    match tool_call.get("name").and_then(Value::as_str) {
        Some("run_command") => {
            let cmd = args
                .and_then(|a| a.get("CommandLine").or_else(|| a.get("commandLine")))
                .and_then(Value::as_str)?;
            let inv = extract_guaranteed_agy_fast_cli_invocation(cmd)?;
            let mut ws = EffectiveWorkspace::new(base_workspace);
            if let Some(dir) = args
                .and_then(|a| a.get("Cwd").or_else(|| a.get("cwd")))
                .and_then(Value::as_str)
                .map(js_trim)
                .filter(|s| !s.is_empty())
            {
                ws.apply_host_cwd(dir);
            }
            if let Some(ref dir) = inv.cd_dir {
                ws.apply_shell_cd(dir, has_non_empty_cdpath());
            }
            for dir in &inv.env_chdirs {
                ws.apply_env_chdir(dir);
            }
            ws.apply_cli_cwd_source(&inv.cwd_source, &inv.env_home);
            Some(ObservedAgyFastCall {
                tool: inv.tool,
                workspace: ws.finish(),
            })
        }
        Some("mcp_tool" | "call_mcp_tool") => {
            let obj = args.and_then(Value::as_object)?;
            if !super::is_agy_fast_mcp_call_args(obj) {
                return None;
            }
            let mut saw_explicit_key = false;
            let mut matched_tool = None;
            for key in ["ToolName", "toolName", "tool_name"] {
                if let Some(name) = obj.get(key).and_then(Value::as_str) {
                    saw_explicit_key = true;
                    if let Some(tool) = canonical_agy_fast_tool(name) {
                        matched_tool = Some(tool);
                        break;
                    }
                }
            }
            if matched_tool.is_none()
                && !saw_explicit_key
                && let Some(name) = obj.get("name").and_then(Value::as_str)
            {
                matched_tool = canonical_agy_fast_tool(name);
            }
            let tool = matched_tool?;
            let inner = extract_mcp_arguments_map(obj);
            let workspace = workspace_from_mcp_args(inner.as_ref(), base_workspace);
            Some(ObservedAgyFastCall { tool, workspace })
        }
        Some(name) if name.starts_with("mcp_agy-fast_") => {
            let tool = canonical_agy_fast_tool(name)?;
            let workspace =
                workspace_from_mcp_args(args.and_then(Value::as_object), base_workspace);
            Some(ObservedAgyFastCall { tool, workspace })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdpath_candidate_matches_posix_rules() {
        assert!(is_cdpath_candidate("sub"));
        assert!(is_cdpath_candidate("a/b"));
        assert!(is_cdpath_candidate("~"));
        assert!(!is_cdpath_candidate(""));
        assert!(!is_cdpath_candidate("."));
        assert!(!is_cdpath_candidate(".."));
        assert!(!is_cdpath_candidate("./sub"));
        assert!(!is_cdpath_candidate("../sub"));
        assert!(!is_cdpath_candidate(".\\sub"));
        assert!(!is_cdpath_candidate("..\\sub"));
        assert!(!is_cdpath_candidate("/abs/dir"));
        assert!(!is_cdpath_candidate("\\root-rel"));
    }

    #[test]
    fn uncertain_cdpath_falls_back_until_reanchored_by_absolute_override()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let session = tmp.path().join("session");
        let target = session.join("target");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&target)?;
        std::fs::create_dir_all(&other)?;

        let session_phys = canonical_or_lexical_abs(&session);
        let target_phys = canonical_or_lexical_abs(&target);
        let other_phys = canonical_or_lexical_abs(&other);

        // Bare relative `cd` with active CDPATH -> Uncertain -> falls back to session_phys.
        let mut ws = EffectiveWorkspace::new(&session);
        ws.apply_shell_cd("target", true);
        ws.apply_cli_cwd_source(
            &HookCliCwdSource::Explicit("nested".to_owned()),
            &EnvHomeOverride::default(),
        );
        assert_eq!(ws.finish(), session_phys);

        // Dot-prefixed `./target` bypasses CDPATH even when CDPATH is active.
        let mut ws = EffectiveWorkspace::new(&session);
        ws.apply_shell_cd("./target", true);
        assert_eq!(ws.finish(), target_phys);

        // Explicit absolute `--cwd` re-anchors after an Uncertain `cd`.
        let mut ws = EffectiveWorkspace::new(&session);
        ws.apply_shell_cd("target", true);
        ws.apply_cli_cwd_source(
            &HookCliCwdSource::Explicit(other_phys.to_string_lossy().into_owned()),
            &EnvHomeOverride::default(),
        );
        assert_eq!(ws.finish(), other_phys);

        // InputFile without `--cwd` resets to Uncertain -> falls back to session_phys.
        let mut ws = EffectiveWorkspace::new(&session);
        ws.apply_shell_cd("./target", false);
        ws.apply_cli_cwd_source(&HookCliCwdSource::InputFile, &EnvHomeOverride::default());
        assert_eq!(ws.finish(), session_phys);
        Ok(())
    }
}
