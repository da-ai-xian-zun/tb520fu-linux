// SPDX-License-Identifier: MIT
//! Async client for `$XDG_RUNTIME_DIR/tb520fu-asr.sock`: sends `start(mic)`, awaits the first
//! non-empty `final` transcript (or silence stop / timeout), and sends `stop` cleanly.
use crate::mcp_client::read_bounded_line;
use serde::Deserialize;
use std::{io, path::Path, time::Duration};
use tokio::{io::{AsyncWriteExt, BufReader}, net::UnixStream, time::timeout};
pub const MAX_ASR_LINE_BYTES: usize = 16 * 1024;
#[derive(Debug, Deserialize)]
struct AsrWireMsg {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    running: bool,
    #[serde(default)]
    msg: String,
}
pub async fn capture_mic_utterance(sock_path: &Path, max_wait: Duration) -> io::Result<String> {
    let stream = timeout(Duration::from_secs(3), UnixStream::connect(sock_path))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect to tb520fu-asr.sock timed out"))??;
    let (rd, mut wr) = stream.into_split();
    wr.write_all(b"{\"cmd\":\"start\",\"source\":\"mic\"}\n").await?;
    wr.flush().await?;
    let mut reader = BufReader::new(rd);
    let (mut last_partial, mut saw_running) = (String::new(), false);
    let res: io::Result<String> = timeout(max_wait, async {
        while let Some(line) = read_bounded_line(&mut reader, MAX_ASR_LINE_BYTES).await? {
            let msg: AsrWireMsg = serde_json::from_slice(&line)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid ASR JSON: {e}")))?;
            match msg.kind.as_str() {
                "state" if msg.running => saw_running = true,
                "state" if saw_running && !last_partial.is_empty() => return Ok(last_partial.clone()),
                "partial" if !msg.text.trim().is_empty() => last_partial = msg.text.trim().to_string(),
                "final" if !msg.text.trim().is_empty() => return Ok(msg.text.trim().to_string()),
                "error" => return Err(io::Error::other(format!("ASR error: {}", msg.msg))),
                _ => {}
            }
        }
        if !last_partial.is_empty() {
            Ok(last_partial.clone())
        } else {
            Err(io::Error::new(io::ErrorKind::UnexpectedEof, "ASR socket closed without transcript"))
        }
    })
    .await
    .unwrap_or_else(|_| {
        if !last_partial.is_empty() { Ok(last_partial) } else { Err(io::Error::new(io::ErrorKind::TimedOut, "ASR listen timed out")) }
    });
    let _ = timeout(Duration::from_millis(250), async {
        wr.write_all(b"{\"cmd\":\"stop\"}\n").await?;
        wr.flush().await?;
        wr.shutdown().await
    }).await;
    res
}
