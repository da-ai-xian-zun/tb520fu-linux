// SPDX-License-Identifier: MIT
//! Mutual HMAC-SHA256 challenge-response handshake (v2) and bounded line framing
//! shared by all `tb520fu-clipd` server and client paths (`PushBlob`, `PushFiles`,
//! `FetchFile`, `GetLayout`, `SetLayout`), plus optional `--accept-v1` rolling-upgrade
//! compatibility via short non-destructive TCP `peek`.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader as TokioBufReader,
};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream as TokioTcpStream;

use crate::proto::{Req, ReqV1, Resp, MAX_HEADER_BYTES};

pub const HELLO_NAME: &str = "tb520fu-clipd";
pub const PROTO_V2: u32 = 2;
pub const NONCE_LEN: usize = 32;
pub const C2S_DOMAIN: &[u8] = b"tb520fu-clipd v2 c2s";
pub const S2C_DOMAIN: &[u8] = b"tb520fu-clipd v2 s2c";

/// Overall deadline for a complete 3-way v2 handshake on either client or server.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
/// Maximum length (in bytes) of a single handshake JSON line (`hello`, `auth2`, `proof`).
pub const MAX_HANDSHAKE_BYTES: usize = 4 * 1024;
/// Short `peek` window under `--accept-v1` to detect legacy v1 clients that speak first.
pub const V1_PEEK_TIMEOUT: Duration = Duration::from_millis(150);

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerHello {
    pub hello: String,
    pub v: u32,
    pub nonce: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientAuth {
    pub auth2: String,
    pub nonce: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerAuthResp {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<String>,
    #[serde(default, alias = "error", skip_serializing_if = "Option::is_none")]
    pub err: Option<String>,
}

impl ServerAuthResp {
    pub fn ok(proof: String) -> Self {
        Self {
            ok: true,
            proof: Some(proof),
            err: None,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            proof: None,
            err: Some(msg.into()),
        }
    }
}

pub fn random_nonce() -> Result<[u8; NONCE_LEN], String> {
    let mut buf = [0u8; NONCE_LEN];
    getrandom::fill(&mut buf).map_err(|e| format!("getrandom failed: {e}"))?;
    Ok(buf)
}

pub fn encode_hex(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(LUT[(b >> 4) as usize] as char);
        out.push(LUT[(b & 0x0f) as usize] as char);
    }
    out
}

/// Strictly decode a 64-character lowercase hex string into a 32-byte array.
/// Rejects empty strings, non-64 lengths, uppercase hex, whitespace, or non-hex bytes.
pub fn decode_hex_32(s: &str) -> Option<[u8; NONCE_LEN]> {
    if s.len() != NONCE_LEN * 2 {
        return None;
    }
    let raw = s.as_bytes();
    let mut out = [0u8; NONCE_LEN];
    for i in 0..NONCE_LEN {
        let hi = nibble_lower(raw[2 * i])?;
        let lo = nibble_lower(raw[2 * i + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn nibble_lower(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

pub fn compute_c2s_mac(
    key: &[u8],
    server_nonce: &[u8; NONCE_LEN],
    client_nonce: &[u8; NONCE_LEN],
) -> [u8; 32] {
    compute_domain_mac(key, C2S_DOMAIN, server_nonce, client_nonce)
}

pub fn compute_s2c_mac(
    key: &[u8],
    server_nonce: &[u8; NONCE_LEN],
    client_nonce: &[u8; NONCE_LEN],
) -> [u8; 32] {
    compute_domain_mac(key, S2C_DOMAIN, server_nonce, client_nonce)
}

fn compute_domain_mac(
    key: &[u8],
    domain: &[u8],
    server_nonce: &[u8; NONCE_LEN],
    client_nonce: &[u8; NONCE_LEN],
) -> [u8; 32] {
    let mut mac =
        HmacSha256::new_from_slice(key).expect("HMAC-SHA256 accepts keys of arbitrary length");
    mac.update(domain);
    mac.update(server_nonce);
    mac.update(client_nonce);
    let raw = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&raw);
    out
}

pub fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    bool::from(a.ct_eq(b))
}

pub fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    bool::from(a.ct_eq(b))
}

/// Read one `\n`-terminated UTF-8 line capped at `max_bytes`.
/// Returns `Ok(None)` iff EOF occurs cleanly at the start of a frame (`buf.is_empty()`).
pub async fn read_bounded_line_opt<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, String> {
    let mut buf = Vec::with_capacity(256);
    loop {
        let avail = reader
            .fill_buf()
            .await
            .map_err(|e| format!("read header: {e}"))?;
        if avail.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err("unexpected EOF".into());
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            if pos > max_bytes.saturating_sub(buf.len()) {
                return Err("header too large".into());
            }
            buf.extend_from_slice(&avail[..pos]);
            reader.consume(pos + 1);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return String::from_utf8(buf)
                .map(Some)
                .map_err(|e| format!("header utf8: {e}"));
        }
        if avail.len() > max_bytes.saturating_sub(buf.len()) {
            return Err("header too large".into());
        }
        let n = avail.len();
        buf.extend_from_slice(avail);
        reader.consume(n);
    }
}

pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<String, String> {
    read_bounded_line_opt(reader, max_bytes)
        .await?
        .ok_or_else(|| "unexpected EOF".into())
}

pub async fn write_json_line<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    msg: &T,
) -> Result<(), String> {
    let mut s = serde_json::to_string(msg).map_err(|e| format!("serialize json: {e}"))?;
    s.push('\n');
    writer
        .write_all(s.as_bytes())
        .await
        .map_err(|e| format!("write line: {e}"))?;
    writer
        .flush()
        .await
        .map_err(|e| format!("flush line: {e}"))
}

async fn send_auth_err_best_effort<W: AsyncWrite + Unpin>(writer: &mut W, msg: &str) {
    let resp = ServerAuthResp::err(msg);
    let _ = tokio::time::timeout(Duration::from_millis(500), write_json_line(writer, &resp)).await;
}

/// Single shared client-side v2 mutual challenge-response handshake.
/// Verifies `ServerHello` and server `proof` in constant time before any request is sent.
pub async fn client_handshake<R, W>(
    reader: &mut R,
    writer: &mut W,
    key: &[u8],
    timeout: Duration,
) -> Result<(), String>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    if key.is_empty() {
        return Err("empty auth token".into());
    }
    tokio::time::timeout(timeout, async {
        let hello_line = read_bounded_line(reader, MAX_HANDSHAKE_BYTES)
            .await
            .map_err(|e| format!("read server hello: {e}"))?;
        let hello: ServerHello = serde_json::from_str(&hello_line)
            .map_err(|e| format!("invalid server hello: {e}"))?;
        if hello.hello != HELLO_NAME || hello.v != PROTO_V2 {
            return Err(format!(
                "unsupported server hello ({} v{})",
                hello.hello, hello.v
            ));
        }
        let server_nonce =
            decode_hex_32(&hello.nonce).ok_or_else(|| "invalid server nonce".to_string())?;

        let client_nonce = random_nonce()?;
        let c2s = compute_c2s_mac(key, &server_nonce, &client_nonce);
        let auth_msg = ClientAuth {
            auth2: encode_hex(&c2s),
            nonce: encode_hex(&client_nonce),
        };
        write_json_line(writer, &auth_msg).await?;

        let resp_line = read_bounded_line(reader, MAX_HANDSHAKE_BYTES)
            .await
            .map_err(|e| format!("read server auth resp: {e}"))?;
        let resp: ServerAuthResp = serde_json::from_str(&resp_line)
            .map_err(|e| format!("invalid server auth resp: {e}"))?;
        if !resp.ok {
            return Err(format!(
                "handshake rejected: {}",
                resp.err.unwrap_or_else(|| "unauthorized".into())
            ));
        }
        let proof_hex = resp
            .proof
            .as_deref()
            .ok_or_else(|| "missing server proof".to_string())?;
        let got_proof =
            decode_hex_32(proof_hex).ok_or_else(|| "invalid server proof hex".to_string())?;
        let expected_proof = compute_s2c_mac(key, &server_nonce, &client_nonce);
        if !ct_eq_32(&got_proof, &expected_proof) {
            return Err("invalid server proof".into());
        }
        Ok(())
    })
    .await
    .map_err(|_| "handshake timeout".to_string())?
}

/// Server-side v2 mutual challenge-response handshake.
/// Sends `{"ok":false,"err":"..."}` and closes on any verification, format, size, or timeout failure.
pub async fn server_handshake_v2<R, W>(
    reader: &mut R,
    writer: &mut W,
    key: &[u8],
    timeout: Duration,
) -> Result<(), String>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let outcome: Result<Result<(), (bool, String)>, _> = tokio::time::timeout(timeout, async {
        let server_nonce = random_nonce().map_err(|e| (false, e))?;
        let hello = ServerHello {
            hello: HELLO_NAME.into(),
            v: PROTO_V2,
            nonce: encode_hex(&server_nonce),
        };
        write_json_line(writer, &hello)
            .await
            .map_err(|e| (false, e))?;

        let client_line = match read_bounded_line(reader, MAX_HANDSHAKE_BYTES).await {
            Ok(line) => line,
            Err(e) if e == "header too large" => {
                return Err((true, "handshake line too large".into()));
            }
            Err(e) => return Err((false, e)),
        };

        let client_auth: ClientAuth = serde_json::from_str(&client_line)
            .map_err(|_| (true, "invalid handshake message".to_string()))?;
        let Some(client_nonce) = decode_hex_32(&client_auth.nonce) else {
            return Err((true, "invalid client nonce".into()));
        };

        let expected_c2s = compute_c2s_mac(key, &server_nonce, &client_nonce);
        let auth_ok = decode_hex_32(&client_auth.auth2)
            .is_some_and(|got_c2s| ct_eq_32(&got_c2s, &expected_c2s));
        if !auth_ok {
            return Err((true, "unauthorized".into()));
        }

        let proof = compute_s2c_mac(key, &server_nonce, &client_nonce);
        write_json_line(writer, &ServerAuthResp::ok(encode_hex(&proof)))
            .await
            .map_err(|e| (false, e))?;
        Ok(())
    })
    .await;

    match outcome {
        Ok(Ok(())) => Ok(()),
        Ok(Err((send_reply, reason))) => {
            if send_reply {
                send_auth_err_best_effort(writer, &reason).await;
            }
            Err(reason)
        }
        Err(_) => {
            send_auth_err_best_effort(writer, "handshake timeout").await;
            Err("handshake timeout".into())
        }
    }
}

pub enum AcceptedSession {
    /// Authenticated v2 stream; subsequent frames carry auth-less `Req` messages.
    V2 {
        reader: TokioBufReader<OwnedReadHalf>,
        writer: OwnedWriteHalf,
    },
    /// Legacy v1 single-shot request accepted under `--accept-v1`.
    V1Single {
        req: Req,
        reader: TokioBufReader<OwnedReadHalf>,
        writer: OwnedWriteHalf,
    },
}

/// Accept an incoming TCP connection:
/// - Default (`accept_v1 == false`): immediately send `ServerHello` and run pure v2 handshake.
/// - `--accept-v1` (`accept_v1 == true`): `peek` for up to `150ms`; if the peer already sent
///   bytes first (legacy v1 client), verify its plaintext `auth` in constant time and warn on
///   `stderr`; if `peek` times out (v2 client waiting for `ServerHello`), run standard v2 handshake.
pub async fn accept_authed(
    stream: TokioTcpStream,
    peer_addr: SocketAddr,
    key: &[u8],
    accept_v1: bool,
    handshake_timeout: Duration,
    v1_warn_counter: Option<&AtomicUsize>,
) -> Result<AcceptedSession, String> {
    if accept_v1 {
        let mut peek_buf = [0u8; 1];
        match tokio::time::timeout(V1_PEEK_TIMEOUT, stream.peek(&mut peek_buf)).await {
            Ok(Ok(0)) => return Err("EOF before handshake".into()),
            Ok(Err(e)) => return Err(format!("peek error: {e}")),
            Ok(Ok(_)) => {
                // Client spoke first -> legacy v1 single-line request path.
                let (read_half, mut writer) = stream.into_split();
                let mut reader = TokioBufReader::new(read_half);
                let line = match tokio::time::timeout(
                    Duration::from_secs(5),
                    read_bounded_line(&mut reader, MAX_HEADER_BYTES),
                )
                .await
                {
                    Ok(Ok(l)) => l,
                    Ok(Err(e)) => {
                        let _ = write_json_line(&mut writer, &Resp::err(e.clone())).await;
                        return Err(e);
                    }
                    Err(_) => return Err("v1 read timeout".into()),
                };
                let req_v1: ReqV1 = match serde_json::from_str(&line) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ =
                            write_json_line(&mut writer, &Resp::err(format!("bad json: {e}"))).await;
                        return Err(format!("bad v1 json: {e}"));
                    }
                };
                let (client_auth, req) = req_v1.into_parts();
                if !ct_eq_bytes(client_auth.as_bytes(), key) {
                    let _ = write_json_line(&mut writer, &Resp::err("unauthorized")).await;
                    return Err("v1 unauthorized".into());
                }
                if let Some(cnt) = v1_warn_counter {
                    cnt.fetch_add(1, Ordering::Relaxed);
                }
                eprintln!(
                    "tb520fu-clipd: warning: accepted legacy v1 plaintext-auth request from {peer_addr} (--accept-v1); upgrade peer to v2"
                );
                return Ok(AcceptedSession::V1Single {
                    req,
                    reader,
                    writer,
                });
            }
            Err(_) => {
                // No client bytes within 150ms -> v2 client waiting for `ServerHello`.
            }
        }
    }

    let (read_half, mut writer) = stream.into_split();
    let mut reader = TokioBufReader::new(read_half);
    server_handshake_v2(&mut reader, &mut writer, key, handshake_timeout).await?;
    Ok(AcceptedSession::V2 { reader, writer })
}

/// Authenticated v2 client TCP connection shared by all `main.rs` and `layout.rs` client paths.
pub struct AuthedConn {
    pub reader: TokioBufReader<OwnedReadHalf>,
    pub writer: OwnedWriteHalf,
}

impl AuthedConn {
    pub async fn connect(
        peer: SocketAddr,
        key: &[u8],
        connect_timeout: Duration,
    ) -> Result<Self, String> {
        Self::connect_with_handshake_timeout(peer, key, connect_timeout, HANDSHAKE_TIMEOUT).await
    }

    pub async fn connect_with_handshake_timeout(
        peer: SocketAddr,
        key: &[u8],
        connect_timeout: Duration,
        handshake_timeout: Duration,
    ) -> Result<Self, String> {
        let stream = tokio::time::timeout(connect_timeout, TokioTcpStream::connect(peer))
            .await
            .map_err(|_| format!("connect {peer}: timeout"))?
            .map_err(|e| format!("connect {peer}: {e}"))?;
        let (read_half, mut writer) = stream.into_split();
        let mut reader = TokioBufReader::new(read_half);
        client_handshake(&mut reader, &mut writer, key, handshake_timeout).await?;
        Ok(Self { reader, writer })
    }

    pub async fn send_req(&mut self, req: &Req) -> Result<(), String> {
        write_json_line(&mut self.writer, req).await
    }

    pub async fn read_resp(&mut self, timeout: Duration) -> Result<Resp, String> {
        let line = tokio::time::timeout(timeout, read_bounded_line(&mut self.reader, MAX_HEADER_BYTES))
            .await
            .map_err(|_| "response timeout".to_string())??;
        serde_json::from_str(&line).map_err(|e| format!("parse resp: {e}"))
    }

    pub async fn rpc(&mut self, req: &Req, timeout: Duration) -> Result<Resp, String> {
        self.send_req(req).await?;
        self.read_resp(timeout).await
    }

    pub async fn send_req_with_body(
        &mut self,
        req: &Req,
        body: &[u8],
        timeout: Duration,
    ) -> Result<Resp, String> {
        let mut hdr = serde_json::to_string(req).map_err(|e| format!("serialize req: {e}"))?;
        hdr.push('\n');
        tokio::time::timeout(timeout, async {
            self.writer
                .write_all(hdr.as_bytes())
                .await
                .map_err(|e| format!("write req header: {e}"))?;
            self.writer
                .write_all(body)
                .await
                .map_err(|e| format!("write req body: {e}"))?;
            self.writer
                .flush()
                .await
                .map_err(|e| format!("flush req: {e}"))
        })
        .await
        .map_err(|_| "write body timeout".to_string())??;
        self.read_resp(timeout).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_hex_32_rejects_empty_and_malformed() {
        assert!(decode_hex_32("").is_none());
        assert!(decode_hex_32("001122").is_none());
        // Uppercase rejected (canonical lowercase 64-char hex required)
        let upper = "A".repeat(64);
        assert!(decode_hex_32(&upper).is_none());
        // Non-hex rejected
        let non_hex = format!("{}zz", "0".repeat(62));
        assert!(decode_hex_32(&non_hex).is_none());
        // Too long (66 chars) rejected
        assert!(decode_hex_32(&"0".repeat(66)).is_none());

        let valid = "0123456789abcdef".repeat(4);
        let decoded = decode_hex_32(&valid).expect("valid 32B hex");
        assert_eq!(encode_hex(&decoded), valid);
    }

    #[test]
    fn c2s_and_s2c_domain_separation_and_wire_transcript() {
        // Synthetic fake key and deterministic nonces cross-checked with RFC 2104 HMAC-SHA256.
        let fake_key = b"0000000000000000-fake-key-for-doc";
        let server_nonce = decode_hex_32(
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
        )
        .unwrap();
        let client_nonce = decode_hex_32(
            "f0f1f2f3f4f5f6f7f8f9fafbfcfdfeffe0e1e2e3e4e5e6e7e8e9eaebecedeeef",
        )
        .unwrap();

        let c2s = compute_c2s_mac(fake_key, &server_nonce, &client_nonce);
        let s2c = compute_s2c_mac(fake_key, &server_nonce, &client_nonce);
        assert_ne!(c2s, s2c, "c2s and s2c MACs must be domain-separated");

        assert_eq!(
            encode_hex(&c2s),
            "5f547c1f61462437f88d77f2f154944291f2aed120e724cd60de24321013551b"
        );
        assert_eq!(
            encode_hex(&s2c),
            "9046158a69f6a24e219b07643f483064dc91c2078a35d4cc519595fa221ecbfa"
        );

        let hello_json = serde_json::to_string(&ServerHello {
            hello: HELLO_NAME.into(),
            v: PROTO_V2,
            nonce: encode_hex(&server_nonce),
        })
        .unwrap();
        let auth_json = serde_json::to_string(&ClientAuth {
            auth2: encode_hex(&c2s),
            nonce: encode_hex(&client_nonce),
        })
        .unwrap();
        let ok_json = serde_json::to_string(&ServerAuthResp::ok(encode_hex(&s2c))).unwrap();
        let err_json = serde_json::to_string(&ServerAuthResp::err("unauthorized")).unwrap();

        assert_eq!(
            hello_json,
            r#"{"hello":"tb520fu-clipd","v":2,"nonce":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"}"#
        );
        assert_eq!(
            auth_json,
            r#"{"auth2":"5f547c1f61462437f88d77f2f154944291f2aed120e724cd60de24321013551b","nonce":"f0f1f2f3f4f5f6f7f8f9fafbfcfdfeffe0e1e2e3e4e5e6e7e8e9eaebecedeeef"}"#
        );
        assert_eq!(
            ok_json,
            r#"{"ok":true,"proof":"9046158a69f6a24e219b07643f483064dc91c2078a35d4cc519595fa221ecbfa"}"#
        );
        assert_eq!(err_json, r#"{"ok":false,"err":"unauthorized"}"#);
    }
}

#[cfg(test)]
mod g32_auth_tests {
    use super::*;
    use tokio::io::BufReader;
    #[tokio::test]
    async fn bounded_line_handles_crlf_midline_eof_and_exact_cap() {
        let mut ok_crlf = BufReader::new(&b"hello\r\n"[..]);
        assert_eq!(read_bounded_line(&mut ok_crlf, 6).await.unwrap(), "hello");
        let mut ok_lf = BufReader::new(&b"hello\n"[..]);
        assert_eq!(read_bounded_line(&mut ok_lf, 5).await.unwrap(), "hello");
        let mut too_big = BufReader::new(&b"123456\n"[..]);
        assert_eq!(read_bounded_line(&mut too_big, 5).await.unwrap_err(), "header too large");
        let mut clean_eof = BufReader::new(&b""[..]);
        assert!(read_bounded_line_opt(&mut clean_eof, 16).await.unwrap().is_none());
        let mut mid_eof = BufReader::new(&b"partial-without-newline"[..]);
        assert_eq!(read_bounded_line_opt(&mut mid_eof, 64).await.unwrap_err(), "unexpected EOF");
    }
    #[tokio::test]
    async fn client_handshake_rejects_empty_key_and_bad_protocol_version() {
        let (mut r, mut w) = (BufReader::new(&b""[..]), Vec::new());
        assert_eq!(
            client_handshake(&mut r, &mut w, b"", Duration::from_millis(200)).await.unwrap_err(),
            "empty auth token"
        );
        let bad_hello = format!(
            "{}\n",
            serde_json::to_string(&ServerHello {
                hello: HELLO_NAME.into(),
                v: 99,
                nonce: "0".repeat(64),
            })
            .unwrap()
        );
        let mut r2 = BufReader::new(bad_hello.as_bytes());
        let mut w2 = Vec::new();
        let err = client_handshake(&mut r2, &mut w2, b"0123456789abcdef", Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(err.contains("unsupported server hello"), "got: {err}");
    }
    #[test]
    fn constant_time_eq_helpers_distinguish_length_and_bit_flips() {
        let a = [0x5au8; 32];
        let mut b = a;
        assert!(ct_eq_32(&a, &b));
        b[31] ^= 1;
        assert!(!ct_eq_32(&a, &b));
        assert!(ct_eq_bytes(b"same-secret", b"same-secret"));
        assert!(!ct_eq_bytes(b"same-secret", b"same-secret-2"));
    }
    #[tokio::test]
    async fn server_handshake_rejects_bad_utf8_and_missing_server_proof_caught_by_client() {
        let mut bad_utf8 = BufReader::new(&b"\xff\xfe\n"[..]);
        let mut out = Vec::new();
        assert!(server_handshake_v2(&mut bad_utf8, &mut out, b"0123456789abcdef", Duration::from_millis(200)).await.is_err());
        let s_nonce = [0x11u8; 32];
        let transcript = format!(
            "{}\n{}\n",
            serde_json::to_string(&ServerHello { hello: HELLO_NAME.into(), v: PROTO_V2, nonce: encode_hex(&s_nonce) }).unwrap(),
            r#"{"ok":true}"#
        );
        let mut cr = BufReader::new(transcript.as_bytes());
        let mut cw = Vec::new();
        let err = client_handshake(&mut cr, &mut cw, b"0123456789abcdef", Duration::from_millis(200)).await.unwrap_err();
        assert!(err.contains("missing server proof"), "got: {err}");
    }
}
