//! Port of `src/utils/exec-utils.ts` — child-process execution, output decoding,
//! environment normalization, active-child tracking, and Windows shell routing.

pub mod busy_retry;
mod children;
pub mod decode;
pub mod spawn;
pub mod windows;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub(crate) use children::shutdown_children;
pub use decode::parse_windows_code_page;
pub use spawn::{
    build_non_interactive_check_env, build_spawn_env, exec_binary_async, find_binary_in_path_sync,
    resolve_posix_shell_option, run_shell_command_async, terminate_active_children,
    with_non_interactive_git_env,
};
pub use windows::{
    MAX_PS_ENCODED_COMMAND_CHARS, WATCH_MODE_TIMEOUT_HINT, WINDOWS_CMD_SINGLE_QUOTE_HINT,
    WindowsCommandResolutionOptions, WindowsPowerShellBin, WindowsShellRoute,
    build_powershell_utf8_command, build_windows_cmd_batch_script,
    detect_windows_cmd_single_quote_hint, encode_powershell_command, format_powershell_command,
    has_embedded_newline, has_newline_inside_quotes, is_windows_batch_shim_command,
    merge_windows_powershell_flags, needs_powershell_on_windows, plan_windows_shell_route,
    plan_windows_shell_route_with_options, unwrap_trivial_windows_powershell_command,
    wrap_multiline_powershell_fail_fast,
};

/// Shared wall-clock budget for an MCP tool call (30 s headroom under the 180 s
/// host timeout for process-tree kill grace, scheduling, and formatting).
pub const MCP_CALL_BUDGET_SEC: u64 = 150;

/// Default maximum captured bytes per output stream (1 MiB for stdout, 1 MiB for stderr).
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// Options controlling child-process execution.
#[derive(Clone, Default)]
pub struct ExecOptions {
    pub cwd: Option<PathBuf>,
    pub timeout_ms: Option<u64>,
    pub max_output_bytes: Option<usize>,
    pub env: Option<HashMap<String, String>>,
    pub cancel: Option<Arc<AtomicBool>>,
}

impl std::fmt::Debug for ExecOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecOptions")
            .field("cwd", &self.cwd)
            .field("timeout_ms", &self.timeout_ms)
            .field("max_output_bytes", &self.max_output_bytes)
            .field("env", &self.env.as_ref().map(|_| "<redacted>"))
            .field("cancel", &self.cancel.as_ref().map(|_| "<AtomicBool>"))
            .finish()
    }
}

/// Outcome of a completed, timed-out, cancelled, or failed child process.
#[derive(Debug, Clone, Default)]
pub struct ExecResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub timed_out: bool,
    pub aborted: bool,
    pub truncated: bool,
    pub error: Option<String>,
    pub duration_ms: u64,
}

impl ExecResult {
    /// A spawn or wait failure can return diagnostics without a process outcome.
    pub(crate) fn has_process_outcome(&self) -> bool {
        !self.aborted && (self.timed_out || self.exit_code.is_some() || self.signal.is_some())
    }
}
