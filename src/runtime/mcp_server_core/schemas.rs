use super::{
    MCP_CALL_BUDGET_SEC, McpToolAnnotations, McpToolDefinition, ResolvedEditsFormat,
    ResolvedHostCompat, SchemaCompatMode, json, json_object, sanitize_schema_to_minimal_subset,
};
use crate::utils::output_filter::DEFAULT_INLINE_MAX_BYTES;

pub(super) fn apply_schema_compat(
    def: McpToolDefinition,
    mode: SchemaCompatMode,
) -> McpToolDefinition {
    match mode {
        SchemaCompatMode::Standard => def,
        SchemaCompatMode::Minimal => McpToolDefinition {
            input_schema: sanitize_schema_to_minimal_subset(&def.input_schema),
            ..def
        },
    }
}

#[optimize(size)]
pub(super) fn build_apply_edits_tool_definition(compat: &ResolvedHostCompat) -> McpToolDefinition {
    let prefer_string_edits = compat.edits_format == ResolvedEditsFormat::String;
    let edits_schema = if prefer_string_edits {
        json!({
            "type": "string",
            "description": "JSON array string (1-50 files): [{\"path\",\"expectedRev\"?,\"hunks\"?:[{\"target\",\"replacement\",\"startLine\"?,\"endLine\"?,\"replaceAll\"?}],\"create\"?,\"overwrite\"?}]. Copy expectedRev from read_slices. Exact target in 1-based window (all if replaceAll). Nonempty hunks XOR full-file create. overwrite allows replacing via create. With call_mcp_tool encode the whole list as one JSON string to preserve hunks."
        })
    } else {
        json!({
            "type": "array",
            "minItems": 1,
            "maxItems": 50,
            "items": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "expectedRev": { "type": "string", "description": "12 hex digits from read_slices" },
                    "hunks": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "target": { "type": "string" },
                                "replacement": { "type": "string" },
                                "startLine": { "type": "integer", "minimum": 1 },
                                "endLine": { "type": "integer", "minimum": 1 },
                                "replaceAll": { "type": "boolean" }
                            },
                            "required": ["target", "replacement"]
                        }
                    },
                    "create": { "type": "string" },
                    "overwrite": { "type": "boolean" }
                },
                "required": ["path"]
            }
        })
    };

    let base_desc = format!(
        "Atomic multi-file edits (1 entry/file, copy a unique current target or bound it by line). bestEffort writes valid files; dryRun validates; diff shows +-2 lines; verify runs post-write (60s/4000c, {MCP_CALL_BUDGET_SEC}s max, CI=1). 9600B max; abs cwd if no roots/list."
    );
    let description = if prefer_string_edits {
        base_desc
    } else {
        format!("{base_desc} create XOR hunks; overwrite replaces; replaceAll covers scope.")
    };

    McpToolDefinition {
        name: "apply_edits".to_owned(),
        description,
        input_schema: json_object(json!({
            "type": "object",
            "properties": {
                "cwd": { "type": "string" },
                "edits": edits_schema,
                "dryRun": { "type": "boolean" },
                "bestEffort": { "type": "boolean" },
                "rollbackOnVerifyFail": { "type": "boolean", "description": "Restore unchanged writes if verify fails. True requires verify and excludes bestEffort." },
                "diff": { "type": "boolean" },
                "verify": { "type": "string", "description": "Optional command. Omit to skip verification. Never pass a boolean." },
                "verifyTimeoutSec": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MCP_CALL_BUDGET_SEC
                },
                "maxVerifyChars": {
                    "type": "integer",
                    "minimum": 300,
                    "maximum": 7500
                }
            },
            "required": ["edits"]
        })),
        annotations: Some(McpToolAnnotations {
            title: Some("Apply Batched Edits".to_owned()),
            read_only_hint: Some(false),
            destructive_hint: Some(true),
            idempotent_hint: Some(false),
            open_world_hint: Some(true),
        }),
        meta: None,
    }
}

#[optimize(size)]
pub(super) fn build_batch_search_tool_definition() -> McpToolDefinition {
    McpToolDefinition {
        name: "batch_search".to_owned(),
        description: "Parallel text|regex|symbol|related|bm25|impact|fuzzy|glob(*/{a,b}; ./*=top-level)|git(ro). outputMode: content|files_with_matches|count. Query path/cwd; abs cwd if no roots/list. Skips lockfiles/*.min.*/*.map. Defaults: content, contextLines=0(<=20). 40 matches show text, the rest line numbers; maxResults(<=200) limits both. 9600B max.".to_owned(),
        input_schema: json_object(json!({
            "type": "object",
            "properties": {
                "cwd": { "type": "string" },
                "queries": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 20,
                    "items": {
                        "type": "object",
                        "properties": {
                            "type": {
                                "type": "string",
                                "enum": ["text", "regex", "glob", "fuzzy", "git", "symbol", "related", "bm25", "impact"]
                            },
                            "pattern": { "type": "string" },
                            "path": { "type": "string" },
                            "cwd": { "type": "string" },
                            "glob": { "type": "string" },
                            "multiline": { "type": "boolean" },
                            "outputMode": {
                                "type": "string",
                                "enum": ["content", "files_with_matches", "count"]
                            },
                            "fileType": { "type": "string" },
                            "sortBy": { "type": "string", "enum": ["path", "mtime"] },
                            "caseSensitive": { "type": "boolean" },
                            "contextLines": { "type": "integer", "minimum": 0 },
                            "maxResults": { "type": "integer", "minimum": 1, "maximum": 200 },
                            "enclosing": { "type": "boolean" },
                            "dedup": { "type": "boolean" },
                            "groupNoisy": { "type": "boolean" }
                        },
                        "required": ["type", "pattern"]
                    }
                },
                "maxChars": { "type": "integer", "minimum": 500, "maximum": DEFAULT_INLINE_MAX_BYTES }
            },
            "required": ["queries"]
        })),
        annotations: Some(McpToolAnnotations {
            title: Some("Batched Workspace Search".to_owned()),
            read_only_hint: Some(true),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
        }),
        meta: None,
    }
}

#[optimize(size)]
pub(super) fn build_read_slices_tool_definition(compat: &ResolvedHostCompat) -> McpToolDefinition {
    let prefer_string_slices = compat.edits_format == ResolvedEditsFormat::String;
    let slices_schema = if prefer_string_slices {
        json!({
            "type": "string",
            "description": "JSON array string (max 30): [{\"path\",\"ranges\":[[start,end],...]}] or ['path:s-e']. Prefer lineRanges for simple slices. Native arrays also work, but call_mcp_tool can turn nested ones into []."
        })
    } else {
        json!({
            "type": "array",
            "maxItems": 30,
            "items": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "ranges": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "array",
                            "minItems": 2,
                            "maxItems": 2,
                            "items": { "type": "integer", "minimum": 1 }
                        }
                    }
                },
                "required": ["path", "ranges"]
            }
        })
    };

    McpToolDefinition {
        name: "read_slices".to_owned(),
        description: "Batch outlines (max 40), symbol bodies ('path::sym,Cls.m'), <=120-line slices ('path:s-e', 1-based), or budgeted QUBO context pack ({pack:{query}}). delta skips seen spans. For >150 known lines use parallel read_file. Abs cwd if no roots/list. 9600B max.".to_owned(),
        input_schema: json_object(json!({
            "type": "object",
            "properties": {
                "cwd": { "type": "string" },
                "outlines": {
                    "type": "array",
                    "maxItems": 40,
                    "items": { "type": "string" }
                },
                "skeletonFallback": { "type": "boolean", "description": "Show signatures and replay ranges for oversized symbols." },
                "symbols": {
                    "type": "array",
                    "maxItems": 30,
                    "items": { "type": "string" }
                },
                "slices": slices_schema,
                "lineRanges": {
                    "type": "array",
                    "maxItems": 30,
                    "items": { "type": "string" }
                },
                "pack": {
                    "type": "object",
                    "description": "Token-budgeted context pack (BM25 + call graph).",
                    "properties": {
                        "query": { "type": "string" },
                        "path": { "type": "string" },
                        "maxChars": { "type": "integer", "minimum": 500, "maximum": DEFAULT_INLINE_MAX_BYTES }
                    },
                    "required": ["query"]
                },
                "delta": { "type": "boolean", "description": "Emit unchanged stubs for ranges already read." },
                "maxChars": { "type": "integer", "minimum": 1000, "maximum": DEFAULT_INLINE_MAX_BYTES }
            }
        })),
        annotations: Some(McpToolAnnotations {
            title: Some("Read Symbol Slices & Outlines".to_owned()),
            read_only_hint: Some(true),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
        }),
        meta: None,
    }
}

#[optimize(size)]
pub(super) fn build_quick_outline_tool_definition() -> McpToolDefinition {
    McpToolDefinition {
        name: "quick_outline".to_owned(),
        description: "Fast outlines or signatures-only skeleton (mode='skeleton') for up to 40 files before ranged read_file. Abs cwd if no roots/list. 9600B max.".to_owned(),
        input_schema: json_object(json!({
            "type": "object",
            "properties": {
                "cwd": { "type": "string" },
                "paths": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 40,
                    "items": { "type": "string" }
                },
                "mode": { "type": "string", "enum": ["outline", "skeleton"] },
                "maxChars": { "type": "integer", "minimum": 1000, "maximum": DEFAULT_INLINE_MAX_BYTES }
            },
            "required": ["paths"]
        })),
        annotations: Some(McpToolAnnotations {
            title: Some("Quick Symbol Outline".to_owned()),
            read_only_hint: Some(true),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
        }),
        meta: None,
    }
}

#[optimize(size)]
pub(super) fn build_run_checks_tool_definition() -> McpToolDefinition {
    McpToolDefinition {
        name: "run_checks".to_owned(),
        description: format!(
            "Run >=2 independent checks concurrently (1 cmd/stdout: use run_command). CI=1 default (override with CI=). Shows up to 2 KB per check; longer logs become a summary (failures keep their errors). concurrency=4; failFast stops on first fail; timeoutSec=60 ({MCP_CALL_BUDGET_SEC}s shared). Abs cwd if no roots/list; 9600B max."
        ),
        input_schema: json_object(json!({
            "type": "object",
            "properties": {
                "cwd": { "type": "string" },
                "commands": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 12,
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" },
                            "command": { "type": "string" },
                            "cwd": { "type": "string" },
                            "timeoutSec": {
                                "type": "integer",
                                "minimum": 1,
                                "maximum": MCP_CALL_BUDGET_SEC
                            }
                        },
                        "required": ["command"]
                    }
                },
                "concurrency": { "type": "integer", "minimum": 1, "maximum": 8 },
                "timeoutSec": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MCP_CALL_BUDGET_SEC
                },
                "outputMode": { "type": "string", "enum": ["compact", "full"] },
                "failFast": { "type": "boolean" },
                "maxChars": { "type": "integer", "minimum": 500, "maximum": DEFAULT_INLINE_MAX_BYTES }
            },
            "required": ["commands"]
        })),
        annotations: Some(McpToolAnnotations {
            title: Some("Run Concurrent Checks".to_owned()),
            read_only_hint: Some(false),
            destructive_hint: Some(true),
            idempotent_hint: Some(false),
            open_world_hint: Some(true),
        }),
        meta: None,
    }
}
