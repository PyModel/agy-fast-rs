//! Budget-enforcing renderer and `ReadSession` delta integration for `context_pack`.

use std::fmt::Write as _;

use crate::tools::read_slices::ReadSlicesResult;
use crate::utils::read_session::ActiveReadSession;
use crate::utils::utf16::{slice_safe_chars, slice_utf8_bytes, utf16_len};

use super::candidates::{CandidateCollection, PackCandidate, SnippetMode};
use super::qubo::{QuboProblem, solve_qubo};
use super::scoring::build_qubo_weights;

const MAX_DISPLAY_QUERY_BYTES: usize = 80;
const MAX_SIGNATURE_DISPLAY_CHARS: usize = 200;
const HEADER_RESERVE_SLACK_BYTES: usize = 180;
const BLOCK_SEPARATOR: &str = "\n\n";

struct RenderedCandidateBlock {
    text: String,
    unchanged_stub: bool,
}

fn format_rev_tag(cand: &PackCandidate) -> String {
    if cand.read_only_utf16 {
        " [read-only]".to_owned()
    } else if !cand.rev.is_empty() {
        format!(" [rev:{}]", cand.rev)
    } else {
        String::new()
    }
}

fn render_candidate_block(
    cand: &PackCandidate,
    session: &mut ActiveReadSession,
) -> RenderedCandidateBlock {
    let rev_tag = format_rev_tag(cand);
    // Coverage belongs to the delivered span, including its signature fallback.
    if session.is_covered(&cand.abs_path, &cand.rev, cand.start_line, cand.end_line) {
        let text = format!(
            "--- {}:{}-{}{rev_tag} [{}] {} ---\nunchanged (L{}-L{} already read in session)",
            cand.path,
            cand.start_line,
            cand.end_line,
            cand.kind,
            cand.name,
            cand.start_line,
            cand.end_line
        );
        return RenderedCandidateBlock {
            text,
            unchanged_stub: true,
        };
    }

    let mut out = format!(
        "--- {}:{}-{}{rev_tag} [{}] {} [{}] ---",
        cand.path,
        cand.start_line,
        cand.end_line,
        cand.kind,
        cand.name,
        cand.mode.as_str()
    );
    match cand.mode {
        SnippetMode::Full => {
            for (offset, line) in cand.lines.iter().enumerate() {
                let line_no = cand.start_line.saturating_add(offset);
                let _ = write!(out, "\n{line_no}: {line}");
            }
        }
        SnippetMode::Signature => {
            let sig = cand.signature.trim();
            let clipped = if utf16_len(sig) > MAX_SIGNATURE_DISPLAY_CHARS {
                format!("{}...", slice_safe_chars(sig, MAX_SIGNATURE_DISPLAY_CHARS))
            } else {
                sig.to_owned()
            };
            let _ = write!(out, "\n{}: {clipped}", cand.start_line);
        }
    }
    RenderedCandidateBlock {
        text: out,
        unchanged_stub: false,
    }
}

fn sanitize_query_label(query: &str, max_bytes: usize) -> String {
    let flat = query.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.len() > max_bytes {
        let prefix_cap = max_bytes.saturating_sub(3);
        format!("{}...", slice_utf8_bytes(&flat, prefix_cap))
    } else {
        flat
    }
}

fn fits_budget(text: &str, budget: usize) -> bool {
    text.len() <= budget && utf16_len(text) <= budget
}

fn format_meta_notes(notes: &[String]) -> String {
    if notes.is_empty() {
        String::new()
    } else {
        format!("; {}", notes.join(", "))
    }
}

/// Solve QUBO packing under `budget` (hard UTF-8 byte & UTF-16 char cap) and
/// record emitted full spans into `ActiveReadSession`.
pub(crate) fn pack_and_render(
    query: &str,
    collection: &CandidateCollection,
    budget: usize,
    read_session: &mut ActiveReadSession,
) -> ReadSlicesResult {
    let query_label = sanitize_query_label(query, MAX_DISPLAY_QUERY_BYTES);
    let mut meta_notes = Vec::new();
    if collection.scan.truncated {
        meta_notes.push("scan capped".to_owned());
    }
    if collection.scan.skipped_candidates > 0 {
        meta_notes.push(format!(
            "skipped {} oversized/unreadable file(s)",
            collection.scan.skipped_candidates
        ));
    }
    if collection.scan.skipped_trailing_whitespace {
        meta_notes.push("skipped paths with trailing whitespace".to_owned());
    }
    if collection.scan.permission_denied {
        meta_notes.push("permission denied for some files or directories".to_owned());
    }
    if collection.dropped_boilerplate > 0 {
        meta_notes.push(format!(
            "{} boilerplate dropped",
            collection.dropped_boilerplate
        ));
    }
    if collection.diffusion_visited > 0 {
        meta_notes.push(format!("{} graph node(s)", collection.diffusion_visited));
    }

    if collection.candidates.is_empty() {
        let note = format_meta_notes(&meta_notes);
        let reason = if collection.dropped_boilerplate > 0 {
            "no snippets remain after filtering"
        } else {
            "no matching code snippets"
        };
        let text = format!(
            "## Context Pack: \"{query_label}\" (0 snippets, 0/{budget}B{note})\n({reason})"
        );
        return ReadSlicesResult {
            text,
            is_error: false,
            all_sections_failed: false,
        };
    }

    let rendered: Vec<RenderedCandidateBlock> = collection
        .candidates
        .iter()
        .map(|cand| render_candidate_block(cand, read_session))
        .collect();
    let unchanged_flags: Vec<bool> = rendered.iter().map(|b| b.unchanged_stub).collect();
    let costs: Vec<usize> = rendered
        .iter()
        .map(|b| b.text.len().saturating_add(BLOCK_SEPARATOR.len()))
        .collect();

    let (unary, pair, duplicate_pairs) =
        build_qubo_weights(&collection.candidates, &unchanged_flags, &collection.graph);

    let header_reserve = query_label
        .len()
        .saturating_add(HEADER_RESERVE_SLACK_BYTES)
        .min(budget.saturating_sub(64));
    let body_budget = budget.saturating_sub(header_reserve);

    let problem = QuboProblem { unary, pair, costs };
    let solution = match solve_qubo(&problem, body_budget) {
        Ok(sol) => sol,
        Err(err) => {
            return ReadSlicesResult {
                text: format!("Error: context pack solver failed: {err}"),
                is_error: true,
                all_sections_failed: true,
            };
        }
    };

    let mut chosen: Vec<usize> = solution.selected;
    chosen.sort_by(|&a, &b| {
        let ca = collection.candidates.get(a);
        let cb = collection.candidates.get(b);
        match (ca, cb) {
            (Some(left), Some(right)) => right
                .relevance
                .total_cmp(&left.relevance)
                .then_with(|| left.path.cmp(&right.path))
                .then_with(|| left.start_line.cmp(&right.start_line)),
            _ => a.cmp(&b),
        }
    });

    // Assemble body and guarantee hard budget (`bytes <= budget` and `utf16 <= budget`).
    let mut emitted_indices: Vec<usize> = Vec::with_capacity(chosen.len());
    let mut body_parts: Vec<&str> = Vec::with_capacity(chosen.len());
    let mut used_body_bytes = 0usize;
    for idx in chosen {
        let Some(block) = rendered.get(idx) else {
            continue;
        };
        let extra = if body_parts.is_empty() {
            block.text.len()
        } else {
            BLOCK_SEPARATOR.len().saturating_add(block.text.len())
        };
        if used_body_bytes.saturating_add(extra) > body_budget {
            continue;
        }
        used_body_bytes = used_body_bytes.saturating_add(extra);
        body_parts.push(&block.text);
        emitted_indices.push(idx);
    }

    if duplicate_pairs > 0 {
        meta_notes.push(format!("{duplicate_pairs} clone pair(s) penalized"));
    }
    if solution.swaps > 0 {
        meta_notes.push(format!("{} 2-opt swap(s)", solution.swaps));
    }
    let meta_suffix = format_meta_notes(&meta_notes);

    let final_text = loop {
        let body = body_parts.join(BLOCK_SEPARATOR);
        let approx_total = query_label
            .len()
            .saturating_add(meta_suffix.len())
            .saturating_add(body.len())
            .saturating_add(48);
        let header = format!(
            "## Context Pack: \"{query_label}\" ({} snippet(s), {}/{budget}B{meta_suffix})",
            emitted_indices.len(),
            approx_total.min(budget)
        );
        let candidate = if body.is_empty() {
            format!("{header}\n(no snippets fit within {budget}B budget)")
        } else {
            format!("{header}\n\n{body}")
        };
        if fits_budget(&candidate, budget) {
            // Re-stamp header with exact final byte size when it stays within budget.
            let exact_header = format!(
                "## Context Pack: \"{query_label}\" ({} snippet(s), {}/{budget}B{meta_suffix})",
                emitted_indices.len(),
                candidate.len()
            );
            let exact = if body.is_empty() {
                format!("{exact_header}\n(no snippets fit within {budget}B budget)")
            } else {
                format!("{exact_header}\n\n{body}")
            };
            break if fits_budget(&exact, budget) {
                exact
            } else {
                candidate
            };
        }
        if body_parts.is_empty() {
            let short_q = sanitize_query_label(query, 32);
            let minimal = format!("## Context Pack: \"{short_q}\" (0 snippet(s), 0/{budget}B)");
            break if fits_budget(&minimal, budget) {
                minimal
            } else {
                format!("## Context Pack (0/{budget}B)")
            };
        }
        body_parts.pop();
        emitted_indices.pop();
    };

    // Record only full, non-stub emitted spans in ReadSession (never signatures or dropped blocks).
    for &idx in &emitted_indices {
        let Some(cand) = collection.candidates.get(idx) else {
            continue;
        };
        let was_stub = rendered.get(idx).is_some_and(|b| b.unchanged_stub);
        if !was_stub && cand.mode == SnippetMode::Full && !cand.rev.is_empty() {
            read_session.record_emitted(&cand.abs_path, &cand.rev, cand.start_line, cand.end_line);
        }
    }

    ReadSlicesResult {
        text: final_text,
        is_error: false,
        all_sections_failed: false,
    }
}
