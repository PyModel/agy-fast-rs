//! Shared utility modules for `agy-fast`.

pub mod arg_validation;
pub(crate) mod cli_skills;
pub mod code_tokens;
pub mod env_flags;
pub mod error_hydrate;
pub mod exec_utils;
pub mod fs_utils;
pub mod fuzzy_match;
pub mod gitignore;
pub mod host_compat;
pub mod mcp_cwd;
pub mod output_filter;
pub(crate) mod plan_mode;
pub(crate) mod read_session;
pub(crate) mod revision;
pub mod rules_profile;
pub(crate) mod saved_settings;
pub mod session_workspace;
pub mod snapshot;
pub mod spill;
pub mod swarm_rules;
pub mod symbol_shorthand;
pub mod telemetry;
pub mod trigram;
pub mod utf16;
pub mod workspace_cache;
