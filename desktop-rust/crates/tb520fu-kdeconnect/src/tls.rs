// SPDX-License-Identifier: MIT
use crate::{packet::is_valid_device_id, trust::{ensure_state_dir_0700, read_regular_file, write_atomic_0600}};
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use ring::{digest::{digest, SHA256}, rand::{SecureRandom, SystemRandom}};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{ring as rustls_ring, verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms},
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
    ClientConfig, DigitallySignedStruct, DistinguishedName as RustlsDn, Error as TlsError, ServerConfig, SignatureScheme,
};
use std::{fs, io, net::{IpAddr, Ipv4Addr}, path::Path, sync::{Arc, Mutex}};
use tokio::net::TcpStream;
use tokio_rustls::{client::TlsStream as ClientTlsStream, server::TlsStream as ServerTlsStream, TlsAcceptor, TlsConnector};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerCertInfo {
    pub sha256_hex: String,
    pub common_name: Option<String>,
}

#[derive(Clone)]
pub struct DeviceIdentityTls {
    pub device_id: String,
    pub cert_der: CertificateDer<'static>,
    pub cert_sha256_hex: String,
    key_der_bytes: Vec<u8>,
}

pub fn sha256_hex(data: &[u8]) -> String { encode_hex(digest(&SHA256, data).as_ref()) }
pub fn encode_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes { use std::fmt::Write as _; let _ = write!(&mut s, "{b:02x}"); }
    s
}
pub fn ct_eq_hex(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x.to_ascii_lowercase() ^ y.to_ascii_lowercase())) == 0
}
pub fn generate_device_id_hex() -> io::Result<String> {
    let mut b = [0u8; 16];
    SystemRandom::new().fill(&mut b).map_err(|_| io::Error::other("RNG failure"))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(encode_hex(&b))
}

fn check_no_symlink(p: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => Err(io::Error::new(io::ErrorKind::PermissionDenied, "refusing symlink identity file")),
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

impl DeviceIdentityTls {
    pub fn load_or_generate(state_dir: &Path) -> io::Result<Self> {
        ensure_state_dir_0700(state_dir)?;
        let (cert_p, key_p, id_p) = (state_dir.join("device_cert.pem"), state_dir.join("device_key.pem"), state_dir.join("device_id.txt"));
        let (has_cert, has_key, has_id) = (check_no_symlink(&cert_p)?, check_no_symlink(&key_p)?, check_no_symlink(&id_p)?);
        if has_cert && has_key && has_id {
            let id_raw = read_regular_file(&id_p, false)?;
            let device_id = std::str::from_utf8(&id_raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?.trim().to_string();
            if !is_valid_device_id(&device_id) { return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid stored device_id")); }
            let cert_der = CertificateDer::from_pem_slice(&read_regular_file(&cert_p, false)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
            if extract_x509_subject_cn(cert_der.as_ref()).as_deref() != Some(device_id.as_str()) {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "stored certificate CN does not match device_id"));
            }
            let key_der = PrivateKeyDer::from_pem_slice(&read_regular_file(&key_p, true)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
            let cert_sha256_hex = sha256_hex(cert_der.as_ref());
            return Ok(Self { device_id, cert_der, cert_sha256_hex, key_der_bytes: key_der.secret_der().to_vec() });
        }
        let device_id = if has_id {
            std::str::from_utf8(&read_regular_file(&id_p, false)?).ok().map(|s| s.trim().to_string()).filter(|s| is_valid_device_id(s)).unwrap_or(generate_device_id_hex()?)
        } else { generate_device_id_hex()? };
        Self::generate_with_id(state_dir, &device_id)
    }

    pub fn generate_with_id(state_dir: &Path, device_id: &str) -> io::Result<Self> {
        if !is_valid_device_id(device_id) { return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid device_id")); }
        ensure_state_dir_0700(state_dir)?;
        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| io::Error::other(e.to_string()))?;
        let mut params = CertificateParams::new(Vec::new()).map_err(|e| io::Error::other(e.to_string()))?;
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, device_id);
        dn.push(DnType::OrganizationName, "KDE");
        dn.push(DnType::OrganizationalUnitName, "KDE Connect");
        params.distinguished_name = dn;
        let cert = params.self_signed(&key_pair).map_err(|e| io::Error::other(e.to_string()))?;
        write_atomic_0600(state_dir, "device_id.txt", format!("{device_id}\n").as_bytes())?;
        write_atomic_0600(state_dir, "device_cert.pem", cert.pem().as_bytes())?;
        write_atomic_0600(state_dir, "device_key.pem", key_pair.serialize_pem().as_bytes())?;
        let cert_der = cert.der().clone();
        let cert_sha256_hex = sha256_hex(cert_der.as_ref());
        Ok(Self { device_id: device_id.into(), cert_der, cert_sha256_hex, key_der_bytes: key_pair.serialize_der() })
    }

    fn private_key(&self) -> io::Result<PrivateKeyDer<'static>> {
        PrivateKeyDer::try_from(self.key_der_bytes.clone()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

/// Extracts X.509 Subject `CommonName` (OID `2.5.4.3` = `55 04 03`) from DER bytes.
pub fn extract_x509_subject_cn(cert_der: &[u8]) -> Option<String> {
    let (cert_seq, _) = read_der_tlv(cert_der, 0x30)?;
    let (mut cur, _) = read_der_tlv(cert_seq, 0x30)?;
    if cur.first().copied() == Some(0xa0) { cur = read_der_tag_val(cur)?.2; }
    for _ in 0..4 { cur = read_der_tag_val(cur)?.2; }
    let (mut rdns, _) = read_der_tlv(cur, 0x30)?;
    while !rdns.is_empty() {
        let (mut atvs, next_rdns) = read_der_tlv(rdns, 0x31)?;
        rdns = next_rdns;
        while !atvs.is_empty() {
            let (atv, next_atvs) = read_der_tlv(atvs, 0x30)?;
            atvs = next_atvs;
            let (oid, val_raw) = read_der_tlv(atv, 0x06)?;
            if oid == [0x55, 0x04, 0x03] {
                let (tag, val, _) = read_der_tag_val(val_raw)?;
                if matches!(tag, 0x0c | 0x13 | 0x16) { return std::str::from_utf8(val).ok().map(str::to_string); }
            }
        }
    }
    None
}

fn read_der_tag_val(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, &len0) = (input.first()?, input.get(1)?);
    let (len, hdr) = if len0 & 0x80 == 0 {
        (len0 as usize, 2)
    } else {
        let n = (len0 & 0x7f) as usize;
        if n == 0 || n > 4 || input.len() < 2 + n { return None; }
        (input[2..2 + n].iter().fold(0usize, |a, &b| (a << 8) | b as usize), 2 + n)
    };
    (input.len() >= hdr + len).then(|| (tag, &input[hdr..hdr + len], &input[hdr + len..]))
}
fn read_der_tlv(input: &[u8], expected: u8) -> Option<(&[u8], &[u8])> {
    let (t, v, r) = read_der_tag_val(input)?;
    (t == expected).then_some((v, r))
}

#[derive(Debug)]
struct KdePeerVerifier {
    expected_cn: Option<String>,
    pinned_sha256_hex: Option<String>,
    captured: Arc<Mutex<Option<PeerCertInfo>>>,
    roots: [RustlsDn; 0],
}

impl KdePeerVerifier {
    fn check_cert(&self, end: &CertificateDer<'_>) -> Result<(), TlsError> {
        let (fp, cn) = (sha256_hex(end.as_ref()), extract_x509_subject_cn(end.as_ref()));
        if self.pinned_sha256_hex.as_ref().is_some_and(|exp| !ct_eq_hex(&fp, exp)) {
            return Err(TlsError::General("peer certificate SHA-256 mismatch".into()));
        }
        if self.expected_cn.as_ref().is_some_and(|exp| cn.as_deref() != Some(exp.as_str())) {
            return Err(TlsError::General("peer certificate CN != deviceId".into()));
        }
        if let Ok(mut g) = self.captured.lock() { *g = Some(PeerCertInfo { sha256_hex: fp, common_name: cn }); }
        Ok(())
    }
}
fn ring_algs() -> WebPkiSupportedAlgorithms { rustls_ring::default_provider().signature_verification_algorithms }

impl ServerCertVerifier for KdePeerVerifier {
    fn verify_server_cert(&self, end: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, TlsError> {
        self.check_cert(end).map(|()| ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, TlsError> { verify_tls12_signature(m, c, d, &ring_algs()) }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, TlsError> { verify_tls13_signature(m, c, d, &ring_algs()) }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> { ring_algs().supported_schemes() }
}

impl ClientCertVerifier for KdePeerVerifier {
    fn root_hint_subjects(&self) -> &[RustlsDn] { &self.roots }
    fn verify_client_cert(&self, end: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: UnixTime) -> Result<ClientCertVerified, TlsError> {
        self.check_cert(end).map(|()| ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, TlsError> { verify_tls12_signature(m, c, d, &ring_algs()) }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, TlsError> { verify_tls13_signature(m, c, d, &ring_algs()) }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> { ring_algs().supported_schemes() }
}

/// TLS Server upgrade (TCP initiator on reversed-role control channel, or file sender on payload channel).
pub async fn accept_tls_server(
    tcp: TcpStream, local: &DeviceIdentityTls, expected_cn: Option<String>, pinned_sha256_hex: Option<String>,
) -> io::Result<(ServerTlsStream<TcpStream>, PeerCertInfo)> {
    let captured = Arc::new(Mutex::new(None));
    let verifier = Arc::new(KdePeerVerifier { expected_cn, pinned_sha256_hex, captured: captured.clone(), roots: [] });
    let cfg = ServerConfig::builder_with_provider(Arc::new(rustls_ring::default_provider()))
        .with_safe_default_protocol_versions().map_err(io::Error::other)?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![local.cert_der.clone()], local.private_key()?).map_err(io::Error::other)?;
    let stream = TlsAcceptor::from(Arc::new(cfg)).accept(tcp).await?;
    let info = captured.lock().ok().and_then(|g| g.clone()).ok_or_else(|| io::Error::other("missing peer cert"))?;
    Ok((stream, info))
}

/// TLS Client upgrade (TCP listener on reversed-role control channel, or file receiver on payload channel).
pub async fn connect_tls_client(
    tcp: TcpStream, local: &DeviceIdentityTls, expected_cn: Option<String>, pinned_sha256_hex: Option<String>,
) -> io::Result<(ClientTlsStream<TcpStream>, PeerCertInfo)> {
    let captured = Arc::new(Mutex::new(None));
    let verifier = Arc::new(KdePeerVerifier { expected_cn: expected_cn.clone(), pinned_sha256_hex, captured: captured.clone(), roots: [] });
    let cfg = ClientConfig::builder_with_provider(Arc::new(rustls_ring::default_provider()))
        .with_safe_default_protocol_versions().map_err(io::Error::other)?
        .dangerous().with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![local.cert_der.clone()], local.private_key()?).map_err(io::Error::other)?;
    let sn = expected_cn.as_deref().and_then(|s| ServerName::try_from(s.to_string()).ok())
        .unwrap_or_else(|| ServerName::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST).into()));
    let stream = TlsConnector::from(Arc::new(cfg)).connect(sn, tcp).await?;
    let info = captured.lock().ok().and_then(|g| g.clone()).ok_or_else(|| io::Error::other("missing peer cert"))?;
    Ok((stream, info))
}
