// SPDX-License-Identifier: MIT
//! Async MCP JSON-RPC 2.0 client over stdio/streams (`initialize` -> `tools/list` -> `tools/call`)
//! with a strict 16 KiB per-line frame cap and per-call timeout.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{io, path::Path, pin::Pin, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, Command},
    time::timeout,
};
pub const MAX_MCP_LINE_BYTES: usize = 16 * 1024;
const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(reader: &mut R, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            return if out.is_empty() { Ok(None) } else { Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unterminated line")) };
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if out.len() + take > max_bytes {
                reader.consume(take);
                return Err(io::Error::new(io::ErrorKind::InvalidData, "line exceeds 16 KiB limit"));
            }
            out.extend_from_slice(&avail[..take]);
            reader.consume(take);
            return Ok(Some(out));
        }
        let n = avail.len();
        if out.len() + n > max_bytes {
            reader.consume(n);
            return Err(io::Error::new(io::ErrorKind::InvalidData, "line exceeds 16 KiB limit"));
        }
        out.extend_from_slice(avail);
        reader.consume(n);
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpToolDef {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "inputSchema", default)]
    pub input_schema: Value,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolOutput {
    pub content_text: String,
    pub is_error: bool,
}
#[derive(Debug, Deserialize)]
struct RpcEnvelope {
    id: Option<Value>,
    result: Option<Value>,
    error: Option<RpcErrObj>,
}
#[derive(Debug, Deserialize)]
struct RpcErrObj {
    code: i64,
    message: String,
}
pub struct McpClient {
    reader: Pin<Box<dyn AsyncBufRead + Send>>,
    writer: Pin<Box<dyn AsyncWrite + Send>>,
    _child: Option<Child>,
    next_id: u64,
    call_timeout: Duration,
}
impl McpClient {
    pub async fn spawn(mcp_bin: &Path, allow_write: bool, call_timeout: Duration) -> io::Result<Self> {
        let mut cmd = Command::new(mcp_bin);
        if allow_write { cmd.arg("--allow-write"); }
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().ok_or_else(|| io::Error::other("missing child stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| io::Error::other("missing child stdout"))?;
        let mut client = Self {
            reader: Box::pin(BufReader::new(stdout)),
            writer: Box::pin(stdin),
            _child: Some(child),
            next_id: 1,
            call_timeout,
        };
        client.initialize().await?;
        Ok(client)
    }
    pub async fn connect_stream<R, W>(reader: R, writer: W, call_timeout: Duration) -> io::Result<Self>
    where
        R: AsyncBufRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        let mut client = Self { reader: Box::pin(reader), writer: Box::pin(writer), _child: None, next_id: 1, call_timeout };
        client.initialize().await?;
        Ok(client)
    }
    async fn initialize(&mut self) -> io::Result<()> {
        let params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "tb520fu-assistant", "version": env!("CARGO_PKG_VERSION") }
        });
        let _ = self.rpc_call("initialize", Some(params)).await?;
        self.write_json_line(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await
    }
    pub async fn list_tools(&mut self) -> io::Result<Vec<McpToolDef>> {
        let res = self.rpc_call("tools/list", Some(json!({}))).await?;
        let arr = res.get("tools").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(arr).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad tools/list: {e}")))
    }
    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> io::Result<McpToolOutput> {
        let args_obj = if arguments.is_null() { json!({}) } else { arguments };
        let req_id = self.next_id;
        self.next_id += 1;
        let payload = json!({ "jsonrpc": "2.0", "id": req_id, "method": "tools/call", "params": { "name": name, "arguments": args_obj } });
        timeout(self.call_timeout, async {
            self.write_json_line(&payload).await?;
            let env = self.read_matching_response(req_id).await?;
            if let Some(err) = env.error {
                return Ok(McpToolOutput { content_text: format!("MCP error ({}): {}", err.code, err.message), is_error: true });
            }
            let val = env.result.unwrap_or(Value::Null);
            let is_err = val.get("isError").and_then(Value::as_bool).unwrap_or(false);
            let text = val.get("structuredContent").map(Value::to_string)
                .or_else(|| val.get("content")?.as_array()?.first()?.get("text")?.as_str().map(str::to_string))
                .unwrap_or_else(|| val.to_string());
            Ok(McpToolOutput { content_text: text, is_error: is_err })
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "MCP tools/call timed out"))?
    }
    async fn rpc_call(&mut self, method: &str, params: Option<Value>) -> io::Result<Value> {
        let req_id = self.next_id;
        self.next_id += 1;
        let payload = json!({ "jsonrpc": "2.0", "id": req_id, "method": method, "params": params.unwrap_or_else(|| json!({})) });
        timeout(self.call_timeout, async {
            self.write_json_line(&payload).await?;
            let env = self.read_matching_response(req_id).await?;
            if let Some(err) = env.error {
                return Err(io::Error::other(format!("MCP {method} error ({}): {}", err.code, err.message)));
            }
            env.result.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing MCP result"))
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("MCP {method} timed out")))?
    }
    async fn write_json_line(&mut self, v: &Value) -> io::Result<()> {
        let mut s = serde_json::to_vec(v).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        if s.len() + 1 > MAX_MCP_LINE_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "outgoing MCP request exceeds 16 KiB limit"));
        }
        s.push(b'\n');
        self.writer.write_all(&s).await?;
        self.writer.flush().await
    }
    async fn read_matching_response(&mut self, expected_id: u64) -> io::Result<RpcEnvelope> {
        loop {
            let line = read_bounded_line(&mut self.reader, MAX_MCP_LINE_BYTES).await?
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "MCP server closed stdout"))?;
            let env: RpcEnvelope = serde_json::from_slice(&line)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid MCP JSON: {e}")))?;
            if env.id.as_ref().and_then(Value::as_u64) == Some(expected_id) {
                return Ok(env);
            }
        }
    }
}
