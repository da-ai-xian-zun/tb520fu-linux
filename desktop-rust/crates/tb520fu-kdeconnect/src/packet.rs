// SPDX-License-Identifier: MIT
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{io, time::{SystemTime, UNIX_EPOCH}};
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

pub const PACKET_IDENTITY: &str = "kdeconnect.identity";
pub const PACKET_PAIR: &str = "kdeconnect.pair";
pub const PACKET_PING: &str = "kdeconnect.ping";
pub const PACKET_CLIPBOARD: &str = "kdeconnect.clipboard";
pub const PACKET_CLIPBOARD_CONNECT: &str = "kdeconnect.clipboard.connect";
pub const PACKET_SHARE_REQUEST: &str = "kdeconnect.share.request";
pub const PACKET_NOTIFICATION: &str = "kdeconnect.notification";
pub const MAX_IDENTITY_LINE_BYTES: usize = 8 * 1024;
pub const MAX_PACKET_LINE_BYTES: usize = 256 * 1024;
pub const MAX_SHARE_FILENAME_BYTES: usize = 200;
pub const DEFAULT_CAPABILITIES: &[&str] = &[
    PACKET_PING, PACKET_CLIPBOARD, PACKET_CLIPBOARD_CONNECT, PACKET_SHARE_REQUEST, PACKET_NOTIFICATION,
];

pub fn now_millis() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64) }
pub fn now_secs() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) }
pub fn is_valid_device_id(id: &str) -> bool {
    (32..=38).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
fn bad_data(msg: impl Into<String>) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, msg.into()) }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PayloadTransferInfo { pub port: u16 }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkPacket {
    #[serde(default = "now_millis", deserialize_with = "de_id")]
    pub id: u64,
    #[serde(rename = "type")]
    pub packet_type: String,
    #[serde(default)]
    pub body: Map<String, Value>,
    #[serde(rename = "payloadSize", skip_serializing_if = "Option::is_none", default)]
    pub payload_size: Option<u64>,
    #[serde(rename = "payloadTransferInfo", alias = "payloadInfo", skip_serializing_if = "Option::is_none", default)]
    pub payload_transfer_info: Option<PayloadTransferInfo>,
}

fn de_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_i64().map(|x| x.max(0) as u64)).unwrap_or(0),
        Value::String(s) => s.parse().unwrap_or(0),
        _ => 0,
    })
}

impl NetworkPacket {
    pub fn new(packet_type: impl Into<String>, body: Map<String, Value>) -> Self {
        Self { id: now_millis(), packet_type: packet_type.into(), body, payload_size: None, payload_transfer_info: None }
    }
    pub fn from_body<T: Serialize>(packet_type: &str, val: &T) -> Self {
        let body = match serde_json::to_value(val) { Ok(Value::Object(m)) => m, _ => Map::new() };
        Self::new(packet_type, body)
    }
    pub fn parse_body<T: DeserializeOwned>(&self) -> io::Result<T> {
        serde_json::from_value(Value::Object(self.body.clone())).map_err(|e| bad_data(e.to_string()))
    }
    pub fn to_wire_line(&self) -> io::Result<Vec<u8>> {
        let mut s = serde_json::to_string(self).map_err(|e| bad_data(e.to_string()))?;
        if s.contains(['\n', '\r']) { return Err(io::Error::new(io::ErrorKind::InvalidInput, "packet contains newline")); }
        s.push('\n');
        Ok(s.into_bytes())
    }
    pub fn from_wire_line(line: &[u8]) -> io::Result<Self> {
        let t = line.strip_suffix(b"\n").map_or(line, |s| s.strip_suffix(b"\r").unwrap_or(s));
        serde_json::from_slice(t).map_err(|e| bad_data(e.to_string()))
    }
}

/// Reads a `\n`-terminated frame while strictly bounding buffer growth to `max_bytes`.
pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(reader: &mut R, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            return if out.is_empty() { Ok(None) } else { Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unterminated")) };
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if out.len() + take > max_bytes { reader.consume(take); return Err(bad_data("packet line exceeds max_bytes")); }
            out.extend_from_slice(&avail[..take]);
            reader.consume(take);
            return Ok(Some(out));
        }
        let n = avail.len();
        if out.len() + n > max_bytes { reader.consume(n); return Err(bad_data("packet line exceeds max_bytes")); }
        out.extend_from_slice(avail);
        reader.consume(n);
    }
}

fn def_type() -> String { "unknown".into() }
fn def_name() -> String { "KDEConnect".into() }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IdentityInfo {
    pub device_id: String,
    #[serde(default = "def_name")]
    pub device_name: String,
    #[serde(default = "def_type")]
    pub device_type: String,
    pub protocol_version: u32,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tcp_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub target_device_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub target_protocol_version: Option<u32>,
    #[serde(default)]
    pub incoming_capabilities: Vec<String>,
    #[serde(default)]
    pub outgoing_capabilities: Vec<String>,
}

impl IdentityInfo {
    pub fn default_caps() -> Vec<String> { DEFAULT_CAPABILITIES.iter().map(|s| (*s).to_string()).collect() }
    pub fn to_packet(&self) -> NetworkPacket { NetworkPacket::from_body(PACKET_IDENTITY, self) }
    pub fn from_packet(pkt: &NetworkPacket) -> io::Result<Self> {
        if pkt.packet_type != PACKET_IDENTITY { return Err(bad_data("not an identity packet")); }
        let mut info: Self = pkt.parse_body()?;
        if !is_valid_device_id(&info.device_id) { return Err(bad_data("invalid deviceId")); }
        info.device_name = info.device_name.chars().filter(|c| !c.is_control()).take(64).collect();
        if info.device_name.is_empty() { info.device_name = def_name(); }
        Ok(info)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairPacket {
    pub pair: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub timestamp: Option<u64>,
}

impl PairPacket {
    pub fn to_packet(&self, proto: u32) -> NetworkPacket {
        let ts = (self.pair && proto >= 8).then(|| self.timestamp.unwrap_or_else(now_secs));
        NetworkPacket::from_body(PACKET_PAIR, &Self { pair: self.pair, timestamp: ts })
    }
    pub fn from_packet(pkt: &NetworkPacket) -> io::Result<Self> { pkt.parse_body() }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PingEvent {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub message: Option<String>,
}

impl PingEvent {
    pub fn to_packet(&self) -> NetworkPacket { NetworkPacket::from_body(PACKET_PING, self) }
    pub fn from_packet(pkt: &NetworkPacket) -> Self { pkt.parse_body().unwrap_or(Self { message: None }) }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClipboardEvent {
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub timestamp: Option<u64>,
    #[serde(skip)]
    pub is_connect: bool,
}

impl ClipboardEvent {
    pub fn to_packet(&self) -> NetworkPacket {
        let (ty, ts) = if self.is_connect {
            (PACKET_CLIPBOARD_CONNECT, Some(self.timestamp.unwrap_or_else(now_millis)))
        } else {
            (PACKET_CLIPBOARD, None)
        };
        NetworkPacket::from_body(ty, &Self { content: self.content.clone(), timestamp: ts, is_connect: self.is_connect })
    }
    pub fn from_packet(pkt: &NetworkPacket) -> io::Result<Self> {
        let mut ev: Self = pkt.parse_body()?;
        ev.is_connect = pkt.packet_type == PACKET_CLIPBOARD_CONNECT;
        Ok(ev)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareRequest {
    pub filename: String,
    pub payload_size: u64,
    pub port: u16,
    pub open: bool,
}

impl ShareRequest {
    pub fn to_packet(&self) -> NetworkPacket {
        let body = json!({ "filename": self.filename, "open": self.open, "numberOfFiles": 1, "totalPayloadSize": self.payload_size });
        let mut pkt = NetworkPacket::from_body(PACKET_SHARE_REQUEST, &body);
        pkt.payload_size = Some(self.payload_size);
        pkt.payload_transfer_info = Some(PayloadTransferInfo { port: self.port });
        pkt
    }
    pub fn from_packet(pkt: &NetworkPacket) -> io::Result<Self> {
        let raw = pkt.body.get("filename").and_then(Value::as_str).ok_or_else(|| bad_data("missing filename"))?;
        let filename = sanitize_filename(raw)?;
        let payload_size = pkt.payload_size.ok_or_else(|| bad_data("missing payloadSize"))?;
        let port = pkt.payload_transfer_info.as_ref().map(|p| p.port).filter(|&p| p > 0).ok_or_else(|| bad_data("missing port"))?;
        Ok(Self { filename, payload_size, port, open: pkt.body.get("open").and_then(Value::as_bool).unwrap_or(false) })
    }
}

/// Strips directory components (`/` and `\`) and `..`, while rejecting control characters,
/// hidden files (leading `.`), empty names, and names exceeding `MAX_SHARE_FILENAME_BYTES`.
pub fn sanitize_filename(raw: &str) -> io::Result<String> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty or control-char share filename"));
    }
    let tail = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if tail.is_empty() || tail.starts_with('.') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "hidden or empty share filename"));
    }
    let mut cleaned = tail.to_string();
    while cleaned.contains("..") { cleaned = cleaned.replace("..", "_"); }
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned.starts_with('.') || cleaned.contains(['/', '\\']) || cleaned.len() > MAX_SHARE_FILENAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid or oversized share filename"));
    }
    Ok(cleaned.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NotificationEvent {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub app_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ticker: Option<String>,
    #[serde(default)]
    pub is_cancel: bool,
    #[serde(default)]
    pub is_clearable: bool,
    #[serde(default)]
    pub silent: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub request_reply_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
}

impl NotificationEvent {
    pub fn to_packet(&self) -> NetworkPacket { NetworkPacket::from_body(PACKET_NOTIFICATION, self) }
    pub fn from_packet(pkt: &NetworkPacket) -> io::Result<Self> {
        let mut ev: Self = pkt.parse_body()?;
        if pkt.body.get("isClear").and_then(Value::as_bool).unwrap_or(false) { ev.is_cancel = true; }
        (!ev.id.is_empty()).then_some(ev).ok_or_else(|| bad_data("empty notification id"))
    }
}
