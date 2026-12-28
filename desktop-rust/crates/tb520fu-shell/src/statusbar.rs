// SPDX-License-Identifier: MIT
use std::time::{Duration, Instant};

use cosmic_text::Align;
use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::color::{Palette, Rgba};
use tb520fu_ui::haptics::{HapticEngine, HapticKind};
use tb520fu_ui::spring::Spring1D;
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::{FontWeight, TextEngine};
use tb520fu_ui::widgets::BitmapIcon;

use crate::niri_ipc::{focus_workspace_idx, toggle_overview, NiriSnapshot};
use crate::sys_state::{ShellPrefs, SysSnapshot};
use crate::tray::TRAY_ICON;

/// Sleek iPadOS / ZUI-grade Top Status Bar (`36` logical px -> `72` physical px @ `2.0x`).
pub const BAR_HEIGHT: u32 = 36;

/// Unified TopBar geometry, typography & icon tokens (bold high-contrast single scale across Left, Center, Right).
const BAR_EDGE_PAD: f32 = 16.0;
const BAR_FONT: f32 = 13.4;
const BAR_ICON: f32 = 16.8;
const BAR_STROKE: f32 = 2.45;
const BAR_CAPSULE_H: f32 = 25.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PullWing {
    Left,
    #[default]
    Right,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BarAction {
    None,
    OpenConsole { wing: PullWing },
    DragConsole { wing: PullWing, finger_y: f32 },
    FinishPull { wing: PullWing, vy: f32 },
    ToggleIslandPop,
    ScrubOsd { is_brightness: bool, pct: u8 },
    /// Tap on an SNI tray icon; `(x, y)` is the tap point (logical px).
    TrayTap { id: String, x: f32, y: f32 },
    /// Tap on the collapsed-tray expander chip.
    ToggleTrayExpand,
    /// Tap on the top-bar IME indicator badge (`拼` / `EN`) to toggle input method.
    ToggleIme,
    /// Tap on the top-bar P2P Link Mesh capsule (`并肩 2` / `锁边`) to toggle edge lock.
    ToggleLinkEdgeLock,
    /// Tap on the pulsing red screen-recording capsule (`● 00:14`) to stop recording.
    StopRecording,
    /// Tap anywhere on the TopBar active-window capsule (`[ App · 50% ]`) to toggle the 2-row Liquid Glass window control menu.
    ToggleWindowMenu {
        win_id: u64,
        cx: f32,
        is_floating: bool,
    },
}

/// Sentinel hit id for the collapsed-tray expander chip (never a real SNI id).
const TRAY_EXPAND_ID: &str = "__tray_expand__";
/// Sentinel hit id for the native IME status badge in the top bar.
const IME_BADGE_ID: &str = "__ime_badge__";
/// Sentinel hit id for the P2P Link Mesh status capsule in the top bar.
const LINK_BADGE_ID: &str = "__link_badge__";
/// Sentinel hit id for the active screen-recording capsule in the top bar.
const REC_CAPSULE_ID: &str = "__rec_capsule__";

/// Smooth 30 FPS cadence (`30 ms` floor, pacing cleanly to 30.000 Hz VSync without missing
/// 33.33 ms deadlines due to jitter) for the 3-bar topbar media equalizer.
/// Divides 120 Hz (`÷4`), 60 Hz (`÷2`), and 30 Hz (`÷1`) evenly with zero pulldown judder,
/// while rendering into a dedicated `14×14` logical (`28×28` physical, ~3 KB) `wl_shm`
/// subsurface so `tb520fu-bar` does zero Vulkan work while music plays.
const MEDIA_EQ_INTERVAL: Duration = Duration::from_millis(30);

/// Logical size of the click-through `wl_shm` subsurface that animates the 3 equalizer bars.
pub const MEDIA_EQ_SUB_W: u32 = 14;
pub const MEDIA_EQ_SUB_H: u32 = 14;

/// Placement of the 3-bar equalizer subsurface relative to `tb520fu-bar`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MediaEqSlot {
    pub x: i32,
    pub y: i32,
    pub sub_x: f32,
    pub base_y: f32,
    pub alpha: f32,
}

/// Human-readable combined rx+tx rate for the opt-in topbar netspeed readout.
fn format_net_speed(bps: u64) -> String {
    if bps < 1024 {
        "0K/s".into()
    } else if bps < 1024 * 1024 {
        format!("{}K/s", bps / 1024)
    } else {
        format!("{:.1}M/s", bps as f64 / (1024.0 * 1024.0))
    }
}

#[derive(Debug, Clone, Copy)]
enum CenterHit {
    Workspace(u32),
    Overview,
    IslandPop,
    WinMenu {
        win_id: u64,
        cx: f32,
        is_floating: bool,
    },
}

#[derive(Debug, Clone, Copy)]
struct BarGesture {
    slot: i32,
    x0: f32,
    y0: f32,
    last_y: f32,
    last_t: Instant,
    vy: f32,
    in_center: bool,
    wing: PullWing,
    pulling: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OsdKind {
    Volume { muted: bool },
    Brightness,
    MicMute { muted: bool },
    Toast,
}

struct CapsuleOsd {
    kind: OsdKind,
    icon: &'static str,
    label: String,
    has_slider: bool,
    expires_at: Option<Instant>,
    dragging_slot: Option<i32>,
    capsule_rect: RectF,
    track_rect: RectF,
}

impl Default for CapsuleOsd {
    fn default() -> Self {
        Self {
            kind: OsdKind::Volume { muted: false },
            icon: "sound",
            label: String::new(),
            has_slider: true,
            expires_at: None,
            dragging_slot: None,
            capsule_rect: RectF::new(0.0, 0.0, 0.0, 0.0),
            track_rect: RectF::new(0.0, 0.0, 180.0, 8.0),
        }
    }
}

pub struct StatusBar {
    hits: Vec<(RectF, CenterHit)>,
    center_span: (f32, f32),
    last_width: f32,
    gesture: Option<BarGesture>,
    anim_phase: f32,
    last_eq_tick: Option<Instant>,
    eq_subsurface_enabled: bool,
    eq_slot: Option<MediaEqSlot>,
    /// `0.0` = 100% transparent over Empty Home / Overview; `1.0` = neutral frosted glass when windows are open.
    pub glass_reveal: Spring1D,
    /// `0.0` = no focused window / Overview active; `1.0` = TopBar active-window control capsule revealed.
    pub win_reveal: Spring1D,
    cached_win_id: u64,
    cached_win_label: String,
    cached_win_badge: String,
    cached_win_floating: bool,
    pub win_capsule_rect: RectF,
    /// `0.0` = media capsule collapsed/hidden; `1.0` = media capsule smoothly revealed.
    pub media_reveal: Spring1D,
    cached_media_title: String,
    cached_media_playing: bool,
    /// `0.0` = hidden / compact Media capsule; `1.0` = expanded Volume / Brightness / Mute / Toast OSD capsule.
    pub osd_reveal: Spring1D,
    /// Smooth continuous `0.0..=1.0` slider value inside the expanded TopBar OSD capsule.
    pub osd_val: Spring1D,
    osd: CapsuleOsd,
    /// SNI tray icons (id + resolved bitmap), rendered left of the status cluster.
    tray_icons: Vec<(String, String, Option<BitmapIcon>)>,
    tray_hits: Vec<(RectF, String)>,
    tray_press: Option<(i32, String, f32, f32)>,
    /// Transient expansion of the collapsed tray (reset when collapse turns off).
    tray_expanded: bool,
    /// Current IME short status badge (`"拼"`, `"EN"`, `"あ"`, ...); empty when fcitx5 is absent.
    ime_badge: String,
    /// Active screen-recording duration label (e.g. `Some("00:14")`), rendered as a pulsing red pill.
    recording_label: Option<String>,
}

impl Default for StatusBar {
    fn default() -> Self {
        Self::new()
    }
}

impl StatusBar {
    pub fn new() -> Self {
        Self {
            hits: Vec::with_capacity(12),
            center_span: (0.0, 0.0),
            last_width: 1472.0,
            gesture: None,
            anim_phase: 0.0,
            last_eq_tick: None,
            eq_subsurface_enabled: false,
            eq_slot: None,
            glass_reveal: Spring1D::normalized(0.0, 18.0, 1.0),
            win_reveal: Spring1D::normalized(0.0, 22.0, 1.0),
            cached_win_id: 0,
            cached_win_label: String::new(),
            cached_win_badge: String::new(),
            cached_win_floating: false,
            win_capsule_rect: RectF::default(),
            media_reveal: Spring1D::normalized(0.0, 20.0, 1.0),
            cached_media_title: String::new(),
            cached_media_playing: false,
            osd_reveal: Spring1D::normalized(0.0, 26.0, 0.94),
            osd_val: Spring1D::normalized(0.5, 32.0, 1.0),
            osd: CapsuleOsd::default(),
            tray_icons: Vec::new(),
            tray_hits: Vec::with_capacity(8),
            tray_press: None,
            tray_expanded: false,
            ime_badge: String::new(),
            recording_label: None,
        }
    }

    /// Hot-swap the SNI tray icon set (from `TrayEvent::Items`).
    pub fn set_tray_icons(&mut self, icons: Vec<(String, String, Option<BitmapIcon>)>) {
        self.tray_icons = icons;
        self.tray_press = None;
    }

    /// Update the native top-bar IME indicator badge (`"拼"`, `"EN"`, ...). Returns `true` if changed.
    pub fn set_ime_badge(&mut self, badge: String) -> bool {
        if self.ime_badge != badge {
            self.ime_badge = badge;
            true
        } else {
            false
        }
    }

    /// Update the live screen-recording pill label (`Some("00:14")` or `None`). Returns `true` if changed.
    pub fn set_recording_label(&mut self, lbl: Option<String>) -> bool {
        if self.recording_label != lbl {
            self.recording_label = lbl;
            true
        } else {
            false
        }
    }

    pub fn show_volume_osd(&mut self, pct: u8, muted: bool) {
        let frac = (pct.min(100) as f32) / 100.0;
        let was_open =
            self.osd_reveal.pos > 0.15 && matches!(self.osd.kind, OsdKind::Volume { .. });
        self.osd.kind = OsdKind::Volume { muted };
        self.osd.icon = if muted || pct == 0 {
            "volume_off"
        } else {
            "sound"
        };
        self.osd.label = if muted {
            "静音".into()
        } else {
            format!("{}%", pct.min(100))
        };
        self.osd.has_slider = true;
        self.osd.expires_at = Some(Instant::now() + Duration::from_millis(1550));
        if was_open {
            self.osd_val.set_target(frac);
        } else {
            self.osd_val.snap(frac);
        }
        self.osd_reveal.set_target(1.0);
    }

    pub fn show_brightness_osd(&mut self, pct: u8) {
        let p = pct.clamp(1, 100);
        let frac = (p as f32) / 100.0;
        let was_open = self.osd_reveal.pos > 0.15 && self.osd.kind == OsdKind::Brightness;
        self.osd.kind = OsdKind::Brightness;
        self.osd.icon = "sun";
        self.osd.label = format!("{p}%");
        self.osd.has_slider = true;
        self.osd.expires_at = Some(Instant::now() + Duration::from_millis(1550));
        if was_open {
            self.osd_val.set_target(frac);
        } else {
            self.osd_val.snap(frac);
        }
        self.osd_reveal.set_target(1.0);
    }

    pub fn show_mic_osd(&mut self, muted: bool) {
        self.osd.kind = OsdKind::MicMute { muted };
        self.osd.icon = if muted { "mic_off" } else { "mic" };
        self.osd.label = if muted {
            "麦克风已静音".into()
        } else {
            "麦克风已开启".into()
        };
        self.osd.has_slider = false;
        self.osd.dragging_slot = None;
        self.osd.expires_at = Some(Instant::now() + Duration::from_millis(1500));
        self.osd_reveal.set_target(1.0);
    }

    pub fn show_toast_osd(&mut self, icon: &'static str, label: impl Into<String>) {
        self.osd.kind = OsdKind::Toast;
        self.osd.icon = icon;
        self.osd.label = label.into();
        self.osd.has_slider = false;
        self.osd.dragging_slot = None;
        self.osd.expires_at = Some(Instant::now() + Duration::from_millis(1750));
        self.osd_reveal.set_target(1.0);
    }

    pub fn has_active_windows(niri: &NiriSnapshot) -> bool {
        if niri.overview {
            return false;
        }
        let out_name = niri.primary_output_name();
        niri.active_workspace_on(out_name)
            .map_or(false, |ws| !niri.columns_of(ws.id).is_empty())
    }

    pub fn focused_active_window<'a>(
        niri: &'a NiriSnapshot,
        out_name: &str,
    ) -> Option<&'a crate::niri_ipc::WindowInfo> {
        if niri.overview {
            return None;
        }
        let active_ws_id = niri.active_workspace_on(out_name).map(|ws| ws.id);
        niri.focused_window()
            .filter(|w| active_ws_id.is_none() || w.workspace_id.is_none() || w.workspace_id == active_ws_id)
    }

    pub fn sync_target(&mut self, niri: &NiriSnapshot) {
        let tgt = if Self::has_active_windows(niri) {
            1.0
        } else {
            0.0
        };
        self.glass_reveal.set_target(tgt);
        let out_name = niri.primary_output_name();
        let win_tgt = if Self::focused_active_window(niri, out_name).is_some() {
            1.0
        } else {
            0.0
        };
        self.win_reveal.set_target(win_tgt);
    }

    pub fn is_animating(&self) -> bool {
        self.glass_reveal.is_animating()
            || self.win_reveal.is_animating()
            || self.media_reveal.is_animating()
            || self.osd_reveal.is_animating()
            || self.osd_val.is_animating()
    }

    pub fn has_pending_osd_timeout(&self) -> bool {
        self.osd.dragging_slot.is_none()
            && self.osd.expires_at.is_some()
            && self.osd_reveal.target > 0.0
    }

    pub fn sync_media(&mut self, sys: &SysSnapshot) {
        let has_media = !sys.media_title.is_empty() || sys.media_playing;
        if has_media {
            self.cached_media_title = if sys.media_title.is_empty() {
                "正在播放".into()
            } else {
                sys.media_title.clone()
            };
            self.cached_media_playing = sys.media_playing;
            self.media_reveal.set_target(1.0);
        } else {
            self.cached_media_playing = false;
            self.media_reveal.set_target(0.0);
        }
    }

    /// Enable offloading the playing media equalizer bars to a tiny CPU-rendered `wl_shm` subsurface.
    pub fn set_eq_subsurface_enabled(&mut self, enabled: bool) {
        self.eq_subsurface_enabled = enabled;
        if !enabled {
            self.eq_slot = None;
        }
    }

    /// Active subsurface placement computed during the last `render()`, if offloaded.
    pub fn eq_slot(&self) -> Option<MediaEqSlot> {
        self.eq_slot
    }

    /// Remaining milliseconds until the next media equalizer bar tick.
    pub fn media_eq_timeout_ms(&self, playing: bool, now: Instant) -> Option<i32> {
        if !playing {
            return None;
        }
        if self.eq_subsurface_enabled && self.eq_slot.is_none() {
            return None;
        }
        let rem = match self.last_eq_tick {
            Some(prev) => MEDIA_EQ_INTERVAL.saturating_sub(now.duration_since(prev)),
            None => MEDIA_EQ_INTERVAL,
        };
        Some(rem.as_millis().clamp(1, MEDIA_EQ_INTERVAL.as_millis()) as i32)
    }

    /// Advance the offloaded equalizer subsurface animation phase without dirtying `tb520fu-bar`.
    pub fn step_eq_subsurface_at(&mut self, playing: bool, now: Instant) -> bool {
        if !self.eq_subsurface_enabled || !playing || self.eq_slot.is_none() {
            if !playing {
                self.last_eq_tick = None;
            }
            return false;
        }
        match self.last_eq_tick {
            None => {
                self.last_eq_tick = Some(now);
                true
            }
            Some(prev) => {
                let elapsed = now.duration_since(prev);
                if elapsed >= MEDIA_EQ_INTERVAL {
                    self.last_eq_tick = Some(now);
                    let secs = elapsed.as_secs_f32().min(0.25);
                    self.anim_phase = (self.anim_phase + secs * 5.2) % std::f32::consts::TAU;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Rasterize the 3 anti-aliased equalizer bars into a premultiplied `Argb8888` (`BGRA`) `wl_shm`
    /// buffer on CPU (~2 µs for `28×28` physical px, zero Vulkan/GPU work).
    pub fn render_eq_subsurface_bgra(
        &self,
        slot: MediaEqSlot,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
        out_bgra: &mut [u8],
    ) {
        out_bgra.fill(0);
        if phys_w == 0 || phys_h == 0 || !scale.is_finite() || scale <= 0.0 || !slot.alpha.is_finite() || slot.alpha <= 0.005 || !slot.sub_x.is_finite() || !slot.base_y.is_finite() {
            return;
        }
        let inv_scale = 1.0 / scale;
        let pw = phys_w as usize;
        let ph = phys_h as usize;
        let cols: [(f32, f32, f32); 3] = [
            (0xa8 as f32, 0x55 as f32, 0xf7 as f32), // #a855f7
            (0xec as f32, 0x48 as f32, 0x99 as f32), // #ec4899
            (0x3b as f32, 0x82 as f32, 0xf6 as f32), // #3b82f6
        ];
        let bar_w = 2.2_f32;
        for (bi, &(cr, cg, cb)) in cols.iter().enumerate() {
            let ph_ang = self.anim_phase + (bi as f32) * 1.35;
            let bh = 3.0 + ph_ang.sin().abs() * 7.5;
            let rx = slot.sub_x + (bi as f32) * 4.0;
            let ry = slot.base_y - bh;
            let rad = 1.1_f32.min(bar_w * 0.5).min(bh * 0.5);
            let cx = rx + bar_w * 0.5;
            let cy = ry + bh * 0.5;
            let hx = (bar_w * 0.5 - rad).max(0.0);
            let hy = (bh * 0.5 - rad).max(0.0);

            let x0 = ((rx * scale).floor() as isize - 1).clamp(0, pw as isize) as usize;
            let x1 = (((rx + bar_w) * scale).ceil() as isize + 1).clamp(0, pw as isize) as usize;
            let y0 = ((ry * scale).floor() as isize - 1).clamp(0, ph as isize) as usize;
            let y1 = (((ry + bh) * scale).ceil() as isize + 1).clamp(0, ph as isize) as usize;

            for py in y0..y1 {
                let ly = (py as f32 + 0.5) * inv_scale;
                let qy = (ly - cy).abs() - hy;
                let row_off = py * pw * 4;
                for px in x0..x1 {
                    let lx = (px as f32 + 0.5) * inv_scale;
                    let qx = (lx - cx).abs() - hx;
                    let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - rad;
                    let cov = (0.5 - dist * scale).clamp(0.0, 1.0) * slot.alpha;
                    if cov > 0.002 {
                        let off = row_off + px * 4;
                        if off + 3 < out_bgra.len() {
                            out_bgra[off] = (cb * cov).round() as u8;
                            out_bgra[off + 1] = (cg * cov).round() as u8;
                            out_bgra[off + 2] = (cr * cov).round() as u8;
                            out_bgra[off + 3] = (255.0 * cov).round() as u8;
                        }
                    }
                }
            }
        }
    }

    pub fn step(&mut self, dt: f32, playing: bool, niri: &NiriSnapshot) -> bool {
        self.step_at(dt, playing, niri, Instant::now())
    }

    pub(crate) fn step_at(
        &mut self,
        dt: f32,
        playing: bool,
        niri: &NiriSnapshot,
        now: Instant,
    ) -> bool {
        self.sync_target(niri);
        let mut rd = self.glass_reveal.step(dt);
        if self.win_reveal.step(dt) {
            rd = true;
            if self.win_reveal.pos <= 0.002 && self.win_reveal.target == 0.0 {
                self.cached_win_label.clear();
                self.cached_win_badge.clear();
            }
        }
        if self.media_reveal.step(dt) {
            rd = true;
            if self.media_reveal.pos <= 0.002 && self.media_reveal.target == 0.0 {
                self.cached_media_title.clear();
            }
        }
        if self.osd.dragging_slot.is_none() {
            if let Some(exp) = self.osd.expires_at {
                if now >= exp {
                    self.osd.expires_at = None;
                    self.osd_reveal.set_target(0.0);
                    rd = true;
                }
            }
        }
        if self.osd_reveal.step(dt) {
            rd = true;
        }
        if self.osd_val.step(dt) {
            rd = true;
        }
        if playing && !self.eq_subsurface_enabled {
            match self.last_eq_tick {
                None => {
                    self.last_eq_tick = Some(now);
                }
                Some(prev) => {
                    let elapsed = now.duration_since(prev);
                    if elapsed >= MEDIA_EQ_INTERVAL {
                        self.last_eq_tick = Some(now);
                        let secs = elapsed.as_secs_f32().min(0.25);
                        self.anim_phase = (self.anim_phase + secs * 5.2) % std::f32::consts::TAU;
                        rd = true;
                    }
                }
            }
        } else if !playing {
            self.last_eq_tick = None;
        }
        rd
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        pal: &Palette,
        sys: &SysSnapshot,
        niri: &NiriSnapshot,
        prefs: &ShellPrefs,
        unread_notifs: usize,
    ) {
        self.hits.clear();
        self.tray_hits.clear();
        self.osd.capsule_rect = RectF::default();
        self.win_capsule_rect = RectF::default();
        self.eq_slot = None;
        let w = canvas.logical_width();
        let h = canvas.logical_height();
        self.last_width = w.max(1.0);
        let out_name = niri.primary_output_name();

        // 1. Genuine Liquid Glass Backdrop (`MODE_FAKE_GLASS` over `tex_glass` Dual-Kawase wallpaper):
        //    - TopBar has `exclusive_zone = 36`, so tiled windows never sit behind it — only the static
        //      wallpaper is behind TopBar. Sampling `tex_glass` gives authentic 300px frosted refraction,
        //      top specular sheen, and crisp bottom prism highlight at `0.00 ms` compositor blur cost!
        canvas.clear(Rgba::TRANSPARENT);
        let monet = tb520fu_ui::vk_renderer::active_wallpaper_monet();
        let g = self.glass_reveal.pos.clamp(0.0, 1.0);
        if pal.glass {
            let (glass_tint, sheen) = if pal.light {
                // Crystal milk-glass: 18%–28% veil over normal/bright wallpapers (slightly firmer over pitch-black wallpapers)
                let base_a = (0.18 + 0.08 * g + (0.45 - monet.top_luma).max(0.0) * 0.34).clamp(0.18, 0.46);
                (
                    Rgba::rgba_f(255, 255, 255, base_a),
                    0.095 + 0.025 * g,
                )
            } else {
                // Smoked crystal-glass: 20%–32% veil over dark/medium wallpapers (slightly firmer over snow-bright wallpapers)
                let base_a = (0.20 + 0.10 * g + (monet.top_luma - 0.55).max(0.0) * 0.42).clamp(0.20, 0.48);
                (
                    Rgba::rgba_f(10, 14, 24, base_a),
                    0.065 + 0.025 * g,
                )
            };
            canvas.fill_wallpaper_liquid_glass(
                RectF::new(0.0, 0.0, w, h),
                [0.0; 4],
                pal,
                glass_tint,
                Rgba::TRANSPARENT,
                sheen,
                0.88 + 0.12 * g,
            );
        } else if g > 0.005 {
            canvas.fill_rect(RectF::new(0.0, 0.0, w, h), pal.glass_tint.with_alpha(g));
        }

        // High-contrast solid foreground ink matched to skin & effective Liquid Glass luminance
        let dark_on_bright_wp = !pal.light && monet.top_luma > 0.72;
        let light_fg_ctx = pal.light || dark_on_bright_wp;

        let bar_ink = if light_fg_ctx {
            Rgba::rgb(10, 14, 24)
        } else {
            pal.ink
        };
        let bar_ink_sub = bar_ink;
        let bar_ink_mute = bar_ink.with_alpha(0.48);
        let emerald_ink = if light_fg_ctx {
            Rgba::hex(0x047857)
        } else {
            Rgba::hex(0x34d399)
        };
        let warn_ink = if light_fg_ctx {
            Rgba::hex(0xc2410c)
        } else {
            pal.warn
        };
        let pill_bg = if light_fg_ctx {
            Rgba::rgba_f(255, 255, 255, 0.42)
        } else {
            Rgba::rgba_f(255, 255, 255, 0.14)
        };
        let pill_rim = if light_fg_ctx {
            Rgba::rgba_f(255, 255, 255, 0.68)
        } else {
            Rgba::rgba_f(255, 255, 255, 0.24)
        };

        // 2. Center Interactive Cluster: Minimal Borderless Workspace Dots + Optional Media/OSD Capsule
        let (dots, _) = niri.workspace_dots(out_name);
        let mut dots_w = 0.0_f32;
        for (_, is_act, is_empty) in &dots {
            dots_w += if *is_act {
                18.0
            } else if *is_empty {
                6.5
            } else {
                6.0
            };
        }
        if dots.len() > 1 {
            dots_w += ((dots.len() - 1) as f32) * 6.0;
        }

        let live_media = !sys.media_title.is_empty() || sys.media_playing;
        if live_media && self.media_reveal.pos == 0.0 && self.media_reveal.target == 0.0 {
            self.sync_media(sys);
            self.media_reveal.snap(1.0);
        } else if live_media {
            self.cached_media_title = if sys.media_title.is_empty() {
                "正在播放".into()
            } else {
                sys.media_title.clone()
            };
            self.cached_media_playing = sys.media_playing;
        }

        let media_r = self.media_reveal.pos.clamp(0.0, 1.0);
        let media_ease = 1.0 - (1.0 - media_r).powi(2);
        let has_media_visual = media_r > 0.008;
        const MEDIA_CAPSULE_MIN_W: f32 = 48.0;
        const MEDIA_CAPSULE_MAX_W: f32 = 220.0;
        const MEDIA_TEXT_LEFT_INSET: f32 = 26.0;
        const MEDIA_TEXT_RIGHT_PAD: f32 = 11.0;
        const MEDIA_MAX_TEXT_W: f32 =
            MEDIA_CAPSULE_MAX_W - MEDIA_TEXT_LEFT_INSET - MEDIA_TEXT_RIGHT_PAD;

        let (media_part, media_tw) = if has_media_visual {
            let raw = if !sys.media_title.is_empty() {
                sys.media_title.as_str()
            } else if !self.cached_media_title.is_empty() {
                self.cached_media_title.as_str()
            } else {
                "正在播放"
            };
            text.ellipsize(
                raw,
                MEDIA_MAX_TEXT_W,
                BAR_FONT,
                FontWeight::SemiBold,
                canvas.scale,
            )
        } else {
            (String::new(), 0.0)
        };
        let natural_media_w = if has_media_visual {
            MEDIA_TEXT_LEFT_INSET + media_tw.ceil() + MEDIA_TEXT_RIGHT_PAD
        } else {
            0.0
        };
        let full_media_w = if has_media_visual {
            natural_media_w.clamp(MEDIA_CAPSULE_MIN_W, MEDIA_CAPSULE_MAX_W)
        } else {
            0.0
        };

        let osd_r = self.osd_reveal.pos.clamp(0.0, 1.0);
        let vis_r = media_r.max(osd_r);
        let show_capsule = vis_r > 0.01;
        let taper = 0.72 + 0.28 * media_ease.max(osd_r);
        let pill_h = BAR_CAPSULE_H * taper + 1.0 * osd_r;
        let base_media_w = if has_media_visual {
            pill_h + (full_media_w - pill_h).max(0.0) * media_ease
        } else {
            0.0
        };
        let target_osd_w = if self.osd.has_slider {
            268.0_f32
        } else {
            let (tw, _) =
                text.measure(&self.osd.label, BAR_FONT, FontWeight::SemiBold, canvas.scale);
            (40.0 + tw + 16.0).clamp(144.0, 296.0)
        };
        let capsule_w = if show_capsule {
            base_media_w + (target_osd_w - base_media_w) * osd_r
        } else {
            0.0
        };

        let media_slot_w = (12.0 + full_media_w) * media_ease;
        let osd_slot_w = (12.0 + target_osd_w) * osd_r;
        let active_slot_w = media_slot_w + (osd_slot_w - media_slot_w) * osd_r;
        let gap_c = 12.0_f32 * media_ease.max(osd_r);

        // Active Focused Window Control Capsule (`[ 终端 · 50% ]` — replaces in-window TopPill with zero window occlusion)
        let est_screen_h = if w >= 1100.0 {
            (w / 1.6).round()
        } else {
            (w * 1.6).round()
        };
        let focused_win = Self::focused_active_window(niri, out_name);
        if let Some(fw) = focused_win {
            self.cached_win_id = fw.id;
            self.cached_win_floating = fw.is_floating;
            self.cached_win_label = friendly_window_label(&fw.app_id, &fw.title);
            self.cached_win_badge = if fw.is_floating {
                "浮窗".to_string()
            } else {
                let (_, pct) = prefs.active_or_display_pct(fw.tile_width, w as f64, est_screen_h as f64);
                format!("{pct}%")
            };
            if self.win_reveal.pos == 0.0 && self.win_reveal.target == 0.0 {
                self.win_reveal.snap(1.0);
            } else {
                self.win_reveal.set_target(1.0);
            }
        } else if self.win_reveal.target > 0.0 {
            self.win_reveal.set_target(0.0);
        }

        let win_r_val = self.win_reveal.pos.clamp(0.0, 1.0);
        let win_ease = 1.0 - (1.0 - win_r_val).powi(2);
        let has_win_visual = win_r_val > 0.01 && !self.cached_win_label.is_empty();
        let win_max_lbl_w = if show_capsule || w < 1024.0 { 92.0_f32 } else { 132.0_f32 };
        let (win_lbl_ell, win_lbl_tw) = if has_win_visual {
            text.ellipsize(
                &self.cached_win_label,
                win_max_lbl_w,
                BAR_FONT,
                FontWeight::SemiBold,
                canvas.scale,
            )
        } else {
            (String::new(), 0.0)
        };
        let (win_bdg_tw, _) = if has_win_visual {
            text.measure(&self.cached_win_badge, 11.2, FontWeight::Bold, canvas.scale)
        } else {
            (0.0, 0.0)
        };
        let win_badge_w = if has_win_visual {
            (win_bdg_tw.ceil() + 11.0).max(36.0)
        } else {
            0.0
        };
        let full_win_w = if has_win_visual {
            (11.0 + win_lbl_tw.ceil() + 14.0 + win_badge_w + 4.5).clamp(84.0, 224.0)
        } else {
            0.0
        };
        let win_slot_w = if has_win_visual {
            (10.0 + full_win_w) * win_ease
        } else {
            0.0
        };

        let total_center_w = dots_w + win_slot_w + active_slot_w;
        let cx0 = ((w - total_center_w) * 0.5).max(180.0);
        let cx1 = cx0 + total_center_w;
        self.center_span = (cx0 - 8.0, cx1 + 8.0);

        // 2a. Clean Borderless Monochrome Workspace Dots (`━━` active, `•` occupied, `○` trailing empty)
        let mut dx = cx0;
        for &(ws_idx, is_act, is_trailing_empty) in &dots {
            let dw = if is_act {
                18.0
            } else if is_trailing_empty {
                6.5
            } else {
                6.0
            };
            let dh = if is_trailing_empty { 6.5 } else { 6.0 };
            let dr = RectF::new(dx, (h - dh) * 0.5, dw, dh);
            if is_act && is_trailing_empty {
                canvas.fill_round_rect(dr, dh * 0.5, bar_ink.with_alpha(0.24));
                canvas.stroke_round_rect(dr, dh * 0.5, 1.4, bar_ink.with_alpha(0.88));
            } else if is_act {
                canvas.fill_round_rect(dr, dh * 0.5, bar_ink.with_alpha(0.90));
            } else if is_trailing_empty {
                canvas.stroke_round_rect(dr, dh * 0.5, 1.35, bar_ink_mute);
            } else {
                canvas.fill_round_rect(dr, dh * 0.5, bar_ink_mute);
            }
            let hit_r = RectF::new(dx - 4.0, 2.0, dw + 8.0, h - 4.0);
            self.hits.push((
                hit_r,
                if is_act {
                    CenterHit::Overview
                } else {
                    CenterHit::Workspace(ws_idx)
                },
            ));
            dx += dw + 6.0;
        }

        // 2a-bis. TopBar Active Focused Window Capsule (`[ 终端 ▾  [50%] ]`)
        if has_win_visual {
            let win_alpha = win_r_val.powf(1.25).clamp(0.0, 1.0);
            let win_pill_h = BAR_CAPSULE_H * (0.76 + 0.24 * win_ease);
            let win_cur_w = win_pill_h + (full_win_w - win_pill_h).max(0.0) * win_ease;
            if win_alpha > 0.015 && win_cur_w >= win_pill_h * 0.9 {
                let win_rad = win_pill_h * 0.5;
                let win_rect = RectF::new(
                    cx0 + dots_w + 10.0 * win_ease,
                    (h - win_pill_h) * 0.5,
                    win_cur_w,
                    win_pill_h,
                );
                self.win_capsule_rect = win_rect;
                if pal.glass && win_alpha > 0.05 && win_rect.w >= 32.0 {
                    canvas.draw_glass_shadow(win_rect, win_rad, 8.0, 1.5, 0.11 * win_alpha);
                }
                canvas.fill_round_rect(win_rect, win_rad, pill_bg.with_alpha(win_alpha));
                canvas.stroke_round_rect(win_rect, win_rad, 1.0, pill_rim.with_alpha(win_alpha));

                let content_a = ((win_r_val - 0.30) / 0.70).clamp(0.0, 1.0);
                if content_a > 0.01 && win_rect.w >= 72.0 {
                    let clip_r = RectF::new(
                        win_rect.x + 3.0,
                        win_rect.y,
                        (win_rect.w - 6.0).max(1.0),
                        win_rect.h,
                    );
                    canvas.set_clip_round_rect(Some((clip_r, [win_rad; 4])));

                    let badge_h = 18.0_f32;
                    let badge_r = RectF::new(
                        win_rect.x + win_rect.w - 4.5 - win_badge_w,
                        (h - badge_h) * 0.5,
                        win_badge_w,
                        badge_h,
                    );
                    let badge_bg = if self.cached_win_floating {
                        pal.acc.with_alpha(0.22 * content_a)
                    } else if light_fg_ctx {
                        Rgba::rgba_f(15, 23, 42, 0.10 * content_a)
                    } else {
                        Rgba::rgba_f(255, 255, 255, 0.15 * content_a)
                    };
                    canvas.fill_round_rect(badge_r, badge_h * 0.5, badge_bg);
                    text.draw_in_rect(
                        canvas,
                        &self.cached_win_badge,
                        badge_r,
                        11.2,
                        FontWeight::Bold,
                        if self.cached_win_floating {
                            pal.acc_ink.with_alpha(content_a)
                        } else {
                            bar_ink.with_alpha(content_a)
                        },
                        Align::Center,
                    );

                    let lbl_x = win_rect.x + 11.0;
                    let chev_x = lbl_x + win_lbl_tw.ceil() + 3.5;
                    text.draw_in_rect(
                        canvas,
                        &win_lbl_ell,
                        RectF::new(lbl_x, 0.0, win_lbl_tw.ceil() + 2.0, h),
                        BAR_FONT,
                        FontWeight::SemiBold,
                        bar_ink.with_alpha(content_a),
                        Align::Left,
                    );
                    // Subtle downward chevron `▾` indicating expandable window menu
                    let cy_c = h * 0.5 + 0.5;
                    let chev_col = bar_ink_mute.with_alpha(0.55 * content_a);
                    canvas.draw_line(chev_x, cy_c - 1.6, chev_x + 3.0, cy_c + 1.6, 1.45, chev_col);
                    canvas.draw_line(
                        chev_x + 3.0,
                        cy_c + 1.6,
                        chev_x + 6.0,
                        cy_c - 1.6,
                        1.45,
                        chev_col,
                    );

                    canvas.set_clip_round_rect(None);

                    if focused_win.is_some() && win_r_val > 0.55 {
                        self.hits.push((
                            RectF::new(win_rect.x - 3.0, 2.0, win_rect.w + 6.0, h - 4.0),
                            CenterHit::WinMenu {
                                win_id: self.cached_win_id,
                                cx: win_rect.x + win_rect.w * 0.5,
                                is_floating: self.cached_win_floating,
                            },
                        ));
                    }
                }
            }
        }

        // 2b. Liquid Glass Media / OSD Capsule (strictly absent when no music & no OSD!)
        let cap_alpha = (media_r.powf(1.35)).max(osd_r * 1.4).clamp(0.0, 1.0);
        if show_capsule && cap_alpha > 0.015 && capsule_w >= pill_h * 0.9 {
            let pill_rad = pill_h * 0.5;
            let isl_r = RectF::new(cx0 + dots_w + win_slot_w + gap_c, (h - pill_h) * 0.5, capsule_w, pill_h);
            self.osd.capsule_rect = isl_r;

            if pal.glass && cap_alpha > 0.05 && isl_r.w >= 32.0 {
                canvas.draw_glass_shadow(isl_r, pill_rad, 8.0, 1.5, 0.12 * cap_alpha);
            }
            canvas.fill_round_rect(isl_r, pill_rad, pill_bg.with_alpha(cap_alpha));
            canvas.stroke_round_rect(isl_r, pill_rad, 1.0, pill_rim.with_alpha(cap_alpha));

            let media_fade = ((media_r - 0.36) / 0.64).clamp(0.0, 1.0);
            let norm_alpha = if has_media_visual {
                media_fade * ((0.55 - osd_r) / 0.55).clamp(0.0, 1.0)
            } else {
                0.0
            };
            if norm_alpha > 0.01 && isl_r.w >= 44.0 {
                let inner_clip = RectF::new(
                    isl_r.x + 5.0,
                    isl_r.y,
                    (isl_r.w - 10.0).max(1.0),
                    isl_r.h,
                );
                canvas.set_clip_round_rect(Some((inner_clip, [pill_rad; 4])));
                let center_slack = ((full_media_w - natural_media_w) * 0.5).max(0.0);
                let mut tx = isl_r.x + 10.5 + center_slack;
                let eq_cols = [
                    Rgba::hex(0xa855f7).with_alpha(norm_alpha),
                    Rgba::hex(0xec4899).with_alpha(norm_alpha),
                    Rgba::hex(0x3b82f6).with_alpha(norm_alpha),
                ];
                let eq_base_y = (h + 10.0) * 0.5;
                let is_playing = sys.media_playing || (live_media && self.cached_media_playing);
                let offload_eq = self.eq_subsurface_enabled
                    && is_playing
                    && norm_alpha >= 0.99
                    && !self.is_animating();
                if offload_eq {
                    let x0 = (tx - 1.5).floor() as i32;
                    let y0 = (eq_base_y - 12.0).floor() as i32;
                    self.eq_slot = Some(MediaEqSlot {
                        x: x0,
                        y: y0,
                        sub_x: tx - x0 as f32,
                        base_y: eq_base_y - y0 as f32,
                        alpha: norm_alpha,
                    });
                } else {
                    for (bi, &ec) in eq_cols.iter().enumerate() {
                        let bh = if is_playing {
                            let ph = self.anim_phase + (bi as f32) * 1.35;
                            3.0 + (ph.sin().abs()) * 7.5
                        } else {
                            4.0
                        };
                        canvas.fill_round_rect(
                            RectF::new(tx + (bi as f32) * 4.0, eq_base_y - bh, 2.2, bh),
                            1.1,
                            ec,
                        );
                    }
                }
                tx += 15.5;
                text.draw_in_rect(
                    canvas,
                    &media_part,
                    RectF::new(tx, 0.0, MEDIA_MAX_TEXT_W, h),
                    BAR_FONT,
                    FontWeight::SemiBold,
                    bar_ink.with_alpha(norm_alpha),
                    Align::Left,
                );
                canvas.set_clip_round_rect(None);
            }

            let osd_alpha = ((osd_r - 0.28) / 0.72).clamp(0.0, 1.0);
            if osd_alpha > 0.01 {
                let ic_col = match self.osd.kind {
                    OsdKind::Volume { muted: true } | OsdKind::MicMute { muted: true } => {
                        Rgba::hex(0xf97316).with_alpha(osd_alpha)
                    }
                    OsdKind::Brightness => Rgba::hex(if light_fg_ctx { 0xd97706 } else { 0xfbbf24 })
                        .with_alpha(osd_alpha),
                    OsdKind::Volume { muted: false } => bar_ink.with_alpha(osd_alpha),
                    OsdKind::MicMute { muted: false } | OsdKind::Toast => {
                        Rgba::hex(if light_fg_ctx { 0x059669 } else { 0x34d399 })
                            .with_alpha(osd_alpha)
                    }
                };
                icons.draw(
                    canvas,
                    self.osd.icon,
                    RectF::new(isl_r.x + 11.0, (h - BAR_ICON) * 0.5, BAR_ICON, BAR_ICON),
                    ic_col,
                    BAR_STROKE,
                );

                if self.osd.has_slider && isl_r.w >= 140.0 {
                    let scrubbing = self.osd.dragging_slot.is_some();
                    let th = if scrubbing { 7.5_f32 } else { 5.5_f32 };
                    let tw = (isl_r.w - 88.0).max(32.0);
                    let track = RectF::new(isl_r.x + 33.5, (h - th) * 0.5, tw, th);
                    self.osd.track_rect = track;

                    let track_bg = if light_fg_ctx {
                        Rgba::rgba_f(18, 24, 38, 0.14 * osd_alpha)
                    } else {
                        Rgba::rgba_f(255, 255, 255, 0.18 * osd_alpha)
                    };
                    canvas.fill_round_rect(track, th * 0.5, track_bg);
                    let frac = self.osd_val.pos.clamp(0.0, 1.0);
                    let fill_w = (track.w * frac).max(0.0);
                    if fill_w > 1.2 {
                        let fill_col = match self.osd.kind {
                            OsdKind::Volume { muted: true } => {
                                if light_fg_ctx {
                                    Rgba::rgba_f(18, 24, 38, 0.28 * osd_alpha)
                                } else {
                                    Rgba::rgba_f(255, 255, 255, 0.30 * osd_alpha)
                                }
                            }
                            OsdKind::Brightness => {
                                Rgba::hex(if light_fg_ctx { 0xd97706 } else { 0xfbbf24 })
                                    .with_alpha(osd_alpha)
                            }
                            _ => Rgba::hex(if light_fg_ctx { 0x2563eb } else { 0x3b82f6 })
                                .with_alpha(osd_alpha),
                        };
                        canvas.fill_round_rect(
                            RectF::new(track.x, track.y, fill_w.max(th), th),
                            th * 0.5,
                            fill_col,
                        );
                    }

                    let val_col = if matches!(self.osd.kind, OsdKind::Volume { muted: true }) {
                        Rgba::hex(0xf97316).with_alpha(osd_alpha)
                    } else {
                        bar_ink.with_alpha(osd_alpha)
                    };
                    text.draw_in_rect(
                        canvas,
                        &self.osd.label,
                        RectF::new(isl_r.x + isl_r.w - 49.0, 0.0, 39.0, h),
                        BAR_FONT,
                        FontWeight::SemiBold,
                        val_col,
                        Align::Right,
                    );
                } else if !self.osd.has_slider && isl_r.w >= 96.0 {
                    text.draw_in_rect(
                        canvas,
                        &self.osd.label,
                        RectF::new(isl_r.x + 33.0, 0.0, (isl_r.w - 44.0).max(24.0), h),
                        BAR_FONT,
                        FontWeight::SemiBold,
                        bar_ink.with_alpha(osd_alpha),
                        Align::Left,
                    );
                }
            }

            if live_media && media_r > 0.55 && osd_r < 0.45 {
                self.hits.push((
                    RectF::new(isl_r.x, 2.0, isl_r.w, h - 4.0),
                    CenterHit::IslandPop,
                ));
            }
        }

        // 3. Left Wing: Clean Monochrome Clock + Inline Stylus / BT Peripheral Indicators (zero chunky colored capsules!)
        let mut lx = BAR_EDGE_PAD;
        let clock_str = if prefs.show_seconds {
            sys.time_hms.as_str()
        } else {
            sys.time_hm.as_str()
        };
        let (clk_tw, _) = text.measure(clock_str, BAR_FONT, FontWeight::SemiBold, canvas.scale);
        let clk_w = clk_tw.ceil() + 2.0;
        text.draw_in_rect(
            canvas,
            clock_str,
            RectF::new(lx, 0.0, clk_w + 4.0, h),
            BAR_FONT,
            FontWeight::SemiBold,
            bar_ink,
            Align::Left,
        );
        lx += clk_w + 14.0;

        let max_lx = (self.center_span.0 - 12.0).max(lx);
        for dev in sys.sorted_topbar_peripherals() {
            let pct_str = match dev.battery_pct {
                Some(p) => format!("{p}%"),
                None => continue,
            };
            let (ptw, _) = text.measure(&pct_str, BAR_FONT, FontWeight::SemiBold, canvas.scale);
            let item_w = BAR_ICON + 4.5 + ptw.ceil();
            if lx + item_w > max_lx {
                break;
            }
            let is_low = dev.battery_pct.is_some_and(|p| p <= 20);
            let fg = if is_low { warn_ink } else { bar_ink_sub };

            icons.draw(
                canvas,
                dev.kind.icon_name(),
                RectF::new(lx, (h - BAR_ICON) * 0.5, BAR_ICON, BAR_ICON),
                fg,
                BAR_STROKE,
            );
            text.draw_in_rect(
                canvas,
                &pct_str,
                RectF::new(lx + BAR_ICON + 4.5, 0.0, ptw.ceil() + 4.0, h),
                BAR_FONT,
                FontWeight::SemiBold,
                fg,
                Align::Left,
            );
            lx += item_w + 13.0;
        }

        // Active screen-recording capsule (`● 00:14`, pulsing red pill; 1-tap to stop recording)
        if let Some(rec_lbl) = &self.recording_label {
            let (rtw, _) = text.measure(rec_lbl, 12.2, FontWeight::Bold, canvas.scale);
            let pill_h = 22.0;
            let pill_w = (10.0 + 7.5 + 6.0 + rtw.ceil() + 10.0).max(64.0);
            if lx + pill_w <= max_lx {
                let pr = RectF::new(lx, (h - pill_h) * 0.5, pill_w, pill_h);
                canvas.fill_round_rect(pr, pill_h * 0.5, Rgba::hex(0xef4444));
                let dot_a = 0.65 + 0.35 * (self.anim_phase * 2.5).sin().abs();
                canvas.fill_round_rect(
                    RectF::new(pr.x + 9.0, pr.y + (pill_h - 7.0) * 0.5, 7.0, 7.0),
                    3.5,
                    Rgba::WHITE.with_alpha(dot_a),
                );
                text.draw_in_rect(
                    canvas,
                    rec_lbl,
                    RectF::new(pr.x + 19.5, pr.y, pill_w - 26.0, pill_h),
                    12.2,
                    FontWeight::Bold,
                    Rgba::WHITE,
                    Align::Left,
                );
                self.tray_hits.push((
                    RectF::new(pr.x - 3.0, 0.0, pill_w + 6.0, h),
                    REC_CAPSULE_ID.to_string(),
                ));
            }
        }

        // 4. Right Wing: Bold Status Icons + Live Charge/Discharge Wattage + Battery `%` + High-Contrast Battery Cell
        let mut rx = w - BAR_EDGE_PAD;
        // Use the real bypass state: `usb_online && !bat_charging` also fires when a weak
        // adapter is plugged in but the cell is still net-discharging, which is not bypass.
        let bypass_active = sys.bat_bypass;

        let cell_w = 24.5_f32;
        let cell_h = 12.5_f32;
        rx -= cell_w + 3.0;
        let cell_r = RectF::new(rx, (h - cell_h) * 0.5, cell_w, cell_h);
        canvas.stroke_round_rect(cell_r, 3.6, 1.8, bar_ink.with_alpha(0.88));
        canvas.fill_round_rect(
            RectF::new(cell_r.x + cell_w + 1.2, (h - 5.0) * 0.5, 2.1, 5.0),
            1.0,
            bar_ink.with_alpha(0.88),
        );
        let fill_frac = (sys.bat_pct as f32 / 100.0).clamp(0.08, 1.0);
        let inner_cell = cell_r.inset(2.4, 2.4);
        let bat_col = if sys.bat_charging || bypass_active {
            emerald_ink
        } else if sys.bat_pct <= 20 {
            warn_ink
        } else {
            bar_ink
        };
        canvas.fill_round_rect(
            RectF::new(
                inner_cell.x,
                inner_cell.y,
                inner_cell.w * fill_frac,
                inner_cell.h,
            ),
            1.6,
            bat_col,
        );
        if sys.bat_charging {
            icons.draw(
                canvas,
                "bolt",
                RectF::new(
                    cell_r.x + (cell_w - 10.0) * 0.5,
                    (h - 10.0) * 0.5,
                    10.0,
                    10.0,
                ),
                if light_fg_ctx {
                    Rgba::WHITE
                } else {
                    Rgba::hex(0x0b1218)
                },
                2.2,
            );
        }

        if prefs.show_battery_pct {
            let bat_lbl = format!("{}%", sys.bat_pct);
            let (bat_tw_raw, _) =
                text.measure(&bat_lbl, BAR_FONT, FontWeight::SemiBold, canvas.scale);
            let bat_tw = bat_tw_raw.ceil() + 2.0;
            rx -= bat_tw + 6.0;
            text.draw_in_rect(
                canvas,
                &bat_lbl,
                RectF::new(rx, 0.0, bat_tw, h),
                BAR_FONT,
                FontWeight::SemiBold,
                bar_ink,
                Align::Right,
            );
        }

        if prefs.show_netspeed {
            let net_lbl = format_net_speed(sys.net_speed_bps);
            let (net_tw_raw, _) =
                text.measure(&net_lbl, BAR_FONT, FontWeight::SemiBold, canvas.scale);
            let net_tw = net_tw_raw.ceil() + 2.0;
            if rx - (net_tw + 8.5) >= self.center_span.1 + 12.0 {
                rx -= net_tw + 8.5;
                text.draw_in_rect(
                    canvas,
                    &net_lbl,
                    RectF::new(rx, 0.0, net_tw, h),
                    BAR_FONT,
                    FontWeight::SemiBold,
                    bar_ink_sub,
                    Align::Right,
                );
            }
        }

        if prefs.show_power_w {
            let pwr_lbl = format_battery_power(sys);
            let (pwr_tw_raw, _) =
                text.measure(&pwr_lbl, BAR_FONT, FontWeight::SemiBold, canvas.scale);
            let pwr_tw = pwr_tw_raw.ceil() + 2.0;
            let pwr_col = if sys.bat_charging || bypass_active {
                emerald_ink
            } else {
                bar_ink
            };
            if rx - (pwr_tw + 8.5) >= self.center_span.1 + 12.0 {
                rx -= pwr_tw + 8.5;
                text.draw_in_rect(
                    canvas,
                    &pwr_lbl,
                    RectF::new(rx, 0.0, pwr_tw, h),
                    BAR_FONT,
                    FontWeight::SemiBold,
                    pwr_col,
                    Align::Right,
                );
            }
        }
        rx -= 11.5;

        let link = sys.effective_wifi_link();
        let indicators = crate::connectivity::ConnectionIcons::new(sys, &link);
        let wifi_ink = match link {
            crate::sys_state::WifiLinkState::Connected { .. } => bar_ink_sub,
            crate::sys_state::WifiLinkState::Failed { .. } => warn_ink,
            _ => bar_ink_mute,
        };
        let bt_ink = if indicators.bt_count > 0 { bar_ink_sub } else { bar_ink_mute };
        let status_icons = [
            Some((indicators.wifi, wifi_ink)),
            indicators.wired.map(|icon| (icon, bar_ink_sub)),
            sys.bt_on.then_some((indicators.bluetooth, bt_ink)),
            bypass_active.then_some(("bypass_power", emerald_ink)),
            sys.muted.then_some(("volume_off", warn_ink)),
            sys.mic_muted.then_some(("mic_off", warn_ink)),
            prefs.dnd.then_some(("moon_dnd", bar_ink_sub)),
            prefs.keep_awake.then_some(("coffee", bar_ink_sub)),
        ];

        let min_rx = self.center_span.1 + 12.0;
        for (ic_name, col) in status_icons.into_iter().flatten() {
            if rx - BAR_ICON < min_rx {
                break;
            }
            rx -= BAR_ICON;
            icons.draw(
                canvas,
                ic_name,
                RectF::new(rx, (h - BAR_ICON) * 0.5, BAR_ICON, BAR_ICON),
                col,
                BAR_STROKE,
            );
            rx -= 10.0;
        }

        // 5. Native IME status badge (always visible, left of system icons; tap to toggle IM)
        //    followed by SNI tray icons; both use full-bar-height tap targets.
        if !self.ime_badge.is_empty() {
            let is_wide_ascii = self.ime_badge.is_ascii() && self.ime_badge.len() >= 2;
            let badge_w = if is_wide_ascii { 24.0 } else { 20.0 };
            let badge_h = 18.0;
            if rx - badge_w >= min_rx {
                rx -= badge_w;
                let r = RectF::new(rx, (h - badge_h) * 0.5, badge_w, badge_h);
                canvas.fill_round_rect(r, 5.0, bar_ink_sub.with_alpha(0.11));
                canvas.stroke_round_rect(r, 5.0, 1.4, bar_ink_sub.with_alpha(0.75));
                text.draw_in_rect(
                    canvas,
                    &self.ime_badge,
                    r,
                    if is_wide_ascii { 10.2 } else { 11.4 },
                    FontWeight::Bold,
                    bar_ink,
                    Align::Center,
                );
                self.tray_hits.push((
                    RectF::new(rx - 3.0, 0.0, badge_w + 6.0, h),
                    IME_BADGE_ID.to_string(),
                ));
                rx -= 9.5;
            }
        }

        // 5b. P2P Link Mesh online status capsule (`并肩 N` / `锁边`; tap to toggle edge lock)
        if sys.link_peers > 0 || sys.link_edge_locked {
            let link_lbl = if sys.link_edge_locked {
                "锁边".to_string()
            } else {
                format!("并肩{}", sys.link_peers)
            };
            let (lw_raw, _) = text.measure(&link_lbl, 10.6, FontWeight::Bold, canvas.scale);
            let badge_w = (lw_raw.ceil() + 11.0).max(34.0);
            let badge_h = 18.0;
            if rx - badge_w >= min_rx {
                rx -= badge_w;
                let r = RectF::new(rx, (h - badge_h) * 0.5, badge_w, badge_h);
                let col = if sys.link_edge_locked { warn_ink } else { emerald_ink };
                canvas.fill_round_rect(r, 5.5, col.with_alpha(0.16));
                canvas.stroke_round_rect(r, 5.5, 1.35, col.with_alpha(0.82));
                text.draw_in_rect(
                    canvas,
                    &link_lbl,
                    r,
                    10.6,
                    FontWeight::Bold,
                    col,
                    Align::Center,
                );
                self.tray_hits.push((
                    RectF::new(rx - 3.0, 0.0, badge_w + 6.0, h),
                    LINK_BADGE_ID.to_string(),
                ));
                rx -= 9.5;
            }
        }

        if !prefs.tray_collapse {
            self.tray_expanded = false;
        }
        if prefs.tray_collapse && !self.tray_expanded && !self.tray_icons.is_empty() {
            // Collapsed: one expander chip standing in for the whole SNI set.
            if rx - TRAY_ICON >= min_rx {
                rx -= TRAY_ICON;
                let r = RectF::new(rx, (h - TRAY_ICON) * 0.5, TRAY_ICON, TRAY_ICON);
                canvas.fill_round_rect(r, 3.5, bar_ink_sub.with_alpha(0.16));
                let lbl = format!("+{}", self.tray_icons.len());
                text.draw_in_rect(
                    canvas,
                    &lbl,
                    r,
                    10.5,
                    FontWeight::Bold,
                    bar_ink_sub,
                    Align::Center,
                );
                self.tray_hits.push((
                    RectF::new(rx - 3.0, 0.0, TRAY_ICON + 6.0, h),
                    TRAY_EXPAND_ID.to_string(),
                ));
            }
        } else {
            for (id, title, bmp) in &self.tray_icons {
                if rx - TRAY_ICON < min_rx {
                    break;
                }
                rx -= TRAY_ICON;
                let r = RectF::new(rx, (h - TRAY_ICON) * 0.5, TRAY_ICON, TRAY_ICON);
                if let Some(bmp) = bmp {
                    bmp.draw_rounded(canvas, r, 3.5, 1.0, false);
                } else {
                    canvas.stroke_round_rect(r, 3.5, 1.4, bar_ink_sub);
                    // Fallback glyph from the app Title, not the D-Bus id (which can be
                    // an object path starting with '/').
                    let initial = tray_fallback_initial(title);
                    text.draw_in_rect(
                        canvas,
                        &initial,
                        r,
                        10.5,
                        FontWeight::Bold,
                        bar_ink_sub,
                        Align::Center,
                    );
                }
                self.tray_hits
                    .push((RectF::new(rx - 3.0, 0.0, TRAY_ICON + 6.0, h), id.clone()));
                rx -= 8.0;
            }
        }
        let _ = unread_notifs;
    }

    fn scrub_osd_at(&mut self, x: f32) -> BarAction {
        let tr = self.osd.track_rect;
        let is_brightness = self.osd.kind == OsdKind::Brightness;
        let raw_frac = ((x - tr.x) / tr.w.max(1.0)).clamp(0.0, 1.0);
        let pct = if is_brightness {
            ((raw_frac * 99.0).round() as u8 + 1).clamp(1, 100)
        } else {
            (raw_frac * 100.0).round().clamp(0.0, 100.0) as u8
        };
        let snapped_frac = (pct as f32) / 100.0;
        self.osd_val.snap(snapped_frac);
        if !is_brightness {
            self.osd.kind = OsdKind::Volume { muted: pct == 0 };
            self.osd.icon = if pct == 0 { "volume_off" } else { "sound" };
        }
        self.osd.label = format!("{pct}%");
        BarAction::ScrubOsd { is_brightness, pct }
    }

    pub fn no_pull_center_span(&self, bar_w: f32) -> (f32, f32) {
        let w = bar_w.max(320.0);
        let band_lo = w * 0.33;
        let band_hi = w * 0.67;
        let (c0, c1) = self.center_span;
        if c1 > c0 {
            (band_lo.min(c0), band_hi.max(c1))
        } else {
            (band_lo, band_hi)
        }
    }

    pub fn is_in_center_no_pull(&self, x: f32, bar_w: f32) -> bool {
        let (lo, hi) = self.no_pull_center_span(bar_w);
        x >= lo && x <= hi
    }

    pub fn on_touch_down(&mut self, slot: i32, x: f32, y: f32, bar_w: f32) -> BarAction {
        if self.osd_reveal.pos > 0.55
            && self.osd.has_slider
            && self.osd.capsule_rect.inset(-8.0, -8.0).contains(x, y)
        {
            self.osd.dragging_slot = Some(slot);
            self.osd.expires_at = None;
            self.gesture = None;
            HapticEngine::global().pulse_norm(HapticKind::Tick, x / self.last_width);
            return self.scrub_osd_at(x);
        }

        // Tray icon tap: consume without starting a pull-down gesture.
        for (r, id) in self.tray_hits.iter().rev() {
            if r.contains(x, y) {
                self.tray_press = Some((slot, id.clone(), x, y));
                self.gesture = None;
                return BarAction::None;
            }
        }

        let on_win_capsule = self
            .hits
            .iter()
            .rev()
            .any(|&(r, hit)| r.contains(x, y) && matches!(hit, CenterHit::WinMenu { .. }));
        let in_center = on_win_capsule || self.is_in_center_no_pull(x, bar_w);
        let wing = if x < bar_w * 0.5 {
            PullWing::Left
        } else {
            PullWing::Right
        };
        self.gesture = Some(BarGesture {
            slot,
            x0: x,
            y0: y,
            last_y: y,
            last_t: Instant::now(),
            vy: 0.0,
            in_center,
            wing,
            pulling: false,
        });
        BarAction::None
    }

    pub fn on_touch_motion(&mut self, slot: i32, x: f32, y: f32) -> BarAction {
        if self.osd.dragging_slot == Some(slot) {
            return self.scrub_osd_at(x);
        }
        if let Some((s, _, x0, y0)) = &self.tray_press {
            if *s == slot && (x - x0).hypot(y - y0) > 16.0 {
                self.tray_press = None;
            }
            return BarAction::None;
        }

        let Some(g) = &mut self.gesture else {
            return BarAction::None;
        };
        if g.slot != slot || g.in_center {
            return BarAction::None;
        }
        let now = Instant::now();
        let dt = now.duration_since(g.last_t).as_secs_f32().max(0.001);
        let dy_step = y - g.last_y;
        g.vy = g.vy * 0.45 + (dy_step / dt) * 0.55;
        g.last_y = y;
        g.last_t = now;

        let total_dy = y - g.y0;
        if !g.pulling && total_dy > 7.0 {
            g.pulling = true;
            HapticEngine::global().pulse_norm(HapticKind::Light, g.x0 / self.last_width);
        }
        if g.pulling {
            return BarAction::DragConsole {
                wing: g.wing,
                finger_y: y.max(12.0),
            };
        }
        BarAction::None
    }

    pub fn on_touch_cancel(&mut self) -> BarAction {
        self.tray_press = None;
        if self.osd.dragging_slot.take().is_some() {
            self.osd.expires_at = Some(Instant::now() + Duration::from_millis(1500));
        }
        if let Some(g) = self.gesture.take() {
            if g.pulling {
                return BarAction::FinishPull {
                    wing: g.wing,
                    vy: g.vy,
                };
            }
        }
        BarAction::None
    }

    pub fn on_touch_up(&mut self, slot: i32, x: f32, y: f32) -> BarAction {
        if self.osd.dragging_slot == Some(slot) {
            self.osd.dragging_slot = None;
            self.osd.expires_at = Some(Instant::now() + Duration::from_millis(1500));
            return self.scrub_osd_at(x);
        }
        if let Some((s, id, x0, y0)) = self.tray_press.take() {
            if s == slot && (x - x0).hypot(y - y0) <= 16.0 {
                HapticEngine::global().pulse_norm(HapticKind::Tick, x / self.last_width);
                if id == TRAY_EXPAND_ID {
                    self.tray_expanded = !self.tray_expanded;
                    return BarAction::ToggleTrayExpand;
                }
                if id == IME_BADGE_ID {
                    return BarAction::ToggleIme;
                }
                if id == LINK_BADGE_ID {
                    return BarAction::ToggleLinkEdgeLock;
                }
                if id == REC_CAPSULE_ID {
                    return BarAction::StopRecording;
                }
                return BarAction::TrayTap { id, x, y };
            }
            return BarAction::None;
        }

        let Some(g) = self.gesture.take() else {
            return BarAction::None;
        };
        if g.slot != slot {
            return BarAction::None;
        }
        if g.in_center {
            if (x - g.x0).hypot(y - g.y0) <= 18.0 {
                for &(r, hit) in self.hits.iter().rev() {
                    if r.contains(x, y) {
                        HapticEngine::global().pulse_norm(HapticKind::Tick, x / self.last_width);
                        match hit {
                            CenterHit::Workspace(idx) => {
                                focus_workspace_idx(idx.min(250) as u8);
                                return BarAction::None;
                            }
                            CenterHit::Overview => {
                                toggle_overview();
                                return BarAction::None;
                            }
                            CenterHit::IslandPop => {
                                return BarAction::ToggleIslandPop;
                            }
                            CenterHit::WinMenu {
                                win_id,
                                cx,
                                is_floating,
                            } => {
                                return BarAction::ToggleWindowMenu {
                                    win_id,
                                    cx,
                                    is_floating,
                                };
                            }
                        }
                    }
                }
            }
            return BarAction::None;
        }

        if g.pulling {
            return BarAction::FinishPull {
                wing: g.wing,
                vy: g.vy,
            };
        }
        if (x - g.x0).hypot(y - g.y0) <= 16.0 {
            HapticEngine::global().pulse_norm(HapticKind::Tick, x / self.last_width);
            return BarAction::OpenConsole { wing: g.wing };
        }
        BarAction::None
    }
}

pub fn format_battery_power(sys: &SysSnapshot) -> String {
    let w = if sys.bat_watts.is_finite() { sys.bat_watts.max(0.0) } else { 0.0 };
    if sys.bat_charging && w >= 0.05 {
        format!("+{w:.1}W")
    } else if sys.usb_online && w < 0.05 {
        "0.0W".to_string()
    } else if w < 0.05 {
        "0.0W".to_string()
    } else {
        format!("-{w:.1}W")
    }
}

/// Crisp, tablet-friendly short label for the TopBar active-window control capsule.
pub fn friendly_window_label(app_id: &str, title: &str) -> String {
    let low = app_id.trim().to_ascii_lowercase();
    match low.as_str() {
        "foot" | "footclient" | "alacritty" | "kitty" | "wezterm" => return "终端".into(),
        "firefox" | "firefox-esr" | "org.mozilla.firefox" => return "Firefox".into(),
        "chromium" | "google-chrome" | "brave-browser" => return "Chromium".into(),
        "fyi.tb520fu.settings" | "tb520fu-settings" => return "设置".into(),
        "fyi.tb520fu.link" | "tb520fu-link-panel" => return "并肩互联".into(),
        "org.gnome.nautilus" | "nautilus" | "thunar" | "dolphin" => return "文件".into(),
        "code" | "code-oss" | "codium" | "zed" | "dev.zed.zed" => return "编辑器".into(),
        "mpv" | "vlc" | "io.mpv.mpv" => return "影音".into(),
        _ => {}
    }
    if low.starts_with("zui.") || low.starts_with("waydroid") || low.contains(".waydroid") {
        let t = title.trim();
        if !t.is_empty() && !t.starts_with("zui.") {
            return concise_title_head(t);
        }
        return "安卓应用".into();
    }
    if !app_id.trim().is_empty() {
        let seg = app_id
            .trim()
            .rsplit('.')
            .next()
            .unwrap_or(app_id.trim())
            .trim();
        if !seg.is_empty() {
            let mut chs = seg.chars();
            if let Some(first) = chs.next() {
                let mut out: String = first.to_uppercase().collect();
                out.push_str(chs.as_str());
                return out;
            }
        }
    }
    let t = title.trim();
    if !t.is_empty() {
        return concise_title_head(t);
    }
    "窗口".into()
}

fn concise_title_head(title: &str) -> String {
    for sep in [" — ", " - ", " | ", " · "] {
        if let Some((_, tail)) = title.rsplit_once(sep) {
            let tail = tail.trim();
            if !tail.is_empty() && tail.chars().count() <= 14 {
                return tail.to_string();
            }
        }
    }
    title.chars().take(14).collect()
}

/// First alphanumeric of the app Title, uppercased, for the icon-less tray slot.
/// Never derives from the D-Bus id: ayatana items register bare object paths, so
/// an id-based glyph rendered a meaningless '/' box (the "swallowed icon" bug).
fn tray_fallback_initial(title: &str) -> String {
    title
        .chars()
        .find(|c| c.is_alphanumeric())
        .unwrap_or('?')
        .to_uppercase()
        .collect()
}

#[cfg(test)]
mod g25_fix_06_bar_tests {
    use super::*;

    #[test]
    fn eq_subsurface_and_power_reject_nan_and_infinity() {
        let bar = StatusBar::new();
        let slot = MediaEqSlot { x: 0, y: 0, sub_x: f32::NAN, base_y: 12.0, alpha: 1.0 };
        let mut buf = [0u8; 64];
        bar.render_eq_subsurface_bgra(slot, 4, 4, f32::NAN, &mut buf);
        assert_eq!(buf, [0u8; 64]);

        let mut sys = SysSnapshot::default();
        sys.bat_watts = f32::INFINITY;
        assert_eq!(format_battery_power(&sys), "0.0W");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb520fu_ui::color::Skin;

    #[test]
    fn tray_fallback_glyph_uses_title_not_object_path() {
        assert_eq!(tray_fallback_initial("clash-verge"), "C");
        assert_eq!(tray_fallback_initial("微信"), "微");
        assert_eq!(tray_fallback_initial(""), "?");
        assert_eq!(tray_fallback_initial("///"), "?");
    }

    #[test]
    fn topbar_active_window_capsule_toggles_menu_cycles_preset_and_pulls_down() {
        let mut bar = StatusBar::new();
        let mut canvas = Canvas::new(2944, 72, 2.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin(Skin::GlassLight);
        let sys = SysSnapshot::default();
        let prefs = ShellPrefs::default();

        // Empty desktop -> no window capsule rendered
        let empty_niri = NiriSnapshot::default();
        bar.render(&mut canvas, &icons, &mut text, &pal, &sys, &empty_niri, &prefs, 0);
        assert_eq!(bar.win_capsule_rect.w, 0.0);

        // Focused 50% tiled Firefox window (`706.2 px` under `gaps=2, outer_flush=true`)
        let niri = NiriSnapshot {
            connected: true,
            workspaces: vec![crate::niri_ipc::WorkspaceInfo {
                id: 1,
                idx: 1,
                output: "DSI-1".into(),
                is_active: true,
                is_focused: true,
            }],
            windows: vec![crate::niri_ipc::WindowInfo {
                id: 42,
                title: "知乎 — Mozilla Firefox".into(),
                app_id: "firefox".into(),
                workspace_id: Some(1),
                is_focused: true,
                is_floating: false,
                col_index: Some(1),
                row_index: Some(1),
                tile_width: 706.2,
                tile_height: 884.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        bar.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs, 0);
        assert!(bar.win_capsule_rect.w >= 84.0);
        assert_eq!(bar.cached_win_label, "Firefox");
        assert_eq!(bar.cached_win_badge, "50%");

        // Tap left/title half -> ToggleWindowMenu
        let wr = bar.win_capsule_rect;
        let _ = bar.on_touch_down(0, wr.x + 16.0, 18.0, 1472.0);
        let act_menu = bar.on_touch_up(0, wr.x + 16.0, 18.0);
        assert!(matches!(
            act_menu,
            BarAction::ToggleWindowMenu {
                win_id: 42,
                is_floating: false,
                ..
            }
        ));

        // Tap right `[50%]` badge -> ALSO unified ToggleWindowMenu (whole capsule is one button)
        let _ = bar.on_touch_down(1, wr.x + wr.w - 14.0, 18.0, 1472.0);
        let act_right = bar.on_touch_up(1, wr.x + wr.w - 14.0, 18.0);
        assert!(matches!(
            act_right,
            BarAction::ToggleWindowMenu {
                win_id: 42,
                is_floating: false,
                ..
            }
        ));
    }

    #[test]
    fn topbar_hides_media_capsule_when_idle_and_morphs_osd_1_to_1() {
        let mut bar = StatusBar::new();
        let mut canvas = Canvas::new(2944, 72, 2.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin(Skin::GlassDark);
        let sys = SysSnapshot::default();
        let niri = NiriSnapshot::default();
        let prefs = ShellPrefs::default();

        bar.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs, 0);
        assert_eq!(bar.osd.capsule_rect.w, 0.0);
        assert!(!bar.hits.iter().any(|(_, h)| matches!(h, CenterHit::IslandPop)));

        bar.show_volume_osd(42, false);
        for _ in 0..40 {
            bar.step(1.0 / 120.0, false, &niri);
        }
        assert!(bar.osd_reveal.pos > 0.90);

        bar.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs, 0);
        assert!(
            bar.osd.capsule_rect.w >= 250.0,
            "expanded OSD capsule width should be >= 250px, got {}",
            bar.osd.capsule_rect.w
        );

        let mid_y = bar.osd.capsule_rect.y + bar.osd.capsule_rect.h * 0.5;
        let act_down = bar.on_touch_down(0, bar.osd.capsule_rect.x + 20.0, mid_y, 1472.0);
        assert!(matches!(
            act_down,
            BarAction::ScrubOsd {
                is_brightness: false,
                ..
            }
        ));

        let target_x = bar.osd.track_rect.x + bar.osd.track_rect.w * 0.80;
        let act_move = bar.on_touch_motion(0, target_x, mid_y);
        match act_move {
            BarAction::ScrubOsd { is_brightness, pct } => {
                assert!(!is_brightness);
                assert!((78..=82).contains(&pct), "expected ~80%, got {pct}%");
            }
            other => panic!("expected ScrubOsd, got {other:?}"),
        }
        let _ = bar.on_touch_up(0, target_x, mid_y);
    }

    #[test]
    fn topbar_center_third_blocks_console_pull_even_without_media() {
        let mut bar = StatusBar::new();
        let mut canvas = Canvas::new(2944, 72, 2.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin(Skin::GlassDark);
        let sys = SysSnapshot::default();
        let niri = NiriSnapshot::default();
        let prefs = ShellPrefs::default();

        bar.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs, 0);

        for mid_x in [500.0_f32, 650.0, 736.0, 860.0, 960.0] {
            assert_eq!(bar.on_touch_down(0, mid_x, 10.0, 1472.0), BarAction::None);
            assert_eq!(bar.on_touch_motion(0, mid_x, 80.0), BarAction::None);
            assert_eq!(bar.on_touch_up(0, mid_x, 80.0), BarAction::None);
        }

        // Left wing pulls Left Console
        assert_eq!(bar.on_touch_down(0, 220.0, 10.0, 1472.0), BarAction::None);
        assert!(matches!(
            bar.on_touch_motion(0, 220.0, 60.0),
            BarAction::DragConsole {
                wing: PullWing::Left,
                ..
            }
        ));
        let _ = bar.on_touch_up(0, 220.0, 60.0);

        // Right wing pulls Right Console
        assert_eq!(bar.on_touch_down(0, 1260.0, 10.0, 1472.0), BarAction::None);
        assert!(matches!(
            bar.on_touch_motion(0, 1260.0, 60.0),
            BarAction::DragConsole {
                wing: PullWing::Right,
                ..
            }
        ));
        let _ = bar.on_touch_up(0, 1260.0, 60.0);
    }

    #[test]
    fn battery_power_formats_charging_discharging_and_bypass_zero_cleanly() {
        let mut sys = SysSnapshot::default();
        sys.usb_online = false;
        sys.bat_charging = false;
        sys.bat_watts = 3.4;
        assert_eq!(format_battery_power(&sys), "-3.4W");

        sys.usb_online = true;
        sys.bat_charging = true;
        sys.bat_watts = 22.5;
        assert_eq!(format_battery_power(&sys), "+22.5W");

        sys.usb_online = true;
        sys.charge_limit = 90;
        sys.bat_charging = false;
        sys.bat_watts = 0.0;
        assert_eq!(format_battery_power(&sys), "0.0W");
    }

    #[test]
    fn topbar_renders_translucent_wallpaper_liquid_glass_without_compositor_blur_rects() {
        let mut bar = StatusBar::new();
        bar.glass_reveal.snap(1.0);
        let mut canvas = Canvas::new(2944, 72, 2.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        for skin in [Skin::GlassDark, Skin::GlassLight] {
            let pal = Palette::for_skin(skin);
            bar.render(
                &mut canvas,
                &icons,
                &mut text,
                &pal,
                &SysSnapshot::default(),
                &NiriSnapshot::default(),
                &ShellPrefs::default(),
                0,
            );
            assert!(
                canvas.blur_rects.is_empty(),
                "TopBar uses pre-blurred wallpaper Liquid Glass (zero compositor blur_rects)"
            );
            let first = canvas.instances.first().expect("must emit Liquid Glass strip");
            assert!(
                (first.params[0] - tb520fu_ui::canvas::MODE_FAKE_GLASS).abs() < 1e-4,
                "expected MODE_FAKE_GLASS, got {}",
                first.params[0]
            );
            assert!(
                first.color0[3] < 0.50,
                "TopBar Liquid Glass tint must stay translucent (<0.50), got {}",
                first.color0[3]
            );
        }
    }

    #[test]
    fn topbar_short_media_title_hugs_text_without_trailing_gap() {
        let mut bar = StatusBar::new();
        let mut canvas = Canvas::new(2944, 72, 2.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin(Skin::GlassLight);
        let mut sys = SysSnapshot::default();
        sys.media_playing = true;
        sys.media_title = "泡沫".into();
        sys.time_hm = "02:18".into();
        bar.sync_media(&sys);
        bar.media_reveal.snap(1.0);

        bar.render(
            &mut canvas,
            &icons,
            &mut text,
            &pal,
            &sys,
            &NiriSnapshot::default(),
            &ShellPrefs::default(),
            0,
        );

        let cap = bar.osd.capsule_rect;
        assert!(
            cap.w >= 48.0 && cap.w < 78.0,
            "expected short 2-char CJK title to hug text tightly (<78px), got {}",
            cap.w
        );
    }

    #[test]
    fn topbar_long_cjk_media_title_never_overflows_220px_capsule() {
        let mut bar = StatusBar::new();
        let mut canvas = Canvas::new(2944, 72, 2.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin(Skin::GlassLight);
        let mut sys = SysSnapshot::default();
        sys.media_playing = true;
        sys.media_title = "【柳柳】小蛋糕制作教程大公开_哔哩哔哩_bilibili_超长中文标题测试".into();
        sys.time_hm = "07:40".into();
        bar.sync_media(&sys);
        bar.media_reveal.snap(1.0);

        bar.render(
            &mut canvas,
            &icons,
            &mut text,
            &pal,
            &sys,
            &NiriSnapshot::default(),
            &ShellPrefs::default(),
            0,
        );

        let cap = bar.osd.capsule_rect;
        assert!(
            (190.0..=220.0).contains(&cap.w),
            "expected capsule width within 190..=220px, got {}",
            cap.w
        );
        let cap_min_phys = (cap.x * canvas.scale).floor();
        let cap_max_phys = ((cap.x + cap.w) * canvas.scale).ceil();
        for inst in &canvas.instances {
            let mode = inst.params[0];
            if (mode - tb520fu_ui::canvas::MODE_R8_ATLAS).abs() < 1e-3 {
                let gx = inst.rect[0];
                let gw = inst.rect[2];
                // Every glyph that starts inside the media capsule must end strictly inside it!
                if gx >= cap_min_phys && gx < cap_max_phys + 80.0 {
                    assert!(
                        gx + gw <= cap_max_phys,
                        "glyph [{gx}..{}] overflowed capsule right edge {cap_max_phys}",
                        gx + gw
                    );
                }
            }
        }

        // Closing media transitions smoothly via spring instead of snapping to 0 in 1 frame!
        let idle_sys = SysSnapshot::default();
        bar.sync_media(&idle_sys);
        for _ in 0..8 {
            bar.step(1.0 / 120.0, false, &NiriSnapshot::default());
        }
        bar.render(
            &mut canvas,
            &icons,
            &mut text,
            &pal,
            &idle_sys,
            &NiriSnapshot::default(),
            &ShellPrefs::default(),
            0,
        );
        assert!(
            bar.osd.capsule_rect.w > 60.0 && bar.osd.capsule_rect.w < cap.w - 4.0,
            "media capsule must smoothly shrink on close, got {} (initial {})",
            bar.osd.capsule_rect.w,
            cap.w
        );
        for _ in 0..100 {
            bar.step(1.0 / 120.0, false, &NiriSnapshot::default());
        }
        bar.render(
            &mut canvas,
            &icons,
            &mut text,
            &pal,
            &idle_sys,
            &NiriSnapshot::default(),
            &ShellPrefs::default(),
            0,
        );
        assert_eq!(bar.osd.capsule_rect.w, 0.0);
    }

    #[test]
    fn ime_badge_renders_and_taps_to_toggle_ime() {
        let mut bar = StatusBar::new();
        assert!(bar.set_ime_badge("拼".into()));
        assert!(!bar.set_ime_badge("拼".into()));

        let pal = Palette::for_skin(Skin::GlassLight);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let mut canvas = Canvas::new(1472 * 2, BAR_HEIGHT * 2, 2.0);
        bar.render(
            &mut canvas,
            &icons,
            &mut text,
            &pal,
            &SysSnapshot::default(),
            &NiriSnapshot::default(),
            &ShellPrefs::default(),
            0,
        );

        let ime_hit = bar
            .tray_hits
            .iter()
            .find(|(_, id)| id == IME_BADGE_ID)
            .map(|(r, _)| *r)
            .expect("IME badge hitbox should be registered");
        let (cx, cy) = ime_hit.center();
        assert_eq!(bar.on_touch_down(1, cx, cy, 1472.0), BarAction::None);
        assert_eq!(bar.on_touch_up(1, cx, cy), BarAction::ToggleIme);
    }

    #[test]
    fn recording_capsule_renders_and_taps_to_stop() {
        let mut bar = StatusBar::new();
        assert!(bar.set_recording_label(Some("00:12".into())));
        let pal = Palette::for_skin(Skin::GlassLight);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let mut canvas = Canvas::new(1472 * 2, BAR_HEIGHT * 2, 2.0);
        bar.render(
            &mut canvas,
            &icons,
            &mut text,
            &pal,
            &SysSnapshot::default(),
            &NiriSnapshot::default(),
            &ShellPrefs::default(),
            0,
        );
        let rec_hit = bar
            .tray_hits
            .iter()
            .find(|(_, id)| id == REC_CAPSULE_ID)
            .map(|(r, _)| *r)
            .expect("recording capsule hitbox should be registered");
        let (rx, ry) = rec_hit.center();
        assert_eq!(bar.on_touch_down(2, rx, ry, 1472.0), BarAction::None);
        assert_eq!(bar.on_touch_up(2, rx, ry), BarAction::StopRecording);
    }

    #[test]
    fn media_equalizer_offloads_to_30fps_subsurface_without_dirtying_bar() {
        let mut bar = StatusBar::new();
        bar.set_eq_subsurface_enabled(true);
        let niri = NiriSnapshot::default();
        let mut sys = SysSnapshot::default();
        sys.media_playing = true;
        sys.media_title = "Test Song".into();
        bar.sync_media(&sys);
        bar.media_reveal.snap(1.0);
        let pal = Palette::for_skin(Skin::GlassLight);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let mut canvas = Canvas::new(1472 * 2, BAR_HEIGHT * 2, 2.0);
        bar.render(
            &mut canvas,
            &icons,
            &mut text,
            &pal,
            &sys,
            &niri,
            &ShellPrefs::default(),
            0,
        );
        let slot = bar.eq_slot().expect("settled playing pill must export subsurface slot");

        let t0 = Instant::now();
        let mut bar_redraws = 0usize;
        let mut sub_redraws = 0usize;
        for i in 0..=120u64 {
            let now = t0 + Duration::from_micros(i * 8_333);
            if bar.step_at(1.0 / 120.0, true, &niri, now) {
                bar_redraws += 1;
            }
            if bar.step_eq_subsurface_at(true, now) {
                sub_redraws += 1;
            }
        }
        assert_eq!(bar_redraws, 0, "main Vulkan bar must not redraw while subsurface runs");
        assert!(
            (28..=34).contains(&sub_redraws),
            "subsurface equalizer must tick smoothly at ~30 FPS (got {sub_redraws}/s)"
        );

        let mut buf = vec![0u8; (MEDIA_EQ_SUB_W * 2 * MEDIA_EQ_SUB_H * 2 * 4) as usize];
        bar.render_eq_subsurface_bgra(slot, MEDIA_EQ_SUB_W * 2, MEDIA_EQ_SUB_H * 2, 2.0, &mut buf);
        assert!(
            buf.chunks_exact(4).any(|px| px[3] > 200),
            "subsurface CPU rasterizer must draw opaque equalizer bar pixels"
        );
    }

    #[test]
    fn media_equalizer_resets_timeout_when_stopped() {
        let mut bar = StatusBar::new();
        let niri = NiriSnapshot::default();
        let t0 = Instant::now();
        assert_eq!(bar.media_eq_timeout_ms(false, t0), None);
        bar.step_at(0.016, true, &niri, t0);
        assert_eq!(
            bar.media_eq_timeout_ms(true, t0 + Duration::from_millis(10)),
            Some(20)
        );
        assert!(!bar.step_at(0.016, false, &niri, t0 + Duration::from_millis(16)));
        assert_eq!(bar.media_eq_timeout_ms(false, t0 + Duration::from_millis(16)), None);
        assert_eq!(
            bar.media_eq_timeout_ms(true, t0 + Duration::from_millis(16)),
            Some(30)
        );
    }

    #[test]
    fn format_net_speed_covers_zero_kb_mb_boundaries() {
        assert_eq!(format_net_speed(0), "0K/s");
        assert_eq!(format_net_speed(1023), "0K/s");
        assert_eq!(format_net_speed(1024), "1K/s");
        assert_eq!(format_net_speed(1024 * 1024 - 1), "1023K/s");
        assert_eq!(format_net_speed(1024 * 1024), "1.0M/s");
        assert_eq!(format_net_speed(15 * 1024 * 1024 / 2), "7.5M/s");
    }

    #[test]
    fn osd_modes_brightness_clamps_min_1_pct_and_mic_toast_auto_expire() {
        let mut bar = StatusBar::new();
        bar.show_brightness_osd(0);
        assert_eq!(bar.osd.label, "1%");
        for _ in 0..40 {
            bar.step(1.0 / 120.0, false, &NiriSnapshot::default());
        }
        let mut canvas = Canvas::new(2944, 72, 2.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin(Skin::GlassDark);
        bar.render(&mut canvas, &icons, &mut text, &pal, &SysSnapshot::default(), &NiriSnapshot::default(), &ShellPrefs::default(), 0);
        assert_eq!(bar.scrub_osd_at(-500.0), BarAction::ScrubOsd { is_brightness: true, pct: 1 });

        bar.show_mic_osd(true);
        assert!(!bar.osd.has_slider && bar.osd.label == "麦克风已静音");
        bar.show_toast_osd("check", "已保存");
        assert!(!bar.osd.has_slider && bar.has_pending_osd_timeout());
        assert!(bar.step_at(1.0 / 120.0, false, &NiriSnapshot::default(), Instant::now() + Duration::from_secs(3)));
        assert_eq!(bar.osd_reveal.target, 0.0);
    }

    #[test]
    fn tray_collapse_chip_expands_and_dispatches_sni_tap() {
        let mut bar = StatusBar::new();
        bar.set_tray_icons(vec![
            ("org.fcitx.Fcitx5".into(), "Fcitx5".into(), None),
            ("/org/ayatana/NotificationItem/nm".into(), "Network".into(), None),
        ]);
        let prefs = ShellPrefs { tray_collapse: true, ..Default::default() };
        let mut canvas = Canvas::new(2944, 72, 2.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin(Skin::GlassLight);
        let sys = SysSnapshot::default();
        let niri = NiriSnapshot::default();

        bar.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs, 0);
        let (ex, ey) = bar.tray_hits.iter().find(|(_, id)| id == TRAY_EXPAND_ID).expect("expander").0.center();
        assert_eq!(bar.on_touch_down(0, ex, ey, 1472.0), BarAction::None);
        assert_eq!(bar.on_touch_up(0, ex, ey), BarAction::ToggleTrayExpand);

        bar.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs, 0);
        let (sx, sy) = bar.tray_hits.iter().find(|(_, id)| id == "org.fcitx.Fcitx5").expect("sni").0.center();
        assert_eq!(bar.on_touch_down(1, sx, sy, 1472.0), BarAction::None);
        assert_eq!(bar.on_touch_motion(1, sx + 40.0, sy), BarAction::None);
        assert_eq!(bar.on_touch_up(1, sx + 40.0, sy), BarAction::None);

        assert_eq!(bar.on_touch_down(2, sx, sy, 1472.0), BarAction::None);
        assert!(matches!(bar.on_touch_up(2, sx, sy), BarAction::TrayTap { ref id, .. } if id == "org.fcitx.Fcitx5"));
    }

    #[test]
    fn narrow_portrait_bar_gracefully_drops_overflow_readouts_without_crossing_center() {
        let mut bar = StatusBar::new();
        bar.set_ime_badge("EN".into());
        bar.set_recording_label(Some("12:34".into()));
        bar.set_tray_icons((0..6).map(|i| (format!("item{i}"), format!("App{i}"), None)).collect());
        let prefs = ShellPrefs {
            show_seconds: true,
            show_netspeed: true,
            show_power_w: true,
            show_battery_pct: true,
            dnd: true,
            keep_awake: true,
            tray_collapse: false,
            ..Default::default()
        };
        let mut sys = SysSnapshot::default();
        sys.time_hms = "23:59:59".into();
        sys.net_speed_bps = 12_500_000;
        sys.bat_watts = 18.4;
        sys.bt_on = true;
        sys.muted = true;
        sys.mic_muted = true;

        let mut canvas = Canvas::new(1120, 72, 2.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin(Skin::GlassDark);
        bar.render(&mut canvas, &icons, &mut text, &pal, &sys, &NiriSnapshot::default(), &prefs, 3);
        for (r, id) in &bar.tray_hits {
            if id == REC_CAPSULE_ID {
                assert!(r.x + r.w <= bar.center_span.0 + 6.0);
            } else {
                assert!(r.x >= bar.center_span.1);
            }
        }
    }

    #[test]
    fn render_eq_subsurface_bgra_handles_degenerate_inputs_and_small_buffers() {
        let bar = StatusBar::new();
        let slot = MediaEqSlot { x: 0, y: 0, sub_x: 1.5, base_y: 12.0, alpha: 1.0 };
        let mut tiny = [0u8; 8];
        bar.render_eq_subsurface_bgra(slot, 0, 28, 2.0, &mut tiny);
        bar.render_eq_subsurface_bgra(slot, 28, 28, 0.0, &mut tiny);
        bar.render_eq_subsurface_bgra(MediaEqSlot { alpha: 0.0, ..slot }, 28, 28, 2.0, &mut tiny);
        assert_eq!(tiny, [0u8; 8]);
        bar.render_eq_subsurface_bgra(slot, 28, 28, 2.0, &mut tiny);
    }

    #[test]
    fn touch_cancel_finishes_active_pull_and_arms_osd_expiry() {
        let mut bar = StatusBar::new();
        assert_eq!(bar.on_touch_down(0, 120.0, 10.0, 1472.0), BarAction::None);
        let _ = bar.on_touch_motion(0, 120.0, 48.0);
        assert!(matches!(bar.on_touch_cancel(), BarAction::FinishPull { wing: PullWing::Left, .. }));

        bar.show_volume_osd(50, false);
        bar.osd_reveal.snap(1.0);
        bar.osd.capsule_rect = RectF::new(600.0, 5.0, 268.0, 26.0);
        let _ = bar.on_touch_down(1, 650.0, 18.0, 1472.0);
        assert!(bar.osd.expires_at.is_none());
        assert_eq!(bar.on_touch_cancel(), BarAction::None);
        assert!(bar.osd.expires_at.is_some());
    }

}
