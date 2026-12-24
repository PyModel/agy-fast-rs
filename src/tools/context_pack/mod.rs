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

    let collection =
        match candidates::collect_candidates(base_cwd, trimmed_query, request.path.as_deref()) {
            Ok(col) => col,
            Err(msg) => {
                return ReadSlicesResult {
                    text: msg,
                    is_error: true,
                    all_sections_failed: true,
                };
            }
        };

    render::pack_and_render(trimmed_query, &collection, max_chars, session)
}
