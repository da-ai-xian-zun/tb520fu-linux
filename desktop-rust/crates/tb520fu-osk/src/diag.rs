// SPDX-License-Identifier: MIT
//! Always-on, zero-UI-blocking structured diagnostic logger for `tb520fu-osk` (hosted inside
//! `tb520fu-shell`).
//!
//! - Writes newline-delimited JSON records to `~/.local/state/tb520fu/osk-diag.jsonl` on a
//!   dedicated background writer thread (`sync_channel(512)` with `try_send`, `< 1 µs` on UI/D-Bus
//!   threads, zero disk I/O stalls) and auto-rotates at `2 MiB` -> `osk-diag.jsonl.1` (`<= 4 MiB` total).
//! - Privacy-clean by construction: never logs raw keystrokes, passwords, Pinyin strings, or
//!   committed text — only structural key categories (`"ascii_alpha"`, `"digit"`, `"space"`,
//!   `"BackSpace"`, `"Return"`, `"punct"`, `"cjk_or_text"`, `"nav"`).
//! - Captures:
//!   1. Cold/first-tap frames & keys after every `osk_show` (`first_frame`, `first_key`).
//!   2. Every slow key (`queue_us + rpc_us >= 10_000` µs = `10 ms`, or fallback `>= 5 ms`) and
//!      every slow frame (`render_us + present_us >= 8_500` µs = `8.5 ms` or `dirty_wait_us >= 20_000` µs).
//!   3. Every `PrimeOnScreenMode` / `EnterOnScreenMode` / `ReassertOnScreenMode` duration.
//!   4. Periodic long-uptime `heartbeat` (every 60s when active, every 600s when idle) tracking
//!      process uptime, `VmRSS`, open FD count, `AtlasBank` shelf usage & resets, `TextEngine`
//!      shape/swash cache resets, Vulkan WSI stage timings & swapchain rebuilds, and rolling latency stats.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tb520fu_ui::canvas::AtlasStats;
use tb520fu_ui::vk_renderer::WsiStageSample;

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB per file (<= 4 MiB with .1 rotation)
const SLOW_KEY_US: u64 = 10_000; // 10.0 ms
const SLOW_FALLBACK_KEY_US: u64 = 5_000; // 5.0 ms
const SLOW_PRIME_US: u64 = 80_000; // 80.0 ms
const SLOW_RENDER_PRESENT_US: u64 = 8_500; // 8.5 ms (> 120 Hz 8.33 ms vblank budget)
const SLOW_DIRTY_WAIT_US: u64 = 20_000; // 20.0 ms (> 1 frame wait on wl_surface.frame)

pub fn default_diag_log_path() -> PathBuf {
    if let Ok(custom) = std::env::var("TB520FU_OSK_DIAG_PATH") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(state_home) = std::env::var("XDG_STATE_HOME") {
        let trimmed = state_home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("tb520fu/osk-diag.jsonl");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/debian".into());
    PathBuf::from(home).join(".local/state/tb520fu/osk-diag.jsonl")
}

/// Classify a key identifier or committed string into a privacy-safe category label
/// (never recording actual characters, Pinyin syllables, clipboard items, or passwords).
pub fn classify_key_category(raw: &str, is_commit_text: bool) -> &'static str {
    if is_commit_text {
        if raw == " " {
            return "space";
        }
        let mut chars = raw.chars();
        if let (Some(c0), None) = (chars.next(), chars.next()) {
            if c0.is_ascii_alphabetic() {
                return "ascii_alpha";
            }
            if c0.is_ascii_digit() {
                return "digit";
            }
            if c0.is_ascii_punctuation() || is_cjk_punct(c0) {
                return "punct";
            }
        }
        return "cjk_or_text";
    }
    match raw {
        "space" | " " => "space",
        "BackSpace" | "Delete" => "BackSpace",
        "Return" | "KP_Enter" => "Return",
        "Escape" => "Escape",
        "Tab" => "Tab",
        "Left" | "Right" | "Up" | "Down" | "Home" | "End" | "Page_Up" | "Page_Down" => "nav",
        "comma" | "period" | "apostrophe" | "slash" | "minus" | "equal" | "semicolon" | "at" => {
            "punct"
        }
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            if b.is_ascii_alphabetic() {
                "ascii_alpha"
            } else if b.is_ascii_digit() {
                "digit"
            } else {
                "punct"
            }
        }
        _ => "other_key",
    }
}

fn is_cjk_punct(c: char) -> bool {
    matches!(
        c,
        '，' | '。' | '？' | '！' | '、' | '：' | '；' | '“' | '”' | '‘' | '’' | '（' | '）'
            | '【' | '】' | '《' | '》' | '—' | '…' | '·' | '￥' | '～' | '「' | '」'
    )
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn update_atomic_max(slot: &AtomicU64, val: u64) {
    let mut cur = slot.load(Ordering::Relaxed);
    while val > cur {
        match slot.compare_exchange_weak(cur, val, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

pub struct OskDiag {
    started_at: Instant,
    trace_all: bool,
    active: AtomicBool,
    tx: OnceLock<mpsc::SyncSender<String>>,
    seq: AtomicU64,
    first_keys_budget: AtomicU32,
    first_frame_pending: AtomicBool,
    last_stderr_warn_ms: AtomicU64,

    // Rolling window counters (drained on each heartbeat)
    win_keys: AtomicU64,
    win_slow_keys: AtomicU64,
    win_fallbacks: AtomicU64,
    win_key_queue_sum_us: AtomicU64,
    win_key_queue_max_us: AtomicU64,
    win_key_rpc_sum_us: AtomicU64,
    win_key_rpc_max_us: AtomicU64,

    win_frames: AtomicU64,
    win_slow_frames: AtomicU64,
    win_render_sum_us: AtomicU64,
    win_render_max_us: AtomicU64,
    win_present_sum_us: AtomicU64,
    win_present_max_us: AtomicU64,
    win_dirty_wait_max_us: AtomicU64,
}

static GLOBAL_DIAG: OnceLock<OskDiag> = OnceLock::new();

impl OskDiag {
    pub fn global() -> &'static Self {
        GLOBAL_DIAG.get_or_init(|| Self {
            started_at: Instant::now(),
            trace_all: std::env::var("TB520FU_OSK_DIAG_ALL")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false),
            active: AtomicBool::new(false),
            tx: OnceLock::new(),
            seq: AtomicU64::new(1),
            first_keys_budget: AtomicU32::new(0),
            first_frame_pending: AtomicBool::new(false),
            last_stderr_warn_ms: AtomicU64::new(0),
            win_keys: AtomicU64::new(0),
            win_slow_keys: AtomicU64::new(0),
            win_fallbacks: AtomicU64::new(0),
            win_key_queue_sum_us: AtomicU64::new(0),
            win_key_queue_max_us: AtomicU64::new(0),
            win_key_rpc_sum_us: AtomicU64::new(0),
            win_key_rpc_max_us: AtomicU64::new(0),
            win_frames: AtomicU64::new(0),
            win_slow_frames: AtomicU64::new(0),
            win_render_sum_us: AtomicU64::new(0),
            win_render_max_us: AtomicU64::new(0),
            win_present_sum_us: AtomicU64::new(0),
            win_present_max_us: AtomicU64::new(0),
            win_dirty_wait_max_us: AtomicU64::new(0),
        })
    }

    /// Spawn the background ring-rotating JSONL writer thread inside `tb520fu-shell`
    /// (skipped automatically in headless `tb520fu-osk --render-png` / unit tests unless called).
    pub fn init_host(&'static self) {
        self.init_host_with_path(default_diag_log_path());
    }

    pub fn init_host_with_path(&'static self, path: PathBuf) {
        if self.tx.get().is_some() {
            return;
        }
        let (tx, rx) = mpsc::sync_channel::<String>(512);
        if self.tx.set(tx).is_err() {
            return;
        }
        self.active.store(true, Ordering::Release);
        let log_path_disp = path.display().to_string();
        let _ = std::thread::Builder::new()
            .name("tb520fu-osk-log".into())
            .spawn(move || writer_loop(path, rx));

        self.emit_line(format!(
            "{{\"ts\":{},\"up_s\":0,\"ev\":\"boot\",\"pid\":{},\"trace_all\":{},\"path\":{:?}}}",
            unix_ms(),
            std::process::id(),
            self.trace_all,
            log_path_disp
        ));
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn uptime_s(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    #[inline]
    pub fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }

    fn emit_line(&self, line: String) {
        if let Some(tx) = self.tx.get() {
            let _ = tx.try_send(line);
        }
    }

    fn warn_stderr_ratelimited(&self, msg: &str) {
        let now_ms = self.started_at.elapsed().as_millis() as u64;
        let prev = self.last_stderr_warn_ms.load(Ordering::Relaxed);
        if prev == 0 || now_ms.saturating_sub(prev) >= 2_000 {
            self.last_stderr_warn_ms.store(now_ms, Ordering::Relaxed);
            tb520fu_sys::journal::warn(
                "tb520fu-osk",
                "diag_slow_path",
                serde_json::json!({ "msg": msg }),
            );
        }
    }

    pub fn record_lifecycle(
        &self,
        action: &str,
        owner: &str,
        mode: &str,
        lang: &str,
        ic_focused: bool,
    ) {
        if !self.is_active() {
            return;
        }
        if action == "show" {
            self.first_keys_budget.store(3, Ordering::Relaxed);
            self.first_frame_pending.store(true, Ordering::Relaxed);
        }
        self.emit_line(format!(
            "{{\"ts\":{},\"up_s\":{},\"ev\":\"lifecycle\",\"act\":\"{}\",\"owner\":\"{}\",\"mode\":\"{}\",\"lang\":\"{}\",\"ic\":{}}}",
            unix_ms(),
            self.uptime_s(),
            action,
            owner,
            mode,
            lang,
            ic_focused
        ));
    }

    pub fn record_prime(&self, kind: &str, queue_us: u64, rpc_us: u64, ok: bool) {
        if !self.is_active() {
            return;
        }
        let total_us = queue_us.saturating_add(rpc_us);
        self.emit_line(format!(
            "{{\"ts\":{},\"up_s\":{},\"ev\":\"prime\",\"kind\":\"{}\",\"q_ms\":{:.2},\"rpc_ms\":{:.2},\"ok\":{}}}",
            unix_ms(),
            self.uptime_s(),
            kind,
            queue_us as f64 / 1000.0,
            rpc_us as f64 / 1000.0,
            ok
        ));
        if total_us >= SLOW_PRIME_US {
            self.warn_stderr_ratelimited(&format!(
                "slow IME mode op kind={kind} q={:.1}ms rpc={:.1}ms ok={ok}",
                queue_us as f64 / 1000.0,
                rpc_us as f64 / 1000.0
            ));
        }
    }

    pub fn record_key_rpc(
        &self,
        seq: u64,
        op: &str,
        key_cat: &str,
        queue_us: u64,
        rpc_us: u64,
        fallback: bool,
    ) {
        if !self.is_active() {
            return;
        }
        let total_us = queue_us.saturating_add(rpc_us);
        self.win_keys.fetch_add(1, Ordering::Relaxed);
        if fallback {
            self.win_fallbacks.fetch_add(1, Ordering::Relaxed);
        }
        self.win_key_queue_sum_us
            .fetch_add(queue_us, Ordering::Relaxed);
        update_atomic_max(&self.win_key_queue_max_us, queue_us);
        self.win_key_rpc_sum_us.fetch_add(rpc_us, Ordering::Relaxed);
        update_atomic_max(&self.win_key_rpc_max_us, rpc_us);

        let is_slow = total_us >= SLOW_KEY_US || (fallback && total_us >= SLOW_FALLBACK_KEY_US);
        if is_slow {
            self.win_slow_keys.fetch_add(1, Ordering::Relaxed);
        }

        let is_first = {
            let mut cur = self.first_keys_budget.load(Ordering::Relaxed);
            let mut claimed = false;
            while cur > 0 {
                match self.first_keys_budget.compare_exchange_weak(
                    cur,
                    cur - 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        claimed = true;
                        break;
                    }
                    Err(actual) => cur = actual,
                }
            }
            claimed
        };

        if is_slow || is_first || self.trace_all {
            let ev = if is_slow {
                "slow_key"
            } else if is_first {
                "first_key"
            } else {
                "key"
            };
            self.emit_line(format!(
                "{{\"ts\":{},\"up_s\":{},\"ev\":\"{}\",\"seq\":{},\"op\":\"{}\",\"cat\":\"{}\",\"q_ms\":{:.2},\"rpc_ms\":{:.2},\"tot_ms\":{:.2},\"fb\":{}}}",
                unix_ms(),
                self.uptime_s(),
                ev,
                seq,
                op,
                key_cat,
                queue_us as f64 / 1000.0,
                rpc_us as f64 / 1000.0,
                total_us as f64 / 1000.0,
                fallback
            ));
            if is_slow {
                self.warn_stderr_ratelimited(&format!(
                    "slow_key seq={seq} op={op} cat={key_cat} q={:.1}ms rpc={:.1}ms fb={fallback}",
                    queue_us as f64 / 1000.0,
                    rpc_us as f64 / 1000.0
                ));
            }
        }
    }

    pub fn record_touch_state(&self, phase: &str, state_us: u64, frame_age_us: u64) {
        if !self.is_active() {
            return;
        }
        if state_us >= 3_000 || self.trace_all {
            self.emit_line(format!(
                "{{\"ts\":{},\"up_s\":{},\"ev\":\"touch_ui\",\"phase\":\"{}\",\"state_ms\":{:.2},\"pending_frame_ms\":{:.2}}}",
                unix_ms(),
                self.uptime_s(),
                phase,
                state_us as f64 / 1000.0,
                frame_age_us as f64 / 1000.0
            ));
        }
    }

    pub fn record_frame(
        &self,
        surface: &str,
        dirty_wait_us: u64,
        render_us: u64,
        present_us: u64,
        wsi: WsiStageSample,
    ) {
        if !self.is_active() {
            return;
        }
        let draw_total_us = render_us.saturating_add(present_us);
        self.win_frames.fetch_add(1, Ordering::Relaxed);
        self.win_render_sum_us
            .fetch_add(render_us, Ordering::Relaxed);
        update_atomic_max(&self.win_render_max_us, render_us);
        self.win_present_sum_us
            .fetch_add(present_us, Ordering::Relaxed);
        update_atomic_max(&self.win_present_max_us, present_us);
        update_atomic_max(&self.win_dirty_wait_max_us, dirty_wait_us);

        let is_slow =
            draw_total_us >= SLOW_RENDER_PRESENT_US || dirty_wait_us >= SLOW_DIRTY_WAIT_US;
        if is_slow {
            self.win_slow_frames.fetch_add(1, Ordering::Relaxed);
        }
        let is_first =
            surface == "osk_global" && self.first_frame_pending.swap(false, Ordering::Relaxed);

        if is_slow || is_first || self.trace_all {
            let ev = if is_slow {
                "slow_frame"
            } else if is_first {
                "first_frame"
            } else {
                "frame"
            };
            self.emit_line(format!(
                "{{\"ts\":{},\"up_s\":{},\"ev\":\"{}\",\"surf\":\"{}\",\"wait_ms\":{:.2},\"ren_ms\":{:.2},\"pres_ms\":{:.2},\"atlas_ms\":{:.2},\"fence_ms\":{:.2},\"acq_ms\":{:.2},\"sub_ms\":{:.2},\"inst\":{},\"reb\":{}}}",
                unix_ms(),
                self.uptime_s(),
                ev,
                surface,
                dirty_wait_us as f64 / 1000.0,
                render_us as f64 / 1000.0,
                present_us as f64 / 1000.0,
                wsi.atlas_upload_us as f64 / 1000.0,
                wsi.fence_wait_us as f64 / 1000.0,
                wsi.acquire_us as f64 / 1000.0,
                wsi.submit_present_us as f64 / 1000.0,
                wsi.instances,
                wsi.swapchain_rebuilds
            ));
            if is_slow {
                self.warn_stderr_ratelimited(&format!(
                    "slow_frame surf={surface} wait={:.1}ms ren={:.1}ms pres={:.1}ms (atlas={:.1} fence={:.1} acq={:.1}) inst={}",
                    dirty_wait_us as f64 / 1000.0,
                    render_us as f64 / 1000.0,
                    present_us as f64 / 1000.0,
                    wsi.atlas_upload_us as f64 / 1000.0,
                    wsi.fence_wait_us as f64 / 1000.0,
                    wsi.acquire_us as f64 / 1000.0,
                    wsi.instances
                ));
            }
        }
    }

    pub fn has_window_activity(&self) -> bool {
        self.win_keys.load(Ordering::Relaxed) > 0 || self.win_frames.load(Ordering::Relaxed) > 0
    }

    pub fn emit_heartbeat(
        &self,
        atlas: AtlasStats,
        shell_shape_cache: usize,
        osk_shape_cache: usize,
        swash_resets: u64,
        wsi_rebuilds: u64,
    ) {
        if !self.is_active() {
            return;
        }
        let keys = self.win_keys.swap(0, Ordering::Relaxed);
        let slow_keys = self.win_slow_keys.swap(0, Ordering::Relaxed);
        let fallbacks = self.win_fallbacks.swap(0, Ordering::Relaxed);
        let q_sum = self.win_key_queue_sum_us.swap(0, Ordering::Relaxed);
        let q_max = self.win_key_queue_max_us.swap(0, Ordering::Relaxed);
        let rpc_sum = self.win_key_rpc_sum_us.swap(0, Ordering::Relaxed);
        let rpc_max = self.win_key_rpc_max_us.swap(0, Ordering::Relaxed);

        let frames = self.win_frames.swap(0, Ordering::Relaxed);
        let slow_frames = self.win_slow_frames.swap(0, Ordering::Relaxed);
        let ren_sum = self.win_render_sum_us.swap(0, Ordering::Relaxed);
        let ren_max = self.win_render_max_us.swap(0, Ordering::Relaxed);
        let pres_sum = self.win_present_sum_us.swap(0, Ordering::Relaxed);
        let pres_max = self.win_present_max_us.swap(0, Ordering::Relaxed);
        let wait_max = self.win_dirty_wait_max_us.swap(0, Ordering::Relaxed);

        let q_avg_ms = if keys > 0 {
            (q_sum as f64 / keys as f64) / 1000.0
        } else {
            0.0
        };
        let rpc_avg_ms = if keys > 0 {
            (rpc_sum as f64 / keys as f64) / 1000.0
        } else {
            0.0
        };
        let ren_avg_ms = if frames > 0 {
            (ren_sum as f64 / frames as f64) / 1000.0
        } else {
            0.0
        };
        let pres_avg_ms = if frames > 0 {
            (pres_sum as f64 / frames as f64) / 1000.0
        } else {
            0.0
        };

        let rss_kb = probe_self_rss_kb();
        let fds = probe_self_fd_count();

        self.emit_line(format!(
            "{{\"ts\":{},\"up_s\":{},\"ev\":\"heartbeat\",\"rss_kb\":{},\"fds\":{},\"atlas_ep\":{},\"r8_y\":{},\"rgba_y\":{},\"glyphs\":{},\"icons\":{},\"r8_rst\":{},\"rgba_rst\":{},\"sh_cache\":{},\"osk_cache\":{},\"swash_rst\":{},\"wsi_reb\":{},\"keys\":{},\"slow_keys\":{},\"fb\":{},\"q_avg_ms\":{:.2},\"q_max_ms\":{:.2},\"rpc_avg_ms\":{:.2},\"rpc_max_ms\":{:.2},\"frames\":{},\"slow_frames\":{},\"ren_avg_ms\":{:.2},\"ren_max_ms\":{:.2},\"pres_avg_ms\":{:.2},\"pres_max_ms\":{:.2},\"wait_max_ms\":{:.2}}}",
            unix_ms(),
            self.uptime_s(),
            rss_kb,
            fds,
            atlas.epoch,
            atlas.r8_cur_y,
            atlas.rgba_cur_y,
            atlas.glyphs_len,
            atlas.icons_len,
            atlas.r8_resets,
            atlas.rgba_resets,
            shell_shape_cache,
            osk_shape_cache,
            swash_resets,
            wsi_rebuilds,
            keys,
            slow_keys,
            fallbacks,
            q_avg_ms,
            q_max as f64 / 1000.0,
            rpc_avg_ms,
            rpc_max as f64 / 1000.0,
            frames,
            slow_frames,
            ren_avg_ms,
            ren_max as f64 / 1000.0,
            pres_avg_ms,
            pres_max as f64 / 1000.0,
            wait_max as f64 / 1000.0
        ));
    }
}

fn probe_self_rss_kb() -> u64 {
    let Ok(statm) = fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    let pages = statm
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let page_kb = (unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64) / 1024;
    pages.saturating_mul(page_kb)
}

fn probe_self_fd_count() -> usize {
    fs::read_dir("/proc/self/fd")
        .map(|it| it.count())
        .unwrap_or(0)
}

fn open_append(path: &Path) -> Option<(BufWriter<File>, u64)> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    Some((BufWriter::new(file), len))
}

fn rotate_log(path: &Path) -> Option<(BufWriter<File>, u64)> {
    let mut bak = path.as_os_str().to_os_string();
    bak.push(".1");
    let _ = fs::rename(path, PathBuf::from(bak));
    open_append(path)
}

fn writer_loop(path: PathBuf, rx: mpsc::Receiver<String>) {
    let mut writer_state = open_append(&path);
    while let Ok(first) = rx.recv() {
        if writer_state.is_none() {
            writer_state = open_append(&path);
        }
        let mut batch = vec![first];
        while batch.len() < 64 {
            match rx.try_recv() {
                Ok(next) => batch.push(next),
                Err(_) => break,
            }
        }
        if let Some((ref mut w, ref mut written)) = writer_state {
            for line in &batch {
                if writeln!(w, "{line}").is_ok() {
                    *written = written.saturating_add(line.len() as u64 + 1);
                }
            }
            let _ = w.flush();
            if *written >= MAX_LOG_BYTES {
                drop(writer_state.take());
                writer_state = rotate_log(&path);
            }
        } else {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

/// Format a human-readable diagnostic report from `osk-diag.jsonl` (and `.1` if present)
/// for `tb520fu-osk diag` / `tb520fu-osk --diag [--tail N]`.
pub fn format_diag_report(path: &Path, tail_n: usize) -> Result<String, String> {
    let mut bak_os = path.as_os_str().to_os_string();
    bak_os.push(".1");
    let bak_path = PathBuf::from(bak_os);

    let mut files = Vec::new();
    if bak_path.exists() {
        files.push(bak_path);
    }
    if path.exists() {
        files.push(path.to_path_buf());
    }
    if files.is_empty() {
        return Err(format!(
            "诊断日志尚未生成: {} (请确认 tb520fu-shell 已运行)",
            path.display()
        ));
    }

    let mut total_lines = 0usize;
    let mut boots = 0usize;
    let mut heartbeats = 0usize;
    let mut slow_keys = 0usize;
    let mut slow_frames = 0usize;
    let mut primes = 0usize;
    let mut slow_primes = 0usize;
    let mut last_boot: Option<serde_json::Value> = None;
    let mut last_hb: Option<serde_json::Value> = None;
    let mut notable: std::collections::VecDeque<String> =
        std::collections::VecDeque::with_capacity(tail_n.max(1) + 1);

    for fp in &files {
        let f = File::open(fp).map_err(|e| format!("无法读取 {}: {e}", fp.display()))?;
        for line in BufReader::new(f).lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            total_lines += 1;
            let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                continue;
            };
            let ev = v.get("ev").and_then(|x| x.as_str()).unwrap_or("");
            match ev {
                "boot" => {
                    boots += 1;
                    last_boot = Some(v);
                }
                "heartbeat" => {
                    heartbeats += 1;
                    last_hb = Some(v);
                }
                "slow_key" => {
                    slow_keys += 1;
                    push_bounded(&mut notable, trimmed.to_string(), tail_n);
                }
                "slow_frame" => {
                    slow_frames += 1;
                    push_bounded(&mut notable, trimmed.to_string(), tail_n);
                }
                "prime" => {
                    primes += 1;
                    let q = v.get("q_ms").and_then(|x| x.as_f64()).unwrap_or(0.0);
                    let r = v.get("rpc_ms").and_then(|x| x.as_f64()).unwrap_or(0.0);
                    if q + r >= 80.0 {
                        slow_primes += 1;
                    }
                    push_bounded(&mut notable, trimmed.to_string(), tail_n);
                }
                "first_frame" | "first_key" | "lifecycle" => {
                    push_bounded(&mut notable, trimmed.to_string(), tail_n);
                }
                _ => {}
            }
        }
    }

    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "=== TB520FU OSK 虚拟键盘全链路诊断报告 ===");
    let _ = writeln!(out, "日志文件: {} (共扫描 {} 条记录)", path.display(), total_lines);
    let _ = writeln!(
        out,
        "累计统计: 启动={} 次 | 心跳={} 次 | 慢击键(>10ms)={} | 慢渲染帧(>8.5ms/等帧>20ms)={} | IME预热={} (慢预热>80ms={})",
        boots, heartbeats, slow_keys, slow_frames, primes, slow_primes
    );
    if let Some(b) = &last_boot {
        let _ = writeln!(
            out,
            "当前实例: pid={} trace_all={}",
            b.get("pid").and_then(|x| x.as_u64()).unwrap_or(0),
            b.get("trace_all").and_then(|x| x.as_bool()).unwrap_or(false)
        );
    }
    if let Some(hb) = &last_hb {
        let _ = writeln!(
            out,
            "最新心跳: up={}s RSS={}KB FDs={} | Atlas(ep={}, r8_y={}/2048, rgba_y={}/2048, glyphs={}, icons={}, r8_rst={}, rgba_rst={}) | Cache(sh={}, osk={}, swash_rst={}, wsi_reb={})",
            hb.get("up_s").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("rss_kb").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("fds").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("atlas_ep").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("r8_y").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("rgba_y").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("glyphs").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("icons").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("r8_rst").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("rgba_rst").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("sh_cache").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("osk_cache").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("swash_rst").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("wsi_reb").and_then(|x| x.as_u64()).unwrap_or(0),
        );
        let _ = writeln!(
            out,
            "窗口延迟: keys={} (slow={}, fb={}) q_avg={:.2}ms/max={:.2}ms rpc_avg={:.2}ms/max={:.2}ms | frames={} (slow={}) ren_avg={:.2}ms/max={:.2}ms pres_avg={:.2}ms/max={:.2}ms wait_max={:.2}ms",
            hb.get("keys").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("slow_keys").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("fb").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("q_avg_ms").and_then(|x| x.as_f64()).unwrap_or(0.0),
            hb.get("q_max_ms").and_then(|x| x.as_f64()).unwrap_or(0.0),
            hb.get("rpc_avg_ms").and_then(|x| x.as_f64()).unwrap_or(0.0),
            hb.get("rpc_max_ms").and_then(|x| x.as_f64()).unwrap_or(0.0),
            hb.get("frames").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("slow_frames").and_then(|x| x.as_u64()).unwrap_or(0),
            hb.get("ren_avg_ms").and_then(|x| x.as_f64()).unwrap_or(0.0),
            hb.get("ren_max_ms").and_then(|x| x.as_f64()).unwrap_or(0.0),
            hb.get("pres_avg_ms").and_then(|x| x.as_f64()).unwrap_or(0.0),
            hb.get("pres_max_ms").and_then(|x| x.as_f64()).unwrap_or(0.0),
            hb.get("wait_max_ms").and_then(|x| x.as_f64()).unwrap_or(0.0),
        );
    }
    let _ = writeln!(out, "最近 {} 条关键事件 (slow_key / slow_frame / first_* / prime / lifecycle):", notable.len());
    for entry in notable {
        let _ = writeln!(out, "  {entry}");
    }
    Ok(out)
}

fn push_bounded(q: &mut std::collections::VecDeque<String>, item: String, cap: usize) {
    let cap = cap.max(1);
    if q.len() >= cap {
        q.pop_front();
    }
    q.push_back(item);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_classifier_never_leaks_raw_characters_or_passwords() {
        assert_eq!(classify_key_category("a", false), "ascii_alpha");
        assert_eq!(classify_key_category("Z", false), "ascii_alpha");
        assert_eq!(classify_key_category("7", false), "digit");
        assert_eq!(classify_key_category("BackSpace", false), "BackSpace");
        assert_eq!(classify_key_category("Return", false), "Return");
        assert_eq!(classify_key_category("Left", false), "nav");
        assert_eq!(classify_key_category("comma", false), "punct");
        assert_eq!(classify_key_category("，", true), "punct");
        assert_eq!(classify_key_category("SecretPassword123!", true), "cjk_or_text");
        assert_eq!(classify_key_category("你好世界", true), "cjk_or_text");
    }

    #[test]
    fn rotation_and_report_formatter_parse_records_cleanly() {
        let dir = std::env::temp_dir().join(format!("tb520fu-osk-diag-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("osk-diag.jsonl");
        fs::write(
            &log_path,
            "{\"ts\":1,\"up_s\":0,\"ev\":\"boot\",\"pid\":42,\"trace_all\":false,\"path\":\"x\"}\n\
             {\"ts\":2,\"up_s\":10,\"ev\":\"slow_key\",\"seq\":1,\"op\":\"type_key\",\"cat\":\"ascii_alpha\",\"q_ms\":1.20,\"rpc_ms\":14.50,\"tot_ms\":15.70,\"fb\":false}\n\
             {\"ts\":3,\"up_s\":60,\"ev\":\"heartbeat\",\"rss_kb\":220000,\"fds\":84,\"atlas_ep\":1,\"r8_y\":512,\"rgba_y\":240,\"glyphs\":310,\"icons\":42,\"r8_rst\":0,\"rgba_rst\":0,\"sh_cache\":120,\"osk_cache\":88,\"swash_rst\":0,\"wsi_reb\":0,\"keys\":50,\"slow_keys\":1,\"fb\":0,\"q_avg_ms\":0.12,\"q_max_ms\":1.20,\"rpc_avg_ms\":0.85,\"rpc_max_ms\":14.50,\"frames\":95,\"slow_frames\":0,\"ren_avg_ms\":0.45,\"ren_max_ms\":1.30,\"pres_avg_ms\":1.10,\"pres_max_ms\":3.40,\"wait_max_ms\":4.20}\n",
        )
        .unwrap();
        let report = format_diag_report(&log_path, 10).unwrap();
        assert!(report.contains("pid=42"));
        assert!(report.contains("慢击键(>10ms)=1"));
        assert!(report.contains("RSS=220000KB"));
        let _ = fs::remove_dir_all(&dir);
    }
}
