// SPDX-License-Identifier: MIT
//! Minimal, zero-dependency RIFF/WAVE reader supporting 8/16/24/32-bit PCM,
//! 32/64-bit IEEE float, and `WAVE_FORMAT_EXTENSIBLE` (`0xFFFE`), plus frame-aligned chunking.

use std::fs;
use std::path::Path;

const WAVE_FORMAT_PCM: u16 = 0x0001;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

#[derive(Debug, Clone)]
pub struct WavData {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<f32>,
}

impl WavData {
    pub fn frames(&self) -> usize {
        if self.channels == 0 { 0 } else { self.samples.len() / (self.channels as usize) }
    }
    pub fn duration_secs(&self) -> f64 {
        if self.sample_rate == 0 { 0.0 } else { (self.frames() as f64) / (self.sample_rate as f64) }
    }
    pub fn frames_per_chunk(&self, chunk_ms: u32) -> usize {
        (((self.sample_rate as u64) * (chunk_ms as u64)) / 1000).max(1) as usize
    }
    pub fn chunks_ms(&self, chunk_ms: u32) -> impl Iterator<Item = &[f32]> {
        let ch = (self.channels as usize).max(1);
        self.samples.chunks(self.frames_per_chunk(chunk_ms).saturating_mul(ch).max(ch))
    }
}

const MAX_WAV_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_WAV_CHANNELS: u16 = 32;
const MIN_WAV_SAMPLE_RATE: u32 = 800;
const MAX_WAV_SAMPLE_RATE: u32 = 384_000;

pub fn read_wav(path: &Path) -> Result<WavData, String> {
    let meta = fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    if meta.len() > MAX_WAV_FILE_BYTES {
        return Err(format!("{}: WAV file exceeds 512 MiB cap ({} bytes)", path.display(), meta.len()));
    }
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    parse_wav_bytes(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn parse_wav_bytes(bytes: &[u8]) -> Result<WavData, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("invalid or missing RIFF/WAVE header".into());
    }
    let mut offset = 12usize;
    let mut fmt_info: Option<(u16, u16, u32, u16)> = None;
    let mut data_slice: Option<&[u8]> = None;

    while offset + 8 <= bytes.len() {
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_len = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let body_start = offset + 8;
        let available = bytes.len().saturating_sub(body_start);

        if chunk_id == b"fmt " {
            if chunk_len < 16 || available < chunk_len {
                return Err("truncated fmt chunk".into());
            }
            let fmt = &bytes[body_start..body_start + chunk_len];
            let mut tag = u16::from_le_bytes([fmt[0], fmt[1]]);
            let ch = u16::from_le_bytes([fmt[2], fmt[3]]);
            let rate = u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]);
            let bits = u16::from_le_bytes([fmt[14], fmt[15]]);
            if tag == WAVE_FORMAT_EXTENSIBLE {
                if chunk_len < 40 {
                    return Err("truncated WAVE_FORMAT_EXTENSIBLE fmt chunk".into());
                }
                tag = u16::from_le_bytes([fmt[24], fmt[25]]);
            }
            if ch == 0 || ch > MAX_WAV_CHANNELS {
                return Err(format!("WAV channels out of bounds (1..={MAX_WAV_CHANNELS}): {ch}"));
            }
            if !(MIN_WAV_SAMPLE_RATE..=MAX_WAV_SAMPLE_RATE).contains(&rate) {
                return Err(format!(
                    "WAV sample_rate out of bounds ({MIN_WAV_SAMPLE_RATE}..={MAX_WAV_SAMPLE_RATE}): {rate}"
                ));
            }
            fmt_info = Some((tag, ch, rate, bits));
        } else if chunk_id == b"data" {
            data_slice = Some(&bytes[body_start..body_start + chunk_len.min(available)]);
            break;
        } else if available < chunk_len {
            return Err("truncated RIFF chunk".into());
        }
        let Some(next) = body_start.checked_add(chunk_len.saturating_add(chunk_len & 1)) else { break };
        offset = next;
    }

    let (tag, channels, sample_rate, bits) = fmt_info.ok_or("missing fmt chunk in WAV")?;
    let raw = data_slice.ok_or("missing data chunk in WAV")?;
    let bps = (bits as usize) / 8;
    if bps == 0 || !(bits as usize).is_multiple_of(8) {
        return Err(format!("unsupported bits_per_sample: {bits}"));
    }
    let mut data_declared_nonempty = false;
    if let Some(s) = data_slice {
        // Detect header declaring non-empty audio while truncated below 1 complete frame
        data_declared_nonempty = !s.is_empty();
    }
    let frame_bytes = bps * (channels as usize);
    if data_declared_nonempty && raw.len() < frame_bytes {
        return Err("truncated WAV data chunk (< 1 complete frame)".into());
    }
    let raw = &raw[..raw.len() - (raw.len() % frame_bytes)];

    let samples = match (tag, bits) {
        (WAVE_FORMAT_PCM, 8) => raw.iter().map(|&u| ((u as f32) - 128.0) / 128.0).collect(),
        (WAVE_FORMAT_PCM, 16) => raw.as_chunks::<2>().0.iter().map(|&b| (i16::from_le_bytes(b) as f32) / 32768.0).collect(),
        (WAVE_FORMAT_PCM, 24) => raw.as_chunks::<3>().0.iter().map(|&b| {
            let sign = if b[2] & 0x80 != 0 { 0xFF } else { 0x00 };
            (i32::from_le_bytes([b[0], b[1], b[2], sign]) as f32) / 8_388_608.0
        }).collect(),
        (WAVE_FORMAT_PCM, 32) => raw.as_chunks::<4>().0.iter().map(|&b| (i32::from_le_bytes(b) as f64 / 2_147_483_648.0) as f32).collect(),
        (WAVE_FORMAT_IEEE_FLOAT, 32) => raw.as_chunks::<4>().0.iter().map(|&b| {
            let v = f32::from_le_bytes(b);
            if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 }
        }).collect(),
        (WAVE_FORMAT_IEEE_FLOAT, 64) => raw.as_chunks::<8>().0.iter().map(|&b| {
            let v = f64::from_le_bytes(b);
            if v.is_finite() { (v as f32).clamp(-1.0, 1.0) } else { 0.0 }
        }).collect(),
        _ => return Err(format!("unsupported WAV encoding: tag=0x{tag:04x}, bits={bits}")),
    };
    Ok(WavData { sample_rate, channels, samples })
}


#[cfg(test)]
mod g32_fix03_wav_tests {
    use super::*;
    #[test]
    fn reject_excessive_channels_extreme_rate_and_subframe_truncation() {
        let mut h = Vec::new();
        h.extend_from_slice(b"RIFF\x26\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00");
        h.extend_from_slice(&64u16.to_le_bytes());
        h.extend_from_slice(&16_000u32.to_le_bytes());
        h.extend_from_slice(&[0u8; 6]);
        h.extend_from_slice(&16u16.to_le_bytes());
        h.extend_from_slice(b"data\x02\x00\x00\x00\x00\x00");
        assert!(parse_wav_bytes(&h).is_err());
        let mut sub = Vec::new();
        sub.extend_from_slice(b"RIFF\x26\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x02\x00");
        sub.extend_from_slice(&16_000u32.to_le_bytes());
        sub.extend_from_slice(&64_000u32.to_le_bytes());
        sub.extend_from_slice(&4u16.to_le_bytes());
        sub.extend_from_slice(&16u16.to_le_bytes());
        sub.extend_from_slice(b"data\x10\x00\x00\x00\x01\x02");
        assert!(parse_wav_bytes(&sub).is_err());
    }
}
#[cfg(test)]
mod tests {

    use super::*;

    fn build_wav(tag: u16, rate: u32, channels: u16, bits: u16, odd_junk: bool, data: &[u8]) -> Vec<u8> {
        let riff_len = 4 + (if odd_junk { 14 } else { 0 }) + 24 + (8 + data.len() as u32);
        let mut buf = Vec::new();
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_len.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        if odd_junk {
            buf.extend_from_slice(b"JUNK");
            buf.extend_from_slice(&5u32.to_le_bytes());
            buf.extend_from_slice(&[0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0x00]);
        }
        let block_align = channels * (bits / 8);
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&tag.to_le_bytes());
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&rate.to_le_bytes());
        buf.extend_from_slice(&(rate * u32::from(block_align)).to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(data);
        buf
    }

    #[test]
    fn parse_pcm16_with_odd_junk_and_chunk_100ms() {
        let raw: Vec<u8> = (0..8000).flat_map(|i| (if i % 2 == 0 { 16384i16 } else { -16384i16 }).to_le_bytes()).collect();
        let wav = parse_wav_bytes(&build_wav(WAVE_FORMAT_PCM, 16_000, 2, 16, true, &raw)).unwrap();
        assert_eq!((wav.sample_rate, wav.channels, wav.frames()), (16_000, 2, 4000));
        assert!((wav.duration_secs() - 0.25).abs() < 1e-6);
        assert!((wav.samples[0] - 0.5).abs() < 1e-6 && (wav.samples[1] + 0.5).abs() < 1e-6);
        assert_eq!(wav.chunks_ms(100).map(|c| c.len()).collect::<Vec<_>>(), vec![3200, 3200, 1600]);
    }

    #[test]
    fn parse_ieee_float32_and_reject_invalid() {
        let raw: Vec<u8> = [0.0f32, 0.25, -0.75, 1.5, f32::NAN, -2.0].into_iter().flat_map(f32::to_le_bytes).collect();
        let wav = parse_wav_bytes(&build_wav(WAVE_FORMAT_IEEE_FLOAT, 48_000, 2, 32, false, &raw)).unwrap();
        assert_eq!(wav.samples, vec![0.0, 0.25, -0.75, 1.0, 0.0, -1.0]);
        assert!(parse_wav_bytes(b"NOT_A_WAV_FILE").is_err());
    }
}
