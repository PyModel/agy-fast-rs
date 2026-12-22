//! Version-drift checks for installed binaries.
//!
//! The running CLI and the binary Antigravity launches are separate files that update
//! independently, so a version claim must come from the probed `mcpCommand`.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::super::super::updater::compare_semver;
use super::super::{
    INSTALLER_VERSION, agy_cli, agy_cli::IsolatedProfile, is_executable_file, mcp_config,
};
use super::DoctorOptions;
use super::host_files::{HostFiles, is_server_disabled, mcp_command, repair_command};
use super::trust::{is_safe_mcp_server_args, is_trusted_native_mcp_executable_with_allow};
use crate::utils::exec_utils::find_binary_in_path_sync;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VersionStatus {
    InSync,
    /// The binary predates this CLI or its own manifest, so shipped fixes are missing.
    StaleBinary,
    /// The plugin updated past this CLI. The active surface is healthy; the CLI is behind.
    NewerBinary,
    ManifestMismatch,
    Unverified,
}

impl VersionStatus {
    pub(super) fn evaluate(binary: Option<&str>, manifest: Option<&str>) -> Self {
        let Some(binary) = binary else {
            return Self::Unverified;
        };
        let to_cli = compare_semver(binary, INSTALLER_VERSION);
        let to_manifest = manifest.map_or(Ordering::Equal, |m| compare_semver(binary, m));
        match (to_cli, to_manifest) {
            (Ordering::Less, _) | (_, Ordering::Less) => Self::StaleBinary,
            (Ordering::Equal, Ordering::Equal) => Self::InSync,
            (Ordering::Greater, Ordering::Equal) => Self::NewerBinary,
            (_, Ordering::Greater) => Self::ManifestMismatch,
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::InSync => "in-sync",
            Self::StaleBinary => "stale-binary",
            Self::NewerBinary => "newer-binary",
            Self::ManifestMismatch => "manifest-mismatch",
            Self::Unverified => "unverified",
        }
    }

    fn remedy(self, repair: &str) -> Option<String> {
        match self {
            Self::InSync | Self::Unverified => None,
            Self::StaleBinary | Self::ManifestMismatch => {
                Some(format!("run '{repair}', then start a new session"))
            }
            Self::NewerBinary => Some("upgrade this CLI to match the installed plugin".to_owned()),
        }
    }
}

pub(super) fn versions_json(
    status: VersionStatus,
    binary: Option<&str>,
    manifest: Option<&str>,
    repair: &str,
) -> Value {
    json!({
        "status": status.as_str(), "cli": INSTALLER_VERSION, "binary": binary,
        "manifest": manifest, "remedy": status.remedy(repair),
    })
}

/// The executable and arguments that Antigravity launches for a copied profile, when they are
/// safe to run.
fn trusted_profile_command(
    plugin_dir: &Path,
    opts: &DoctorOptions,
) -> Result<(PathBuf, Vec<String>), String> {
    let files = HostFiles::read(plugin_dir, &repair_command(""));
    files.manifest?;
    files.hooks?;
    let cfg = files.mcp?;
    if opts.require_enabled && is_server_disabled(&cfg) {
        return Err("the server is disabled in mcp_config.json".to_owned());
    }
    let command = match mcp_command(&cfg) {
        None => return Err("mcp_config.json has no server command".to_owned()),
        Some(c)
            if c.contains(['/', '\\']) && !c.contains('$') && is_executable_file(Path::new(c)) =>
        {
            PathBuf::from(c)
        }
        Some(c) if !c.contains(['/', '\\', '$']) => std::env::var("PATH")
            .ok()
            .and_then(|path| find_binary_in_path_sync(c, &path))
            .ok_or_else(|| format!("the configured MCP command '{c}' is not on PATH"))?,
        Some(c) => {
            return Err(format!(
                "the configured MCP command '{c}' is not an executable file"
            ));
        }
    };
    let args = mcp_config::extract_configured_mcp_tools(Some(&cfg)).mcp_raw_args;
    (is_trusted_native_mcp_executable_with_allow(&command, plugin_dir, None, None, None)
        && is_safe_mcp_server_args(&args))
    .then_some((command, args))
    .ok_or_else(|| "refusing to execute an untrusted MCP command".to_owned())
}

/// Inspect one isolated profile and probe the binary it launches.
///
/// A profile linked to the global plugin runs the same file, so it reuses `global_version`.
pub(super) fn inspect_isolated_profile(
    iso: &IsolatedProfile,
    global_dir: &Path,
    global_version: Option<&str>,
    opts: &DoctorOptions,
) -> Value {
    let mut report = agy_cli::inspect_isolated_plugin_dir(iso);
    if report.get("status").and_then(Value::as_str) != Some("ok") {
        return report;
    }
    let same_files = std::fs::canonicalize(&iso.plugin_dir)
        .ok()
        .zip(std::fs::canonicalize(global_dir).ok())
        .is_some_and(|(a, b)| a == b);
    let (binary, error) = if same_files {
        (global_version.map(str::to_owned), None)
    } else {
        match trusted_profile_command(&iso.plugin_dir, opts) {
            Err(reason) => (None, Some(reason)),
            Ok((command, args)) => match agy_cli::verify_mcp_binary_live(&command, &args, None) {
                Ok(probe) => (probe.server_version, None),
                Err(err) => (None, Some(err)),
            },
        }
    };
    let manifest = report.get("version").and_then(Value::as_str);
    let status = VersionStatus::evaluate(binary.as_deref(), manifest);
    let new_status = match (status, &error) {
        (VersionStatus::StaleBinary, _) => "stale",
        (_, Some(_)) => "broken",
        _ => "ok",
    };
    if let Some(obj) = report.as_object_mut() {
        obj.insert("status".into(), json!(new_status));
        obj.insert("binaryVersion".into(), json!(binary));
        obj.insert("versionStatus".into(), json!(status.as_str()));
        if let Some(err) = error {
            obj.insert("reason".into(), json!(err));
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A person can switch the server of one profile off. An update must not see damage there,
    /// because its repair replaces the profile.
    #[cfg(unix)]
    #[test]
    fn a_disabled_profile_is_a_problem_only_for_an_explicit_check()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let program = tmp.path().join("bin").join("agy-fast-mcp");
        fs::create_dir_all(tmp.path().join("bin"))?;
        fs::write(&program, "#!/bin/sh\n")?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
        fs::write(tmp.path().join("plugin.json"), r#"{"name":"agy-fast"}"#)?;
        let hooks = json!({"agy-fast-snapshot": {"SessionStart": [{"command": "x"}]}});
        fs::write(tmp.path().join("hooks.json"), hooks.to_string())?;
        let server = json!({"command": &program, "args": [], "disabled": true});
        let mcp = json!({"mcpServers": {"fast": server}});
        fs::write(tmp.path().join("mcp_config.json"), mcp.to_string())?;

        let check = |require_enabled| {
            let opts = DoctorOptions {
                require_enabled,
                ..DoctorOptions::default()
            };
            trusted_profile_command(tmp.path(), &opts)
        };
        let error = check(true).err().ok_or("doctor accepted it")?;
        assert!(error.contains("disabled"), "{error}");
        assert_eq!(check(false)?.0, program);
        Ok(())
    }

    #[test]
    fn evaluates_every_drift_direction() {
        let cli = INSTALLER_VERSION;
        for (binary, manifest, expect) in [
            (Some(cli), Some(cli), VersionStatus::InSync),
            (Some(cli), None, VersionStatus::InSync),
            (Some("0.0.1"), Some("0.0.1"), VersionStatus::StaleBinary),
            (Some(cli), Some("999.0.0"), VersionStatus::StaleBinary),
            (Some("999.0.0"), Some("999.0.0"), VersionStatus::NewerBinary),
            (Some(cli), Some("0.0.1"), VersionStatus::ManifestMismatch),
            (None, Some(cli), VersionStatus::Unverified),
        ] {
            assert_eq!(
                VersionStatus::evaluate(binary, manifest),
                expect,
                "binary={binary:?} manifest={manifest:?}"
            );
        }
    }
}
