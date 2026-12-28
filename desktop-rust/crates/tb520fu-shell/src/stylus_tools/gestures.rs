// SPDX-License-Identifier: MIT
use super::*;
/// Selectable bottom-corner swipe-up action (`input.corner_left` / `corner_right`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CornerAction {
    None,
    QuickNote,
    ScreenshotAnnot,
    Console,
    ControlCenter,
}

impl CornerAction {
    pub fn parse(s: &str) -> Self {
        match s {
            "quick_note" => Self::QuickNote,
            "screenshot_annot" => Self::ScreenshotAnnot,
            "console" => Self::Console,
            "control_center" => Self::ControlCenter,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum GutterDrag {
    None,
    NoteMove {
        slot: i32,
        dx: f32,
        dy: f32,
    },
    CornerSwipe {
        slot: i32,
        left_corner: bool,
        x0: f32,
        y0: f32,
        fired: bool,
    },
    AnnotDraw {
        slot: i32,
        last_t: Instant,
        fx: OneEuro1D,
        fy: OneEuro1D,
        arc_len: f32,
    },
    AnnotShape {
        slot: i32,
        tool: AnnotTool,
        x0: f32,
        y0: f32,
    },
}

impl GutterDrag {
    fn slot(self) -> Option<i32> {
        match self {
            Self::None => None,
            Self::NoteMove { slot, .. }
            | Self::CornerSwipe { slot, .. }
            | Self::AnnotDraw { slot, .. }
            | Self::AnnotShape { slot, .. } => Some(slot),
        }
    }
}

impl CompanionTools {
    pub(super) fn render_pen_controls(
        &self,
        ui: &mut UiScope<ToolHit>,
        prefs: &ShellPrefs,
        regions: &mut Vec<RectF>,
    ) {
        let (sw, sh) = (self.last_screen_w, self.last_screen_h);
        let pal = ui.pal;
        if prefs.pen_orb {
            let ox = self.orb_pos.0.clamp(14.0, (sw - 58.0).max(14.0));
            let oy = self.orb_pos.1.clamp(72.0, (sh - 80.0).max(72.0));
            let orb = RectF::new(ox, oy, 44.0, 44.0);
            ui.canvas.draw_glass_shadow(orb, 22.0, 12.0, 4.0, 0.34);
            ui.canvas.fill_glass_panel(orb, 22.0, pal, 1.0);
            ui.icons.draw(
                ui.canvas,
                "stylus",
                orb.inset(11.0, 11.0),
                pal.active_drawer_ink,
                2.0,
            );
            ui.register_hit(orb, ToolHit::OrbToggleMenu);
            regions.push(orb);

            if self.orb_expanded {
                let menu = RectF::new((ox - 162.0).max(16.0), oy - 4.0, 154.0, 52.0);
                ui.canvas.fill_glass_panel(menu, 26.0, pal, 1.0);
                regions.push(menu);
                for (bi, (ic, hit)) in [
                    ("screenshot", ToolHit::OrbAnnot),
                    ("note", ToolHit::OrbNote),
                    ("plus_ws", ToolHit::OrbNewWs),
                ]
                .into_iter()
                .enumerate()
                {
                    let br =
                        RectF::new(menu.x + 9.0 + (bi as f32) * 47.0, menu.y + 6.0, 40.0, 40.0);

                    icon_button(ui, br, ic, false, hit);
                }
            }
        }

        // 6. Optional Bottom Corner Gestures (`prefs.pen_corners` — OFF by default)
        if prefs.pen_corners {
            let l_zone = RectF::new(0.0, sh - 34.0, 56.0, 34.0);
            let r_zone = RectF::new(sw - 56.0, sh - 34.0, 56.0, 34.0);
            regions.push(l_zone);
            regions.push(r_zone);
        }
    }

    pub fn on_touch_cancel(&mut self) {
        self.clip_popup.cancel_touch();
        self.pressed = None;
        self.corner_pending = None;
        if matches!(
            self.drag,
            GutterDrag::AnnotDraw { .. } | GutterDrag::AnnotShape { .. }
        ) {
            self.annot_items.pop();
            self.annot_predicted.clear();
        }
        self.drag = GutterDrag::None;
    }

    pub fn on_scroll(&mut self, dy: f32) -> bool {
        if self.clip_popup.open {
            return self.clip_popup.scroll_by(dy);
        }
        false
    }

    pub fn on_touch_down(
        &mut self,
        slot: i32,
        x: f32,
        y: f32,
        sw: f32,
        sh: f32,
        prefs: &ShellPrefs,
    ) -> bool {
        if self.clip_popup.open {
            return self.clip_popup.on_touch_down(slot, x, y);
        }
        if let Some(tm) = &mut self.tray_menu {
            if tm.contains(x, y) {
                return tm.on_touch_down(slot, x, y);
            }
            let id = tm.item_id.clone();
            self.tray_menu = None;
            if let Some(tx) = &self.tray_tx {
                let _ = tx.send(crate::tray::TrayCmd::CloseMenu { item_id: id });
            }
            return false;
        }

        if self.drag.slot().is_some() || self.pressed.is_some() || self.exporting {
            return true;
        }
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        let hit = self.hits.hit_test(x, y);
        self.pressed = hit.map(|h| (slot, h));
        if self.annot_open {
            if !self.annot_bar_rect.contains(x, y) {
                self.pressed = None;
                self.begin_stroke(slot, x, y);
            }
            return true;
        }
        // Dismiss Media IslandPop on outside tap, or capture inside tap for button release
        if self.island_open {
            if self.island_rect.contains(x, y) {
                return true;
            }
            self.island_open = false;
            if !(self.win_menu.is_some() && self.win_menu_rect.contains(x, y))
                && !(self.note_open && self.note_header_rect.contains(x, y))
                && hit.is_none()
            {
                return true;
            }
        }

        // Dismiss Window Pill Menu on outside tap, or capture inside tap for button release
        if self.win_menu.is_some() {
            if self.win_menu_rect.contains(x, y) {
                return true;
            }
            self.win_menu = None;
            if !(self.note_open && self.note_header_rect.contains(x, y)) && hit.is_none() {
                return true;
            }
        }

        if hit.is_some() {
            return true;
        }
        // Check Quick Note drag header
        if self.note_open && self.note_header_rect.contains(x, y) {
            self.drag = GutterDrag::NoteMove {
                slot,
                dx: x - self.note_pos.0,
                dy: y - self.note_pos.1,
            };
            return true;
        }

        // Check Optional Bottom Corner Gestures
        if prefs.pen_corners && y >= sh - 40.0 && (x <= 60.0 || x >= sw - 60.0) {
            self.drag = GutterDrag::CornerSwipe {
                slot,
                left_corner: x <= 60.0,
                x0: x,
                y0: y,
                fired: false,
            };
            return true;
        }

        false
    }

    pub fn on_touch_motion(&mut self, slot: i32, x: f32, y: f32) -> bool {
        if self.clip_popup.open {
            return self.clip_popup.on_touch_motion(slot, x, y);
        }
        if let Some(tm) = &mut self.tray_menu {
            if tm.on_touch_motion(slot, x, y) {
                return true;
            }
        }

        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        if matches!(
            self.drag,
            GutterDrag::AnnotDraw { .. } | GutterDrag::AnnotShape { .. }
        ) {
            return self.move_stroke(slot, x, y);
        }
        match &mut self.drag {
            GutterDrag::NoteMove { slot: s, dx, dy } if *s == slot => {
                self.note_pos = (x - *dx, y - *dy);
                return true;
            }
            GutterDrag::CornerSwipe {
                slot: s,
                left_corner,
                x0,
                y0,
                fired,
            } if *s == slot && !*fired => {
                let dy = *y0 - y;
                let dx = if *left_corner { x - *x0 } else { *x0 - x };
                if dy > 36.0 && dx > 24.0 {
                    *fired = true;
                    HapticEngine::global()
                        .pulse_norm(HapticKind::Medium, if *left_corner { 0.1 } else { 0.9 });
                    let action = if *left_corner {
                        self.corner_left
                    } else {
                        self.corner_right
                    };
                    match action {
                        CornerAction::QuickNote => {
                            self.note_open = true;
                            self.note_focused = true;
                        }
                        CornerAction::ScreenshotAnnot => self.start_screenshot_annotation(),
                        CornerAction::Console | CornerAction::ControlCenter => {
                            self.corner_pending = Some(action);
                        }
                        CornerAction::None => {}
                    }
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    pub fn on_touch_up(
        &mut self,
        slot: i32,
        x: f32,
        y: f32,
        _sys: &SysSnapshot,
        niri: &NiriSnapshot,
    ) -> ToolEffect {
        if self.clip_popup.open {
            return match self.clip_popup.on_touch_up(slot, x, y) {
                crate::clip_popup::ClipPopupAction::SelectText(t) => ToolEffect::CopyText(t),
                crate::clip_popup::ClipPopupAction::SelectPng(p) => ToolEffect::CopyPng(p),
                _ => ToolEffect::None,
            };
        }
        if let Some(tm) = &mut self.tray_menu {
            let act = tm.on_touch_up(slot, x, y);
            let id = tm.item_id.clone();
            match act {
                crate::tray::TrayMenuAction::LeafClick(menu_id) => {
                    return ToolEffect::TrayMenuLeaf {
                        item_id: id,
                        menu_id,
                    };
                }
                crate::tray::TrayMenuAction::Dismiss => {
                    self.tray_menu = None;
                    if let Some(tx) = &self.tray_tx {
                        let _ = tx.send(crate::tray::TrayCmd::CloseMenu { item_id: id });
                    }
                    return ToolEffect::None;
                }
                crate::tray::TrayMenuAction::None => return ToolEffect::None,
            }
        }

        if self.drag.slot().is_some_and(|s| s != slot)
            || self.pressed.is_some_and(|(s, _)| s != slot)
        {
            return ToolEffect::None;
        }
        let g = std::mem::replace(&mut self.drag, GutterDrag::None);
        match g {
            GutterDrag::AnnotDraw { slot: s, .. } if s == slot => {
                self.annot_predicted.clear();
                return ToolEffect::None;
            }
            GutterDrag::AnnotShape { slot: s, .. } if s == slot => {
                // Drop degenerate zero-size shape clicks
                let is_tiny = match self.annot_items.last() {
                    Some(AnnotItem::Arrow { x0, y0, x1, y1, .. }) => (x1 - x0).hypot(y1 - y0) < 6.0,
                    Some(AnnotItem::Rect { rect, .. }) | Some(AnnotItem::Mosaic { rect, .. }) => {
                        rect.w < 6.0 && rect.h < 6.0
                    }
                    _ => false,
                };
                if is_tiny {
                    self.annot_items.pop();
                }
                return ToolEffect::None;
            }
            GutterDrag::NoteMove { slot: s, .. } if s == slot => {
                return ToolEffect::None;
            }
            GutterDrag::CornerSwipe {
                slot: s,
                fired,
                left_corner,
                ..
            } if s == slot => {
                if let Some(a) = self.corner_pending.take() {
                    return match a {
                        CornerAction::Console => ToolEffect::OpenConsole,
                        CornerAction::ControlCenter => ToolEffect::OpenControlCenter,
                        _ => ToolEffect::None,
                    };
                }
                let action = if left_corner {
                    self.corner_left
                } else {
                    self.corner_right
                };
                if fired && action == CornerAction::QuickNote {
                    return ToolEffect::FocusQuickNoteOsk;
                }
                return ToolEffect::None;
            }
            _ => {}
        }

        let Some((_, hit)) = self.pressed.take() else {
            return ToolEffect::None;
        };
        if self.hits.hit_test(x, y) != Some(hit) {
            return ToolEffect::None;
        }
        HapticEngine::global().pulse_norm(HapticKind::Tick, x / self.last_screen_w);

        match hit {
            ToolHit::IslandPrev => media_cmd("previous"),
            ToolHit::IslandPlayPause => {
                media_cmd("play-pause");
            }
            ToolHit::IslandNext => media_cmd("next"),
            ToolHit::NoteFocusInput => {
                self.note_focused = true;
                return ToolEffect::FocusQuickNoteOsk;
            }
            ToolHit::NoteClear => {
                self.note_text.clear();
                self.save_note();
            }
            ToolHit::NoteClose => {
                self.note_open = false;
                self.note_focused = false;
                self.save_note();
            }
            ToolHit::OrbToggleMenu => {
                self.orb_expanded = !self.orb_expanded;
            }
            ToolHit::OrbAnnot => {
                self.orb_expanded = false;
                self.start_screenshot_annotation();
            }
            ToolHit::OrbNote => {
                self.orb_expanded = false;
                self.note_open = true;
                self.note_focused = true;
                return ToolEffect::FocusQuickNoteOsk;
            }
            ToolHit::OrbNewWs => {
                self.orb_expanded = false;
                focus_trailing_empty_workspace(niri);
            }
            ToolHit::WinSplitPreset { win_id, pct } => {
                self.win_menu = None;
                let prop = tb520fu_sys::config::effective_preset_pct_with_gaps(
                    pct,
                    self.last_aspect_locked,
                    self.last_screen_w as f64,
                    self.last_screen_h as f64,
                    self.last_gaps,
                    self.last_outer_flush,
                );
                apply_split_preset_for_window(niri, win_id, prop);
            }
            ToolHit::WinMoveToTiling(win_id) => {
                self.win_menu = None;
                move_window_to_tiling_id(win_id);
            }
            ToolHit::WinCenter(win_id) => {
                self.win_menu = None;
                center_window_id(win_id);
            }
            ToolHit::WinClose(win_id) => {
                self.win_menu = None;
                close_window(win_id);
            }
            ToolHit::AnnotToolSelect(tool) => {
                self.annot_tool = tool;
            }
            ToolHit::AnnotColor(ci) => {
                self.annot_color_idx = ci;
            }
            ToolHit::AnnotWidth(wi) => {
                self.annot_width_idx = wi;
            }
            ToolHit::AnnotUndo => {
                self.annot_items.pop();
            }
            ToolHit::AnnotClear => {
                self.annot_items.clear();
            }
            ToolHit::AnnotCopy => {
                self.pending_annot_export = PendingAnnotExport::CopyClipboard;
            }
            ToolHit::AnnotSave => {
                self.pending_annot_export = PendingAnnotExport::SaveFile;
            }
            ToolHit::CaptionsTogglePause => {
                self.captions_paused = !self.captions_paused;
                if self.captions_paused {
                    self.asr.stop();
                } else if self.captions_enabled_prev {
                    self.caption_status = None;
                    self.asr.start("system");
                }
            }
            ToolHit::CaptionsClose => {
                let off_prefs = ShellPrefs {
                    live_captions: false,
                    ..Default::default()
                };
                let _ = self.poll_asr(&off_prefs);
                return ToolEffect::CloseLiveCaptions;
            }

            ToolHit::AnnotClose => self.close_annotation(),
        }
        ToolEffect::None
    }
}
