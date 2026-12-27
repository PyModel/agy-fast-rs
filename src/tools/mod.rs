//! Core MCP/CLI tool implementations (`src/tools/`).

pub mod apply_edits;
pub mod batch_search;
pub(crate) mod context_pack;
pub mod read_slices;
pub mod run_checks;

// Reject NUL consistently before choosing an argument or a temporary script.
fn validate_shell_command(command: &str) -> Result<(), &'static str> {
    if command.contains('\0') {
        return Err("command must not contain a NUL byte.");
    }
    Ok(())
}

/// Keep filesystem errors distinct from missing paths at every tool entry point.
async fn check_cwd(path: &std::path::Path, field: &str) -> Result<(), String> {
    use std::io::ErrorKind;
    let kind = match tokio::fs::metadata(path).await {
        Ok(meta) if meta.is_dir() => return Ok(()),
        Ok(_) => ErrorKind::NotADirectory,
        Err(error) => error.kind(),
    };
    let raw = path.to_string_lossy();
    let display = crate::utils::telemetry::scrub_secrets(&raw);
    Err(match kind {
        ErrorKind::NotFound => format!("{field} does not exist: {display}"),
        ErrorKind::NotADirectory => format!("{field} is not a directory: {display}"),
        _ => format!("{field} is inaccessible: {display} ({kind})"),
    })
}
