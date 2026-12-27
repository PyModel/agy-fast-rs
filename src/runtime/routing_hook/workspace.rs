//! Effective workspace resolution for `PostToolUse` `hook-attributions.jsonl` records.
//!
//! Derives the executed workspace through one [`EffectiveWorkspace`] state machine using only
//! self-contained, deterministic inputs present in the `PostToolUse` payload (`payload.cwd`,
//! `run_command` `Cwd`, literal `cd`, `env -C`, `--cwd`, inline `--json`/`--json-b64` `"cwd"`,
//! and explicit absolute/`~` MCP `cwd` arguments from `Arguments.cwd` or direct `args.cwd`).
//! Whenever a transition depends on host- or shell-private state invisible to `PostToolUse`
//! (relative MCP `cwd` against `roots/list`, external `--file`/`--from-file` contents without
//! `--cwd`, shell `CDPATH`, a missing local `cd` target, Windows drive-relative/root-relative
//! directory operands, or symlink-valued `PWD` divergence on `cd ..`), resolution transitions to
//! [`DirState::Uncertain`] and falls back to the physical session workspace unless a later
//! full-absolute or absolute-`HOME` `~` override re-anchors the directory unambiguously.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::phase2::benchmark::core::{
    EnvHomeOverride, EnvVarState, HookDirOperand, extract_guaranteed_agy_fast_cli_invocation,
};
use crate::runtime::cli_runner::HookCliCwdSource;
use crate::utils::fs_utils::{normalize_lexical, resolve_path};
use crate::utils::session_workspace::{is_full_absolute_path, strip_verbatim_prefix_path};
use crate::utils::telemetry::TelemetrySurface;
use crate::utils::utf16::js_trim;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ObservedAgyFastCall {
    pub(super) surface: TelemetrySurface,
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

fn canonicalize_stripped(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path)
        .ok()
        .map(|p| strip_verbatim_prefix_path(&p))
}

fn canonicalize_or_lexical(path: &Path) -> PathBuf {
    canonicalize_stripped(path).unwrap_or_else(|| normalize_lexical(path))
}

fn canonical_or_lexical_abs(path: &Path) -> PathBuf {
    canonicalize_stripped(path).unwrap_or_else(|| resolve_path(&path.to_string_lossy(), None))
}

fn canonical_if_same_physical(candidate: &Path, physical: &Path) -> PathBuf {
    let lex = normalize_lexical(candidate);
    if canonicalize_stripped(&lex).as_deref() == Some(physical) {
        lex
    } else {
        physical.to_path_buf()
    }
}

fn is_windows_partial_root(raw: &str, target: &Path) -> bool {
    cfg!(windows)
        && !is_full_absolute_path(raw)
        && (target.has_root() || raw.as_bytes().get(1) == Some(&b':'))
}

#[derive(Debug, Clone, Copy)]
enum TildePath<'a> {
    HomeOnly,
    Subpath(&'a str),
}

fn parse_tilde_path(trimmed: &str) -> Option<TildePath<'_>> {
    if trimmed == "~" {
        Some(TildePath::HomeOnly)
    } else {
        trimmed
            .strip_prefix("~/")
            .or_else(|| trimmed.strip_prefix("~\\"))
            .map(TildePath::Subpath)
    }
}

fn join_tilde(home: PathBuf, tilde: TildePath<'_>) -> PathBuf {
    match tilde {
        TildePath::HomeOnly => home,
        TildePath::Subpath(rest) => normalize_lexical(&home.join(rest)),
    }
}

/// True when POSIX `cd <raw>` consults `CDPATH`: non-absolute operand whose first path component
/// is neither `.` nor `..`. On Unix `\` is a literal filename character (not a path separator),
/// so `.\sub`, `..\sub`, and `\sub` consult `CDPATH` on Unix and are excluded only on Windows.
fn is_cdpath_candidate(raw: &str) -> bool {
    if raw.is_empty()
        || raw == "."
        || raw == ".."
        || raw.starts_with('/')
        || raw.starts_with("./")
        || raw.starts_with("../")
        || is_full_absolute_path(raw)
    {
        return false;
    }
    if cfg!(windows)
        && (raw.starts_with('\\')
            || raw.starts_with(".\\")
            || raw.starts_with("..\\")
            || raw.as_bytes().get(1) == Some(&b':'))
    {
        return false;
    }
    true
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
    /// Home assignment contained a shell-ambiguous unquoted backslash on Unix.
    Ambiguous,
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
            EnvVarState::Ambiguous => return ChildHome::Ambiguous,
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

    fn set_known_same(&mut self, dir: PathBuf) {
        self.state = DirState::Known {
            logical: dir.clone(),
            physical: dir,
        };
    }

    /// Applies `run_command`'s `Cwd` parameter (expanding `~` only against an absolute
    /// `HOME`/`USERPROFILE`, guarding Windows partial-root operands, and tracking validated logical
    /// path alongside physical OS `chdir` resolution for a subsequent shell `cd`).
    fn apply_host_cwd(&mut self, dir: &str) {
        self.apply_host_cwd_with_home(dir, &EnvHomeOverride::default());
    }

    fn apply_host_cwd_with_home(&mut self, dir: &str, env_home: &EnvHomeOverride) {
        if is_windows_partial_root(dir, Path::new(dir)) {
            self.state = DirState::Uncertain;
            return;
        }
        let joined = if let Some(tilde) = parse_tilde_path(dir) {
            match resolve_env_home_for_child(env_home) {
                ChildHome::Absolute(home) => match tilde {
                    TildePath::HomeOnly => home,
                    TildePath::Subpath(rest) => home.join(rest),
                },
                ChildHome::Relative(_) | ChildHome::None | ChildHome::Ambiguous => {
                    self.state = DirState::Uncertain;
                    return;
                }
            }
        } else {
            let target = PathBuf::from(dir);
            if is_full_absolute_path(dir) {
                target
            } else {
                let DirState::Known { physical, .. } = &self.state else {
                    return;
                };
                physical.join(target)
            }
        };
        let next_phys = canonicalize_or_lexical(&joined);
        let next_logical = canonical_if_same_physical(&joined, &next_phys);
        self.state = DirState::Known {
            physical: next_phys,
            logical: next_logical,
        };
    }

    /// Applies a literal shell `cd <raw>` operand (no tilde expansion; logical `..` resolution;
    /// falls back to [`DirState::Uncertain`] on `CDPATH`, shell-ambiguous unquoted backslashes on
    /// Unix, missing local targets, Windows drive/root-relative paths, or symlink-`PWD`
    /// divergence).
    fn apply_shell_cd(&mut self, operand: &HookDirOperand, cdpath_active: bool) {
        let HookDirOperand::Literal(raw) = operand else {
            self.state = DirState::Uncertain;
            return;
        };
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
            self.set_known_same(canonicalize_or_lexical(&lex));
            return;
        }
        if is_windows_partial_root(raw, &target) {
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
        let canon_from_phys = canonicalize_or_lexical(&lex_from_phys);
        if logical != physical {
            let lex_from_logical = normalize_lexical(&logical.join(&target));
            let canon_from_logical = lex_from_logical
                .is_dir()
                .then(|| canonicalize_or_lexical(&lex_from_logical));
            if canon_from_logical.as_ref() != Some(&canon_from_phys) {
                self.state = DirState::Uncertain;
                return;
            }
        }
        self.set_known_same(canon_from_phys);
    }

    /// Applies an `env -C <raw>` operand using physical OS `chdir` semantics (literal operand
    /// without tilde expansion; canonicalizes before lexical normalization so `symlink/..`
    /// resolves against the symlink's physical parent, matching kernel `chdir`).
    fn apply_env_chdir(&mut self, operand: &HookDirOperand) {
        let HookDirOperand::Literal(raw) = operand else {
            self.state = DirState::Uncertain;
            return;
        };
        let target = PathBuf::from(raw);
        if is_full_absolute_path(raw) {
            self.set_known_same(canonicalize_or_lexical(&target));
            return;
        }
        if is_windows_partial_root(raw, &target) {
            self.state = DirState::Uncertain;
            return;
        }
        let DirState::Known { physical, .. } = &self.state else {
            return;
        };
        let joined = physical.join(target);
        self.set_known_same(canonicalize_or_lexical(&joined));
    }

    fn apply_cli_cwd_source(&mut self, source: &HookCliCwdSource, env_home: &EnvHomeOverride) {
        match source {
            HookCliCwdSource::LaunchDir => {}
            HookCliCwdSource::InputFile | HookCliCwdSource::Ambiguous => {
                // External `--file`/`--from-file` without `--cwd` may specify `"cwd"` inside the
                // file, and an unquoted backslash in `--cwd` on Unix is unescaped by the shell;
                // stay on the session workspace rather than guessing.
                self.state = DirState::Uncertain;
            }
            HookCliCwdSource::Explicit(raw) => {
                let trimmed = js_trim(raw);
                if let Some(tilde) = parse_tilde_path(trimmed) {
                    match resolve_env_home_for_child(env_home) {
                        ChildHome::Absolute(home) => {
                            self.set_known_same(join_tilde(home, tilde));
                        }
                        ChildHome::Relative(rel_home) => {
                            if is_windows_partial_root(&rel_home.to_string_lossy(), &rel_home) {
                                self.state = DirState::Uncertain;
                                return;
                            }
                            if let DirState::Known { physical, .. } = &self.state {
                                let home = normalize_lexical(&physical.join(rel_home));
                                self.set_known_same(join_tilde(home, tilde));
                            }
                        }
                        ChildHome::None => {
                            if let DirState::Known { physical, .. } = &self.state {
                                let p = normalize_lexical(&physical.join(trimmed));
                                self.set_known_same(p);
                            }
                        }
                        ChildHome::Ambiguous => {
                            self.state = DirState::Uncertain;
                        }
                    }
                    return;
                }
                if is_full_absolute_path(trimmed) {
                    self.set_known_same(resolve_path(trimmed, None));
                    return;
                }
                if is_windows_partial_root(trimmed, Path::new(trimmed)) {
                    self.state = DirState::Uncertain;
                    return;
                }
                if let DirState::Known { physical, .. } = &self.state {
                    self.set_known_same(resolve_path(trimmed, Some(physical)));
                }
            }
        }
    }

    /// Applies an MCP tool's `cwd` argument. Only explicit full-absolute paths or `~` paths with
    /// an absolute `HOME`/`USERPROFILE` override the session workspace; relative MCP `cwd` values
    /// (resolved against MCP `roots/list`), Windows partial roots, and `~` with unset/empty/
    /// relative home transition to [`DirState::Uncertain`] and fall back to `session_physical`.
    fn apply_mcp_cwd_with_home(&mut self, raw_cwd: Option<&str>, env_home: &EnvHomeOverride) {
        let Some(raw) = raw_cwd else {
            return;
        };
        let trimmed = js_trim(raw);
        if trimmed.is_empty() {
            return;
        }
        if let Some(tilde) = parse_tilde_path(trimmed) {
            match resolve_env_home_for_child(env_home) {
                ChildHome::Absolute(home) => {
                    self.set_known_same(join_tilde(home, tilde));
                }
                ChildHome::Relative(_) | ChildHome::None | ChildHome::Ambiguous => {
                    self.state = DirState::Uncertain;
                }
            }
            return;
        }
        if is_full_absolute_path(trimmed) {
            self.set_known_same(resolve_path(trimmed, None));
        } else {
            self.state = DirState::Uncertain;
        }
    }

    fn apply_mcp_cwd(&mut self, raw_cwd: Option<&str>) {
        self.apply_mcp_cwd_with_home(raw_cwd, &EnvHomeOverride::default());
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
    let mut ws = EffectiveWorkspace::new(base_workspace);
    ws.apply_mcp_cwd(
        args_map
            .and_then(|map| map.get("cwd"))
            .and_then(Value::as_str),
    );
    ws.finish()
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
                surface: TelemetrySurface::Cli,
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
            Some(ObservedAgyFastCall {
                tool,
                workspace,
                surface: TelemetrySurface::Mcp,
            })
        }
        Some(name) if name.starts_with("mcp_agy-fast_") => {
            let tool = canonical_agy_fast_tool(name)?;
            let workspace =
                workspace_from_mcp_args(args.and_then(Value::as_object), base_workspace);
            Some(ObservedAgyFastCall {
                tool,
                workspace,
                surface: TelemetrySurface::Mcp,
            })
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
        assert!(!is_cdpath_candidate("/abs/dir"));
        // On Unix `\` is a literal filename character and consults CDPATH; on Windows it is a separator.
        assert_eq!(is_cdpath_candidate(".\\sub"), !cfg!(windows));
        assert_eq!(is_cdpath_candidate("..\\sub"), !cfg!(windows));
        assert_eq!(is_cdpath_candidate("\\root-rel"), !cfg!(windows));
    }

    #[test]
    fn uncertain_cdpath_falls_back_until_reanchored_by_absolute_or_home_override()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let session = tmp.path().join("session");
        let target = session.join("target");
        let other = tmp.path().join("other");
        let home_nested = other.join("nested");
        std::fs::create_dir_all(&target)?;
        std::fs::create_dir_all(&home_nested)?;

        let session_phys = canonical_or_lexical_abs(&session);
        let target_phys = canonical_or_lexical_abs(&target);
        let other_phys = canonical_or_lexical_abs(&other);
        let home_nested_phys = canonical_or_lexical_abs(&home_nested);

        // Bare relative `cd` with active CDPATH -> Uncertain -> falls back to session_phys.
        let mut ws = EffectiveWorkspace::new(&session);
        ws.apply_shell_cd(&HookDirOperand::Literal("target".to_owned()), true);
        ws.apply_cli_cwd_source(
            &HookCliCwdSource::Explicit("nested".to_owned()),
            &EnvHomeOverride::default(),
        );
        assert_eq!(ws.finish(), session_phys);

        // Dot-prefixed `./target` bypasses CDPATH even when CDPATH is active.
        let mut ws = EffectiveWorkspace::new(&session);
        ws.apply_shell_cd(&HookDirOperand::Literal("./target".to_owned()), true);
        assert_eq!(ws.finish(), target_phys);

        // Explicit absolute `--cwd` re-anchors after an Uncertain `cd`.
        let mut ws = EffectiveWorkspace::new(&session);
        ws.apply_shell_cd(&HookDirOperand::Literal("target".to_owned()), true);
        ws.apply_cli_cwd_source(
            &HookCliCwdSource::Explicit(other_phys.to_string_lossy().into_owned()),
            &EnvHomeOverride::default(),
        );
        assert_eq!(ws.finish(), other_phys);

        // `~/nested` with absolute child HOME re-anchors after an Uncertain `cd`.
        let abs_home = EnvHomeOverride {
            home: EnvVarState::Set(other_phys.to_string_lossy().into_owned()),
            userprofile: EnvVarState::Set(other_phys.to_string_lossy().into_owned()),
        };
        let mut ws = EffectiveWorkspace::new(&session);
        ws.apply_shell_cd(&HookDirOperand::Literal("target".to_owned()), true);
        ws.apply_cli_cwd_source(
            &HookCliCwdSource::Explicit("~/nested".to_owned()),
            &abs_home,
        );
        assert_eq!(ws.finish(), home_nested_phys);

        // `~/nested` with relative or empty child HOME stays Uncertain -> falls back to session_phys.
        let rel_home = EnvHomeOverride {
            home: EnvVarState::Set("rel_home".to_owned()),
            userprofile: EnvVarState::Set("rel_home".to_owned()),
        };
        let mut ws = EffectiveWorkspace::new(&session);
        ws.apply_shell_cd(&HookDirOperand::Literal("target".to_owned()), true);
        ws.apply_cli_cwd_source(
            &HookCliCwdSource::Explicit("~/nested".to_owned()),
            &rel_home,
        );
        assert_eq!(ws.finish(), session_phys);

        let empty_home = EnvHomeOverride {
            home: EnvVarState::Set(String::new()),
            userprofile: EnvVarState::Set(String::new()),
        };
        let mut ws = EffectiveWorkspace::new(&session);
        ws.apply_shell_cd(&HookDirOperand::Literal("target".to_owned()), true);
        ws.apply_cli_cwd_source(
            &HookCliCwdSource::Explicit("~/nested".to_owned()),
            &empty_home,
        );
        assert_eq!(ws.finish(), session_phys);

        // InputFile without `--cwd` resets to Uncertain -> falls back to session_phys.
        let mut ws = EffectiveWorkspace::new(&session);
        ws.apply_shell_cd(&HookDirOperand::Literal("./target".to_owned()), false);
        ws.apply_cli_cwd_source(&HookCliCwdSource::InputFile, &EnvHomeOverride::default());
        assert_eq!(ws.finish(), session_phys);

        // MCP `~/nested` with absolute HOME resolves; empty, unset, or relative HOME falls back
        // to `session_phys` instead of leaking hook `current_dir()`.
        let mut ws = EffectiveWorkspace::new(&session);
        ws.apply_mcp_cwd_with_home(Some("~/nested"), &abs_home);
        assert_eq!(ws.finish(), home_nested_phys);

        let unset_home = EnvHomeOverride {
            home: EnvVarState::Unset,
            userprofile: EnvVarState::Unset,
        };
        for home_env in [&rel_home, &empty_home, &unset_home] {
            let mut ws = EffectiveWorkspace::new(&session);
            ws.apply_mcp_cwd_with_home(Some("~/nested"), home_env);
            assert_eq!(ws.finish(), session_phys);
        }

        // `run_command` host `Cwd: "~/nested"` mirrors the same absolute-home boundary.
        let mut ws = EffectiveWorkspace::new(&session);
        ws.apply_host_cwd_with_home("~/nested", &abs_home);
        assert_eq!(ws.finish(), home_nested_phys);

        for home_env in [&rel_home, &empty_home, &unset_home] {
            let mut ws = EffectiveWorkspace::new(&session);
            ws.apply_host_cwd_with_home("~/nested", home_env);
            assert_eq!(ws.finish(), session_phys);
        }
        Ok(())
    }
}
