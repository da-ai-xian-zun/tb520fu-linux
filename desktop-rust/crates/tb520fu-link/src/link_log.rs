// SPDX-License-Identifier: MIT
//! Low-overhead persistent JSONL state-transition & diagnostic logger for `tb520fu-link`.
//!
//! Modeled after `tb520fu-daemon::telemetry` so multi-day cross-device diagnostics survive
//! daemon restarts and OS reboots without adding idle CPU wakeups or fragmented UFS writes:
//! - Daily JSONL files under `~/.local/state/tb520fu-link/link-YYYY-MM-DD.jsonl` (`0600`),
//!   automatically pruning files older than 14 days on day rollover.
//! - Zero fastpath logging: `UDP 14242` input/audio/PTP packets and 4 ms mixer ticks only
//!   bump lock-free `AtomicU64` counters; deltas are piggybacked onto discrete events.
//! - RAM batching: normal `info` transitions accumulate in memory and flush in batches of
//!   16 lines or every 3 minutes (piggybacked on existing housekeep ticks; 0 disk I/O when idle).
//! - Immediate fault capture: `warn` / `error` events and `daemon_start` / `daemon_stop`
//!   boundaries flush immediately to disk and mirror to `stderr` (`journalctl`).

use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

pub const LINK_LOG_SCHEMA_VERSION: u8 = 1;
/// Minimum valid post-NTP Unix timestamp in milliseconds (`2023-11-14T22:13:20Z`).
pub const MIN_VALID_UNIX_MS: u64 = 1_700_000_000_000;

const FLUSH_BATCH_LINES: usize = 16;
const FLUSH_MAX_AGE_MS: u64 = 180_000; // 3 minutes
const MAX_PENDING_LINES: usize = 128;
const RECENT_RING_CAP: usize = 128;
const RETENTION_DAYS: i64 = 14;
const MAX_DAILY_FILE_BYTES: u64 = 16 * 1024 * 1024;

struct FastpathAtomics {
    udp_in_pkts: AtomicU64,
    udp_aud_pkts: AtomicU64,
    udp_ptp_pkts: AtomicU64,
    udp_fwd_pkts: AtomicU64,
    udp_mac_drop: AtomicU64,
    aud_resyncs: AtomicU64,
}

impl FastpathAtomics {
    const fn new() -> Self {
        Self {
            udp_in_pkts: AtomicU64::new(0),
            udp_aud_pkts: AtomicU64::new(0),
            udp_ptp_pkts: AtomicU64::new(0),
            udp_fwd_pkts: AtomicU64::new(0),
            udp_mac_drop: AtomicU64::new(0),
            aud_resyncs: AtomicU64::new(0),
        }
    }

    fn take_snapshot(&self) -> Option<FastpathStats> {
        let in_pkts = self.udp_in_pkts.swap(0, Ordering::Relaxed);
        let aud_pkts = self.udp_aud_pkts.swap(0, Ordering::Relaxed);
        let ptp_pkts = self.udp_ptp_pkts.swap(0, Ordering::Relaxed);
        let fwd_pkts = self.udp_fwd_pkts.swap(0, Ordering::Relaxed);
        let mac_drop = self.udp_mac_drop.swap(0, Ordering::Relaxed);
        let aud_resync = self.aud_resyncs.swap(0, Ordering::Relaxed);
        if in_pkts == 0
            && aud_pkts == 0
            && ptp_pkts == 0
            && fwd_pkts == 0
            && mac_drop == 0
            && aud_resync == 0
        {
            None
        } else {
            Some(FastpathStats {
                in_pkts,
                aud_pkts,
                ptp_pkts,
                fwd_pkts,
                mac_drop,
                aud_resync,
            })
        }
    }
}

static FASTPATH: FastpathAtomics = FastpathAtomics::new();
static GLOBAL_LOGGER: OnceLock<LinkLogger> = OnceLock::new();

#[inline]
pub fn inc_udp_in() {
    FASTPATH.udp_in_pkts.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn inc_udp_audio() {
    FASTPATH.udp_aud_pkts.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn inc_udp_ptp() {
    FASTPATH.udp_ptp_pkts.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn inc_udp_forwarded() {
    FASTPATH.udp_fwd_pkts.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn inc_udp_mac_drop() {
    FASTPATH.udp_mac_drop.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn inc_audio_resync() {
    FASTPATH.aud_resyncs.fetch_add(1, Ordering::Relaxed);
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FastpathStats {
    #[serde(skip_serializing_if = "is_zero")]
    pub in_pkts: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub aud_pkts: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub ptp_pkts: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub fwd_pkts: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub mac_drop: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub aud_resync: u64,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

#[derive(Debug, Serialize)]
struct LinkLogRecord<'a> {
    v: u8,
    ts_ms: u64,
    up_ms: u64,
    node: &'a str,
    lvl: &'a str,
    cat: &'a str,
    ev: &'a str,
    msg: &'a str,
    #[serde(skip_serializing_if = "is_zero_u32")]
    suppressed: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    stats: Option<FastpathStats>,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

struct RateSlot {
    last_emit: Instant,
    suppressed: u32,
}

struct LoggerInner {
    dir: PathBuf,
    node_label: String,
    started_at: Instant,
    last_flush_at: Instant,
    last_pruned_day: String,
    pending: Vec<(u64, String)>,
    recent: VecDeque<String>,
    ratelimits: HashMap<String, RateSlot>,
}

pub struct LinkLogger {
    inner: Mutex<LoggerInner>,
    atomics: &'static FastpathAtomics,
}

pub fn default_log_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("TB520FU_LINK_LOG_DIR") {
        if !explicit.trim().is_empty() {
            return PathBuf::from(explicit);
        }
    }
    if let Ok(state_home) = std::env::var("XDG_STATE_HOME") {
        if !state_home.trim().is_empty() {
            return PathBuf::from(state_home).join("tb520fu-link");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            let candidate = PathBuf::from(home).join(".local/state/tb520fu-link");
            if ensure_private_dir(&candidate).is_ok() {
                return candidate;
            }
        }
    }
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/tb520fu-link-state-{uid}"))
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(dir)
}

impl LinkLogger {
    pub fn with_dir(dir: PathBuf, node_label: impl Into<String>) -> Self {
        let now = Instant::now();
        Self {
            inner: Mutex::new(LoggerInner {
                dir,
                node_label: node_label.into(),
                started_at: now,
                last_flush_at: now,
                last_pruned_day: String::new(),
                pending: Vec::with_capacity(FLUSH_BATCH_LINES),
                recent: VecDeque::with_capacity(RECENT_RING_CAP),
                ratelimits: HashMap::new(),
            }),
            atomics: &FASTPATH,
        }
    }

    pub fn log_dir(&self) -> PathBuf {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dir
            .clone()
    }

    pub fn record(&self, lvl: &str, cat: &str, ev: &str, msg: &str, force_flush: bool) {
        self.record_at(now_unix_ms(), lvl, cat, ev, msg, 0, force_flush, true);
    }

    pub fn record_ratelimited(
        &self,
        key: &str,
        cooldown_ms: u64,
        lvl: &str,
        cat: &str,
        ev: &str,
        msg: &str,
    ) {
        let suppressed = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if let Some(slot) = g.ratelimits.get_mut(key) {
                if now.duration_since(slot.last_emit).as_millis() < u128::from(cooldown_ms) {
                    slot.suppressed = slot.suppressed.saturating_add(1);
                    return;
                }
                let sup = slot.suppressed;
                slot.last_emit = now;
                slot.suppressed = 0;
                sup
            } else {
                if g.ratelimits.len() > 256 {
                    g.ratelimits.clear();
                }
                g.ratelimits.insert(
                    key.to_string(),
                    RateSlot {
                        last_emit: now,
                        suppressed: 0,
                    },
                );
                0
            }
        };
        let urgent = lvl == "warn" || lvl == "error";
        self.record_at(now_unix_ms(), lvl, cat, ev, msg, suppressed, urgent, true);
    }

    #[allow(clippy::too_many_arguments)]
    fn record_at(
        &self,
        ts_ms: u64,
        lvl: &str,
        cat: &str,
        ev: &str,
        msg: &str,
        suppressed: u32,
        force_flush: bool,
        mirror_stderr: bool,
    ) {
        let stats = self.atomics.take_snapshot();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let up_ms = g.started_at.elapsed().as_millis() as u64;
        let rec = LinkLogRecord {
            v: LINK_LOG_SCHEMA_VERSION,
            ts_ms,
            up_ms,
            node: &g.node_label,
            lvl,
            cat,
            ev,
            msg,
            suppressed,
            stats,
        };
        let Ok(line) = serde_json::to_string(&rec) else {
            return;
        };

        if mirror_stderr
            && (lvl == "warn"
                || lvl == "error"
                || ev == "daemon_start"
                || ev == "daemon_stop"
                || ev == "tcp_connected"
                || ev == "tcp_disconnected")
        {
            if suppressed > 0 {
                eprintln!(
                    "tb520fu-link [{lvl}] {cat}/{ev}: {msg} (+{suppressed} suppressed)"
                );
            } else {
                eprintln!("tb520fu-link [{lvl}] {cat}/{ev}: {msg}");
            }
        }

        if g.recent.len() >= RECENT_RING_CAP {
            g.recent.pop_front();
        }
        g.recent.push_back(line.clone());

        if g.pending.len() >= MAX_PENDING_LINES {
            g.pending.remove(0);
        }
        g.pending.push((ts_ms, line));

        let aged = g.last_flush_at.elapsed().as_millis() >= u128::from(FLUSH_MAX_AGE_MS);
        let urgent = force_flush || lvl == "warn" || lvl == "error";
        if urgent || g.pending.len() >= FLUSH_BATCH_LINES || aged {
            flush_locked(&mut g);
        }
    }

    pub fn housekeep_tick(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.pending.is_empty() {
            return;
        }
        if g.last_flush_at.elapsed().as_millis() >= u128::from(FLUSH_MAX_AGE_MS) {
            flush_locked(&mut g);
        }
    }

    pub fn flush_now(&self) -> Option<PathBuf> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        flush_locked(&mut g)
    }

    pub fn recent_lines(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recent
            .iter()
            .cloned()
            .collect()
    }
}

fn flush_locked(g: &mut LoggerInner) -> Option<PathBuf> {
    let now_ts = now_unix_ms();
    // Gate pre-NTP timestamps (`1970-*`) so Qualcomm cold-boot epoch never creates bogus files.
    let valid_clock = g
        .pending
        .iter()
        .any(|(ts, _)| *ts >= MIN_VALID_UNIX_MS)
        || now_ts >= MIN_VALID_UNIX_MS;
    if !valid_clock {
        return None;
    }

    if ensure_private_dir(&g.dir).is_err() {
        return None;
    }

    let fallback_day = format_utc_day(now_ts);
    if g.last_pruned_day != fallback_day {
        if let Some(cur_days) = parse_day_to_epoch_days(&fallback_day) {
            prune_old_log_files(&g.dir, cur_days, RETENTION_DAYS);
        }
        g.last_pruned_day = fallback_day.clone();
    }

    let mut last_path: Option<PathBuf> = None;
    if g.pending.is_empty() {
        return Some(g.dir.join(format!("link-{fallback_day}.jsonl")));
    }

    let batch = std::mem::take(&mut g.pending);
    let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
    for (ts, line) in batch {
        let day = if ts >= MIN_VALID_UNIX_MS {
            format_utc_day(ts)
        } else {
            fallback_day.clone()
        };
        if let Some(last) = grouped.last_mut().filter(|(d, _)| d == &day) {
            last.1.push(line);
        } else {
            grouped.push((day, vec![line]));
        }
    }

    for (day, lines) in grouped {
        let path = g.dir.join(format!("link-{day}.jsonl"));
        if let Ok(meta) = fs::metadata(&path) {
            if meta.len() >= MAX_DAILY_FILE_BYTES {
                last_path = Some(path);
                continue;
            }
        }
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
        {
            let mut payload = String::new();
            for l in lines {
                payload.push_str(&l);
                payload.push('\n');
            }
            let _ = file.write_all(payload.as_bytes());
            last_path = Some(path);
        }
    }
    g.last_flush_at = Instant::now();
    last_path
}

fn prune_old_log_files(dir: &Path, current_epoch_days: i64, keep_days: i64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for ent in entries.flatten() {
        let name = ent.file_name();
        let Some(s) = name.to_str() else {
            continue;
        };
        let Some(day_part) = s
            .strip_prefix("link-")
            .and_then(|rest| rest.strip_suffix(".jsonl"))
        else {
            continue;
        };
        if let Some(file_days) = parse_day_to_epoch_days(day_part) {
            if current_epoch_days - file_days > keep_days {
                let _ = fs::remove_file(ent.path());
            }
        }
    }
}

pub fn init(node_id: &str, display_name: &str) {
    let label = if display_name.trim().is_empty() {
        node_id.to_string()
    } else {
        display_name.to_string()
    };
    let _ = GLOBAL_LOGGER.set(LinkLogger::with_dir(default_log_dir(), label));
}

fn global() -> &'static LinkLogger {
    GLOBAL_LOGGER.get_or_init(|| LinkLogger::with_dir(default_log_dir(), "local"))
}

pub fn info(cat: &str, ev: &str, msg: impl AsRef<str>) {
    global().record("info", cat, ev, msg.as_ref(), false);
}

pub fn boundary(cat: &str, ev: &str, msg: impl AsRef<str>) {
    global().record("info", cat, ev, msg.as_ref(), true);
}

pub fn warn(cat: &str, ev: &str, msg: impl AsRef<str>) {
    global().record("warn", cat, ev, msg.as_ref(), true);
}

pub fn error(cat: &str, ev: &str, msg: impl AsRef<str>) {
    global().record("error", cat, ev, msg.as_ref(), true);
}

pub fn warn_ratelimited(
    key: &str,
    cooldown_ms: u64,
    cat: &str,
    ev: &str,
    msg: impl AsRef<str>,
) {
    global().record_ratelimited(key, cooldown_ms, "warn", cat, ev, msg.as_ref());
}

pub fn housekeep_tick() {
    if let Some(l) = GLOBAL_LOGGER.get() {
        l.housekeep_tick();
    }
}

pub fn flush_now() -> Option<PathBuf> {
    global().flush_now()
}

pub fn active_log_dir() -> PathBuf {
    if let Some(l) = GLOBAL_LOGGER.get() {
        l.log_dir()
    } else {
        default_log_dir()
    }
}

/// Read the latest `max_lines` JSONL records across daily `link-YYYY-MM-DD.jsonl` files in `dir`.
pub fn read_tail_lines(dir: &Path, max_lines: usize) -> (Vec<PathBuf>, Vec<String>) {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.starts_with("link-") && s.ends_with(".jsonl"))
        })
        .collect();
    files.sort();

    if max_lines == 0 || files.is_empty() {
        return (files, Vec::new());
    }

    let mut ring: VecDeque<String> = VecDeque::with_capacity(max_lines.min(1024));
    // Walk newest files needed to satisfy `max_lines`
    let mut collected_from_newest: Vec<Vec<String>> = Vec::new();
    let mut total = 0usize;
    for path in files.iter().rev() {
        if let Ok(f) = fs::File::open(path) {
            let lines: Vec<String> = BufReader::new(f)
                .lines()
                .map_while(Result::ok)
                .filter(|l| !l.trim().is_empty())
                .collect();
            total += lines.len();
            collected_from_newest.push(lines);
            if total >= max_lines {
                break;
            }
        }
    }
    for chunk in collected_from_newest.into_iter().rev() {
        for line in chunk {
            if ring.len() >= max_lines {
                ring.pop_front();
            }
            ring.push_back(line);
        }
    }
    (files, ring.into_iter().collect())
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Howard Hinnant's civil-from-days algorithm (`YYYY-MM-DD` in UTC).
pub fn format_utc_day(unix_ms: u64) -> String {
    let days = (unix_ms / 86_400_000) as i64;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn civil_from_days(z_in: i64) -> (i64, u32, u32) {
    let z = z_in + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

fn days_from_civil(y_in: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y_in - 1 } else { y_in };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { (m - 3) as u64 } else { (m + 9) as u64 };
    let doy = (153 * mp + 2) / 5 + (d as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

fn parse_day_to_epoch_days(day: &str) -> Option<i64> {
    if day.len() != 10 || &day[4..5] != "-" || &day[7..8] != "-" {
        return None;
    }
    let y: i64 = day[0..4].parse().ok()?;
    let m: u32 = day[5..7].parse().ok()?;
    let d: u32 = day[8..10].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_log_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "tb520fu-link-log-{tag}-{}-{}",
            std::process::id(),
            now_unix_ms()
        ))
    }

    #[test]
    fn civil_date_roundtrips_and_batches_until_threshold_or_warn() {
        assert_eq!(format_utc_day(1_797_379_200_000), "2026-12-16");
        assert_eq!(
            parse_day_to_epoch_days("2026-12-16"),
            Some(1_797_379_200_000 / 86_400_000)
        );

        let dir = temp_log_dir("batch");
        let _ = fs::remove_dir_all(&dir);
        let logger = LinkLogger::with_dir(dir.clone(), "yoga-tb520fu");
        let valid_ts = 1_797_380_000_000u64; // 2026-12-16

        // 5 normal `info` transitions must stay buffered in RAM (zero disk files created yet!)
        for i in 0..5 {
            logger.record_at(
                valid_ts + i * 100,
                "info",
                "input",
                "cursor_warp",
                "acer -> yoga-tb520fu",
                0,
                false,
                false,
            );
        }
        assert!(!dir.exists(), "info batch below 16 must not touch disk early");

        // A `warn` event must immediately flush all 6 records to disk!
        logger.record_at(
            valid_ts + 900,
            "warn",
            "mesh",
            "tcp_disconnected",
            "peer=acer dur_ms=4120 reason=read: invalid frame length 1953719668",
            0,
            false,
            false,
        );
        let day_file = dir.join("link-2026-12-16.jsonl");
        assert!(day_file.is_file());
        let (_, lines) = read_tail_lines(&dir, 50);
        assert_eq!(lines.len(), 6);
        let last_v: serde_json::Value = serde_json::from_str(&lines[5]).unwrap();
        assert_eq!(last_v["lvl"], "warn");
        assert_eq!(last_v["cat"], "mesh");
        assert_eq!(last_v["ev"], "tcp_disconnected");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_ntp_timestamps_do_not_create_1970_files_and_retention_prunes_stale_days() {
        let dir = temp_log_dir("prentp");
        let _ = fs::remove_dir_all(&dir);
        let logger = LinkLogger::with_dir(dir.clone(), "yoga-tb520fu");

        // Simulate Qualcomm 1970-02-16 RTC epoch before NTP sync
        logger.record_at(
            3_979_615_000,
            "warn",
            "mesh",
            "daemon_start",
            "pre-ntp boot",
            0,
            true,
            false,
        );
        // Note: `flush_locked` checks `now_unix_ms()` too; to deterministically test pre-NTP
        // file naming & old-file retention, seed an old 2026-11-01 file and flush today!
        ensure_private_dir(&dir).unwrap();
        let stale = dir.join("link-2026-11-01.jsonl");
        let recent = dir.join("link-2026-12-10.jsonl");
        fs::write(&stale, "{\"ev\":\"old\"}\n").unwrap();
        fs::write(&recent, "{\"ev\":\"recent\"}\n").unwrap();

        prune_old_log_files(
            &dir,
            parse_day_to_epoch_days("2026-12-16").unwrap(),
            RETENTION_DAYS,
        );
        assert!(!stale.exists(), "files >14 days old must be pruned");
        assert!(recent.exists(), "files <=14 days old must be retained");
        assert!(
            !dir.join("link-1970-02-16.jsonl").exists(),
            "1970 pre-NTP filename must never be created"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ratelimiter_suppresses_burst_and_reports_suppressed_count() {
        let dir = temp_log_dir("rate");
        let _ = fs::remove_dir_all(&dir);
        let logger = LinkLogger::with_dir(dir.clone(), "acer");

        for _ in 0..5 {
            logger.record_ratelimited(
                "dial:desktop",
                60_000,
                "warn",
                "mesh",
                "tcp_dial_err",
                "connect timeout",
            );
        }
        let lines = logger.recent_lines();
        assert_eq!(
            lines.len(),
            1,
            "4 duplicate warnings inside 60s cooldown must be suppressed"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
