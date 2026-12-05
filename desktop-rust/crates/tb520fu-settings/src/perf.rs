// SPDX-License-Identifier: GPL-3.0-only
use std::time::Instant;

pub struct FramePerf {
    last: Option<Instant>,
    iv: Vec<f32>,
}

impl FramePerf {
    pub fn new() -> Self {
        Self {
            last: None,
            iv: Vec::new(),
        }
    }

    pub fn record_frame(&mut self) {
        let now = Instant::now();
        if let Some(prev) = self.last {
            let ms = now.duration_since(prev).as_secs_f32() * 1000.0;
            if ms > 100.0 {
                self.flush();
            } else {
                self.iv.push(ms);
                if self.iv.len() >= 240 {
                    self.flush();
                }
            }
        }
        self.last = Some(now);
    }

    pub fn flush(&mut self) {
        if let Some(st) = summarize_intervals(&self.iv) {
            eprintln!(
                "PERF settings burst frames={} avg={:.2}ms p50={:.2} p99={:.2} max={:.2} >9ms={} >16.7ms={}",
                st.frames, st.avg_ms, st.p50_ms, st.p99_ms, st.max_ms, st.over9, st.over17
            );
        }
        self.iv.clear();
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PerfSummary {
    pub frames: usize,
    pub avg_ms: f32,
    pub p50_ms: f32,
    pub p99_ms: f32,
    pub max_ms: f32,
    pub over9: usize,
    pub over17: usize,
}

pub(crate) fn summarize_intervals(iv: &[f32]) -> Option<PerfSummary> {
    if iv.len() < 8 {
        return None;
    }
    let n = iv.len();
    let sum: f32 = iv.iter().sum();
    let max_ms = iv.iter().copied().fold(0.0, f32::max);
    let over9 = iv.iter().filter(|&&x| x > 9.0).count();
    let over17 = iv.iter().filter(|&&x| x > 16.7).count();
    let mut s = iv.to_vec();
    s.sort_by(f32::total_cmp);
    Some(PerfSummary {
        frames: n + 1,
        avg_ms: sum / n as f32,
        p50_ms: s[n / 2],
        p99_ms: s[(n * 99 / 100).min(n - 1)],
        max_ms,
        over9,
        over17,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_rejects_short_bursts_under_eight_intervals() {
        assert!(summarize_intervals(&[]).is_none());
        assert!(summarize_intervals(&[8.3; 7]).is_none());
    }

    #[test]
    fn summarize_computes_percentiles_and_jank_counters_accurately() {
        let mut iv = vec![8.0_f32; 98];
        iv.push(12.5);
        iv.push(20.0);
        let st = summarize_intervals(&iv).expect("100 intervals");
        assert_eq!((st.frames, st.p50_ms, st.p99_ms, st.max_ms), (101, 8.0, 20.0, 20.0));
        assert_eq!((st.over9, st.over17), (2, 1));
    }

    #[test]
    fn flush_clears_buffer_for_both_short_and_long_bursts() {
        let mut fp = FramePerf::new();
        fp.iv.extend_from_slice(&[8.3; 4]);
        fp.flush();
        assert!(fp.iv.is_empty());
        fp.iv.extend_from_slice(&[8.3; 10]);
        fp.flush();
        assert!(fp.iv.is_empty());
    }

    #[test]
    fn record_frame_caps_burst_at_240_intervals_and_resets_after_idle_gap() {
        let mut fp = FramePerf::new();
        for _ in 0..241 {
            fp.record_frame();
        }
        assert!(fp.iv.is_empty());
        fp.iv.extend_from_slice(&[8.3; 5]);
        fp.last = Some(Instant::now() - std::time::Duration::from_millis(250));
        fp.record_frame();
        assert!(fp.iv.is_empty());
    }
}
