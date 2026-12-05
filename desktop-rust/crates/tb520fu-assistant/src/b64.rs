// SPDX-License-Identifier: MIT
//! Minimal RFC 4648 Base64 codec, PEM certificate extractor, and PNG attachment validator.
use std::{fs, io, path::Path};
pub const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
pub const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const LUT: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
pub fn encode_base64(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        for shift in [18, 12, 6, 0] {
            out.push(LUT[((n >> shift) & 0x3f) as usize] as char);
        }
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(LUT[((n >> 18) & 0x3f) as usize] as char);
        out.push(LUT[((n >> 12) & 0x3f) as usize] as char);
        out.push_str("==");
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(LUT[((n >> 18) & 0x3f) as usize] as char);
        out.push(LUT[((n >> 12) & 0x3f) as usize] as char);
        out.push(LUT[((n >> 6) & 0x3f) as usize] as char);
        out.push('=');
    }
    out
}
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() || (clean.len() & 3) != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    let val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    for chunk in clean.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push(((a << 2) | (b >> 4)) as u8);
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((((b & 0x0f) << 4) | (c >> 2)) as u8);
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((((c & 0x03) << 6) | d) as u8);
            }
        } else if chunk[3] != b'=' {
            return None;
        }
    }
    Some(out)
}
pub fn parse_pem_certificates(pem: &str) -> Vec<Vec<u8>> {
    let (mut certs, mut buf, mut inside) = (Vec::new(), String::new(), false);
    for line in pem.lines() {
        let t = line.trim();
        if t == "-----BEGIN CERTIFICATE-----" {
            inside = true;
            buf.clear();
        } else if t == "-----END CERTIFICATE-----" && inside {
            if let Some(der) = decode_base64(&buf) {
                certs.push(der);
            }
            inside = false;
        } else if inside {
            buf.push_str(t);
        }
    }
    certs
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PngAttachment {
    pub base64_data: String,
    pub byte_len: usize,
}
impl PngAttachment {
    pub fn from_png_bytes(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() < PNG_MAGIC.len() || bytes[..8] != PNG_MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "input image is not a valid PNG"));
        }
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "PNG exceeds 8 MiB size limit"));
        }
        Ok(Self { base64_data: encode_base64(bytes), byte_len: bytes.len() })
    }
    pub fn load_path(path: &Path) -> io::Result<Self> {
        if fs::metadata(path)?.len() > MAX_IMAGE_BYTES as u64 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "PNG exceeds 8 MiB size limit"));
        }
        Self::from_png_bytes(&fs::read(path)?)
    }
}
