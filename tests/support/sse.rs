use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

pub fn connect(addr: SocketAddr) -> std::io::Result<BufReader<TcpStream>> {
    let mut stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let req = format!(
        "GET /api/v2/events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAccept: text/event-stream\r\n\r\n",
        addr.port()
    );
    stream.write_all(req.as_bytes())?;
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
    }

    Ok(reader)
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SseVersions {
    pub telemetry_version: u64,
    pub transcript_version: u64,
    pub transcript_ready: bool,
}

pub fn read_next_sse_versions(
    reader: &mut BufReader<TcpStream>,
) -> Result<(SseVersions, usize), Box<dyn std::error::Error>> {
    let mut cur_event = String::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Err("SSE stream closed before versions event".into());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some(ev) = trimmed.strip_prefix("event: ") {
            assert_ne!(ev, "snapshot", "SSE must not push full snapshots");
            cur_event = ev.to_owned();
        } else if let Some(data) = trimmed.strip_prefix("data: ")
            && cur_event == "versions"
        {
            return Ok((serde_json::from_str::<SseVersions>(data)?, data.len()));
        }
    }
}
