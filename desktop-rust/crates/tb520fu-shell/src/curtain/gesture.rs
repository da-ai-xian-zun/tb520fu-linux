// SPDX-License-Identifier: MIT
use super::*;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum ScrollArea {
    Controls,
    Wifi,
    Bluetooth,
    Notifications,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ActiveGesture {
    None,
    VolSlider {
        slot: i32,
        rect: RectF,
    },
    BriSlider {
        slot: i32,
        rect: RectF,
    },
    AppMenu {
        slot: i32,
    },
    Modal {
        slot: i32,
        hit: Option<CcHit>,
    },
    List {
        slot: i32,
        area: ScrollArea,
        x0: f32,
        y0: f32,
        t0: Instant,
        pressed: Option<CcHit>,
        horizontal: bool,
        moved: bool,
    },
    ScrimOrSwipeUp {
        slot: i32,
        x0: f32,
        y0: f32,
        last_y: f32,
        last_t: Instant,
        vy: f32,
        tap_ok: bool,
    },
}

impl ActiveGesture {
    fn slot(&self) -> Option<i32> {
        match *self {
            Self::None => None,
            Self::VolSlider { slot, .. }
            | Self::BriSlider { slot, .. }
            | Self::AppMenu { slot }
            | Self::Modal { slot, .. }
            | Self::List { slot, .. }
            | Self::ScrimOrSwipeUp { slot, .. } => Some(slot),
        }
    }
}

fn can_scroll(list: &KineticScroll, delta: f32) -> bool {
    (delta > 0.0 && list.offset() < list.max_offset() - 0.5) || (delta < 0.0 && list.offset() > 0.5)
}

impl Curtain {
    fn list(&mut self, area: ScrollArea) -> &mut KineticScroll {
        match area {
            ScrollArea::Wifi => &mut self.wifi_scroll,
            ScrollArea::Bluetooth => &mut self.bt_scroll,
            ScrollArea::Controls => &mut self.cc_scroll,
            ScrollArea::Notifications => &mut self.notif_scroll,
        }
    }

    fn list_at(&self, x: f32, y: f32) -> Option<ScrollArea> {
        if self.cc_panel_rect.contains(x, y) {
            if self.wifi_open
                && self.wifi_drawer_rect.contains(x, y)
                && self.wifi_scroll.max_offset() > 0.5
            {
                Some(ScrollArea::Wifi)
            } else if self.bt_open
                && self.bt_drawer_rect.contains(x, y)
                && self.bt_scroll.max_offset() > 0.5
            {
                Some(ScrollArea::Bluetooth)
            } else {
                Some(ScrollArea::Controls)
            }
        } else if self.notif_panel_rect.contains(x, y) {
            Some(ScrollArea::Notifications)
        } else {
            None
        }
    }

    // Assign ownership only once, before a drag starts. A fling that reaches an
    // edge springs back without taking the sheet along for the ride.
    fn scroll_target(&mut self, area: ScrollArea, delta: f32) -> Option<ScrollArea> {
        if can_scroll(self.list(area), delta) {
            Some(area)
        } else if matches!(area, ScrollArea::Wifi | ScrollArea::Bluetooth)
            && can_scroll(&self.cc_scroll, delta)
        {
            Some(ScrollArea::Controls)
        } else {
            None
        }
    }

    pub fn on_touch_down(&mut self, slot: i32, x: f32, y: f32, sys: &SysSnapshot) -> CurtainEffect {
        if !x.is_finite() || !y.is_finite() {
            return CurtainEffect::None;
        }
        if let Some(active_slot) = self.gesture.slot() {
            if active_slot != slot {
                return CurtainEffect::None;
            }
        }

        if self.android_confirm_until.is_some() {
            self.gesture = ActiveGesture::Modal {
                slot,
                hit: self.hits.hit_test(x, y),
            };
            return CurtainEffect::None;
        }
        // Stop a moving parent before it can activate a slider under the finger.
        if self.cc_panel_rect.contains(x, y) && self.cc_scroll.is_animating() {
            self.begin_list(slot, x, y, ScrollArea::Controls);
            return CurtainEffect::None;
        }
        // 0. Bottom grab-handle zone (`sh - 42..sh`): always route to 1:1 swipe-up dismiss
        if self.last_screen_h > 200.0
            && !self.app_menu.search_focused
            && self.wifi_pw_ssid.is_none()
            && y >= self.last_screen_h - 42.0
        {
            self.gesture = ActiveGesture::ScrimOrSwipeUp {
                slot,
                x0: x,
                y0: y,
                last_y: y,
                last_t: Instant::now(),
                vy: 0.0,
                tap_ok: true,
            };
            return CurtainEffect::None;
        }

        // 1. Continuous Pill Sliders inside Control Center
        if self.cc_panel_rect.contains(x, y) && self.vol_rect.contains(x, y) {
            self.gesture = ActiveGesture::VolSlider {
                slot,
                rect: self.vol_rect,
            };
            return apply_vol_drag(x, self.vol_rect, sys);
        }
        if self.cc_panel_rect.contains(x, y) && self.bri_rect.contains(x, y) {
            self.gesture = ActiveGesture::BriSlider {
                slot,
                rect: self.bri_rect,
            };
            return apply_bri_drag(x, self.bri_rect, sys);
        }

        // 2. Center App Menu Column
        if self.app_panel_rect.contains(x, y) {
            self.app_menu.on_touch_down(slot, x, y);
            self.gesture = ActiveGesture::AppMenu { slot };
            return CurtainEffect::None;
        }

        if let Some(area) = self.list_at(x, y) {
            self.begin_list(slot, x, y, area);
            return CurtainEffect::None;
        }
        // 5. Scrim or Portrait Tab / Swipe-up dismiss
        self.gesture = ActiveGesture::ScrimOrSwipeUp {
            slot,
            x0: x,
            y0: y,
            last_y: y,
            last_t: Instant::now(),
            vy: 0.0,
            tap_ok: true,
        };
        CurtainEffect::None
    }

    fn begin_list(&mut self, slot: i32, x: f32, y: f32, area: ScrollArea) {
        let time = self.clock.elapsed().as_millis() as u64;
        self.list(area).on_touch_down(y, time);
        self.gesture = ActiveGesture::List {
            slot,
            area,
            x0: x,
            y0: y,
            t0: Instant::now(),
            pressed: self.hits.hit_test(x, y),
            horizontal: false,
            moved: false,
        };
    }
    pub fn on_touch_motion(
        &mut self,
        slot: i32,
        x: f32,
        y: f32,
        sys: &SysSnapshot,
    ) -> CurtainEffect {
        if !x.is_finite() || !y.is_finite() {
            return CurtainEffect::None;
        }
        let mut promote_swipe_up: Option<f32> = None;

        if let ActiveGesture::List {
            slot: s,
            mut area,
            x0,
            y0,
            t0,
            pressed,
            mut horizontal,
            mut moved,
        } = self.gesture
        {
            if s != slot {
                return CurtainEffect::None;
            }
            let (dx, dy) = ((x - x0).abs(), y - y0);
            let now = self.clock.elapsed().as_millis() as u64;
            if !moved && area == ScrollArea::Notifications && dx > 8.0 && dx > dy.abs() * 1.15 {
                horizontal = true;
            }
            if !horizontal
                && (moved || dy.abs() > self.list(area).touch_slop && dy.abs() > dx * 1.15)
            {
                let mut owns_scroll = moved;
                if !moved {
                    match self.scroll_target(area, -dy) {
                        Some(next) if next != area => {
                            self.list(area).stop();
                            area = next;
                            let start = t0.duration_since(self.clock).as_millis() as u64;
                            self.list(area).on_touch_down(y0, start);
                            owns_scroll = true;
                        }
                        None if dy < 0.0 => {
                            if dy >= -14.0 {
                                return CurtainEffect::None;
                            }
                            self.list(area).stop();
                            promote_swipe_up = Some(x0);
                        }
                        Some(_) => owns_scroll = true,
                        None => {
                            // Notifications keep horizontal dismissal available at the top.
                            // Other lists retain their edge rubber-band feedback.
                            owns_scroll = area != ScrollArea::Notifications;
                        }
                    }
                }
                if promote_swipe_up.is_none() && owns_scroll {
                    moved |= self.list(area).on_touch_move(y, now);
                }
            }
            self.gesture = ActiveGesture::List {
                slot,
                area,
                x0,
                y0,
                t0,
                pressed,
                horizontal,
                moved,
            };
        }
        match &mut self.gesture {
            ActiveGesture::VolSlider { slot: s, rect } if *s == slot => {
                return apply_vol_drag(x, *rect, sys);
            }
            ActiveGesture::BriSlider { slot: s, rect } if *s == slot => {
                return apply_bri_drag(x, *rect, sys);
            }
            ActiveGesture::AppMenu { slot: s } if *s == slot => {
                self.app_menu.on_touch_motion(slot, x, y);
                if !self.app_menu.is_actively_scrolling()
                    && !self.app_menu.can_scroll_down_further()
                {
                    if let Some((x0, y0)) = self.app_menu.press_origin() {
                        let dy = y - y0;
                        if dy < -14.0 && dy.abs() > (x - x0).abs() * 1.15 {
                            promote_swipe_up = Some(x0);
                        }
                    }
                }
            }
            ActiveGesture::ScrimOrSwipeUp {
                slot: s,
                y0,
                last_y,
                last_t,
                vy,
                ..
            } if *s == slot => {
                crate::sys_state::request_gpu_boost(650);
                let now = Instant::now();
                let dt = now.duration_since(*last_t).as_secs_f32().max(0.001);
                let step_dy = y - *last_y;
                *vy = *vy * 0.45 + (step_dy / dt) * 0.55;
                *last_y = y;
                *last_t = now;

                let dy = y - *y0;
                if dy < -4.0 {
                    let sh = self.last_screen_h.max(400.0);
                    let p = (1.0 + dy / sh).clamp(0.015, 1.0);
                    self.progress.snap(p);
                }
            }
            _ => {}
        }

        if let Some(orig_x0) = promote_swipe_up {
            self.app_menu.cancel_press();
            crate::sys_state::request_gpu_boost(650);
            let drag_y0 = y + 4.5;
            let sh = self.last_screen_h.max(400.0);
            let p = (1.0 - 4.5 / sh).clamp(0.015, 1.0);
            self.progress.snap(p);
            self.gesture = ActiveGesture::ScrimOrSwipeUp {
                slot,
                x0: orig_x0,
                y0: drag_y0,
                last_y: y,
                last_t: Instant::now(),
                vy: -320.0,
                tap_ok: false,
            };
        }
        CurtainEffect::None
    }

    pub fn on_scroll(&mut self, x: f32, y: f32, dy: f32) -> bool {
        if !x.is_finite()
            || !y.is_finite()
            || !dy.is_finite()
            || self.android_confirm_until.is_some()
            || self.gesture.slot().is_some()
            || self.touchpad_edge_pull_active
            || self.swipe_3f_active
            || dy.abs() < 0.01
        {
            return false;
        }

        // If a 2-finger scroll pull/dismiss is already underway (e.g. handed off from TopBar),
        // continue tracking curtain progress 1:1 until `AxisStop` (`on_scroll_stop`)!
        if self.scroll_pull_active {
            crate::sys_state::request_gpu_boost(650);
            let sh = self.last_screen_h.max(400.0);
            let now = Instant::now();
            let dt = self
                .scroll_pull_last_at
                .map(|t| now.duration_since(t).as_secs_f32().clamp(0.001, 0.08))
                .unwrap_or(0.008);
            self.scroll_pull_last_at = Some(now);
            let step_px = -dy * 1.65;
            self.scroll_pull_vy = self.scroll_pull_vy * 0.45 + (step_px / dt) * 0.55;
            let next_p = (self.progress.pos + step_px / sh).clamp(0.015, 1.0);
            self.progress.snap(next_p);
            return true;
        }

        if self.app_panel_rect.contains(x, y) {
            return self.app_menu.on_scroll(dy);
        }

        if let Some(area) = self.list_at(x, y) {
            if let Some(target) = self.scroll_target(area, dy) {
                self.list(target).on_wheel(dy * 1.35);
                return true;
            }
        }
        // 2-finger upward scroll (`dy > 0` with `natural-scroll`) over scrim / Control Center /
        // non-scrolling Notifications pushes the Console curtain upward 1:1 to dismiss!
        if dy > 0.4 && self.open && !self.app_panel_rect.contains(x, y) {
            crate::sys_state::request_gpu_boost(650);
            let sh = self.last_screen_h.max(400.0);
            self.scroll_pull_active = true;
            self.scroll_pull_last_at = Some(Instant::now());
            let step_px = -dy * 1.65;
            self.scroll_pull_vy = step_px / 0.012;
            let next_p = (self.progress.pos + step_px / sh).clamp(0.015, 1.0);
            self.progress.snap(next_p);
            return true;
        }

        false
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_touch_up(
        &mut self,
        slot: i32,
        x: f32,
        y: f32,
        sys: &SysSnapshot,
        niri: &mut NiriSnapshot,
        prefs: &mut ShellPrefs,
        auto_rotate_flag: &AtomicBool,
        notifs: &mut Vec<NotifItem>,
    ) -> CurtainEffect {
        if self.gesture.slot() != Some(slot) {
            return CurtainEffect::None;
        }
        let g = std::mem::replace(&mut self.gesture, ActiveGesture::None);
        if !x.is_finite() || !y.is_finite() {
            self.stop_lists();
            if matches!(g, ActiveGesture::ScrimOrSwipeUp { .. }) {
                self.close();
            }
            return CurtainEffect::None;
        }
        match g {
            ActiveGesture::VolSlider { slot: s, .. } | ActiveGesture::BriSlider { slot: s, .. }
                if s == slot =>
            {
                return CurtainEffect::None;
            }
            ActiveGesture::AppMenu { slot: s } if s == slot => {
                match self.app_menu.on_touch_up(slot, x, y, prefs, niri) {
                    AppMenuEvent::FocusSearchBar => return CurtainEffect::OpenOskForSearch,
                    AppMenuEvent::AppLaunched | AppMenuEvent::TapBlank => {
                        self.close();
                        return CurtainEffect::None;
                    }
                    _ => return CurtainEffect::None,
                }
            }

            ActiveGesture::Modal { hit, .. } => {
                if matches!(hit, Some(CcHit::ConfirmAndroid | CcHit::CancelAndroid))
                    && hit == self.hits.hit_test(x, y)
                {
                    return self.dispatch_hit(x, y, sys, niri, prefs, auto_rotate_flag, notifs);
                }
                self.android_confirm_until = None;
            }
            ActiveGesture::List {
                area,
                x0,
                y0,
                t0,
                pressed,
                horizontal,
                moved,
                ..
            } => {
                let now = self.clock.elapsed().as_millis() as u64;
                if self.list(area).on_touch_up(now) || moved {
                    return CurtainEffect::None;
                }
                let (dx, dy) = ((x - x0).abs(), (y - y0).abs());
                if area == ScrollArea::Notifications && dx > 72.0 && dy < 38.0 {
                    if let Some(CcHit::DismissNotif(id)) = pressed {
                        if notifs.iter().any(|n| n.id == id) {
                            HapticEngine::global()
                                .pulse_norm(HapticKind::Tick, x / self.last_screen_w);
                            notifs.retain(|n| n.id != id);
                            crate::notifications::notify_dismissed(id);
                        }
                    }
                    return CurtainEffect::None;
                }
                if horizontal
                    || dy > self.list(area).touch_slop
                    || dx.hypot(dy) > 18.0
                    || self.hits.hit_test(x, y) != pressed
                {
                    return CurtainEffect::None;
                }
                if let Some(CcHit::DismissNotif(id)) = pressed {
                    if !notifs.iter().any(|n| n.id == id && n.has_default_action) {
                        return CurtainEffect::None;
                    }
                }
                if t0.elapsed() >= std::time::Duration::from_millis(420) {
                    if let Some(page) = self.resolve_long_press_settings_page(x, y) {
                        HapticEngine::global().pulse_norm(HapticKind::Tick, x / self.last_screen_w);
                        self.close();
                        crate::sys_state::open_system_settings_page(Some(page));
                        return CurtainEffect::HideInlineOsk;
                    }
                }

                if pressed.is_none() {
                    if area == ScrollArea::Notifications
                        || (!self.edit_tiles_open
                            && self.wifi_pw_ssid.is_none()
                            && !self.wifi_drawer_rect.contains(x, y)
                            && !self.bt_drawer_rect.contains(x, y)
                            && !self.media_card_rect.contains(x, y))
                    {
                        self.close();
                    }
                    return CurtainEffect::None;
                }
                return self.dispatch_hit(x, y, sys, niri, prefs, auto_rotate_flag, notifs);
            }
            ActiveGesture::ScrimOrSwipeUp {
                slot: s,
                x0,
                y0,
                vy,
                tap_ok,
                ..
            } if s == slot => {
                crate::sys_state::request_gpu_boost(650);
                // Check portrait tab hits first
                if tap_ok && (x - x0).hypot(y - y0) <= 18.0 {
                    if let Some(CcHit::PortraitTab(tab)) = self.hits.hit_test(x, y) {
                        self.portrait_tab = tab;
                        self.stop_lists();
                        HapticEngine::global().pulse_norm(HapticKind::Tick, x / self.last_screen_w);
                        return CurtainEffect::None;
                    }
                    // Tap on blank scrim dismisses Console!
                    self.close();
                } else {
                    let sh = self.last_screen_h.max(400.0);
                    if vy < -260.0 || (self.progress.pos < 0.72 && vy < 200.0) {
                        self.open = false;
                        self.reset_transient_overlays();
                        self.progress.fling(0.0, (vy / sh).clamp(-4.5, 1.5));
                    } else {
                        self.open = true;
                        self.progress.fling(1.0, (vy / sh).clamp(-2.5, 4.5));
                    }
                }
            }
            _ => {}
        }
        CurtainEffect::None
    }
}
pub(super) fn apply_vol_drag(x: f32, rect: RectF, sys: &SysSnapshot) -> CurtainEffect {
    if !x.is_finite() || !rect.x.is_finite() || !rect.w.is_finite() {
        return CurtainEffect::None;
    }
    crate::sys_state::request_gpu_boost(450);
    let frac = ((x - rect.x) / rect.w.max(1.0)).clamp(0.0, 1.0);
    let pct = (frac * 100.0).round() as u8;
    if pct != sys.volume_pct {
        if (pct as i16 - sys.volume_pct as i16).abs() >= 6 {
            HapticEngine::global().pulse_norm(HapticKind::Tick, 0.75);
        }
        set_volume_pct(pct);
    }
    CurtainEffect::None
}

pub(super) fn apply_bri_drag(x: f32, rect: RectF, sys: &SysSnapshot) -> CurtainEffect {
    if !x.is_finite() || !rect.x.is_finite() || !rect.w.is_finite() {
        return CurtainEffect::None;
    }
    crate::sys_state::request_gpu_boost(450);
    let frac = ((x - rect.x) / rect.w.max(1.0)).clamp(0.02, 1.0);
    let pct = (frac * 100.0).round() as u8;
    if pct != sys.brightness_pct {
        if (pct as i16 - sys.brightness_pct as i16).abs() >= 6 {
            HapticEngine::global().pulse_norm(HapticKind::Tick, 0.75);
        }
        set_brightness_pct(pct);
    }
    CurtainEffect::None
}
