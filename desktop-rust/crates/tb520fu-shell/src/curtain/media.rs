// SPDX-License-Identifier: MIT
use super::*;

const GAP: f32 = 16.0;
const SLIDER: f32 = 54.0;
const BETWEEN: f32 = 6.0;
const CARD: f32 = 68.0;
pub(super) const HEIGHT: f32 = 2.0 * (GAP + SLIDER) + BETWEEN + CARD;

pub(super) fn render(
    ui: &mut Scope<'_>,
    sys: &SysSnapshot,
    body_clip: RectF,
    area: RectF,
    alpha: f32,
) -> (RectF, RectF, RectF) {
    let (pal, icons) = (ui.pal, ui.icons);
    let mut stack = area.pad_edges(GAP, 0.0, 0.0, 0.0);
    let vol_r = stack.cut_top(SLIDER, BETWEEN);
    let bri_r = stack.cut_top(SLIDER, GAP);
    let mr = stack;
    let vol = vol_r
        .intersect(body_clip)
        .filter(|r| r.h >= 12.0)
        .unwrap_or_default();
    let vol_frac = if sys.muted {
        0.0
    } else {
        (sys.volume_pct as f32) / 100.0
    };
    let vol_lbl = if sys.muted {
        "静音".into()
    } else {
        format!("{}%", sys.volume_pct)
    };
    draw_origin_pill_slider(
        ui.canvas,
        icons,
        ui.text,
        pal,
        vol_r,
        vol_frac,
        if sys.muted { "volume_off" } else { "sound" },
        "",
        &vol_lbl,
        1.0,
    );
    let bri = bri_r
        .intersect(body_clip)
        .filter(|r| r.h >= 12.0)
        .unwrap_or_default();
    draw_origin_pill_slider(
        ui.canvas,
        icons,
        ui.text,
        pal,
        bri_r,
        (sys.brightness_pct as f32) / 100.0,
        "sun",
        "",
        &format!("{}%", sys.brightness_pct),
        1.0,
    );
    let media = mr.intersect(body_clip).unwrap_or_default();
    ui.canvas
        .fill_round_rect(mr, 20.0, pal.card.with_alpha(alpha));

    let art_r = RectF::new(mr.x + 14.0, mr.y + (mr.h - 44.0) * 0.5, 44.0, 44.0);
    let idle_media = sys.media_title.is_empty() && !sys.media_playing;
    if idle_media {
        ui.canvas
            .fill_round_rect(art_r, 12.0, pal.chip.with_alpha(alpha));
        icons.draw(
            ui.canvas,
            "music",
            art_r.inset(12.0, 12.0),
            pal.ink3.with_alpha(alpha),
            1.9,
        );
        ui.text.draw_in_rect(
            ui.canvas,
            "暂无播放",
            RectF::new(art_r.x + 56.0, mr.y, mr.w - 196.0, mr.h),
            14.0,
            FontWeight::Medium,
            pal.ink3.with_alpha(alpha),
            Align::Left,
        );
    } else {
        ui.canvas.fill_v_gradient(
            art_r,
            12.0,
            Rgba::hex(0xa855f7).with_alpha(alpha),
            Rgba::hex(0xec4899).with_alpha(alpha),
        );
        ui.canvas.fill_radial_glow(
            art_r,
            12.0,
            art_r.x + art_r.w * 0.85,
            art_r.y + art_r.h * 0.88,
            art_r.w * 0.85,
            Rgba::hex(0xfb923c).with_alpha(0.75 * alpha),
        );
        icons.draw(
            ui.canvas,
            "music",
            art_r.inset(12.5, 12.5),
            Rgba::WHITE.with_alpha(0.92 * alpha),
            1.9,
        );

        let m_title = if sys.media_title.is_empty() {
            "正在播放"
        } else {
            sys.media_title.as_str()
        };
        let m_sub = if sys.media_artist.is_empty() {
            if sys.media_playing {
                "正在播放"
            } else {
                "已暂停"
            }
        } else {
            sys.media_artist.as_str()
        };
        ui.text.draw_ellipsized(
            ui.canvas,
            m_title,
            RectF::new(art_r.x + 56.0, mr.y + 15.0, mr.w - 196.0, 22.0),
            13.8,
            FontWeight::SemiBold,
            pal.ink.with_alpha(alpha),
            Align::Left,
        );
        ui.text.draw_ellipsized(
            ui.canvas,
            m_sub,
            RectF::new(art_r.x + 56.0, mr.y + 37.0, mr.w - 196.0, 19.0),
            12.0,
            FontWeight::Normal,
            pal.ink3.with_alpha(alpha),
            Align::Left,
        );
    }

    for (mi, (ic, hit, main_btn)) in [
        ("skip_prev", CcHit::MediaPrev, false),
        (
            if sys.media_playing { "pause" } else { "play" },
            CcHit::MediaPlayPause,
            true,
        ),
        ("skip_next", CcHit::MediaNext, false),
    ]
    .into_iter()
    .enumerate()
    {
        let bsz = 34.0_f32;
        let bx = mr.x + mr.w - 122.0 + (mi as f32) * 38.0;
        let br = RectF::new(bx, mr.y + (mr.h - bsz) * 0.5, bsz, bsz);
        if main_btn {
            ui.canvas
                .fill_round_rect(br, 17.0, pal.chip.with_alpha(alpha));
        }
        icons.draw(
            ui.canvas,
            ic,
            br.inset(9.5, 9.5),
            pal.ink.with_alpha(0.92 * alpha),
            1.9,
        );
        ui.register_hit(br, hit);
    }
    (vol, bri, media)
}
