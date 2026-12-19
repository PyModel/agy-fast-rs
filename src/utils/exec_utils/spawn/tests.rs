use super::{spawn_drain_task, take_stream_buffer};

#[tokio::test]
async fn drain_preserves_exact_limit_and_last_diagnostics() -> Result<(), tokio::task::JoinError> {
    for len in [4095, 4096, 4097, 35_000] {
        let input = format!("{}FINAL", "x".repeat(len - 5));
        let reader = std::io::Cursor::new(input.clone().into_bytes());
        let (probe, handle) = spawn_drain_task(reader.clone(), 4096, false);
        handle.await?;
        let (prefix, truncated) = take_stream_buffer(&probe);
        assert_eq!(truncated, len > 4096);
        assert_eq!(prefix, &input.as_bytes()[..len.min(4096)]);
        let (shared, handle) = spawn_drain_task(reader, 4096, true);
        handle.await?;
        let (bytes, truncated) = take_stream_buffer(&shared);
        assert_eq!(truncated, len > 4096);
        assert!(bytes.len() <= 4096 && bytes.ends_with(b"FINAL"));
        if !truncated {
            assert_eq!(bytes, input.as_bytes());
        }
    }
    Ok(())
}

#[tokio::test]
async fn drain_keeps_utf8_tail_before_eof() -> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::AsyncWriteExt;
    let (mut writer, reader) = tokio::io::duplex(256);
    let (shared, handle) = spawn_drain_task(reader, 4096, true);
    let input = format!(
        "{}界{}界{}FINAL",
        "x".repeat(3007),
        "y".repeat(2048),
        "z".repeat(1018)
    );
    writer.write_all(input.as_bytes()).await?;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !shared
            .lock()
            .is_ok_and(|s| s.tail.take_tail().ends_with(b"FINAL"))
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let (bytes, truncated, timed_out) =
        super::await_stream_drain(Some((shared, handle)), tokio::time::Instant::now()).await;
    let output = String::from_utf8(bytes)?;
    assert!(timed_out && truncated && output.contains("middle bytes") && output.ends_with("FINAL"));
    drop(writer);
    Ok(())
}

#[cfg(not(windows))]
#[test]
fn direct_unix_command_fast_path_filters_shell_syntax_and_builtins() {
    use super::{build_spawn_env, try_parse_direct_unix_command};
    let env = build_spawn_env(None);
    assert!(try_parse_direct_unix_command("echo hi", &env, None).is_none());
    assert!(try_parse_direct_unix_command("FOO=1 env", &env, None).is_none());
    assert!(try_parse_direct_unix_command("git status | head", &env, None).is_none());
    assert!(try_parse_direct_unix_command("git status --short", &env, None).is_some());
}
