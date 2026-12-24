//! Build the staged graph from index blobs only. A working-tree graph can have different
//! line numbers, deleted callers, and untracked files. Never put this graph in its cache.

use std::path::Path;
use std::sync::Arc;

use crate::tools::batch_search::QueryBudgetContext;
use crate::utils::fs_utils::DEFAULT_IGNORE_DIRS;
use crate::utils::workspace_cache::call_graph::LoadedCallGraph;
use crate::utils::workspace_cache::call_graph::build::{
    MAX_GRAPH_FILES, MAX_INDEX_FILE_BYTES, assemble_call_graph, extract_source,
};
use crate::utils::workspace_cache::call_graph::extract::language_for_path;
use crate::utils::workspace_cache::content_sha256;

use super::run_git;

const MAX_BLOB_BATCH: usize = 128;
const MAX_BATCH_BYTES: usize = 2 * 1024 * 1024;
const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;

pub(super) async fn manifest(root: &Path, budget: &QueryBudgetContext) -> Result<String, String> {
    let (files, truncated) = run_git(
        root,
        true,
        &[
            "ls-files",
            "-z",
            "--format=%(objectmode) %(stage) %(objectsize) %(objectname) %(path)",
            "--",
            ".",
        ],
        MAX_MANIFEST_BYTES,
        budget,
    )
    .await?;
    if truncated || files.contains('\u{fffd}') {
        return Err("impact @staged could not read the complete index listing".to_owned());
    }
    Ok(files)
}

pub(super) fn contains_path(files: &str, scope: &str) -> bool {
    files.split_terminator('\0').any(|row| {
        row.splitn(5, ' ')
            .nth(4)
            .is_some_and(|path| Path::new(path).starts_with(scope))
    })
}

struct Blob<'a> {
    path: &'a str,
    language: &'static str,
    oid: &'a str,
    size: usize,
}

fn parse_manifest(files: &str) -> Result<(Vec<Blob<'_>>, bool), String> {
    let mut blobs = Vec::new();
    let mut truncated = false;
    for row in files.split_terminator('\0') {
        let mut fields = row.splitn(5, ' ');
        let (Some(mode), Some(stage), Some(size), Some(oid), Some(path)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Err("impact @staged invalid index record".to_owned());
        };
        if stage != "0" {
            return Err("impact @staged requires a resolved index".to_owned());
        }
        if !matches!(mode, "100644" | "100755")
            || path
                .split('/')
                .any(|p| p.starts_with('.') || DEFAULT_IGNORE_DIRS.contains(p))
        {
            continue;
        }
        let Some(language) = language_for_path(path) else {
            continue;
        };
        if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("impact @staged invalid object name".to_owned());
        }
        let size = size
            .parse::<usize>()
            .map_err(|_| "impact @staged missing object size")?;
        if size as u64 > MAX_INDEX_FILE_BYTES || blobs.len() >= MAX_GRAPH_FILES {
            truncated = true;
            continue;
        }
        blobs.push(Blob {
            path,
            language,
            oid,
            size,
        });
    }
    Ok((blobs, truncated))
}

pub(super) async fn load(
    root: &Path,
    files: &str,
    budget: &QueryBudgetContext,
) -> Result<LoadedCallGraph, String> {
    let (blobs, mut truncated) = parse_manifest(files)?;
    let mut extracted = Vec::with_capacity(blobs.len());
    let mut pending = blobs.as_slice();
    let mut batch_limit = MAX_BLOB_BATCH;
    while !pending.is_empty() {
        // Git prints blob objects verbatim in argument order. Bound both command length
        // and stdout, then verify the framing before assigning bytes to any source path.
        let mut total = 0;
        let mut args = vec!["show", "--no-textconv", "--no-color", "--no-ext-diff"];
        let mut count = 0;
        for blob in pending.iter().take(batch_limit) {
            if total + blob.size > MAX_BATCH_BYTES {
                break;
            }
            total += blob.size;
            args.push(blob.oid);
            count += 1;
        }
        args.push("--");
        let (out, clipped) = run_git(root, true, &args, total + 1, budget).await?;
        if count == 0 || clipped {
            return Err("impact @staged incomplete blob data".to_owned());
        }
        if out.len() != total {
            // The process API decodes output. Isolate a legacy encoding whose decoded
            // byte count no longer matches Git's size, preserving the other records.
            if count > 1 {
                batch_limit = count / 2;
            } else {
                truncated = true;
                pending = &pending[1..];
                batch_limit = MAX_BLOB_BATCH;
            }
            continue;
        }
        batch_limit = MAX_BLOB_BATCH;
        let (batch, rest) = pending.split_at(count);
        pending = rest;
        let mut bytes = out.as_bytes();
        for blob in batch {
            if budget.remaining_ms() == 0 {
                return Err("impact @staged exceeded the call deadline".to_owned());
            }
            let (body, tail) = bytes.split_at(blob.size);
            bytes = tail;
            let Some(source) = extract_source(
                blob.path,
                blob.path,
                blob.language,
                content_sha256(body),
                body,
            ) else {
                truncated = true;
                continue;
            };
            extracted.push(source);
        }
    }
    let graph = assemble_call_graph(extracted.iter())?;
    Ok(LoadedCallGraph {
        graph: Arc::new(graph),
        truncated,
    })
}
