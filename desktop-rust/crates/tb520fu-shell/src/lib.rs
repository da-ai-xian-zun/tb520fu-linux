// SPDX-License-Identifier: MIT
pub mod app_menu;
pub mod asr_client;
pub mod app_watch;
pub mod clip_popup;
mod connectivity;
pub mod curtain;
pub mod headless_png;
pub mod ime_popup;
pub mod lan_mouse_bridge;
pub mod lockscreen;
pub mod niri_ipc;
pub mod notifications;
pub mod pam_greetd;
pub mod recorder;
pub mod statusbar;
pub mod stylus_tools;
mod tool_storage;
pub mod sys_state;
pub mod tray;

use tb520fu_osk::layouts::KbMode;
use tb520fu_osk::state::OskState;
use tb520fu_ui::canvas::Canvas;

/// Compute screen-space origin `(ox, oy)` of the embedded in-process Y700 OSK on a full-screen `sw x sh` surface.
pub fn inline_osk_origin(osk: &OskState, sw: f32, sh: f32) -> (f32, f32) {
    let surf_w = osk.metrics.surf_w as f32;
    let surf_h = osk.metrics.surf_h as f32;
    if osk.prefs.mode == KbMode::Float {
        (
            (osk.prefs.float_x as f32).clamp(0.0, (sw - surf_w).max(0.0)),
            (osk.prefs.float_y as f32).clamp(0.0, (sh - surf_h).max(0.0)),
        )
    } else {
        ((sw - surf_w) * 0.5, sh - surf_h)
    }
}

pub fn composite_subcanvas(dst: &mut Canvas, sub: &Canvas, logical_dx: f32, logical_dy: f32) {
    let pdx = logical_dx * dst.scale;
    let pdy = logical_dy * dst.scale;
    for mut inst in sub.instances.iter().cloned() {
        // MODE_CAPSULE_LINE stores `[x0, y0, x1, y1]` in `rect`; all other modes store `[x, y, w, h]`.
        if (inst.params[0] - tb520fu_ui::canvas::MODE_CAPSULE_LINE).abs() < 0.1 {
            inst.rect[0] += pdx;
            inst.rect[1] += pdy;
            inst.rect[2] += pdx;
            inst.rect[3] += pdy;
        } else {
            inst.rect[0] += pdx;
            inst.rect[1] += pdy;
        }
        if inst.clip_rect[2] > 0.0 && inst.clip_rect[3] > 0.0 {
            inst.clip_rect[0] += pdx;
            inst.clip_rect[1] += pdy;
        }
        if (inst.params[0] - tb520fu_ui::canvas::MODE_RADIAL_GLOW).abs() < 0.1 {
            inst.uv_rect[0] += pdx;
            inst.uv_rect[1] += pdy;
        }
        dst.instances.push(inst);
    }
    for b in &sub.blur_rects {
        let mut moved = *b;
        moved.rect.x += logical_dx;
        moved.rect.y += logical_dy;
        dst.blur_rects.push(moved);
    }
}
