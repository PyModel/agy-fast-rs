//! QUBO token-budgeted context packing (`read_slices.pack` and `--cli pack`).
//!
//! Combines Phase 1 dedup/clone signals, Phase 2 `ReadSession` delta tracking,
//! Phase 3 code-aware BM25 + RRF lexical ranking, and Phase 4 CSR call-graph
//! `hk-relax` diffusion into a single budget-strict context window.

pub(crate) mod candidates;
pub(crate) mod qubo;
pub(crate) mod render;
pub(crate) mod scoring;

use std::path::Path;

use crate::tools::read_slices::ReadSlicesResult;
use crate::utils::output_filter::{DEFAULT_INLINE_MAX_BYTES, truncate_with_byte_notice};
use crate::utils::utf16::js_trim;

/// Parsed `pack` option for `read_slices` (`{ query, path?, maxChars? }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PackRequest {
    pub(crate) query: String,
    pub(crate) path: Option<String>,
    pub(crate) max_chars: Option<usize>,
}

/// Execute QUBO token-budgeted context packing under `base_cwd`.
#[must_use]
pub(crate) fn run_context_pack(
    base_cwd: &Path,
    request: &PackRequest,
    max_chars: usize,
    session: &mut crate::utils::read_session::ActiveReadSession,
) -> ReadSlicesResult {
    let trimmed_query = js_trim(&request.query);
    if trimmed_query.is_empty() {
        return ReadSlicesResult {
            text: "Error: 'pack.query' must be a non-empty search query.".to_owned(),
            is_error: true,
            all_sections_failed: true,
        };
    }

    let budget = max_chars.clamp(500, DEFAULT_INLINE_MAX_BYTES);
    let collection =
        match candidates::collect_candidates(base_cwd, trimmed_query, request.path.as_deref()) {
            Ok(col) => col,
            Err(msg) => {
                if msg.len() > budget {
                    crate::utils::telemetry::record_wire_clamped();
                }
                return ReadSlicesResult {
                    text: truncate_with_byte_notice(&msg, budget),
                    is_error: true,
                    all_sections_failed: true,
                };
            }
        };

    render::pack_and_render(trimmed_query, &collection, budget, session)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn pack_path_errors_respect_the_byte_budget() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        for path in ["a".repeat(600), "文".repeat(300)] {
            let args = json!({"pack":{"query":"missing","path":path,"maxChars":500}});
            let result = crate::tools::read_slices::run_read_slices_detailed(
                args.as_object().ok_or("invalid fixture")?,
                dir.path(),
            );
            assert!(result.is_error && result.all_sections_failed);
            assert!(result.text.starts_with("Error:"));
            assert!(result.text.len() <= 500, "{} bytes", result.text.len());
        }
        Ok(())
    }
}
