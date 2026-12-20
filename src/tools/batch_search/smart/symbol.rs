use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use regex::{Regex, RegexBuilder};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::outliners::{SymbolEntry, extract_symbols_from_lines};
use crate::utils::fs_utils::{
    DecodeTextBufferOptions, decode_text_buffer, fingerprint_from_meta, resolve_path,
};
use crate::utils::utf16::{js_trim, slice_safe_chars, utf16_len};
use crate::utils::workspace_cache::{
    content_sha256, get_cached_outline_with_hash, set_cached_outline_with_hash,
};

use super::super::content::FileMatches;
use super::super::format::{MAX_SEARCH_LINE_CHARS, format_line_snippet};
use super::{
    C_EXTS, CTRL_KEYWORDS, MAX_ENC_LINES, MAX_ENCLOSING_CONCURRENCY, MAX_ENCLOSING_FILES,
    MAX_FILE_BYTES, RenderedSmartSection, STMT_KW_RE, SYMBOL_CAP_NO_DEFS_NOTE, SYMBOL_SCAN_CAP,
    SymbolBucket, build_symbol_regex_pattern_ascii, is_comment_line, is_test_file_path,
    posix_extname,
};

struct SymbolClassifier {
    imp_exp_re: Option<Regex>,
    def_res: Vec<Regex>,
    bare_method_re: Option<Regex>,
    c_method_re: Option<Regex>,
    is_ctrl: bool,
}

impl SymbolClassifier {
    fn new(symbol: &str, case_sensitive: bool) -> Self {
        let s = build_symbol_regex_pattern_ascii(symbol);
        let mod_kw = "(?:public|private|protected|internal|static|final|abstract|sealed|partial|readonly|virtual|override|async|synchronized|inline|constexpr|explicit|extern|friend|get|set)";
        let compile = |pat: String| -> Option<Regex> {
            RegexBuilder::new(&pat)
                .case_insensitive(!case_sensitive)
                .build()
                .ok()
        };
        let imp_exp_re = compile(format!(
            r"^(?:import(?-u:\b)|export\s+(?:type\s+)?\{{|export\s+\*|export\s+default\s+{s}(?:[^A-Za-z0-9_$]|$)|from\s+\S+\s+import(?-u:\b)|(?:pub(?:\([^)]*\))?\s+)?use\s+|(?:module\.)?exports(?:\.[A-Za-z0-9_$]+)?\s*=)|(?-u:\b)require\s*\("
        ));
        let def_pats = [
            format!(r"^#\s*define\s+{s}(?:\s|$|\()"),
            format!(
                r"^(?:export\s+(?:default\s+)?)?(?:declare\s+)?(?:abstract\s+)?(?:async\s+)?(?:function\s*\*?|class|interface|type|(?:const\s+)?enum|namespace)\s+{s}(?:\s|[<(={{:;]|$)"
            ),
            format!(
                r"^(?:export\s+)?(?:declare\s+)?(?:const|let|var)\s+{s}\s*(?::[^=]+)?=(?:[^=]|$)"
            ),
            format!(r"^(?:{mod_kw}\s+)+\*?{s}\s*(?:<[^>]*>)?\s*\("),
            format!(r"^(?:(?:async\s+)?def\s+{s}\s*\(|class\s+{s}\s*(?:\(|:))"),
            format!(
                r"^(?:func\s+(?:\([^)]*\)\s*)?{s}\s*(?:\[[^\]]*\])?\s*\(|type\s+{s}(?:\s|\[|$))"
            ),
            format!(
                r#"^(?:pub(?:\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern(?:\s+"[^"]*")?\s+)?(?:fn|struct|enum|trait|type|mod|macro_rules!)\s+{s}(?:\s|[<({{:;!]|$)"#
            ),
            format!(
                r"^(?:(?:{mod_kw}|template\s*<[^>]*>)\s+)*(?:class|interface|struct|enum|record)\s+{s}(?:\s|[<:{{;]|$)"
            ),
            format!(
                r"^{mod_kw}\s+[A-Za-z0-9_:<>,\s*&\[\]?~]+\s+(?:[A-Za-z_][A-Za-z0-9_:]*::)?{s}\s*(?:<[^>]*>)?\s*\("
            ),
        ];
        let def_res: Vec<Regex> = def_pats.into_iter().filter_map(compile).collect();
        let bare_method_re = compile(format!(
            r"^\*?{s}\s*(?:<[^>]*>)?\s*\([^)]*\)\s*(?::[^{{;]+)?\s*\{{"
        ));
        let c_method_re = compile(format!(
            r"^[A-Za-z_~][A-Za-z0-9_:<>,\s*&\[\]?]*\s+(?:[A-Za-z_][A-Za-z0-9_:]*::)?{s}\s*(?:<[^>]*>)?\s*\("
        ));
        Self {
            imp_exp_re,
            def_res,
            bare_method_re,
            c_method_re,
            is_ctrl: CTRL_KEYWORDS.contains(&symbol),
        }
    }

    fn classify(&self, rel: &str, line: &str) -> SymbolBucket {
        let t = js_trim(line);
        if t.is_empty() || is_comment_line(t, Some(rel)) || is_test_file_path(rel) {
            return SymbolBucket::TestsComments;
        }
        if self.imp_exp_re.as_ref().is_some_and(|re| re.is_match(t)) {
            return SymbolBucket::ExportsImports;
        }
        if self.def_res.iter().any(|re| re.is_match(t))
            || (!self.is_ctrl
                && self
                    .bare_method_re
                    .as_ref()
                    .is_some_and(|re| re.is_match(t)))
        {
            return SymbolBucket::Definitions;
        }
        let ext = posix_extname(rel);
        if C_EXTS.contains(&ext.as_str())
            && !STMT_KW_RE.as_ref().is_some_and(|re| re.is_match(t))
            && self.c_method_re.as_ref().is_some_and(|re| re.is_match(t))
        {
            return SymbolBucket::Definitions;
        }
        SymbolBucket::Usages
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "bounded convergence ratio matching TS shrinkLine"
)]
fn shrink_line(prefix: &str, text: &str, max_c: usize, max_b: usize) -> Option<String> {
    let p_c = utf16_len(prefix);
    let p_b = prefix.len();
    if max_c < p_c + 12 || max_b < p_b + 12 {
        return None;
    }
    let ac = max_c - p_c;
    let ab = max_b - p_b;
    let text_len = utf16_len(text);
    let mut w = text_len.min(ac.min(ab).saturating_sub(3).max(8));
    for _ in 0..6 {
        let ellipsis = if w < text_len { "..." } else { "" };
        let c = format!("{prefix}{}{ellipsis}", slice_safe_chars(text, w));
        let cc = utf16_len(&c);
        let cb = c.len();
        if cc <= max_c && cb <= max_b {
            return Some(c);
        }
        let ratio = (ac as f64 / cc.max(1) as f64).min(ab as f64 / cb.max(1) as f64);
        let next = ((w as f64) * ratio).floor() as usize;
        if next < 10 {
            break;
        }
        w = next - 2;
    }
    None
}

#[derive(Clone)]
struct RenderItem {
    bucket: Option<SymbolBucket>,
    file: String,
    body: String,
    compact_body: Option<String>,
    shrink_prefix: Option<String>,
    shrink_text: Option<String>,
    hit_count: usize,
}

#[derive(Clone, Copy)]
enum CountUnit {
    Hits,
    Blocks,
}

impl CountUnit {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Hits => "hits",
            Self::Blocks => "blocks",
        }
    }
}

fn cap_bucketed_items(
    items: Vec<RenderItem>,
    max_hits: usize,
    unit: CountUnit,
) -> (Vec<RenderItem>, usize, usize) {
    let mut kept = Vec::new();
    let mut kept_hits = 0usize;
    let mut om_non_test = 0usize;
    let mut om_test = 0usize;
    for it in items {
        if kept_hits < max_hits {
            kept_hits += it.hit_count;
            kept.push(it);
        } else if it.bucket == Some(SymbolBucket::TestsComments) {
            om_test += it.hit_count;
        } else {
            om_non_test += match unit {
                CountUnit::Hits => it.hit_count,
                CountUnit::Blocks => 1,
            };
        }
    }
    (kept, om_non_test, om_test)
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors TS createBudgetedRenderer parameters"
)]
fn create_budgeted_renderer(
    header: String,
    items: Vec<RenderItem>,
    bucketed: bool,
    unit: CountUnit,
    base_om_non_test: usize,
    base_om_test: usize,
    scan_truncated: bool,
    budget_exceeded: bool,
    lead_note: Option<String>,
    extra_footer_note: Option<String>,
) -> RenderedSmartSection {
    if items.is_empty() {
        let msg = if budget_exceeded {
            "(no matches before scan budget reached — narrow 'path' or 'glob')"
        } else {
            "(no matches)"
        };
        return RenderedSmartSection {
            text: format!("{header}\n{msg}"),
            custom_fit: None,
        };
    }

    let header_fallback = header.clone();
    let render_fn = move |cb: usize, bb: usize| -> Option<String> {
        let make_footer = |om_non_test: usize, om_test: usize, shown: usize| -> String {
            if !bucketed {
                if om_non_test > 0
                    || scan_truncated
                    || budget_exceeded
                    || extra_footer_note.is_some()
                {
                    let mut extras = Vec::new();
                    if let Some(ref note) = extra_footer_note {
                        extras.push(note.as_str());
                    }
                    if budget_exceeded {
                        extras.push("scan budget reached");
                    }
                    let suffix = if extras.is_empty() {
                        String::new()
                    } else {
                        format!("; {}", extras.join("; "))
                    };
                    let plus = if scan_truncated { "+" } else { "" };
                    return format!(
                        "\n... [truncated: showed {shown} of {}{plus} enclosing blocks{suffix}]",
                        items.len()
                    );
                }
                return String::new();
            }
            let mut p = Vec::new();
            if om_non_test > 0 {
                let plus = if scan_truncated { "+" } else { "" };
                p.push(format!("+{om_non_test}{plus} more {}", unit.as_str()));
            }
            if om_test > 0 {
                let plus = if scan_truncated && om_non_test == 0 {
                    "+"
                } else {
                    ""
                };
                p.push(format!("+{om_test}{plus} hits in tests/comments"));
            }
            if om_non_test == 0 && om_test == 0 && scan_truncated {
                p.push(format!("truncated at {shown} matches"));
            }
            if let Some(ref note) = extra_footer_note {
                p.push(note.clone());
            }
            if budget_exceeded {
                p.push("scan budget reached — narrow 'path' or 'glob'".to_string());
            }
            if p.is_empty() {
                String::new()
            } else {
                format!("\n... ({})", p.join("; "))
            }
        };

        let bounded = cb < usize::MAX || bb < usize::MAX;
        let full_hdr = match &lead_note {
            Some(note) => format!("{header}\n{note}"),
            None => header.clone(),
        };
        let hdr = if lead_note.is_some()
            && bounded
            && (cb <= utf16_len(&full_hdr) + 24 || bb <= full_hdr.len() + 24)
        {
            header.as_str()
        } else {
            full_hdr.as_str()
        };
        let hdr_c = utf16_len(hdr);
        let hdr_b = hdr.len();
        if bounded && (cb <= hdr_c + 24 || bb <= hdr_b + 24) {
            return None;
        }

        let total_item_hits: usize = items.iter().map(|i| i.hit_count).sum();
        let max_ftr = make_footer(
            base_om_non_test
                + match unit {
                    CountUnit::Hits => total_item_hits,
                    CountUnit::Blocks => items.len(),
                },
            base_om_test + total_item_hits,
            items.len(),
        );
        let res_c = if bounded { utf16_len(&max_ftr) } else { 0 };
        let res_b = if bounded { max_ftr.len() } else { 0 };

        let mut parts: Vec<String> = vec![hdr.to_string()];
        let mut used_c = hdr_c;
        let mut used_b = hdr_b;
        let mut shown = 0usize;
        let mut om_non_test = base_om_non_test;
        let mut om_test = base_om_test;
        let mut stopped = false;
        let mut last_bucket: Option<SymbolBucket> = None;
        let mut last_file: Option<&str> = None;

        for it in &items {
            if stopped {
                if bucketed && it.bucket == Some(SymbolBucket::TestsComments) {
                    om_test += it.hit_count;
                } else {
                    om_non_test += match unit {
                        CountUnit::Hits => it.hit_count,
                        CountUnit::Blocks => 1,
                    };
                }
                continue;
            }
            let need_b = bucketed && it.bucket.is_some() && it.bucket != last_bucket;
            let b_part = if need_b && let Some(b) = it.bucket {
                format!("\n[{}]", b.as_str())
            } else {
                String::new()
            };
            let f_part = if need_b || last_file != Some(it.file.as_str()) {
                format!("\n{}", it.file)
            } else {
                String::new()
            };
            let pfx = format!("{b_part}{f_part}");
            let pfx_c = utf16_len(&pfx);
            let pfx_b = pfx.len();
            let mut chunk = format!("\n{}", it.body);
            let mut chunk_c = utf16_len(&chunk);
            let mut chunk_b = chunk.len();

            let fits = |c: usize, b: usize| -> bool {
                !bounded
                    || (used_c
                        .saturating_add(pfx_c)
                        .saturating_add(c)
                        .saturating_add(res_c)
                        <= cb
                        && used_b
                            .saturating_add(pfx_b)
                            .saturating_add(b)
                            .saturating_add(res_b)
                            <= bb)
            };

            if !fits(chunk_c, chunk_b) {
                if shown > 0 {
                    stopped = true;
                    if bucketed && it.bucket == Some(SymbolBucket::TestsComments) {
                        om_test += it.hit_count;
                    } else {
                        om_non_test += match unit {
                            CountUnit::Hits => it.hit_count,
                            CountUnit::Blocks => 1,
                        };
                    }
                    continue;
                }
                let comp = it.compact_body.as_ref().map(|c| format!("\n{c}"));
                if let Some(ref c_str) = comp
                    && fits(utf16_len(c_str), c_str.len())
                {
                    chunk.clone_from(c_str);
                    chunk_c = utf16_len(&chunk);
                    chunk_b = chunk.len();
                } else {
                    let overhead_c = used_c + pfx_c + res_c + 1;
                    let overhead_b = used_b + pfx_b + res_b + 1;
                    if cb < overhead_c || bb < overhead_b {
                        return None;
                    }
                    let shrunk = shrink_line(
                        it.shrink_prefix.as_deref().unwrap_or(""),
                        it.shrink_text.as_deref().unwrap_or(&it.body),
                        cb - overhead_c,
                        bb - overhead_b,
                    )?;
                    chunk = format!("\n{shrunk}");
                    chunk_c = utf16_len(&chunk);
                    chunk_b = chunk.len();
                }
                stopped = true;
            }
            parts.push(pfx);
            parts.push(chunk);
            used_c += pfx_c + chunk_c;
            used_b += pfx_b + chunk_b;
            shown += 1;
            last_bucket = it.bucket;
            last_file = Some(it.file.as_str());
        }

        if shown == 0 {
            return None;
        }
        let out = parts.concat();
        let ftr = make_footer(om_non_test, om_test, shown);
        if ftr.is_empty() {
            return Some(out);
        }
        let full = format!("{out}{ftr}");
        if utf16_len(&full) <= cb && full.len() <= bb {
            return Some(full);
        }
        if om_test > 0 {
            let sh = format!("{out}\n... (+{om_test} hits in tests/comments)");
            if utf16_len(&sh) <= cb && sh.len() <= bb {
                return Some(sh);
            }
        }
        Some(out)
    };

    let text = render_fn(usize::MAX, usize::MAX)
        .unwrap_or_else(|| format!("{header_fallback}\n(no matches)"));
    RenderedSmartSection {
        text,
        custom_fit: Some(Box::new(render_fn)),
    }
}

pub(crate) fn build_symbol_section(
    header: String,
    files: &[FileMatches],
    symbol: &str,
    case_sensitive: bool,
    max_results: usize,
    scan_truncated: bool,
    budget_exceeded: bool,
) -> RenderedSmartSection {
    let classifier = SymbolClassifier::new(symbol, case_sensitive);
    let mut b_defs = Vec::new();
    let mut b_imp = Vec::new();
    let mut b_use = Vec::new();
    let mut b_test = Vec::new();
    let mut raw_match_count = 0usize;

    for fm in files {
        for line in &fm.lines {
            if !line.is_match {
                continue;
            }
            raw_match_count += 1;
            let bucket = classifier.classify(&fm.file, &line.text);
            let prefix = format!("  {}: ", line.line_number);
            let item = RenderItem {
                bucket: Some(bucket),
                file: fm.file.clone(),
                body: format!(
                    "{prefix}{}",
                    format_line_snippet(line, MAX_SEARCH_LINE_CHARS)
                ),
                compact_body: None,
                shrink_prefix: Some(prefix),
                shrink_text: Some(line.text.clone()),
                hit_count: 1,
            };
            match bucket {
                SymbolBucket::Definitions => b_defs.push(item),
                SymbolBucket::ExportsImports => b_imp.push(item),
                SymbolBucket::Usages => b_use.push(item),
                SymbolBucket::TestsComments => b_test.push(item),
            }
        }
    }

    let has_defs = !b_defs.is_empty();
    let mut ordered = Vec::with_capacity(b_defs.len() + b_imp.len() + b_use.len() + b_test.len());
    ordered.extend(b_defs);
    ordered.extend(b_imp);
    ordered.extend(b_use);
    ordered.extend(b_test);

    let (kept, om_non_test, om_test) = cap_bucketed_items(ordered, max_results, CountUnit::Hits);
    let lead_note = if !has_defs
        && raw_match_count > 0
        && (raw_match_count >= SYMBOL_SCAN_CAP || scan_truncated)
    {
        Some(SYMBOL_CAP_NO_DEFS_NOTE.to_string())
    } else {
        None
    };

    create_budgeted_renderer(
        header,
        kept,
        true,
        CountUnit::Hits,
        om_non_test,
        om_test,
        scan_truncated,
        budget_exceeded,
        lead_note,
        None,
    )
}

fn find_innermost_symbol(symbols: &[SymbolEntry], ln: usize) -> Option<&SymbolEntry> {
    let mut best: Option<&SymbolEntry> = None;
    let mut best_span = usize::MAX;
    for s in symbols {
        if s.start_line > ln || ln > s.end_line {
            continue;
        }
        let span = s.end_line - s.start_line;
        let is_better = match best {
            None => true,
            Some(b) => {
                span < best_span
                    || (span == best_span
                        && (s.depth > b.depth
                            || (s.depth == b.depth && s.start_line > b.start_line)))
            }
        };
        if is_better {
            best = Some(s);
            best_span = span;
        }
    }
    best
}

fn fmt_code_line(lines: &[String], ln: usize, hit: bool) -> String {
    let raw = ln
        .checked_sub(1)
        .and_then(|i| lines.get(i))
        .map_or("", String::as_str);
    let marker = if hit { '>' } else { ' ' };
    if utf16_len(raw) > 240 {
        format!("{marker} {ln}: {}...", slice_safe_chars(raw, 240))
    } else {
        format!("{marker} {ln}: {raw}")
    }
}

fn render_enclosing_block(
    sym: Option<&SymbolEntry>,
    hits: &[usize],
    lines: &[String],
    fallback: &str,
) -> (String, String, String) {
    let mut sorted: Vec<usize> = hits.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let hit_set: HashSet<usize> = sorted.iter().copied().collect();

    let Some(s) = sym else {
        let out: Vec<String> = sorted
            .iter()
            .map(|&ln| {
                if !lines.is_empty() {
                    fmt_code_line(lines, ln, true)
                } else if utf16_len(fallback) > 240 {
                    format!("> {ln}: {}...", slice_safe_chars(fallback, 240))
                } else {
                    format!("> {ln}: {fallback}")
                }
            })
            .collect();
        let first = out.first().cloned().unwrap_or_default();
        return (out.join("\n"), first.clone(), first);
    };

    let start = s.start_line.max(1);
    let max_end = if lines.is_empty() {
        s.end_line
    } else {
        lines.len()
    };
    let end = s.end_line.max(start).min(max_end);
    let range_str = if end > start {
        format!("L{start}-L{end}")
    } else {
        format!("L{start}")
    };
    let hdr = format!("  [{} {} {range_str}]", s.kind, s.name);
    let h0 = sorted.first().copied().unwrap_or(start);
    let h0_line = fmt_code_line(lines, h0, true);
    let mut compact_lines = vec![
        hdr.clone(),
        fmt_code_line(lines, start, hit_set.contains(&start)),
    ];
    if h0 != start {
        if h0 > start + 1 {
            compact_lines.push("  ...".to_string());
        }
        compact_lines.push(h0_line.clone());
    }
    let compact = compact_lines.join("\n");

    if end.saturating_sub(start) < MAX_ENC_LINES {
        let mut out = vec![hdr];
        for ln in start..=end {
            out.push(fmt_code_line(lines, ln, hit_set.contains(&ln)));
        }
        return (out.join("\n"), compact, h0_line);
    }

    let mut ivs: Vec<(usize, usize)> = vec![(start, (start + 2).min(end))];
    let mut omitted: Vec<usize> = Vec::new();
    for &hit in &sorted {
        let mut cand = ivs.clone();
        cand.push((hit.saturating_sub(3).max(start), (hit + 3).min(end)));
        cand.sort_unstable_by_key(|&(lo, _)| lo);
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (lo, hi) in cand {
            if let Some(prev) = merged.last_mut()
                && lo <= prev.1 + 1
            {
                prev.1 = prev.1.max(hi);
            } else {
                merged.push((lo, hi));
            }
        }
        let total: usize = merged.iter().map(|&(lo, hi)| hi - lo + 1).sum();
        if total <= MAX_ENC_LINES {
            ivs = merged;
        } else {
            omitted.push(hit);
        }
    }

    let mut out = vec![hdr];
    let mut prev_end = 0usize;
    for (lo, hi) in ivs {
        if prev_end > 0 && lo > prev_end + 1 {
            out.push("  ...".to_string());
        }
        for ln in lo..=hi {
            out.push(fmt_code_line(lines, ln, hit_set.contains(&ln)));
        }
        prev_end = hi;
    }
    if !omitted.is_empty() {
        let preview: Vec<String> = omitted.iter().take(4).map(|l| format!("L{l}")).collect();
        let more = if omitted.len() > 4 { ",..." } else { "" };
        out.push(format!(
            "  ... (+{} more hits in symbol at {}{more})",
            omitted.len(),
            preview.join(",")
        ));
    } else if prev_end < end {
        out.push("  ...".to_string());
    }
    (out.join("\n"), compact, h0_line)
}

pub(crate) struct SymbolModeOpts<'a> {
    pub symbol: &'a str,
    pub case_sensitive: bool,
    pub max_results: usize,
}

struct LoadedFileOutline {
    lines: Vec<String>,
    symbols: Vec<SymbolEntry>,
}

fn load_file_outline_sync(abs: &Path, use_cache: bool) -> Option<LoadedFileOutline> {
    let meta1 = std::fs::metadata(abs).ok()?;
    if !meta1.is_file() || meta1.len() > MAX_FILE_BYTES {
        return None;
    }
    let fp1 = fingerprint_from_meta(&meta1);
    let buf = std::fs::read(abs).ok()?;
    let label = abs.display().to_string();
    let decoded = decode_text_buffer(
        &buf,
        &DecodeTextBufferOptions {
            decode_utf16: false,
            allow_legacy_encoding: true,
            file_path: Some(&label),
        },
    )
    .ok()?;
    let lines: Vec<String> = decoded
        .content
        .replace("\r\n", "\n")
        .split('\n')
        .map(str::to_string)
        .collect();
    let stable = if use_cache && u64::try_from(buf.len()).ok() == Some(meta1.len()) {
        std::fs::metadata(abs).is_ok_and(|meta2| fingerprint_from_meta(&meta2) == fp1)
    } else {
        false
    };
    let content_hash = content_sha256(&buf);
    let cached = if stable {
        let hit = get_cached_outline_with_hash(abs, fp1, Some(content_hash));
        crate::utils::telemetry::record_cache_event(
            crate::utils::telemetry::TelemetryCacheKind::Skeleton,
            hit.is_some(),
        );
        hit
    } else {
        None
    };
    let symbols = if let Some(entry) = cached {
        entry.symbols
    } else {
        let mut sym_lines = lines.clone();
        if let Some(first) = sym_lines.first_mut()
            && let Some(stripped) = first.strip_prefix('\u{FEFF}')
        {
            *first = stripped.to_string();
        }
        let extracted = extract_symbols_from_lines(&label, &sym_lines);
        if stable && !decoded.content.contains('\u{FFFD}') {
            set_cached_outline_with_hash(
                abs,
                fp1,
                lines.len(),
                decoded.encoding,
                extracted.clone(),
                Some(content_hash),
            );
        }
        extracted
    };
    Some(LoadedFileOutline { lines, symbols })
}

struct DedupEntry {
    file: String,
    sym: Option<SymbolEntry>,
    hits: Vec<usize>,
    fallback: String,
    bucket: Option<SymbolBucket>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "section builder mirrors the batch search result contract"
)]
pub(crate) async fn build_enclosing_section(
    header: String,
    base_cwd: &Path,
    files: &[FileMatches],
    symbol_mode: Option<&SymbolModeOpts<'_>>,
    scan_truncated: bool,
    budget_exceeded: bool,
    use_outline_cache: bool,
    remaining_ms: u64,
) -> RenderedSmartSection {
    let classifier = symbol_mode.map(|sm| SymbolClassifier::new(sm.symbol, sm.case_sensitive));
    let mut unique_files: Vec<(String, usize, usize)> = Vec::new();
    let mut seen_files: HashSet<&str> = HashSet::new();

    for fm in files {
        if !seen_files.insert(fm.file.as_str()) {
            continue;
        }
        let mut has_match = false;
        let mut best_rank = SymbolBucket::ALL.len();
        for line in &fm.lines {
            if !line.is_match {
                continue;
            }
            has_match = true;
            if let Some(ref cls) = classifier {
                best_rank = best_rank.min(cls.classify(&fm.file, &line.text).rank());
            }
        }
        if has_match {
            let order = unique_files.len();
            unique_files.push((fm.file.clone(), best_rank, order));
        }
    }

    let mut to_inspect = unique_files.clone();
    if classifier.is_some() {
        to_inspect.sort_by_key(|&(_, rank, order)| (rank, order));
    }
    let capped_enclosing_files = unique_files.len() > MAX_ENCLOSING_FILES;
    to_inspect.truncate(MAX_ENCLOSING_FILES);
    let inspected_count = to_inspect.len();

    let sem = Arc::new(Semaphore::new(MAX_ENCLOSING_CONCURRENCY));
    let call_stats = crate::utils::telemetry::current_call_stats();
    let mut join_set = JoinSet::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(remaining_ms);
    let mut enclosing_timed_out = false;
    for (file, _, _) in to_inspect {
        if tokio::time::Instant::now() >= deadline {
            enclosing_timed_out = true;
            break;
        }
        let abs = resolve_path(&file, Some(base_cwd));
        let sem_clone = Arc::clone(&sem);
        let stats_clone = call_stats.clone();
        join_set.spawn(async move {
            let Ok(permit) = sem_clone.acquire_owned().await else {
                return (file, None);
            };
            let loaded = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                crate::utils::telemetry::with_sync_call_stats(stats_clone, || {
                    load_file_outline_sync(&abs, use_outline_cache)
                })
            })
            .await
            .ok()
            .flatten();
            (file, loaded)
        });
    }

    let mut file_data: HashMap<String, LoadedFileOutline> = HashMap::new();
    loop {
        match tokio::time::timeout_at(deadline, join_set.join_next()).await {
            Ok(Some(Ok((file, Some(data))))) => {
                file_data.insert(file, data);
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => {
                enclosing_timed_out = true;
                join_set.abort_all();
                break;
            }
        }
    }

    let mut dedup: IndexMap<String, DedupEntry> = IndexMap::new();
    let mut raw_match_count = 0usize;
    let mut def_match_count = 0usize;

    for fm in files {
        let data = file_data.get(&fm.file);
        for line in &fm.lines {
            if !line.is_match {
                continue;
            }
            raw_match_count += 1;
            let sym = data.and_then(|d| find_innermost_symbol(&d.symbols, line.line_number));
            let key = match sym {
                Some(s) => format!("{}\0{}\0{}", fm.file, s.start_line, s.end_line),
                None => format!("{}\0raw\0{}", fm.file, line.line_number),
            };
            let bucket = classifier
                .as_ref()
                .map(|cls| cls.classify(&fm.file, &line.text));
            if bucket == Some(SymbolBucket::Definitions) {
                def_match_count += 1;
            }
            if let Some(ex) = dedup.get_mut(&key) {
                ex.hits.push(line.line_number);
                if let (Some(b), Some(eb)) = (bucket, ex.bucket)
                    && b.rank() < eb.rank()
                {
                    ex.bucket = Some(b);
                }
            } else {
                dedup.insert(
                    key,
                    DedupEntry {
                        file: fm.file.clone(),
                        sym: sym.cloned(),
                        hits: vec![line.line_number],
                        fallback: line.text.clone(),
                        bucket,
                    },
                );
            }
        }
    }

    let mut items: Vec<RenderItem> = dedup
        .into_values()
        .map(|e| {
            let lines = file_data
                .get(&e.file)
                .map_or(&[][..], |d| d.lines.as_slice());
            let (body, compact_body, last_hit) =
                render_enclosing_block(e.sym.as_ref(), &e.hits, lines, &e.fallback);
            let unique_hits: HashSet<usize> = e.hits.into_iter().collect();
            RenderItem {
                bucket: e.bucket,
                file: e.file,
                body,
                compact_body: Some(compact_body),
                shrink_prefix: None,
                shrink_text: Some(last_hit),
                hit_count: unique_hits.len(),
            }
        })
        .collect();

    let mut om_non_test = 0usize;
    let mut om_test = 0usize;
    if let Some(sm) = symbol_mode {
        items.sort_by_key(|a| a.bucket.unwrap_or(SymbolBucket::Usages).rank());
        let (kept, ont, ot) = cap_bucketed_items(items, sm.max_results, CountUnit::Blocks);
        items = kept;
        om_non_test = ont;
        om_test = ot;
    }

    let lead_note = if symbol_mode.is_some()
        && def_match_count == 0
        && raw_match_count > 0
        && (raw_match_count >= SYMBOL_SCAN_CAP || scan_truncated)
    {
        Some(SYMBOL_CAP_NO_DEFS_NOTE.to_string())
    } else {
        None
    };
    let enclosing_cap_note = capped_enclosing_files.then(|| {
        format!(
            "enclosing expanded for {inspected_count} of {} matched files",
            unique_files.len()
        )
    });

    create_budgeted_renderer(
        header,
        items,
        symbol_mode.is_some(),
        CountUnit::Blocks,
        om_non_test,
        om_test,
        scan_truncated,
        budget_exceeded || enclosing_timed_out,
        lead_note,
        enclosing_cap_note,
    )
}

// --- Related files discovery (type: "related") ---
