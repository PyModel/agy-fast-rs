//! Port of `src/protocol/mcp.ts`.
//!
//! Async MCP `JSON-RPC` 2.0 stdio server supporting both `NDJSON` and
//! `Content-Length` / `Content-Type` LSP-style header framing, batch arrays,
//! notifications, registration-ordered tool definitions, and lazy `roots/list`.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::task::{JoinHandle, JoinSet};

use crate::utils::utf16::js_trim;

/// Maximum permitted `NDJSON` line or `Content-Length` payload size in bytes (64 MiB).
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Supported MCP protocol versions negotiated during `initialize`.
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 4] =
    ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Fallback MCP protocol version when the client requests an unsupported version.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

const ROOTS_REQUEST_TIMEOUT_MS: u64 = 1_000;
const MAX_KNOWN_ROOTS_IDS: usize = 64;
const MAX_HEADER_BYTES: usize = 16_384;
const READ_CHUNK_BYTES: usize = 16_384;
const MAX_BATCH_SIZE: usize = 64;
const MAX_CONCURRENT_TOOLS: usize = 16;
const OUTGOING_CHANNEL_CAPACITY: usize = 256;

/// Optional MCP tool behavioral annotations (`tools/list`, MCP 2025-03-26+).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpToolAnnotations {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

/// Tool schema advertised by `tools/list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<McpToolAnnotations>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Map<String, Value>>,
}

/// Static or lazily evaluated tool definition provider.
#[expect(
    clippy::large_enum_variant,
    reason = "Static variant holds a single tool schema registered once at server startup"
)]
#[derive(Clone)]
pub enum McpToolDefinitionProvider {
    Static(McpToolDefinition),
    Dynamic(Arc<dyn Fn() -> McpToolDefinition + Send + Sync>),
}

impl From<McpToolDefinition> for McpToolDefinitionProvider {
    fn from(def: McpToolDefinition) -> Self {
        Self::Static(def)
    }
}

impl McpToolDefinitionProvider {
    fn resolve(&self) -> McpToolDefinition {
        match self {
            Self::Static(def) => def.clone(),
            Self::Dynamic(provider) => provider(),
        }
    }
}

/// Client metadata extracted from `initialize.params.clientInfo`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpClientInfo {
    pub name: Option<String>,
    pub version: Option<String>,
}

/// Information passed to the `on_initialize` callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpInitializeInfo {
    pub client_info: Option<McpClientInfo>,
    pub protocol_version: String,
}

/// Text result returned by an MCP tool handler.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpToolResult {
    pub text: String,
    pub is_error: bool,
}

/// Boxed future returned by an [`McpToolHandler`].
pub type McpToolFuture = Pin<Box<dyn Future<Output = Result<McpToolResult, String>> + Send>>;

/// Async callback invoked for `tools/call`.
pub type McpToolHandler = Arc<dyn Fn(Map<String, Value>) -> McpToolFuture + Send + Sync>;

/// Workspace roots callback invoked when `roots/list` succeeds.
pub type WorkspaceRootsCallback = Arc<dyn Fn(Vec<String>) + Send + Sync>;

/// Predicate deciding whether a `tools/call` needs a lazy `roots/list` fetch.
pub type ShouldRequestRootsCallback = Arc<dyn Fn(&str, &Map<String, Value>) -> bool + Send + Sync>;

/// Callback invoked during `initialize`.
pub type InitializeCallback = Arc<dyn Fn(McpInitializeInfo) + Send + Sync>;

/// Optional callback supplying extra `_meta` merged into every `tools/list` entry.
pub type ToolDefinitionMetaCallback = Arc<dyn Fn() -> Option<Map<String, Value>> + Send + Sync>;

/// Configuration options for [`McpStdioServer`].
#[derive(Default)]
pub struct McpServerOptions {
    pub name: String,
    pub version: String,
    pub on_workspace_roots: Option<WorkspaceRootsCallback>,
    pub should_request_roots: Option<ShouldRequestRootsCallback>,
    pub on_initialize: Option<InitializeCallback>,
    pub tool_definition_meta: Option<ToolDefinitionMetaCallback>,
    pub roots_timeout_ms: Option<u64>,
    pub max_frame_bytes: Option<usize>,
}

#[derive(Clone)]
struct RegisteredTool {
    definition: McpToolDefinitionProvider,
    handler: McpToolHandler,
}

struct PendingRoots {
    seq: u64,
    timer: JoinHandle<()>,
}

struct OutgoingFrame {
    payload: Value,
    use_content_length: bool,
}

#[derive(Default)]
struct ServerState {
    tools: IndexMap<String, RegisteredTool>,
    stdin_ended: bool,
    out_tx: Option<mpsc::Sender<OutgoingFrame>>,
    client_supports_roots: bool,
    roots_dirty: bool,
    roots_in_flight: bool,
    roots_request_count: u64,
    last_applied_roots_seq: u64,
    pending_roots: IndexMap<String, PendingRoots>,
    known_roots_ids: IndexMap<String, u64>,
}

impl ServerState {
    fn prune_known_roots_ids(&mut self) {
        if self.known_roots_ids.len() <= MAX_KNOWN_ROOTS_IDS {
            return;
        }
        let mut to_remove = self.known_roots_ids.len() - MAX_KNOWN_ROOTS_IDS;
        let pending_keys: Vec<String> = self
            .known_roots_ids
            .keys()
            .filter(|k| !self.pending_roots.contains_key(k.as_str()))
            .take(to_remove)
            .cloned()
            .collect();
        for key in pending_keys {
            if to_remove == 0 {
                break;
            }
            if self.known_roots_ids.shift_remove(&key).is_some() {
                to_remove -= 1;
            }
        }
    }

    fn settle_all_pending_roots(&mut self) {
        for (_, pending) in self.pending_roots.drain(..) {
            pending.timer.abort();
        }
        self.roots_in_flight = false;
    }
}

struct ServerInner {
    server_name: String,
    server_version: String,
    on_workspace_roots: Option<WorkspaceRootsCallback>,
    should_request_roots: Option<ShouldRequestRootsCallback>,
    on_initialize: Option<InitializeCallback>,
    tool_definition_meta: Option<ToolDefinitionMetaCallback>,
    roots_timeout_ms: u64,
    max_frame_bytes: usize,
    state: Mutex<ServerState>,
    roots_notify: Notify,
    tool_semaphore: Arc<Semaphore>,
}

struct PendingToolCall {
    id: Value,
    handler: McpToolHandler,
    args: Map<String, Value>,
    wait_roots_seq: Option<u64>,
    progress_token: Option<Value>,
    use_content_length: bool,
}

enum PreparedDispatch {
    Ready(Option<Value>),
    Pending(PendingToolCall),
}

/// Async MCP stdio `JSON-RPC` 2.0 server.
#[derive(Clone)]
pub struct McpStdioServer {
    inner: Arc<ServerInner>,
}

/// Framing mode for `MCP` stdio messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpFraming {
    /// Newline-delimited JSON (`NDJSON`).
    Ndjson,
    /// LSP-style `Content-Length` framing.
    ContentLength,
}

impl std::fmt::Debug for McpToolDefinitionProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Static(def) => f.debug_tuple("Static").field(&def.name).finish(),
            Self::Dynamic(_) => f.write_str("Dynamic(<fn>)"),
        }
    }
}

impl std::fmt::Debug for McpServerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServerOptions")
            .field("name", &self.name)
            .field("version", &self.version)
            .field(
                "on_workspace_roots",
                &self.on_workspace_roots.as_ref().map(|_| "<fn>"),
            )
            .field(
                "should_request_roots",
                &self.should_request_roots.as_ref().map(|_| "<fn>"),
            )
            .field(
                "on_initialize",
                &self.on_initialize.as_ref().map(|_| "<fn>"),
            )
            .field(
                "tool_definition_meta",
                &self.tool_definition_meta.as_ref().map(|_| "<fn>"),
            )
            .field("roots_timeout_ms", &self.roots_timeout_ms)
            .field("max_frame_bytes", &self.max_frame_bytes)
            .finish()
    }
}

impl std::fmt::Debug for McpStdioServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpStdioServer").finish_non_exhaustive()
    }
}

impl McpStdioServer {
    /// Create a new MCP server with the given configuration.
    #[must_use]
    pub fn new(options: McpServerOptions) -> Self {
        let roots_timeout_ms = options
            .roots_timeout_ms
            .filter(|&ms| ms > 0)
            .unwrap_or(ROOTS_REQUEST_TIMEOUT_MS);
        let max_frame_bytes = options
            .max_frame_bytes
            .filter(|&n| n > 0)
            .unwrap_or(MAX_FRAME_BYTES);
        Self {
            inner: Arc::new(ServerInner {
                server_name: options.name,
                server_version: options.version,
                on_workspace_roots: options.on_workspace_roots,
                should_request_roots: options.should_request_roots,
                on_initialize: options.on_initialize,
                tool_definition_meta: options.tool_definition_meta,
                roots_timeout_ms,
                max_frame_bytes,
                state: Mutex::new(ServerState::default()),
                roots_notify: Notify::new(),
                tool_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_TOOLS)),
            }),
        }
    }

    /// Register a tool in deterministic insertion order for `tools/list`.
    pub fn register_tool(&self, definition: McpToolDefinitionProvider, handler: McpToolHandler) {
        let name = definition.resolve().name;
        let mut state = lock_state(&self.inner.state);
        state.tools.insert(
            name,
            RegisteredTool {
                definition,
                handler,
            },
        );
    }

    /// Handle a single decoded `JSON-RPC` message directly (useful for unit tests).
    pub async fn handle_message(&self, raw: Value, framing: McpFraming) -> Option<Value> {
        let mut outgoing_roots = Vec::new();
        let prepared = prepare_message(
            &self.inner,
            raw,
            framing == McpFraming::ContentLength,
            &mut outgoing_roots,
        );
        if !outgoing_roots.is_empty() {
            let tx = lock_state(&self.inner.state).out_tx.clone();
            if let Some(tx) = tx {
                for frame in outgoing_roots {
                    let _ = tx.send(frame).await;
                }
            }
        }
        match prepared {
            PreparedDispatch::Ready(resp) => resp,
            PreparedDispatch::Pending(call) => {
                Some(execute_tool_call(&self.inner, call, None).await)
            }
        }
    }

    /// Serve `JSON-RPC` messages from `input` and write responses to `output` until
    /// EOF/error on `input` and all in-flight handlers have drained.
    pub async fn listen<R, W>(&self, mut input: R, mut output: W)
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let (out_tx, mut out_rx) = mpsc::channel::<OutgoingFrame>(OUTGOING_CHANNEL_CAPACITY);
        {
            let mut state = lock_state(&self.inner.state);
            state.stdin_ended = false;
            state.out_tx = Some(out_tx.clone());
        }

        let inner = Arc::clone(&self.inner);
        {
            let read_fut = async move {
                let mut buffer: Vec<u8> = Vec::new();
                let mut framing = FramingState::default();
                let mut chunk = vec![0u8; READ_CHUNK_BYTES];
                let mut join_set: JoinSet<()> = JoinSet::new();

                loop {
                    while join_set.try_join_next().is_some() {}
                    match input.read(&mut chunk).await {
                        Ok(0) => {
                            handle_input_closed(
                                &inner,
                                &mut buffer,
                                &mut framing,
                                true,
                                &out_tx,
                                &mut join_set,
                            )
                            .await;
                            break;
                        }
                        Ok(n) => {
                            if let Some(slice) = chunk.get(..n) {
                                buffer.extend_from_slice(slice);
                            }
                            drain_buffer(&inner, &mut buffer, &mut framing, &out_tx, &mut join_set)
                                .await;
                            if framing.stream_desynced {
                                handle_input_closed(
                                    &inner,
                                    &mut buffer,
                                    &mut framing,
                                    false,
                                    &out_tx,
                                    &mut join_set,
                                )
                                .await;
                                break;
                            }
                        }
                        Err(_) => {
                            handle_input_closed(
                                &inner,
                                &mut buffer,
                                &mut framing,
                                false,
                                &out_tx,
                                &mut join_set,
                            )
                            .await;
                            break;
                        }
                    }
                }

                {
                    let mut state = lock_state(&inner.state);
                    state.out_tx = None;
                }
                drop(out_tx);
                while join_set.join_next().await.is_some() {}
            };

            let write_fut = async move {
                while let Some(frame) = out_rx.recv().await {
                    let Ok(serialized) = serde_json::to_string(&frame.payload) else {
                        continue;
                    };
                    let write_res = if frame.use_content_length {
                        let header = format!("Content-Length: {}\r\n\r\n", serialized.len());
                        match output.write_all(header.as_bytes()).await {
                            Ok(()) => output.write_all(serialized.as_bytes()).await,
                            Err(err) => Err(err),
                        }
                    } else {
                        match output.write_all(serialized.as_bytes()).await {
                            Ok(()) => output.write_all(b"\n").await,
                            Err(err) => Err(err),
                        }
                    };
                    if write_res.is_err() || output.flush().await.is_err() {
                        break;
                    }
                }
                out_rx.close();
            };

            tokio::pin!(read_fut);
            tokio::pin!(write_fut);
            let write_done = tokio::select! {
                () = &mut read_fut => false,
                () = &mut write_fut => true,
            };
            if !write_done {
                write_fut.await;
            }
        }

        {
            let mut state = lock_state(&self.inner.state);
            state.stdin_ended = true;
            state.out_tx = None;
            state.settle_all_pending_roots();
        }
        self.inner.roots_notify.notify_waiters();
    }
}

fn lock_state<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    let mut err = serde_json::Map::new();
    err.insert("code".to_owned(), Value::from(code));
    err.insert("message".to_owned(), Value::String(message.into()));
    let mut obj = serde_json::Map::new();
    obj.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
    obj.insert("id".to_owned(), id);
    obj.insert("error".to_owned(), Value::Object(err));
    Value::Object(obj)
}

#[derive(Default)]
struct FramingState {
    discarding_oversized_line: bool,
    discarding_content_bytes: usize,
    stream_desynced: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContentLengthError {
    Invalid,
    OutOfBounds,
}

async fn send_frame(tx: &mpsc::Sender<OutgoingFrame>, payload: Value, use_content_length: bool) {
    let _ = tx
        .send(OutgoingFrame {
            payload,
            use_content_length,
        })
        .await;
}

fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .get(..needle.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(needle))
}

fn find_header_separator(slice: &[u8]) -> Option<(usize, usize)> {
    for i in 0..slice.len() {
        let rest = slice.get(i..)?;
        if rest.starts_with(b"\r\n\r\n") {
            return Some((i, 4));
        }
        if rest.starts_with(b"\r\n\n") || rest.starts_with(b"\n\r\n") {
            return Some((i, 3));
        }
        if rest.starts_with(b"\n\n") {
            return Some((i, 2));
        }
    }
    None
}

fn parse_single_content_length(header_bytes: &[u8]) -> Result<usize, ContentLengthError> {
    const PREFIX: &[u8] = b"content-length:";
    let mut found: Option<usize> = None;

    for raw_line in header_bytes.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if !starts_with_ignore_ascii_case(line, PREFIX) {
            continue;
        }
        if found.is_some() {
            return Err(ContentLengthError::Invalid);
        }
        let rest = line.get(PREFIX.len()..).unwrap_or(b"");
        let start = rest
            .iter()
            .position(|&b| b != b' ' && b != b'\t')
            .unwrap_or(rest.len());
        let end = rest
            .iter()
            .rposition(|&b| b != b' ' && b != b'\t')
            .map_or(start, |idx| idx + 1);
        let digits = rest.get(start..end).unwrap_or(b"");
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
            return Err(ContentLengthError::Invalid);
        }
        let value = std::str::from_utf8(digits)
            .map_err(|_| ContentLengthError::Invalid)?
            .parse::<usize>()
            .map_err(|_| ContentLengthError::OutOfBounds)?;
        found = Some(value);
    }

    found.ok_or(ContentLengthError::Invalid)
}

async fn drain_buffer(
    inner: &Arc<ServerInner>,
    buffer: &mut Vec<u8>,
    framing: &mut FramingState,
    out_tx: &mpsc::Sender<OutgoingFrame>,
    join_set: &mut JoinSet<()>,
) {
    let max_frame_bytes = inner.max_frame_bytes;

    if framing.stream_desynced {
        buffer.clear();
        return;
    }

    while !buffer.is_empty() {
        if framing.stream_desynced {
            buffer.clear();
            break;
        }

        if framing.discarding_content_bytes > 0 {
            let drop_len = framing.discarding_content_bytes.min(buffer.len());
            buffer.drain(..drop_len);
            framing.discarding_content_bytes -= drop_len;
            continue;
        }

        if framing.discarding_oversized_line {
            if let Some(nl_idx) = memchr::memchr(b'\n', buffer) {
                framing.discarding_oversized_line = false;
                buffer.drain(..=nl_idx);
                continue;
            }
            buffer.clear();
            break;
        }

        // Trim leading blank lines / CR / LF.
        let mut offset = 0usize;
        while matches!(buffer.get(offset), Some(b'\n' | b'\r')) {
            offset += 1;
        }
        if offset > 0 {
            buffer.drain(..offset);
            if buffer.is_empty() {
                break;
            }
        }

        // Check for optional Content-Length / Content-Type LSP-style header framing.
        let probe = buffer.get(..buffer.len().min(16)).unwrap_or(b"");
        if starts_with_ignore_ascii_case(probe, b"content-length:")
            || starts_with_ignore_ascii_case(probe, b"content-type:")
        {
            let scan_len = buffer.len().min(MAX_HEADER_BYTES);
            let header_scan = buffer.get(..scan_len).unwrap_or(b"");
            let Some((sep_idx, sep_len)) = find_header_separator(header_scan) else {
                if buffer.len() >= MAX_HEADER_BYTES {
                    send_frame(
                        out_tx,
                        jsonrpc_error(Value::Null, -32600, "Invalid Request: header too large"),
                        true,
                    )
                    .await;
                    framing.stream_desynced = true;
                    buffer.clear();
                }
                break;
            };

            let header_bytes = buffer.get(..sep_idx).unwrap_or(b"");
            let content_length = match parse_single_content_length(header_bytes) {
                Ok(n) => n,
                Err(ContentLengthError::Invalid) => {
                    send_frame(
                        out_tx,
                        jsonrpc_error(
                            Value::Null,
                            -32600,
                            "Invalid Request: invalid Content-Length header",
                        ),
                        true,
                    )
                    .await;
                    framing.stream_desynced = true;
                    buffer.clear();
                    break;
                }
                Err(ContentLengthError::OutOfBounds) => {
                    send_frame(
                        out_tx,
                        jsonrpc_error(
                            Value::Null,
                            -32600,
                            "Invalid Request: Content-Length out of bounds",
                        ),
                        true,
                    )
                    .await;
                    framing.stream_desynced = true;
                    buffer.clear();
                    break;
                }
            };

            let body_start = sep_idx + sep_len;
            if content_length > max_frame_bytes {
                send_frame(
                    out_tx,
                    jsonrpc_error(
                        Value::Null,
                        -32600,
                        "Invalid Request: Content-Length out of bounds",
                    ),
                    true,
                )
                .await;
                buffer.drain(..body_start);
                framing.discarding_content_bytes = content_length;
                continue;
            }

            let Some(body_end) = body_start.checked_add(content_length) else {
                send_frame(
                    out_tx,
                    jsonrpc_error(
                        Value::Null,
                        -32600,
                        "Invalid Request: Content-Length out of bounds",
                    ),
                    true,
                )
                .await;
                framing.stream_desynced = true;
                buffer.clear();
                break;
            };
            if buffer.len() < body_end {
                break;
            }

            let body_text =
                String::from_utf8_lossy(buffer.get(body_start..body_end).unwrap_or(b""))
                    .into_owned();
            buffer.drain(..body_end);
            dispatch_raw_json(inner, &body_text, true, out_tx, join_set).await;
            continue;
        }

        // Standard MCP stdio newline-delimited JSON framing.
        let Some(nl_idx) = memchr::memchr(b'\n', buffer) else {
            let pending_len = if buffer.last() == Some(&b'\r') {
                buffer.len().saturating_sub(1)
            } else {
                buffer.len()
            };
            if pending_len > max_frame_bytes {
                send_frame(
                    out_tx,
                    jsonrpc_error(
                        Value::Null,
                        -32600,
                        "Invalid Request: NDJSON message exceeds maximum allowed size",
                    ),
                    false,
                )
                .await;
                framing.discarding_oversized_line = true;
                buffer.clear();
            }
            break;
        };

        let line_len = if nl_idx > 0 && buffer.get(nl_idx - 1) == Some(&b'\r') {
            nl_idx - 1
        } else {
            nl_idx
        };
        if line_len > max_frame_bytes {
            send_frame(
                out_tx,
                jsonrpc_error(
                    Value::Null,
                    -32600,
                    "Invalid Request: NDJSON message exceeds maximum allowed size",
                ),
                false,
            )
            .await;
            buffer.drain(..=nl_idx);
            continue;
        }

        let line_raw = String::from_utf8_lossy(buffer.get(..nl_idx).unwrap_or(b"")).into_owned();
        buffer.drain(..=nl_idx);
        let trimmed = js_trim(&line_raw);
        if !trimmed.is_empty() {
            dispatch_raw_json(inner, trimmed, false, out_tx, join_set).await;
        }
    }
}

async fn handle_input_closed(
    inner: &Arc<ServerInner>,
    buffer: &mut Vec<u8>,
    framing: &mut FramingState,
    flush_trailing: bool,
    out_tx: &mpsc::Sender<OutgoingFrame>,
    join_set: &mut JoinSet<()>,
) {
    let was_discarding = framing.discarding_oversized_line
        || framing.discarding_content_bytes > 0
        || framing.stream_desynced;
    framing.discarding_oversized_line = false;
    framing.discarding_content_bytes = 0;
    let remaining = if flush_trailing && !was_discarding && !buffer.is_empty() {
        js_trim(&String::from_utf8_lossy(buffer)).to_owned()
    } else {
        String::new()
    };
    buffer.clear();

    {
        let mut state = lock_state(&inner.state);
        if state.stdin_ended {
            return;
        }
        state.stdin_ended = true;
        state.settle_all_pending_roots();
    }
    inner.roots_notify.notify_waiters();

    if flush_trailing
        && !remaining.is_empty()
        && !starts_with_ignore_ascii_case(remaining.as_bytes(), b"content-length:")
        && !starts_with_ignore_ascii_case(remaining.as_bytes(), b"content-type:")
    {
        dispatch_raw_json(inner, &remaining, false, out_tx, join_set).await;
    }
}

async fn dispatch_raw_json(
    inner: &Arc<ServerInner>,
    json_text: &str,
    use_content_length: bool,
    out_tx: &mpsc::Sender<OutgoingFrame>,
    join_set: &mut JoinSet<()>,
) {
    let Ok(parsed) = serde_json::from_str::<Value>(json_text) else {
        send_frame(
            out_tx,
            jsonrpc_error(Value::Null, -32700, "Parse error"),
            use_content_length,
        )
        .await;
        return;
    };

    let mut outgoing_roots = Vec::new();

    if let Value::Array(items) = parsed {
        if items.is_empty() {
            send_frame(
                out_tx,
                jsonrpc_error(Value::Null, -32600, "Invalid Request: empty batch"),
                use_content_length,
            )
            .await;
            return;
        }

        if items.len() > MAX_BATCH_SIZE {
            send_frame(
                out_tx,
                jsonrpc_error(
                    Value::Null,
                    -32600,
                    format!("Invalid Request: batch size exceeds maximum of {MAX_BATCH_SIZE}"),
                ),
                use_content_length,
            )
            .await;
            return;
        }

        let prepared: Vec<PreparedDispatch> = items
            .into_iter()
            .map(|item| prepare_message(inner, item, use_content_length, &mut outgoing_roots))
            .collect();

        let has_pending = prepared
            .iter()
            .any(|entry| matches!(entry, PreparedDispatch::Pending(_)));

        if !has_pending {
            let responses: Vec<Value> = prepared
                .into_iter()
                .filter_map(|entry| match entry {
                    PreparedDispatch::Ready(resp) => resp,
                    PreparedDispatch::Pending(_) => None,
                })
                .collect();
            if !responses.is_empty() {
                send_frame(out_tx, Value::Array(responses), use_content_length).await;
            }
            for frame in outgoing_roots {
                let _ = out_tx.send(frame).await;
            }
            return;
        }

        // Flush any queued roots/list requests immediately so an interactive batch
        // (e.g. [initialize, tools/call]) cannot deadlock waiting for client roots.
        for frame in outgoing_roots {
            let _ = out_tx.send(frame).await;
        }

        let inner_clone = Arc::clone(inner);
        let tx_clone = out_tx.clone();
        join_set.spawn(async move {
            let mut slots: Vec<Option<Value>> = Vec::with_capacity(prepared.len());
            let mut pending_tasks: Vec<(usize, Value, JoinHandle<Value>)> = Vec::new();

            for (idx, entry) in prepared.into_iter().enumerate() {
                match entry {
                    PreparedDispatch::Ready(resp) => slots.push(resp),
                    PreparedDispatch::Pending(call) => {
                        slots.push(None);
                        let call_id = call.id.clone();
                        let task_inner = Arc::clone(&inner_clone);
                        let task_tx = tx_clone.clone();
                        pending_tasks.push((
                            idx,
                            call_id,
                            tokio::spawn(async move {
                                let Ok(_permit) = task_inner.tool_semaphore.acquire().await else {
                                    return jsonrpc_error(call.id, -32603, "Internal error");
                                };
                                execute_tool_call(&task_inner, call, Some(&task_tx)).await
                            }),
                        ));
                    }
                }
            }

            for (idx, call_id, handle) in pending_tasks {
                let resp = match handle.await {
                    Ok(resp) => resp,
                    Err(_) => jsonrpc_error(call_id, -32603, "Internal error"),
                };
                if let Some(slot) = slots.get_mut(idx) {
                    *slot = Some(resp);
                }
            }

            let non_null: Vec<Value> = slots.into_iter().flatten().collect();
            if !non_null.is_empty() {
                send_frame(&tx_clone, Value::Array(non_null), use_content_length).await;
            }
        });
        return;
    }

    match prepare_message(inner, parsed, use_content_length, &mut outgoing_roots) {
        PreparedDispatch::Ready(resp) => {
            if let Some(payload) = resp {
                send_frame(out_tx, payload, use_content_length).await;
            }
            for frame in outgoing_roots {
                let _ = out_tx.send(frame).await;
            }
        }
        PreparedDispatch::Pending(call) => {
            for frame in outgoing_roots {
                let _ = out_tx.send(frame).await;
            }
            let call_id = call.id.clone();
            let inner_clone = Arc::clone(inner);
            let tx_clone = out_tx.clone();
            join_set.spawn(async move {
                let task_tx = tx_clone.clone();
                let resp = match tokio::spawn(async move {
                    let Ok(_permit) = inner_clone.tool_semaphore.acquire().await else {
                        return jsonrpc_error(call.id, -32603, "Internal error");
                    };
                    execute_tool_call(&inner_clone, call, Some(&task_tx)).await
                })
                .await
                {
                    Ok(resp) => resp,
                    Err(_) => jsonrpc_error(call_id, -32603, "Internal error"),
                };
                send_frame(&tx_clone, resp, use_content_length).await;
            });
        }
    }
}

fn prepare_message(
    inner: &Arc<ServerInner>,
    raw: Value,
    use_content_length: bool,
    outgoing_roots: &mut Vec<OutgoingFrame>,
) -> PreparedDispatch {
    let Value::Object(obj) = raw else {
        return PreparedDispatch::Ready(Some(jsonrpc_error(
            Value::Null,
            -32600,
            "Invalid Request",
        )));
    };

    let has_id = obj.contains_key("id");
    let id = obj.get("id").cloned().unwrap_or(Value::Null);
    let method = obj.get("method").and_then(Value::as_str).unwrap_or("");

    // Handle responses to server-initiated `roots/list` requests.
    if method.is_empty()
        && let Some(id_str) = id.as_str()
    {
        let roots_result = {
            let mut state = lock_state(&inner.state);
            if let Some(seq) = state.known_roots_ids.shift_remove(id_str) {
                if let Some(pending) = state.pending_roots.shift_remove(id_str) {
                    pending.timer.abort();
                }
                let has_error = obj.get("error").is_some_and(|v| !v.is_null());
                let result_to_apply = if !has_error && seq >= state.last_applied_roots_seq {
                    state.last_applied_roots_seq = seq;
                    let older: Vec<String> = state
                        .pending_roots
                        .iter()
                        .filter(|(_, p)| p.seq < seq)
                        .map(|(k, _)| k.clone())
                        .collect();
                    for old_id in older {
                        if let Some(old_pending) = state.pending_roots.shift_remove(&old_id) {
                            old_pending.timer.abort();
                        }
                    }
                    Some(obj.get("result").cloned())
                } else {
                    None
                };
                state.roots_in_flight = !state.pending_roots.is_empty();
                state.prune_known_roots_ids();
                Some(result_to_apply)
            } else {
                None
            }
        };

        if let Some(maybe_result) = roots_result {
            if let Some(result) = maybe_result {
                receive_roots(inner, result.as_ref());
            }
            inner.roots_notify.notify_waiters();
            return PreparedDispatch::Ready(None);
        }
    }

    if method.is_empty() {
        return PreparedDispatch::Ready(Some(jsonrpc_error(
            id,
            -32600,
            "Invalid Request: missing method",
        )));
    }

    // Notifications (no `id`) must not produce a response.
    if !has_id {
        if method == "notifications/initialized" || method == "notifications/roots/list_changed" {
            let mut state = lock_state(&inner.state);
            if state.client_supports_roots {
                state.roots_dirty = true;
            }
        }
        return PreparedDispatch::Ready(None);
    }

    let params = obj.get("params").and_then(Value::as_object);

    match method {
        "initialize" => {
            let requested = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .map_or("", js_trim);
            let protocol_version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                requested.to_owned()
            } else {
                DEFAULT_PROTOCOL_VERSION.to_owned()
            };

            let supports_roots = params
                .and_then(|p| p.get("capabilities"))
                .and_then(Value::as_object)
                .and_then(|c| c.get("roots"))
                .is_some_and(Value::is_object);

            let client_info = params
                .and_then(|p| p.get("clientInfo"))
                .and_then(Value::as_object)
                .map(|ci| McpClientInfo {
                    name: ci.get("name").and_then(Value::as_str).map(str::to_owned),
                    version: ci.get("version").and_then(Value::as_str).map(str::to_owned),
                });

            {
                let mut state = lock_state(&inner.state);
                state.client_supports_roots = supports_roots;
                state.roots_dirty = supports_roots;
            }

            if let Some(on_init) = inner.on_initialize.as_ref() {
                on_init(McpInitializeInfo {
                    client_info,
                    protocol_version: protocol_version.clone(),
                });
            }

            PreparedDispatch::Ready(Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": protocol_version,
                    "capabilities": {
                        "tools": {},
                    },
                    "serverInfo": {
                        "name": inner.server_name,
                        "version": inner.server_version,
                    },
                },
            })))
        }
        "ping" => PreparedDispatch::Ready(Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {},
        }))),
        "tools/list" => {
            let extra_meta = inner.tool_definition_meta.as_ref().and_then(|cb| cb());
            let providers: Vec<McpToolDefinitionProvider> = {
                let state = lock_state(&inner.state);
                state.tools.values().map(|t| t.definition.clone()).collect()
            };
            let definitions: Vec<Value> = providers
                .into_iter()
                .filter_map(|provider| {
                    let mut def = provider.resolve();
                    if let Some(extra) = extra_meta.as_ref() {
                        let mut merged = def.meta.unwrap_or_default();
                        for (k, v) in extra {
                            merged.insert(k.clone(), v.clone());
                        }
                        def.meta = Some(merged);
                    }
                    serde_json::to_value(def).ok()
                })
                .collect();
            PreparedDispatch::Ready(Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": definitions,
                },
            })))
        }
        "resources/list" => PreparedDispatch::Ready(Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "resources": [] },
        }))),
        "resources/templates/list" => PreparedDispatch::Ready(Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "resourceTemplates": [] },
        }))),
        "prompts/list" => PreparedDispatch::Ready(Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "prompts": [] },
        }))),
        "tools/call" => prepare_tool_call(inner, id, params, use_content_length, outgoing_roots),
        _ => PreparedDispatch::Ready(Some(jsonrpc_error(
            id,
            -32601,
            format!("Method not found: {method}"),
        ))),
    }
}

fn prepare_tool_call(
    inner: &Arc<ServerInner>,
    id: Value,
    params: Option<&Map<String, Value>>,
    use_content_length: bool,
    outgoing_roots: &mut Vec<OutgoingFrame>,
) -> PreparedDispatch {
    let name = params
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let handler = {
        let state = lock_state(&inner.state);
        state.tools.get(name).map(|t| Arc::clone(&t.handler))
    };
    let Some(handler) = handler else {
        return PreparedDispatch::Ready(Some(jsonrpc_error(
            id,
            -32602,
            format!("Unknown tool: {name}"),
        )));
    };

    let args = match params.and_then(|p| p.get("arguments")) {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(Value::String(raw_str)) if js_trim(raw_str).starts_with('{') => {
            match serde_json::from_str::<Value>(raw_str) {
                Ok(Value::Object(map)) => map,
                Ok(_) => {
                    return PreparedDispatch::Ready(Some(jsonrpc_error(
                        id,
                        -32602,
                        format!("Invalid params: 'arguments' for '{name}' must be a JSON object"),
                    )));
                }
                Err(_) => {
                    return PreparedDispatch::Ready(Some(jsonrpc_error(
                        id,
                        -32602,
                        format!(
                            "Invalid params: malformed JSON string in 'arguments' for '{name}'"
                        ),
                    )));
                }
            }
        }
        Some(other) => {
            let kind = match other {
                Value::Array(_) => "array",
                Value::String(_) => "string",
                Value::Number(_) => "number",
                Value::Bool(_) => "boolean",
                Value::Null => "null",
                Value::Object(_) => "object",
            };
            return PreparedDispatch::Ready(Some(jsonrpc_error(
                id,
                -32602,
                format!(
                    "Invalid params: 'arguments' for '{name}' must be an object (received {kind})"
                ),
            )));
        }
    };

    let should_request = inner
        .should_request_roots
        .as_ref()
        .is_none_or(|cb| cb(name, &args));

    let wait_roots_seq = if inner.on_workspace_roots.is_some() && should_request {
        let mut state = lock_state(&inner.state);
        if state.client_supports_roots {
            if state.roots_dirty
                && !state.roots_in_flight
                && !state.stdin_ended
                && state.out_tx.is_some()
            {
                state.roots_dirty = false;
                state.roots_in_flight = true;
                request_roots(inner, &mut state, use_content_length, outgoing_roots);
            }
            if !state.pending_roots.is_empty() && !state.stdin_ended {
                Some(state.roots_request_count)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let progress_token = params
        .and_then(|p| p.get("_meta"))
        .and_then(Value::as_object)
        .and_then(|meta| meta.get("progressToken"))
        .filter(|tok| matches!(tok, Value::String(_) | Value::Number(_)))
        .cloned();

    PreparedDispatch::Pending(PendingToolCall {
        id,
        handler,
        args,
        wait_roots_seq,
        progress_token,
        use_content_length,
    })
}

fn request_roots(
    inner: &Arc<ServerInner>,
    state: &mut ServerState,
    use_content_length: bool,
    outgoing_roots: &mut Vec<OutgoingFrame>,
) {
    state.roots_request_count = state.roots_request_count.saturating_add(1);
    let seq = state.roots_request_count;
    let id = format!("agy-fast-roots-{seq}");

    let inner_clone = Arc::clone(inner);
    let id_clone = id.clone();
    let timeout_ms = inner.roots_timeout_ms;
    let timer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
        let removed = {
            let mut st = lock_state(&inner_clone.state);
            let removed = st.pending_roots.shift_remove(&id_clone).is_some();
            if removed {
                st.roots_in_flight = !st.pending_roots.is_empty();
                st.prune_known_roots_ids();
            }
            removed
        };
        if removed {
            inner_clone.roots_notify.notify_waiters();
        }
    });

    state
        .pending_roots
        .insert(id.clone(), PendingRoots { seq, timer });
    state.known_roots_ids.insert(id.clone(), seq);
    state.prune_known_roots_ids();

    outgoing_roots.push(OutgoingFrame {
        payload: json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "roots/list",
        }),
        use_content_length,
    });
}

async fn wait_for_roots(inner: &ServerInner, min_seq: u64) {
    loop {
        let notified = inner.roots_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let state = lock_state(&inner.state);
            if state.stdin_ended || !state.pending_roots.values().any(|p| p.seq <= min_seq) {
                return;
            }
        }
        notified.await;
    }
}

async fn emit_progress_notification(
    out_tx: &mpsc::Sender<OutgoingFrame>,
    token: &Value,
    progress: u64,
    total: u64,
    use_content_length: bool,
) {
    send_frame(
        out_tx,
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {
                "progressToken": token,
                "progress": progress,
                "total": total,
            },
        }),
        use_content_length,
    )
    .await;
}

async fn execute_tool_call(
    inner: &ServerInner,
    call: PendingToolCall,
    out_tx: Option<&mpsc::Sender<OutgoingFrame>>,
) -> Value {
    if let Some(min_seq) = call.wait_roots_seq {
        wait_for_roots(inner, min_seq).await;
    }

    if let (Some(tx), Some(token)) = (out_tx, call.progress_token.as_ref()) {
        emit_progress_notification(tx, token, 0, 1, call.use_content_length).await;
    }

    let response = match (call.handler)(call.args).await {
        Ok(res) => json!({
            "jsonrpc": "2.0",
            "id": call.id,
            "result": {
                "content": [{ "type": "text", "text": res.text }],
                "isError": res.is_error,
            },
        }),
        Err(message) => json!({
            "jsonrpc": "2.0",
            "id": call.id,
            "result": {
                "content": [{ "type": "text", "text": format!("Tool error: {message}") }],
                "isError": true,
            },
        }),
    };

    if let (Some(tx), Some(token)) = (out_tx, call.progress_token.as_ref()) {
        emit_progress_notification(tx, token, 1, 1, call.use_content_length).await;
    }

    response
}

fn receive_roots(inner: &ServerInner, result: Option<&Value>) {
    let Some(on_roots) = inner.on_workspace_roots.as_ref() else {
        return;
    };
    let Some(raw_roots) = result
        .and_then(|v| v.get("roots"))
        .and_then(Value::as_array)
    else {
        return;
    };
    let mut paths = Vec::new();
    for root in raw_roots {
        if let Some(uri) = root.get("uri").and_then(Value::as_str)
            && let Some(path) = file_url_to_path(uri)
        {
            paths.push(path);
        }
    }
    on_roots(paths);
}

fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn file_url_to_path(uri: &str) -> Option<String> {
    if !starts_with_ignore_ascii_case(uri.as_bytes(), b"file:") {
        return None;
    }
    let after_scheme = uri.get(5..)?;
    let end = after_scheme.find(['?', '#']).unwrap_or(after_scheme.len());
    let stripped = after_scheme.get(..end)?;

    let (authority, path_part) = if let Some(rest) = stripped.strip_prefix("//") {
        let slash = rest.find('/')?;
        (rest.get(..slash)?, rest.get(slash..)?)
    } else if stripped.starts_with('/') {
        ("", stripped)
    } else {
        return None;
    };

    let is_local = authority.is_empty() || authority.eq_ignore_ascii_case("localhost");
    #[cfg(not(windows))]
    if !is_local {
        return None;
    }

    let bytes = path_part.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = *bytes.get(i)?;
        if b == b'%' {
            let hi = decode_hex_nibble(*bytes.get(i + 1)?)?;
            let lo = decode_hex_nibble(*bytes.get(i + 2)?)?;
            let val = (hi << 4) | lo;
            if val == b'/' {
                return None;
            }
            #[cfg(windows)]
            if val == b'\\' {
                return None;
            }
            decoded.push(val);
            i += 3;
        } else {
            decoded.push(b);
            i += 1;
        }
    }

    let path = String::from_utf8(decoded).ok()?;
    #[cfg(windows)]
    {
        if !is_local {
            return Some(format!("\\\\{authority}{}", path.replace('/', "\\")));
        }
        let pbytes = path.as_bytes();
        let trimmed = if pbytes.len() >= 3
            && pbytes.first() == Some(&b'/')
            && pbytes.get(1).is_some_and(u8::is_ascii_alphabetic)
            && pbytes.get(2) == Some(&b':')
        {
            path.get(1..).unwrap_or(&path)
        } else {
            &path
        };
        Some(trimmed.replace('/', "\\"))
    }
    #[cfg(not(windows))]
    Some(path)
}
