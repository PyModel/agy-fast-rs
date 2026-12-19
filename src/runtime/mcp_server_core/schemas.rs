use super::{
    MCP_CALL_BUDGET_SEC, McpToolAnnotations, McpToolDefinition, ResolvedEditsFormat,
    ResolvedHostCompat, SchemaCompatMode, json, json_object, sanitize_schema_to_minimal_subset,
};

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

pub(super) fn build_apply_edits_tool_definition(compat: &ResolvedHostCompat) -> McpToolDefinition {
    let prefer_string_edits = compat.edits_format == ResolvedEditsFormat::String;
    let edits_schema = if prefer_string_edits {
        json!({
            "type": "string",
            "description": "JSON array string (1-50 files): [{\"path\",\"expectedRev\"?,\"hunks\"?:[{\"target\",\"replacement\",\"startLine\"?,\"endLine\"?,\"replaceAll\"?}],\"create\"?,\"overwrite\"?}]. Copy expectedRev from read_slices. Exact target in 1-based window (all if replaceAll). Nonempty hunks XOR full-file create. overwrite allows replacing via create. Native arrays also work, but call_mcp_tool can turn long ones into []."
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
        "Atomic edits. One edits entry per file. Copy exact target text. Omit line bounds for a unique target (1-based). bestEffort writes valid files. dryRun validates only. verify runs in cwd after writes (60s/4000 chars, {MCP_CALL_BUDGET_SEC}s max, CI=1). diff shows +-2 lines. 8800B UTF-8 max. Absolute cwd if no roots/list."
    );
    let description = if prefer_string_edits {
        base_desc
    } else {
        format!(
            "{base_desc} Use create XOR hunks; overwrite replaces files; replaceAll covers scope."
        )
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
                "verify": { "type": "string" },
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

pub(super) fn build_batch_search_tool_definition() -> McpToolDefinition {
    McpToolDefinition {
        name: "batch_search".to_owned(),
        description: "Parallel text|regex|symbol|related|fuzzy|glob(*/{a,b}, no |)|git(read-only). outputMode (not type): content|files_with_matches|count. Query path (alias cwd). Abs cwd if no roots/list. symbol=def-first, related=imports/tests, enclosing=fn/class. Skips lockfiles, *.min.*, *.map. Defaults: content, contextLines=0(<=20), maxResults=40, maxChars=8500 (8800B).".to_owned(),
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
                                "enum": ["text", "regex", "glob", "fuzzy", "git", "symbol", "related"]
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
                            "enclosing": { "type": "boolean" }
                        },
                        "required": ["type", "pattern"]
                    }
                },
                "maxChars": { "type": "integer", "minimum": 500, "maximum": 8800 }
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

pub(super) fn build_read_slices_tool_definition() -> McpToolDefinition {
    McpToolDefinition {
        name: "read_slices".to_owned(),
        description: "Batch outlines (TS/JS/HTML/Vue/Svelte/CSS/Py/GDScript/Go/Rust/Java/MD/JSON/YAML; prefer 5-8 medium/large, max 40), symbol bodies, + tiny <=120-line slices. For >150 known lines total, prefer parallel read_file(StartLine, EndLine) if available (agy: 46KB/call, no remote check). Absolute cwd if no roots/list (Desktop 2.0 Hub). symbols: 'path::sym1,Cls.m'; lineRanges: 'path:start-end,s2-e2'; slices: 1-based [start,end]. maxChars 8500; 8800B cap.".to_owned(),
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
                "slices": {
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
                },
                "lineRanges": {
                    "type": "array",
                    "maxItems": 30,
                    "items": { "type": "string" }
                },
                "maxChars": { "type": "integer", "minimum": 1000, "maximum": 8800 }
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

pub(super) fn build_quick_outline_tool_definition() -> McpToolDefinition {
    McpToolDefinition {
        name: "quick_outline".to_owned(),
        description: "Fast symbol/section outlines or signatures-only skeleton (mode='skeleton') for large files (TS/JS/HTML/Vue/Svelte/CSS/Py/GDScript/Go/Rust/Java/MD/JSON/YAML; prefer 5-8 medium/large, more for small/skeleton, max 40) before ranged read_file. Absolute cwd if no roots/list (Desktop 2.0 Hub). maxChars default 8500; 8800B UTF-8 max.".to_owned(),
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
                "maxChars": { "type": "integer", "minimum": 1000, "maximum": 8800 }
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

pub(super) fn build_run_checks_tool_definition() -> McpToolDefinition {
    McpToolDefinition {
        name: "run_checks".to_owned(),
        description: format!(
            "Batch >=2 independent tests, builds, lints, or pass/fail checks concurrently (for 1 command or stdout inspection, use run_command; use parallel run_command for full-stdout CLI queries). Defaults CI=1 (override with empty CI=). outputMode='compact' default (1-line pass summary + failures); use 'full' ONLY to inspect passing (exit-0) warnings. concurrency=4; failFast aborts remaining cmds on first fail. timeoutSec=60; shared {MCP_CALL_BUDGET_SEC}s budget (agy drops at 180s; unstarted marked not run). Abs cwd if no roots/list; command.cwd overrides; name is label. maxChars 8000; 8800B."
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
                "maxChars": { "type": "integer", "minimum": 500, "maximum": 8800 }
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
