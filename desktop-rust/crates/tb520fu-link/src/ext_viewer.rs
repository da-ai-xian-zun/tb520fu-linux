// SPDX-License-Identifier: MIT
//! Pure-Rust Wayland Fullscreen 1:1 Physical-Pixel Viewer (`2944x1840 @ 120Hz`) + Decoupled
//! Hardware-Speed Cursor Subsurface + Reverse Touch/Pointer/Keyboard/Stylus Capture for Tablet Niri.

use std::ffi::CString;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface, wl_touch,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1, zwp_idle_inhibitor_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use crate::ext_codec::{
    decode_tile_into_fb, qoi_decode_argb, EncodedTile, EXT_HEIGHT, EXT_WIDTH, NUM_TILES,
    TILES_X, TILES_Y, TILE_SIZE, TILE_WORD_COUNT,
};
use crate::input_proto::{
    KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTSHIFT, KEY_RIGHTALT, KEY_RIGHTCTRL, KEY_RIGHTSHIFT,
};
use crate::stylus::{find_nvt_pen_evdev_node, StylusEvdevConfig, StylusEvdevTranslator, StylusFrame};

const KEY_Q: u32 = 16;
const BTN_LEFT: u32 = 0x110;
pub const MAX_CURSOR_DIM: usize = 256;
const STALE_WORDS: usize = TILE_WORD_COUNT;

pub const RPKT_FRAME_ACK: u8 = 0x81;
pub const RPKT_POINTER_ABS: u8 = 0x82;
pub const RPKT_BUTTON: u8 = 0x83;
pub const RPKT_SCROLL: u8 = 0x84;
pub const RPKT_KEY: u8 = 0x85;
pub const RPKT_STYLUS: u8 = 0x86;
pub const RPKT_CLOSE: u8 = 0x87;

pub enum ViewerMsg {
    Frame {
        seq: u32,
        send_ts_us: u64,
        tiles: Vec<EncodedTile>,
    },
    Shutdown,
}

/// Latest-wins cursor mailbox shared by the network reader and the Wayland main thread.
#[derive(Default)]
pub struct ViewerCursorUpdate {
    pub pos: Option<(bool, i32, i32, i32, i32)>,
    pub shape: Option<(u32, u32, i32, i32, Vec<u8>)>,
}

/// Bounded per-slot stale-tile bitset (`336 B` for two 21-word slots) used to sync double slots.
struct SlotStale {
    stale: [[u64; STALE_WORDS]; 2],
}

impl SlotStale {
    fn new() -> Self {
        Self {
            stale: [[0u64; STALE_WORDS]; 2],
        }
    }

    fn on_written(&mut self, written_slot: usize, changed: &[u64; STALE_WORDS]) {
        let written = written_slot & 1;
        let other = 1 - written;
        for w in 0..STALE_WORDS {
            self.stale[other][w] |= changed[w];
        }
        self.stale[written].fill(0);
    }

    fn take_stale(&mut self, dst_slot: usize) -> [u64; STALE_WORDS] {
        let dst = dst_slot & 1;
        let out = self.stale[dst];
        self.stale[dst].fill(0);
        out
    }
}

fn cursor_shape_in_bounds(w: u32, h: u32) -> bool {
    (w as usize) <= MAX_CURSOR_DIM && (h as usize) <= MAX_CURSOR_DIM
}

fn create_memfd(name: &str, byte_len: usize) -> Result<(OwnedFd, *mut u8), String> {
    let cname = CString::new(name).map_err(|e| e.to_string())?;
    let fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(format!("memfd_create: {}", std::io::Error::last_os_error()));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::ftruncate(owned.as_raw_fd(), byte_len as libc::off_t) } != 0 {
        return Err(format!("ftruncate: {}", std::io::Error::last_os_error()));
    }
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            byte_len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            owned.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(format!("mmap: {}", std::io::Error::last_os_error()));
    }
    Ok((owned, ptr as *mut u8))
}

struct ShmBacking {
    _fd: OwnedFd,
    ptr: *mut u32,
    pixel_len: usize,
    _pool: wl_shm_pool::WlShmPool,
    buffers: [wl_buffer::WlBuffer; 2],
    busy: [bool; 2],
    cur_slot: usize,
    stale: SlotStale,
}

impl ShmBacking {
    fn new(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<ViewerWlState>,
        w: usize,
        h: usize,
        argb: bool,
        tag_base: usize,
    ) -> Result<Self, String> {
        let single_px = w * h;
        let total_bytes = single_px * 4 * 2;
        let (fd, raw_ptr) = create_memfd("tb520fu-ext-shm", total_bytes)?;
        let pool = shm.create_pool(fd.as_fd(), total_bytes as i32, qh, ());
        let fmt = if argb {
            wl_shm::Format::Argb8888
        } else {
            wl_shm::Format::Xrgb8888
        };
        let b0 = pool.create_buffer(
            0,
            w as i32,
            h as i32,
            (w * 4) as i32,
            fmt,
            qh,
            tag_base,
        );
        let b1 = pool.create_buffer(
            (single_px * 4) as i32,
            w as i32,
            h as i32,
            (w * 4) as i32,
            fmt,
            qh,
            tag_base + 1,
        );
        // Prefill both slots with the standby background (or transparent for ARGB cursor shm)
        // so the first configure/frame never shows uninitialized pixels and no 21.67 MB master_fb
        // copy is ever required.
        unsafe {
            let all = std::slice::from_raw_parts_mut(raw_ptr as *mut u32, single_px * 2);
            if !argb {
                all.fill(0xff0f_172a);
            } else {
                all.fill(0);
            }
        }
        Ok(Self {
            _fd: fd,
            ptr: raw_ptr as *mut u32,
            pixel_len: single_px,
            _pool: pool,
            buffers: [b0, b1],
            busy: [false, false],
            cur_slot: 0,
            stale: SlotStale::new(),
        })
    }

    fn slot_slice_mut(&mut self, slot: usize) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr.add(slot * self.pixel_len), self.pixel_len) }
    }

    fn pick_write_slot(&mut self) -> Option<usize> {
        let slot = pick_free_slot(self.busy, self.cur_slot)?;
        self.cur_slot = slot;
        Some(slot)
    }

    /// Copy every tile marked stale in `dst_slot` from the other (newer) slot.
    fn sync_stale_from_other(&mut self, dst_slot: usize) {
        let bits = self.stale.take_stale(dst_slot);
        let src_slot = 1 - (dst_slot & 1);
        for (word_idx, &word) in bits.iter().enumerate() {
            let mut w = word;
            while w != 0 {
                let bit = w.trailing_zeros() as usize;
                let tile_idx = word_idx * 64 + bit;
                w &= w - 1;
                if tile_idx >= NUM_TILES {
                    break;
                }
                let (x0, y0, tw, th) = crate::ext_codec::tile_geometry(tile_idx);
                for ry in 0..th {
                    let off = (y0 + ry) * EXT_WIDTH + x0;
                    let src = unsafe { self.ptr.add(src_slot * self.pixel_len + off) };
                    let dst = unsafe { self.ptr.add(dst_slot * self.pixel_len + off) };
                    unsafe {
                        std::ptr::copy_nonoverlapping(src, dst, tw);
                    }
                }
            }
        }
    }

    fn mark_written(&mut self, slot: usize, changed: &[u64; STALE_WORDS]) {
        self.stale.on_written(slot, changed);
    }
}

/// Pure slot picker: prefer alternating slots; return `None` when both are still busy
/// (caller must defer the frame instead of overwriting slot 0).
fn pick_free_slot(busy: [bool; 2], cur_slot: usize) -> Option<usize> {
    let next = 1 - (cur_slot & 1);
    if !busy[next] {
        Some(next)
    } else if !busy[cur_slot & 1] {
        Some(cur_slot & 1)
    } else {
        None
    }
}

#[inline]
fn tile_bit(bits: &[u64; STALE_WORDS], idx: usize) -> bool {
    if idx >= NUM_TILES {
        return false;
    }
    (bits[idx / 64] & (1u64 << (idx % 64))) != 0
}

/// Emit row-run `damage_buffer` rectangles from dirty tile bitset (full screen => <= 29 rects).
fn for_each_tile_run(bits: &[u64; STALE_WORDS], mut f: impl FnMut(i32, i32, i32, i32)) {
    for ty in 0..TILES_Y {
        let mut tx = 0usize;
        while tx < TILES_X {
            if !tile_bit(bits, ty * TILES_X + tx) {
                tx += 1;
                continue;
            }
            let start = tx;
            tx += 1;
            while tx < TILES_X && tile_bit(bits, ty * TILES_X + tx) {
                tx += 1;
            }
            let x = (start * TILE_SIZE) as i32;
            let y = (ty * TILE_SIZE) as i32;
            let w = (((tx - start) * TILE_SIZE) as i32).min(EXT_WIDTH as i32 - x);
            let h = (TILE_SIZE as i32).min(EXT_HEIGHT as i32 - y);
            if w > 0 && h > 0 {
                f(x, y, w, h);
            }
        }
    }
}

impl Drop for ShmBacking {
    fn drop(&mut self) {
        for b in &self.buffers {
            b.destroy();
        }
        self._pool.destroy();
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.pixel_len * 4 * 2);
        }
    }
}

struct ViewerWlState {
    compositor: Option<wl_compositor::WlCompositor>,
    subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    idle_mgr: Option<zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    touch: Option<wl_touch::WlTouch>,

    main_surface: Option<wl_surface::WlSurface>,
    main_viewport: Option<wp_viewport::WpViewport>,
    xdg_surf: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    _idle_inhibitor: Option<zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1>,

    cursor_surface: Option<wl_surface::WlSurface>,
    cursor_sub: Option<wl_subsurface::WlSubsurface>,
    cursor_viewport: Option<wp_viewport::WpViewport>,

    main_shm: Option<ShmBacking>,
    cursor_shm: Option<ShmBacking>,

    logical_w: i32,
    logical_h: i32,
    configured: bool,
    configure_pending: bool,
    closed: bool,
    focused: Arc<AtomicBool>,

    cur_visible: bool,
    cur_x: i32,
    cur_y: i32,
    cur_hot_x: i32,
    cur_hot_y: i32,
    cur_bmp_w: u32,
    cur_bmp_h: u32,
    cursor_displayed: bool,
    cursor_bmp_cached: bool,
    cursor_last_slot: usize,

    // Touch gesture tracking (1-finger tap/drag vs 2-finger smooth scroll)
    touch_points: Vec<(i32, f64, f64)>,
    two_finger_prev: Option<(f64, f64)>,
    touch_left_down: bool,

    // Modifier tracking for Ctrl+Alt+Shift+Q local escape shortcut
    ctrl_held: bool,
    alt_held: bool,
    shift_held: bool,

    rev_writer: Option<Arc<Mutex<crate::transport_tls::T5dpAeadWriter>>>,
}

impl ViewerWlState {
    fn send_rev(&mut self, pkt: &[u8]) {
        let err = if let Some(ref w) = self.rev_writer {
            let mut g = w.lock().unwrap_or_else(|e| e.into_inner());
            g.write_all(pkt).is_err()
        } else {
            false
        };
        if err {
            self.closed = true;
        }
    }

    fn norm_coords(&self, lx: f64, ly: f64) -> (u16, u16) {
        let w = (self.logical_w.max(1)) as f64;
        let h = (self.logical_h.max(1)) as f64;
        let nx = ((lx / w).clamp(0.0, 1.0) * 65535.0).round() as u16;
        let ny = ((ly / h).clamp(0.0, 1.0) * 65535.0).round() as u16;
        (nx, ny)
    }

    fn send_abs_pos(&mut self, lx: f64, ly: f64) {
        let (nx, ny) = self.norm_coords(lx, ly);
        let mut pkt = [0u8; 5];
        pkt[0] = RPKT_POINTER_ABS;
        pkt[1..3].copy_from_slice(&nx.to_be_bytes());
        pkt[3..5].copy_from_slice(&ny.to_be_bytes());
        self.send_rev(&pkt);
    }

    fn send_button(&mut self, button: u32, pressed: bool) {
        let mut pkt = [0u8; 6];
        pkt[0] = RPKT_BUTTON;
        pkt[1..5].copy_from_slice(&button.to_be_bytes());
        pkt[5] = u8::from(pressed);
        self.send_rev(&pkt);
    }

    fn send_scroll(&mut self, horiz: bool, val_milli: i32, disc120: i32, stop: bool) {
        let mut pkt = [0u8; 11];
        pkt[0] = RPKT_SCROLL;
        pkt[1] = u8::from(horiz);
        pkt[2..6].copy_from_slice(&val_milli.to_be_bytes());
        pkt[6..10].copy_from_slice(&disc120.to_be_bytes());
        pkt[10] = u8::from(stop);
        self.send_rev(&pkt);
    }

    fn send_key(&mut self, keycode: u32, pressed: bool) {
        let mut pkt = [0u8; 6];
        pkt[0] = RPKT_KEY;
        pkt[1..5].copy_from_slice(&keycode.to_be_bytes());
        pkt[5] = u8::from(pressed);
        self.send_rev(&pkt);
    }

    /// Commit the main surface after an xdg configure, syncing stale tiles on the picked slot.
    fn commit_main_configure(&mut self) -> bool {
        let (Some(ref msurf), Some(ref mut mshm)) = (&self.main_surface, &mut self.main_shm) else {
            return false;
        };
        let Some(slot) = mshm.pick_write_slot() else {
            self.configure_pending = true;
            return false;
        };
        mshm.sync_stale_from_other(slot);
        mshm.busy[slot] = true;
        if let Some(ref vp) = self.main_viewport {
            vp.set_source(0.0, 0.0, EXT_WIDTH as f64, EXT_HEIGHT as f64);
            vp.set_destination(self.logical_w.max(1), self.logical_h.max(1));
        }
        msurf.attach(Some(&mshm.buffers[slot]), 0, 0);
        msurf.damage_buffer(0, 0, EXT_WIDTH as i32, EXT_HEIGHT as i32);
        msurf.commit();
        self.configure_pending = false;
        true
    }

    /// Update cursor subsurface. `shape_slot` is `Some(slot)` only when a new bitmap was written;
    /// pure position moves never re-attach or re-damage the whole 256x256 bitmap.
    fn update_cursor_subsurface(&mut self, shape_slot: Option<usize>) {
        let (Some(ref csurf), Some(ref csub), Some(ref msurf)) = (
            &self.cursor_surface,
            &self.cursor_sub,
            &self.main_surface,
        ) else {
            return;
        };
        if !self.configured {
            return;
        }
        let visible = self.cur_visible && self.cur_bmp_w > 0 && self.cur_bmp_h > 0;
        if !visible {
            if self.cursor_displayed {
                csurf.attach(None, 0, 0);
                csurf.commit();
                msurf.commit();
                self.cursor_displayed = false;
            }
            return;
        }
        let sx = (self.logical_w.max(1) as f64) / (EXT_WIDTH as f64);
        let sy = (self.logical_h.max(1) as f64) / (EXT_HEIGHT as f64);
        let lx = (((self.cur_x - self.cur_hot_x) as f64) * sx).round() as i32;
        let ly = (((self.cur_y - self.cur_hot_y) as f64) * sy).round() as i32;
        let dw = (((self.cur_bmp_w as f64) * sx).round() as i32).max(1);
        let dh = (((self.cur_bmp_h as f64) * sy).round() as i32).max(1);

        let cached_slot = if !self.cursor_displayed && self.cursor_bmp_cached {
            Some(self.cursor_last_slot)
        } else {
            None
        };
        let attach_slot = shape_slot.or(cached_slot);

        if let Some(slot) = attach_slot {
            if let Some(ref vp) = self.cursor_viewport {
                vp.set_source(0.0, 0.0, self.cur_bmp_w as f64, self.cur_bmp_h as f64);
                vp.set_destination(dw, dh);
            }
            csub.set_position(lx, ly);
            if let Some(ref mut cshm) = self.cursor_shm {
                cshm.busy[slot] = true;
                csurf.attach(Some(&cshm.buffers[slot]), 0, 0);
            }
            csurf.damage_buffer(0, 0, self.cur_bmp_w as i32, self.cur_bmp_h as i32);
            csurf.commit();
            msurf.commit();
            self.cursor_displayed = true;
            self.cursor_last_slot = slot;
        } else if self.cursor_displayed {
            // Pure position move: position is double-buffered on the parent surface, so a parent
            // commit with zero damage is required (no bitmap attach/damage, no 256x256 upload).
            csub.set_position(lx, ly);
            msurf.commit();
        }
    }

    /// Apply a cursor bitmap update. Hard rejects `w/h > 256` (protocol safety) and expects
    /// premultiplied ARGB pixels (KWin already sends `RGBA8888_Premultiplied`; no second premultiply).
    fn apply_cursor_shape(&mut self, w: u32, h: u32, hx: i32, hy: i32, qoi: &[u8]) -> bool {
        let bw = w as usize;
        let bh = h as usize;
        if !cursor_shape_in_bounds(w, h) {
            return false;
        }
        if bw == 0 || bh == 0 {
            self.cur_bmp_w = 0;
            self.cur_bmp_h = 0;
            self.cursor_bmp_cached = false;
            self.update_cursor_subsurface(None);
            return true;
        }
        let Some(npx) = bw.checked_mul(bh) else {
            return false;
        };
        if qoi.len() > npx.saturating_mul(5) {
            return false;
        }
        let mut decoded = vec![0u32; npx];
        if !qoi_decode_argb(qoi, &mut decoded) {
            return false;
        }
        let Some(slot) = self
            .cursor_shm
            .as_mut()
            .and_then(|cshm| cshm.pick_write_slot())
        else {
            return false;
        };
        if let Some(ref mut cshm) = self.cursor_shm {
            let dst = cshm.slot_slice_mut(slot);
            dst.fill(0);
            for ry in 0..bh {
                let s_off = ry * bw;
                let d_off = ry * MAX_CURSOR_DIM;
                // KWin delivers premultiplied RGBA; do NOT premultiply a second time.
                dst[d_off..d_off + bw].copy_from_slice(&decoded[s_off..s_off + bw]);
            }
        }
        self.cur_bmp_w = bw as u32;
        self.cur_bmp_h = bh as u32;
        self.cur_hot_x = hx;
        self.cur_hot_y = hy;
        self.cursor_bmp_cached = true;
        self.update_cursor_subsurface(Some(slot));
        true
    }

    /// Present decoded tile deltas into the free double-buffer slot (decoded in place, no
    /// `master_fb`). Returns `false` only when both Wayland slots are still busy; caller keeps
    /// the frame pending and does not ACK until it is actually committed.
    fn present_tiles(&mut self, seq: u32, send_ts_us: u64, tiles: &[EncodedTile]) -> bool {
        if !self.configured {
            return false;
        }
        let t0 = crate::mesh::monotonic_ns();
        let mut changed = [0u64; STALE_WORDS];
        {
            let Some(ref msurf) = self.main_surface else {
                return false;
            };
            let Some(ref mut mshm) = self.main_shm else {
                return false;
            };
            let Some(slot) = mshm.pick_write_slot() else {
                return false;
            };
            mshm.sync_stale_from_other(slot);
            {
                let dst = mshm.slot_slice_mut(slot);
                for t in tiles {
                    if decode_tile_into_fb(t, dst).is_some() {
                        let idx = t.tile_idx as usize;
                        if idx < NUM_TILES {
                            changed[idx / 64] |= 1u64 << (idx % 64);
                        }
                    }
                }
            }
            let decode_us = ((crate::mesh::monotonic_ns().saturating_sub(t0)) / 1000) as u32;
            let any = changed.iter().any(|&w| w != 0);
            if any {
                mshm.busy[slot] = true;
                mshm.mark_written(slot, &changed);
                if let Some(ref vp) = self.main_viewport {
                    vp.set_source(0.0, 0.0, EXT_WIDTH as f64, EXT_HEIGHT as f64);
                    vp.set_destination(self.logical_w.max(1), self.logical_h.max(1));
                }
                msurf.attach(Some(&mshm.buffers[slot]), 0, 0);
                for_each_tile_run(&changed, |x, y, w, h| {
                    msurf.damage_buffer(x, y, w, h);
                });
                msurf.commit();
            }
            let mut ack = [0u8; 17];
            ack[0] = RPKT_FRAME_ACK;
            ack[1..5].copy_from_slice(&seq.to_be_bytes());
            ack[5..13].copy_from_slice(&send_ts_us.to_be_bytes());
            ack[13..17].copy_from_slice(&decode_us.to_be_bytes());
            self.send_rev(&ack);
        }
        true
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for ViewerWlState {
    fn event(
        state: &mut Self,
        reg: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(reg.bind(name, version.min(6), qh, ()));
                }
                "wl_subcompositor" => {
                    state.subcompositor = Some(reg.bind(name, 1, qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(reg.bind(name, 1, qh, ()));
                }
                "xdg_wm_base" => {
                    state.wm_base = Some(reg.bind(name, version.min(5), qh, ()));
                }
                "wp_viewporter" => {
                    state.viewporter = Some(reg.bind(name, 1, qh, ()));
                }
                "zwp_idle_inhibit_manager_v1" => {
                    state.idle_mgr = Some(reg.bind(name, 1, qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(reg.bind(name, version.min(8), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for ViewerWlState {
    fn event(_: &mut Self, _: &wl_compositor::WlCompositor, _: wl_compositor::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_subcompositor::WlSubcompositor, ()> for ViewerWlState {
    fn event(_: &mut Self, _: &wl_subcompositor::WlSubcompositor, _: wl_subcompositor::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_shm::WlShm, ()> for ViewerWlState {
    fn event(_: &mut Self, _: &wl_shm::WlShm, _: wl_shm::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_shm_pool::WlShmPool, ()> for ViewerWlState {
    fn event(_: &mut Self, _: &wl_shm_pool::WlShmPool, _: wl_shm_pool::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_surface::WlSurface, ()> for ViewerWlState {
    fn event(_: &mut Self, _: &wl_surface::WlSurface, _: wl_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_subsurface::WlSubsurface, ()> for ViewerWlState {
    fn event(_: &mut Self, _: &wl_subsurface::WlSubsurface, _: wl_subsurface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wp_viewporter::WpViewporter, ()> for ViewerWlState {
    fn event(_: &mut Self, _: &wp_viewporter::WpViewporter, _: wp_viewporter::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wp_viewport::WpViewport, ()> for ViewerWlState {
    fn event(_: &mut Self, _: &wp_viewport::WpViewport, _: wp_viewport::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, ()> for ViewerWlState {
    fn event(_: &mut Self, _: &zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, _: zwp_idle_inhibit_manager_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1, ()> for ViewerWlState {
    fn event(_: &mut Self, _: &zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1, _: zwp_idle_inhibitor_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_buffer::WlBuffer, usize> for ViewerWlState {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        tag: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            if *tag < 2 {
                if let Some(ref mut m) = state.main_shm {
                    m.busy[*tag] = false;
                }
            } else if *tag < 4 {
                if let Some(ref mut c) = state.cursor_shm {
                    c.busy[*tag - 2] = false;
                }
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for ViewerWlState {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for ViewerWlState {
    fn event(
        state: &mut Self,
        surf: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surf.ack_configure(serial);
            state.configured = true;
            // mark the picked slot busy and sync stale tiles; if both slots are busy,
            // retry the configure commit from the main loop when a buffer is released.
            let _ = state.commit_main_configure();
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for ViewerWlState {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, states } => {
                if width > 0 && height > 0 {
                    state.logical_w = width;
                    state.logical_h = height;
                }
                // XDG_TOPLEVEL_STATE_ACTIVATED = 4
                let is_act = states
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|c| u32::from_ne_bytes(*c) == 4);
                state.focused.store(is_act, Ordering::Relaxed);
            }
            xdg_toplevel::Event::Close => {
                state.send_rev(&[RPKT_CLOSE]);
                state.closed = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for ViewerWlState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Touch) && state.touch.is_none() {
                state.touch = Some(seat.get_touch(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for ViewerWlState {
    fn event(
        state: &mut Self,
        ptr: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                // Hide local compositor cursor so our 1:1 host cursor subsurface renders cleanly
                ptr.set_cursor(serial, None, 0, 0);
                state.send_abs_pos(surface_x, surface_y);
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.send_abs_pos(surface_x, surface_y);
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(bst),
                ..
            } => {
                state.send_button(button, bst == wl_pointer::ButtonState::Pressed);
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(ax),
                value,
                ..
            } => {
                let horiz = ax == wl_pointer::Axis::HorizontalScroll;
                state.send_scroll(horiz, (value * 1000.0) as i32, 0, false);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for ViewerWlState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { .. } => {
                state.focused.store(true, Ordering::Relaxed);
            }
            wl_keyboard::Event::Leave { .. } => {
                state.focused.store(false, Ordering::Relaxed);
                state.ctrl_held = false;
                state.alt_held = false;
                state.shift_held = false;
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(kst),
                ..
            } => {
                let pressed = kst == wl_keyboard::KeyState::Pressed;
                match key {
                    KEY_LEFTCTRL | KEY_RIGHTCTRL => state.ctrl_held = pressed,
                    KEY_LEFTALT | KEY_RIGHTALT => state.alt_held = pressed,
                    KEY_LEFTSHIFT | KEY_RIGHTSHIFT => state.shift_held = pressed,
                    _ => {}
                }
                if pressed && key == KEY_Q && state.ctrl_held && state.alt_held && state.shift_held {
                    state.send_rev(&[RPKT_CLOSE]);
                    state.closed = true;
                    return;
                }
                state.send_key(key, pressed);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_touch::WlTouch, ()> for ViewerWlState {
    fn event(
        state: &mut Self,
        _: &wl_touch::WlTouch,
        event: wl_touch::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_touch::Event::Down { id, x, y, .. } => {
                if let Some(p) = state.touch_points.iter_mut().find(|p| p.0 == id) {
                    p.1 = x;
                    p.2 = y;
                } else {
                    state.touch_points.push((id, x, y));
                }
                if state.touch_points.len() == 1 {
                    state.two_finger_prev = None;
                    state.send_abs_pos(x, y);
                    state.send_button(BTN_LEFT, true);
                    state.touch_left_down = true;
                } else if state.touch_points.len() == 2 {
                    if state.touch_left_down {
                        state.send_button(BTN_LEFT, false);
                        state.touch_left_down = false;
                    }
                    let cx = (state.touch_points[0].1 + state.touch_points[1].1) * 0.5;
                    let cy = (state.touch_points[0].2 + state.touch_points[1].2) * 0.5;
                    state.two_finger_prev = Some((cx, cy));
                }
            }
            wl_touch::Event::Motion { id, x, y, .. } => {
                if let Some(p) = state.touch_points.iter_mut().find(|p| p.0 == id) {
                    p.1 = x;
                    p.2 = y;
                }
                if state.touch_points.len() == 1 && state.touch_left_down {
                    state.send_abs_pos(x, y);
                } else if state.touch_points.len() >= 2 {
                    let cx = (state.touch_points[0].1 + state.touch_points[1].1) * 0.5;
                    let cy = (state.touch_points[0].2 + state.touch_points[1].2) * 0.5;
                    if let Some((px, py)) = state.two_finger_prev {
                        let dx = px - cx;
                        let dy = py - cy;
                        if dy.abs() > 0.2 {
                            state.send_scroll(false, (dy * 1000.0) as i32, 0, false);
                        }
                        if dx.abs() > 0.2 {
                            state.send_scroll(true, (dx * 1000.0) as i32, 0, false);
                        }
                    }
                    state.two_finger_prev = Some((cx, cy));
                }
            }
            wl_touch::Event::Up { id, .. } => {
                state.touch_points.retain(|p| p.0 != id);
                if state.touch_points.is_empty() {
                    if state.touch_left_down {
                        state.send_button(BTN_LEFT, false);
                        state.touch_left_down = false;
                    }
                    if state.two_finger_prev.take().is_some() {
                        state.send_scroll(false, 0, 0, true);
                    }
                }
            }
            wl_touch::Event::Cancel => {
                state.touch_points.clear();
                state.two_finger_prev = None;
                if state.touch_left_down {
                    state.send_button(BTN_LEFT, false);
                    state.touch_left_down = false;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_region::WlRegion, ()> for ViewerWlState {
    fn event(
        _: &mut Self,
        _: &wl_region::WlRegion,
        _: wl_region::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// Run the fullscreen Wayland display viewer until `ViewerMsg::Shutdown`, window close, or socket error.
pub fn run_wayland_viewer(
    msg_rx: mpsc::Receiver<ViewerMsg>,
    cursor_mb: Arc<Mutex<ViewerCursorUpdate>>,
    rev_writer: Arc<Mutex<crate::transport_tls::T5dpAeadWriter>>,
    stop_flag: Arc<AtomicBool>,
) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("Wayland connect: {e}"))?;
    let mut event_queue = conn.new_event_queue();
    let qh = event_queue.handle();

    let focused = Arc::new(AtomicBool::new(true));
    let rev_for_stylus = rev_writer.clone();

    let mut state = ViewerWlState {
        compositor: None,
        subcompositor: None,
        shm: None,
        wm_base: None,
        viewporter: None,
        idle_mgr: None,
        seat: None,
        pointer: None,
        keyboard: None,
        touch: None,
        main_surface: None,
        main_viewport: None,
        xdg_surf: None,
        toplevel: None,
        _idle_inhibitor: None,
        cursor_surface: None,
        cursor_sub: None,
        cursor_viewport: None,
        main_shm: None,
        cursor_shm: None,
        logical_w: (EXT_WIDTH / 2) as i32,
        logical_h: (EXT_HEIGHT / 2) as i32,
        configured: false,
        configure_pending: false,
        closed: false,
        focused: focused.clone(),
        cur_visible: false,
        cur_x: 0,
        cur_y: 0,
        cur_hot_x: 0,
        cur_hot_y: 0,
        cur_bmp_w: 0,
        cur_bmp_h: 0,
        cursor_displayed: false,
        cursor_bmp_cached: false,
        cursor_last_slot: 0,
        touch_points: Vec::new(),
        two_finger_prev: None,
        touch_left_down: false,
        ctrl_held: false,
        alt_held: false,
        shift_held: false,
        rev_writer: Some(rev_writer),
    };

    let _reg = conn.display().get_registry(&qh, ());
    event_queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    event_queue.roundtrip(&mut state).map_err(|e| e.to_string())?;

    let comp = state.compositor.clone().ok_or("missing wl_compositor")?;
    let shm = state.shm.clone().ok_or("missing wl_shm")?;
    let wm = state.wm_base.clone().ok_or("missing xdg_wm_base")?;

    let msurf = comp.create_surface(&qh, ());
    if let Some(ref vp_mgr) = state.viewporter {
        state.main_viewport = Some(vp_mgr.get_viewport(&msurf, &qh, ()));
    }
    if let Some(ref imgr) = state.idle_mgr {
        state._idle_inhibitor = Some(imgr.create_inhibitor(&msurf, &qh, ()));
    }
    // Opaque hint helps Niri promote the fullscreen surface straight to hardware DRM plane scanout
    let region = comp.create_region(&qh, ());
    region.add(0, 0, i32::MAX / 2, i32::MAX / 2);
    msurf.set_opaque_region(Some(&region));
    region.destroy();

    let xsurf = wm.get_xdg_surface(&msurf, &qh, ());
    let top = xsurf.get_toplevel(&qh, ());
    top.set_title("TB520FU 有线副屏 (3K 120Hz)".into());
    top.set_app_id("tb520fu-ext-display".into());
    top.set_fullscreen(None);

    if let Some(ref sub_mgr) = state.subcompositor {
        let csurf = comp.create_surface(&qh, ());
        let empty_reg = comp.create_region(&qh, ());
        csurf.set_input_region(Some(&empty_reg));
        empty_reg.destroy();
        let csub = sub_mgr.get_subsurface(&csurf, &msurf, &qh, ());
        csub.set_desync();
        if let Some(ref vp_mgr) = state.viewporter {
            state.cursor_viewport = Some(vp_mgr.get_viewport(&csurf, &qh, ()));
        }
        state.cursor_shm = Some(ShmBacking::new(&shm, &qh, MAX_CURSOR_DIM, MAX_CURSOR_DIM, true, 2)?);
        state.cursor_surface = Some(csurf);
        state.cursor_sub = Some(csub);
    }

    state.main_shm = Some(ShmBacking::new(&shm, &qh, EXT_WIDTH, EXT_HEIGHT, false, 0)?);
    msurf.commit();
    state.main_surface = Some(msurf);
    state.xdg_surf = Some(xsurf);
    state.toplevel = Some(top);

    event_queue.roundtrip(&mut state).map_err(|e| e.to_string())?;

    // Optional focus-gated 8192-level Stylus evdev forwarder on the tablet
    let stylus_stop = Arc::new(AtomicBool::new(false));
    let mut stylus_join = None;
    if let Some(pen_node) = find_nvt_pen_evdev_node() {
        let s_writer = rev_for_stylus;
        let s_stop = stylus_stop.clone();
        let s_focus = focused.clone();
        stylus_join = std::thread::Builder::new()
            .name("t5dp-stylus-fwd".into())
            .spawn(move || {
                let Ok(cpath) = CString::new(pen_node.to_string_lossy().as_bytes()) else {
                    return;
                };
                let raw = unsafe {
                    libc::open(
                        cpath.as_ptr(),
                        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                    )
                };
                if raw < 0 {
                    return;
                }
                let fd = unsafe { OwnedFd::from_raw_fd(raw) };
                let mut tr = StylusEvdevTranslator::new(StylusEvdevConfig::default());
                #[repr(C)]
                #[derive(Clone, Copy, Default)]
                struct Ev {
                    tv_sec: libc::time_t,
                    tv_usec: libc::suseconds_t,
                    ty: u16,
                    code: u16,
                    val: i32,
                }
                let ev_sz = std::mem::size_of::<Ev>();
                let mut buf = [Ev::default(); 64];
                let mut wire = Vec::with_capacity(1 + StylusFrame::ENCODED_LEN);
                let mut tmp = Vec::with_capacity(StylusFrame::ENCODED_LEN);
                while !s_stop.load(Ordering::Relaxed) {
                    let mut pfd = libc::pollfd {
                        fd: fd.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    if unsafe { libc::poll(&mut pfd, 1, 80) } <= 0 {
                        continue;
                    }
                    let n = unsafe {
                        libc::read(
                            fd.as_raw_fd(),
                            buf.as_mut_ptr() as *mut libc::c_void,
                            buf.len() * ev_sz,
                        )
                    };
                    if n <= 0 {
                        break;
                    }
                    for ev in &buf[..(n as usize) / ev_sz] {
                        if let Some(sf) = tr.push_event(ev.ty, ev.code, ev.val) {
                            if s_focus.load(Ordering::Relaxed) {
                                wire.clear();
                                tmp.clear();
                                wire.push(RPKT_STYLUS);
                                sf.encode(&mut tmp);
                                wire.extend_from_slice(&tmp);
                                // serialize full-frame writes with the main viewer thread
                                // via the single shared Mutex<TcpStream>.
                                let mut g = s_writer.lock().unwrap_or_else(|e| e.into_inner());
                                if g.write_all(&wire).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                }
            })
            .ok();
    }

    let mut pending_frame: Option<(u32, u64, Vec<EncodedTile>)> = None;
    while !state.closed && !stop_flag.load(Ordering::Relaxed) {
        if state.configure_pending {
            let _ = state.commit_main_configure();
        }

        // Apply latest-wins cursor updates from the network reader mailbox.
        let (cursor_pos, cursor_shape) = {
            let mut g = cursor_mb.lock().unwrap_or_else(|e| e.into_inner());
            (g.pos.take(), g.shape.take())
        };
        if let Some((visible, x, y, hot_x, hot_y)) = cursor_pos {
            state.cur_visible = visible;
            state.cur_x = x;
            state.cur_y = y;
            state.cur_hot_x = hot_x;
            state.cur_hot_y = hot_y;
            state.update_cursor_subsurface(None);
        }
        if let Some((w, h, hot_x, hot_y, qoi_argb)) = cursor_shape {
            if !state.apply_cursor_shape(w, h, hot_x, hot_y, &qoi_argb) {
                let mut g = cursor_mb.lock().unwrap_or_else(|e| e.into_inner());
                if g.shape.is_none() {
                    g.shape = Some((w, h, hot_x, hot_y, qoi_argb));
                }
            }
        }

        let _ = event_queue.flush();
        let mut wl_dead = false;
        if let Some(guard) = event_queue.prepare_read() {
            let wl_fd = guard.connection_fd().as_raw_fd();
            let mut pfd = libc::pollfd {
                fd: wl_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 2) };
            if rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) != 0 {
                // Wayland disconnect (read error / POLLERR / POLLHUP) must exit, not
                // spin at ~460 Hz forever.
                if guard.read().is_err()
                    || (pfd.revents & (libc::POLLERR | libc::POLLHUP)) != 0
                {
                    wl_dead = true;
                }
            } else {
                drop(guard);
            }
        }
        if event_queue.dispatch_pending(&mut state).is_err() {
            wl_dead = true;
        }
        if wl_dead {
            state.closed = true;
        }

        // Retry a deferred frame first (both shm slots were busy); never ACK before commit.
        if let Some((seq, send_ts_us, tiles)) = pending_frame.take() {
            if !state.present_tiles(seq, send_ts_us, &tiles) {
                pending_frame = Some((seq, send_ts_us, tiles));
            }
        }

        // Bounded batch drain; preserve every tile delta in order (bounded channel backpressures).
        let mut drained = 0usize;
        if pending_frame.is_none() {
            while drained < 8 {
                match msg_rx.try_recv() {
                    Ok(ViewerMsg::Frame {
                        seq,
                        send_ts_us,
                        tiles,
                    }) => {
                        drained += 1;
                        if !state.present_tiles(seq, send_ts_us, &tiles) {
                            pending_frame = Some((seq, send_ts_us, tiles));
                            break;
                        }
                    }
                    Ok(ViewerMsg::Shutdown) => {
                        state.closed = true;
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        state.closed = true;
                        break;
                    }
                }
            }
        } else {
            drained = 1;
        }
        if drained == 0 && pending_frame.is_none() && !state.closed {
            match msg_rx.recv_timeout(Duration::from_millis(2)) {
                Ok(ViewerMsg::Frame {
                    seq,
                    send_ts_us,
                    tiles,
                }) => {
                    if !state.present_tiles(seq, send_ts_us, &tiles) {
                        pending_frame = Some((seq, send_ts_us, tiles));
                    }
                }
                Ok(ViewerMsg::Shutdown) => state.closed = true,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => state.closed = true,
            }
        }
    }

    stylus_stop.store(true, Ordering::Relaxed);
    if let Some(j) = stylus_join {
        let _ = j.join();
    }
    if let Some(top) = state.toplevel.take() {
        top.destroy();
    }
    if let Some(xs) = state.xdg_surf.take() {
        xs.destroy();
    }
    if let Some(cs) = state.cursor_sub.take() {
        cs.destroy();
    }
    if let Some(cs) = state.cursor_surface.take() {
        cs.destroy();
    }
    if let Some(ms) = state.main_surface.take() {
        ms.destroy();
    }
    let _ = event_queue.roundtrip(&mut state);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_shape_dimension_hard_limit_256() {
        assert!(cursor_shape_in_bounds(0, 0));
        assert!(cursor_shape_in_bounds(256, 256));
        assert!(!cursor_shape_in_bounds(257, 256));
        assert!(!cursor_shape_in_bounds(256, 257));
        assert!(!cursor_shape_in_bounds(65535, 65535));
    }

    #[test]
    fn pick_free_slot_drops_when_both_busy() {
        assert_eq!(pick_free_slot([false, false], 0), Some(1));
        assert_eq!(pick_free_slot([true, false], 0), Some(1));
        assert_eq!(pick_free_slot([false, true], 0), Some(0));
        assert_eq!(pick_free_slot([true, true], 0), None);
        assert_eq!(pick_free_slot([true, true], 1), None);
    }

    #[test]
    fn double_slot_stale_bitset_sync_invariant() {
        let mut s = SlotStale::new();
        let mut c0 = [0u64; STALE_WORDS];
        c0[0] = 1u64 << 3;
        // Write slot 1 with change in tile 3 => stale[0] should carry tile 3.
        s.on_written(1, &c0);
        assert!(tile_bit(&s.stale[0], 3));
        assert!(!tile_bit(&s.stale[1], 3));
        let taken = s.take_stale(0);
        assert!(tile_bit(&taken, 3));
        assert!(!tile_bit(&s.stale[0], 3));
        // Same-slot overwrite accumulates changes into the other slot.
        let mut c1 = [0u64; STALE_WORDS];
        c1[1] = 1u64 << 5; // tile 64 + 5 = 69
        s.on_written(0, &c1);
        let mut c2 = [0u64; STALE_WORDS];
        c2[2] = 1u64 << 2; // tile 130
        s.on_written(0, &c2);
        assert!(tile_bit(&s.stale[1], 69));
        assert!(tile_bit(&s.stale[1], 130));
        assert!(!tile_bit(&s.stale[0], 69));
    }

    #[test]
    fn damage_row_runs_coalesce_full_screen_to_29_rects() {
        let mut full = [0u64; STALE_WORDS];
        for w in full.iter_mut() {
            *w = u64::MAX;
        }
        let mut rects = Vec::new();
        for_each_tile_run(&full, |x, y, w, h| rects.push((x, y, w, h)));
        assert_eq!(rects.len(), TILES_Y);
        assert_eq!(rects[0], (0, 0, EXT_WIDTH as i32, TILE_SIZE as i32));
        assert_eq!(rects[TILES_Y - 1].1, ((TILES_Y - 1) * TILE_SIZE) as i32);
        assert_eq!(
            rects[TILES_Y - 1].3,
            (EXT_HEIGHT - (TILES_Y - 1) * TILE_SIZE) as i32
        );

        let mut sparse = [0u64; STALE_WORDS];
        sparse[0] = (1u64 << 2) | (1u64 << 3) | (1u64 << 4);
        let mut sparse_rects = Vec::new();
        for_each_tile_run(&sparse, |x, y, w, h| sparse_rects.push((x, y, w, h)));
        assert_eq!(sparse_rects, vec![(2 * 64, 0, 3 * 64, 64)]);
    }
}
