// SPDX-License-Identifier: MIT
//! `tb520fu-link` Wired Native Soft DP-in Session Engine (`ext_display.rs`):
//! - Host (`x86_64` KDE Plasma 6 Wayland): provisions `Virtual-TB520FU` (`2944x1840 @ 120Hz`),
//!   captures frames + decoupled `SPA_META_Cursor` via `kwin_pw_capture`, encodes changed `64x64`
//!   tiles with 4:4:4 lossless `QOI` (+ high-motion intra fallback & golden lossless convergence),
//!   and injects reverse touch/pointer/keyboard/stylus events onto `Virtual-TB520FU`.
//! - Viewer (`aarch64` Tablet Niri / Wayland): accepts authenticated `T5DP` stream on `TCP 14243`,
//!   presents 1:1 physical `2944x1840` frames via `ext_viewer::run_wayland_viewer`, and returns
//!   frame ACKs + reverse input over the full-duplex `TCP_NODELAY` socket.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use socket2::SockRef;

use crate::ext_codec::{
    diff_frame_to_shadow, qoi_encode_argb, DamageRect, EncodedTile, EncodedBatch,
    FrameTileEncoder, EXT_HEIGHT, EXT_WIDTH, NUM_TILES, TILE_WORD_COUNT,
};
use crate::ext_viewer::{
    run_wayland_viewer, ViewerCursorUpdate, ViewerMsg, MAX_CURSOR_DIM, RPKT_BUTTON, RPKT_CLOSE,
    RPKT_FRAME_ACK, RPKT_KEY, RPKT_POINTER_ABS, RPKT_SCROLL, RPKT_STYLUS,
};
use crate::input_proto::InputMsg;
use crate::input_wayland::{InputCmd, InputEngineHandle};
use crate::mesh::{monotonic_ns, T5DP_STREAM_MAGIC};
use crate::stylus::StylusFrame;
use crate::topology::EdgeSide;
use crate::transport_tls::{ClusterCrypto, T5dpAeadReader, T5dpAeadWriter};

const PROTO_VER: u8 = 1;
const PKT_CURSOR_POS: u8 = 0x01;
const PKT_CURSOR_SHAPE: u8 = 0x02;
const PKT_FRAME_TILES: u8 = 0x03;
const PKT_HEARTBEAT: u8 = 0x04;
const PKT_STOP: u8 = 0x05;

const MAX_TILE_PAYLOAD: usize = 32 * 1024;
const MAX_CURSOR_QOI_BYTES: usize = 512 * 1024;
const MAX_IN_FLIGHT_FRAMES: u32 = 2;
const MAX_FRAME_RECTS: usize = 64;
const SPA_VIDEO_FORMAT_RGBA: u32 = 11;
const SPA_VIDEO_FORMAT_BGRA: u32 = 12;

/// Validate frame geometry and compute the minimum byte length with overflow-safe arithmetic.
fn frame_byte_len(width: u32, height: u32, stride: u32) -> Option<usize> {
    if width == 0 || height == 0 || stride == 0 {
        return None;
    }
    let w = width as usize;
    let h = height as usize;
    let st = stride as usize;
    if st < w.checked_mul(4)? {
        return None;
    }
    (h - 1).checked_mul(st)?.checked_add(w.checked_mul(4)?)
}

/// Validate cursor bitmap geometry/stride/length (hard `<=256x256` cap, overflow-safe).
fn cursor_bitmap_layout(w: u32, h: u32, stride: u32) -> Option<(usize, usize, usize, usize)> {
    let bw = w as usize;
    let bh = h as usize;
    if bw == 0 || bh == 0 || bw > MAX_CURSOR_DIM || bh > MAX_CURSOR_DIM {
        return None;
    }
    let row_min = bw.checked_mul(4)?;
    let st = if stride == 0 { row_min } else { stride as usize };
    if st < row_min || st > 4 * 1024 * 1024 {
        return None;
    }
    let len = (bh - 1).checked_mul(st)?.checked_add(row_min)?;
    if len > 4 * 1024 * 1024 {
        return None;
    }
    Some((bw, bh, st, len))
}

fn cursor_qoi_max_bytes(w: u32, h: u32) -> usize {
    (w as usize)
        .saturating_mul(h as usize)
        .saturating_mul(5)
        .min(MAX_CURSOR_QOI_BYTES)
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtDisplayStatus {
    pub active: bool,
    /// `""` | `"host"` | `"viewer"`
    pub role: String,
    pub peer_node_id: String,
    pub peer_name: String,
    pub fps: f32,
    pub mbps: f32,
    pub rtt_us: u32,
}

impl ExtDisplayStatus {
    pub fn summary_badge(&self) -> String {
        if !self.active {
            return String::new();
        }
        let role_zh = if self.role == "host" { "扩展主控" } else { "副屏显示" };
        if self.fps > 0.1 {
            format!(
                "{role_zh} -> {} · {:.0} fps · {:.1} MB/s · {:.1} ms",
                self.peer_name,
                self.fps,
                self.mbps,
                (self.rtt_us as f32) / 1000.0
            )
        } else {
            format!("{role_zh} -> {} · 静态零带宽保持", self.peer_name)
        }
    }
}

fn tune_display_tcp(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let sr = SockRef::from(stream);
    let _ = sr.set_send_buffer_size(4 * 1024 * 1024);
    let _ = sr.set_recv_buffer_size(4 * 1024 * 1024);
}

/// Upgrade a blocking `T5DP` TCP client connection to TLS 1.3 mTLS + lock-free directional
/// RFC 8439 ChaCha20-Poly1305 record streams.
pub fn client_handshake(
    stream: TcpStream,
    psk: &[u8],
) -> Result<(T5dpAeadReader, T5dpAeadWriter), String> {
    if psk.is_empty() {
        return Err("empty T5DP cluster secret".into());
    }
    let crypto = ClusterCrypto::new(psk, "t5dp-host");
    crypto.upgrade_t5dp_duplex_client(
        stream,
        &T5DP_STREAM_MAGIC,
        PROTO_VER,
        EXT_WIDTH as u16,
        EXT_HEIGHT as u16,
        120,
    )
}

/// Upgrade a blocking `T5DP` TCP server connection to TLS 1.3 mTLS + lock-free directional
/// RFC 8439 ChaCha20-Poly1305 record streams.
pub fn server_handshake(
    stream: TcpStream,
    psk: &[u8],
) -> Result<((T5dpAeadReader, T5dpAeadWriter), (u16, u16, u16)), String> {
    if psk.is_empty() {
        return Err("empty T5DP cluster secret".into());
    }
    let crypto = ClusterCrypto::new(psk, "t5dp-viewer");
    crypto.upgrade_t5dp_duplex_server(stream, &T5DP_STREAM_MAGIC, PROTO_VER)
}

fn write_frame_packet_batch(
    out: &mut Vec<u8>,
    seq: u32,
    send_ts_us: u64,
    batch: &EncodedBatch<'_>,
) {
    out.clear();
    out.push(PKT_FRAME_TILES);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&send_ts_us.to_be_bytes());
    out.extend_from_slice(&(batch.len() as u16).to_be_bytes());
    for (tile_idx, codec, data) in batch.iter() {
        out.extend_from_slice(&tile_idx.to_be_bytes());
        out.push(codec);
        out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        out.extend_from_slice(data);
    }
}

#[cfg(target_arch = "x86_64")]
mod host_ffi {
    #[repr(C)]
    pub struct T5dpDamageRect {
        pub x: i32,
        pub y: i32,
        pub w: u32,
        pub h: u32,
    }

    #[repr(C)]
    pub struct T5dpKwinSession(u8);

    pub type OnFrameFn = unsafe extern "C" fn(
        userdata: *mut libc::c_void,
        bgra: *const u8,
        width: u32,
        height: u32,
        stride: u32,
        is_rgba: u32,
        rects: *const T5dpDamageRect,
        num_rects: u32,
    );

    pub type OnCursorFn = unsafe extern "C" fn(
        userdata: *mut libc::c_void,
        visible: i32,
        x: i32,
        y: i32,
        hot_x: i32,
        hot_y: i32,
        argb_bitmap: *const u8,
        bmp_w: u32,
        bmp_h: u32,
        bmp_stride: u32,
        bmp_format: u32,
    );

    extern "C" {
        pub fn t5dp_kwin_start(
            width: u32,
            height: u32,
            scale: f64,
            on_frame: OnFrameFn,
            on_cursor: OnCursorFn,
            userdata: *mut libc::c_void,
            err_buf: *mut libc::c_char,
            err_cap: usize,
        ) -> *mut T5dpKwinSession;
        pub fn t5dp_kwin_is_dead(s: *mut T5dpKwinSession) -> i32;
        pub fn t5dp_kwin_stop(s: *mut T5dpKwinSession);
    }
}

/// Query `Virtual-TB520FU` logical geometry `(vx, vy, vw, vh)` and ensure `2944x1840@120` mode on KDE.
#[cfg(target_arch = "x86_64")]
fn ensure_and_query_kwin_virtual_geom(ensure_120hz: bool) -> Option<(i32, i32, i32, i32)> {
    let out = Command::new("kscreen-doctor").arg("-o").output().ok()?;
    let raw = String::from_utf8_lossy(&out.stdout);
    // Strip ANSI escape codes
    let mut clean = String::with_capacity(raw.len());
    let mut in_esc = false;
    for ch in raw.chars() {
        if in_esc {
            if ch.is_ascii_alphabetic() {
                in_esc = false;
            }
        } else if ch == '\x1b' {
            in_esc = true;
        } else {
            clean.push(ch);
        }
    }

    let mut cur_name = String::new();
    let mut found_name = None;
    let mut has_120_active = false;
    let mut has_scale_2 = false;
    let mut geom: Option<(i32, i32, i32, i32)> = None;

    for line in clean.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Output:") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            cur_name = parts.get(1).copied().unwrap_or("").to_string();
        } else if cur_name.contains("TB520FU") {
            found_name = Some(cur_name.clone());
            if t.starts_with("Modes:") && (t.contains("@119.") || t.contains("@120.")) && t.contains("1840@1") {
                for tok in t.split_whitespace() {
                    if (tok.contains("2944x1840@119.") || tok.contains("2944x1840@120.")) && tok.contains('*') {
                        has_120_active = true;
                    }
                }
            } else if let Some(g) = t.strip_prefix("Geometry:") {
                let gp: Vec<&str> = g.split_whitespace().collect();
                if gp.len() >= 2 {
                    let xy: Vec<&str> = gp[0].split(',').collect();
                    let wh: Vec<&str> = gp[1].split('x').collect();
                    if xy.len() == 2 && wh.len() == 2 {
                        if let (Ok(x), Ok(y), Ok(w), Ok(h)) = (
                            xy[0].parse(),
                            xy[1].parse(),
                            wh[0].parse(),
                            wh[1].parse(),
                        ) {
                            geom = Some((x, y, w, h));
                        }
                    }
                }
            } else if let Some(sc) = t.strip_prefix("Scale:") {
                if sc.trim() == "2" || sc.trim() == "2.0" {
                    has_scale_2 = true;
                }
            }
        }
    }

    if ensure_120hz {
        if let Some(ref vname) = found_name {
            if !has_120_active || !has_scale_2 {
                let _ = Command::new("kscreen-doctor")
                    .arg(format!("output.{vname}.addCustomMode.2944.1840.120000.reduced"))
                    .output();
                let _ = Command::new("kscreen-doctor")
                    .arg(format!("output.{vname}.mode.2944x1840@120"))
                    .arg(format!("output.{vname}.scale.2"))
                    .output();
                return ensure_and_query_kwin_virtual_geom(false);
            }
        }
    }
    geom
}

#[cfg(target_arch = "x86_64")]
struct HostMailbox {
    /// Canonical `0xFFRRGGBB` latest frame updated incrementally by capture callbacks; no per-frame
    /// full-frame `Vec` allocation or `21.67 MB` copy is performed.
    shadow_fb: Vec<u32>,
    shadow_valid: bool,
    dirty_bits: [u64; TILE_WORD_COUNT],
    dirty_any: bool,
    pending_cursor_pos: Option<(bool, i16, i16, i16, i16)>,
    pending_cursor_shape: Option<(u16, u16, i16, i16, Vec<u8>)>,
    last_cursor_hash: u64,
    last_cursor_xy: (i32, i32, bool),
    last_cursor_hot: (i16, i16),
    cursor_px_buf: Vec<u32>,
    cursor_qoi_spare: Vec<u8>,
}

struct SharedMetrics {
    frames_window: AtomicU32,
    bytes_window: AtomicU64,
    rtt_us: AtomicU32,
}

struct ActiveSession {
    stop_flag: Arc<AtomicBool>,
    peer_node_id: String,
    peer_name: String,
    role: String,
    metrics: Arc<SharedMetrics>,
    last_sample: Mutex<(Instant, f32, f32)>,
    join: Option<JoinHandle<()>>,
    /// Socket clone used by `stop()` to `shutdown(Both)` and wake blocked handshake/readers.
    shutdown: Option<TcpStream>,
    /// Wakeup hook (host condvar notify) invoked by `stop()`.
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

fn clear_session_if_matches(
    inner: &Mutex<Option<ActiveSession>>,
    sf: &Arc<AtomicBool>,
) {
    let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
    if g.as_ref().is_some_and(|cur| Arc::ptr_eq(&cur.stop_flag, sf)) {
        *g = None;
    }
}

pub struct ExtDisplayEngine {
    inner: Arc<Mutex<Option<ActiveSession>>>,
    input_handle: InputEngineHandle,
    /// Serializes session start/accept so concurrent callers cannot race the KWin capture.
    op_lock: Arc<Mutex<()>>,
}

impl Clone for ExtDisplayEngine {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            input_handle: self.input_handle.clone(),
            op_lock: self.op_lock.clone(),
        }
    }
}

impl ExtDisplayEngine {
    pub fn new(input_handle: InputEngineHandle) -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            input_handle,
            op_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn is_active(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    pub fn active_peer_id(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|s| s.peer_node_id.clone())
    }

    pub fn status(&self) -> ExtDisplayStatus {
        let g = self.inner.lock().unwrap();
        let Some(ref s) = *g else {
            return ExtDisplayStatus::default();
        };
        let mut samp = s.last_sample.lock().unwrap();
        let el = samp.0.elapsed();
        if el >= Duration::from_millis(500) {
            let secs = el.as_secs_f32();
            let fc = s.metrics.frames_window.swap(0, Ordering::Relaxed);
            let bc = s.metrics.bytes_window.swap(0, Ordering::Relaxed);
            samp.0 = Instant::now();
            samp.1 = (fc as f32) / secs;
            samp.2 = ((bc as f32) / secs) / 1_000_000.0;
        }
        ExtDisplayStatus {
            active: true,
            role: s.role.clone(),
            peer_node_id: s.peer_node_id.clone(),
            peer_name: s.peer_name.clone(),
            fps: samp.1,
            mbps: samp.2,
            rtt_us: s.metrics.rtt_us.load(Ordering::Relaxed),
        }
    }

    pub fn stop(&self) {
        let prev = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut sess) = prev {
            sess.stop_flag.store(true, Ordering::Relaxed);
            // immediately unblock TCP readers/writers and the host condvar wait.
            if let Some(sock) = sess.shutdown.as_ref() {
                let _ = sock.shutdown(Shutdown::Both);
            }
            if let Some(ref wake) = sess.wake {
                wake();
            }
            if sess.role == "host" {
                self.input_handle.send(InputCmd::ExtDisplayRelease);
            }
            if let Some(j) = sess.join.take() {
                // Join asynchronously so tokio tasks never block
                thread::spawn(move || {
                    let _ = j.join();
                });
            }
        }
    }

    /// Accept an inbound `T5DP` TCP stream on the Viewer (Tablet Niri) side.
    ///
    /// authentication now completes *before* `self.stop()` can tear down an
    /// existing legitimate session. Network callers should prefer
    /// [`Self::accept_viewer_stream_authenticated`] after performing the PSK handshake
    /// plus interface/wifi ownership gate off the event loop.
    pub fn accept_viewer_stream(
        &self,
        stream: TcpStream,
        peer_addr: SocketAddr,
        peer_node_id: String,
        peer_name: String,
        psk: String,
        on_ended: Arc<dyn Fn() + Send + Sync>,
    ) {
        let op_guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        // never stop the live session before TLS 1.3 mTLS succeeds.
        tune_display_tcp(&stream);
        let ((rd_stream, wr_stream), _geom) = match server_handshake(stream, psk.as_bytes()) {
            Ok(res) => res,
            Err(e) => {
                crate::link_log::warn(
                    "ext_display",
                    "viewer_handshake_err",
                    format!("peer={peer_addr} err={e}"),
                );
                on_ended();
                return;
            }
        };
        self.accept_viewer_stream_ready(
            op_guard,
            rd_stream,
            wr_stream,
            peer_addr,
            peer_node_id,
            peer_name,
            on_ended,
        );
    }

    /// Accept a `T5DP` stream whose TLS 1.3 mTLS handshake and interface ownership
    /// checks already succeeded (see `mesh::preauthenticate_t5dp_stream`).
    pub fn accept_viewer_stream_authenticated(
        &self,
        duplex: (T5dpAeadReader, T5dpAeadWriter),
        peer_addr: SocketAddr,
        peer_node_id: String,
        peer_name: String,
        on_ended: Arc<dyn Fn() + Send + Sync>,
    ) {
        let op_guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.accept_viewer_stream_ready(
            op_guard,
            duplex.0,
            duplex.1,
            peer_addr,
            peer_node_id,
            peer_name,
            on_ended,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn accept_viewer_stream_ready(
        &self,
        op_guard: std::sync::MutexGuard<'_, ()>,
        mut rd_stream: T5dpAeadReader,
        wr_stream: T5dpAeadWriter,
        _peer_addr: SocketAddr,
        peer_node_id: String,
        peer_name: String,
        on_ended: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.stop();
        if let Ok(raw) = wr_stream.try_clone_socket() {
            tune_display_tcp(&raw);
        }
        let shutdown_stream = wr_stream.try_clone_socket().ok();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let metrics = Arc::new(SharedMetrics {
            frames_window: AtomicU32::new(0),
            bytes_window: AtomicU64::new(0),
            rtt_us: AtomicU32::new(400),
        });

        let sf = stop_flag.clone();
        let met = metrics.clone();
        let inner_ref = self.inner.clone();
        let input_h = self.input_handle.clone();
        let pname_toast = peer_name.clone();
        let cursor_mb = Arc::new(Mutex::new(ViewerCursorUpdate::default()));
        let on_ended_in = on_ended.clone();

        let join = match thread::Builder::new()
            .name("t5dp-viewer".into())
            .spawn(move || {
                let wake_sock = rd_stream.try_clone_socket().ok();
                input_h.send(InputCmd::ShowOsd {
                    title: format!("🖥 已接入 {pname_toast} 有线副屏 (3K 120Hz)"),
                    progress_pct: None,
                    duration_ms: 1800,
                });

                let rev_writer = Arc::new(Mutex::new(wr_stream));
                // bounded channel (blocking send = TCP backpressure); cursor updates use a
                // separate latest-wins mailbox so neither can grow without bound.
                let (v_tx, v_rx) = mpsc::sync_channel::<ViewerMsg>(2);
                let sf_net = sf.clone();
                let cursor_net = cursor_mb.clone();

                // Dedicated network reader feeding Wayland viewer channel
                let net_reader = thread::Builder::new()
                    .name("t5dp-viewer-net".into())
                    .spawn(move || {
                        let mut tag = [0u8; 1];
                        while !sf_net.load(Ordering::Relaxed) {
                            if rd_stream.read_exact(&mut tag).is_err() {
                                break;
                            }
                            met.bytes_window.fetch_add(1, Ordering::Relaxed);
                            match tag[0] {
                                PKT_CURSOR_POS => {
                                    let mut b = [0u8; 9];
                                    if rd_stream.read_exact(&mut b).is_err() {
                                        break;
                                    }
                                    met.bytes_window.fetch_add(9, Ordering::Relaxed);
                                    let vis = b[0] != 0;
                                    let x = i16::from_be_bytes([b[1], b[2]]) as i32;
                                    let y = i16::from_be_bytes([b[3], b[4]]) as i32;
                                    let hx = i16::from_be_bytes([b[5], b[6]]) as i32;
                                    let hy = i16::from_be_bytes([b[7], b[8]]) as i32;
                                    let mut g = cursor_net.lock().unwrap_or_else(|e| e.into_inner());
                                    g.pos = Some((vis, x, y, hx, hy));
                                }
                                PKT_CURSOR_SHAPE => {
                                    let mut hdr = [0u8; 12];
                                    if rd_stream.read_exact(&mut hdr).is_err() {
                                        break;
                                    }
                                    let w = u16::from_be_bytes([hdr[0], hdr[1]]) as u32;
                                    let h = u16::from_be_bytes([hdr[2], hdr[3]]) as u32;
                                    let hx = i16::from_be_bytes([hdr[4], hdr[5]]) as i32;
                                    let hy = i16::from_be_bytes([hdr[6], hdr[7]]) as i32;
                                    let qlen = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
                                    // reject oversized cursor dimensions BEFORE any allocation.
                                    if w as usize > MAX_CURSOR_DIM || h as usize > MAX_CURSOR_DIM {
                                        break;
                                    }
                                    if qlen > cursor_qoi_max_bytes(w, h) {
                                        break;
                                    }
                                    let mut qoi = vec![0u8; qlen];
                                    if rd_stream.read_exact(&mut qoi).is_err() {
                                        break;
                                    }
                                    met.bytes_window
                                        .fetch_add((12 + qlen) as u64, Ordering::Relaxed);
                                    let mut g = cursor_net.lock().unwrap_or_else(|e| e.into_inner());
                                    g.shape = Some((w, h, hx, hy, qoi));
                                }
                                PKT_FRAME_TILES => {
                                    let mut hdr = [0u8; 14];
                                    if rd_stream.read_exact(&mut hdr).is_err() {
                                        break;
                                    }
                                    let seq = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
                                    let ts_us = u64::from_be_bytes([
                                        hdr[4], hdr[5], hdr[6], hdr[7], hdr[8], hdr[9], hdr[10], hdr[11],
                                    ]);
                                    let tcnt = u16::from_be_bytes([hdr[12], hdr[13]]) as usize;
                                    if tcnt > NUM_TILES {
                                        break;
                                    }
                                    let mut tiles = Vec::with_capacity(tcnt);
                                    let mut byte_sum = 14usize;
                                    let mut bad = false;
                                    for _ in 0..tcnt {
                                        let mut th = [0u8; 5];
                                        if rd_stream.read_exact(&mut th).is_err() {
                                            bad = true;
                                            break;
                                        }
                                        let tidx = u16::from_be_bytes([th[0], th[1]]);
                                        let codec = th[2];
                                        let plen = u16::from_be_bytes([th[3], th[4]]) as usize;
                                        if (tidx as usize) >= NUM_TILES || plen > MAX_TILE_PAYLOAD {
                                            bad = true;
                                            break;
                                        }
                                        let mut data = vec![0u8; plen];
                                        if rd_stream.read_exact(&mut data).is_err() {
                                            bad = true;
                                            break;
                                        }
                                        byte_sum += 5 + plen;
                                        tiles.push(EncodedTile {
                                            tile_idx: tidx,
                                            codec,
                                            data,
                                        });
                                    }
                                    if bad {
                                        break;
                                    }
                                    met.frames_window.fetch_add(1, Ordering::Relaxed);
                                    met.bytes_window.fetch_add(byte_sum as u64, Ordering::Relaxed);
                                    if v_tx
                                        .send(ViewerMsg::Frame {
                                            seq,
                                            send_ts_us: ts_us,
                                            tiles,
                                        })
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                PKT_HEARTBEAT => {}
                                PKT_STOP => break,
                                _ => break,
                            }
                        }
                        let _ = v_tx.send(ViewerMsg::Shutdown);
                    })
                    .ok();

                let _ = run_wayland_viewer(v_rx, cursor_mb, rev_writer, sf.clone());
                sf.store(true, Ordering::Relaxed);
                // Wake the network reader if it is blocked on read_exact.
                if let Some(sock) = wake_sock {
                    let _ = sock.shutdown(Shutdown::Both);
                }
                if let Some(nr) = net_reader {
                    let _ = nr.join();
                }
                clear_session_if_matches(&inner_ref, &sf);
                on_ended_in();
            }) {
            Ok(j) => j,
            Err(e) => {
                crate::link_log::error("ext_display", "viewer_spawn_failed", e.to_string());
                on_ended();
                return;
            }
        };

        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveSession {
            stop_flag,
            peer_node_id,
            peer_name,
            role: "viewer".into(),
            metrics,
            last_sample: Mutex::new((Instant::now(), 0.0, 0.0)),
            join: Some(join),
            shutdown: shutdown_stream,
            wake: None,
        });
        drop(op_guard);
    }

    /// Start a Host (`x86_64` KDE KWin) Soft DP-in sender session to a wired tablet peer.
    #[cfg(target_arch = "x86_64")]
    pub fn start_host_to_peer(
        &self,
        peer_node_id: String,
        peer_name: String,
        target_addr: SocketAddr,
        psk: String,
        on_ended: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(), String> {
        // serialize concurrent start requests so two KWin captures never run at once.
        let op_guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.stop();
        let raw_stream =
            TcpStream::connect_timeout(&target_addr, Duration::from_secs(3))
                .map_err(|e| format!("连接平板副屏通道 {target_addr} 失败: {e}"))?;
        tune_display_tcp(&raw_stream);
        let (mut rd, mut stream) = client_handshake(raw_stream, psk.as_bytes())?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let metrics = Arc::new(SharedMetrics {
            frames_window: AtomicU32::new(0),
            bytes_window: AtomicU64::new(0),
            rtt_us: AtomicU32::new(500),
        });

        let mailbox = Arc::new((
            Mutex::new(HostMailbox {
                shadow_fb: vec![0u32; EXT_WIDTH * EXT_HEIGHT],
                shadow_valid: false,
                dirty_bits: [0u64; TILE_WORD_COUNT],
                dirty_any: false,
                pending_cursor_pos: None,
                pending_cursor_shape: None,
                last_cursor_hash: 0,
                last_cursor_xy: (-1, -1, false),
                last_cursor_hot: (0, 0),
                cursor_px_buf: Vec::with_capacity(MAX_CURSOR_DIM * MAX_CURSOR_DIM),
                cursor_qoi_spare: Vec::with_capacity(4096),
            }),
            Condvar::new(),
        ));

        struct CbCtx {
            mb: Arc<(Mutex<HostMailbox>, Condvar)>,
        }

        unsafe extern "C" fn c_on_frame(
            userdata: *mut libc::c_void,
            bgra: *const u8,
            width: u32,
            height: u32,
            stride: u32,
            is_rgba: u32,
            rects: *const host_ffi::T5dpDamageRect,
            num_rects: u32,
        ) {
            if userdata.is_null() || bgra.is_null() {
                return;
            }
            if width as usize != EXT_WIDTH || height as usize != EXT_HEIGHT {
                return;
            }
            let ctx = &*(userdata as *const CbCtx);
            // overflow-safe total length + stride >= width*4 validation.
            let Some(total_bytes) = frame_byte_len(width, height, stride) else {
                return;
            };
            // SAFETY: C validated chunk bounds; total_bytes computed with checked_mul/checked_add.
            let slice = std::slice::from_raw_parts(bgra, total_bytes);
            let mut dmg = [DamageRect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            }; MAX_FRAME_RECTS];
            let mut nrects = 0usize;
            let mut force_rect_full = false;
            if !rects.is_null() && num_rects > 0 {
                if num_rects as usize > MAX_FRAME_RECTS {
                    // >64 damage rects fold the frame to a full scan.
                    force_rect_full = true;
                } else {
                    let rslice = std::slice::from_raw_parts(rects, num_rects as usize);
                    for r in rslice {
                        dmg[nrects] = DamageRect {
                            x: r.x,
                            y: r.y,
                            w: r.w,
                            h: r.h,
                        };
                        nrects += 1;
                    }
                }
            } else {
                force_rect_full = true;
            }
            let mut g = ctx.mb.0.lock().unwrap_or_else(|e| e.into_inner());
            let changed = {
                let HostMailbox {
                    shadow_fb,
                    shadow_valid,
                    dirty_bits,
                    dirty_any,
                    ..
                } = &mut *g;
                let force_full = !*shadow_valid || force_rect_full || nrects == 0;
                let changed = diff_frame_to_shadow(
                    shadow_fb,
                    slice,
                    width as usize,
                    height as usize,
                    stride as usize,
                    is_rgba != 0,
                    &dmg[..nrects],
                    force_full,
                    dirty_bits,
                );
                *shadow_valid = true;
                if changed {
                    *dirty_any = true;
                }
                changed
            };
            if changed {
                ctx.mb.1.notify_one();
            }
        }

        unsafe extern "C" fn c_on_cursor(
            userdata: *mut libc::c_void,
            visible: i32,
            x: i32,
            y: i32,
            hot_x: i32,
            hot_y: i32,
            argb_bitmap: *const u8,
            bmp_w: u32,
            bmp_h: u32,
            bmp_stride: u32,
            bmp_format: u32,
        ) {
            if userdata.is_null() {
                return;
            }
            let ctx = &*(userdata as *const CbCtx);
            let vis = visible != 0;
            let mut g = ctx.mb.0.lock().unwrap_or_else(|e| e.into_inner());
            let mut woke = false;

            if vis
                && !argb_bitmap.is_null()
                && (bmp_format == SPA_VIDEO_FORMAT_RGBA || bmp_format == SPA_VIDEO_FORMAT_BGRA)
            {
                if let Some((bw, bh, st, len)) = cursor_bitmap_layout(bmp_w, bmp_h, bmp_stride) {
                    let raw = std::slice::from_raw_parts(argb_bitmap, len);
                    // Hash raw bitmap + dimensions + hotspot + format FIRST; unchanged shapes do not
                    // allocate or pack pixels at all.
                    let mut h = 0xcbf2_9ce4_8422_2325u64;
                    let mix = |h: &mut u64, v: u64| {
                        *h ^= v;
                        *h = h.wrapping_mul(0x0100_0000_01b3);
                    };
                    mix(&mut h, bmp_w as u64);
                    mix(&mut h, bmp_h as u64);
                    mix(&mut h, bmp_format as u64);
                    mix(&mut h, hot_x as u32 as u64);
                    mix(&mut h, hot_y as u32 as u64);
                    for ry in 0..bh {
                        let row = &raw[ry * st..ry * st + bw * 4];
                        for ch in row.as_chunks::<4>().0 {
                            let v = u32::from_ne_bytes(*ch) as u64;
                            mix(&mut h, v);
                        }
                    }
                    let clamped_hot = (
                        hot_x.clamp(-32000, 32000) as i16,
                        hot_y.clamp(-32000, 32000) as i16,
                    );
                    g.last_cursor_hot = clamped_hot;
                    if h != g.last_cursor_hash {
                        g.last_cursor_hash = h;
                        g.cursor_px_buf.clear();
                        let npx = bw * bh;
                        let cap = g.cursor_px_buf.capacity();
                        if cap < npx {
                            g.cursor_px_buf.reserve(npx - cap);
                        }
                        for ry in 0..bh {
                            let row = &raw[ry * st..ry * st + bw * 4];
                            for ch in row.as_chunks::<4>().0 {
                                let (r, gc, b, a) = if bmp_format == SPA_VIDEO_FORMAT_RGBA {
                                    (ch[0], ch[1], ch[2], ch[3])
                                } else {
                                    (ch[2], ch[1], ch[0], ch[3])
                                };
                                // KWin delivers premultiplied alpha already; keep as-is.
                                g.cursor_px_buf.push(
                                    ((a as u32) << 24)
                                        | ((r as u32) << 16)
                                        | ((gc as u32) << 8)
                                        | (b as u32),
                                );
                            }
                        }
                        let mut qoi = std::mem::take(&mut g.cursor_qoi_spare);
                        qoi.clear();
                        if qoi.capacity() < 2048 {
                            qoi.reserve(2048 - qoi.capacity());
                        }
                        qoi_encode_argb(&g.cursor_px_buf, &mut qoi);
                        g.pending_cursor_shape = Some((
                            bmp_w as u16,
                            bmp_h as u16,
                            clamped_hot.0,
                            clamped_hot.1,
                            qoi,
                        ));
                        woke = true;
                    }
                }
            }
            // Pure position frame (`bitmap_offset == 0`) or hidden cursor: keep cached hotspot
            // instead of overwriting it with meaningless zeros.
            if g.last_cursor_xy != (x, y, vis) {
                g.last_cursor_xy = (x, y, vis);
                let (hx, hy) = g.last_cursor_hot;
                g.pending_cursor_pos = Some((
                    vis,
                    x.clamp(-32000, 32000) as i16,
                    y.clamp(-32000, 32000) as i16,
                    hx,
                    hy,
                ));
                woke = true;
            }
            if woke {
                ctx.mb.1.notify_one();
            }
        }

        let sf = stop_flag.clone();
        let met = metrics.clone();
        let inner_ref = self.inner.clone();
        let input_h = self.input_handle.clone();
        let pname_toast = peer_name.clone();
        let shutdown_stream = stream.try_clone_socket().ok();
        let wake_hook: Arc<dyn Fn() + Send + Sync> = {
            let mb = mailbox.clone();
            Arc::new(move || mb.1.notify_all())
        };
        let sf_check = sf.clone();

        let join = thread::Builder::new()
            .name("t5dp-host".into())
            .spawn(move || {
                let cb_ctx = Box::new(CbCtx { mb: mailbox.clone() });
                let mut err_buf = [0 as libc::c_char; 256];
                let cap_ptr = unsafe {
                    host_ffi::t5dp_kwin_start(
                        EXT_WIDTH as u32,
                        EXT_HEIGHT as u32,
                        2.0,
                        c_on_frame,
                        c_on_cursor,
                        (&*cb_ctx as *const CbCtx) as *mut libc::c_void,
                        err_buf.as_mut_ptr(),
                        err_buf.len(),
                    )
                };
                if cap_ptr.is_null() {
                    let msg = unsafe { std::ffi::CStr::from_ptr(err_buf.as_ptr()) }
                        .to_string_lossy()
                        .into_owned();
                    crate::link_log::error("ext_display", "kwin_start_failed", msg.clone());
                    input_h.send(InputCmd::ShowOsd {
                        title: format!("❌ 副屏启动失败: {msg}"),
                        progress_pct: None,
                        duration_ms: 2800,
                    });
                    let _ = stream.shutdown(Shutdown::Both);
                    sf.store(true, Ordering::Relaxed);
                    clear_session_if_matches(&inner_ref, &sf);
                    on_ended();
                    return;
                }

                // Switch Virtual-TB520FU to 2944x1840@120Hz & scale 2.0 and cache its logical geometry
                let virt_geom = Arc::new(Mutex::new(
                    ensure_and_query_kwin_virtual_geom(true).unwrap_or((1600, 0, 1472, 920)),
                ));
                input_h.send(InputCmd::ShowOsd {
                    title: format!("🖥 已开启 {pname_toast} 有线扩展副屏 (2944×1840 120Hz)"),
                    progress_pct: None,
                    duration_ms: 2200,
                });

                let sent_seq = Arc::new(AtomicU32::new(0));
                let acked_seq = Arc::new(AtomicU32::new(0));

                // Spawn reverse reader for Frame ACKs & Reverse Touch/Pointer/Keyboard/Stylus
                let rev_join = {
                    let _ = rd.set_read_timeout(Some(Duration::from_millis(250)));
                    let sf_rev = sf.clone();
                    let ack_ref = acked_seq.clone();
                    let met_rev = met.clone();
                    let inp_rev = input_h.clone();
                    let vg_rev = virt_geom.clone();
                    let mb_wake = mailbox.clone();
                    thread::Builder::new()
                        .name("t5dp-host-rev".into())
                        .spawn(move || {
                            let mut tag = [0u8; 1];
                            let mut last_geom_refresh = Instant::now();
                            while !sf_rev.load(Ordering::Relaxed) {
                                match rd.read_exact(&mut tag) {
                                    Ok(()) => {}
                                    Err(ref e)
                                        if e.kind() == std::io::ErrorKind::WouldBlock
                                            || e.kind() == std::io::ErrorKind::TimedOut =>
                                    {
                                        if last_geom_refresh.elapsed() >= Duration::from_secs(3) {
                                            last_geom_refresh = Instant::now();
                                            if let Some(ng) = ensure_and_query_kwin_virtual_geom(false) {
                                                *vg_rev.lock().unwrap() = ng;
                                            }
                                        }
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                                match tag[0] {
                                    RPKT_FRAME_ACK => {
                                        let mut b = [0u8; 16];
                                        if rd.read_exact(&mut b).is_err() {
                                            break;
                                        }
                                        let aseq = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                                        let ts_us = u64::from_be_bytes([
                                            b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11],
                                        ]);
                                        let dec_us = u32::from_be_bytes([b[12], b[13], b[14], b[15]]) as u64;
                                        let now_us = monotonic_ns() / 1000;
                                        if now_us >= ts_us {
                                            let rtt = now_us.saturating_sub(ts_us).saturating_sub(dec_us);
                                            met_rev.rtt_us.store((rtt as u32).max(150), Ordering::Relaxed);
                                        }
                                        ack_ref.store(aseq, Ordering::Release);
                                        mb_wake.1.notify_one();
                                    }
                                    RPKT_POINTER_ABS => {
                                        let mut b = [0u8; 4];
                                        if rd.read_exact(&mut b).is_err() {
                                            break;
                                        }
                                        let nx = u16::from_be_bytes([b[0], b[1]]) as f64 / 65535.0;
                                        let ny = u16::from_be_bytes([b[2], b[3]]) as f64 / 65535.0;
                                        let (vx, vy, vw, vh) = *vg_rev.lock().unwrap();
                                        let tx = vx + ((nx * (vw as f64)).round() as i32);
                                        let ty = vy + ((ny * (vh as f64)).round() as i32);
                                        inp_rev.send(InputCmd::ExtDisplayInput(InputMsg::Enter {
                                            target_x: tx,
                                            target_y: ty,
                                            return_side: EdgeSide::Left,
                                        }));
                                    }
                                    RPKT_BUTTON => {
                                        let mut b = [0u8; 5];
                                        if rd.read_exact(&mut b).is_err() {
                                            break;
                                        }
                                        let btn = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                                        inp_rev.send(InputCmd::ExtDisplayInput(InputMsg::Button {
                                            button: btn,
                                            pressed: b[4] != 0,
                                        }));
                                    }
                                    RPKT_SCROLL => {
                                        let mut b = [0u8; 10];
                                        if rd.read_exact(&mut b).is_err() {
                                            break;
                                        }
                                        let horiz = b[0] != 0;
                                        let vm = i32::from_be_bytes([b[1], b[2], b[3], b[4]]);
                                        let d120 = i32::from_be_bytes([b[5], b[6], b[7], b[8]]);
                                        let stop = b[9] != 0;
                                        inp_rev.send(InputCmd::ExtDisplayInput(InputMsg::Scroll {
                                            horiz,
                                            value_milli: vm,
                                            discrete120: d120,
                                            is_finger: true,
                                            stop,
                                        }));
                                    }
                                    RPKT_KEY => {
                                        let mut b = [0u8; 5];
                                        if rd.read_exact(&mut b).is_err() {
                                            break;
                                        }
                                        let kc = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                                        inp_rev.send(InputCmd::ExtDisplayInput(InputMsg::Key {
                                            keycode: kc,
                                            pressed: b[4] != 0,
                                        }));
                                    }
                                    RPKT_STYLUS => {
                                        let mut b = [0u8; StylusFrame::ENCODED_LEN];
                                        if rd.read_exact(&mut b).is_err() {
                                            break;
                                        }
                                        if let Some(sf_frame) = StylusFrame::decode(&b) {
                                            inp_rev.send(InputCmd::ExtDisplayInput(
                                                InputMsg::StylusFrame(sf_frame),
                                            ));
                                        }
                                    }
                                    RPKT_CLOSE => break,
                                    _ => break,
                                }
                            }
                            sf_rev.store(true, Ordering::Relaxed);
                            mb_wake.1.notify_one();
                        })
                        .ok()
                };

                let mut encoder = FrameTileEncoder::new();
                let mut pkt_buf = Vec::with_capacity(2 * 1024 * 1024);
                let mut dirty_list: Vec<u16> = Vec::with_capacity(NUM_TILES);
                let mut last_io = Instant::now();

                while !sf.load(Ordering::Relaxed) && unsafe { host_ffi::t5dp_kwin_is_dead(cap_ptr) } == 0 {
                    let (cur_shape, cur_pos, do_frame) = {
                        let mut g = mailbox.0.lock().unwrap_or_else(|e| e.into_inner());
                        let in_flight = sent_seq
                            .load(Ordering::Relaxed)
                            .wrapping_sub(acked_seq.load(Ordering::Acquire));
                        let can_send_frame = in_flight < MAX_IN_FLIGHT_FRAMES;
                        if g.pending_cursor_shape.is_none()
                            && g.pending_cursor_pos.is_none()
                            && (!can_send_frame || !g.dirty_any)
                        {
                            let wait_ms = if encoder.has_pending_lossy_tiles() && can_send_frame {
                                14
                            } else {
                                250
                            };
                            let (ng, _) = mailbox
                                .1
                                .wait_timeout(g, Duration::from_millis(wait_ms))
                                .unwrap_or_else(|e| e.into_inner());
                            g = ng;
                        }
                        let in_flight2 = sent_seq
                            .load(Ordering::Relaxed)
                            .wrapping_sub(acked_seq.load(Ordering::Acquire));
                        let send_frame = in_flight2 < MAX_IN_FLIGHT_FRAMES && g.dirty_any;
                        (
                            g.pending_cursor_shape.take(),
                            g.pending_cursor_pos.take(),
                            send_frame,
                        )
                    };

                    if let Some((w, h, hx, hy, qoi)) = cur_shape {
                        pkt_buf.clear();
                        pkt_buf.push(PKT_CURSOR_SHAPE);
                        pkt_buf.extend_from_slice(&w.to_be_bytes());
                        pkt_buf.extend_from_slice(&h.to_be_bytes());
                        pkt_buf.extend_from_slice(&hx.to_be_bytes());
                        pkt_buf.extend_from_slice(&hy.to_be_bytes());
                        pkt_buf.extend_from_slice(&(qoi.len() as u32).to_be_bytes());
                        pkt_buf.extend_from_slice(&qoi);
                        if stream.write_all(&pkt_buf).is_err() {
                            break;
                        }
                        met.bytes_window
                            .fetch_add(pkt_buf.len() as u64, Ordering::Relaxed);
                        // Recycle the cursor QOI buffer to avoid per-shape allocations.
                        let mut g = mailbox.0.lock().unwrap_or_else(|e| e.into_inner());
                        if g.cursor_qoi_spare.capacity() < qoi.capacity() {
                            g.cursor_qoi_spare = qoi;
                        }
                        last_io = Instant::now();
                    }

                    if let Some((vis, x, y, hx, hy)) = cur_pos {
                        let mut cp = [0u8; 10];
                        cp[0] = PKT_CURSOR_POS;
                        cp[1] = u8::from(vis);
                        cp[2..4].copy_from_slice(&x.to_be_bytes());
                        cp[4..6].copy_from_slice(&y.to_be_bytes());
                        cp[6..8].copy_from_slice(&hx.to_be_bytes());
                        cp[8..10].copy_from_slice(&hy.to_be_bytes());
                        if stream.write_all(&cp).is_err() {
                            break;
                        }
                        met.bytes_window.fetch_add(10, Ordering::Relaxed);
                        last_io = Instant::now();
                    }

                    if do_frame {
                        dirty_list.clear();
                        {
                            let mut g = mailbox.0.lock().unwrap_or_else(|e| e.into_inner());
                            for (word_idx, word) in g.dirty_bits.iter_mut().enumerate() {
                                let mut w = *word;
                                *word = 0;
                                while w != 0 {
                                    let b = w.trailing_zeros() as usize;
                                    w &= w - 1;
                                    let idx = word_idx * 64 + b;
                                    if idx < NUM_TILES {
                                        dirty_list.push(idx as u16);
                                    }
                                }
                            }
                            g.dirty_any = false;
                            encoder.ingest_tiles(&g.shadow_fb, &dirty_list);
                        }
                        let batch = encoder.encode_dirty(&dirty_list);
                        if !batch.is_empty() {
                            let seq = sent_seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                            let ts_us = monotonic_ns() / 1000;
                            write_frame_packet_batch(&mut pkt_buf, seq, ts_us, &batch);
                            if stream.write_all(&pkt_buf).is_err() {
                                break;
                            }
                            met.frames_window.fetch_add(1, Ordering::Relaxed);
                            met.bytes_window
                                .fetch_add(pkt_buf.len() as u64, Ordering::Relaxed);
                            last_io = Instant::now();
                        }
                    } else if encoder.has_pending_lossy_tiles() {
                        let in_flight = sent_seq
                            .load(Ordering::Relaxed)
                            .wrapping_sub(acked_seq.load(Ordering::Acquire));
                        if in_flight < MAX_IN_FLIGHT_FRAMES {
                            let batch = encoder.encode_convergence();
                            if !batch.is_empty() {
                                let seq = sent_seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                                let ts_us = monotonic_ns() / 1000;
                                write_frame_packet_batch(&mut pkt_buf, seq, ts_us, &batch);
                                if stream.write_all(&pkt_buf).is_err() {
                                    break;
                                }
                                met.bytes_window
                                    .fetch_add(pkt_buf.len() as u64, Ordering::Relaxed);
                                last_io = Instant::now();
                            }
                        }
                    } else if last_io.elapsed() >= Duration::from_millis(900) {
                        if stream.write_all(&[PKT_HEARTBEAT]).is_err() {
                            break;
                        }
                        last_io = Instant::now();
                    }
                }

                let _ = stream.write_all(&[PKT_STOP]);
                let _ = stream.shutdown(Shutdown::Both);
                sf.store(true, Ordering::Relaxed);
                if let Some(rj) = rev_join {
                    let _ = rj.join();
                }
                unsafe {
                    host_ffi::t5dp_kwin_stop(cap_ptr);
                }
                drop(cb_ctx);
                input_h.send(InputCmd::ExtDisplayRelease);

                clear_session_if_matches(&inner_ref, &sf);
                on_ended();
            })
            .map_err(|e| format!("spawn t5dp-host failed: {e}"))?;

        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveSession {
            stop_flag,
            peer_node_id,
            peer_name,
            role: "host".into(),
            metrics,
            last_sample: Mutex::new((Instant::now(), 0.0, 0.0)),
            join: Some(join),
            shutdown: shutdown_stream,
            wake: Some(wake_hook),
        });
        // If the host thread already failed/ended before session install, clear it atomically.
        if sf_check.load(Ordering::Relaxed) {
            clear_session_if_matches(&self.inner, &sf_check);
        }
        drop(op_guard);
        Ok(())
    }

    #[cfg(not(target_arch = "x86_64"))]
    pub fn start_host_to_peer(
        &self,
        _peer_node_id: String,
        _peer_name: String,
        _target_addr: SocketAddr,
        _psk: String,
        _on_ended: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(), String> {
        Err("当前节点为平板接收端，正在向对端 PC 请求开启扩展副屏".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn t5dp_mutual_handshake_accepts_valid_psk_and_rejects_bad_psk() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let ((mut rd, mut wr), geom) =
                server_handshake(s, b"shared-secret-token-123").unwrap();
            let mut msg = [0u8; 5];
            rd.read_exact(&mut msg).unwrap();
            assert_eq!(&msg, b"frame");
            wr.write_all(b"ack01").unwrap();
            geom
        });
        let cli = TcpStream::connect(addr).unwrap();
        let (mut cli_rd, mut cli_wr) =
            client_handshake(cli, b"shared-secret-token-123").unwrap();
        cli_wr.write_all(b"frame").unwrap();
        let mut ack = [0u8; 5];
        cli_rd.read_exact(&mut ack).unwrap();
        assert_eq!(&ack, b"ack01");
        let (w, h, fps) = srv.join().unwrap();
        assert_eq!((w as usize, h as usize, fps), (EXT_WIDTH, EXT_HEIGHT, 120));

        // Mismatched PSK must fail TLS 1.3 exporter channel-binding authentication
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv2 = thread::spawn(move || {
            let (s, _) = listener2.accept().unwrap();
            server_handshake(s, b"right-token-012345")
        });
        let cli2 = TcpStream::connect(addr2).unwrap();
        let cli2_res = client_handshake(cli2, b"wrong-token-012345");
        let srv2_res = srv2.join().unwrap();
        assert!(cli2_res.is_err() || srv2_res.is_err());
    }

    #[test]
    fn frame_byte_len_rejects_overflow_and_short_stride() {
        let w = EXT_WIDTH as u32;
        let h = EXT_HEIGHT as u32;
        let stride = (EXT_WIDTH * 4) as u32;
        let need = frame_byte_len(w, h, stride).unwrap();
        assert!(need >= (EXT_HEIGHT - 1) * EXT_WIDTH * 4 + EXT_WIDTH * 4);
        assert!(frame_byte_len(0, h, stride).is_none());
        assert!(frame_byte_len(w, 0, stride).is_none());
        assert!(frame_byte_len(w, h, 0).is_none());
        assert!(frame_byte_len(w, h, stride - 4).is_none());
        // u32::MAX dimensions must never overflow/panic; stride < width*4 rejects first.
        assert!(frame_byte_len(u32::MAX, u32::MAX, u32::MAX).is_none());
        // With valid stride>=width*4 the checked result fits on 64-bit usize (still checked).
        assert!(frame_byte_len(w, u32::MAX, u32::MAX).is_some());
    }

    #[test]
    fn cursor_bitmap_layout_enforces_256_cap_and_checked_length() {
        let ok = cursor_bitmap_layout(256, 256, 1024).unwrap();
        assert_eq!(ok.0, 256);
        assert_eq!(ok.1, 256);
        assert_eq!(ok.2, 1024);
        assert_eq!(ok.3, 255 * 1024 + 256 * 4);
        assert!(cursor_bitmap_layout(257, 256, 0).is_none());
        assert!(cursor_bitmap_layout(256, 257, 0).is_none());
        assert!(cursor_bitmap_layout(65535, 65535, 0).is_none());
        assert!(cursor_bitmap_layout(0, 10, 0).is_none());
        // stride too small for width
        assert!(cursor_bitmap_layout(16, 16, 32).is_none());
        // huge stride is rejected
        assert!(cursor_bitmap_layout(16, 16, u32::MAX).is_none());
        assert_eq!(cursor_qoi_max_bytes(256, 256), 256 * 256 * 5);
        assert_eq!(cursor_qoi_max_bytes(0, 0), 0);
        assert_eq!(cursor_qoi_max_bytes(65535, 65535), MAX_CURSOR_QOI_BYTES);
        // zero stride falls back to tight width*4
        let tight = cursor_bitmap_layout(16, 16, 0).unwrap();
        assert_eq!(tight.2, 64);
        assert_eq!(tight.3, 15 * 64 + 64);
    }

    fn dummy_session(sf: Arc<AtomicBool>) -> ActiveSession {
        ActiveSession {
            stop_flag: sf,
            peer_node_id: "peer".into(),
            peer_name: "peer-name".into(),
            role: "host".into(),
            metrics: Arc::new(SharedMetrics {
                frames_window: AtomicU32::new(0),
                bytes_window: AtomicU64::new(0),
                rtt_us: AtomicU32::new(0),
            }),
            last_sample: Mutex::new((Instant::now(), 0.0, 0.0)),
            join: None,
            shutdown: None,
            wake: None,
        }
    }

    #[test]
    fn stale_session_cleanup_uses_arc_ptr_eq_and_never_wipes_new_session() {
        let inner = Mutex::new(None::<ActiveSession>);
        let sf1 = Arc::new(AtomicBool::new(false));
        let sf2 = Arc::new(AtomicBool::new(false));
        *inner.lock().unwrap() = Some(dummy_session(sf2.clone()));
        // Session 1's late failure must NOT clear session 2 (Arc::ptr_eq mismatch).
        clear_session_if_matches(&inner, &sf1);
        assert!(inner.lock().unwrap().is_some());
        // Session 2's own cleanup clears it.
        clear_session_if_matches(&inner, &sf2);
        assert!(inner.lock().unwrap().is_none());
    }
}
