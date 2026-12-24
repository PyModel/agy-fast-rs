//! Near-duplicate collapsing (`dedup`), low-entropy boilerplate detection, and
//! noisy-path grouping (`groupNoisy`) for `batch_search` (and Phase 5 context packing).

mod classify;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::time::Instant;

use super::content::{FileMatches, SearchLine};

#[cfg(test)]
pub(crate) use classify::is_test_path;
pub(crate) use classify::{has_generated_header, is_generated_path, is_low_entropy, is_noisy_path};
pub use classify::{jaccard_similarity, tokenize_code_snippet};

/// Minimum Jaccard token similarity required to collapse two matching snippets.
pub(crate) const JACCARD_THRESHOLD: f64 = 0.6;

/// Maximum similar locations listed inline beneath a canonical match.
const MAX_INLINE_SIMILAR_LOCATIONS: usize = 12;

/// True when a file is considered noisy by path convention or generated-file header.
#[must_use]
pub(crate) fn is_noisy_file(file: &FileMatches) -> bool {
    file.is_generated_header || is_noisy_path(&file.file)
}

/// Formats the standard noisy-group divider heading.
#[must_use]
pub(crate) fn format_noisy_divider(noisy_hits: usize, noisy_files: usize) -> String {
    format!("\n--- tests / mocks / generated: {noisy_hits} hit(s) in {noisy_files} file(s) ---")
}

/// One file's prepared match lines plus optional inline per-line dedup notes,
/// per-line collapsed duplicate counts, collapsed match line numbers (used as context
/// anchors by the renderer), and noisy-group divider heading.
pub(super) struct PreparedFileMatches {
    pub(super) file: FileMatches,
    pub(super) line_notes: HashMap<usize, String>,
    pub(super) line_similar_counts: HashMap<usize, usize>,
    pub(super) collapsed_match_lines: BTreeSet<usize>,
    pub(super) group_divider: Option<String>,
}

/// Summary of dedup/grouping actions applied to a content search result.
pub(super) struct PreparedMatchSet {
    pub(super) files: Vec<PreparedFileMatches>,
    pub(super) collapsed_duplicates: usize,
    pub(super) dedup_skipped_budget: bool,
}

/// Reorders `files` so production source files precede noisy test/mock/generated
/// files while preserving relative order inside each partition.
pub(super) fn partition_noisy_files(files: &[FileMatches]) -> (Vec<FileMatches>, usize, usize) {
    let mut source = Vec::with_capacity(files.len());
    let mut noisy = Vec::new();
    let mut noisy_hits = 0usize;
    for file in files {
        if is_noisy_file(file) {
            noisy_hits += file.lines.iter().filter(|l| l.is_match).count();
            noisy.push(file.clone());
        } else {
            source.push(file.clone());
        }
    }
    let noisy_files = noisy.len();
    source.extend(noisy);
    (source, noisy_hits, noisy_files)
}

#[derive(Hash, PartialEq, Eq)]
enum IndexKey {
    Token(String),
    ExactLine(String),
}

struct DedupCandidate {
    file_idx: usize,
    file_path: String,
    line: SearchLine,
    noisy: bool,
    low_signal: bool,
    tokens: BTreeSet<String>,
}

struct CollapsedGroup {
    canonical: DedupCandidate,
    similar: Vec<(String, usize)>,
}

fn candidate_similarity(left: &DedupCandidate, right: &DedupCandidate) -> f64 {
    if left.tokens.is_empty() || right.tokens.is_empty() {
        if left.tokens.is_empty()
            && right.tokens.is_empty()
            && left.line.text.trim() == right.line.text.trim()
        {
            return 1.0;
        }
        return 0.0;
    }
    jaccard_similarity(&left.tokens, &right.tokens)
}

fn index_keys(candidate: &DedupCandidate) -> Vec<IndexKey> {
    if candidate.tokens.is_empty() {
        vec![IndexKey::ExactLine(candidate.line.text.trim().to_owned())]
    } else {
        candidate
            .tokens
            .iter()
            .cloned()
            .map(IndexKey::Token)
            .collect()
    }
}

fn format_line_note(low_signal: bool, similar: &[(String, usize)]) -> Option<String> {
    if !low_signal && similar.is_empty() {
        return None;
    }
    let mut note = String::new();
    if low_signal {
        note.push_str(" [low-signal]");
    }
    if !similar.is_empty() {
        let shown: Vec<String> = similar
            .iter()
            .take(MAX_INLINE_SIMILAR_LOCATIONS)
            .map(|(path, line)| format!("{path}:{line}"))
            .collect();
        let overflow = similar.len().saturating_sub(MAX_INLINE_SIMILAR_LOCATIONS);
        let suffix = if overflow > 0 {
            format!(", ... (+{overflow} more)")
        } else {
            String::new()
        };
        let _ = write!(
            note,
            "\n    + {} similar: {}{suffix}",
            similar.len(),
            shown.join(", ")
        );
    }
    Some(note)
}

/// Check remaining call deadline every N items during dedup work to keep overhead
/// negligible while preventing dedup from stalling sibling batch queries.
const DEADLINE_CHECK_STRIDE: usize = 32;

fn deadline_expired(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

/// Applies optional near-duplicate collapsing (`dedup`) and noisy-path grouping
/// (`group_noisy`) while preserving only context lines attached to surviving matches.
/// When `deadline` is reached before or during deduplication, falls back cleanly to
/// un-deduplicated (optionally grouped) output with `dedup_skipped_budget = true`.
pub(super) fn prepare_match_set(
    files: &[FileMatches],
    dedup: bool,
    group_noisy: bool,
    context_lines: usize,
    deadline: Option<Instant>,
) -> PreparedMatchSet {
    if !dedup {
        return prepare_grouped_only(files, group_noisy, false);
    }
    if deadline_expired(deadline) {
        return prepare_grouped_only(files, group_noisy, true);
    }

    let mut context_by_file: Vec<HashMap<usize, SearchLine>> = Vec::with_capacity(files.len());
    let mut candidates = Vec::new();
    let mut inspected = 0usize;
    for (file_idx, file) in files.iter().enumerate() {
        let mut ctx_map = HashMap::new();
        let noisy = is_noisy_file(file);
        let generated = file.is_generated_header || is_generated_path(&file.file);
        for line in &file.lines {
            if line.is_match {
                if inspected.is_multiple_of(DEADLINE_CHECK_STRIDE) && deadline_expired(deadline) {
                    return prepare_grouped_only(files, group_noisy, true);
                }
                inspected += 1;
                let low_signal = generated || is_low_entropy(&line.text);
                let tokens = tokenize_code_snippet(&line.text);
                candidates.push(DedupCandidate {
                    file_idx,
                    file_path: file.file.clone(),
                    line: line.clone(),
                    noisy,
                    low_signal,
                    tokens,
                });
            } else {
                ctx_map.insert(line.line_number, line.clone());
            }
        }
        context_by_file.push(ctx_map);
    }

    // Stable sort keeps production, high-signal matches ahead of noisy/boilerplate
    // matches so source hits always win as canonical representatives regardless of
    // whether `groupNoisy` output grouping is enabled.
    candidates.sort_by_key(|c| (c.noisy, c.low_signal));

    let mut groups: Vec<CollapsedGroup> = Vec::new();
    let mut inverted: HashMap<IndexKey, Vec<usize>> = HashMap::new();
    let mut collapsed_lines_by_file: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); files.len()];
    let mut collapsed_duplicates = 0usize;

    for candidate in candidates {
        if deadline_expired(deadline) {
            return prepare_grouped_only(files, group_noisy, true);
        }
        let keys = index_keys(&candidate);
        let mut nearby = BTreeSet::new();
        for key in &keys {
            if let Some(group_indices) = inverted.get(key) {
                nearby.extend(group_indices.iter().copied());
            }
        }

        let mut best: Option<(usize, f64)> = None;
        for group_idx in nearby {
            let Some(group) = groups.get(group_idx) else {
                continue;
            };
            let sim = candidate_similarity(&candidate, &group.canonical);
            if sim < JACCARD_THRESHOLD {
                continue;
            }
            if best.is_none_or(|(best_idx, best_sim)| {
                sim > best_sim || ((sim - best_sim).abs() <= f64::EPSILON && group_idx < best_idx)
            }) {
                best = Some((group_idx, sim));
            }
        }

        if let Some((group_idx, _)) = best {
            if let Some(group) = groups.get_mut(group_idx) {
                if let Some(collapsed_set) = collapsed_lines_by_file.get_mut(candidate.file_idx) {
                    collapsed_set.insert(candidate.line.line_number);
                }
                group
                    .similar
                    .push((candidate.file_path, candidate.line.line_number));
                collapsed_duplicates += 1;
            }
        } else {
            let group_idx = groups.len();
            for key in keys {
                inverted.entry(key).or_default().push(group_idx);
            }
            groups.push(CollapsedGroup {
                canonical: candidate,
                similar: Vec::new(),
            });
        }
    }

    assemble_prepared_files(
        files,
        &context_by_file,
        &collapsed_lines_by_file,
        groups,
        group_noisy,
        context_lines,
        collapsed_duplicates,
    )
}

fn prepare_grouped_only(
    files: &[FileMatches],
    group_noisy: bool,
    dedup_skipped_budget: bool,
) -> PreparedMatchSet {
    if !group_noisy {
        return PreparedMatchSet {
            files: files
                .iter()
                .map(|file| PreparedFileMatches {
                    file: file.clone(),
                    line_notes: HashMap::new(),
                    line_similar_counts: HashMap::new(),
                    collapsed_match_lines: BTreeSet::new(),
                    group_divider: None,
                })
                .collect(),
            collapsed_duplicates: 0,
            dedup_skipped_budget,
        };
    }

    let (ordered, noisy_hits, noisy_files) = partition_noisy_files(files);
    let source_count = ordered.len().saturating_sub(noisy_files);
    let mut prepared = Vec::with_capacity(ordered.len());
    for (idx, file) in ordered.into_iter().enumerate() {
        let group_divider = if noisy_files > 0 && idx == source_count {
            Some(format_noisy_divider(noisy_hits, noisy_files))
        } else {
            None
        };
        prepared.push(PreparedFileMatches {
            file,
            line_notes: HashMap::new(),
            line_similar_counts: HashMap::new(),
            collapsed_match_lines: BTreeSet::new(),
            group_divider,
        });
    }
    PreparedMatchSet {
        files: prepared,
        collapsed_duplicates: 0,
        dedup_skipped_budget,
    }
}

struct FileBucket {
    file_idx: usize,
    tier_noisy: bool,
    all_low_signal: bool,
    entries: Vec<(SearchLine, Option<String>, usize)>,
}

fn assemble_prepared_files(
    original_files: &[FileMatches],
    context_by_file: &[HashMap<usize, SearchLine>],
    collapsed_lines_by_file: &[BTreeSet<usize>],
    groups: Vec<CollapsedGroup>,
    group_noisy: bool,
    context_lines: usize,
    collapsed_duplicates: usize,
) -> PreparedMatchSet {
    let mut file_buckets: Vec<FileBucket> = Vec::new();
    let mut bucket_index: HashMap<(usize, bool), usize> = HashMap::new();

    for group in groups {
        let tier_noisy = group_noisy && group.canonical.noisy;
        let file_idx = group.canonical.file_idx;
        let similar_count = group.similar.len();
        let note = format_line_note(group.canonical.low_signal, &group.similar);
        let key = (file_idx, tier_noisy);
        if let Some(&pos) = bucket_index.get(&key) {
            if let Some(bucket) = file_buckets.get_mut(pos) {
                bucket.all_low_signal &= group.canonical.low_signal;
                bucket
                    .entries
                    .push((group.canonical.line, note, similar_count));
            }
        } else {
            let pos = file_buckets.len();
            bucket_index.insert(key, pos);
            file_buckets.push(FileBucket {
                file_idx,
                tier_noisy,
                all_low_signal: group.canonical.low_signal,
                entries: vec![(group.canonical.line, note, similar_count)],
            });
        }
    }

    // Order buckets: grouped noisy files last (only when `group_noisy` is true), normal-signal
    // files ahead of pure low-signal files, preserving original file order within each tier.
    file_buckets.sort_by_key(|b| (b.tier_noisy, b.all_low_signal, b.file_idx));

    let mut noisy_hits = 0usize;
    let mut noisy_files = 0usize;
    for bucket in &file_buckets {
        if bucket.tier_noisy {
            noisy_files += 1;
            noisy_hits += bucket.entries.len();
        }
    }

    let mut prepared = Vec::with_capacity(file_buckets.len());
    let mut emitted_noisy_divider = false;

    for mut bucket in file_buckets {
        let Some(orig) = original_files.get(bucket.file_idx) else {
            continue;
        };
        bucket.entries.sort_by_key(|(line, _, _)| line.line_number);

        let mut line_notes = HashMap::new();
        let mut line_similar_counts = HashMap::new();
        let mut match_line_nums = HashSet::new();
        let mut lines = Vec::with_capacity(bucket.entries.len());
        for (line, note, similar_count) in bucket.entries {
            match_line_nums.insert(line.line_number);
            if let Some(text) = note {
                line_notes.insert(line.line_number, text);
            }
            if similar_count > 0 {
                line_similar_counts.insert(line.line_number, similar_count);
            }
            lines.push(line);
        }

        // Only re-attach context lines within `context_lines` of a surviving match so
        // orphaned context around collapsed duplicate matches is never leaked.
        if context_lines > 0
            && let Some(ctx_map) = context_by_file.get(bucket.file_idx)
        {
            for (&ctx_ln, ctx_line) in ctx_map {
                if !match_line_nums.contains(&ctx_ln)
                    && match_line_nums
                        .iter()
                        .any(|&match_ln| ctx_ln.abs_diff(match_ln) <= context_lines)
                {
                    lines.push(ctx_line.clone());
                }
            }
            lines.sort_by_key(|line| line.line_number);
        }

        let group_divider = if bucket.tier_noisy && !emitted_noisy_divider {
            emitted_noisy_divider = true;
            Some(format_noisy_divider(noisy_hits, noisy_files))
        } else {
            None
        };

        let collapsed_match_lines = collapsed_lines_by_file
            .get(bucket.file_idx)
            .cloned()
            .unwrap_or_default();

        prepared.push(PreparedFileMatches {
            file: FileMatches {
                file: orig.file.clone(),
                lines,
                count: orig.count,
                encoding: orig.encoding,
                is_generated_header: orig.is_generated_header,
            },
            line_notes,
            line_similar_counts,
            collapsed_match_lines,
            group_divider,
        });
    }

    PreparedMatchSet {
        files: prepared,
        collapsed_duplicates,
        dedup_skipped_budget: false,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn mk_match(line_number: usize, text: &str) -> SearchLine {
        SearchLine {
            line_number,
            text: text.to_owned(),
            is_match: true,
            match_start: Some(0),
            match_end: None,
        }
    }

    fn mk_ctx(line_number: usize, text: &str) -> SearchLine {
        SearchLine {
            line_number,
            text: text.to_owned(),
            is_match: false,
            match_start: None,
            match_end: None,
        }
    }

    fn mk_file(path: &str, lines: Vec<SearchLine>) -> FileMatches {
        FileMatches {
            file: path.to_owned(),
            lines,
            count: None,
            encoding: None,
            is_generated_header: false,
        }
    }

    #[test]
    fn tokenizes_and_classifies_paths_and_headers() {
        let toks = tokenize_code_snippet("let HTTPServer = build_http_client(42);");
        assert!(toks.contains("http") && toks.contains("server") && !toks.contains("let"));
        assert!(is_low_entropy(
            "// ----------------------------------------------------------------"
        ));
        assert!(!is_low_entropy("let total = compute_total(items, cfg);"));
        assert!(is_generated_path("src/api.pb.go") && !is_generated_path("src/generator.rs"));
        assert!(is_test_path("pkg/auth_test.go") && !is_test_path("src/contest.rs"));
        assert!(!is_test_path("src/Contest.java"));
        assert!(!is_test_path("src/Contest.kt"));
        assert!(!is_test_path("src/Latest.cs"));
        assert!(!is_test_path("src/CONTEST.java"));
        assert!(is_test_path("src/OrderTest.java"));
        assert!(is_test_path("src/OrderTests.kt"));
        assert!(is_test_path("src/AuthSpec.cs"));
        assert!(is_test_path("src/Test.java"));
        assert!(is_test_path("src/order_test.java"));
        assert!(is_noisy_path("src/mocks/client.rs") && !is_noisy_path("src/client.rs"));
        assert!(has_generated_header(
            "pkg/pb.go",
            "// Code generated by protoc-gen-go. DO NOT EDIT.\npackage pb\n"
        ));
        assert!(has_generated_header(
            "src/schema.rs",
            "/*\n * Auto-generated by schema tool\n */\npub struct S;\n"
        ));
        assert!(has_generated_header(
            "scripts/build.py",
            "#!/usr/bin/env python3\n# @generated\ndef build(): pass\n"
        ));
        assert!(has_generated_header(
            "src/a.xml",
            "<?xml version=\"1.0\"\n encoding=\"UTF-8\"?>\n<!-- Code generated by tool -->\n<root/>\n"
        ));
        assert!(has_generated_header(
            "src/a.php",
            "<?php\n// Code generated by tool. DO NOT EDIT.\nfunction run() {}\n"
        ));
        assert!(has_generated_header(
            "src/b.php",
            "<?php /* @generated */ function run() {}\n"
        ));
        assert!(has_generated_header(
            "src/gen.css",
            "/* Code generated by tool */\n#app { color: red; }\n"
        ));
        assert!(!has_generated_header(
            "src/app.css",
            "#app {\n    /* do not edit this declaration */\n    color: red;\n}\n"
        ));
        assert!(!has_generated_header(
            "src/body.php",
            "<?php\nfunction run() {\n    // Code generated by server\n}\n"
        ));
        assert!(!has_generated_header(
            "src/attr.php",
            "<?php\n#[AllowDynamicProperties]\n// Code generated by server\nclass A {}\n"
        ));
        assert!(!has_generated_header(
            "src/hand.rs",
            "pub fn generated_by_hand() {}\n"
        ));
        assert!(!has_generated_header(
            "src/lib.rs",
            "#![allow(dead_code)]\n// generated by server\n"
        ));
        assert!(!has_generated_header(
            "src/server.rs",
            "pub fn run() {\n    // This value is generated by the server.\n    target();\n}\n"
        ));
        assert!(!has_generated_header(
            "src/main.c",
            "#include <stdio.h>\n// generated by server\nint main() { return 0; }\n"
        ));
        // CMake/Nim/Python `#` comments starting with `#[` are comments, not PHP 8 attributes.
        assert!(has_generated_header(
            "CMakeLists.txt",
            "#[[ Code generated by tool. DO NOT EDIT. ]]\nproject(demo)\n"
        ));
        assert!(has_generated_header(
            "src/gen.nim",
            "#[ Code generated by tool. DO NOT EDIT. ]#\n"
        ));
        assert!(has_generated_header(
            "scripts/gen.py",
            "#[header]\n# @generated\ndef main(): pass\n"
        ));
        // Extensionless shebang scripts infer comment/preamble syntax from their interpreter.
        assert!(has_generated_header(
            "bin/deploy",
            "#!/usr/bin/env bash\n# Code generated by tool. DO NOT EDIT.\nset -e\n"
        ));
        assert!(has_generated_header(
            "scripts/build",
            "#!/usr/bin/env -S python3 -u\n# @generated\n"
        ));
        assert!(has_generated_header(
            "bin/console",
            "#!/usr/bin/env php\n<?php\n// @generated\n"
        ));
        assert!(has_generated_header(
            "bin/run-lua",
            "#!/usr/bin/env lua5.4\n-- Code generated by tool. DO NOT EDIT.\n"
        ));
        // YAML leading directives and document markers (`---`).
        assert!(has_generated_header(
            "manifests/deploy.yaml",
            "%YAML 1.2\n---\n# Code generated by controller-gen. DO NOT EDIT.\napiVersion: v1\n"
        ));
        assert!(has_generated_header(
            "k8s/crd.yml",
            "--- # @generated\napiVersion: v1\n"
        ));
        assert!(!has_generated_header(
            "manifests/hand.yaml",
            "---\napiVersion: v1\n# generated by hand\n"
        ));
        // PHP/PHTML output mode before `<?php` ignores `#`, `//`, `/*`, but allows HTML preamble.
        assert!(!has_generated_header(
            "views/report.phtml",
            "# Report generated by admin\n<div><?= $body ?></div>\n"
        ));
        assert!(!has_generated_header(
            "views/inline_slash.phtml",
            "// Report generated by admin\n<?php echo 1;\n"
        ));
        assert!(!has_generated_header(
            "views/inline_block.phtml",
            "/* Report generated by admin */\n<?php echo 1;\n"
        ));
        assert!(!has_generated_header(
            "views/page.php",
            "#app { color: red; }\n<?php\n// generated by server\n"
        ));
        assert!(has_generated_header(
            "views/layout.phtml",
            "<!DOCTYPE html>\n<!-- Code generated by template tool. DO NOT EDIT. -->\n<div><?= $body ?></div>\n"
        ));
        // PHP `?>` closes single-line `//` and `#` comments and exits PHP mode before literal output.
        assert!(!has_generated_header(
            "views/template.php",
            "<?php // bootstrap ?>\n# Report generated by admin\n<div>needle</div>\n"
        ));
        assert!(!has_generated_header(
            "views/hash_close.php",
            "<?php # bootstrap ?>\n# Report generated by admin\n<div>needle</div>\n"
        ));
        assert!(!has_generated_header(
            "views/inline_after_close.php",
            "<?php // bootstrap ?>// Code generated by admin\n"
        ));
        assert!(has_generated_header(
            "views/gen_slash.php",
            "<?php // Code generated by tool. DO NOT EDIT. ?>\n<div>needle</div>\n"
        ));
        assert!(has_generated_header(
            "views/gen_hash.php",
            "<?php # @generated ?>\n<div>needle</div>\n"
        ));
        assert!(has_generated_header(
            "src/parser.rs",
            "// Strip <?xml ... ?> declarations\n// @generated\npub fn parse() {}\n"
        ));
        // GDScript, GraphQL schemas, and suffixed Dockerfiles/Containerfiles use `#` comments.
        assert!(has_generated_header(
            "src/a.gd",
            "# @generated\nextends Node\n"
        ));
        assert!(!has_generated_header(
            "src/hand.gd",
            "extends Node\n# @generated\n"
        ));
        assert!(has_generated_header(
            "schema/api.graphqls",
            "# Code generated by schema-gen. DO NOT EDIT.\ntype Query { ok: Boolean }\n"
        ));
        assert!(has_generated_header(
            "docker/Dockerfile.prod",
            "# Code generated by build-gen. DO NOT EDIT.\nFROM scratch\n"
        ));
        assert!(has_generated_header(
            "docker/app.containerfile",
            "# @generated\nFROM scratch\n"
        ));
        // XML internal DTD subsets preserve `<!DOCTYPE ... [ ... ]>` across nested `>` and quotes.
        assert!(has_generated_header(
            "assets/icon.svg",
            "<?xml version=\"1.0\"?>\n<!DOCTYPE svg [\n  <!ENTITY ns_svg \"http://www.w3.org/2000/svg\">\n  <!ENTITY gt \"]>\">\n]>\n<!-- Code generated by tool. DO NOT EDIT. -->\n<svg/>\n"
        ));
    }

    #[test]
    fn collapses_near_duplicates_and_drops_orphaned_context() {
        let files = vec![
            mk_file(
                "generated/client.rs",
                vec![mk_match(2, "let user = make_user(1);")],
            ),
            mk_file(
                "src/app.rs",
                vec![
                    mk_ctx(9, "// surviving context before"),
                    mk_match(10, "let user = make_user(2);"),
                    mk_ctx(11, "// surviving context after"),
                    mk_ctx(49, "// orphaned context before"),
                    mk_match(50, "let user = make_user(9);"),
                    mk_ctx(51, "// orphaned context after"),
                ],
            ),
            mk_file(
                "tests/app_test.rs",
                vec![mk_match(5, "let user = make_user(3);")],
            ),
        ];

        let prepared = prepare_match_set(&files, true, true, 1, None);
        assert!(!prepared.dedup_skipped_budget);
        assert_eq!(prepared.collapsed_duplicates, 3);
        assert_eq!(prepared.files.len(), 1);
        let nums: Vec<usize> = prepared.files[0]
            .file
            .lines
            .iter()
            .map(|l| l.line_number)
            .collect();
        assert_eq!(nums, vec![9, 10, 11]);
        assert_eq!(prepared.files[0].line_similar_counts.get(&10), Some(&3));
        assert!(prepared.files[0].collapsed_match_lines.contains(&50));
    }

    #[test]
    fn prefers_production_over_test_when_group_noisy_is_false_and_respects_deadline() {
        let files = vec![
            mk_file(
                "__tests__/a.rs",
                vec![mk_match(2, "let user = build_auth_user(1);")],
            ),
            mk_file(
                "src/z.rs",
                vec![mk_match(4, "let user = build_auth_user(2);")],
            ),
        ];
        let prepared = prepare_match_set(&files, true, false, 0, None);
        assert_eq!(prepared.collapsed_duplicates, 1);
        assert_eq!(prepared.files.len(), 1);
        assert_eq!(prepared.files[0].file.file, "src/z.rs");
        assert!(prepared.files[0].group_divider.is_none());

        // Expired call deadline skips dedup cleanly without dropping any matches.
        let expired = Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        let skipped = prepare_match_set(&files, true, false, 0, Some(expired));
        assert!(skipped.dedup_skipped_budget);
        assert_eq!(skipped.collapsed_duplicates, 0);
        assert_eq!(skipped.files.len(), 2);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn prop_jaccard_is_symmetric_bounded_and_reflexive(
            a in "[a-zA-Z0-9_ ]{0,48}",
            b in "[a-zA-Z0-9_ ]{0,48}",
        ) {
            let ta = tokenize_code_snippet(&a);
            let tb = tokenize_code_snippet(&b);
            let ab = jaccard_similarity(&ta, &tb);
            let ba = jaccard_similarity(&tb, &ta);
            prop_assert!((0.0..=1.0).contains(&ab));
            prop_assert!((ab - ba).abs() <= 1e-12);
            if !ta.is_empty() {
                prop_assert!((jaccard_similarity(&ta, &ta) - 1.0).abs() <= 1e-12);
            }
        }

        #[test]
        fn prop_prepare_match_set_is_deterministic_and_conserves_matches(
            snippets in prop::collection::vec(
                prop::sample::select(vec![
                    "let user = build_auth_user(alpha);",
                    "let user = build_auth_user(beta);",
                    "let token = verify_signed_session(ctx);",
                    "return compute_invoice_total(items);",
                    "///",
                ]),
                1..12,
            ),
            group_noisy in any::<bool>(),
        ) {
            let files: Vec<FileMatches> = snippets
                .iter()
                .enumerate()
                .map(|(i, text)| {
                    let path = if i % 3 == 0 {
                        format!("tests/t{i}_test.rs")
                    } else {
                        format!("src/m{i}.rs")
                    };
                    mk_file(&path, vec![mk_match(i + 1, text)])
                })
                .collect();
            let first = prepare_match_set(&files, true, group_noisy, 0, None);
            let second = prepare_match_set(&files, true, group_noisy, 0, None);
            let surviving: usize = first
                .files
                .iter()
                .flat_map(|f| f.file.lines.iter())
                .filter(|l| l.is_match)
                .count();
            prop_assert_eq!(surviving + first.collapsed_duplicates, snippets.len());
            prop_assert_eq!(first.collapsed_duplicates, second.collapsed_duplicates);
            let paths_a: Vec<&str> = first.files.iter().map(|f| f.file.file.as_str()).collect();
            let paths_b: Vec<&str> = second.files.iter().map(|f| f.file.file.as_str()).collect();
            prop_assert_eq!(paths_a, paths_b);
        }
    }
}
