// SPDX-License-Identifier: MIT
//! Two-stage Wayland `ext-session-lock-v1` Fail-Closed Lockscreen & `greetd` Greeter.
//!
//! Security & V2 Clean-Room Architecture:
//! - Zero Bluetooth/USB passwordless bypass (`tb520fu-nearunlock` completely removed, `V2`).
//! - Zero Standby bloat (`StandbyCompanion` / photo slideshow removed).
//! - Narrow `LockAuthenticator` trait decoupling Stage 1 Glance / Stage 2 Auth UI from upstream
//!   Linux-PAM `/usr/bin/unix_chkpwd` & `greetd` IPC (`zero unsafe libpam.so.0 FFI`, `V2`).
//! - Multi-output safe: `render_output(..., is_primary)` only populates `self.hits`
//!   and resizes `osk` on the primary output (`DSI-1`), rendering a non-clobbering locked backdrop
//!   on secondary external DisplayPort outputs.
//! - Strict password scrubbing: `clear_password_zeroize()` / `exit_lock_zeroized()` +
//!   `Drop` volatile-zeroize `pw_buf` on every unlock, cancel, `SessionLockFinished`, and error path.

use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use cosmic_text::Align;
use tb520fu_osk::render::OskRenderer;
use tb520fu_osk::state::{OskState, OutgoingAction};
use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::color::{Palette, Rgba, Skin};
use tb520fu_ui::haptics::{HapticEngine, HapticKind};
use tb520fu_ui::spring::Spring1D;
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::{FontWeight, TextEngine};

use crate::curtain::notif_app_style;
use crate::niri_ipc::{power_off_monitors, power_on_monitors};
use crate::notifications::NotifItem;
use crate::pam_greetd::{current_username, greetd_login, verify_pam_password, zeroize_bytes};
use crate::sys_state::{media_cmd, SysSnapshot};

const UNPLUGGED_BLANK_SECS: u64 = 60;

#[derive(Debug, Clone)]
pub enum AuthMode {
    SessionLock {
        username: String,
    },
    Greeter {
        username: String,
        session_cmd: Vec<String>,
    },
}

/// Narrow authentication backend trait decoupling lockscreen UI from PAM / `greetd`.
pub trait LockAuthenticator: Send + Sync + 'static {
    fn authenticate(&self, mode: &AuthMode, password: &str) -> Result<(), String>;
}

/// Default upstream authenticator (`unix_chkpwd` for session lock, `greetd` IPC for greeter).
pub struct SystemLockAuthenticator;

impl LockAuthenticator for SystemLockAuthenticator {
    fn authenticate(&self, mode: &AuthMode, password: &str) -> Result<(), String> {
        match mode {
            AuthMode::SessionLock { username } => verify_pam_password(username, password),
            AuthMode::Greeter {
                username,
                session_cmd,
            } => greetd_login(username, password, session_cmd),
        }
    }
}

#[derive(Debug, Clone)]
enum LockHit {
    OpenAuth,
    DismissAuth,
    Submit,
    ToggleShowPw,
    ToggleTouchOsk,
    MediaCmd(&'static str),
}

#[derive(Debug, Clone, Copy)]
struct LockGesture {
    slot: i32,
    x0: f32,
    y0: f32,
    last_y: f32,
    last_t: Instant,
    vy: f32,
    start_auth: f32,
    swiping_auth: bool,
}

pub struct Lockscreen {
    pub locked: bool,
    pub mode: AuthMode,
    pub pw_buf: String,
    pub show_pw: bool,
    pub touch_osk_open: bool,
    pub kbd_caps: bool,
    pub phys_shift_l: bool,
    pub phys_shift_r: bool,
    pub verifying: bool,
    pub fail_streak: u32,
    pub cooldown_until: Option<Instant>,
    pub error_msg: Option<(String, Instant)>,

    /// `0.0` = Stage 1 Glance Lockscreen; `1.0` = Stage 2 Blurred Liquid Glass Password Entry.
    pub auth_reveal: Spring1D,
    /// Damped horizontal shake offset (`px`) when password verification fails.
    pub error_shake: Spring1D,

    osk_active_slot: Option<i32>,
    gesture: Option<LockGesture>,
    scroll_auth_active: bool,
    scroll_vy: f32,
    scroll_last_at: Option<Instant>,
    pressed_hit: Option<usize>,
    hits: Vec<(RectF, LockHit)>,
    auth_rx: Option<mpsc::Receiver<Result<(), String>>>,
    auth_backend: Arc<dyn LockAuthenticator>,
    wakeup_fd: Option<i32>,
    last_activity: Instant,
    dpms_blanked_by_idle: bool,
    prev_panel_on: bool,
    last_screen_size: (u32, u32),
}

#[inline]
fn read_panel_dpms_on() -> bool {
    tb520fu_sys::daemon::read_dsi_panel_dpms_on().unwrap_or(true)
}

#[inline]
fn zeroize_string(s: &mut String) {
    unsafe {
        let v = s.as_mut_vec();
        let ptr = v.as_mut_ptr();
        let cap = v.capacity();
        for i in 0..cap {
            std::ptr::write_volatile(ptr.add(i), 0);
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        v.set_len(0);
    }
}

/// Drop guard that scrubs a password copy on every exit path (including panic/unwind).
struct ZeroizingString(String);

impl Drop for ZeroizingString {
    fn drop(&mut self) {
        zeroize_string(&mut self.0);
    }
}

#[cfg(test)]
static TEST_FORCE_AUTH_SPAWN_FAILURE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[inline]
fn pop_char_zeroized(s: &mut String) -> bool {
    let Some((idx, _)) = s.char_indices().next_back() else {
        return false;
    };
    unsafe {
        let v = s.as_mut_vec();
        zeroize_bytes(&mut v[idx..]);
        v.set_len(idx);
    }
    true
}

impl Drop for Lockscreen {
    fn drop(&mut self) {
        zeroize_string(&mut self.pw_buf);
    }
}

impl Default for Lockscreen {
    fn default() -> Self {
        Self::new_session_lock(None)
    }
}

impl Lockscreen {
    pub fn new_session_lock(wakeup_fd: Option<i32>) -> Self {
        Self::with_mode_and_auth(
            AuthMode::SessionLock {
                username: current_username(),
            },
            wakeup_fd,
            Arc::new(SystemLockAuthenticator),
        )
    }

    pub fn new_greeter(username: String, session_cmd: Vec<String>, wakeup_fd: Option<i32>) -> Self {
        let mut s = Self::with_mode_and_auth(
            AuthMode::Greeter {
                username,
                session_cmd,
            },
            wakeup_fd,
            Arc::new(SystemLockAuthenticator),
        );
        s.locked = true;
        s
    }

    pub fn with_mode_and_auth(
        mode: AuthMode,
        wakeup_fd: Option<i32>,
        auth_backend: Arc<dyn LockAuthenticator>,
    ) -> Self {
        let mut auth_reveal = Spring1D::normalized(0.0, 24.0, 0.96);
        auth_reveal.snap(0.0);
        let mut error_shake = Spring1D::with_params(0.0, 44.0, 0.34);
        error_shake.snap(0.0);

        Self {
            locked: false,
            mode,
            pw_buf: String::with_capacity(128),
            show_pw: false,
            touch_osk_open: false,
            kbd_caps: tb520fu_sys::pogo_kb::read_caps_led().unwrap_or(false),
            phys_shift_l: false,
            phys_shift_r: false,
            verifying: false,
            fail_streak: 0,
            cooldown_until: None,
            error_msg: None,
            auth_reveal,
            error_shake,
            osk_active_slot: None,
            gesture: None,
            scroll_auth_active: false,
            scroll_vy: 0.0,
            scroll_last_at: None,
            pressed_hit: None,
            hits: Vec::new(),
            auth_rx: None,
            auth_backend,
            wakeup_fd,
            last_activity: Instant::now(),
            dpms_blanked_by_idle: false,
            prev_panel_on: read_panel_dpms_on(),
            last_screen_size: (1472, 920),
        }
    }

    /// Explicitly scrub `pw_buf` and in-flight verification state.
    pub fn clear_password_zeroize(&mut self) {
        zeroize_string(&mut self.pw_buf);
        self.show_pw = false;
        self.verifying = false;
        self.auth_rx = None;
        self.error_msg = None;
    }

    /// Complete lock teardown on `UnlockRequested` / `SessionLockFinished`.
    pub fn exit_lock_zeroized(&mut self, osk: &mut OskState) {
        self.clear_password_zeroize();
        self.locked = false;
        self.touch_osk_open = false;
        self.hits.clear();
        self.gesture = None;
        self.pressed_hit = None;
        osk.hide(false);
    }

    pub fn username(&self) -> &str {
        match &self.mode {
            AuthMode::SessionLock { username } | AuthMode::Greeter { username, .. } => username,
        }
    }

    pub fn is_greeter(&self) -> bool {
        matches!(self.mode, AuthMode::Greeter { .. })
    }

    pub fn primary_screen_size(&self) -> (u32, u32) {
        self.last_screen_size
    }

    fn wake_monitors_if_blanked(&mut self) {
        if self.dpms_blanked_by_idle || !read_panel_dpms_on() {
            self.dpms_blanked_by_idle = false;
            self.prev_panel_on = true;
            power_on_monitors();
        }
    }

    pub fn on_system_resumed(&mut self) {
        let on = read_panel_dpms_on();
        self.prev_panel_on = on;
        self.dpms_blanked_by_idle = !on;
        self.last_activity = Instant::now();
    }

    pub fn open_auth_stage(&mut self, osk: &mut OskState, with_touch_osk: bool) {
        crate::sys_state::request_gpu_boost(550);
        self.wake_monitors_if_blanked();
        self.last_activity = Instant::now();
        self.auth_reveal.set_target(1.0);
        self.touch_osk_open = with_touch_osk;
        let enter_lbl = if self.is_greeter() { "登录" } else { "解锁" };
        osk.configure_password_mode(enter_lbl);
        if with_touch_osk {
            osk.show(true);
        } else {
            osk.hide(false);
        }
    }

    pub fn close_auth_stage(&mut self, osk: &mut OskState) {
        crate::sys_state::request_gpu_boost(450);
        self.last_activity = Instant::now();
        self.auth_reveal.set_target(0.0);
        self.touch_osk_open = false;
        osk.hide(false);
        self.error_msg = None;
    }

    pub fn enter_lock(&mut self, osk: &mut OskState) {
        self.locked = true;
        self.clear_password_zeroize();
        self.kbd_caps = tb520fu_sys::pogo_kb::read_caps_led().unwrap_or(false);
        self.phys_shift_l = false;
        self.phys_shift_r = false;
        self.last_activity = Instant::now();
        self.dpms_blanked_by_idle = false;
        self.prev_panel_on = read_panel_dpms_on();
        self.touch_osk_open = false;
        let enter_lbl = if self.is_greeter() { "登录" } else { "解锁" };
        osk.configure_password_mode(enter_lbl);
        osk.hide(false);
        osk.slide_y.snap(osk.metrics.kb_h + 40.0);
        self.auth_reveal.snap(0.0);
        self.error_shake.snap(0.0);
        self.scroll_auth_active = false;
        self.scroll_vy = 0.0;
        self.scroll_last_at = None;
    }

    pub fn is_animating(&self, osk: &OskState) -> bool {
        self.auth_reveal.is_animating()
            || self.error_shake.is_animating()
            || osk.is_animating()
            || self.scroll_auth_active
    }

    fn drain_osk_outbox(&mut self, osk: &mut OskState) -> bool {
        if osk.outbox.is_empty() {
            return false;
        }
        let actions: Vec<OutgoingAction> = osk.outbox.drain(..).collect();
        let mut changed = false;
        for act in actions {
            match act {
                OutgoingAction::DirectText(s) => {
                    if !self.verifying {
                        self.error_msg = None;
                        for ch in s.chars() {
                            if self.pw_buf.len() < 128 && !ch.is_control() {
                                self.pw_buf.push(ch);
                                changed = true;
                            }
                        }
                    }
                }
                OutgoingAction::DirectBackspace => {
                    if !self.verifying && pop_char_zeroized(&mut self.pw_buf) {
                        self.error_msg = None;
                        changed = true;
                    }
                }
                OutgoingAction::DirectClearAll => {
                    if !self.verifying && !self.pw_buf.is_empty() {
                        zeroize_string(&mut self.pw_buf);
                        self.error_msg = None;
                        changed = true;
                    }
                }
                OutgoingAction::DirectEnter => {
                    if !self.pw_buf.is_empty() {
                        self.submit_password();
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        if !osk.shown && self.touch_osk_open {
            self.touch_osk_open = false;
            changed = true;
        }
        changed
    }

    /// Periodic tick: returns `(needs_redraw, auth_succeeded)`.
    pub fn tick(&mut self, osk: &mut OskState, dt: f32, sys: &SysSnapshot) -> (bool, bool) {
        if !self.locked {
            return (false, false);
        }
        let mut redraw = false;

        // 1. Poll async PAM / greetd verification result
        let auth_poll = self.auth_rx.as_ref().map(|rx| rx.try_recv());
        match auth_poll {
            Some(Ok(res)) => {
                self.verifying = false;
                self.auth_rx = None;
                match res {
                    Ok(()) => {
                        self.clear_password_zeroize();
                        self.fail_streak = 0;
                        self.cooldown_until = None;
                        osk.hide(false);
                        return (true, true);
                    }
                    Err(_msg) => {
                        zeroize_string(&mut self.pw_buf);
                        self.fail_streak = self.fail_streak.saturating_add(1);
                        let msg = if self.fail_streak >= 5 {
                            let shift = (self.fail_streak - 5).min(3);
                            let secs = (3u64 << shift).min(30);
                            self.cooldown_until = Some(Instant::now() + Duration::from_secs(secs));
                            format!("尝试过多，请 {secs} 秒后再试")
                        } else {
                            "密码不正确，请重试".into()
                        };
                        self.error_msg = Some((
                            msg,
                            Instant::now() + Duration::from_millis(2400),
                        ));
                        self.error_shake.pos = 18.0;
                        self.error_shake.vel = 220.0;
                        self.error_shake.set_target(0.0);
                        HapticEngine::global().pulse_norm(HapticKind::Heavy, 0.5);
                        self.last_activity = Instant::now();
                        redraw = true;
                    }
                }
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.reset_auth_after_failure("认证异常中断，请重试");
                redraw = true;
            }
            Some(Err(mpsc::TryRecvError::Empty)) | None => {}
        }

        // 2. Clear expired error banner
        if self
            .error_msg
            .as_ref()
            .is_some_and(|(_, exp)| Instant::now() >= *exp)
        {
            self.error_msg = None;
            redraw = true;
        }

        // 2b. Auto-settle discrete scroll gestures if no `AxisStop` arrives within 160ms
        if self.scroll_auth_active
            && self
                .scroll_last_at
                .is_some_and(|t| t.elapsed() >= Duration::from_millis(160))
            && self.on_scroll_stop(osk)
        {
            redraw = true;
        }

        // 3. Step smooth springs + embedded OSK
        if !self.scroll_auth_active && self.auth_reveal.step(dt) {
            redraw = true;
        }
        if self.error_shake.step(dt) {
            redraw = true;
        }
        let (osk_rd, _) = osk.tick(dt);
        if osk_rd {
            redraw = true;
        }
        if self.drain_osk_outbox(osk) {
            redraw = true;
        }

        // 4. Unplugged DPMS Off after 60s idle on battery
        let panel_on = read_panel_dpms_on();
        if panel_on && !self.prev_panel_on {
            self.dpms_blanked_by_idle = false;
            self.last_activity = Instant::now();
        } else if !panel_on {
            self.dpms_blanked_by_idle = true;
        }
        self.prev_panel_on = panel_on;

        let plugged = sys.usb_online || sys.bat_charging;
        if !self.verifying
            && self.gesture.is_none()
            && !plugged
            && !self.is_greeter()
            && panel_on
            && !self.dpms_blanked_by_idle
            && self.last_activity.elapsed() >= Duration::from_secs(UNPLUGGED_BLANK_SECS)
        {
            self.dpms_blanked_by_idle = true;
            self.prev_panel_on = false;
            power_off_monitors();
        }

        (redraw, false)
    }

    fn reset_auth_after_failure(&mut self, msg: &str) {
        self.verifying = false;
        self.auth_rx = None;
        zeroize_string(&mut self.pw_buf);
        self.error_msg = Some((
            msg.to_string(),
            Instant::now() + Duration::from_millis(2400),
        ));
        self.error_shake.pos = 18.0;
        self.error_shake.vel = 220.0;
        self.error_shake.set_target(0.0);
        self.last_activity = Instant::now();
    }

    fn submit_password(&mut self) {
        if self.verifying || self.pw_buf.is_empty() {
            return;
        }
        if let Some(until) = self.cooldown_until {
            let now = Instant::now();
            if now < until {
                let rem = (until - now).as_secs().max(1);
                self.error_msg = Some((format!("请等待 {rem} 秒后再试"), until));
                return;
            }
            self.cooldown_until = None;
        }
        let pw = ZeroizingString(self.pw_buf.clone());
        let mode = self.mode.clone();
        let backend = self.auth_backend.clone();
        let wakeup_fd = self.wakeup_fd;
        let (tx, rx) = mpsc::channel();
        self.verifying = true;
        self.error_msg = None;
        self.auth_rx = Some(rx);

        let worker = move || {
            let res = backend.authenticate(&mode, &pw.0);
            drop(pw);
            let _ = tx.send(res);
            if let Some(fd) = wakeup_fd {
                let one: u64 = 1;
                unsafe {
                    let _ = libc::write(fd, &one as *const u64 as *const libc::c_void, 8);
                }
            }
        };
        #[cfg(test)]
        let spawn_res =
            if TEST_FORCE_AUTH_SPAWN_FAILURE.swap(false, std::sync::atomic::Ordering::SeqCst) {
                drop(worker);
                Err(std::io::Error::other("injected auth worker spawn failure"))
            } else {
                std::thread::Builder::new()
                    .name("tb520fu-pam-auth".into())
                    .spawn(worker)
            };
        #[cfg(not(test))]
        let spawn_res = std::thread::Builder::new()
            .name("tb520fu-pam-auth".into())
            .spawn(worker);
        if spawn_res.is_err() {
            self.reset_auth_after_failure("认证服务启动失败，请重试");
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        pal: &Palette,
        sys: &SysSnapshot,
        notifs: &[NotifItem],
        osk: &mut OskState,
        osk_ren: &mut OskRenderer,
        osk_sub_canvas: &mut Canvas,
    ) {
        self.render_output(
            canvas,
            icons,
            text,
            pal,
            sys,
            notifs,
            osk,
            osk_ren,
            osk_sub_canvas,
            true,
        );
    }

    /// Multi-output safe renderer:
    /// - `is_primary == true` (`DSI-1`): updates `self.hits` and `osk` dimensions and renders
    ///   interactive Stage 1 Glance + Stage 2 Auth + embedded OSK.
    /// - `is_primary == false` (external DisplayPort outputs): renders a clean locked backdrop
    ///   without clearing/modifying `self.hits` or resizing `osk`.
    #[allow(clippy::too_many_arguments)]
    pub fn render_output(
        &mut self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        _pal: &Palette,
        sys: &SysSnapshot,
        notifs: &[NotifItem],
        osk: &mut OskState,
        osk_ren: &mut OskRenderer,
        osk_sub_canvas: &mut Canvas,
        is_primary: bool,
    ) {
        let sw = canvas.logical_width();
        let sh = canvas.logical_height();
        if !is_primary {
            self.render_secondary_locked_backdrop(canvas, icons, text, sys, sw, sh);
            return;
        }
        self.hits.clear();
        let sw_u = (sw.round() as u32).max(320);
        let sh_u = (sh.round() as u32).max(240);
        if self.last_screen_size != (sw_u, sh_u) {
            self.last_screen_size = (sw_u, sh_u);
            osk.set_screen_size(sw_u, sh_u);
        }
        self.render_lock_scene(
            canvas,
            icons,
            text,
            sys,
            notifs,
            sw,
            sh,
            osk,
            osk_ren,
            osk_sub_canvas,
        );
    }

    fn render_secondary_locked_backdrop(
        &self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        sys: &SysSnapshot,
        sw: f32,
        sh: f32,
    ) {
        canvas.clear(Rgba::rgb(10, 14, 22));
        canvas.draw_wallpaper_background(RectF::new(0.0, 0.0, sw, sh), 0.72);
        canvas.fill_rect(
            RectF::new(0.0, 0.0, sw, sh),
            Rgba::rgba_f(8, 12, 20, 0.56),
        );
        let clk_y = (sh * 0.34).clamp(72.0, 260.0);
        text.draw_in_rect(
            canvas,
            &sys.time_hm,
            RectF::new(0.0, clk_y, sw, 96.0),
            84.0,
            FontWeight::Bold,
            Rgba::WHITE.with_alpha(0.92),
            Align::Center,
        );
        text.draw_in_rect(
            canvas,
            &sys.date_long,
            RectF::new(0.0, clk_y + 98.0, sw, 26.0),
            17.5,
            FontWeight::Medium,
            Rgba::WHITE.with_alpha(0.75),
            Align::Center,
        );
        let badge = RectF::new((sw - 196.0) * 0.5, clk_y + 144.0, 196.0, 34.0);
        canvas.fill_round_rect(badge, 17.0, Rgba::rgba_f(255, 255, 255, 0.10));
        icons.draw(
            canvas,
            "lock",
            RectF::new(badge.x + 18.0, badge.y + 9.0, 16.0, 16.0),
            Rgba::WHITE.with_alpha(0.82),
            1.9,
        );
        text.draw_in_rect(
            canvas,
            "已锁定 · 请在主屏幕解锁",
            RectF::new(badge.x + 38.0, badge.y, badge.w - 48.0, badge.h),
            12.8,
            FontWeight::Medium,
            Rgba::WHITE.with_alpha(0.84),
            Align::Left,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_lock_scene(
        &mut self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        sys: &SysSnapshot,
        notifs: &[NotifItem],
        sw: f32,
        sh: f32,
        osk: &mut OskState,
        osk_ren: &mut OskRenderer,
        osk_sub_canvas: &mut Canvas,
    ) {
        let lock_pal =
            Palette::for_skin_and_accent(Skin::GlassDark, crate::sys_state::current_accent());
        let ar = self.auth_reveal.pos.clamp(0.0, 1.0);

        // 1. Crisp Full-Bleed Wallpaper + subtle legibility vignette
        canvas.clear(Rgba::rgb(12, 16, 24));
        canvas.draw_wallpaper_background(RectF::new(0.0, 0.0, sw, sh), 0.94);
        canvas.fill_v_gradient(
            RectF::new(0.0, 0.0, sw, 180.0),
            0.0,
            Rgba::rgba_f(8, 12, 20, 0.34),
            Rgba::TRANSPARENT,
        );
        canvas.fill_v_gradient(
            RectF::new(0.0, sh - 220.0, sw, 220.0),
            0.0,
            Rgba::TRANSPARENT,
            Rgba::rgba_f(8, 12, 20, 0.44),
        );

        // 2. Stage 2 Progressive Full-Screen Liquid Glass Blur (`ar > 0.0`)
        if ar > 0.005 {
            canvas.fill_glass_corners_styled(
                RectF::new(0.0, 0.0, sw, sh),
                [0.0; 4],
                &lock_pal,
                Rgba::rgba_f(11, 15, 25, 0.48),
                Rgba::TRANSPARENT,
                0.025,
                ar,
            );
        }

        // 3. Top-Right Clean Status Cluster (Wi-Fi, Stylus, Bypass Power, Battery)
        let plugged = sys.usb_online || sys.bat_charging;
        let top_y = 14.0_f32;
        let top_h = 28.0_f32;
        let mut rx = sw - 22.0;

        let cell_w = 26.0_f32;
        let cell_h = 13.5_f32;
        rx -= cell_w + 3.0;
        let cell_r = RectF::new(rx, top_y + (top_h - cell_h) * 0.5, cell_w, cell_h);
        canvas.stroke_round_rect(cell_r, 4.0, 1.4, Rgba::WHITE.with_alpha(0.72));
        canvas.fill_round_rect(
            RectF::new(cell_r.x + cell_w + 1.2, top_y + (top_h - 5.5) * 0.5, 2.2, 5.5),
            1.1,
            Rgba::WHITE.with_alpha(0.72),
        );
        let fill_frac = (sys.bat_pct as f32 / 100.0).clamp(0.06, 1.0);
        let inner = cell_r.inset(2.4, 2.4);
        let bat_col = if sys.bat_charging {
            Rgba::hex(0x34d399)
        } else if sys.bat_pct <= 20 {
            Rgba::hex(0xf97316)
        } else {
            Rgba::WHITE.with_alpha(0.92)
        };
        canvas.fill_round_rect(
            RectF::new(inner.x, inner.y, inner.w * fill_frac, inner.h),
            2.0,
            bat_col,
        );
        if sys.bat_charging {
            icons.draw(
                canvas,
                "bolt",
                RectF::new(
                    cell_r.x + (cell_w - 11.0) * 0.5,
                    top_y + (top_h - 11.0) * 0.5,
                    11.0,
                    11.0,
                ),
                Rgba::hex(0x0b1218),
                2.0,
            );
        }

        let bat_lbl = format!("{}%", sys.bat_pct);
        rx -= 46.0;
        text.draw_in_rect(
            canvas,
            &bat_lbl,
            RectF::new(rx, top_y, 42.0, top_h),
            13.6,
            FontWeight::SemiBold,
            Rgba::WHITE.with_alpha(0.94),
            Align::Right,
        );
        rx -= 10.0;

        let wifi_connected = sys.effective_wifi_link().is_connected();
        rx -= 18.0;
        icons.draw(
            canvas,
            if wifi_connected { "wifi" } else { "wifi_off" },
            RectF::new(rx, top_y + (top_h - 16.5) * 0.5, 16.5, 16.5),
            Rgba::WHITE.with_alpha(if wifi_connected { 0.90 } else { 0.45 }),
            1.9,
        );
        rx -= 12.0;

        if plugged && sys.charge_limit < 100 {
            let bp_w = 88.0_f32;
            rx -= bp_w;
            let bp_r = RectF::new(rx, top_y + 1.0, bp_w, 26.0);
            canvas.fill_round_rect(bp_r, 13.0, Rgba::rgba_f(16, 185, 129, 0.22));
            canvas.stroke_round_rect(bp_r, 13.0, 1.0, Rgba::rgba_f(52, 211, 153, 0.48));
            icons.draw(
                canvas,
                "bypass_power",
                RectF::new(bp_r.x + 8.5, bp_r.y + 5.5, 15.0, 15.0),
                Rgba::hex(0x6ee7b7),
                1.9,
            );
            text.draw_in_rect(
                canvas,
                "旁路供电",
                RectF::new(bp_r.x + 26.0, bp_r.y, bp_w - 32.0, bp_r.h),
                11.8,
                FontWeight::SemiBold,
                Rgba::hex(0xa7f3d0),
                Align::Left,
            );
            rx -= 8.0;
        }

        if let Some(pen_pct) = sys
            .sorted_topbar_peripherals()
            .into_iter()
            .find(|d| d.official_pen)
            .and_then(|d| d.battery_pct)
            .or_else(|| (sys.pen_docked && sys.pen_pct >= 0).then_some(sys.pen_pct.min(100) as u8))
        {
            let ps = format!("{pen_pct}%");
            let pw_pill = 36.0 + (ps.len() as f32) * 7.5;
            rx -= pw_pill;
            let pr = RectF::new(rx, top_y + 1.0, pw_pill, 26.0);
            canvas.fill_round_rect(pr, 13.0, Rgba::rgba_f(255, 255, 255, 0.14));
            icons.draw(
                canvas,
                "stylus",
                RectF::new(pr.x + 8.5, pr.y + 5.5, 15.0, 15.0),
                Rgba::WHITE.with_alpha(0.92),
                1.9,
            );
            text.draw_in_rect(
                canvas,
                &ps,
                RectF::new(pr.x + 25.0, pr.y, pr.w - 30.0, pr.h),
                12.0,
                FontWeight::SemiBold,
                Rgba::WHITE.with_alpha(0.92),
                Align::Left,
            );
        }

        let osk_vis_h = if osk.shown || osk.slide_y.is_animating() {
            let (_, oy) = crate::inline_osk_origin(osk, sw, sh);
            let actual_top = oy + osk.metrics.fpad + osk.current_slide_offset();
            (sh - actual_top).clamp(0.0, sh * 0.58)
        } else {
            0.0
        };
        let avail_h = (sh - osk_vis_h).max(280.0);

        // 4. Hero Clock & Date
        let glance_clk_y = 88.0_f32;
        let auth_clk_y = if osk_vis_h > 40.0 {
            (avail_h * 0.16).clamp(44.0, 96.0)
        } else {
            132.0_f32
        };
        let clk_y = glance_clk_y + (auth_clk_y - glance_clk_y) * ar;
        let clk_fs = 96.0 + (56.0 - 96.0) * ar;
        let clk_h = clk_fs * 1.12;

        text.draw_in_rect(
            canvas,
            &sys.time_hm,
            RectF::new(0.0, clk_y, sw, clk_h),
            clk_fs,
            FontWeight::Bold,
            Rgba::WHITE.with_alpha(0.97),
            Align::Center,
        );
        let date_fs = 18.5 + (14.5 - 18.5) * ar;
        text.draw_in_rect(
            canvas,
            &sys.date_long,
            RectF::new(0.0, clk_y + clk_h + 2.0, sw, 26.0),
            date_fs,
            FontWeight::Medium,
            Rgba::WHITE.with_alpha(0.82 - 0.10 * ar),
            Align::Center,
        );

        // 5. Stage 1 Glance Stack: Media + Notifications + Bottom Swipe Bar
        let glance_alpha = (1.0 - ar * 1.55).clamp(0.0, 1.0);
        if glance_alpha > 0.01 {
            let stack_w = 504.0_f32;
            let stack_x = (sw - stack_w) * 0.5;
            let mut cy = clk_y + clk_h + 46.0 - ar * 28.0;

            if !sys.media_title.is_empty() {
                let mc = RectF::new(stack_x, cy, stack_w, 86.0);
                canvas.draw_soft_shadow(mc, 24.0, 10.0, 3.0, 0.24 * glance_alpha);
                canvas.fill_glass_corners_styled(
                    mc,
                    [24.0; 4],
                    &lock_pal,
                    Rgba::rgba_f(18, 24, 38, 0.56),
                    Rgba::TRANSPARENT,
                    0.04,
                    glance_alpha,
                );

                let disc = RectF::new(mc.x + 16.0, mc.y + 17.0, 52.0, 52.0);
                canvas.fill_v_gradient(
                    disc,
                    16.0,
                    Rgba::hex(0x6366f1).with_alpha(glance_alpha),
                    Rgba::hex(0xa855f7).with_alpha(glance_alpha),
                );
                icons.draw(
                    canvas,
                    "music",
                    RectF::new(disc.x + 14.0, disc.y + 14.0, 24.0, 24.0),
                    Rgba::WHITE.with_alpha(glance_alpha),
                    2.0,
                );

                let tx = disc.x + disc.w + 14.0;
                let text_w = mc.w - (tx - mc.x) - 138.0;
                text.draw_in_rect(
                    canvas,
                    &sys.media_title,
                    RectF::new(tx, mc.y + 19.0, text_w, 24.0),
                    15.0,
                    FontWeight::SemiBold,
                    Rgba::WHITE.with_alpha(0.96 * glance_alpha),
                    Align::Left,
                );
                let sub = if sys.media_artist.is_empty() {
                    if sys.media_playing {
                        "正在播放"
                    } else {
                        "已暂停"
                    }
                } else {
                    sys.media_artist.as_str()
                };
                text.draw_in_rect(
                    canvas,
                    sub,
                    RectF::new(tx, mc.y + 44.0, text_w, 20.0),
                    13.0,
                    FontWeight::Normal,
                    Rgba::WHITE.with_alpha(0.68 * glance_alpha),
                    Align::Left,
                );

                let btns = [
                    ("skip_prev", "previous"),
                    (if sys.media_playing { "pause" } else { "play" }, "play-pause"),
                    ("skip_next", "next"),
                ];
                let mut bx = mc.x + mc.w - 126.0;
                for (ic, cmd) in btns {
                    let br = RectF::new(bx, mc.y + 25.0, 36.0, 36.0);
                    if cmd == "play-pause" {
                        canvas.fill_round_rect(
                            br,
                            18.0,
                            Rgba::rgba_f(255, 255, 255, 0.18 * glance_alpha),
                        );
                    }
                    icons.draw(
                        canvas,
                        ic,
                        RectF::new(br.x + 8.5, br.y + 8.5, 19.0, 19.0),
                        Rgba::WHITE.with_alpha(0.94 * glance_alpha),
                        2.0,
                    );
                    if ar < 0.25 {
                        self.hits.push((br, LockHit::MediaCmd(cmd)));
                    }
                    bx += 38.0;
                }
                cy += mc.h + 12.0;
            }

            let lock_notif_mode = crate::sys_state::current_lock_notif_mode();
            if lock_notif_mode != "hide" {
                let redact = lock_notif_mode == "redact";
                for notif in notifs.iter().rev().take(3) {
                    if cy + 74.0 > sh - 86.0 {
                        break;
                    }
                    let nc = RectF::new(stack_x, cy, stack_w, 72.0);
                    canvas.draw_soft_shadow(nc, 20.0, 8.0, 2.0, 0.20 * glance_alpha);
                    canvas.fill_glass_corners_styled(
                        nc,
                        [20.0; 4],
                        &lock_pal,
                        Rgba::rgba_f(18, 24, 38, 0.52),
                        Rgba::TRANSPARENT,
                        0.035,
                        glance_alpha,
                    );
                    let (c1, c2, ic_name) = notif_app_style(&notif.app_name);
                    let badge = RectF::new(nc.x + 14.0, nc.y + 16.0, 40.0, 40.0);
                    canvas.fill_v_gradient(
                        badge,
                        12.0,
                        c1.with_alpha(glance_alpha),
                        c2.with_alpha(glance_alpha),
                    );
                    icons.draw(
                        canvas,
                        ic_name,
                        RectF::new(badge.x + 10.0, badge.y + 10.0, 20.0, 20.0),
                        Rgba::WHITE.with_alpha(glance_alpha),
                        2.0,
                    );
                    let ntx = badge.x + badge.w + 12.0;
                    let nw = nc.w - (ntx - nc.x) - 16.0;
                    let line1 = if redact {
                        notif.app_name.as_str()
                    } else {
                        notif.summary.as_str()
                    };
                    text.draw_in_rect(
                        canvas,
                        line1,
                        RectF::new(ntx, nc.y + 14.0, nw - 56.0, 22.0),
                        14.2,
                        FontWeight::SemiBold,
                        Rgba::WHITE.with_alpha(0.95 * glance_alpha),
                        Align::Left,
                    );
                    text.draw_in_rect(
                        canvas,
                        &notif.time_hm,
                        RectF::new(nc.x + nc.w - 68.0, nc.y + 15.0, 52.0, 18.0),
                        11.8,
                        FontWeight::Normal,
                        Rgba::WHITE.with_alpha(0.60 * glance_alpha),
                        Align::Right,
                    );
                    let line2 = if redact {
                        "通知内容已隐藏"
                    } else if notif.body.trim().is_empty() {
                        notif.app_name.as_str()
                    } else {
                        notif.body.as_str()
                    };
                    text.draw_in_rect(
                        canvas,
                        line2,
                        RectF::new(ntx, nc.y + 37.0, nw, 20.0),
                        12.8,
                        FontWeight::Normal,
                        Rgba::WHITE.with_alpha(0.72 * glance_alpha),
                        Align::Left,
                    );
                    cy += nc.h + 10.0;
                }
                if notifs.len() > 3 && cy + 24.0 <= sh - 74.0 {
                    let more = format!("还有 {} 条通知", notifs.len() - 3);
                    text.draw_in_rect(
                        canvas,
                        &more,
                        RectF::new(stack_x, cy, stack_w, 22.0),
                        12.5,
                        FontWeight::Medium,
                        Rgba::WHITE.with_alpha(0.68 * glance_alpha),
                        Align::Center,
                    );
                }
            }

            let prompt = if self.is_greeter() {
                "向上轻扫登录"
            } else {
                "向上轻扫解锁"
            };
            let prompt_r = RectF::new((sw - 260.0) * 0.5, sh - 58.0, 260.0, 24.0);
            text.draw_in_rect(
                canvas,
                prompt,
                prompt_r,
                13.5,
                FontWeight::Medium,
                Rgba::WHITE.with_alpha(0.80 * glance_alpha),
                Align::Center,
            );
            let bar_r = RectF::new((sw - 134.0) * 0.5, sh - 22.0, 134.0, 4.5);
            canvas.fill_round_rect(bar_r, 2.25, Rgba::WHITE.with_alpha(0.76 * glance_alpha));
            if ar < 0.25 {
                self.hits.push((
                    RectF::new((sw - 340.0) * 0.5, sh - 76.0, 340.0, 76.0),
                    LockHit::OpenAuth,
                ));
            }
        }

        // 6. Stage 2 Sleek Centered Liquid Glass Password Capsule + Embedded `tb520fu-osk`
        let auth_alpha = ((ar - 0.18) / 0.82).clamp(0.0, 1.0);
        if auth_alpha > 0.01 {
            let pill_w = 452.0_f32;
            let pill_h = 56.0_f32;
            let base_y = (clk_y + clk_h + 58.0)
                .max(avail_h * 0.50 - 8.0)
                .min(avail_h - pill_h - 46.0);
            let slide_off = (1.0 - ar) * 34.0;
            let shake_x = self.error_shake.pos;
            let pill = RectF::new(
                (sw - pill_w) * 0.5 + shake_x,
                base_y + slide_off,
                pill_w,
                pill_h,
            );

            if ar > 0.65 {
                self.hits.push((
                    RectF::new(0.0, 0.0, sw, avail_h),
                    LockHit::DismissAuth,
                ));
            }

            let user_lbl = self.username().to_string();
            let (utw, _) = text.measure(&user_lbl, 13.2, FontWeight::Medium, canvas.scale);
            let ucontent_w = 14.0 + 6.0 + utw;
            let ubadge_w = (ucontent_w + 24.0).clamp(78.0, 220.0);
            let ubadge = RectF::new(
                (sw - ubadge_w) * 0.5,
                pill.y - 36.0,
                ubadge_w,
                26.0,
            );
            canvas.fill_round_rect(
                ubadge,
                13.0,
                Rgba::rgba_f(255, 255, 255, 0.10 * auth_alpha),
            );
            let ux0 = ubadge.x + (ubadge.w - ucontent_w) * 0.5;
            icons.draw(
                canvas,
                "lock",
                RectF::new(ux0, ubadge.y + 6.0, 14.0, 14.0),
                Rgba::WHITE.with_alpha(0.82 * auth_alpha),
                1.9,
            );
            text.draw_in_rect(
                canvas,
                &user_lbl,
                RectF::new(ux0 + 20.0, ubadge.y, utw + 6.0, ubadge.h),
                13.2,
                FontWeight::Medium,
                Rgba::WHITE.with_alpha(0.90 * auth_alpha),
                Align::Left,
            );

            canvas.draw_soft_shadow(pill, 28.0, 14.0, 3.0, 0.30 * auth_alpha);
            canvas.fill_glass_corners_styled(
                pill,
                [28.0; 4],
                &lock_pal,
                Rgba::rgba_f(22, 28, 44, 0.68),
                Rgba::TRANSPARENT,
                0.055,
                auth_alpha,
            );
            let rim_col = if self.error_msg.is_some() {
                Rgba::hex(0xf97316).with_alpha(0.75 * auth_alpha)
            } else if !self.pw_buf.is_empty() {
                Rgba::hex(0x60a5fa).with_alpha(0.52 * auth_alpha)
            } else {
                Rgba::rgba_f(255, 255, 255, 0.22 * auth_alpha)
            };
            canvas.stroke_round_rect(pill, 28.0, 1.2, rim_col);

            if ar > 0.65 {
                self.hits.push((pill, LockHit::OpenAuth));
            }

            let left_ic_col = if self.verifying {
                Rgba::hex(0x34d399).with_alpha(auth_alpha)
            } else if !self.pw_buf.is_empty() {
                Rgba::hex(0x60a5fa).with_alpha(auth_alpha)
            } else {
                Rgba::WHITE.with_alpha(0.62 * auth_alpha)
            };
            icons.draw(
                canvas,
                "key",
                RectF::new(pill.x + 19.0, pill.y + (pill_h - 18.0) * 0.5, 18.0, 18.0),
                left_ic_col,
                2.0,
            );

            let field_x = pill.x + 48.0;
            let field_w = pill.w - 48.0 - 128.0;
            if self.verifying {
                text.draw_in_rect(
                    canvas,
                    "正在验证…",
                    RectF::new(field_x, pill.y, field_w, pill_h),
                    15.0,
                    FontWeight::Medium,
                    Rgba::WHITE.with_alpha(0.88 * auth_alpha),
                    Align::Left,
                );
            } else if self.pw_buf.is_empty() {
                text.draw_in_rect(
                    canvas,
                    "输入密码",
                    RectF::new(field_x, pill.y, field_w, pill_h),
                    15.5,
                    FontWeight::Normal,
                    Rgba::WHITE.with_alpha(0.46 * auth_alpha),
                    Align::Left,
                );
            } else if self.show_pw {
                text.draw_in_rect(
                    canvas,
                    &self.pw_buf,
                    RectF::new(field_x, pill.y, field_w, pill_h),
                    16.0,
                    FontWeight::Medium,
                    Rgba::WHITE.with_alpha(0.96 * auth_alpha),
                    Align::Left,
                );
            } else {
                let n_chars = self.pw_buf.chars().count().min(20);
                let step = if n_chars > 14 { 13.5 } else { 16.0 };
                let dot_r = 4.6_f32;
                let mut dx = field_x + dot_r;
                let cy_dot = pill.y + pill_h * 0.5;
                for _ in 0..n_chars {
                    canvas.fill_round_rect(
                        RectF::new(dx - dot_r, cy_dot - dot_r, dot_r * 2.0, dot_r * 2.0),
                        dot_r,
                        Rgba::WHITE.with_alpha(0.95 * auth_alpha),
                    );
                    dx += step;
                }
            }

            let mut btn_rx = pill.x + pill.w - 9.0;
            btn_rx -= 38.0;
            let sub_r = RectF::new(btn_rx, pill.y + (pill_h - 38.0) * 0.5, 38.0, 38.0);
            let can_submit = !self.pw_buf.is_empty() && !self.verifying;
            let sub_bg = if can_submit {
                Rgba::hex(0x3b82f6).with_alpha(auth_alpha)
            } else {
                Rgba::rgba_f(255, 255, 255, 0.12 * auth_alpha)
            };
            canvas.fill_round_rect(sub_r, 19.0, sub_bg);
            icons.draw(
                canvas,
                "arrow_right",
                RectF::new(sub_r.x + 9.5, sub_r.y + 9.5, 19.0, 19.0),
                Rgba::WHITE.with_alpha(if can_submit {
                    0.98 * auth_alpha
                } else {
                    0.40 * auth_alpha
                }),
                2.1,
            );
            if ar > 0.65 {
                self.hits.push((sub_r.inset(-3.0, -3.0), LockHit::Submit));
            }

            btn_rx -= 38.0;
            let kbd_r = RectF::new(btn_rx, pill.y + (pill_h - 34.0) * 0.5, 34.0, 34.0);
            if self.touch_osk_open {
                canvas.fill_round_rect(
                    kbd_r,
                    17.0,
                    Rgba::rgba_f(96, 165, 250, 0.20 * auth_alpha),
                );
            }
            icons.draw(
                canvas,
                "keyboard",
                RectF::new(kbd_r.x + 8.0, kbd_r.y + 8.0, 18.0, 18.0),
                if self.touch_osk_open {
                    Rgba::hex(0x93c5fd).with_alpha(auth_alpha)
                } else {
                    Rgba::WHITE.with_alpha(0.62 * auth_alpha)
                },
                1.9,
            );
            if ar > 0.65 {
                self.hits.push((kbd_r.inset(-2.0, -2.0), LockHit::ToggleTouchOsk));
            }

            if !self.pw_buf.is_empty() {
                btn_rx -= 36.0;
                let eye_r = RectF::new(btn_rx, pill.y + (pill_h - 34.0) * 0.5, 34.0, 34.0);
                icons.draw(
                    canvas,
                    if self.show_pw { "eye_off" } else { "eye" },
                    RectF::new(eye_r.x + 8.0, eye_r.y + 8.0, 18.0, 18.0),
                    Rgba::WHITE.with_alpha(0.72 * auth_alpha),
                    1.9,
                );
                if ar > 0.65 {
                    self.hits.push((eye_r.inset(-2.0, -2.0), LockHit::ToggleShowPw));
                }
            }

            let cap_y = pill.y + pill.h + 12.0;
            if let Some((err, _)) = &self.error_msg {
                text.draw_in_rect(
                    canvas,
                    err,
                    RectF::new(pill.x - 40.0, cap_y, pill.w + 80.0, 22.0),
                    13.2,
                    FontWeight::SemiBold,
                    Rgba::hex(0xfb923c).with_alpha(auth_alpha),
                    Align::Center,
                );
            } else if self.kbd_caps {
                text.draw_in_rect(
                    canvas,
                    "大写锁定已开启",
                    RectF::new(pill.x, cap_y, pill.w, 20.0),
                    12.4,
                    FontWeight::Medium,
                    Rgba::hex(0xfbbf24).with_alpha(0.88 * auth_alpha),
                    Align::Center,
                );
            }
        }

        // 7. Composite Embedded `tb520fu-osk` smoothly at bottom when visible
        if osk.shown || osk.slide_y.is_animating() {
            let (ox, oy) = crate::inline_osk_origin(osk, sw, sh);
            let pw_osk = ((osk.metrics.surf_w as f32) * canvas.scale)
                .round()
                .max(1.0) as u32;
            let ph_osk = ((osk.metrics.surf_h as f32) * canvas.scale)
                .round()
                .max(1.0) as u32;
            osk_sub_canvas.resize(pw_osk, ph_osk, canvas.scale);
            osk_sub_canvas.set_screen_context(ox, oy, sw, sh);
            osk_ren.render(osk, osk_sub_canvas);
            crate::composite_subcanvas(canvas, osk_sub_canvas, ox, oy);
        }
    }

    pub fn on_touch_down(&mut self, osk: &mut OskState, slot: i32, x: f32, y: f32) -> bool {
        self.wake_monitors_if_blanked();
        self.last_activity = Instant::now();

        if osk.shown && self.auth_reveal.pos > 0.55 {
            let (sw, sh) = (
                self.last_screen_size.0 as f32,
                self.last_screen_size.1 as f32,
            );
            let (ox, oy) = crate::inline_osk_origin(osk, sw, sh);
            if osk.on_touch_down(slot, x - ox, y - oy) {
                self.osk_active_slot = Some(slot);
                let _ = self.drain_osk_outbox(osk);
                return true;
            }
        }

        for (i, (r, _)) in self.hits.iter().enumerate().rev() {
            if r.contains(x, y) {
                self.pressed_hit = Some(i);
                break;
            }
        }

        self.gesture = Some(LockGesture {
            slot,
            x0: x,
            y0: y,
            last_y: y,
            last_t: Instant::now(),
            vy: 0.0,
            start_auth: self.auth_reveal.pos,
            swiping_auth: false,
        });
        true
    }

    pub fn on_touch_motion(&mut self, osk: &mut OskState, slot: i32, x: f32, y: f32) -> bool {
        self.last_activity = Instant::now();
        if self.osk_active_slot == Some(slot) {
            let (sw, sh) = (
                self.last_screen_size.0 as f32,
                self.last_screen_size.1 as f32,
            );
            let (ox, oy) = crate::inline_osk_origin(osk, sw, sh);
            let rd = osk.on_touch_motion(slot, x - ox, y - oy);
            let out = self.drain_osk_outbox(osk);
            return rd || out;
        }

        let Some(g) = &mut self.gesture else {
            return false;
        };
        if g.slot != slot {
            return false;
        }

        let now = Instant::now();
        let dt = now.duration_since(g.last_t).as_secs_f32().max(0.001);
        let dy_step = y - g.last_y;
        g.vy = g.vy * 0.45 + (dy_step / dt) * 0.55;
        g.last_y = y;
        g.last_t = now;

        let dx = x - g.x0;
        let dy = y - g.y0;
        if !g.swiping_auth && dy.abs() > 12.0 && dy.abs() > dx.abs() * 1.15 {
            g.swiping_auth = true;
            self.pressed_hit = None;
            crate::sys_state::request_gpu_boost(500);
        }
        if g.swiping_auth {
            let next_auth = (g.start_auth + (-dy / 260.0)).clamp(0.0, 1.0);
            self.auth_reveal.snap(next_auth);
            return true;
        }
        false
    }

    pub fn on_touch_up(&mut self, osk: &mut OskState, slot: i32, x: f32, y: f32) -> bool {
        self.last_activity = Instant::now();
        if self.osk_active_slot == Some(slot) {
            self.osk_active_slot = None;
            let _ = osk.on_touch_up(slot);
            let _ = self.drain_osk_outbox(osk);
            return true;
        }

        let prev = self.pressed_hit.take();
        let Some(g) = self.gesture.take() else {
            return prev.is_some();
        };
        if g.slot != slot {
            return false;
        }

        let dx = x - g.x0;
        let dy = y - g.y0;
        if g.swiping_auth {
            let open = if g.vy < -280.0 {
                true
            } else if g.vy > 280.0 {
                false
            } else {
                self.auth_reveal.pos >= 0.42
            };
            if open {
                self.open_auth_stage(osk, slot != -1);
            } else {
                self.close_auth_stage(osk);
            }
            return true;
        }

        if dx.hypot(dy) <= 18.0 {
            let mut chosen: Option<LockHit> = None;
            for (i, (r, h)) in self.hits.iter().enumerate().rev() {
                if r.contains(x, y) {
                    if prev == Some(i) || prev.is_none() {
                        chosen = Some(h.clone());
                    }
                    break;
                }
            }
            if let Some(act) = chosen {
                self.apply_hit(osk, act, slot == -1);
                return true;
            }
            if self.auth_reveal.pos < 0.25 {
                if slot == -1 {
                    self.open_auth_stage(osk, false);
                    return true;
                }
                if self.is_greeter() && y > self.last_screen_size.1 as f32 * 0.45 {
                    self.open_auth_stage(osk, true);
                    return true;
                }
            }
        }
        prev.is_some()
    }

    pub fn on_pointer_activity(&mut self) {
        self.wake_monitors_if_blanked();
        self.last_activity = Instant::now();
    }

    pub fn on_secondary_click(&mut self, osk: &mut OskState) -> bool {
        self.wake_monitors_if_blanked();
        self.last_activity = Instant::now();
        if self.auth_reveal.target < 0.5 {
            self.open_auth_stage(osk, false);
            return true;
        }
        if !self.verifying && self.pw_buf.is_empty() {
            self.close_auth_stage(osk);
            return true;
        }
        false
    }

    pub fn on_scroll(&mut self, dx: f32, dy: f32) -> bool {
        self.wake_monitors_if_blanked();
        self.last_activity = Instant::now();
        if dx.abs() < 0.01 && dy.abs() < 0.01 {
            return false;
        }
        let now = Instant::now();
        let dt = self
            .scroll_last_at
            .map(|t| now.duration_since(t).as_secs_f32().clamp(0.001, 0.08))
            .unwrap_or(0.012);
        self.scroll_last_at = Some(now);

        let can_start = (dy > 0.35 && self.auth_reveal.pos < 0.999)
            || (dy < -0.35
                && self.auth_reveal.pos > 0.001
                && !self.verifying
                && self.pw_buf.is_empty());
        if !self.scroll_auth_active && can_start {
            crate::sys_state::request_gpu_boost(550);
            self.scroll_auth_active = true;
            self.scroll_vy = 0.0;
        }
        if self.scroll_auth_active {
            self.scroll_vy = self.scroll_vy * 0.45 + (dy / dt) * 0.55;
            let next = (self.auth_reveal.pos + dy / 180.0).clamp(0.0, 1.0);
            self.auth_reveal.snap(next);
            return true;
        }
        false
    }

    pub fn on_scroll_stop(&mut self, osk: &mut OskState) -> bool {
        if self.scroll_auth_active {
            self.scroll_auth_active = false;
            self.scroll_last_at = None;
            let vy = std::mem::replace(&mut self.scroll_vy, 0.0);
            let open = if vy > 120.0 {
                true
            } else if vy < -120.0 {
                false
            } else {
                self.auth_reveal.pos >= 0.32
            };
            if open {
                self.open_auth_stage(osk, false);
            } else {
                self.close_auth_stage(osk);
            }
            return true;
        }
        false
    }

    pub fn on_touch_cancel(&mut self, osk: &mut OskState) {
        if let Some(slot) = self.osk_active_slot.take() {
            let _ = osk.on_touch_up(slot);
            let _ = self.drain_osk_outbox(osk);
        }
        self.pressed_hit = None;
        if let Some(g) = self.gesture.take() {
            if g.swiping_auth {
                if self.auth_reveal.pos >= 0.5 {
                    self.open_auth_stage(osk, true);
                } else {
                    self.close_auth_stage(osk);
                }
            }
        }
    }

    fn apply_hit(&mut self, osk: &mut OskState, hit: LockHit, is_pointer: bool) {
        match hit {
            LockHit::OpenAuth => {
                let want_osk = if is_pointer {
                    self.touch_osk_open
                } else {
                    true
                };
                self.open_auth_stage(osk, want_osk);
            }
            LockHit::DismissAuth => {
                if !self.verifying {
                    self.close_auth_stage(osk);
                }
            }
            LockHit::Submit => {
                self.submit_password();
            }
            LockHit::ToggleShowPw => {
                self.show_pw = !self.show_pw;
            }
            LockHit::ToggleTouchOsk => {
                if self.touch_osk_open {
                    self.touch_osk_open = false;
                    osk.hide(false);
                } else {
                    self.open_auth_stage(osk, true);
                }
            }
            LockHit::MediaCmd(cmd) => {
                media_cmd(cmd);
            }
        }
    }

    /// Physical / Pogo keyboard handler.
    /// Pressing ANY key while blanked or in Stage 1 Glance wakes cleanly into Stage 2 Password
    /// Entry WITHOUT inserting the wakeup keystroke into `pw_buf`.
    pub fn on_evdev_key_event(
        &mut self,
        osk: &mut OskState,
        evdev_code: u32,
        pressed: bool,
    ) -> bool {
        match evdev_code {
            42 => {
                self.phys_shift_l = pressed;
                return false;
            }
            54 => {
                self.phys_shift_r = pressed;
                return false;
            }
            _ => {}
        }
        if !pressed {
            return false;
        }

        let was_blanked = self.dpms_blanked_by_idle || !read_panel_dpms_on();
        let was_glance = self.auth_reveal.target < 0.5;

        self.wake_monitors_if_blanked();
        self.last_activity = Instant::now();

        if evdev_code == 58 {
            self.kbd_caps = !self.kbd_caps;
            tb520fu_sys::pogo_kb::write_caps_led(self.kbd_caps);
            if was_blanked || was_glance {
                self.open_auth_stage(osk, false);
            }
            return true;
        }

        if was_blanked || was_glance {
            if evdev_code == 1 {
                return was_blanked;
            }
            self.open_auth_stage(osk, false);
            return true;
        }

        if evdev_code == 14 {
            if !self.verifying {
                self.error_msg = None;
                pop_char_zeroized(&mut self.pw_buf);
            }
            return true;
        }
        if evdev_code == 1 {
            if !self.verifying {
                if !self.pw_buf.is_empty() {
                    zeroize_string(&mut self.pw_buf);
                    self.error_msg = None;
                } else if self.auth_reveal.target > 0.0 {
                    self.close_auth_stage(osk);
                }
            }
            return true;
        }
        if evdev_code == 28 || evdev_code == 96 {
            if !self.pw_buf.is_empty() {
                self.submit_password();
            }
            return true;
        }

        let shift = self.phys_shift_l || self.phys_shift_r;
        if let Some(ch) = evdev_to_ascii(evdev_code, shift, self.kbd_caps) {
            if self.touch_osk_open {
                self.touch_osk_open = false;
                osk.hide(false);
            }
            if !self.verifying && self.pw_buf.len() < 128 {
                self.error_msg = None;
                self.pw_buf.push(ch);
            }
            return true;
        }

        false
    }
}

pub fn evdev_to_ascii(code: u32, shift: bool, caps: bool) -> Option<char> {
    let alpha = shift ^ caps;
    let c = match code {
        2 => if shift { '!' } else { '1' },
        3 => if shift { '@' } else { '2' },
        4 => if shift { '#' } else { '3' },
        5 => if shift { '$' } else { '4' },
        6 => if shift { '%' } else { '5' },
        7 => if shift { '^' } else { '6' },
        8 => if shift { '&' } else { '7' },
        9 => if shift { '*' } else { '8' },
        10 => if shift { '(' } else { '9' },
        11 => if shift { ')' } else { '0' },
        12 => if shift { '_' } else { '-' },
        13 => if shift { '+' } else { '=' },
        16 => if alpha { 'Q' } else { 'q' },
        17 => if alpha { 'W' } else { 'w' },
        18 => if alpha { 'E' } else { 'e' },
        19 => if alpha { 'R' } else { 'r' },
        20 => if alpha { 'T' } else { 't' },
        21 => if alpha { 'Y' } else { 'y' },
        22 => if alpha { 'U' } else { 'u' },
        23 => if alpha { 'I' } else { 'i' },
        24 => if alpha { 'O' } else { 'o' },
        25 => if alpha { 'P' } else { 'p' },
        26 => if shift { '{' } else { '[' },
        27 => if shift { '}' } else { ']' },
        30 => if alpha { 'A' } else { 'a' },
        31 => if alpha { 'S' } else { 's' },
        32 => if alpha { 'D' } else { 'd' },
        33 => if alpha { 'F' } else { 'f' },
        34 => if alpha { 'G' } else { 'g' },
        35 => if alpha { 'H' } else { 'h' },
        36 => if alpha { 'J' } else { 'j' },
        37 => if alpha { 'K' } else { 'k' },
        38 => if alpha { 'L' } else { 'l' },
        39 => if shift { ':' } else { ';' },
        40 => if shift { '"' } else { '\'' },
        41 => if shift { '~' } else { '`' },
        43 => if shift { '|' } else { '\\' },
        44 => if alpha { 'Z' } else { 'z' },
        45 => if alpha { 'X' } else { 'x' },
        46 => if alpha { 'C' } else { 'c' },
        47 => if alpha { 'V' } else { 'v' },
        48 => if alpha { 'B' } else { 'b' },
        49 => if alpha { 'N' } else { 'n' },
        50 => if alpha { 'M' } else { 'm' },
        51 => if shift { '<' } else { ',' },
        52 => if shift { '>' } else { '.' },
        53 => if shift { '?' } else { '/' },
        57 => ' ',
        79 => '1',
        80 => '2',
        81 => '3',
        75 => '4',
        76 => '5',
        77 => '6',
        71 => '7',
        72 => '8',
        73 => '9',
        82 => '0',
        _ => return None,
    };
    Some(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockAuthenticator {
        expected: &'static str,
    }

    impl LockAuthenticator for MockAuthenticator {
        fn authenticate(&self, _mode: &AuthMode, password: &str) -> Result<(), String> {
            if password == self.expected {
                Ok(())
            } else {
                Err("invalid credentials".into())
            }
        }
    }

    #[test]
    fn evdev_ascii_handles_shift_and_caps() {
        assert_eq!(evdev_to_ascii(16, false, false), Some('q'));
        assert_eq!(evdev_to_ascii(16, true, false), Some('Q'));
        assert_eq!(evdev_to_ascii(16, false, true), Some('Q'));
        assert_eq!(evdev_to_ascii(16, true, true), Some('q'));
        assert_eq!(evdev_to_ascii(3, true, false), Some('@'));
        assert_eq!(evdev_to_ascii(12, true, false), Some('_'));
    }

    #[test]
    fn physical_key_wakes_into_stage2_without_polluting_password_then_types() {
        let mut ls = Lockscreen::new_session_lock(None);
        let mut osk = OskState::new(1472, 920);
        ls.enter_lock(&mut osk);
        assert_eq!(ls.auth_reveal.target, 0.0);

        // First key ('a', `evdev_code = 30`) wakes from Glance into Stage 2 WITHOUT appending 'a'
        assert!(ls.on_evdev_key_event(&mut osk, 30, true));
        assert_eq!(ls.auth_reveal.target, 1.0);
        assert!(!ls.touch_osk_open);
        assert!(!osk.shown);
        assert_eq!(ls.pw_buf, "");

        // Subsequent key ('b', `evdev_code = 48`) appends to password buffer
        assert!(ls.on_evdev_key_event(&mut osk, 48, true));
        assert_eq!(ls.pw_buf, "b");
    }

    #[test]
    fn touchpad_click_and_scroll_trigger_stage2_unlock_cleanly() {
        let mut ls = Lockscreen::new_session_lock(None);
        let mut osk = OskState::new(1472, 920);
        ls.enter_lock(&mut osk);

        assert!(ls.on_touch_down(&mut osk, -1, 300.0, 300.0));
        assert!(ls.on_touch_up(&mut osk, -1, 300.0, 300.0));
        assert_eq!(ls.auth_reveal.target, 1.0);
        assert!(!ls.touch_osk_open);

        ls.close_auth_stage(&mut osk);
        ls.auth_reveal.snap(0.0);
        assert!(ls.on_scroll(0.0, 45.0));
        assert!(ls.on_scroll(0.0, 45.0));
        assert!(ls.on_scroll_stop(&mut osk));
        assert_eq!(ls.auth_reveal.target, 1.0);
    }

    #[test]
    fn h02_23_secondary_output_render_preserves_primary_hits_and_osk_geometry() {
        let mut ls = Lockscreen::new_session_lock(None);
        let mut osk = OskState::new(1472, 920);
        let mut osk_ren = OskRenderer::new();
        let mut osk_sub = Canvas::new(64, 64, 2.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin(Skin::GlassDark);
        let sys = SysSnapshot::default();

        ls.enter_lock(&mut osk);
        ls.open_auth_stage(&mut osk, true);
        ls.auth_reveal.snap(1.0);
        osk.slide_y.snap(0.0);
        ls.pw_buf = "pin".into();

        // 1. Primary `DSI-1` render (`1472x920`, scale 2.0) populates hits & OSK dimensions
        let mut primary_canvas = Canvas::new(2944, 1840, 2.0);
        primary_canvas.set_screen_context(0.0, 0.0, 1472.0, 920.0);
        ls.render_output(
            &mut primary_canvas,
            &icons,
            &mut text,
            &pal,
            &sys,
            &[],
            &mut osk,
            &mut osk_ren,
            &mut osk_sub,
            true,
        );
        let primary_hits_count = ls.hits.len();
        assert!(primary_hits_count >= 3, "primary output must register Auth hitboxes");
        assert_eq!(ls.primary_screen_size(), (1472, 920));
        assert_eq!(osk.screen_w, 1472);

        // 2. External DisplayPort output (`3840x2160`, scale 1.0) renders AFTER primary
        let mut ext_canvas = Canvas::new(3840, 2160, 1.0);
        ext_canvas.set_screen_context(0.0, 0.0, 3840.0, 2160.0);
        ls.render_output(
            &mut ext_canvas,
            &icons,
            &mut text,
            &pal,
            &sys,
            &[],
            &mut osk,
            &mut osk_ren,
            &mut osk_sub,
            false,
        );

        // Primary hitboxes and OSK dimensions MUST remain completely intact!
        assert_eq!(ls.hits.len(), primary_hits_count);
        assert_eq!(ls.primary_screen_size(), (1472, 920));
        assert_eq!(osk.screen_w, 1472);
    }

    #[test]
    fn h02_05_and_h02_24_mock_authenticator_and_exit_zeroize_scrub_password_heap() {
        let mut ls = Lockscreen::with_mode_and_auth(
            AuthMode::SessionLock {
                username: "debian".into(),
            },
            None,
            Arc::new(MockAuthenticator {
                expected: "correct-horse",
            }),
        );
        let mut osk = OskState::new(1472, 920);
        ls.enter_lock(&mut osk);
        ls.pw_buf = "correct-horse".into();
        let pw_ptr = ls.pw_buf.as_ptr();
        let pw_len = ls.pw_buf.len();

        // Abnormal compositor `SessionLockFinished` exit path must volatile-zeroize `pw_buf`
        ls.exit_lock_zeroized(&mut osk);
        assert!(!ls.locked);
        assert!(ls.pw_buf.is_empty());
        let raw = unsafe { std::slice::from_raw_parts(pw_ptr, pw_len) };
        assert!(raw.iter().all(|&b| b == 0));

        // Re-lock and verify trait-based authenticator unlocks cleanly
        ls.enter_lock(&mut osk);
        ls.pw_buf = "correct-horse".into();
        ls.submit_password();
        let mut unlocked = false;
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(5));
            let (_, ok) = ls.tick(&mut osk, 0.016, &SysSnapshot::default());
            if ok {
                unlocked = true;
                break;
            }
        }
        assert!(unlocked);
        assert!(ls.pw_buf.is_empty());
    }

    #[test]
    fn auth_channel_disconnect_and_spawn_failure_reset_verifying_and_zeroize_password() {
        let mut ls = Lockscreen::new_session_lock(None);
        let mut osk = OskState::new(1472, 920);
        ls.enter_lock(&mut osk);
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        drop(tx);
        ls.verifying = true;
        ls.auth_rx = Some(rx);
        ls.pw_buf = "secret-disconnected".into();
        let (redraw, unlocked) = ls.tick(&mut osk, 0.016, &SysSnapshot::default());
        assert!(!unlocked && redraw && !ls.verifying && ls.pw_buf.is_empty());

        ls.pw_buf = "secret-spawn-fail".into();
        TEST_FORCE_AUTH_SPAWN_FAILURE.store(true, std::sync::atomic::Ordering::SeqCst);
        ls.submit_password();
        assert!(!ls.verifying && ls.auth_rx.is_none() && ls.pw_buf.is_empty());
    }
}
