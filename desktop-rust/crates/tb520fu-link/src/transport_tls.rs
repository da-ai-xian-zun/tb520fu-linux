// SPDX-License-Identifier: MIT
//! Standard TLS 1.3 mTLS (`tokio-rustls` / `rustls` + `ring`) and RFC 8439 ChaCha20-Poly1305
//! transport security for `tb520fu-link`.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::digest::{digest, SHA256};
use ring::hkdf::{Salt, HKDF_SHA256, KeyType};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    ring as rustls_ring, verify_tls12_signature, verify_tls13_signature,
    WebPkiSupportedAlgorithms,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, DistinguishedName as RustlsDn,
    Error as TlsError, ServerConfig, ServerConnection, SignatureScheme, StreamOwned,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::{
    client::TlsStream as AsyncClientTls, server::TlsStream as AsyncServerTls, TlsAcceptor,
    TlsConnector,
};

pub const SECRET_LABEL: &str = "TB520FU Link v2 Cluster Secret";
pub const SECRET_ACCOUNT: &str = "tb520fu-link.cluster-v2-secret";
pub const BEACON_MAX_SKEW_MS: u64 = 30_000;
const TLS_EXPORTER_LABEL: &[u8] = b"EXPORTER-tb520fu-link-v2-mtls";

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let d = digest(&SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Load the cluster shared credential via `tb520fu_sys::secret_store` (`gnome-keyring` Secret
/// Service + UID-verified `0700`/`0600` `O_NOFOLLOW` vault; migrates `0600` legacy `link.token`, `V2`).
pub fn load_or_init_cluster_secret(config_dir: &Path) -> Result<String, String> {
    if let Ok(Some(sec_bytes)) = tb520fu_sys::secret_store::load_secret(SECRET_ACCOUNT) {
        if let Ok(sec) = String::from_utf8(sec_bytes) {
            let t = sec.trim().to_string();
            if t.len() >= 16 {
                return Ok(t);
            }
        }
    }
    let legacy = config_dir.join("link.token");
    if let Ok(raw_bytes) = tb520fu_sys::secret_store::read_hardened_secret_file(&legacy) {
        if let Ok(raw) = String::from_utf8(raw_bytes) {
            let t = raw.trim().to_string();
            if t.len() >= 16 {
                let _ = tb520fu_sys::secret_store::store_secret(
                    SECRET_ACCOUNT,
                    SECRET_LABEL,
                    t.as_bytes(),
                );
                return Ok(t);
            }
        }
    }
    let mut rnd = [0u8; 32];
    SystemRandom::new()
        .fill(&mut rnd)
        .map_err(|_| "SystemRandom failure".to_string())?;
    let generated = hex_encode(&rnd);
    tb520fu_sys::secret_store::store_secret(SECRET_ACCOUNT, SECRET_LABEL, generated.as_bytes())?;
    Ok(generated)
}

struct Key32;
impl KeyType for Key32 {
    fn len(&self) -> usize {
        32
    }
}

fn hkdf_derive_32(secret: &[u8], info: &[u8]) -> [u8; 32] {
    let salt = Salt::new(HKDF_SHA256, b"tb520fu-link-v2-hkdf-salt");
    let prk = salt.extract(secret);
    let info_arr = [info];
    let okm = prk.expand(&info_arr, Key32).expect("HKDF expand 32B");
    let mut out = [0u8; 32];
    okm.fill(&mut out).expect("HKDF fill 32B");
    out
}

/// Strict RFC 5280 ASN.1 DER verifier via `yasna` + `rustls-webpki`: enforces valid X.509v3
/// grammar, single Subject `CommonName`, and `notBefore <= now <= notAfter`.
fn verify_x509_single_cn_and_time(cert_der: &[u8], now: UnixTime) -> Result<String, TlsError> {
    let ee = CertificateDer::from(cert_der);
    let _ = webpki::EndEntityCert::try_from(&ee)
        .map_err(|_| TlsError::General("invalid X.509 end-entity DER".into()))?;

    let cn_oid = yasna::models::ObjectIdentifier::from_slice(&[2, 5, 4, 3]);
    let (cn_opt, nb, na) = yasna::parse_der(cert_der, |reader| {
        reader.read_sequence(|cert_r| {
            let res = cert_r.next().read_sequence(|tbs_r| {
                let _ = tbs_r.read_optional(|r| {
                    r.read_tagged(yasna::Tag::context(0), |vr| vr.read_i64())
                })?;
                let _ = tbs_r.next().read_der()?;
                let _ = tbs_r.next().read_der()?;
                let _ = tbs_r.next().read_der()?;
                let (nb, na) = tbs_r.next().read_sequence(|val_r| {
                    let read_t = |r: yasna::BERReader<'_, '_>| -> Result<i64, yasna::ASN1Error> {
                        let tag = r.lookahead_tag()?;
                        if tag == yasna::tags::TAG_UTCTIME {
                            Ok(r.read_utctime()?.datetime().unix_timestamp())
                        } else if tag == yasna::tags::TAG_GENERALIZEDTIME {
                            Ok(r.read_generalized_time()?.datetime().unix_timestamp())
                        } else {
                            Err(yasna::ASN1Error::new(yasna::ASN1ErrorKind::Invalid))
                        }
                    };
                    Ok((read_t(val_r.next())?, read_t(val_r.next())?))
                })?;
                let mut cn: Option<String> = None;
                let mut dup = false;
                tbs_r.next().read_sequence_of(|rdn_r| {
                    rdn_r.read_set_of(|atv_r| {
                        atv_r.read_sequence(|seq_r| {
                            let oid = seq_r.next().read_oid()?;
                            let raw_v = seq_r.next().read_der()?;
                            if oid == cn_oid {
                                let s = yasna::parse_der(&raw_v, |vr| {
                                    let t = vr.lookahead_tag()?;
                                    if t == yasna::tags::TAG_UTF8STRING {
                                        vr.read_utf8string()
                                    } else if t == yasna::tags::TAG_PRINTABLESTRING {
                                        vr.read_printable_string()
                                    } else {
                                        vr.read_ia5_string()
                                    }
                                })?;
                                if cn.is_some() {
                                    dup = true;
                                } else {
                                    cn = Some(s);
                                }
                            }
                            Ok(())
                        })
                    })
                })?;
                let _ = tbs_r.next().read_der()?;
                let _ = tbs_r.read_optional(|r| {
                    r.read_tagged_implicit(yasna::Tag::context(1), |vr| vr.read_bitvec_bytes())
                })?;
                let _ = tbs_r.read_optional(|r| {
                    r.read_tagged_implicit(yasna::Tag::context(2), |vr| vr.read_bitvec_bytes())
                })?;
                let _ = tbs_r.read_optional(|r| {
                    r.read_tagged(yasna::Tag::context(3), |vr| vr.read_der())
                })?;
                if dup {
                    return Err(yasna::ASN1Error::new(yasna::ASN1ErrorKind::Invalid));
                }
                Ok((cn, nb, na))
            })?;
            let _ = cert_r.next().read_der()?;
            let _ = cert_r.next().read_der()?;
            Ok(res)
        })
    })
    .map_err(|_| TlsError::General("ASN.1 DER parse or duplicate CN error".into()))?;

    let now_i64 = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
    if now_i64.saturating_add(300) < nb || now_i64.saturating_sub(300) > na {
        return Err(TlsError::General("peer TLS 1.3 cert expired or not yet valid".into()));
    }
    cn_opt
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .ok_or_else(|| TlsError::General("missing peer Subject CN".into()))
}

#[derive(Debug)]
struct MeshMtlsVerifier {
    captured_cn: Arc<Mutex<Option<String>>>,
    roots: [RustlsDn; 0],
}

fn ring_algs() -> WebPkiSupportedAlgorithms {
    rustls_ring::default_provider().signature_verification_algorithms
}

impl ServerCertVerifier for MeshMtlsVerifier {
    fn verify_server_cert(
        &self,
        end: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let cn = verify_x509_single_cn_and_time(end.as_ref(), now)?;
        if let Ok(mut g) = self.captured_cn.lock() {
            *g = Some(cn);
        }
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(m, c, d, &ring_algs())
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(m, c, d, &ring_algs())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ring_algs().supported_schemes()
    }
}

impl ClientCertVerifier for MeshMtlsVerifier {
    fn root_hint_subjects(&self) -> &[RustlsDn] {
        &self.roots
    }
    fn verify_client_cert(
        &self,
        end: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        let cn = verify_x509_single_cn_and_time(end.as_ref(), now)?;
        if let Ok(mut g) = self.captured_cn.lock() {
            *g = Some(cn);
        }
        Ok(ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(m, c, d, &ring_algs())
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(m, c, d, &ring_algs())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ring_algs().supported_schemes()
    }
}

/// Unified async TLS 1.3 stream supporting `tokio::io::split` cleanly for both inbound & outbound peers.
pub enum AsyncMeshTlsStream {
    Client(AsyncClientTls<TcpStream>),
    Server(AsyncServerTls<TcpStream>),
}

impl AsyncMeshTlsStream {
    pub fn export_binding(&self, out: &mut [u8; 32]) -> Result<(), String> {
        match self {
            Self::Client(s) => s
                .get_ref()
                .1
                .export_keying_material(out, TLS_EXPORTER_LABEL, None)
                .map(|_| ())
                .map_err(|e| format!("TLS 1.3 exporter: {e}")),
            Self::Server(s) => s
                .get_ref()
                .1
                .export_keying_material(out, TLS_EXPORTER_LABEL, None)
                .map(|_| ())
                .map_err(|e| format!("TLS 1.3 exporter: {e}")),
        }
    }
}

impl AsyncRead for AsyncMeshTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Client(s) => Pin::new(s).poll_read(cx, buf),
            Self::Server(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for AsyncMeshTlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Client(s) => Pin::new(s).poll_write(cx, buf),
            Self::Server(s) => Pin::new(s).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Client(s) => Pin::new(s).poll_flush(cx),
            Self::Server(s) => Pin::new(s).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Client(s) => Pin::new(s).poll_shutdown(cx),
            Self::Server(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Blocking TLS 1.3 stream used by high-throughput `T5DP` Soft DP-in threads.
pub enum BlockingT5dpTlsStream {
    Client(StreamOwned<ClientConnection, std::net::TcpStream>),
    Server(StreamOwned<ServerConnection, std::net::TcpStream>),
}

impl Read for BlockingT5dpTlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Client(s) => s.read(buf),
            Self::Server(s) => s.read(buf),
        }
    }
}

impl Write for BlockingT5dpTlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Client(s) => s.write(buf),
            Self::Server(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Client(s) => s.flush(),
            Self::Server(s) => s.flush(),
        }
    }
}

/// Maximum plaintext chunk per T5DP AEAD wire record (4 MiB).
pub const MAX_T5DP_AEAD_RECORD_PLAIN: usize = 4 * 1024 * 1024;
const T5DP_C2S_EXPORTER_LABEL: &[u8] = b"EXPORTER-tb520fu-t5dp-c2s-aead-v2";
const T5DP_S2C_EXPORTER_LABEL: &[u8] = b"EXPORTER-tb520fu-t5dp-s2c-aead-v2";

/// Lock-free directional RFC 8439 ChaCha20-Poly1305 record reader derived from a TLS 1.3 mTLS
/// exporter session, allowing concurrent full-duplex reads and writes on `T5DP`.
pub struct T5dpAeadReader {
    sock: std::net::TcpStream,
    key: LessSafeKey,
    dir_byte: u8,
    seq: u64,
    plain_buf: Vec<u8>,
    pos: usize,
    idle_timeout: Option<Duration>,
}

impl T5dpAeadReader {
    fn new(sock: std::net::TcpStream, raw_key: &[u8; 32], dir_byte: u8, idle_timeout: Option<Duration>) -> Self {
        let _ = sock.set_read_timeout(idle_timeout);
        let key = LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, raw_key).expect("T5DP ChaCha20-Poly1305 reader key"),
        );
        Self {
            sock,
            key,
            dir_byte,
            seq: 0,
            plain_buf: Vec::new(),
            pos: 0,
            idle_timeout,
        }
    }

    pub fn set_read_timeout(&mut self, dur: Option<Duration>) -> io::Result<()> {
        self.idle_timeout = dur;
        self.sock.set_read_timeout(dur)
    }

    pub fn try_clone_socket(&self) -> io::Result<std::net::TcpStream> {
        self.sock.try_clone()
    }

    pub fn shutdown(&self, how: std::net::Shutdown) -> io::Result<()> {
        self.sock.shutdown(how)
    }

    fn fill_next_record(&mut self) -> io::Result<bool> {
        let mut hdr = [0u8; 4];
        // Wait for the first record header byte under `idle_timeout` so periodic 250ms polls
        // return `WouldBlock`/`TimedOut` cleanly on a record boundary without tearing framing.
        match self.sock.read(&mut hdr[0..1]) {
            Ok(0) => return Ok(false),
            Ok(_) => {}
            Err(e) => return Err(e),
        }
        if self.idle_timeout.is_some_and(|d| d < Duration::from_secs(3)) {
            let _ = self.sock.set_read_timeout(Some(Duration::from_secs(4)));
        }
        let body_res = (|| -> io::Result<()> {
            self.sock.read_exact(&mut hdr[1..4])?;
            let plain_len = u32::from_be_bytes(hdr) as usize;
            if plain_len == 0 || plain_len > MAX_T5DP_AEAD_RECORD_PLAIN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid T5DP AEAD record length",
                ));
            }
            let wire_len = plain_len + 16;
            self.plain_buf.resize(wire_len, 0);
            self.sock.read_exact(&mut self.plain_buf)?;

            let seq = self.seq;
            self.seq = self
                .seq
                .checked_add(1)
                .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "T5DP AEAD seq exhausted"))?;

            let mut nonce = [0u8; 12];
            nonce[0] = self.dir_byte;
            nonce[4..12].copy_from_slice(&seq.to_be_bytes());

            let mut aad = [0u8; 16];
            aad[0] = self.dir_byte;
            aad[4..12].copy_from_slice(&seq.to_be_bytes());
            aad[12..16].copy_from_slice(&hdr);

            let plain = self
                .key
                .open_in_place(
                    Nonce::assume_unique_for_key(nonce),
                    Aad::from(&aad),
                    &mut self.plain_buf,
                )
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "T5DP ChaCha20-Poly1305 auth failed")
                })?;
            let plen = plain.len();
            self.plain_buf.truncate(plen);
            self.pos = 0;
            Ok(())
        })();
        let _ = self.sock.set_read_timeout(self.idle_timeout);
        body_res?;
        Ok(true)
    }
}

impl Read for T5dpAeadReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.pos >= self.plain_buf.len() && !self.fill_next_record()? {
            return Ok(0);
        }
        let avail = self.plain_buf.len() - self.pos;
        let n = avail.min(out.len());
        out[..n].copy_from_slice(&self.plain_buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Lock-free directional RFC 8439 ChaCha20-Poly1305 record writer derived from a TLS 1.3 mTLS
/// exporter session.
pub struct T5dpAeadWriter {
    sock: std::net::TcpStream,
    key: LessSafeKey,
    dir_byte: u8,
    seq: u64,
    wire_buf: Vec<u8>,
}

impl T5dpAeadWriter {
    fn new(sock: std::net::TcpStream, raw_key: &[u8; 32], dir_byte: u8) -> Self {
        let _ = sock.set_write_timeout(Some(Duration::from_secs(3)));
        let key = LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, raw_key).expect("T5DP ChaCha20-Poly1305 writer key"),
        );
        Self {
            sock,
            key,
            dir_byte,
            seq: 0,
            wire_buf: Vec::with_capacity(65536),
        }
    }

    pub fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        self.sock.set_write_timeout(dur)
    }

    pub fn try_clone_socket(&self) -> io::Result<std::net::TcpStream> {
        self.sock.try_clone()
    }

    pub fn shutdown(&self, how: std::net::Shutdown) -> io::Result<()> {
        self.sock.shutdown(how)
    }

    fn write_record_chunk(&mut self, chunk: &[u8]) -> io::Result<()> {
        let seq = self.seq;
        self.seq = self
            .seq
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "T5DP AEAD seq exhausted"))?;

        let hdr = (chunk.len() as u32).to_be_bytes();
        let mut nonce = [0u8; 12];
        nonce[0] = self.dir_byte;
        nonce[4..12].copy_from_slice(&seq.to_be_bytes());

        let mut aad = [0u8; 16];
        aad[0] = self.dir_byte;
        aad[4..12].copy_from_slice(&seq.to_be_bytes());
        aad[12..16].copy_from_slice(&hdr);

        self.wire_buf.clear();
        self.wire_buf.reserve(4 + chunk.len() + 16);
        self.wire_buf.extend_from_slice(&hdr);
        self.wire_buf.extend_from_slice(chunk);
        let tag = self
            .key
            .seal_in_place_separate_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(&aad),
                &mut self.wire_buf[4..],
            )
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "T5DP AEAD seal failed"))?;
        self.wire_buf.extend_from_slice(tag.as_ref());
        self.sock.write_all(&self.wire_buf)
    }
}

impl Write for T5dpAeadWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        for chunk in buf.chunks(MAX_T5DP_AEAD_RECORD_PLAIN) {
            self.write_record_chunk(chunk)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sock.flush()
    }
}

/// 64-packet sliding-window anti-replay tracker per `(src_short, channel)`.
#[derive(Debug, Default)]
pub struct UdpReplayGuard {
    windows: HashMap<(u32, u8), (u64, u64)>, // (max_seq, bitmap64)
}

impl UdpReplayGuard {
    pub fn accept(&mut self, src_short: u32, chan: u8, seq: u64) -> bool {
        if seq == 0 {
            return false;
        }
        let entry = self.windows.entry((src_short, chan)).or_insert((0, 0));
        let (max_seq, mask) = *entry;
        if max_seq == 0 {
            *entry = (seq, 1);
            return true;
        }
        if seq > max_seq {
            let shift = seq - max_seq;
            let new_mask = if shift >= 64 { 1 } else { (mask << shift) | 1 };
            *entry = (seq, new_mask);
            true
        } else {
            let diff = max_seq - seq;
            if diff >= 64 {
                return false;
            }
            let bit = 1u64 << diff;
            if (mask & bit) != 0 {
                return false;
            }
            entry.1 |= bit;
            true
        }
    }
}

/// Discovery beacon freshness & source-IP anti-replay guard.
#[derive(Debug, Default)]
pub struct BeaconReplayGuard {
    last_seen_ts: HashMap<(String, IpAddr), u64>,
}

impl BeaconReplayGuard {
    pub fn accept(&mut self, node_id: &str, src_ip: IpAddr, ts_ms: u64, now_ms: u64) -> bool {
        if ts_ms.abs_diff(now_ms) > BEACON_MAX_SKEW_MS {
            return false;
        }
        if self.last_seen_ts.len() > 256 {
            self.last_seen_ts.clear();
        }
        let key = (node_id.to_string(), src_ip);
        if let Some(&prev) = self.last_seen_ts.get(&key) {
            if ts_ms < prev {
                return false;
            }
        }
        self.last_seen_ts.insert(key, ts_ms);
        true
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct EncryptedTlsHello {
    node_id: String,
    short_id: u32,
    display_name: String,
    udp_port: u16,
    exporter_proof_hex: String,
}

/// Cluster cryptographic context derived via HKDF-SHA256 + ECDSA-P256 TLS 1.3 (`ring` + `rustls`).
pub struct ClusterCrypto {
    udp_aead: LessSafeKey,
    beacon_aead: LessSafeKey,
    exporter_key: hmac::Key,
    cert_der: CertificateDer<'static>,
    key_der_bytes: Vec<u8>,
}

impl ClusterCrypto {
    pub fn new(secret: &[u8], local_node_id: &str) -> Self {
        let udp_raw = hkdf_derive_32(secret, b"tb520fu-v2-udp-chacha20poly1305");
        let beacon_raw = hkdf_derive_32(secret, b"tb520fu-v2-beacon-chacha20poly1305");
        let exp_raw = hkdf_derive_32(secret, b"tb520fu-v2-tls13-exporter-bind");

        let udp_aead = LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, &udp_raw).expect("ChaCha20-Poly1305 key"),
        );
        let beacon_aead = LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, &beacon_raw).expect("ChaCha20-Poly1305 key"),
        );
        let exporter_key = hmac::Key::new(hmac::HMAC_SHA256, &exp_raw);

        let cn = if local_node_id.is_empty() {
            "tb520fu-node"
        } else {
            local_node_id
        };
        let kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("ECDSA-P256 keygen");
        let mut params = CertificateParams::new(Vec::new()).expect("rcgen params");
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, cn);
        params.distinguished_name = dn;
        let cert = params.self_signed(&kp).expect("rcgen self-signed");

        Self {
            udp_aead,
            beacon_aead,
            exporter_key,
            cert_der: cert.der().clone(),
            key_der_bytes: kp.serialize_der(),
        }
    }

    fn private_key(&self) -> Result<PrivateKeyDer<'static>, String> {
        PrivateKeyDer::try_from(self.key_der_bytes.clone()).map_err(|e| e.to_string())
    }

    fn build_tls13_server_cfg(&self) -> Result<(Arc<ServerConfig>, Arc<Mutex<Option<String>>>), String> {
        let cap = Arc::new(Mutex::new(None));
        let verifier = Arc::new(MeshMtlsVerifier {
            captured_cn: cap.clone(),
            roots: [],
        });
        let provider = Arc::new(rustls_ring::default_provider());
        let mut cfg = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| e.to_string())?
            .with_client_cert_verifier(verifier)
            .with_single_cert(vec![self.cert_der.clone()], self.private_key()?)
            .map_err(|e| e.to_string())?;
        // Disable post-handshake TLS 1.3 NewSessionTicket messages so full-duplex `T5DP`
        // exporter record upgrade has deterministic zero-residue byte framing on the raw socket.
        cfg.send_tls13_tickets = 0;
        Ok((Arc::new(cfg), cap))
    }

    fn build_tls13_client_cfg(&self) -> Result<(Arc<ClientConfig>, Arc<Mutex<Option<String>>>), String> {
        let cap = Arc::new(Mutex::new(None));
        let verifier = Arc::new(MeshMtlsVerifier {
            captured_cn: cap.clone(),
            roots: [],
        });
        let provider = Arc::new(rustls_ring::default_provider());
        let cfg = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_auth_cert(vec![self.cert_der.clone()], self.private_key()?)
            .map_err(|e| e.to_string())?;
        Ok((Arc::new(cfg), cap))
    }

    fn exporter_proof(&self, ek: &[u8; 32], role: &[u8], node_id: &str) -> String {
        let mut msg = Vec::with_capacity(64 + node_id.len());
        msg.extend_from_slice(ek);
        msg.extend_from_slice(b"|");
        msg.extend_from_slice(role);
        msg.extend_from_slice(b"|");
        msg.extend_from_slice(node_id.as_bytes());
        hex_encode(hmac::sign(&self.exporter_key, &msg).as_ref())
    }

    fn verify_exporter_proof(&self, ek: &[u8; 32], role: &[u8], node_id: &str, hex_sig: &str) -> bool {
        if hex_sig.len() != 64 {
            return false;
        }
        let mut sig = [0u8; 32];
        for i in 0..32 {
            let Ok(b) = u8::from_str_radix(&hex_sig[i * 2..i * 2 + 2], 16) else {
                return false;
            };
            sig[i] = b;
        }
        let mut msg = Vec::with_capacity(64 + node_id.len());
        msg.extend_from_slice(ek);
        msg.extend_from_slice(b"|");
        msg.extend_from_slice(role);
        msg.extend_from_slice(b"|");
        msg.extend_from_slice(node_id.as_bytes());
        hmac::verify(&self.exporter_key, &msg, &sig).is_ok()
    }

    /// Upgrade a raw TCP connection to TLS 1.3 mTLS and exchange exporter-bound node identity.
    pub async fn upgrade_mesh_tls13(
        &self,
        tcp: TcpStream,
        outbound: bool,
        local_id: &str,
        local_short: u32,
        local_name: &str,
        local_udp_port: u16,
    ) -> Result<(AsyncMeshTlsStream, (String, u32, String), u16), String> {
        let _ = tcp.set_nodelay(true);
        let (mut tls_stream, cert_cn) = if outbound {
            let (cfg, cap) = self.build_tls13_client_cfg()?;
            let sn = ServerName::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST).into());
            let s = tokio::time::timeout(
                Duration::from_secs(3),
                TlsConnector::from(cfg).connect(sn, tcp),
            )
            .await
            .map_err(|_| "TLS 1.3 client handshake timeout".to_string())?
            .map_err(|e| format!("TLS 1.3 client connect: {e}"))?;
            let cn = cap
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .ok_or_else(|| "missing server TLS 1.3 cert CN".to_string())?;
            (AsyncMeshTlsStream::Client(s), cn)
        } else {
            let (cfg, cap) = self.build_tls13_server_cfg()?;
            let s = tokio::time::timeout(
                Duration::from_secs(3),
                TlsAcceptor::from(cfg).accept(tcp),
            )
            .await
            .map_err(|_| "TLS 1.3 server handshake timeout".to_string())?
            .map_err(|e| format!("TLS 1.3 server accept: {e}"))?;
            let cn = cap
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .ok_or_else(|| "missing client TLS 1.3 cert CN".to_string())?;
            (AsyncMeshTlsStream::Server(s), cn)
        };

        let mut ek = [0u8; 32];
        tls_stream.export_binding(&mut ek)?;
        let (my_role, peer_role): (&[u8], &[u8]) = if outbound {
            (b"client", b"server")
        } else {
            (b"server", b"client")
        };
        let hello = EncryptedTlsHello {
            node_id: local_id.to_string(),
            short_id: local_short,
            display_name: local_name.to_string(),
            udp_port: local_udp_port,
            exporter_proof_hex: self.exporter_proof(&ek, my_role, local_id),
        };
        let body = serde_json::to_vec(&hello).map_err(|e| e.to_string())?;
        let mut frame = Vec::with_capacity(4 + body.len());
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        tokio::time::timeout(Duration::from_secs(3), tls_stream.write_all(&frame))
            .await
            .map_err(|_| "TLS 1.3 hello write timeout".to_string())?
            .map_err(|e| format!("TLS 1.3 hello write: {e}"))?;
        let _ = tls_stream.flush().await;

        let mut len_b = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(3), tls_stream.read_exact(&mut len_b))
            .await
            .map_err(|_| "TLS 1.3 hello read len timeout".to_string())?
            .map_err(|e| format!("TLS 1.3 hello read len: {e}"))?;
        let plen = u32::from_be_bytes(len_b) as usize;
        if plen == 0 || plen > 4096 {
            return Err(format!("invalid TLS 1.3 hello length {plen}"));
        }
        let mut pbuf = vec![0u8; plen];
        tokio::time::timeout(Duration::from_secs(3), tls_stream.read_exact(&mut pbuf))
            .await
            .map_err(|_| "TLS 1.3 hello read body timeout".to_string())?
            .map_err(|e| format!("TLS 1.3 hello read body: {e}"))?;
        let peer: EncryptedTlsHello =
            serde_json::from_slice(&pbuf).map_err(|e| format!("TLS 1.3 hello decode: {e}"))?;

        if peer.node_id.is_empty() || peer.node_id == local_id || peer.node_id != cert_cn {
            return Err("peer TLS 1.3 certificate CN mismatch or self-connection".into());
        }
        if !self.verify_exporter_proof(&ek, peer_role, &peer.node_id, &peer.exporter_proof_hex) {
            return Err("TLS 1.3 exporter channel-binding verification failed".into());
        }

        Ok((
            tls_stream,
            (peer.node_id, peer.short_id, peer.display_name),
            peer.udp_port,
        ))
    }

    /// Upgrade a blocking `T5DP` TCP stream to TLS 1.3 mTLS as client.
    pub fn upgrade_t5dp_client(
        &self,
        mut stream: std::net::TcpStream,
        magic: &[u8; 4],
        ver: u8,
        width: u16,
        height: u16,
        fps: u16,
    ) -> Result<BlockingT5dpTlsStream, String> {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(4)));
        stream
            .write_all(magic)
            .map_err(|e| format!("T5DP preface write: {e}"))?;

        let (cfg, _cap) = self.build_tls13_client_cfg()?;
        let sn = ServerName::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST).into());
        let conn = ClientConnection::new(cfg, sn).map_err(|e| format!("T5DP TLS init: {e}"))?;
        let mut tls = StreamOwned::new(conn, stream);

        // Force handshake completion before reading exporter material
        tls.flush().map_err(|e| format!("T5DP TLS flush: {e}"))?;
        let mut hdr = [0u8; 7];
        hdr[0] = ver;
        hdr[1..3].copy_from_slice(&width.to_be_bytes());
        hdr[3..5].copy_from_slice(&height.to_be_bytes());
        hdr[5..7].copy_from_slice(&fps.to_be_bytes());
        tls.write_all(&hdr)
            .map_err(|e| format!("T5DP TLS geom write: {e}"))?;

        let mut ek = [0u8; 32];
        tls.conn
            .export_keying_material(&mut ek, TLS_EXPORTER_LABEL, None)
            .map_err(|e| format!("T5DP exporter: {e}"))?;
        let c_proof = self.exporter_proof(&ek, b"t5dp-client", "t5dp");
        tls.write_all(c_proof.as_bytes())
            .map_err(|e| format!("T5DP client proof write: {e}"))?;
        tls.flush().map_err(|e| format!("T5DP client flush: {e}"))?;

        let mut s_proof = [0u8; 64];
        tls.read_exact(&mut s_proof)
            .map_err(|e| format!("T5DP server proof read: {e}"))?;
        let s_hex = std::str::from_utf8(&s_proof).map_err(|_| "invalid T5DP proof utf8")?;
        if !self.verify_exporter_proof(&ek, b"t5dp-server", "t5dp", s_hex) {
            return Err("T5DP server TLS 1.3 exporter proof mismatch".into());
        }
        let _ = tls.sock.set_read_timeout(Some(Duration::from_millis(250)));
        let _ = tls.sock.set_write_timeout(Some(Duration::from_secs(3)));
        Ok(BlockingT5dpTlsStream::Client(tls))
    }

    /// Upgrade a blocking `T5DP` TCP stream to TLS 1.3 mTLS as client and split into lock-free
    /// directional ChaCha20-Poly1305 record halves.
    pub fn upgrade_t5dp_duplex_client(
        &self,
        stream: std::net::TcpStream,
        magic: &[u8; 4],
        ver: u8,
        width: u16,
        height: u16,
        fps: u16,
    ) -> Result<(T5dpAeadReader, T5dpAeadWriter), String> {
        let BlockingT5dpTlsStream::Client(tls) =
            self.upgrade_t5dp_client(stream, magic, ver, width, height, fps)?
        else {
            unreachable!()
        };
        let mut c2s = [0u8; 32];
        let mut s2c = [0u8; 32];
        tls.conn
            .export_keying_material(&mut c2s, T5DP_C2S_EXPORTER_LABEL, None)
            .map_err(|e| format!("T5DP c2s exporter: {e}"))?;
        tls.conn
            .export_keying_material(&mut s2c, T5DP_S2C_EXPORTER_LABEL, None)
            .map_err(|e| format!("T5DP s2c exporter: {e}"))?;
        let (_, raw_sock) = tls.into_parts();
        let rd_sock = raw_sock
            .try_clone()
            .map_err(|e| format!("T5DP clone socket: {e}"))?;
        Ok((
            T5dpAeadReader::new(rd_sock, &s2c, 0x02, Some(Duration::from_millis(250))),
            T5dpAeadWriter::new(raw_sock, &c2s, 0x01),
        ))
    }

    /// Upgrade a blocking `T5DP` TCP stream to TLS 1.3 mTLS as server.
    pub fn upgrade_t5dp_server(
        &self,
        mut stream: std::net::TcpStream,
        expected_magic: &[u8; 4],
        expected_ver: u8,
    ) -> Result<(BlockingT5dpTlsStream, (u16, u16, u16)), String> {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(4)));
        let mut magic = [0u8; 4];
        stream
            .read_exact(&mut magic)
            .map_err(|e| format!("T5DP preface read: {e}"))?;
        if &magic != expected_magic {
            return Err("invalid T5DP preface".into());
        }

        let (cfg, _cap) = self.build_tls13_server_cfg()?;
        let conn = ServerConnection::new(cfg).map_err(|e| format!("T5DP server TLS init: {e}"))?;
        let mut tls = StreamOwned::new(conn, stream);

        let mut hdr = [0u8; 7];
        tls.read_exact(&mut hdr)
            .map_err(|e| format!("T5DP TLS geom read: {e}"))?;
        if hdr[0] != expected_ver {
            return Err("unsupported T5DP protocol version".into());
        }
        let w = u16::from_be_bytes([hdr[1], hdr[2]]);
        let h = u16::from_be_bytes([hdr[3], hdr[4]]);
        let fps = u16::from_be_bytes([hdr[5], hdr[6]]);

        let mut c_proof = [0u8; 64];
        tls.read_exact(&mut c_proof)
            .map_err(|e| format!("T5DP client proof read: {e}"))?;
        let c_hex = std::str::from_utf8(&c_proof).map_err(|_| "invalid T5DP client proof")?;

        let mut ek = [0u8; 32];
        tls.conn
            .export_keying_material(&mut ek, TLS_EXPORTER_LABEL, None)
            .map_err(|e| format!("T5DP server exporter: {e}"))?;
        if !self.verify_exporter_proof(&ek, b"t5dp-client", "t5dp", c_hex) {
            return Err("T5DP client TLS 1.3 exporter proof mismatch".into());
        }
        let s_proof = self.exporter_proof(&ek, b"t5dp-server", "t5dp");
        tls.write_all(s_proof.as_bytes())
            .map_err(|e| format!("T5DP server proof write: {e}"))?;
        tls.flush().map_err(|e| format!("T5DP server flush: {e}"))?;

        let _ = tls.sock.set_read_timeout(Some(Duration::from_secs(4)));
        let _ = tls.sock.set_write_timeout(Some(Duration::from_secs(3)));
        Ok((BlockingT5dpTlsStream::Server(tls), (w, h, fps)))
    }

    /// Upgrade a blocking `T5DP` TCP stream to TLS 1.3 mTLS as server and split into lock-free
    /// directional ChaCha20-Poly1305 record halves.
    pub fn upgrade_t5dp_duplex_server(
        &self,
        stream: std::net::TcpStream,
        expected_magic: &[u8; 4],
        expected_ver: u8,
    ) -> Result<((T5dpAeadReader, T5dpAeadWriter), (u16, u16, u16)), String> {
        let (BlockingT5dpTlsStream::Server(tls), geom) =
            self.upgrade_t5dp_server(stream, expected_magic, expected_ver)?
        else {
            unreachable!()
        };
        let mut c2s = [0u8; 32];
        let mut s2c = [0u8; 32];
        tls.conn
            .export_keying_material(&mut c2s, T5DP_C2S_EXPORTER_LABEL, None)
            .map_err(|e| format!("T5DP c2s exporter: {e}"))?;
        tls.conn
            .export_keying_material(&mut s2c, T5DP_S2C_EXPORTER_LABEL, None)
            .map_err(|e| format!("T5DP s2c exporter: {e}"))?;
        let (_, raw_sock) = tls.into_parts();
        let rd_sock = raw_sock
            .try_clone()
            .map_err(|e| format!("T5DP clone socket: {e}"))?;
        Ok((
            (
                T5dpAeadReader::new(rd_sock, &c2s, 0x01, Some(Duration::from_secs(4))),
                T5dpAeadWriter::new(raw_sock, &s2c, 0x02),
            ),
            geom,
        ))
    }

    /// Seal a fastpath UDP frame using RFC 8439 ChaCha20-Poly1305 (full 16-byte Poly1305 tag, `V2`).
    /// Wire layout (20B header + encrypted payload + 16B tag):
    /// `magic(2) | ttl(1) | chan(1) | seq64(8) | src_short(4) | dst_short(4) | ciphertext+tag16`
    pub fn seal_udp_frame(
        &self,
        magic: [u8; 2],
        ttl: u8,
        chan: u8,
        seq64: u64,
        src_short: u32,
        dst_short: u32,
        payload: &[u8],
        out: &mut Vec<u8>,
    ) {
        out.clear();
        out.reserve(20 + payload.len() + 16);
        let mut hdr = [0u8; 20];
        hdr[0..2].copy_from_slice(&magic);
        hdr[2] = ttl;
        hdr[3] = chan;
        hdr[4..12].copy_from_slice(&seq64.to_be_bytes());
        hdr[12..16].copy_from_slice(&src_short.to_be_bytes());
        hdr[16..20].copy_from_slice(&dst_short.to_be_bytes());

        // AAD zeros `ttl` so intermediate multi-hop routers can decrement `ttl` without re-encrypting.
        let mut aad_hdr = hdr;
        aad_hdr[2] = 0;

        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[0..3].copy_from_slice(&src_short.to_be_bytes()[1..4]);
        nonce_bytes[3] = chan;
        nonce_bytes[4..12].copy_from_slice(&seq64.to_be_bytes());

        out.extend_from_slice(&hdr);
        out.extend_from_slice(payload);
        let body_start = 20;
        let tag = self
            .udp_aead
            .seal_in_place_separate_tag(
                Nonce::assume_unique_for_key(nonce_bytes),
                Aad::from(&aad_hdr),
                &mut out[body_start..],
            )
            .expect("ChaCha20-Poly1305 seal");
        out.extend_from_slice(tag.as_ref());
    }

    /// Open & verify a ChaCha20-Poly1305 fastpath UDP frame.
    pub fn open_udp_frame(
        &self,
        magic: [u8; 2],
        datagram: &[u8],
    ) -> Option<(u8, u8, u64, u32, u32, Vec<u8>)> {
        if datagram.len() < 20 + 16 || datagram[0..2] != magic {
            return None;
        }
        let ttl = datagram[2];
        if ttl == 0 {
            return None;
        }
        let chan = datagram[3];
        let seq64 = u64::from_be_bytes(datagram[4..12].try_into().ok()?);
        let src_short = u32::from_be_bytes(datagram[12..16].try_into().ok()?);
        let dst_short = u32::from_be_bytes(datagram[16..20].try_into().ok()?);

        let mut aad_hdr = [0u8; 20];
        aad_hdr.copy_from_slice(&datagram[0..20]);
        aad_hdr[2] = 0;

        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[0..3].copy_from_slice(&src_short.to_be_bytes()[1..4]);
        nonce_bytes[3] = chan;
        nonce_bytes[4..12].copy_from_slice(&seq64.to_be_bytes());

        let mut buf = datagram[20..].to_vec();
        let plain = self
            .udp_aead
            .open_in_place(
                Nonce::assume_unique_for_key(nonce_bytes),
                Aad::from(&aad_hdr),
                &mut buf,
            )
            .ok()?;
        let plen = plain.len();
        buf.truncate(plen);
        Some((ttl, chan, seq64, src_short, dst_short, buf))
    }

    /// Seal a discovery beacon JSON payload with ChaCha20-Poly1305 (`TBL4` + 12B random nonce + ciphertext + 16B tag, `V2`).
    pub fn seal_beacon(&self, plain_json: &[u8]) -> Result<Vec<u8>, String> {
        let mut nonce = [0u8; 12];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| "RNG error".to_string())?;
        let mut out = Vec::with_capacity(4 + 12 + plain_json.len() + 16);
        out.extend_from_slice(b"TBL4");
        out.extend_from_slice(&nonce);
        out.extend_from_slice(plain_json);
        let tag = self
            .beacon_aead
            .seal_in_place_separate_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(b"TBL4"),
                &mut out[16..],
            )
            .map_err(|_| "beacon AEAD seal failed".to_string())?;
        out.extend_from_slice(tag.as_ref());
        Ok(out)
    }

    /// Open a ChaCha20-Poly1305 discovery beacon.
    pub fn open_beacon(&self, packet: &[u8]) -> Option<Vec<u8>> {
        if packet.len() < 4 + 12 + 16 || &packet[0..4] != b"TBL4" {
            return None;
        }
        let nonce: [u8; 12] = packet[4..16].try_into().ok()?;
        let mut buf = packet[16..].to_vec();
        let plain = self
            .beacon_aead
            .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::from(b"TBL4"), &mut buf)
            .ok()?;
        let plen = plain.len();
        buf.truncate(plen);
        Some(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_aead_and_sliding_replay_window_enforce_128bit_integrity_and_antireplay() {
        let crypto = ClusterCrypto::new(b"unit-test-secret-0123456789abcdef", "node-a");
        let mut pkt = Vec::new();
        crypto.seal_udp_frame([0x54, 0x4c], 8, 1, 42, 0x11223344, 0x55667788, b"motion", &mut pkt);

        // Multi-hop TTL decrement preserves valid AEAD tag
        pkt[2] = 7;
        let (ttl, ch, seq, src, dst, plain) = crypto.open_udp_frame([0x54, 0x4c], &pkt).unwrap();
        assert_eq!((ttl, ch, seq, src, dst), (7, 1, 42, 0x11223344, 0x55667788));
        assert_eq!(plain, b"motion");

        // Any 1-bit tamper in header or ciphertext fails AEAD open
        let mut bad = pkt.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0x01;
        assert!(crypto.open_udp_frame([0x54, 0x4c], &bad).is_none());

        // Sliding window anti-replay
        let mut rg = UdpReplayGuard::default();
        assert!(!rg.accept(1, 1, 0));
        assert!(rg.accept(1, 1, 10));
        assert!(!rg.accept(1, 1, 10)); // duplicate blocked
        assert!(rg.accept(1, 1, 12));
        assert!(rg.accept(1, 1, 11)); // out-of-order within 64 window allowed once
        assert!(!rg.accept(1, 1, 11)); // second replay blocked
        assert!(rg.accept(1, 1, 100));
        assert!(!rg.accept(1, 1, 20)); // >64 behind window blocked
    }

    #[tokio::test]
    async fn tls13_mtls_exporter_upgrade_succeeds_for_matching_secret_and_rejects_mismatch() {
        let ca = Arc::new(ClusterCrypto::new(b"shared-cluster-secret-key-2026!!", "node-alpha"));
        let cb = Arc::new(ClusterCrypto::new(b"shared-cluster-secret-key-2026!!", "node-beta"));
        let rogue = Arc::new(ClusterCrypto::new(b"wrong-cluster-secret-key-rogue!!", "node-rogue"));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let cb_srv = cb.clone();
        let srv_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            cb_srv
                .upgrade_mesh_tls13(sock, false, "node-beta", 202, "Beta", 14242)
                .await
        });

        let cli_sock = TcpStream::connect(addr).await.unwrap();
        let (mut cli_tls, peer_meta, peer_udp) = ca
            .upgrade_mesh_tls13(cli_sock, true, "node-alpha", 101, "Alpha", 14242)
            .await
            .unwrap();
        let (mut srv_tls, srv_peer, _) = srv_task.await.unwrap().unwrap();
        assert_eq!(peer_meta.0, "node-beta");
        assert_eq!(srv_peer.0, "node-alpha");
        assert_eq!(peer_udp, 14242);

        cli_tls.write_all(b"ping").await.unwrap();
        let mut r = [0u8; 4];
        srv_tls.read_exact(&mut r).await.unwrap();
        assert_eq!(&r, b"ping");

        // Rogue secret must fail TLS 1.3 exporter verification
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let cb_srv2 = cb.clone();
        let srv_task2 = tokio::spawn(async move {
            let (sock, _) = listener2.accept().await.unwrap();
            cb_srv2
                .upgrade_mesh_tls13(sock, false, "node-beta", 202, "Beta", 14242)
                .await
        });
        let rogue_sock = TcpStream::connect(addr2).await.unwrap();
        let _ = rogue
            .upgrade_mesh_tls13(rogue_sock, true, "node-rogue", 999, "Rogue", 14242)
            .await;
        assert!(srv_task2.await.unwrap().is_err());
    }
}
