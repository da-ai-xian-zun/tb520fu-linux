// SPDX-License-Identifier: MIT
//! Native screen recording controller backed by `wf-recorder` (`zwlr-screencopy-v1`),
//! feeding a live pulsing red duration capsule into the top status bar.

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct ScreenRecorder {
    child: Option<Child>,
    started_at: Option<Instant>,
    output_path: Option<PathBuf>,
}

impl Default for ScreenRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenRecorder {
    pub fn new() -> Self {
        Self {
            child: None,
            started_at: None,
            output_path: None,
        }
    }

    pub fn is_recording(&self) -> bool {
        self.child.is_some()
    }

    pub fn elapsed_secs(&self) -> Option<u64> {
        self.started_at.map(|t| t.elapsed().as_secs())
    }

    pub fn elapsed_label(&self) -> Option<String> {
        self.elapsed_secs().map(format_mm_ss)
    }

    /// Start recording the active Wayland output to `~/Videos/Record_YYYYMMDD_HHMMSS.mp4`.
    pub fn start(&mut self) -> Result<PathBuf, String> {
        if let Some(p) = &self.output_path {
            if self.child.is_some() {
                return Ok(p.clone());
            }
        }
        let home = std::env::var("HOME")
            .ok()
            .filter(|h| !h.trim().is_empty() && h != "/tmp")
            .ok_or_else(|| "拒绝使用不安全的 HOME 目录录屏".to_string())?;
        let dir = PathBuf::from(home).join("Videos");
        fs::create_dir_all(&dir).map_err(|e| format!("mkdir ~/Videos: {e}"))?;

        let mut now: libc::time_t = 0;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe {
            libc::time(&mut now);
            libc::localtime_r(&now, &mut tm);
        }
        let stem = format!(
            "Record_{:04}{:02}{:02}_{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        );
        let mut out_path = dir.join(format!("{stem}.mp4"));
        let mut seq = 1u32;
        while out_path.symlink_metadata().is_ok() {
            out_path = dir.join(format!("{stem}_{seq}.mp4"));
            seq += 1;
        }

        let bin = if std::path::Path::new("/usr/bin/wf-recorder").is_file() {
            "/usr/bin/wf-recorder"
        } else {
            "wf-recorder"
        };
        let child = Command::new(bin)
            .args([
                "-r",
                "60",
                "-c",
                "libx264",
                "-p",
                "preset=ultrafast",
                "-p",
                "crf=23",
                "-f",
            ])
            .arg(&out_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("wf-recorder 启动失败: {e}"))?;

        self.child = Some(child);
        self.started_at = Some(Instant::now());
        self.output_path = Some(out_path.clone());
        Ok(out_path)
    }

    /// Gracefully stop recording (`SIGINT` so `wf-recorder` flushes the MP4 moov atom)
    /// and reap the child asynchronously so the 120Hz shell loop never stalls.
    pub fn stop(&mut self) -> Option<PathBuf> {
        let mut child = self.child.take()?;
        self.started_at = None;
        let out = self.output_path.take();
        let pid = child.id() as libc::pid_t;
        if pid > 1 {
            unsafe {
                let _ = libc::kill(pid, libc::SIGINT);
            }
        }
        let _ = std::thread::Builder::new()
            .name("tb520fu-rec-reap".into())
            .spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => break,
                        Ok(None) => {
                            if Instant::now() >= deadline {
                                let _ = child.kill();
                                let _ = child.wait();
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(60));
                        }
                    }
                }
            });
        out
    }

    /// Reap an unexpected early exit (e.g. `wf-recorder` aborted). Returns `true` if state changed.
    pub fn poll_exited(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => {
                self.child = None;
                self.started_at = None;
                self.output_path = None;
                true
            }
            Ok(None) => false,
        }
    }
}

impl Drop for ScreenRecorder {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub fn format_mm_ss(secs: u64) -> String {
    let m = secs / 60;
    let s = secs % 60;
    format!("{m:02}:{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_recording_duration() {
        assert_eq!(format_mm_ss(0), "00:00");
        assert_eq!(format_mm_ss(9), "00:09");
        assert_eq!(format_mm_ss(65), "01:05");
        assert_eq!(format_mm_ss(3661), "61:01");
    }
}
