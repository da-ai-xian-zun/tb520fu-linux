// SPDX-License-Identifier: MIT
//! Streaming ASR output events and socket wire messages shared by CLI and daemon.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AsrEventKind {
    Partial,
    Final,
}

/// Wire format (single JSON line): `{"type":"partial"|"final","text":"…","seq":N}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsrEvent {
    #[serde(rename = "type")]
    pub kind: AsrEventKind,
    pub text: String,
    pub seq: u64,
}

impl AsrEvent {
    pub fn partial(text: impl Into<String>, seq: u64) -> Self {
        Self {
            kind: AsrEventKind::Partial,
            text: text.into(),
            seq,
        }
    }

    pub fn r#final(text: impl Into<String>, seq: u64) -> Self {
        Self {
            kind: AsrEventKind::Final,
            text: text.into(),
            seq,
        }
    }

    pub fn to_json_line(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

/// Wire format: `{"type":"state","running":bool,"source":"…"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsrStateMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub running: bool,
    pub source: String,
}

impl AsrStateMsg {
    pub fn new(running: bool, source: impl Into<String>) -> Self {
        Self {
            kind: "state".to_string(),
            running,
            source: source.into(),
        }
    }

    pub fn to_json_line(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

/// Wire format: `{"type":"error","msg":"…"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsrErrorMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub msg: String,
}

impl AsrErrorMsg {
    pub fn new(msg: impl Into<String>) -> Self {
        Self {
            kind: "error".to_string(),
            msg: msg.into(),
        }
    }

    pub fn to_json_line(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

pub const MAX_ASR_LINE_BYTES: usize = 16 * 1024;

/// Canonical decoded client message shared by `tb520fu-osk` and `tb520fu-shell` live captions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AsrClientMsg {
    Partial { text: String, seq: u64 },
    Final { text: String, seq: u64 },
    State { running: bool, source: String },
    Error(String),
    ConnectFailed(String),
    Disconnected,
}

#[derive(Debug, Deserialize)]
struct WireEnvelope {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    running: bool,
    #[serde(default)]
    source: String,
    #[serde(default)]
    msg: String,
}

/// Single-source parser for JSON wire lines emitted by `tb520fu-asr` over Unix domain socket.
pub fn parse_wire_line(line: &str) -> Option<AsrClientMsg> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let env: WireEnvelope = serde_json::from_str(trimmed).ok()?;
    match env.kind.as_str() {
        "partial" => Some(AsrClientMsg::Partial {
            text: env.text,
            seq: env.seq,
        }),
        "final" => Some(AsrClientMsg::Final {
            text: env.text,
            seq: env.seq,
        }),
        "state" => Some(AsrClientMsg::State {
            running: env.running,
            source: env.source,
        }),
        "error" => Some(AsrClientMsg::Error(if env.msg.is_empty() {
            "ASR error".into()
        } else {
            env.msg
        })),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_and_control_json_wire_contract() {
        let p = AsrEvent::partial("今天天气", 1);
        assert_eq!(
            p.to_json_line().unwrap(),
            r#"{"type":"partial","text":"今天天气","seq":1}"#
        );

        let f = AsrEvent::r#final("今天天气很好，let's test Rust ASR!", 2);
        let f_json = f.to_json_line().unwrap();
        assert_eq!(
            f_json,
            r#"{"type":"final","text":"今天天气很好，let's test Rust ASR!","seq":2}"#
        );
        assert_eq!(serde_json::from_str::<AsrEvent>(&f_json).unwrap(), f);
        assert!(!f_json.contains('\n'));

        let st = AsrStateMsg::new(true, "system");
        assert_eq!(
            st.to_json_line().unwrap(),
            r#"{"type":"state","running":true,"source":"system"}"#
        );

        let er = AsrErrorMsg::new("capture failed");
        assert_eq!(
            er.to_json_line().unwrap(),
            r#"{"type":"error","msg":"capture failed"}"#
        );
    }
}
