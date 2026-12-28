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

/// Parsed X.509 certificate metadata extracted via standard ASN.1 DER (`yasna`) + `webpki`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedX509Meta {
    /// Subject CommonName (`2.5.4.3`), present ONLY when the certificate carries at most one CN.
    pub single_cn: Option<String>,
    pub not_before_unix: i64,
    pub not_after_unix: i64,
}

fn read_asn1_time_unix(reader: yasna::BERReader<'_, '_>) -> Result<i64, yasna::ASN1Error> {
    let tag = reader.lookahead_tag()?;
    if tag == yasna::tags::TAG_UTCTIME {
        Ok(reader.read_utctime()?.datetime().unix_timestamp())
    } else if tag == yasna::tags::TAG_GENERALIZEDTIME {
        Ok(reader.read_generalized_time()?.datetime().unix_timestamp())
    } else {
        Err(yasna::ASN1Error::new(yasna::ASN1ErrorKind::Invalid))
    }
}

/// Strict RFC 5280 ASN.1 DER parser via `yasna` + `rustls-webpki`:
/// - Validates X.509v3 end-entity DER grammar via `webpki::EndEntityCert::try_from`.
/// - Extracts `Validity` (`notBefore`, `notAfter`) as exact Unix timestamps.
/// - Scans `Subject` RDNs and rejects certificates containing multiple `CommonName` attributes (`cn_count > 1`).
pub fn parse_x509_meta(cert_der: &[u8]) -> Option<ParsedX509Meta> {
    let ee_der = CertificateDer::from(cert_der);
    let _ = webpki::EndEntityCert::try_from(&ee_der).ok()?;

    let cn_oid = yasna::models::ObjectIdentifier::from_slice(&[2, 5, 4, 3]);
    yasna::parse_der(cert_der, |reader| {
        reader.read_sequence(|cert_r| {
            let meta = cert_r.next().read_sequence(|tbs_r| {
                // Optional [0] EXPLICIT Version
                let _ = tbs_r.read_optional(|r| {
                    r.read_tagged(yasna::Tag::context(0), |vr| vr.read_i64())
                })?;
                // serialNumber, signature, issuer
                let _ = tbs_r.next().read_der()?;
                let _ = tbs_r.next().read_der()?;
                let _ = tbs_r.next().read_der()?;
                // validity ::= SEQUENCE { notBefore Time, notAfter Time }
                let (nb, na) = tbs_r.next().read_sequence(|val_r| {
                    let nb = read_asn1_time_unix(val_r.next())?;
                    let na = read_asn1_time_unix(val_r.next())?;
                    Ok((nb, na))
                })?;
                // subject ::= SEQUENCE OF RelativeDistinguishedName (SET OF AttributeTypeAndValue)
                let mut found_cn: Option<String> = None;
                let mut multi_cn = false;
                tbs_r.next().read_sequence_of(|rdn_r| {
                    rdn_r.read_set_of(|atv_r| {
                        atv_r.read_sequence(|seq_r| {
                            let oid = seq_r.next().read_oid()?;
                            let raw_val = seq_r.next().read_der()?;
                            if oid == cn_oid {
                                let s = yasna::parse_der(&raw_val, |vr| {
                                    let t = vr.lookahead_tag()?;
                                    if t == yasna::tags::TAG_UTF8STRING {
                                        vr.read_utf8string()
                                    } else if t == yasna::tags::TAG_PRINTABLESTRING {
                                        vr.read_printable_string()
                                    } else if t == yasna::tags::TAG_IA5STRING {
                                        vr.read_ia5_string()
                                    } else {
                                        Err(yasna::ASN1Error::new(yasna::ASN1ErrorKind::Invalid))
                                    }
                                })?;
                                if found_cn.is_some() {
                                    multi_cn = true;
                                } else {
                                    found_cn = Some(s);
                                }
                            }
                            Ok(())
                        })
                    })
                })?;
                // subjectPublicKeyInfo + optional [1] issuerUniqueID, [2] subjectUniqueID, [3] extensions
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
                if multi_cn {
                    return Err(yasna::ASN1Error::new(yasna::ASN1ErrorKind::Invalid));
                }
                Ok(ParsedX509Meta {
                    single_cn: found_cn,
                    not_before_unix: nb,
                    not_after_unix: na,
                })
            })?;
            // signatureAlgorithm + signatureValue
            let _ = cert_r.next().read_der()?;
            let _ = cert_r.next().read_der()?;
            Ok(meta)
        })
    })
    .ok()
}

/// Extracts single verified X.509 Subject `CommonName` (`2.5.4.3`) from DER bytes.
pub fn extract_x509_subject_cn(cert_der: &[u8]) -> Option<String> {
    parse_x509_meta(cert_der)?.single_cn
}

#[derive(Debug)]
struct KdePeerVerifier {
    expected_cn: Option<String>,
    pinned_sha256_hex: Option<String>,
    captured: Arc<Mutex<Option<PeerCertInfo>>>,
    roots: [RustlsDn; 0],
}

impl KdePeerVerifier {
    fn check_cert(&self, end: &CertificateDer<'_>, now: UnixTime) -> Result<(), TlsError> {
        let meta = parse_x509_meta(end.as_ref())
            .ok_or_else(|| TlsError::General("invalid X.509 DER or duplicate Subject CN".into()))?;
        let now_i64 = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
        // Enforce certificate validity window with 300s clock-skew grace.
        if now_i64.saturating_add(300) < meta.not_before_unix
            || now_i64.saturating_sub(300) > meta.not_after_unix
        {
            return Err(TlsError::General("peer X.509 certificate expired or not yet valid".into()));
        }
        let fp = sha256_hex(end.as_ref());
        let cn = meta.single_cn;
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
    fn verify_server_cert(&self, end: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], now: UnixTime) -> Result<ServerCertVerified, TlsError> {
        self.check_cert(end, now).map(|()| ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, TlsError> { verify_tls12_signature(m, c, d, &ring_algs()) }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, TlsError> { verify_tls13_signature(m, c, d, &ring_algs()) }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> { ring_algs().supported_schemes() }
}

impl ClientCertVerifier for KdePeerVerifier {
    fn root_hint_subjects(&self) -> &[RustlsDn] { &self.roots }
    fn verify_client_cert(&self, end: &CertificateDer<'_>, _: &[CertificateDer<'_>], now: UnixTime) -> Result<ClientCertVerified, TlsError> {
        self.check_cert(end, now).map(|()| ClientCertVerified::assertion())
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
