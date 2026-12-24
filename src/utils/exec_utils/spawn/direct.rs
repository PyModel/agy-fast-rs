//! Direct process execution with bounded text or byte output.
use std::collections::HashMap;
use std::sync::Arc;

use super::{ExecOptions, ExecResult, ShellMode, build_spawn_env, spawn_and_collect_with_env};

impl ExecOptions {
    fn spawn_env(&self) -> Arc<HashMap<String, String>> {
        Arc::new(self.env.clone().unwrap_or_else(|| build_spawn_env(None)))
    }
}

/// Preserve stdout byte boundaries for binary protocols. Status and stderr
/// use the same bounded child lifecycle as text probes.
pub(crate) async fn exec_binary_bytes(
    bin: &str,
    args: &[String],
    opts: &ExecOptions,
) -> (Vec<u8>, ExecResult) {
    let mut bytes = Vec::new();
    let result = spawn_and_collect_with_env(
        bin,
        args,
        ShellMode::Probe,
        opts,
        opts.spawn_env(),
        Some(&mut bytes),
    )
    .await;
    (bytes, result)
}

pub(crate) async fn spawn_and_collect(
    command_or_bin: &str,
    args: &[String],
    shell_mode: ShellMode,
    opts: &ExecOptions,
) -> ExecResult {
    spawn_and_collect_with_env(
        command_or_bin,
        args,
        shell_mode,
        opts,
        opts.spawn_env(),
        None,
    )
    .await
}

/// Executes a binary directly (no shell) and collects bounded stdout/stderr.
pub async fn exec_binary_async(bin: &str, args: &[String], opts: &ExecOptions) -> ExecResult {
    spawn_and_collect(bin, args, ShellMode::Probe, opts).await
}
