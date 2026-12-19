use super::dispatch::file_url_to_path;
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[test]
fn file_url_to_path_rejects_nul_bytes() {
    assert!(file_url_to_path("file:///tmp/a%00b").is_none());
    assert!(file_url_to_path("file:///tmp/a\0b").is_none());
    #[cfg(windows)]
    assert!(file_url_to_path("file:///C:/tmp/normal").is_some());
    #[cfg(not(windows))]
    assert!(file_url_to_path("file:///tmp/normal").is_some());
}

#[tokio::test]
async fn content_length_framing_survives_prescribed_split_reads()
-> Result<(), Box<dyn std::error::Error>> {
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

    struct ChunkedReader {
        chunks: VecDeque<Vec<u8>>,
    }

    impl AsyncRead for ChunkedReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let this = self.get_mut();
            if let Some(mut chunk) = this.chunks.pop_front() {
                let take = chunk.len().min(buf.remaining());
                buf.put_slice(&chunk[..take]);
                if take < chunk.len() {
                    let rest = chunk.split_off(take);
                    this.chunks.push_front(rest);
                }
                return Poll::Ready(Ok(()));
            }
            Poll::Ready(Ok(()))
        }
    }

    let server = McpStdioServer::new(McpServerOptions {
        name: "split-reads".to_owned(),
        version: "0.1.0".to_owned(),
        ..McpServerOptions::default()
    });
    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"zap","version":"1"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    ];
    let frames: Vec<Vec<u8>> = requests
        .iter()
        .map(|req| {
            let body = req.to_string();
            let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
            frame.extend_from_slice(body.as_bytes());
            frame
        })
        .collect();
    let first = frames.first().ok_or("missing first frame")?;
    let second = frames.get(1).ok_or("missing second frame")?;
    let first_header_end = first
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(first.len(), |pos| pos + 4);
    let first_body_mid = first_header_end + (first.len().saturating_sub(first_header_end) / 2);
    let second_header_end = second
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(second.len(), |pos| pos + 4);
    let second_split = second_header_end.saturating_sub(2);
    let second_body_prefix = (second_header_end + 3).min(second.len());
    let chunks = vec![
        first[..5.min(first.len())].to_vec(),
        first[5.min(first.len())..first_header_end].to_vec(),
        first[first_header_end..first_body_mid].to_vec(),
        first[first_body_mid..].to_vec(),
        second[..second_split].to_vec(),
        second[second_split..second_body_prefix].to_vec(),
        second[second_body_prefix..].to_vec(),
    ];
    let reader = ChunkedReader {
        chunks: chunks.into_iter().filter(|c| !c.is_empty()).collect(),
    };
    let (out_tx, mut out_rx) = tokio::io::duplex(64 * 1024);
    let listen = tokio::spawn(async move {
        server.listen(reader, out_tx).await;
    });
    let mut output = Vec::new();
    out_rx.read_to_end(&mut output).await?;
    listen.await?;

    let text = String::from_utf8(output)?;
    let mut ids = Vec::new();
    let mut rest = text.as_str();
    while let Some(header_end) = rest.find("\r\n\r\n") {
        let header = rest.get(..header_end).unwrap_or("");
        let len: usize = header
            .strip_prefix("Content-Length:")
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or(0);
        let body_start = header_end + 4;
        let body = rest.get(body_start..body_start + len).unwrap_or("");
        if let Ok(value) = serde_json::from_str::<Value>(body) {
            ids.push(value.get("id").and_then(Value::as_i64));
        }
        rest = rest.get(body_start + len..).unwrap_or("");
    }
    assert_eq!(ids, vec![Some(1), Some(2)], "responses: {text}");
    Ok(())
}

#[tokio::test]
async fn ignores_late_responses_and_accepts_bom_arguments() {
    let server = McpStdioServer::new(McpServerOptions {
        name: "test".to_owned(),
        version: "0.1.0".to_owned(),
        ..McpServerOptions::default()
    });
    server.register_tool(
        McpToolDefinitionProvider::Static(McpToolDefinition {
            name: "echo".to_owned(),
            description: "Echo".to_owned(),
            input_schema: Map::new(),
            annotations: None,
            meta: None,
        }),
        Arc::new(|args| {
            Box::pin(async move {
                Ok(McpToolResult {
                    text: args
                        .get("msg")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    is_error: false,
                })
            })
        }),
    );

    let late = json!({"jsonrpc": "2.0", "id": 99, "result": {"ok": true}});
    assert!(
        server
            .handle_message(late, McpFraming::Ndjson)
            .await
            .is_none()
    );

    let bom_call = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "echo", "arguments": "\u{feff}{\"msg\":\"hi\"}"}
    });
    let resp = server.handle_message(bom_call, McpFraming::Ndjson).await;
    assert!(resp.is_some_and(|v| v.to_string().contains("hi")));
}

#[tokio::test]
async fn notifications_cancelled_aborts_in_flight_tool() {
    let server = McpStdioServer::new(McpServerOptions {
        name: "cancel-test".to_owned(),
        version: "0.1.0".to_owned(),
        ..McpServerOptions::default()
    });
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let started_c = Arc::clone(&started);
    let dropped_c = Arc::clone(&dropped);
    server.register_tool(
        McpToolDefinitionProvider::Static(McpToolDefinition {
            name: "slow".to_owned(),
            description: "Slow".to_owned(),
            input_schema: Map::new(),
            annotations: None,
            meta: None,
        }),
        Arc::new(move |_| {
            let s = Arc::clone(&started_c);
            let d = Arc::clone(&dropped_c);
            Box::pin(async move {
                struct DropFlag(Arc<AtomicBool>);
                impl Drop for DropFlag {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::SeqCst);
                    }
                }
                let _guard = DropFlag(d);
                s.notify_one();
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(McpToolResult::default())
            })
        }),
    );

    let (mut in_tx, in_rx) = tokio::io::duplex(4096);
    let (out_tx, _out_rx) = tokio::io::duplex(4096);
    let srv = server.clone();
    let listen_handle = tokio::spawn(async move {
        srv.listen(in_rx, out_tx).await;
    });

    let _ = in_tx
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"tools/call\",\"params\":{\"name\":\"slow\"}}\n")
            .await;
    started.notified().await;
    let _ = in_tx
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":42}}\n")
            .await;
    drop(in_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), listen_handle).await;
    assert!(dropped.load(Ordering::SeqCst));
}
