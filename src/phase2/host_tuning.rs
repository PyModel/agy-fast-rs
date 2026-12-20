//! Active preferences and host limits shared by every tuning advisor.
//!
//! `telemetry summary`, `benchmark suggest`, and `doctor --tune` must see the same state;
//! otherwise they recommend conflicting or already-active settings.

use serde_json::Value;

use super::installer::{agy_cli, config};
use super::telemetry::TelemetryDecisionContext;

#[derive(Debug, Clone, Default)]
pub struct HostTuning {
    pub spill_enabled: Option<bool>,
    pub swarm_rules_enabled: Option<bool>,
    pub rules_profile: Option<String>,
    pub tool_loading: Option<String>,
    /// Eager tools would break an ACP host on this machine, even if loading is lazy now.
    pub acp_eager_unsafe: Option<bool>,
    pub edits_format: Option<String>,
}

impl HostTuning {
    /// State as inspected by `doctor --json`.
    #[must_use]
    pub fn from_doctor_report(report: &Value) -> Self {
        let flag = |path: &str| report.pointer(path).and_then(Value::as_bool);
        let text = |path: &str| {
            report
                .pointer(path)
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        Self {
            spill_enabled: flag("/spillCache/enabled"),
            swarm_rules_enabled: flag("/swarmRules/enabled"),
            rules_profile: text("/rulesProfile/effective"),
            tool_loading: text("/toolLoading/effective"),
            acp_eager_unsafe: flag("/toolLoading/acpEagerUnsafe")
                .or_else(|| flag("/toolLoading/acpEagerRisk")),
            edits_format: text("/hostCompat/editsFormat"),
        }
    }

    /// Effective state (environment, saved config, defaults) without a `doctor` run.
    ///
    /// The `agy` version stays unknown here, so any ACP profile counts as eager-unsafe.
    #[must_use]
    pub fn from_local_config() -> Self {
        let eff = config::resolve_effective_config(&config::load_updater_config_map()).effective;
        let text = |key: &str| eff.get(key).and_then(Value::as_str).map(str::to_owned);
        let flag = |key: &str| eff.get(key).and_then(Value::as_bool);
        let isolated = agy_cli::discover_isolated_plugin_dirs(&config::get_global_plugin_dir());
        let acp = agy_cli::acp_host_present(
            &isolated,
            &config::env_trimmed("AGY_FAST_HOST").unwrap_or_default(),
            Some(&config::get_home_dir().join(".gemini")),
        );
        Self {
            spill_enabled: flag("spill"),
            swarm_rules_enabled: flag("swarmRules"),
            rules_profile: text("rulesProfile"),
            tool_loading: text("toolLoading"),
            acp_eager_unsafe: Some(agy_cli::acp_rejects_eager_tools(acp, None)),
            edits_format: text("editsFormat"),
        }
    }

    #[must_use]
    pub fn decision_context<'a>(&'a self, target_flag: &'a str) -> TelemetryDecisionContext<'a> {
        TelemetryDecisionContext {
            spill_enabled: self.spill_enabled,
            tool_loading: self.tool_loading.as_deref(),
            acp_eager_risk: self.acp_eager_unsafe,
            edits_format: self.edits_format.as_deref(),
            target_flag,
        }
    }
}
