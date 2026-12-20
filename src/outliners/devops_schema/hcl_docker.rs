use std::sync::LazyLock;

use regex::Regex;

use crate::outliners::lex::{next_char_len, re_captures, re_is_match};
use crate::outliners::types::SymbolEntry;
use crate::utils::utf16::{floor_boundary, is_js_whitespace, js_trim, slice_safe_chars};

use super::shell_proto::{HeredocDelim, js_trim_end, js_trim_start};

static HCL_HEREDOC_HEAD_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^<<(-?)([A-Za-z0-9_][A-Za-z0-9_-]*)").ok());
static HCL_HEREDOC_TAIL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*(?:#|//|$)").ok());
static HCL_TWO_LABEL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"^(resource|data)\s+(?:"([^"]+)"|([A-Za-z_][A-Za-z0-9_-]*))\s+(?:"([^"]+)"|([A-Za-z_][A-Za-z0-9_-]*))\s*\{"#,
    )
    .ok()
});
static HCL_ONE_LABEL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"^(variable|output|module|provider|check)\s+(?:"([^"]+)"|([A-Za-z_][A-Za-z0-9_-]*))\s*\{"#).ok()
});
static HCL_ZERO_LABEL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(locals|terraform|moved|import)\s*\{").ok());
static HCL_ASSIGN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z_][A-Za-z0-9_-]*)\s*=(?:[^=]|$)").ok());

static DOCKER_HEREDOC_HEAD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"^(-?)[ \t]*(?:'([A-Za-z0-9_][A-Za-z0-9_-]*)'|"([A-Za-z0-9_][A-Za-z0-9_-]*)"|([A-Za-z0-9_][A-Za-z0-9_-]*))"#,
    )
    .ok()
});
static DOCKER_ESCAPE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^#\s*(?i-u:escape)\s*=\s*([\\`])\s*$").ok());
static WS_RUN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\s+").ok());
static DOCKER_INSTR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z]+)\s+(.*)$").ok());
static DOCKER_FROM_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(\S+)(?:\s+(?i-u:AS)\s+([A-Za-z0-9_.-]+))?").ok());
static IDENT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").ok());

#[derive(Default)]
struct HclScanState {
    in_block_comment: bool,
    in_string: bool,
    interp_brace_stack: Vec<usize>,
    heredoc: Option<HeredocDelim>,
}

struct HclLineScan {
    code: String,
    open_brace: usize,
    close_brace: usize,
    open_bracket: usize,
    close_bracket: usize,
    open_paren: usize,
    close_paren: usize,
    last_code_char: Option<char>,
}

fn scan_hcl_line(line: &str, state: &mut HclScanState) -> HclLineScan {
    let mut code = String::new();
    let mut open_brace = 0usize;
    let mut close_brace = 0usize;
    let mut open_bracket = 0usize;
    let mut close_bracket = 0usize;
    let mut open_paren = 0usize;
    let mut close_paren = 0usize;
    let mut last_code_char: Option<char> = None;

    if let Some(ref hd) = state.heredoc {
        let check = if hd.indented {
            js_trim(line)
        } else {
            js_trim_end(line)
        };
        if check == hd.delim {
            last_code_char = check.chars().next_back();
            state.heredoc = None;
        }
        return HclLineScan {
            code,
            open_brace,
            close_brace,
            open_bracket,
            close_bracket,
            open_paren,
            close_paren,
            last_code_char,
        };
    }

    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let ch = bytes[i];
        let next = bytes.get(i + 1).copied();

        if state.in_block_comment {
            if ch == b'*' && next == Some(b'/') {
                state.in_block_comment = false;
                i += 2;
            } else {
                i += if ch < 0x80 { 1 } else { next_char_len(line, i) };
            }
            continue;
        }

        if state.in_string {
            if ch == b'\\' {
                i += 1;
                if i < bytes.len() {
                    i += next_char_len(line, i);
                }
                continue;
            }
            if ch == b'$' && next == Some(b'{') {
                state.in_string = false;
                state.interp_brace_stack.push(0);
                i += 2;
                continue;
            }
            if ch == b'"' {
                state.in_string = false;
                last_code_char = Some('"');
            }
            i += if ch < 0x80 { 1 } else { next_char_len(line, i) };
            continue;
        }

        if ch == b'#' || (ch == b'/' && next == Some(b'/')) {
            break;
        }

        if ch == b'/' && next == Some(b'*') {
            state.in_block_comment = true;
            code.push(' ');
            i += 2;
            continue;
        }

        if ch == b'"' {
            state.in_string = true;
            if state.interp_brace_stack.is_empty() {
                let mut end_q = i + 1;
                while end_q < bytes.len() {
                    let qb = bytes[end_q];
                    if qb == b'\\' {
                        end_q += 1;
                        if end_q < bytes.len() {
                            end_q += next_char_len(line, end_q);
                        }
                        continue;
                    }
                    if qb == b'$' && bytes.get(end_q + 1).copied() == Some(b'{') {
                        break;
                    }
                    if qb == b'"' {
                        break;
                    }
                    end_q += if qb < 0x80 {
                        1
                    } else {
                        next_char_len(line, end_q)
                    };
                }
                if bytes.get(end_q).copied() == Some(b'"') {
                    if let Some(lit) = line.get(i..=end_q) {
                        code.push_str(lit);
                    }
                    state.in_string = false;
                    last_code_char = Some('"');
                    i = end_q + 1;
                    continue;
                }
            }
            code.push_str("\"\"");
            i += 1;
            continue;
        }

        if let Some(top) = state.interp_brace_stack.last_mut() {
            if ch == b'{' {
                *top += 1;
            } else if ch == b'}' {
                if *top == 0 {
                    state.interp_brace_stack.pop();
                    state.in_string = true;
                } else {
                    *top -= 1;
                }
            }
            i += if ch < 0x80 { 1 } else { next_char_len(line, i) };
            continue;
        }

        if ch == b'<' && next == Some(b'<') {
            // Ignore `<<<` sequences — only true `<<` / `<<-` open HCL heredocs.
            if bytes.get(i + 2).copied() == Some(b'<') {
                while i < bytes.len() && bytes[i] == b'<' {
                    code.push('<');
                    i += 1;
                }
                last_code_char = Some('<');
                continue;
            }
            let win_end = floor_boundary(line, i.saturating_add(128));
            let window = line.get(i..win_end).unwrap_or("");
            if let Some(hm) = re_captures(&HCL_HEREDOC_HEAD_RE, window)
                && let (Some(full), Some(delim_m)) = (hm.get(0), hm.get(2))
            {
                let rest = window.get(full.end()..).unwrap_or("");
                // Manual lookahead equivalent to `(?=\s*(?:#|//|$))` without consuming.
                if !delim_m.as_str().is_empty() && re_is_match(&HCL_HEREDOC_TAIL_RE, rest) {
                    let indented = hm.get(1).is_some_and(|m| m.as_str() == "-");
                    state.heredoc = Some(HeredocDelim {
                        delim: delim_m.as_str().to_string(),
                        indented,
                    });
                    code.push_str("<<");
                    last_code_char = Some('<');
                    i += full.end();
                    continue;
                }
            }
        }

        if ch < 0x80 {
            let c = ch as char;
            code.push(c);
            match ch {
                b'{' => open_brace += 1,
                b'}' => close_brace += 1,
                b'[' => open_bracket += 1,
                b']' => close_bracket += 1,
                b'(' => open_paren += 1,
                b')' => close_paren += 1,
                _ => {}
            }
            if !is_js_whitespace(c) {
                last_code_char = Some(c);
            }
            i += 1;
        } else if let Some(c) = line.get(i..).and_then(|s| s.chars().next()) {
            code.push(c);
            if !is_js_whitespace(c) {
                last_code_char = Some(c);
            }
            i += c.len_utf8();
        } else {
            i += 1;
        }
    }

    HclLineScan {
        code,
        open_brace,
        close_brace,
        open_bracket,
        close_bracket,
        open_paren,
        close_paren,
        last_code_char,
    }
}

fn find_hcl_end_line(lines: &[String], start_idx: usize, is_assignment: bool) -> usize {
    let mut state = HclScanState::default();
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut seen_open_brace = false;
    let max_scan = lines.len().min(start_idx.saturating_add(2_000));

    for (offset, line) in lines
        .get(start_idx..max_scan)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let i = start_idx + offset;
        let scan = scan_hcl_line(line, &mut state);
        if scan.open_brace > 0 {
            seen_open_brace = true;
        }
        brace_depth = brace_depth
            .saturating_add(scan.open_brace)
            .saturating_sub(scan.close_brace);
        bracket_depth = bracket_depth
            .saturating_add(scan.open_bracket)
            .saturating_sub(scan.close_bracket);
        paren_depth = paren_depth
            .saturating_add(scan.open_paren)
            .saturating_sub(scan.close_paren);

        if is_assignment {
            if i == start_idx && scan.last_code_char == Some('=') {
                continue;
            }
            if brace_depth == 0
                && bracket_depth == 0
                && paren_depth == 0
                && state.heredoc.is_none()
                && !state.in_block_comment
                && !state.in_string
                && state.interp_brace_stack.is_empty()
            {
                return i + 1;
            }
        } else if seen_open_brace
            && brace_depth == 0
            && bracket_depth == 0
            && paren_depth == 0
            && state.heredoc.is_none()
        {
            return i + 1;
        }
    }

    lines.len().min(max_scan)
}

#[must_use]
pub fn extract_terraform_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut state = HclScanState::default();
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;

    for (i, line) in lines.iter().enumerate() {
        let was_in_comment = state.in_block_comment;
        let was_in_heredoc = state.heredoc.is_some();
        let was_in_string = state.in_string || !state.interp_brace_stack.is_empty();
        let at_top = brace_depth == 0 && bracket_depth == 0 && paren_depth == 0;

        let scan = scan_hcl_line(line, &mut state);
        brace_depth = brace_depth
            .saturating_add(scan.open_brace)
            .saturating_sub(scan.close_brace);
        bracket_depth = bracket_depth
            .saturating_add(scan.open_bracket)
            .saturating_sub(scan.close_bracket);
        paren_depth = paren_depth
            .saturating_add(scan.open_paren)
            .saturating_sub(scan.close_paren);

        if !at_top || was_in_comment || was_in_heredoc || was_in_string {
            continue;
        }
        let code = js_trim(&scan.code);
        if code.is_empty() {
            continue;
        }

        if let Some(m2) = re_captures(&HCL_TWO_LABEL_RE, code)
            && let Some(kind) = m2.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            let type_name = m2
                .get(2)
                .or_else(|| m2.get(3))
                .map(|m| m.as_str())
                .filter(|s| !s.is_empty());
            let local_name = m2
                .get(4)
                .or_else(|| m2.get(5))
                .map(|m| m.as_str())
                .filter(|s| !s.is_empty());
            if let (Some(tn), Some(ln)) = (type_name, local_name) {
                symbols.push(SymbolEntry {
                    kind: kind.to_string(),
                    name: format!("{tn}.{ln}"),
                    start_line: i + 1,
                    end_line: find_hcl_end_line(lines, i, false),
                    depth: 0,
                    detail: None,
                });
                continue;
            }
        }

        if let Some(m1) = re_captures(&HCL_ONE_LABEL_RE, code)
            && let Some(kind) = m1.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            let label = m1
                .get(2)
                .or_else(|| m1.get(3))
                .map(|m| m.as_str())
                .filter(|s| !s.is_empty());
            if let Some(lbl) = label {
                symbols.push(SymbolEntry {
                    kind: kind.to_string(),
                    name: lbl.to_string(),
                    start_line: i + 1,
                    end_line: find_hcl_end_line(lines, i, false),
                    depth: 0,
                    detail: None,
                });
                continue;
            }
        }

        if let Some(m0) = re_captures(&HCL_ZERO_LABEL_RE, code)
            && let Some(kind) = m0.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            symbols.push(SymbolEntry {
                kind: kind.to_string(),
                name: kind.to_string(),
                start_line: i + 1,
                end_line: find_hcl_end_line(lines, i, false),
                depth: 0,
                detail: None,
            });
            continue;
        }

        if let Some(ma) = re_captures(&HCL_ASSIGN_RE, code)
            && let Some(name) = ma.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            symbols.push(SymbolEntry {
                kind: "key".to_string(),
                name: name.to_string(),
                start_line: i + 1,
                end_line: find_hcl_end_line(lines, i, true),
                depth: 0,
                detail: None,
            });
        }
    }

    symbols
}

fn find_dockerfile_heredoc_delims(instruction: &str) -> Vec<HeredocDelim> {
    let mut delims: Vec<HeredocDelim> = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let bytes = instruction.as_bytes();
    let mut c = 0usize;

    while c < bytes.len() {
        let ch = bytes[c];
        if in_single {
            if ch == b'\'' {
                in_single = false;
            }
            c += if ch < 0x80 {
                1
            } else {
                next_char_len(instruction, c)
            };
            continue;
        }
        if in_double {
            if ch == b'\\' {
                c += 1;
                if c < bytes.len() {
                    c += next_char_len(instruction, c);
                }
                continue;
            }
            if ch == b'"' {
                in_double = false;
            }
            c += if ch < 0x80 {
                1
            } else {
                next_char_len(instruction, c)
            };
            continue;
        }
        if ch == b'\\' {
            c += 1;
            if c < bytes.len() {
                c += next_char_len(instruction, c);
            }
            continue;
        }
        if ch == b'\'' {
            in_single = true;
            c += 1;
            continue;
        }
        if ch == b'"' {
            in_double = true;
            c += 1;
            continue;
        }
        if ch == b'#' {
            let starts_comment = c == 0
                || instruction
                    .get(..c)
                    .and_then(|s| s.chars().next_back())
                    .is_some_and(is_js_whitespace);
            if starts_comment {
                break;
            }
        }
        if ch == b'<' && bytes.get(c + 1).copied() == Some(b'<') {
            // Ignore bash here-strings (`<<<word`) — only true `<<` / `<<-` open heredocs.
            if bytes.get(c + 2).copied() == Some(b'<') {
                while c < bytes.len() && bytes[c] == b'<' {
                    c += 1;
                }
                continue;
            }
            let start = c + 2;
            let win_end = floor_boundary(instruction, c.saturating_add(130));
            let window = instruction.get(start..win_end).unwrap_or("");
            if let Some(hm) = re_captures(&DOCKER_HEREDOC_HEAD_RE, window)
                && let Some(full) = hm.get(0)
            {
                let delim = hm
                    .get(2)
                    .or_else(|| hm.get(3))
                    .or_else(|| hm.get(4))
                    .map(|m| m.as_str())
                    .filter(|s| !s.is_empty());
                // Manual lookahead equivalent to `(?=\s|$|;|&|\||>|<|\))` without consuming.
                let tail_ok = window
                    .get(full.end()..)
                    .and_then(|s| s.chars().next())
                    .is_none_or(|nc| {
                        is_js_whitespace(nc) || matches!(nc, ';' | '&' | '|' | '>' | '<' | ')')
                    });
                if let Some(d) = delim
                    && tail_ok
                {
                    let indented = hm.get(1).is_some_and(|m| m.as_str() == "-");
                    delims.push(HeredocDelim {
                        delim: d.to_string(),
                        indented,
                    });
                    c += 2 + full.end();
                    continue;
                }
            }
        }
        c += if ch < 0x80 {
            1
        } else {
            next_char_len(instruction, c)
        };
    }

    delims
}

pub fn extract_dockerfile_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut stage_indices: Vec<usize> = Vec::new();
    let mut escape_char = b'\\';

    // Check optional Dockerfile parser directive `# escape=\` or `# escape=\`` at top of file.
    for line in lines.iter().take(5) {
        let trimmed = js_trim(line);
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.starts_with('#') {
            break;
        }
        if let Some(esc_match) = re_captures(&DOCKER_ESCAPE_RE, trimmed)
            && let Some(&b) = esc_match.get(1).and_then(|m| m.as_str().as_bytes().first())
        {
            escape_char = b;
            break;
        }
    }

    let mut i = 0usize;
    let mut has_active_stage = false;

    while i < lines.len() {
        let trimmed = js_trim(&lines[i]);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }

        let start_idx = i;
        let mut parts: Vec<String> = Vec::new();
        let mut end_idx = i;

        while end_idx < lines.len() {
            let cur = &lines[end_idx];
            let cur_trim = js_trim(cur);
            if end_idx > start_idx && cur_trim.starts_with('#') {
                end_idx += 1;
                continue;
            }
            let rtrimmed = js_trim_end(cur);
            let rbytes = rtrimmed.as_bytes();
            let has_cont = !rbytes.is_empty()
                && rbytes.last().copied() == Some(escape_char)
                && (rbytes.len() < 2 || rbytes.get(rbytes.len() - 2).copied() != Some(escape_char));
            let clean_part = if has_cont {
                js_trim(rtrimmed.get(..rtrimmed.len() - 1).unwrap_or(""))
            } else {
                cur_trim
            };
            if !clean_part.is_empty() {
                parts.push(clean_part.to_string());
            }

            if has_cont {
                end_idx += 1;
                continue;
            }
            break;
        }

        let raw_joined = parts.join(" ");
        let joined_owned = WS_RUN_RE.as_ref().map_or_else(
            || raw_joined.clone(),
            |re| re.replace_all(&raw_joined, " ").into_owned(),
        );
        let joined = js_trim(&joined_owned);

        let heredoc_delims = find_dockerfile_heredoc_delims(joined);
        for hd in heredoc_delims {
            end_idx += 1;
            while end_idx < lines.len() {
                let hd_line = if hd.indented {
                    js_trim(&lines[end_idx])
                } else {
                    js_trim_end(&lines[end_idx])
                };
                if hd_line == hd.delim {
                    break;
                }
                end_idx += 1;
            }
        }

        if let Some(instr_match) = re_captures(&DOCKER_INSTR_RE, joined)
            && let (Some(kw_m), Some(rest_m)) = (instr_match.get(1), instr_match.get(2))
        {
            let kw = kw_m.as_str().to_ascii_uppercase();
            let mut rest = js_trim(rest_m.as_str());

            if kw == "FROM" {
                while rest.starts_with("--") {
                    let Some(sp) = rest.find(is_js_whitespace) else {
                        break;
                    };
                    rest = js_trim_start(rest.get(sp..).unwrap_or(""));
                }
                let from_match = re_captures(&DOCKER_FROM_RE, rest);
                let image = from_match
                    .as_ref()
                    .and_then(|c| c.get(1))
                    .map_or(rest, |m| m.as_str());
                let alias = from_match
                    .as_ref()
                    .and_then(|c| c.get(2))
                    .map(|m| m.as_str())
                    .filter(|s| !s.is_empty());
                let stage_name = match alias {
                    Some(a) => format!("{image} AS {a}"),
                    None => image.to_string(),
                };
                let sym_idx = symbols.len();
                symbols.push(SymbolEntry {
                    kind: "stage".to_string(),
                    name: slice_safe_chars(&stage_name, 64).to_string(),
                    start_line: start_idx + 1,
                    end_line: lines.len().min(end_idx + 1),
                    depth: 0,
                    detail: None,
                });
                stage_indices.push(sym_idx);
                has_active_stage = true;
            } else if kw == "ARG" {
                let arg_names: Vec<&str> = rest
                    .split(is_js_whitespace)
                    .filter(|tok| !tok.is_empty())
                    .map(|tok| js_trim(tok.split('=').next().unwrap_or("")))
                    .filter(|n| re_is_match(&IDENT_RE, n))
                    .collect();
                let label = if arg_names.is_empty() {
                    slice_safe_chars(rest, 48).to_string()
                } else {
                    arg_names.join(", ")
                };
                if !label.is_empty() {
                    symbols.push(SymbolEntry {
                        kind: "arg".to_string(),
                        name: label,
                        start_line: start_idx + 1,
                        end_line: lines.len().min(end_idx + 1),
                        depth: usize::from(has_active_stage),
                        detail: None,
                    });
                }
            } else if kw == "ENTRYPOINT" || kw == "CMD" {
                symbols.push(SymbolEntry {
                    kind: kw.to_ascii_lowercase(),
                    name: slice_safe_chars(rest, 60).to_string(),
                    start_line: start_idx + 1,
                    end_line: lines.len().min(end_idx + 1),
                    depth: usize::from(has_active_stage),
                    detail: None,
                });
            }
        }

        i = (start_idx + 1).max(end_idx + 1);
    }

    for (idx, &sym_idx) in stage_indices.iter().enumerate() {
        let Some(start_line) = symbols.get(sym_idx).map(|s| s.start_line) else {
            continue;
        };
        let mut bound = stage_indices
            .get(idx + 1)
            .and_then(|&next_idx| symbols.get(next_idx))
            .map_or(lines.len(), |next| next.start_line.saturating_sub(1));
        while bound > start_line {
            let line_trim = lines.get(bound - 1).map_or("", |l| js_trim(l));
            if !line_trim.is_empty() && !line_trim.starts_with('#') {
                break;
            }
            bound -= 1;
        }
        if let Some(stage) = symbols.get_mut(sym_idx) {
            stage.end_line = start_line.max(bound);
        }
    }

    symbols
}
