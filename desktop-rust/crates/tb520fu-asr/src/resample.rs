// SPDX-License-Identifier: MIT
//! Stateful polyphase windowed-sinc audio resampler and PCM channel conversion helpers.

use std::f64::consts::PI;

const TAPS: usize = 16;
const HALF: usize = TAPS / 2;
const PHASES: usize = 512;

pub fn i16_to_f32(samples: &[i16]) -> Vec<f32> {
    samples.iter().map(|&s| (s as f32) / 32768.0).collect()
}

pub fn downmix_to_mono_f32(interleaved: &[f32], channels: u16) -> Result<Vec<f32>, String> {
    if channels == 0 {
        return Err("channel count must be >= 1".into());
    }
    if channels == 1 {
        return Ok(interleaved
            .iter()
            .map(|&v| if v.is_finite() { v } else { 0.0 })
            .collect());
    }
    let ch = channels as usize;
    if !interleaved.len().is_multiple_of(ch) {
        return Err(format!(
            "interleaved sample count ({}) is not a multiple of channels ({ch})",
            interleaved.len()
        ));
    }
    let inv = 1.0 / (ch as f32);
    Ok(interleaved
        .chunks_exact(ch)
        .map(|frame| frame.iter().map(|&v| if v.is_finite() { v } else { 0.0 }).sum::<f32>() * inv)
        .collect())
}

/// Stateful streaming resampler using a Blackman-windowed sinc polyphase FIR filter.
pub struct StreamingResampler {
    in_rate: u32,
    out_rate: u32,
    step: f64,
    table: Box<[[f32; TAPS]]>,
    buf: Vec<f32>,
    pos: f64,
}

impl StreamingResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Result<Self, String> {
        const MIN_RATE: u32 = 100;
        const MAX_RATE: u32 = 768_000;
        const MAX_RATIO: f64 = 64.0;
        if !(MIN_RATE..=MAX_RATE).contains(&in_rate) || !(MIN_RATE..=MAX_RATE).contains(&out_rate) {
            return Err(format!(
                "sample rates out of bounds ({MIN_RATE}..={MAX_RATE}): in={in_rate}, out={out_rate}"
            ));
        }
        let ratio = (in_rate as f64) / (out_rate as f64);
        if !(1.0 / MAX_RATIO..=MAX_RATIO).contains(&ratio) {
            return Err(format!(
                "resample ratio out of bounds (max {MAX_RATIO}x): in={in_rate}, out={out_rate}"
            ));
        }
        let table = if in_rate == out_rate {
            Vec::new().into_boxed_slice()
        } else {
            build_polyphase_table(in_rate, out_rate)
        };
        let mut r = Self {
            in_rate,
            out_rate,
            step: (in_rate as f64) / (out_rate as f64),
            table,
            buf: Vec::new(),
            pos: 0.0,
        };
        r.reset();
        Ok(r)
    }

    pub fn in_rate(&self) -> u32 { self.in_rate }
    pub fn out_rate(&self) -> u32 { self.out_rate }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.pos = 0.0;
        if self.in_rate != self.out_rate {
            self.buf.resize(HALF - 1, 0.0);
        }
    }

    pub fn process(&mut self, mono_in: &[f32]) -> Vec<f32> {
        if mono_in.is_empty() {
            return Vec::new();
        }
        if self.in_rate == self.out_rate {
            return mono_in
                .iter()
                .map(|&v| if v.is_finite() { v } else { 0.0 })
                .collect();
        }
        self.buf
            .extend(mono_in.iter().map(|&v| if v.is_finite() { v } else { 0.0 }));
        self.drain_available()
    }

    pub fn flush(&mut self) -> Vec<f32> {
        if self.in_rate == self.out_rate {
            return Vec::new();
        }
        if self.buf.len() < HALF {
            self.reset();
            return Vec::new();
        }
        self.buf.extend(std::iter::repeat_n(0.0f32, HALF));
        let out = self.drain_available();
        self.reset();
        out
    }

    fn drain_available(&mut self) -> Vec<f32> {
        if self.buf.len() < TAPS || self.pos > (self.buf.len() - TAPS) as f64 {
            return Vec::new();
        }
        let est = (((self.buf.len() - TAPS) as f64 - self.pos) / self.step) as usize + 2;
        let mut out = Vec::with_capacity(est);

        while (self.pos.floor() as usize) + TAPS <= self.buf.len() {
            let base = self.pos.floor() as usize;
            let phase_f = (self.pos - (base as f64)) * (PHASES as f64);
            let p0 = (phase_f as usize).min(PHASES - 1);
            let alpha = (phase_f - (p0 as f64)) as f32;
            let (row0, row1, win) = (&self.table[p0], &self.table[p0 + 1], &self.buf[base..base + TAPS]);

            let mut acc = 0.0f32;
            for k in 0..TAPS {
                acc += win[k] * (row0[k] + alpha * (row1[k] - row0[k]));
            }
            out.push(acc);
            self.pos += self.step;
        }

        let consumed = (self.pos.floor() as usize).min(self.buf.len());
        if consumed > 0 {
            self.buf.drain(..consumed);
            self.pos -= consumed as f64;
        }
        out
    }
}

fn build_polyphase_table(in_rate: u32, out_rate: u32) -> Box<[[f32; TAPS]]> {
    let cutoff = 0.45 * ((out_rate as f64) / (in_rate as f64)).min(1.0);
    let mut rows = Vec::with_capacity(PHASES + 1);
    for p in 0..=PHASES {
        let frac = (p as f64) / (PHASES as f64);
        let mut weights = [0.0f64; TAPS];
        let mut sum = 0.0f64;
        for (k, slot) in weights.iter_mut().enumerate() {
            let t = (k as f64) - (((HALF - 1) as f64) + frac);
            let u = ((t + (HALF as f64)) / (TAPS as f64)).clamp(0.0, 1.0);
            let win = 0.42 - 0.5 * (2.0 * PI * u).cos() + 0.08 * (4.0 * PI * u).cos();
            let x = 2.0 * cutoff * t;
            let sinc = if x.abs() < 1e-9 { 1.0 } else { (PI * x).sin() / (PI * x) };
            *slot = sinc * win;
            sum += *slot;
        }
        let inv = if sum.abs() > 1e-12 { 1.0 / sum } else { 1.0 };
        let mut row = [0.0f32; TAPS];
        for k in 0..TAPS {
            row[k] = (weights[k] * inv) as f32;
        }
        rows.push(row);
    }
    rows.into_boxed_slice()
}


#[cfg(test)]
mod g32_fix03_resample_tests {
    use super::*;
    #[test]
    fn nan_and_inf_samples_never_poison_fir_and_extreme_ratios_rejected() {
        assert!(StreamingResampler::new(1, 768_000).is_err());
        assert!(StreamingResampler::new(1_000, 100_000).is_err());
        let mut r = StreamingResampler::new(48_000, 16_000).unwrap();
        let mut dirty = vec![0.25f32; 480];
        dirty[10] = f32::NAN;
        dirty[50] = f32::INFINITY;
        dirty[90] = f32::NEG_INFINITY;
        let mut out = r.process(&dirty);
        out.extend(r.flush());
        assert!(!out.is_empty());
        assert!(out.iter().all(|v| v.is_finite()));
        let dm = downmix_to_mono_f32(&[f32::NAN, 0.5, f32::INFINITY, -0.5], 2).unwrap();
        assert!(dm.iter().all(|v| v.is_finite()));
    }
}
#[cfg(test)]
mod tests {

    use super::*;
    use std::f32::consts::PI as PI32;

    #[test]
    fn downmix_and_passthrough() {
        let mono = downmix_to_mono_f32(&[0.5, -0.5, 0.2, 0.6], 2).unwrap();
        assert!((mono[0] - 0.0).abs() < 1e-6 && (mono[1] - 0.4).abs() < 1e-6);
        assert!(downmix_to_mono_f32(&[0.1, 0.2, 0.3], 2).is_err());

        let mut r = StreamingResampler::new(16_000, 16_000).unwrap();
        let src: Vec<f32> = (0..320).map(|i| (i as f32 * 0.05).sin()).collect();
        let mut out = r.process(&src[..100]);
        out.extend(r.process(&src[100..]));
        out.extend(r.flush());
        assert_eq!(out, src);
    }

    #[test]
    fn streaming_chunk_invariance_48k_to_16k_and_antialiasing() {
        let sine_1k: Vec<f32> = (0..48_000)
            .map(|n| (2.0 * PI32 * 1000.0 * (n as f32) / 48_000.0).sin() * 0.8)
            .collect();
        let mut single = StreamingResampler::new(48_000, 16_000).unwrap();
        let mut out_single = single.process(&sine_1k);
        out_single.extend(single.flush());

        let mut chunked = StreamingResampler::new(48_000, 16_000).unwrap();
        let mut out_chunked: Vec<f32> = sine_1k.chunks(73).flat_map(|c| chunked.process(c)).collect();
        out_chunked.extend(chunked.flush());

        assert_eq!(out_single.len(), out_chunked.len());
        assert!((out_single.len() as isize - 16_000).abs() <= 2);
        for (a, b) in out_single.iter().zip(&out_chunked) {
            assert!((a - b).abs() < 1e-6);
        }
        let peak = out_single[200..15_800].iter().fold(0.0f32, |m, &v| m.max(v.abs()));
        assert!((peak - 0.8).abs() < 0.03);

        let sine_14k: Vec<f32> = (0..48_000)
            .map(|n| (2.0 * PI32 * 14_000.0 * (n as f32) / 48_000.0).sin() * 0.8)
            .collect();
        let out_aa = StreamingResampler::new(48_000, 16_000).unwrap().process(&sine_14k);
        let alias = out_aa[200..15_000].iter().fold(0.0f32, |m, &v| m.max(v.abs()));
        assert!(alias < 0.02, "stopband leaked: {alias}");
    }

    #[test]
    fn non_integer_44k1_and_upsample_8k() {
        let mut r44 = StreamingResampler::new(44_100, 16_000).unwrap();
        let mut out44 = r44.process(&vec![0.25f32; 22_050]);
        out44.extend(r44.flush());
        assert!((out44.len() as isize - 8_000).abs() <= 2);
        assert!(out44[50..7900].iter().all(|&v| (v - 0.25).abs() < 1e-4));

        let mut r8 = StreamingResampler::new(8_000, 16_000).unwrap();
        let mut out8 = r8.process(&vec![-0.5f32; 4_000]);
        out8.extend(r8.flush());
        assert!((out8.len() as isize - 8_000).abs() <= 2);
    }
}
