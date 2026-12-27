use super::{
    Arc, DEFAULT_PROTOCOL_VERSION, Duration, MAX_PENDING_TOOL_CALLS, Map, McpClientInfo,
    McpInitializeInfo, McpToolDefinitionProvider, OutgoingFrame, PendingRoots, PendingToolCall,
    PreparedDispatch, SUPPORTED_PROTOCOL_VERSIONS, ServerInner, ServerState, Value, js_trim, json,
    jsonrpc_error, lock_state, mpsc, request_id_key, send_frame, starts_with_ignore_ascii_case,
};

pub(super) fn prepare_message(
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
        let roots_plan = {
            let state = lock_state(&inner.state);
            state.known_roots_ids.get(id_str).copied().map(|seq| {
                let has_error = obj.get("error").is_some_and(|v| !v.is_null());
                let result_to_apply = if !has_error && seq >= state.last_applied_roots_seq {
                    Some(obj.get("result").cloned())
                } else {
                    None
                };
                (seq, result_to_apply)
            })
        };

        if let Some((seq, maybe_result)) = roots_plan {
            // Apply workspace roots BEFORE settling `pending_roots` so waking waiters
            // never observe pre-update workspace roots.
            if let Some(result) = maybe_result {
                receive_roots(inner, result.as_ref());
            }
            {
                let mut state = lock_state(&inner.state);
                state.known_roots_ids.shift_remove(id_str);
                if let Some(pending) = state.pending_roots.shift_remove(id_str) {
                    pending.timer.abort();
                }
                let has_error = obj.get("error").is_some_and(|v| !v.is_null());
                if !has_error && seq >= state.last_applied_roots_seq {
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
                }
                state.roots_in_flight = !state.pending_roots.is_empty();
                state.prune_known_roots_ids();
            }
            inner.roots_notify.notify_waiters();
            return PreparedDispatch::Ready(None);
        }
    }

    if method.is_empty() {
        if obj.contains_key("result") || obj.contains_key("error") {
            return PreparedDispatch::Ready(None);
        }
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
        } else if method == "notifications/cancelled" {
            let cancel_id = obj
                .get("params")
                .and_then(Value::as_object)
                .and_then(|p| p.get("requestId"));
            if let Some(key) = cancel_id.and_then(request_id_key) {
                let handle = {
                    let mut state = lock_state(&inner.state);
                    state.active_tool_calls.remove(&key).map(|(_, h)| h)
                };
                if let Some(h) = handle {
                    h.abort();
                }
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

const TOOL_WIRE_LIMIT: usize = 16_384;

fn oversized_call_error(id: &Value) -> Option<Value> {
    static EMPTY_SUCCESS: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| tool_response(&json!(""), "", false).to_string().len() - 2);
    let raw = id.as_str()?;
    if crate::utils::output_filter::json_string_encoded_len(raw) + *EMPTY_SUCCESS <= TOOL_WIRE_LIMIT
    {
        return None;
    }
    // Echo the ID even when the smallest possible JSON-RPC error exceeds the budget.
    let mut error = jsonrpc_error(id.clone(), -32600, "ID too long");
    if error.to_string().len() > TOOL_WIRE_LIMIT {
        error["error"]["message"] = json!("");
    }
    Some(error)
}

fn prepare_tool_call(
    inner: &Arc<ServerInner>,
    id: Value,
    params: Option<&Map<String, Value>>,
    use_content_length: bool,
    outgoing_roots: &mut Vec<OutgoingFrame>,
) -> PreparedDispatch {
    if let Some(error) = oversized_call_error(&id) {
        return PreparedDispatch::Ready(Some(error));
    }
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
            let trimmed_str = js_trim(raw_str);
            match serde_json::from_str::<Value>(trimmed_str) {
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

    let Ok(pending_permit) = Arc::clone(&inner.pending_tool_semaphore).try_acquire_owned() else {
        return PreparedDispatch::Ready(Some(jsonrpc_error(
            id,
            -32000,
            format!("Server busy: too many pending tool calls (limit {MAX_PENDING_TOOL_CALLS})"),
        )));
    };

    let should_request = inner
        .should_request_roots
        .as_ref()
        .is_none_or(|cb| cb(name, &args));

    let wait_roots_seq = if inner.on_workspace_roots.is_some() && should_request {
        let mut state = lock_state(&inner.state);
        if state.client_supports_roots {
            // Re-request roots whenever `roots_dirty` is set (including after a
            // `notifications/roots/list_changed` while an older `roots/list` is in flight).
            if state.roots_dirty && !state.stdin_ended && state.out_tx.is_some() {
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

    let meta_obj = params
        .and_then(|p| p.get("_meta"))
        .and_then(Value::as_object);
    let progress_token = meta_obj
        .and_then(|meta| meta.get("progressToken"))
        .filter(|tok| matches!(tok, Value::String(_) | Value::Number(_)))
        .cloned();
    let trace_context = crate::utils::telemetry::TraceContext::from_mcp_meta(meta_obj);

    PreparedDispatch::Pending(Box::new(PendingToolCall {
        id,
        handler,
        args,
        wait_roots_seq,
        progress_token,
        trace_context,
        use_content_length,
        _pending_permit: pending_permit,
    }))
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
        deliveries: Vec::new(),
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

pub(super) async fn execute_tool_call(
    inner: &ServerInner,
    call: PendingToolCall,
    out_tx: Option<&mpsc::Sender<OutgoingFrame>>,
) -> OutgoingFrame {
    if let Some(min_seq) = call.wait_roots_seq {
        wait_for_roots(inner, min_seq).await;
    }

    if let (Some(tx), Some(token)) = (out_tx, call.progress_token.as_ref()) {
        emit_progress_notification(tx, token, 0, 1, call.use_content_length).await;
    }

    let run = super::ON_DELIVERY.scope(std::cell::Cell::default(), async {
        let result = (call.handler)(call.args).await;
        (
            result,
            super::ON_DELIVERY.with(std::cell::Cell::take),
            super::ON_REPLY.with(std::cell::Cell::take),
        )
    });
    let (result, delivery, observe) = super::REQUEST_TRACE_CONTEXT
        .scope(
            call.trace_context,
            super::ON_REPLY.scope(std::cell::Cell::default(), run),
        )
        .await;
    let (text, is_error) = match result {
        Ok(res) => (res.text, res.is_error),
        Err(message) => (format!("Tool error: {message}"), true),
    };
    let response = tool_response(&call.id, &text, is_error);

    // A shortened response cannot certify every span. Repeat it on the next delta read.
    let inline = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    // Cancellation can interrupt the next send, even after the tool committed.
    if let Some(observe) = observe {
        observe(&text, inline, is_error);
    }
    let complete = !is_error && inline == text;
    if let (Some(tx), Some(token)) = (out_tx, call.progress_token.as_ref()) {
        emit_progress_notification(tx, token, 1, 1, call.use_content_length).await;
    }

    OutgoingFrame {
        payload: response,
        use_content_length: call.use_content_length,
        deliveries: delivery.filter(|_| complete).into_iter().collect(),
    }
}

/// A reply without its text, and the bytes that it uses of [`TOOL_WIRE_LIMIT`].
fn tool_envelope(id: &Value, is_error: bool) -> (Value, usize) {
    let response = json!({
        "jsonrpc": "2.0", "id": id,
        "result": {"content": [{"type": "text", "text": ""}], "isError": is_error}
    });
    let overhead = response.to_string().len().saturating_sub(2);
    (response, overhead)
}

fn tool_response(id: &Value, text: &str, is_error: bool) -> Value {
    // JSON-RPC requires an exact ID echo, even when the ID alone exceeds the text budget.
    let (mut response, overhead) = tool_envelope(id, is_error);
    response["result"]["content"][0]["text"] = Value::String(
        crate::utils::output_filter::clamp_text_to_wire_bytes(text, TOOL_WIRE_LIMIT, overhead),
    );
    response
}

#[tokio::test]
async fn final_progress_backpressure_cannot_drop_a_completed_observation()
-> Result<(), Box<dyn std::error::Error>> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let server = super::McpStdioServer::new(super::McpServerOptions::default());
    let observed = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&observed);
    let call = PendingToolCall {
        id: json!(1),
        handler: Arc::new(move |_| {
            let flag = Arc::clone(&flag);
            Box::pin(async move {
                super::on_reply(move |_, _, _| flag.store(true, Ordering::Relaxed));
                Ok(super::McpToolResult::default())
            })
        }),
        args: Map::new(),
        wait_roots_seq: None,
        progress_token: Some(json!(7)),
        trace_context: super::TraceContext::default(),
        use_content_length: false,
        _pending_permit: Arc::clone(&server.inner.pending_tool_semaphore).try_acquire_owned()?,
    };
    // The first progress frame fills the channel. Drop the pending call at the second send.
    let (tx, _rx) = mpsc::channel(1);
    let mut task = Box::pin(execute_tool_call(&server.inner, call, Some(&tx)));
    std::future::poll_fn(|cx| {
        assert!(task.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    drop(task);
    assert!(observed.load(Ordering::Relaxed));
    Ok(())
}

#[test]
fn reply_respects_exact_wire_boundary() {
    for id in [json!(7), json!("\"\\\n".repeat(300))] {
        for is_error in [true, false] {
            let (_, overhead) = tool_envelope(&id, is_error);
            let fits = TOOL_WIRE_LIMIT - overhead - 2;
            for len in [fits - 1, fits, fits + 1] {
                let text = "x".repeat(len);
                let reply = tool_response(&id, &text, is_error);
                let was_cut = reply["result"]["content"][0]["text"] != json!(text);
                assert_eq!(was_cut, len > fits, "{len}");
            }
        }
    }
}

#[test]
fn result_budget_counts_escaped_ids_and_closes_fences() {
    use crate::utils::output_filter::FenceTracker;
    for size in [16_300, 17_000] {
        let id = json!("x".repeat(size));
        let error = oversized_call_error(&id).unwrap_or_default();
        assert_eq!(error["id"], id);
        assert_eq!(error["error"]["code"], -32600);
        assert_eq!(error.to_string().len() <= TOOL_WIRE_LIMIT, size == 16_300);
    }
    let id = json!("\"\\\n".repeat(1200));
    assert!(oversized_call_error(&id).is_none());
    for error in [true, false] {
        for width in [3, 20, 9100] {
            let body = format!(
                "diagnostic\n{}rs\n{}",
                "`".repeat(width),
                "😀\n\"\0".repeat(5000)
            );
            let response = tool_response(&id, &body, error);
            assert_eq!(response["id"], id);
            assert_eq!(response["result"]["isError"], error);
            assert!(response.to_string().len() <= 16_384);
            let text = response["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default();
            assert!(text.contains("truncated"));
            assert!(text.starts_with("diagnostic"));
            assert!(FenceTracker::scan(text).closing_fence().is_none());
        }
    }
}

pub(super) fn receive_roots(inner: &ServerInner, result: Option<&Value>) {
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

pub(super) fn file_url_to_path(uri: &str) -> Option<String> {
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

    if authority.bytes().any(|b| b == 0) {
        return None;
    }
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
        if b == 0 {
            return None;
        }
        if b == b'%' {
            let hi = decode_hex_nibble(*bytes.get(i + 1)?)?;
            let lo = decode_hex_nibble(*bytes.get(i + 2)?)?;
            let val = (hi << 4) | lo;
            if val == 0 || val == b'/' {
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
            if authority.is_empty()
                || authority.bytes().any(|b| {
                    b.is_ascii_control()
                        || b.is_ascii_whitespace()
                        || matches!(b, b'/' | b'\\' | b':' | b'%')
                })
            {
                return None;
            }
            let share_rest = path.strip_prefix('/')?;
            if share_rest.is_empty() || share_rest.starts_with(['/', '\\']) {
                return None;
            }
            return Some(format!("\\\\{authority}{}", path.replace('/', "\\")));
        }
        let pbytes = path.as_bytes();
        let trimmed = if pbytes.len() >= 4
            && pbytes.first() == Some(&b'/')
            && pbytes.get(1).is_some_and(u8::is_ascii_alphabetic)
            && pbytes.get(2) == Some(&b':')
            && pbytes.get(3) == Some(&b'/')
        {
            path.get(1..).unwrap_or(&path)
        } else {
            return None;
        };
        Some(trimmed.replace('/', "\\"))
    }
    #[cfg(not(windows))]
    Some(path)
}
