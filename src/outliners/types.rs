//! Shared types for all 13 language outliners (`src/tools/outliners/types.ts`).

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolEntry {
    pub kind: String,
    pub name: String,
    pub start_line: usize,
    pub end_line: usize,
    pub depth: usize,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BraceLang {
    Js,
    C,
    Go,
    Rust,
    Shell,
    Json,
    Css,
}

#[derive(Debug, Clone, Default)]
pub struct ScanState {
    pub in_block_comment: bool,
    /// Tracks open `{` depth inside `${...}` of nested template strings.
    pub template_expr_stack: Vec<usize>,
    pub in_backtick: bool,
    pub paren_depth: usize,
    pub rust_raw_hashes: usize,
}
