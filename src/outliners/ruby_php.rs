//! Ruby (`.rb`, `.rake`, `.gemspec`) and PHP (`.php`, `.phtml`) symbol outliners.

use std::sync::LazyLock;

use regex::Regex;

use super::types::SymbolEntry;

static RB_MODULE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*module\s+([A-Z][A-Za-z0-9_:]*)").ok());
static RB_CLASS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*class\s+([A-Z][A-Za-z0-9_:]*)(?:\s*<\s*[^\s#;]+)?").ok());
static RB_DEF_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\s*def\s+(self\.[A-Za-z_][A-Za-z0-9_]*[!?=]?|[A-Za-z_][A-Za-z0-9_]*[!?=]?)").ok()
});
static RB_CONST_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([A-Z][A-Z0-9_]{1,})\s*=").ok());
static RB_BLOCK_OPEN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(?:(?:if|unless|case|begin|while|until|for)\b|class\s*<<)|\bdo(?:\s*\|[^|]*\|)?\s*$",
    )
    .ok()
});
static RB_END_LINE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*end(?:\s*(?:#.*)?)$").ok());
static RB_INLINE_END_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r";\s*end(?:\s*(?:#.*)?)$").ok());

static PHP_NS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*namespace\s+([A-Za-z_\\][A-Za-z0-9_\\]*)").ok());
static PHP_TYPE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(?:(?:abstract|final|readonly)\s+)*(class|interface|trait|enum)\s+([A-Za-z_][A-Za-z0-9_]*)",
    )
    .ok()
});
static PHP_FN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(?:(?:public|protected|private|static|final|abstract)\s+)*function\s+&?\s*([A-Za-z_][A-Za-z0-9_]*)\s*\(",
    )
    .ok()
});

fn strip_ruby_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'\\' && (in_single_quote || in_double_quote) {
            escaped = true;
            continue;
        }
        if b == b'\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
        } else if b == b'"' && !in_single_quote {
            in_double_quote = !in_double_quote;
        } else if b == b'#' && !in_single_quote && !in_double_quote {
            return line.get(..i).unwrap_or(line);
        }
    }
    line
}

fn is_ruby_endless_def(rest_after_name: &str) -> bool {
    let trimmed = rest_after_name.trim_start();
    let after_params = if let Some(after_open) = trimmed.strip_prefix('(') {
        let bytes = after_open.as_bytes();
        let mut depth = 1usize;
        let mut in_single_quote = false;
        let mut in_double_quote = false;
        let mut escaped = false;
        let mut close_idx = None;
        for (i, &b) in bytes.iter().enumerate() {
            if escaped {
                escaped = false;
                continue;
            }
            if b == b'\\' && (in_single_quote || in_double_quote) {
                escaped = true;
                continue;
            }
            if b == b'\'' && !in_double_quote {
                in_single_quote = !in_single_quote;
            } else if b == b'"' && !in_single_quote {
                in_double_quote = !in_double_quote;
            } else if !in_single_quote && !in_double_quote {
                if b == b'(' {
                    depth += 1;
                } else if b == b')' {
                    depth -= 1;
                    if depth == 0 {
                        close_idx = Some(i + 1);
                        break;
                    }
                }
            }
        }
        let Some(idx) = close_idx else {
            return false;
        };
        after_open.get(idx..).unwrap_or("")
    } else {
        trimmed
    };
    let tail = after_params.trim_start();
    tail.starts_with('=')
        && !tail.starts_with("==")
        && !tail.starts_with("=>")
        && !tail.starts_with("=~")
}

#[derive(Debug)]
struct RubyFrame {
    symbol_idx: Option<usize>,
    container_name: Option<String>,
}

/// Extract `module`, `class`, `def`, and top-level constant symbols from Ruby source lines.
#[must_use]
pub fn extract_ruby_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut stack: Vec<RubyFrame> = Vec::new();
    let mut in_block_comment = false;

    for (idx, raw) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed_start = raw.trim_start();
        if trimmed_start.starts_with("=begin") {
            in_block_comment = true;
            continue;
        }
        if in_block_comment {
            if trimmed_start.starts_with("=end") {
                in_block_comment = false;
            }
            continue;
        }

        let code = strip_ruby_comment(raw).trim_end();
        let trimmed = code.trim();
        if trimmed.is_empty() {
            continue;
        }

        if RB_END_LINE_RE.as_ref().is_some_and(|re| re.is_match(code)) {
            if let Some(frame) = stack.pop()
                && let Some(sym_idx) = frame.symbol_idx
                && let Some(sym) = symbols.get_mut(sym_idx)
            {
                sym.end_line = line_no;
            }
            continue;
        }

        let is_single_line = RB_INLINE_END_RE
            .as_ref()
            .is_some_and(|re| re.is_match(code));

        let active_container = stack.iter().rev().find_map(|f| f.container_name.as_deref());

        if let Some(caps) = RB_MODULE_RE.as_ref().and_then(|re| re.captures(code))
            && let Some(name) = caps.get(1).map(|m| m.as_str())
        {
            let full = active_container.map_or_else(|| name.to_owned(), |c| format!("{c}::{name}"));
            let sym_idx = symbols.len();
            symbols.push(SymbolEntry {
                kind: "module".to_owned(),
                name: full.clone(),
                start_line: line_no,
                end_line: line_no,
                depth: stack.len(),
                detail: None,
            });
            if !is_single_line {
                stack.push(RubyFrame {
                    symbol_idx: Some(sym_idx),
                    container_name: Some(full),
                });
            }
            continue;
        }

        if let Some(caps) = RB_CLASS_RE.as_ref().and_then(|re| re.captures(code))
            && let Some(name) = caps.get(1).map(|m| m.as_str())
        {
            let full = active_container.map_or_else(|| name.to_owned(), |c| format!("{c}::{name}"));
            let sym_idx = symbols.len();
            symbols.push(SymbolEntry {
                kind: "class".to_owned(),
                name: full.clone(),
                start_line: line_no,
                end_line: line_no,
                depth: stack.len(),
                detail: None,
            });
            if !is_single_line {
                stack.push(RubyFrame {
                    symbol_idx: Some(sym_idx),
                    container_name: Some(full),
                });
            }
            continue;
        }

        if let Some(caps) = RB_DEF_RE.as_ref().and_then(|re| re.captures(code))
            && let Some(name) = caps.get(1).map(|m| m.as_str())
        {
            let rest_after_name = caps.get(0).and_then(|m| code.get(m.end()..)).unwrap_or("");
            let (kind, full) = if let Some(container) = active_container {
                ("method", format!("{container}.{name}"))
            } else {
                ("fn", name.to_owned())
            };
            let sym_idx = symbols.len();
            symbols.push(SymbolEntry {
                kind: kind.to_owned(),
                name: full,
                start_line: line_no,
                end_line: line_no,
                depth: stack.len(),
                detail: None,
            });
            if !is_single_line && !is_ruby_endless_def(rest_after_name) {
                stack.push(RubyFrame {
                    symbol_idx: Some(sym_idx),
                    container_name: None,
                });
            }
            continue;
        }

        if stack.is_empty()
            && let Some(caps) = RB_CONST_RE.as_ref().and_then(|re| re.captures(code))
            && let Some(name) = caps.get(1).map(|m| m.as_str())
        {
            symbols.push(SymbolEntry {
                kind: "const".to_owned(),
                name: name.to_owned(),
                start_line: line_no,
                end_line: line_no,
                depth: 0,
                detail: None,
            });
            continue;
        }

        if !is_single_line
            && RB_BLOCK_OPEN_RE
                .as_ref()
                .is_some_and(|re| re.is_match(code))
        {
            stack.push(RubyFrame {
                symbol_idx: None,
                container_name: None,
            });
        }
    }

    let last_line = lines.len().max(1);
    for frame in stack {
        if let Some(sym_idx) = frame.symbol_idx
            && let Some(sym) = symbols.get_mut(sym_idx)
        {
            sym.end_line = last_line;
        }
    }
    symbols
}

fn scan_php_braces(line: &str, in_block_comment: &mut bool) -> (String, i32, i32) {
    let bytes = line.as_bytes();
    let mut code = String::with_capacity(line.len());
    let mut open = 0i32;
    let mut close = 0i32;
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if *in_block_comment {
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                *in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if (in_single_quote || in_double_quote) && b == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if b == b'\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            i += 1;
            continue;
        }
        if b == b'"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            i += 1;
            continue;
        }
        if !in_single_quote && !in_double_quote {
            if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                break;
            }
            if b == b'#' && bytes.get(i + 1) != Some(&b'[') {
                break;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                *in_block_comment = true;
                i += 2;
                continue;
            }
            if b == b'{' {
                open += 1;
            } else if b == b'}' {
                close += 1;
            }
            if let Some(ch) = line.get(i..).and_then(|s| s.chars().next()) {
                code.push(ch);
                i += ch.len_utf8();
                continue;
            }
        }
        i += 1;
    }
    (code, open, close)
}

#[derive(Debug)]
struct PhpOpenSym {
    sym_idx: usize,
    target_depth: i32,
    container_name: Option<String>,
}

/// Extract `namespace`, `class`, `interface`, `trait`, `enum`, and `function`/method symbols from PHP lines.
#[must_use]
pub fn extract_php_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut open_syms: Vec<PhpOpenSym> = Vec::new();
    let mut pending_sym: Option<(usize, Option<String>)> = None;
    let mut depth = 0i32;
    let mut in_block_comment = false;

    for (idx, raw) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let (code, open_b, close_b) = scan_php_braces(raw, &mut in_block_comment);
        let trimmed = code.trim();
        let depth_before = depth;

        if let Some((sym_idx, container)) = pending_sym.take() {
            if open_b > 0 {
                open_syms.push(PhpOpenSym {
                    sym_idx,
                    target_depth: depth_before,
                    container_name: container,
                });
            } else if !trimmed.ends_with(';') {
                pending_sym = Some((sym_idx, container));
            }
        }

        let active_container = open_syms
            .iter()
            .rev()
            .find_map(|s| s.container_name.as_deref());

        if !trimmed.is_empty() {
            if let Some(caps) = PHP_NS_RE.as_ref().and_then(|re| re.captures(&code))
                && let Some(name) = caps.get(1).map(|m| m.as_str())
            {
                let sym_idx = symbols.len();
                symbols.push(SymbolEntry {
                    kind: "namespace".to_owned(),
                    name: name.to_owned(),
                    start_line: line_no,
                    end_line: line_no,
                    depth: open_syms.len(),
                    detail: None,
                });
                if open_b > 0 {
                    open_syms.push(PhpOpenSym {
                        sym_idx,
                        target_depth: depth_before,
                        container_name: None,
                    });
                }
            } else if let Some(caps) = PHP_TYPE_RE.as_ref().and_then(|re| re.captures(&code))
                && let (Some(kind), Some(name)) = (
                    caps.get(1).map(|m| m.as_str()),
                    caps.get(2).map(|m| m.as_str()),
                )
            {
                let sym_idx = symbols.len();
                symbols.push(SymbolEntry {
                    kind: kind.to_owned(),
                    name: name.to_owned(),
                    start_line: line_no,
                    end_line: line_no,
                    depth: open_syms.len(),
                    detail: None,
                });
                if open_b > 0 {
                    open_syms.push(PhpOpenSym {
                        sym_idx,
                        target_depth: depth_before,
                        container_name: Some(name.to_owned()),
                    });
                } else if !trimmed.ends_with(';') {
                    pending_sym = Some((sym_idx, Some(name.to_owned())));
                }
            } else if let Some(caps) = PHP_FN_RE.as_ref().and_then(|re| re.captures(&code))
                && let Some(name) = caps.get(1).map(|m| m.as_str())
            {
                let (kind, full) = if let Some(container) = active_container {
                    ("method", format!("{container}.{name}"))
                } else {
                    ("fn", name.to_owned())
                };
                let sym_idx = symbols.len();
                symbols.push(SymbolEntry {
                    kind: kind.to_owned(),
                    name: full,
                    start_line: line_no,
                    end_line: line_no,
                    depth: open_syms.len(),
                    detail: None,
                });
                if open_b > 0 {
                    open_syms.push(PhpOpenSym {
                        sym_idx,
                        target_depth: depth_before,
                        container_name: None,
                    });
                } else if !trimmed.ends_with(';') {
                    pending_sym = Some((sym_idx, None));
                }
            }
        }

        depth = (depth + open_b - close_b).max(0);
        if close_b > 0 {
            while let Some(top) = open_syms.last() {
                if depth <= top.target_depth {
                    let closed = open_syms.pop();
                    if let Some(frame) = closed
                        && let Some(sym) = symbols.get_mut(frame.sym_idx)
                    {
                        sym.end_line = line_no;
                    }
                } else {
                    break;
                }
            }
        }
    }

    let last_line = lines.len().max(1);
    for frame in open_syms {
        if let Some(sym) = symbols.get_mut(frame.sym_idx) {
            sym.end_line = last_line;
        }
    }
    symbols
}
