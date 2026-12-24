//! Symbol classification (`type: "symbol"`) and shared budgeted rendering for `batch_search`.

use regex::{Regex, RegexBuilder};

use crate::utils::utf16::{js_trim, slice_safe_chars, utf16_len};

use super::super::content::FileMatches;
use super::super::dedup::{is_noisy_path, partition_noisy_files};
use super::super::format::{MAX_SEARCH_LINE_CHARS, format_line_snippet};
use super::{
    C_EXTS, CTRL_KEYWORDS, RenderedSmartSection, STMT_KW_RE, SYMBOL_CAP_NO_DEFS_NOTE,
    SYMBOL_SCAN_CAP, SymbolBucket, build_symbol_regex_pattern_ascii, is_comment_line,
    is_test_file_path, posix_extname,
};

pub(crate) struct SymbolSectionOpts<'a> {
    pub symbol: &'a str,
    pub case_sensitive: bool,
    pub group_noisy: bool,
    pub max_results: usize,
    pub scan_truncated: bool,
    pub budget_exceeded: bool,
}

pub(super) struct SymbolClassifier {
    imp_exp_re: Option<Regex>,
    def_res: Vec<Regex>,
    bare_method_re: Option<Regex>,
    c_method_re: Option<Regex>,
    is_ctrl: bool,
    group_noisy: bool,
}

impl SymbolClassifier {
    pub(super) fn new(symbol: &str, case_sensitive: bool, group_noisy: bool) -> Self {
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
            group_noisy,
        }
    }

    pub(super) fn classify(
        &self,
        rel: &str,
        line: &str,
        is_generated_header: bool,
    ) -> SymbolBucket {
        let t = js_trim(line);
        if t.is_empty()
            || is_comment_line(t, Some(rel))
            || is_test_file_path(rel)
            || (self.group_noisy && (is_generated_header || is_noisy_path(rel)))
        {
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
pub(super) struct RenderItem {
    pub(super) bucket: Option<SymbolBucket>,
    pub(super) file: String,
    pub(super) body: String,
    pub(super) compact_body: Option<String>,
    pub(super) shrink_prefix: Option<String>,
    pub(super) shrink_text: Option<String>,
    pub(super) hit_count: usize,
}

#[derive(Clone, Copy)]
pub(super) enum CountUnit {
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

pub(super) fn cap_bucketed_items(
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
pub(super) fn create_budgeted_renderer(
    header: String,
    items: Vec<RenderItem>,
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
                if it.bucket == Some(SymbolBucket::TestsComments) {
                    om_test += it.hit_count;
                } else {
                    om_non_test += match unit {
                        CountUnit::Hits => it.hit_count,
                        CountUnit::Blocks => 1,
                    };
                }
                continue;
            }
            let need_b = it.bucket.is_some() && it.bucket != last_bucket;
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
                    if it.bucket == Some(SymbolBucket::TestsComments) {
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
    opts: &SymbolSectionOpts<'_>,
) -> RenderedSmartSection {
    let (reordered, noisy_hits, noisy_files) = if opts.group_noisy {
        partition_noisy_files(files)
    } else {
        (Vec::new(), 0, 0)
    };
    let target_files = if opts.group_noisy {
        reordered.as_slice()
    } else {
        files
    };
    let classifier = SymbolClassifier::new(opts.symbol, opts.case_sensitive, opts.group_noisy);
    let mut b_defs = Vec::new();
    let mut b_imp = Vec::new();
    let mut b_use = Vec::new();
    let mut b_test = Vec::new();
    let mut raw_match_count = 0usize;

    for fm in target_files {
        for line in &fm.lines {
            if !line.is_match {
                continue;
            }
            raw_match_count += 1;
            let bucket = classifier.classify(&fm.file, &line.text, fm.is_generated_header);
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

    let (kept, om_non_test, om_test) =
        cap_bucketed_items(ordered, opts.max_results, CountUnit::Hits);
    let lead_note = if !has_defs
        && raw_match_count > 0
        && (raw_match_count >= SYMBOL_SCAN_CAP || opts.scan_truncated)
    {
        Some(SYMBOL_CAP_NO_DEFS_NOTE.to_string())
    } else {
        None
    };

    let noisy_footer_note = (opts.group_noisy && noisy_files > 0).then(|| {
        format!("tests / mocks / generated: {noisy_hits} hit(s) in {noisy_files} file(s)")
    });
    create_budgeted_renderer(
        header,
        kept,
        CountUnit::Hits,
        om_non_test,
        om_test,
        opts.scan_truncated,
        opts.budget_exceeded,
        lead_note,
        noisy_footer_note,
    )
}
