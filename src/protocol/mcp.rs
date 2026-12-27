//! Port of `src/protocol/mcp.ts`.
//!
//! Async MCP `JSON-RPC` 2.0 stdio server supporting both `NDJSON` and
//! `Content-Length` / `Content-Type` LSP-style header framing, batch arrays,
//! notifications, registration-ordered tool definitions, and lazy `roots/list`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::{AbortHandle, JoinError, JoinHandle, JoinSet};

use crate::utils::telemetry::TraceContext;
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
const MAX_PENDING_TOOL_CALLS: usize = 128;
const OUTGOING_CHANNEL_CAPACITY: usize = 256;
const BUFFER_COMPACT_THRESHOLD: usize = 65_536;
const BUFFER_SHRINK_THRESHOLD: usize = 256 * 1024;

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

type ReplyObserver = Box<dyn FnOnce(&str, &str, bool) + Send>;
type Delivery = Box<dyn FnOnce() + Send>;
tokio::task_local! {
    static ON_DELIVERY: std::cell::Cell<Option<Delivery>>;
    static REQUEST_TRACE_CONTEXT: TraceContext;
    static ON_REPLY: std::cell::Cell<Option<ReplyObserver>>;
}

/// Observe original and final inline text after framing, before I/O.
/// Delivery callbacks remain reserved for complete, flushed replies.
pub(crate) fn on_reply(callback: impl FnOnce(&str, &str, bool) + Send + 'static) {
    ON_REPLY.with(|slot| slot.set(Some(Box::new(callback))));
}

/// A tool may defer state changes until its entire result survives framing and flush.
pub(crate) fn on_delivery(callback: impl FnOnce() + Send + 'static) {
    let _ = ON_DELIVERY.try_with(|slot| slot.set(Some(Box::new(callback))));
}

/// Request-scoped SEP-414 `_meta` trace context for the currently executing MCP `tools/call`.
///
/// Strictly isolated per JSON-RPC request; never leaks across interleaved calls on one stdio pipe.
#[must_use]
pub(crate) fn current_request_trace_context() -> Option<TraceContext> {
    REQUEST_TRACE_CONTEXT
        .try_with(|ctx| (!ctx.is_empty()).then(|| ctx.clone()))
        .ok()
        .flatten()
}

struct OutgoingFrame {
    deliveries: Vec<Delivery>,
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
    tool_call_seq: u64,
    active_tool_calls: HashMap<String, (u64, AbortHandle)>,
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
    delivery_barrier: Arc<tokio::sync::Mutex<()>>,
    roots_notify: Notify,
    tool_semaphore: Arc<Semaphore>,
    pending_tool_semaphore: Arc<Semaphore>,
}

struct PendingToolCall {
    id: Value,
    handler: McpToolHandler,
    args: Map<String, Value>,
    wait_roots_seq: Option<u64>,
    progress_token: Option<Value>,
    trace_context: TraceContext,
    use_content_length: bool,
    _pending_permit: OwnedSemaphorePermit,
}

struct AbortOnDrop<T> {
    handle: JoinHandle<T>,
}

impl<T> AbortOnDrop<T> {
    const fn new(handle: JoinHandle<T>) -> Self {
        Self { handle }
    }

    fn abort_handle(&self) -> AbortHandle {
        self.handle.abort_handle()
    }

    async fn join(mut self) -> Result<T, JoinError> {
        (&mut self.handle).await
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

struct ActiveCallGuard {
    inner: Arc<ServerInner>,
    key: Option<String>,
    seq: u64,
}

impl Drop for ActiveCallGuard {
    fn drop(&mut self) {
        if let Some(ref key) = self.key {
            let mut state = lock_state(&self.inner.state);
            if state
                .active_tool_calls
                .get(key)
                .is_some_and(|(s, _)| *s == self.seq)
            {
                state.active_tool_calls.remove(key);
            }
        }
    }
}

fn request_id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(s) => Some(format!("s:{s}")),
        Value::Number(n) => Some(format!("n:{n}")),
        _ => None,
    }
}

enum PreparedDispatch {
    Ready(Option<Value>),
    Pending(Box<PendingToolCall>),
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
                delivery_barrier: Arc::default(),
                roots_notify: Notify::new(),
                tool_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_TOOLS)),
                pending_tool_semaphore: Arc::new(Semaphore::new(MAX_PENDING_TOOL_CALLS)),
            }),
        }
    }

    /// Wait on this barrier before consulting state published by a delivery callback.
    pub(crate) fn delivery_barrier(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.inner.delivery_barrier)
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
                let frame = execute_tool_call(&self.inner, *call, None).await;
                for deliver in frame.deliveries {
                    deliver();
                }
                Some(frame.payload)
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
                let mut buffer = FrameBuffer::default();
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
                use std::io::Write as _;
                let mut frame_buf: Vec<u8> = Vec::with_capacity(4096);
                while let Some(frame) = out_rx.recv().await {
                    frame_buf.clear();
                    let Ok(serialized) = serde_json::to_string(&frame.payload) else {
                        continue;
                    };
                    if frame.use_content_length {
                        let _ = write!(frame_buf, "Content-Length: {}\r\n\r\n", serialized.len());
                        frame_buf.extend_from_slice(serialized.as_bytes());
                    } else {
                        frame_buf.extend_from_slice(serialized.as_bytes());
                        frame_buf.push(b'\n');
                    }
                    // A peer can see the last byte before flush completes. Keep dependent
                    // reads behind this frame until its callbacks run or the write fails.
                    let _delivery = if frame.deliveries.is_empty() {
                        None
                    } else {
                        Some(self.inner.delivery_barrier.lock().await)
                    };
                    if output.write_all(&frame_buf).await.is_err() || output.flush().await.is_err()
                    {
                        break;
                    }
                    for deliver in frame.deliveries {
                        deliver();
                    }
                    if frame_buf.capacity() > BUFFER_SHRINK_THRESHOLD {
                        frame_buf.shrink_to(READ_CHUNK_BYTES * 4);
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
            for (_, (_, handle)) in state.active_tool_calls.drain() {
                handle.abort();
            }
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

async fn handle_input_closed(
    inner: &Arc<ServerInner>,
    buffer: &mut FrameBuffer,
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
        js_trim(&String::from_utf8_lossy(buffer.as_slice())).to_owned()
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

fn spawn_tracked_tool_call(
    inner: &Arc<ServerInner>,
    call: PendingToolCall,
    out_tx: mpsc::Sender<OutgoingFrame>,
) -> AbortOnDrop<OutgoingFrame> {
    let key = request_id_key(&call.id);
    let mut state = lock_state(&inner.state);
    state.tool_call_seq = state.tool_call_seq.saturating_add(1);
    let seq = state.tool_call_seq;
    let task_inner = Arc::clone(inner);
    let guard_key = key.clone();
    let handle = tokio::spawn(async move {
        let _active_guard = ActiveCallGuard {
            inner: Arc::clone(&task_inner),
            key: guard_key,
            seq,
        };
        let Ok(_permit) = task_inner.tool_semaphore.acquire().await else {
            return OutgoingFrame {
                payload: jsonrpc_error(call.id, -32603, "Internal error"),
                use_content_length: call.use_content_length,
                deliveries: Vec::new(),
            };
        };
        execute_tool_call(&task_inner, call, Some(&out_tx)).await
    });
    let abort_guard = AbortOnDrop::new(handle);
    if let Some(k) = key {
        state
            .active_tool_calls
            .insert(k, (seq, abort_guard.abort_handle()));
    }
    abort_guard
}

async fn dispatch_raw_json(
    inner: &Arc<ServerInner>,
    json_text: &str,
    use_content_length: bool,
    out_tx: &mpsc::Sender<OutgoingFrame>,
    join_set: &mut JoinSet<()>,
) {
    let clean_json = json_text.strip_prefix('\u{feff}').unwrap_or(json_text);
    let Ok(parsed) = serde_json::from_str::<Value>(clean_json) else {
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

        let mut batch_cancelled_ids = std::collections::HashSet::new();
        for item in &items {
            if let Value::Object(obj) = item
                && !obj.contains_key("id")
                && obj.get("method").and_then(Value::as_str) == Some("notifications/cancelled")
                && let Some(key) = obj
                    .get("params")
                    .and_then(Value::as_object)
                    .and_then(|p| p.get("requestId"))
                    .and_then(request_id_key)
            {
                batch_cancelled_ids.insert(key);
            }
        }

        let prepared: Vec<PreparedDispatch> = items
            .into_iter()
            .map(|item| {
                let entry = prepare_message(inner, item, use_content_length, &mut outgoing_roots);
                if let PreparedDispatch::Pending(ref call) = entry
                    && request_id_key(&call.id).is_some_and(|k| batch_cancelled_ids.contains(&k))
                {
                    return PreparedDispatch::Ready(None);
                }
                entry
            })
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

        let mut slots: Vec<Option<Value>> = Vec::with_capacity(prepared.len());
        let mut pending_tasks: Vec<(usize, Value, AbortOnDrop<OutgoingFrame>)> = Vec::new();
        for (idx, entry) in prepared.into_iter().enumerate() {
            match entry {
                PreparedDispatch::Ready(resp) => slots.push(resp),
                PreparedDispatch::Pending(call) => {
                    slots.push(None);
                    let call_id = call.id.clone();
                    let guard = spawn_tracked_tool_call(inner, *call, out_tx.clone());
                    pending_tasks.push((idx, call_id, guard));
                }
            }
        }

        let tx_clone = out_tx.clone();
        join_set.spawn(async move {
            let mut deliveries = Vec::new();
            for (idx, call_id, guard) in pending_tasks {
                let resp = match guard.join().await {
                    Ok(frame) => {
                        deliveries.extend(frame.deliveries);
                        Some(frame.payload)
                    }
                    Err(err) if err.is_cancelled() => None,
                    Err(_) => Some(jsonrpc_error(call_id, -32603, "Internal error")),
                };
                if let Some(slot) = slots.get_mut(idx) {
                    *slot = resp;
                }
            }

            let non_null: Vec<Value> = slots.into_iter().flatten().collect();
            if !non_null.is_empty() {
                let _ = tx_clone
                    .send(OutgoingFrame {
                        payload: Value::Array(non_null),
                        use_content_length,
                        deliveries,
                    })
                    .await;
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
            let guard = spawn_tracked_tool_call(inner, *call, out_tx.clone());
            let tx_clone = out_tx.clone();
            join_set.spawn(async move {
                match guard.join().await {
                    Ok(frame) => {
                        let _ = tx_clone.send(frame).await;
                    }
                    Err(err) if err.is_cancelled() => {}
                    Err(_) => {
                        send_frame(
                            &tx_clone,
                            jsonrpc_error(call_id, -32603, "Internal error"),
                            use_content_length,
                        )
                        .await;
                    }
                }
            });
        }
    }
}

mod framing;
#[cfg(test)]
mod tests;
use framing::{FrameBuffer, FramingState, drain_buffer, send_frame, starts_with_ignore_ascii_case};
mod dispatch;
use dispatch::{execute_tool_call, prepare_message};
