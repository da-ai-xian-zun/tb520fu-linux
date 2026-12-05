// SPDX-License-Identifier: MIT
//! Minimal async HTTP/1.1 JSON client supporting plain `http://` (local/mock servers) and
//! `https://` via `tokio-rustls` + system CA roots, with bounded headers and body sizes.
use crate::{b64::parse_pem_certificates, mcp_client::read_bounded_line};
use rustls::{
    crypto::ring as rustls_ring,
    pki_types::{CertificateDer, ServerName},
    ClientConfig, RootCertStore,
};
use std::{env, fs, io, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufRead, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::TlsConnector;
const MAX_HTTP_HEADERS_BYTES: usize = 32 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_CA_BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";
#[derive(Debug, Clone)]
pub struct ParsedUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}
pub fn parse_http_url(raw: &str) -> io::Result<ParsedUrl> {
    let (https, rest) = if let Some(r) = raw.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = raw.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "URL must start with http:// or https://"));
    };
    let (authority, tail) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid or credential-bearing URL authority"));
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped.find(']').ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad IPv6 host"))?;
        let p = stripped[end + 1..].strip_prefix(':').map_or(Ok(if https { 443 } else { 80 }), str::parse)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad port"))?;
        (stripped[..end].to_string(), p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str.parse::<u16>().map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad port"))?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), if https { 443 } else { 80 })
    };
    if host.is_empty() || tail.contains(['\r', '\n', ' ']) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "malformed URL host or path"));
    }
    Ok(ParsedUrl { https, host, port, path_and_query: tail.to_string() })
}
fn load_tls_config() -> io::Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    let ca_path = env::var("SSL_CERT_FILE").unwrap_or_else(|_| DEFAULT_CA_BUNDLE.into());
    if Path::new(&ca_path).is_file() {
        let pem = fs::read_to_string(&ca_path)?;
        let certs: Vec<CertificateDer<'static>> = parse_pem_certificates(&pem)
            .into_iter()
            .map(CertificateDer::from)
            .collect();
        roots.add_parsable_certificates(certs);
    }
    let cfg = ClientConfig::builder_with_provider(Arc::new(rustls_ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}
pub async fn post_json(url: &str, headers: &[(&str, &str)], body: &[u8], req_timeout: Duration) -> io::Result<(u16, Vec<u8>)> {
    let parsed = parse_http_url(url)?;
    timeout(req_timeout, async {
        let tcp = TcpStream::connect((parsed.host.as_str(), parsed.port)).await?;
        if parsed.https {
            let sn = ServerName::try_from(parsed.host.clone())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid TLS server name"))?;
            let tls_stream = TlsConnector::from(load_tls_config()?).connect(sn, tcp).await?;
            exchange_http11(tls_stream, &parsed, headers, body).await
        } else {
            exchange_http11(tcp, &parsed, headers, body).await
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "LLM HTTP request timed out"))?
}
async fn exchange_http11<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    parsed: &ParsedUrl,
    headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<(u16, Vec<u8>)> {
    let host_only = if parsed.host.contains(':') { format!("[{}]", parsed.host) } else { parsed.host.clone() };
    let host_hdr = if (parsed.https && parsed.port == 443) || (!parsed.https && parsed.port == 80) {
        host_only
    } else {
        format!("{host_only}:{}", parsed.port)
    };
    let mut req = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        parsed.path_and_query, host_hdr, body.len()
    );
    for &(k, v) in headers {
        if k.contains(['\r', '\n']) || v.contains(['\r', '\n']) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid header characters"));
        }
        req.push_str(k);
        req.push_str(": ");
        req.push_str(v);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    let mut reader = BufReader::new(stream);
    let status_raw = read_bounded_line(&mut reader, 1024).await?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "empty HTTP response"))?;
    let status = std::str::from_utf8(&status_raw).ok()
        .and_then(|s| s.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP status line"))?;
    let (mut content_len, mut chunked, mut hdr_bytes) = (None::<usize>, false, 0usize);
    while let Some(raw) = read_bounded_line(&mut reader, 8192).await? {
        if raw == b"\r\n" || raw == b"\n" { break; }
        hdr_bytes += raw.len();
        if hdr_bytes > MAX_HTTP_HEADERS_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "HTTP response headers too large"));
        }
        let line = std::str::from_utf8(&raw)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 HTTP header"))?;
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().ok();
            } else if k.trim().eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    let resp_body = if chunked {
        read_chunked_body(&mut reader).await?
    } else if let Some(len) = content_len {
        if len > MAX_HTTP_BODY_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "HTTP response body exceeds 2 MiB limit"));
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).await?;
        buf
    } else {
        let mut buf = Vec::new();
        reader.take((MAX_HTTP_BODY_BYTES + 1) as u64).read_to_end(&mut buf).await?;
        if buf.len() > MAX_HTTP_BODY_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "HTTP response body exceeds 2 MiB limit"));
        }
        buf
    };
    Ok((status, resp_body))
}
async fn read_chunked_body<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let raw = read_bounded_line(reader, 128).await?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunk header"))?;
        let sz_line = std::str::from_utf8(&raw)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk header"))?;
        let hex_part = sz_line.trim().split(';').next().unwrap_or("");
        let chunk_sz = usize::from_str_radix(hex_part, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"))?;
        if chunk_sz == 0 { break; }
        if chunk_sz > MAX_HTTP_BODY_BYTES.saturating_sub(out.len()) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "chunked response exceeds 2 MiB limit"));
        }
        let start = out.len();
        out.resize(start + chunk_sz, 0);
        reader.read_exact(&mut out[start..]).await?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).await?;
    }
    Ok(out)
}
