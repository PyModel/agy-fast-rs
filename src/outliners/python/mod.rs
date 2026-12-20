//! Python symbol outliner (`src/tools/outliners/python.ts`).

mod decorators;
mod lex;

use std::sync::LazyLock;

use regex::Regex;

use crate::outliners::lex::{advance_escape, next_char_at};
use crate::outliners::types::SymbolEntry;
use crate::utils::utf16::{is_js_whitespace, js_trim};

use decorators::{extract_python_decorator_detail, is_python_fstring_prefix};
use lex::{
    FExprFrame, is_python_pep695_type_alias, parse_python_match_subject, resume_fstring_quote,
};
pub(crate) use lex::{PyLexFrame, PyQuote, match_python_string_start, step_python_lex_frame};

const MAX_ROUTE_PATH_LEN: usize = 100;

static PEP695_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([ \t]*)type\s+([A-Za-z_][A-Za-z0-9_]*)\s*(\[|=)").ok());
// Lookahead `(?:\s+|\s*(?=[(\[]))(.*)$` rewritten without lookahead.
static MATCH_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[ \t]*match(?:\s+(.*)|([(\[].*))$").ok());
static WS_RUN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\s+").ok());
static DEF_CLASS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^([ \t]*)(async\s+def|def|class)\s+([A-Za-z_][A-Za-z0-9_]*)").ok()
});
static DECORATOR_NAME_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*$").ok());
static ROUTE_DEC_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(.+)\.(route|api_route|get|post|put|delete|patch|options|head)$").ok()
});
static PATH_KW_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:path|rule)\s*=\s*([\s\S]+)$").ok());
static METHODS_KW_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^methods\s*=\s*([\[\(\{][\s\S]*[\]\)\}])$").ok());
static KW_ARG_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*\s*=").ok());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]

enum PyRawKind {
    Class,
    Callable,
    Type,
    Match,
}

struct PyRawEntry {
    indent: usize,
    raw_kind: PyRawKind,
    name: String,
    def_idx: usize,
    is_suite_block: bool,
}

struct SuiteFrame {
    kind: &'static str,
    indent: usize,
    end_line: usize,
}

fn indent_of(line: &str) -> usize {
    let mut width = 0usize;
    for &b in line.as_bytes() {
        match b {
            b' ' => width += 1,
            b'\t' => width += 4,
            _ => break,
        }
    }
    width
}

pub fn extract_python_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols = Vec::new();

    // Pre-compute whether each line continues the previous logical line: it starts
    // inside a triple-quoted string, inside open brackets (multi-line signatures,
    // calls, literals), inside a Python 3.12+ f-string expression, or after a
    // backslash continuation.
    let mut is_continuation = vec![false; lines.len()];
    let mut in_string_continuation = vec![false; lines.len()];
    let mut active_quote: Option<PyQuote> = None;
    let mut active_triple_is_fstring = false;
    let mut active_single_quote: Option<PyQuote> = None;
    let mut active_single_is_fstring = false;
    let mut bracket_depth = 0usize;
    let mut backslash_continued = false;
    let mut f_expr_stack: Vec<FExprFrame> = Vec::new();

    for (i, line) in lines.iter().enumerate() {
        let in_str_cont =
            active_quote.is_some() || active_single_quote.is_some() || backslash_continued;
        if let Some(slot) = in_string_continuation.get_mut(i) {
            *slot = in_str_cont;
        }
        // In Python, `def`/`async def`/`class` are statements and cannot appear
        // inside open brackets or an f-string expression. Recover from mid-edit
        // unclosed brackets so subsequent symbols in the file are preserved.
        if !in_str_cont
            && (bracket_depth > 0 || !f_expr_stack.is_empty())
            && DEF_CLASS_RE.as_ref().is_some_and(|re| re.is_match(line))
        {
            bracket_depth = 0;
            f_expr_stack.clear();
            let def_indent = indent_of(line);
            for k in (0..i).rev() {
                if in_string_continuation.get(k).copied().unwrap_or(false) {
                    break;
                }
                let prev_line = lines.get(k).map_or("", String::as_str);
                let t = js_trim(prev_line);
                if t.is_empty()
                    || t.starts_with('#')
                    || (t.starts_with('@') && indent_of(prev_line) == def_indent)
                {
                    if let Some(slot) = is_continuation.get_mut(k) {
                        *slot = false;
                    }
                    continue;
                }
                break;
            }
        }
        if let Some(slot) = is_continuation.get_mut(i) {
            *slot = in_str_cont || bracket_depth > 0 || !f_expr_stack.is_empty();
        }
        backslash_continued = false;

        let bytes = line.as_bytes();
        let mut j = 0usize;
        while j < bytes.len() {
            let Some((ch, ch_len)) = next_char_at(line, j) else {
                break;
            };
            if let Some(aq) = active_quote {
                if ch == '\\' {
                    j = advance_escape(line, j);
                    continue;
                }
                if active_triple_is_fstring {
                    if ch == '{' {
                        if bytes.get(j + 1) == Some(&b'{') {
                            j += 2;
                            continue;
                        }
                        f_expr_stack.push(FExprFrame {
                            quote: aq,
                            brace_depth: 1,
                            base_bracket_depth: bracket_depth,
                        });
                        active_quote = None;
                        active_triple_is_fstring = false;
                        j += 1;
                        continue;
                    }
                    if ch == '}' && bytes.get(j + 1) == Some(&b'}') {
                        j += 2;
                        continue;
                    }
                }
                if line
                    .get(j..)
                    .is_some_and(|rest| rest.starts_with(aq.as_str()))
                {
                    active_quote = None;
                    active_triple_is_fstring = false;
                    j += 3;
                    continue;
                }
                j += ch_len;
            } else if let Some(asq) = active_single_quote {
                if ch == '\\' {
                    if j + 1 >= bytes.len() {
                        backslash_continued = true;
                        break;
                    }
                    j = advance_escape(line, j);
                    continue;
                }
                if active_single_is_fstring {
                    if ch == '{' {
                        if bytes.get(j + 1) == Some(&b'{') {
                            j += 2;
                            continue;
                        }
                        f_expr_stack.push(FExprFrame {
                            quote: asq,
                            brace_depth: 1,
                            base_bracket_depth: bracket_depth,
                        });
                        active_single_quote = None;
                        active_single_is_fstring = false;
                        j += 1;
                        continue;
                    }
                    if ch == '}' && bytes.get(j + 1) == Some(&b'}') {
                        j += 2;
                        continue;
                    }
                }
                if ch == asq.single_char() {
                    active_single_quote = None;
                    active_single_is_fstring = false;
                    j += 1;
                    continue;
                }
                j += ch_len;
            } else {
                if ch == '#' {
                    break;
                }
                let rest = line.get(j..).unwrap_or("");
                if rest.starts_with("\"\"\"") || rest.starts_with("'''") {
                    active_quote = Some(if rest.starts_with("\"\"\"") {
                        PyQuote::TripleDouble
                    } else {
                        PyQuote::TripleSingle
                    });
                    active_triple_is_fstring = is_python_fstring_prefix(line, j);
                    j += 3;
                    continue;
                }
                if ch == '"' || ch == '\'' {
                    active_single_quote = Some(if ch == '"' {
                        PyQuote::Double
                    } else {
                        PyQuote::Single
                    });
                    active_single_is_fstring = is_python_fstring_prefix(line, j);
                    j += 1;
                    continue;
                }
                if let Some(top) = f_expr_stack.last().copied() {
                    if top.brace_depth == 1
                        && bracket_depth == top.base_bracket_depth
                        && ch == ':'
                        && bytes.get(j + 1) != Some(&b'=')
                    {
                        // Format spec (e.g. f"{x:'>10}", f"{x:{<10}", or f"{x:{w}}"): scan to matching `}`.
                        let mut spec_depth = 1usize;
                        j += 1;
                        // Skip optional `[fill]align` (`<`, `>`, `=`, `^`) so fill char `{` or `}`
                        // never locks `f_expr_stack`.
                        if let Some((fill_ch, fill_len)) = next_char_at(line, j)
                            && fill_ch != '}'
                            && bytes
                                .get(j + fill_len)
                                .copied()
                                .is_some_and(|b| matches!(b, b'<' | b'>' | b'=' | b'^'))
                        {
                            j += fill_len + 1;
                        }
                        while j < bytes.len() && spec_depth > 0 {
                            let Some((sc, sc_len)) = next_char_at(line, j) else {
                                break;
                            };
                            if sc == '\\' {
                                j = advance_escape(line, j);
                                continue;
                            }
                            if sc == '{' {
                                spec_depth += 1;
                            } else if sc == '}' {
                                spec_depth -= 1;
                            }
                            j += sc_len;
                        }
                        if spec_depth == 0 {
                            f_expr_stack.pop();
                            resume_fstring_quote(
                                top.quote,
                                &mut active_quote,
                                &mut active_triple_is_fstring,
                                &mut active_single_quote,
                                &mut active_single_is_fstring,
                            );
                        }
                        continue;
                    }
                    if ch == '{' {
                        if let Some(top_mut) = f_expr_stack.last_mut() {
                            top_mut.brace_depth += 1;
                        }
                        bracket_depth += 1;
                        j += 1;
                        continue;
                    }
                    if ch == '}' {
                        if top.brace_depth == 1 {
                            f_expr_stack.pop();
                            resume_fstring_quote(
                                top.quote,
                                &mut active_quote,
                                &mut active_triple_is_fstring,
                                &mut active_single_quote,
                                &mut active_single_is_fstring,
                            );
                            j += 1;
                            continue;
                        }
                        if let Some(top_mut) = f_expr_stack.last_mut() {
                            top_mut.brace_depth -= 1;
                        }
                        bracket_depth = bracket_depth.saturating_sub(1);
                        j += 1;
                        continue;
                    }
                }
                if matches!(ch, '(' | '[' | '{') {
                    bracket_depth += 1;
                } else if matches!(ch, ')' | ']' | '}') {
                    bracket_depth = bracket_depth.saturating_sub(1);
                } else if ch == '\\' && j + 1 == bytes.len() {
                    backslash_continued = true;
                }
                j += ch_len;
            }
        }
        // Single-line string without trailing backslash does not span lines in Python.
        if active_single_quote.is_some() && !backslash_continued {
            active_single_quote = None;
            active_single_is_fstring = false;
        }
    }

    let mut raw: Vec<PyRawEntry> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if is_continuation.get(i).copied().unwrap_or(false) {
            continue;
        }
        let indent = indent_of(line);

        if let Some(m) = DEF_CLASS_RE.as_ref().and_then(|re| re.captures(line))
            && let (Some(kw_m), Some(name_m)) = (m.get(2), m.get(3))
        {
            raw.push(PyRawEntry {
                indent,
                raw_kind: if kw_m.as_str() == "class" {
                    PyRawKind::Class
                } else {
                    PyRawKind::Callable
                },
                name: name_m.as_str().to_owned(),
                def_idx: i,
                is_suite_block: true,
            });
            continue;
        }

        if let Some(type_alias_name) = is_python_pep695_type_alias(lines, i) {
            raw.push(PyRawEntry {
                indent,
                raw_kind: PyRawKind::Type,
                name: type_alias_name,
                def_idx: i,
                is_suite_block: false,
            });
            continue;
        }

        if let Some(match_subj) = parse_python_match_subject(lines, i, &is_continuation) {
            raw.push(PyRawEntry {
                indent,
                raw_kind: PyRawKind::Match,
                name: match_subj,
                def_idx: i,
                is_suite_block: true,
            });
        }
    }

    let mut suite_stack: Vec<SuiteFrame> = Vec::new();

    for (idx, item) in raw.iter().enumerate() {
        while let Some(top) = suite_stack.last() {
            if item.def_idx + 1 > top.end_line || item.indent <= top.indent {
                suite_stack.pop();
            } else {
                break;
            }
        }

        let mut start_idx = item.def_idx;
        if matches!(item.raw_kind, PyRawKind::Class | PyRawKind::Callable) {
            // Decorators directly above the def/class belong to the symbol.
            let min_j = idx
                .checked_sub(1)
                .and_then(|p| raw.get(p))
                .map_or(0, |r| r.def_idx + 1);
            for j in (min_j..item.def_idx).rev() {
                let candidate = lines.get(j).map_or("", String::as_str);
                if is_continuation.get(j).copied().unwrap_or(false) || js_trim(candidate).is_empty()
                {
                    continue;
                }
                let trimmed = candidate.trim_start_matches(is_js_whitespace);
                if trimmed.starts_with('#') {
                    continue;
                }
                if !trimmed.starts_with('@') || indent_of(candidate) != item.indent {
                    break;
                }
                start_idx = j;
            }
        }

        let mut end_idx = item.def_idx;
        if item.is_suite_block {
            end_idx = lines.len().saturating_sub(1);
            for (offset, l) in lines
                .get(item.def_idx + 1..)
                .unwrap_or(&[])
                .iter()
                .enumerate()
            {
                let j = item.def_idx + 1 + offset;
                if is_continuation.get(j).copied().unwrap_or(false) {
                    continue;
                }
                let trimmed = js_trim(l);
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if indent_of(l) <= item.indent {
                    end_idx = j - 1;
                    break;
                }
            }
            // Trailing blank lines and comments at or left of the def indent introduce
            // what follows, not this body.
            while end_idx > item.def_idx {
                let candidate = lines.get(end_idx).map_or("", String::as_str);
                let trimmed = js_trim(candidate);
                let is_outer_comment = !is_continuation.get(end_idx).copied().unwrap_or(false)
                    && trimmed.starts_with('#')
                    && indent_of(candidate) <= item.indent;
                if !trimmed.is_empty() && !is_outer_comment {
                    break;
                }
                end_idx -= 1;
            }
        } else {
            while end_idx + 1 < lines.len()
                && is_continuation.get(end_idx + 1).copied().unwrap_or(false)
            {
                end_idx += 1;
            }
        }

        let in_class = suite_stack
            .iter()
            .rev()
            .find(|s| matches!(s.kind, "class" | "function" | "method"))
            .is_some_and(|s| s.kind == "class");
        let final_kind: &'static str = match item.raw_kind {
            PyRawKind::Class => "class",
            PyRawKind::Callable => {
                if in_class {
                    "method"
                } else {
                    "function"
                }
            }
            PyRawKind::Type => "type",
            PyRawKind::Match => "match",
        };
        let depth = if suite_stack.is_empty() {
            usize::from(item.indent > 0)
        } else {
            suite_stack.len().min(2)
        };

        let detail = if matches!(item.raw_kind, PyRawKind::Class | PyRawKind::Callable) {
            extract_python_decorator_detail(lines, start_idx, item.def_idx)
        } else {
            None
        };
        symbols.push(SymbolEntry {
            kind: final_kind.to_owned(),
            name: item.name.clone(),
            start_line: start_idx + 1,
            end_line: end_idx + 1,
            depth,
            detail,
        });

        if item.is_suite_block {
            suite_stack.push(SuiteFrame {
                kind: final_kind,
                indent: item.indent,
                end_line: end_idx + 1,
            });
        }
    }

    symbols
}
