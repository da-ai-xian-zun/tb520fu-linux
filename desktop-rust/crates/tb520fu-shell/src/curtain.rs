// SPDX-License-Identifier: MIT
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::connectivity::ConnectionIcons;
use cosmic_text::Align;
use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::color::{Palette, Rgba};
use tb520fu_ui::haptics::{HapticEngine, HapticKind};
use tb520fu_ui::spring::Spring1D;
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::{FontWeight, TextEngine};
use tb520fu_ui::widgets::{
    draw_origin_pill_slider, ExpandableHeroCard, HitTable, InlineTextField, KineticScroll,
    ListRowItem, PopoverCard, QuickTileOrb, RowLeading, RowTrailing, SegmentedTabs, TileState,
    ToggleSwitch, UiScope, WidgetTextCache,
};

mod actions;
mod bluetooth;
mod connectivity;
mod gesture;
mod layout;
mod media;
mod notifications;
mod power;
mod preferences;
mod quick_tiles;
#[cfg(test)]
mod tests;
mod wifi;

use bluetooth::build_bt_drawer_items;
use connectivity::Drawer;
use gesture::ActiveGesture;
pub(crate) use notifications::notif_app_style;
use preferences::BackendIntent;
pub use quick_tiles::QuickToggleId;
use quick_tiles::{build_inactive_toggles, build_quick_toggles};
type Scope<'a> = UiScope<'a, CcHit>;

use crate::app_menu::{AppMenuColumn, AppMenuEvent};
use crate::niri_ipc::NiriSnapshot;
use crate::notifications::NotifItem;
use crate::statusbar::PullWing;
use crate::sys_state::{
    connect_wifi_ssid, connect_wifi_with_password, is_bt_discovering, media_cmd, set_autobright,
    set_brightness_pct, set_bt_discovery, set_bt_enabled, set_charge_limit, set_link_edge_locked,
    set_volume_pct, set_wifi_drawer_open, set_wifi_enabled, sync_display_ctm_and_hz,
    system_poweroff, system_reboot, system_reboot_android, toggle_bt_device_mac, toggle_mute,
    toggle_torch, trigger_wifi_scan, DesktopApp, ShellPrefs, SysSnapshot, WifiLinkState,
    WiredLinkState,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PortraitTab {
    #[default]
    ControlNotif,
    Apps,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CurtainEffect {
    None,
    OpenOskForSearch,
    OpenOskForWifiPassword,
    HideInlineOsk,
    ToggleOsk,
    OpenOskClipboard,
    StartScreenshotAnnot,
    ToggleScreenRecord,
    ToggleExtDisplay { enabled: bool },
    ToggleQuickNote,
    LockScreen,
    PrefsVisualChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CcHit {
    PortraitTab(PortraitTab),
    HeaderTileEditToggle,
    HeaderPowerToggle,
    TileEditSelectOrSwap(usize),
    TileEditRemove(QuickToggleId),
    TileEditAdd(QuickToggleId),
    TileEditReset,
    PowerReboot,
    PowerRebootAndroid,
    PowerShutdown,
    ConfirmAndroid,
    CancelAndroid,
    WifiToggle,
    WifiExpand,
    WifiRescan,
    WifiSelect {
        ssid: RowId,
        secured: bool,
        saved: bool,
        active: bool,
    },
    WifiPasswordInput,
    WifiClear,
    WifiSubmitPassword,
    BtToggle,
    BtExpand,
    BtRescan,
    BtDevice {
        mac: RowId,
        connected: bool,
        paired: bool,
    },
    MediaPrev,
    MediaPlayPause,
    MediaNext,
    QuickToggle(QuickToggleId),
    ClearAllNotifs,
    DismissNotif(u32),
}

// SSIDs contain up to 32 octets. Carry the actual displayed identity across
// redraws, even when a scan reorders rows between touch down and release.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct RowId {
    bytes: [u8; 32],
    len: u8,
}
impl RowId {
    fn new(name: &str) -> Option<Self> {
        let mut bytes = [0; 32];
        bytes
            .get_mut(..name.len())?
            .copy_from_slice(name.as_bytes());
        Some(Self {
            bytes,
            len: name.len() as u8,
        })
    }
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len as usize]).expect("copied UTF-8")
    }
}
pub struct Curtain {
    pub open: bool,
    pub wing: PullWing,
    pub portrait_tab: PortraitTab,
    pub progress: Spring1D,
    pub power_open: bool,
    pub power_spring: Spring1D,
    android_confirm_until: Option<Instant>,
    pub edit_tiles_open: bool,
    edit_selected_idx: Option<usize>,
    pub wifi_open: bool,
    pub bt_open: bool,
    pub wifi_spring: Spring1D,
    pub bt_spring: Spring1D,
    pub wifi_pw_ssid: Option<String>,
    pub wifi_pw_buf: String,
    pub wifi_pw_caret_rect: Option<(i32, i32, i32, i32)>,
    wifi_scan_until: Option<Instant>,
    reveal_password: bool,
    pub app_menu: AppMenuColumn,

    cc_scroll: KineticScroll,
    wifi_scroll: KineticScroll,
    bt_scroll: KineticScroll,
    notif_scroll: KineticScroll,

    cc_panel_rect: RectF,
    wifi_drawer_rect: RectF,
    bt_drawer_rect: RectF,
    media_card_rect: RectF,
    notif_panel_rect: RectF,
    app_panel_rect: RectF,
    vol_rect: RectF,
    bri_rect: RectF,
    last_screen_w: f32,
    last_screen_h: f32,
    active_slide_cache_key: u64,
    hits: HitTable<CcHit>,
    labels: WidgetTextCache,
    clock: Instant,
    gesture: ActiveGesture,
    pub scroll_pull_active: bool,
    scroll_pull_vy: f32,
    scroll_pull_last_at: Option<Instant>,
    pub touchpad_edge_pull_active: bool,
    pub swipe_3f_active: bool,
    swipe_3f_vy: f32,
    swipe_3f_last_at: Option<Instant>,
}

impl Curtain {
    pub fn new(apps: Vec<DesktopApp>) -> Self {
        let mut progress = Spring1D::normalized(0.0, 19.5, 1.0);
        progress.snap(0.0);
        let mut power_spring = Spring1D::normalized(0.0, 26.0, 1.0);
        power_spring.snap(0.0);
        let mut wifi_spring = Spring1D::normalized(0.0, 26.0, 1.0);
        wifi_spring.snap(0.0);
        let mut bt_spring = Spring1D::normalized(0.0, 26.0, 1.0);
        bt_spring.snap(0.0);

        Self {
            open: false,
            wing: PullWing::Right,
            portrait_tab: PortraitTab::ControlNotif,
            progress,
            power_open: false,
            power_spring,
            android_confirm_until: None,
            edit_tiles_open: false,
            edit_selected_idx: None,
            wifi_open: false,
            bt_open: false,
            wifi_spring,
            bt_spring,
            wifi_pw_ssid: None,
            wifi_pw_buf: String::new(),
            wifi_pw_caret_rect: None,
            wifi_scan_until: None,
            reveal_password: false,
            app_menu: AppMenuColumn::new(apps),
            cc_scroll: KineticScroll::new(0.0, 0.0, 1.0),
            wifi_scroll: KineticScroll::new(0.0, 0.0, 1.0),
            bt_scroll: KineticScroll::new(0.0, 0.0, 1.0),
            notif_scroll: KineticScroll::new(0.0, 0.0, 1.0),
            cc_panel_rect: RectF::default(),
            wifi_drawer_rect: RectF::default(),
            bt_drawer_rect: RectF::default(),
            media_card_rect: RectF::default(),
            notif_panel_rect: RectF::default(),
            app_panel_rect: RectF::default(),
            vol_rect: RectF::default(),
            bri_rect: RectF::default(),
            last_screen_w: 1472.0,
            last_screen_h: 920.0,
            active_slide_cache_key: 0,
            hits: HitTable::with_capacity(80),
            labels: WidgetTextCache::default(),
            clock: Instant::now(),
            gesture: ActiveGesture::None,
            scroll_pull_active: false,
            scroll_pull_vy: 0.0,
            scroll_pull_last_at: None,
            touchpad_edge_pull_active: false,
            swipe_3f_active: false,
            swipe_3f_vy: 0.0,
            swipe_3f_last_at: None,
        }
    }

    pub fn is_mapped(&self) -> bool {
        self.open || self.progress.pos > 0.004 || self.progress.is_animating()
    }

    /// Hot-refresh the app menu list (inotify `AppsChanged`); the bumped
    /// `apps_rev` invalidates the cached slide even mid-gesture.
    pub fn set_apps(&mut self, apps: Vec<DesktopApp>) {
        self.app_menu.set_apps(apps);
        self.active_slide_cache_key = 0;
    }

    fn scrolling(&self) -> bool {
        self.cc_scroll.is_animating()
            || self.wifi_scroll.is_animating()
            || self.bt_scroll.is_animating()
            || self.notif_scroll.is_animating()
    }

    fn stop_lists(&mut self) {
        self.cc_scroll.stop();
        self.wifi_scroll.stop();
        self.bt_scroll.stop();
        self.notif_scroll.stop();
    }

    fn clear_scroll_pull(&mut self) {
        self.scroll_pull_active = false;
        self.scroll_pull_vy = 0.0;
        self.scroll_pull_last_at = None;
    }

    pub fn is_animating(&self) -> bool {
        self.progress.is_animating()
            || self.power_spring.is_animating()
            || self.wifi_spring.is_animating()
            || self.bt_spring.is_animating()
            || self.scroll_pull_active
            || self.scrolling()
    }

    pub fn open_with_wing(&mut self, wing: PullWing) {
        crate::sys_state::request_gpu_boost(650);
        self.clear_scroll_pull();
        self.touchpad_edge_pull_active = false;
        self.swipe_3f_active = false;
        self.wing = wing;
        self.open = true;
        self.progress.set_target(1.0);
    }

    fn reset_transient_overlays(&mut self) {
        self.stop_lists();
        self.gesture = ActiveGesture::None;
        self.power_open = false;
        self.power_spring.set_target(0.0);
        self.android_confirm_until = None;
        self.edit_tiles_open = false;
        self.edit_selected_idx = None;
        self.wifi_pw_ssid = None;
        self.wifi_pw_buf.clear();
        if self.wifi_open {
            self.wifi_open = false;
            self.wifi_spring.set_target(0.0);
        }
        set_wifi_drawer_open(false);
        if self.bt_open {
            self.bt_open = false;
            self.bt_spring.set_target(0.0);
        }
        set_bt_discovery(false);
        self.app_menu.search_focused = false;
    }

    #[inline]
    fn sanitize_screen_h(&mut self, screen_h: f32) -> f32 {
        let sh = if screen_h.is_finite() {
            screen_h.max(400.0)
        } else if self.last_screen_h.is_finite() {
            self.last_screen_h.max(400.0)
        } else {
            920.0
        };
        self.last_screen_h = sh;
        sh
    }

    pub fn close(&mut self) {
        crate::sys_state::request_gpu_boost(650);
        self.clear_scroll_pull();
        self.touchpad_edge_pull_active = false;
        self.swipe_3f_active = false;
        self.open = false;
        self.reset_transient_overlays();
        self.progress.set_target(0.0);
    }

    pub fn submit_wifi_password(&mut self) -> bool {
        let Some(ssid) = self.wifi_pw_ssid.take() else {
            return false;
        };
        let pw = std::mem::take(&mut self.wifi_pw_buf);
        if pw.trim().is_empty() {
            return false;
        }
        connect_wifi_with_password(ssid, pw);
        true
    }

    /// Touchpad physical top-edge 2-finger pull-down (`ABS_MT_POSITION_Y <= 295`).
    pub fn on_touchpad_edge_pull(
        &mut self,
        wing: PullWing,
        frac: f32,
        velocity: f32,
        finished: bool,
        screen_h: f32,
    ) {
        let sh = self.sanitize_screen_h(screen_h);
        if !finished && !frac.is_finite() {
            return;
        }
        crate::sys_state::request_gpu_boost(650);
        self.clear_scroll_pull();
        if !finished {
            self.touchpad_edge_pull_active = true;
            self.wing = wing;
            self.open = true;
            self.progress.snap(frac.clamp(0.015, 1.0));
        } else {
            self.touchpad_edge_pull_active = false;
            let vel = if velocity.is_finite() { velocity } else { 0.0 };
            self.finish_pull(wing, vel, sh);
        }
    }

    /// Touchpad 3-finger swipe intercepted by Niri while Console is mapped.
    pub fn on_3f_swipe_begin(&mut self) {
        crate::sys_state::request_gpu_boost(650);
        self.swipe_3f_active = true;
        self.clear_scroll_pull();
        self.swipe_3f_vy = 0.0;
        self.swipe_3f_last_at = Some(Instant::now());
        self.app_menu.cancel_press();
    }

    pub fn on_3f_swipe_update(&mut self, uninverted_dy: f32, screen_h: f32) -> bool {
        if !uninverted_dy.is_finite() || (!self.swipe_3f_active && !self.is_mapped()) {
            return false;
        }
        crate::sys_state::request_gpu_boost(650);
        self.swipe_3f_active = true;
        let sh = self.sanitize_screen_h(screen_h);
        let now = Instant::now();
        let dt = self
            .swipe_3f_last_at
            .map(|t| {
                now.saturating_duration_since(t)
                    .as_secs_f32()
                    .clamp(0.001, 0.08)
            })
            .unwrap_or(0.008);
        self.swipe_3f_last_at = Some(now);
        let step_px = (uninverted_dy * 1.75).clamp(-sh * 2.0, sh * 2.0);
        self.swipe_3f_vy = self.swipe_3f_vy * 0.45 + (step_px / dt) * 0.55;
        let next_p = (self.progress.pos + step_px / sh).clamp(0.015, 1.0);
        self.open = true;
        self.progress.snap(next_p);
        true
    }

    pub fn on_3f_swipe_end(&mut self, screen_h: f32) -> bool {
        if !self.swipe_3f_active {
            return false;
        }
        self.swipe_3f_active = false;
        self.swipe_3f_last_at = None;
        let sh = self.sanitize_screen_h(screen_h);
        self.finish_pull(self.wing, self.swipe_3f_vy, sh);
        true
    }

    /// Touchpad 2-finger downward scroll starting on `tb520fu-bar` (`dy < 0` with `natural-scroll`).
    pub fn on_topbar_scroll(&mut self, x: f32, dy: f32, screen_w: f32, screen_h: f32) -> bool {
        if !x.is_finite()
            || !dy.is_finite()
            || self.touchpad_edge_pull_active
            || self.swipe_3f_active
        {
            return false;
        }
        if !self.scroll_pull_active && dy >= -0.4 {
            return false;
        }
        crate::sys_state::request_gpu_boost(650);
        let sh = self.sanitize_screen_h(screen_h);
        let sw = if screen_w.is_finite() && screen_w > 0.0 {
            screen_w
        } else {
            self.last_screen_w
        };
        if !self.scroll_pull_active {
            self.wing = if x < sw * 0.5 {
                PullWing::Left
            } else {
                PullWing::Right
            };
            self.scroll_pull_active = true;
            self.scroll_pull_vy = 0.0;
            self.open = true;
            if self.progress.pos < 0.015 {
                self.progress.snap(0.02);
            }
        }
        let now = Instant::now();
        let dt = self
            .scroll_pull_last_at
            .map(|t| {
                now.saturating_duration_since(t)
                    .as_secs_f32()
                    .clamp(0.001, 0.08)
            })
            .unwrap_or(0.008);
        self.scroll_pull_last_at = Some(now);
        let step_px = (-dy * 1.65).clamp(-sh * 2.0, sh * 2.0);
        self.scroll_pull_vy = self.scroll_pull_vy * 0.45 + (step_px / dt) * 0.55;
        let next_p = (self.progress.pos + step_px / sh).clamp(0.015, 1.0);
        self.progress.snap(next_p);
        true
    }

    pub fn on_scroll_stop(&mut self, screen_h: f32) -> bool {
        if !self.scroll_pull_active {
            return false;
        }
        let vy = self.scroll_pull_vy;
        self.clear_scroll_pull();
        let sh = self.sanitize_screen_h(screen_h);
        self.finish_pull(self.wing, vy, sh);
        true
    }

    /// Exact 1:1 fingertip pixel-locked pull-down tracking (`vis_h == finger_y`).
    pub fn drag_open(&mut self, wing: PullWing, finger_y: f32, screen_h: f32) {
        if !finger_y.is_finite() {
            return;
        }
        crate::sys_state::request_gpu_boost(650);
        self.wing = wing;
        self.open = true;
        let sh = self.sanitize_screen_h(screen_h);
        let p = (finger_y / sh).clamp(0.015, 1.0);
        self.progress.snap(p);
    }

    pub fn finish_pull(&mut self, wing: PullWing, vy: f32, screen_h: f32) {
        crate::sys_state::request_gpu_boost(650);
        self.wing = wing;
        let sh = self.sanitize_screen_h(screen_h);
        let vy = if vy.is_finite() { vy } else { 0.0 };
        if vy > 320.0 || (self.progress.pos > 0.32 && vy > -240.0) {
            self.open = true;
            self.progress.fling(1.0, (vy / sh).clamp(-2.5, 4.5));
        } else {
            self.open = false;
            self.reset_transient_overlays();
            self.progress.fling(0.0, (vy / sh).clamp(-4.5, 1.5));
        }
    }

    pub fn on_touch_cancel(&mut self) {
        self.stop_lists();
        self.app_menu.cancel_press();
        let had_pull = self.scroll_pull_active
            || self.touchpad_edge_pull_active
            || self.swipe_3f_active;
        self.clear_scroll_pull();
        self.touchpad_edge_pull_active = false;
        self.swipe_3f_active = false;
        let g = std::mem::replace(&mut self.gesture, ActiveGesture::None);
        if had_pull || matches!(g, ActiveGesture::ScrimOrSwipeUp { .. }) {
            if self.progress.pos < 0.65 {
                self.close();
            } else {
                self.open = true;
                self.progress.set_target(1.0);
            }
        }
    }

    /// Returns `(needs_redraw, should_unmap, long_press_launched)`.
    pub fn tick(&mut self, dt: f32, niri: &NiriSnapshot) -> (bool, bool, bool) {
        let dt = if dt.is_finite() && dt > 0.0 {
            dt.min(0.1)
        } else {
            0.0
        };
        let mut rd = false;
        for list in [
            &mut self.cc_scroll,
            &mut self.wifi_scroll,
            &mut self.bt_scroll,
            &mut self.notif_scroll,
        ] {
            rd |= list.step(dt);
        }
        if self.scroll_pull_active
            && self
                .scroll_pull_last_at
                .is_some_and(|t| t.elapsed() >= std::time::Duration::from_millis(240))
        {
            let sh = self.last_screen_h;
            let _ = self.on_scroll_stop(sh);
            rd = true;
        }
        if self.progress.step(dt) {
            rd = true;
        }
        if self.power_spring.step(dt) {
            rd = true;
        }
        if self.wifi_spring.step(dt) {
            rd = true;
        }
        if self.bt_spring.step(dt) {
            rd = true;
        }
        if self.wifi_scan_until.is_some_and(|t| Instant::now() >= t) {
            self.wifi_scan_until = None;
            rd = true;
        }
        if self
            .android_confirm_until
            .is_some_and(|t| Instant::now() >= t)
        {
            self.android_confirm_until = None;
            rd = true;
        }
        let lp = self.app_menu.tick_long_press(niri);
        if lp {
            self.close();
            rd = true;
        }
        if !self.open && self.progress.pos <= 0.0025 {
            self.progress.snap(0.0);
            self.active_slide_cache_key = 0;
        }
        let unmap = !self.open && !self.progress.is_animating() && self.progress.pos <= 0.005;
        (rd, unmap, lp)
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
        notifs: &[NotifItem],
        osk_bottom_inset: f32,
    ) {
        self.hits.clear();
        self.wifi_pw_caret_rect = None;
        self.vol_rect = RectF::default();
        self.bri_rect = RectF::default();
        self.wifi_drawer_rect = RectF::default();
        self.bt_drawer_rect = RectF::default();
        canvas.clear(Rgba::TRANSPARENT);

        let p = self.progress.pos.clamp(0.0, 1.0);
        if p <= 0.002 {
            self.active_slide_cache_key = 0;
            return;
        }

        let sw = canvas.logical_width();
        let sh = canvas.logical_height();
        self.last_screen_w = sw.max(1.0);
        self.last_screen_h = sh.max(1.0);

        let can_use_slide_cache = p < 0.998
            && !canvas.own_backdrop
            && !self.scrolling()
            && osk_bottom_inset < 1.0
            && !self.power_spring.is_animating()
            && !self.wifi_spring.is_animating()
            && !self.bt_spring.is_animating();

        if can_use_slide_cache {
            let cache_key = if self.active_slide_cache_key != 0
                && canvas.has_cached_snapshot(self.active_slide_cache_key)
            {
                self.active_slide_cache_key
            } else {
                let k = self.compute_slide_cache_key(sw, sh, sys, niri, prefs, notifs);
                if !canvas.has_cached_snapshot(k) {
                    self.render_sheet_contents(
                        canvas, icons, text, pal, sys, niri, prefs, notifs, sw, sh, 1.0, 0.0,
                    );
                    let _ = canvas.store_cached_snapshot(k);
                    self.hits.clear();
                    canvas.clear(Rgba::TRANSPARENT);
                }
                self.active_slide_cache_key = k;
                k
            };
            let _ = cache_key;
            let vis_h = (p * sh).clamp(2.0, sh);
            canvas.draw_cached_snapshot(
                RectF::new(0.0, 0.0, sw, vis_h),
                [0.0, 1.0 - p, 1.0, 1.0],
                1.0,
            );
            if pal.glass {
                canvas.push_blur_rect(RectF::new(0.0, 0.0, sw, vis_h), [0.0; 4]);
            }
            return;
        }

        self.active_slide_cache_key = 0;
        self.render_sheet_contents(
            canvas,
            icons,
            text,
            pal,
            sys,
            niri,
            prefs,
            notifs,
            sw,
            sh,
            p,
            osk_bottom_inset,
        );
    }
}
