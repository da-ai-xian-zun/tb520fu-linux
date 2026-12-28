// SPDX-License-Identifier: MIT
mod cards;
mod controls;
mod input;
mod labels;
mod layout;
mod scope;
mod scroll;
#[cfg(test)]
mod widget_tests;
pub use cards::{
    clamp_popover_rect, ExpandableHeroCard, ListRowItem, PopoverCard, RowLeading, RowTrailing,
};
pub use controls::{QuickTileOrb, SegmentedTabs, TileState, ToggleSwitch};
pub use input::InlineTextField;
pub use labels::WidgetTextCache;
pub use scope::{HitTable, UiScope};
pub use scroll::KineticScroll;

use std::sync::atomic::{AtomicU64, Ordering};

use cosmic_text::Align;
use tiny_skia::Pixmap;

use crate::canvas::{
    AtlasBank, Canvas, RectF, SdfInstance, MODE_PHOTO_BLIT, MODE_RGBA_ATLAS,
};
use crate::color::{Palette, Rgba};
use crate::svg_icons::IconSet;
use crate::text::{FontWeight, TextEngine};

static NEXT_BITMAP_ID: AtomicU64 = AtomicU64::new(100);

/// OriginOS / ColorOS dual-tone clipped capsule slider (`Pill.qml`):
/// - Background track in `pal.pill_track`
/// - Filled portion (`frac` in `0.0..=1.0`) in `pal.pill_fill`
/// - Icon + label + value text drawn in `pal.ink` over unfilled area and crisp-SDF-clipped in `pal.pill_fill_ink` over filled area!
#[allow(clippy::too_many_arguments)]
pub fn draw_origin_pill_slider(
    canvas: &mut Canvas,
    icons: &IconSet,
    text: &mut TextEngine,
    pal: &Palette,
    rect: RectF,
    frac: f32,
    icon_name: &str,
    title: &str,
    right_label: &str,
    u: f32,
) {
    let frac = frac.clamp(0.0, 1.0);
    let rad = (20.0 * u).min(rect.h * 0.5);

    // 1. Track background
    canvas.fill_round_rect(rect, rad, pal.pill_track);

    // 2. Unclipped base foreground
    draw_pill_foreground(
        canvas,
        icons,
        text,
        rect,
        icon_name,
        title,
        right_label,
        pal.ink,
        pal.ink3,
        u,
    );

    // 3. Analytical SDF-clipped active fill + inverted foreground.
    // Ensure non-zero percentages (`> 0.5%`) start cleanly past the left icon (`min_w >= 2 * rad`)
    // so low values like `10%` never slice the sun/speaker icon vertically in half or clamp SDF corner radius!
    let ic_sz = (21.0 * u).min(rect.h * 0.48);
    let min_w = (15.0 * u + ic_sz + 11.0 * u).max(rad * 2.05).min(rect.w);
    let fill_w = if frac <= 0.005 {
        0.0
    } else {
        (min_w + (rect.w - min_w) * frac).min(rect.w)
    };
    if fill_w > 0.5 {
        let saved_clip = canvas.save_clip();
        let fill_rect = RectF::new(rect.x, rect.y, fill_w, rect.h);
        let r_right = if fill_w >= rect.w - 1.5 {
            rad
        } else {
            (9.0 * u).min(rad)
        };
        let fill_radii = [rad, r_right, r_right, rad];
        canvas.set_clip_round_rect(Some((rect, [rad; 4])));
        canvas.fill_round_rect_corners(fill_rect, fill_radii, pal.pill_fill);

        canvas.set_clip_round_rect(Some((fill_rect, fill_radii)));
        let sub_ink = pal.pill_fill_ink.with_alpha(0.68);
        draw_pill_foreground(
            canvas,
            icons,
            text,
            rect,
            icon_name,
            title,
            right_label,
            pal.pill_fill_ink,
            sub_ink,
            u,
        );
        canvas.restore_clip(saved_clip);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_foreground(
    canvas: &mut Canvas,
    icons: &IconSet,
    text: &mut TextEngine,
    rect: RectF,
    icon_name: &str,
    title: &str,
    right_label: &str,
    fg: Rgba,
    fg_sub: Rgba,
    u: f32,
) {
    let ic_sz = (21.0 * u).min(rect.h * 0.48);
    let ic_x = rect.x + 15.0 * u;
    let ic_y = rect.y + (rect.h - ic_sz) * 0.5;
    icons.draw(canvas, icon_name, RectF::new(ic_x, ic_y, ic_sz, ic_sz), fg, 2.0);

    if !title.is_empty() {
        let tx = ic_x + ic_sz + 9.0 * u;
        let tw = (rect.w - (tx - rect.x) - 56.0 * u).max(0.0);
        text.draw_in_rect(
            canvas,
            title,
            RectF::new(tx, rect.y, tw, rect.h),
            14.0 * u,
            FontWeight::SemiBold,
            fg,
            Align::Left,
        );
    }
    if !right_label.is_empty() {
        let rw = 58.0 * u;
        text.draw_in_rect(
            canvas,
            right_label,
            RectF::new(rect.x + rect.w - rw - 14.0 * u, rect.y, rw, rect.h),
            13.5 * u,
            FontWeight::SemiBold,
            fg_sub,
            Align::Right,
        );
    }
}

/// Decoded RGBA icon/photo uploaded on-demand into GPU VRAM (`tex_rgba` atlas for <=512px icons, `tex_photo` for full-res photos).
#[derive(Clone)]
pub struct BitmapIcon {
    pub id: u64,
    pub pixmap: Pixmap,
}

impl BitmapIcon {
    pub fn from_pixmap(pixmap: Pixmap) -> Self {
        Self {
            id: NEXT_BITMAP_ID.fetch_add(1, Ordering::Relaxed),
            pixmap,
        }
    }

    pub fn from_png_file(path: &std::path::Path) -> Option<Self> {
        Self::from_png_file_max(path, 512)
    }

    pub fn from_png_file_max(path: &std::path::Path, max_dim: u32) -> Option<Self> {
        let file = std::fs::File::open(path).ok()?;
        Self::from_png_reader_max(file, max_dim)
    }

    pub fn from_png_bytes_max(data: &[u8], max_dim: u32) -> Option<Self> {
        Self::from_png_reader_max(std::io::Cursor::new(data), max_dim)
    }

    fn from_png_reader_max<R: std::io::Read>(reader_src: R, max_dim: u32) -> Option<Self> {
        let mut decoder = png::Decoder::new(reader_src);
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info().ok()?;
        let mut buf = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).ok()?;
        let w = info.width;
        let h = info.height;
        if w == 0 || h == 0 || w > 8192 || h > 8192 {
            return None;
        }
        let step = ((w.max(h) + max_dim - 1) / max_dim).max(1);
        let dw = (w / step).max(1);
        let dh = (h / step).max(1);
        let mut pixmap = Pixmap::new(dw, dh)?;
        let dst = pixmap.data_mut();
        let bytes = &buf[..info.buffer_size()];
        for dy in 0..dh {
            let sy = (dy * step).min(h - 1);
            for dx in 0..dw {
                let sx = (dx * step).min(w - 1);
                let si = (sy * w + sx) as usize;
                let di = ((dy * dw + dx) * 4) as usize;
                match info.color_type {
                    png::ColorType::Rgba => {
                        let s = &bytes[si * 4..si * 4 + 4];
                        let a = s[3] as u32;
                        dst[di] = (((s[0] as u32) * a + 127) / 255) as u8;
                        dst[di + 1] = (((s[1] as u32) * a + 127) / 255) as u8;
                        dst[di + 2] = (((s[2] as u32) * a + 127) / 255) as u8;
                        dst[di + 3] = s[3];
                    }
                    png::ColorType::Rgb => {
                        let s = &bytes[si * 3..si * 3 + 3];
                        dst[di] = s[0];
                        dst[di + 1] = s[1];
                        dst[di + 2] = s[2];
                        dst[di + 3] = 255;
                    }
                    png::ColorType::GrayscaleAlpha => {
                        let s = &bytes[si * 2..si * 2 + 2];
                        let a = s[1] as u32;
                        let g = (((s[0] as u32) * a + 127) / 255) as u8;
                        dst[di] = g;
                        dst[di + 1] = g;
                        dst[di + 2] = g;
                        dst[di + 3] = s[1];
                    }
                    png::ColorType::Grayscale => {
                        let g = bytes[si];
                        dst[di] = g;
                        dst[di + 1] = g;
                        dst[di + 2] = g;
                        dst[di + 3] = 255;
                    }
                    _ => return None,
                }
            }
        }
        Some(Self::from_pixmap(pixmap))
    }

    /// Sample the average un-premultiplied RGB color inside a normalized `[0..1]` rectangle
    /// (used for irreversible mosaic redaction blocks over captured screenshots).
    pub fn sample_avg_rgba(&self, nx0: f32, ny0: f32, nx1: f32, ny1: f32) -> Rgba {
        let w = self.pixmap.width();
        let h = self.pixmap.height();
        if w == 0 || h == 0 {
            return Rgba::hex(0x4b5563);
        }
        let x0 = ((nx0.clamp(0.0, 1.0)) * (w as f32)).floor() as u32;
        let y0 = ((ny0.clamp(0.0, 1.0)) * (h as f32)).floor() as u32;
        let x1 = ((nx1.clamp(0.0, 1.0)) * (w as f32)).ceil().max((x0 + 1) as f32) as u32;
        let y1 = ((ny1.clamp(0.0, 1.0)) * (h as f32)).ceil().max((y0 + 1) as f32) as u32;
        let x0 = x0.min(w - 1);
        let y0 = y0.min(h - 1);
        let x1 = x1.min(w);
        let y1 = y1.min(h);

        let data = self.pixmap.data();
        let step_x = ((x1 - x0) / 6).max(1);
        let step_y = ((y1 - y0) / 6).max(1);
        let (mut sr, mut sg, mut sb, mut cnt) = (0u64, 0u64, 0u64, 0u64);
        let mut y = y0;
        while y < y1 {
            let mut x = x0;
            while x < x1 {
                let i = ((y * w + x) * 4) as usize;
                let a = data[i + 3] as u64;
                if a > 0 {
                    sr += (data[i] as u64 * 255) / a;
                    sg += (data[i + 1] as u64 * 255) / a;
                    sb += (data[i + 2] as u64 * 255) / a;
                    cnt += 1;
                }
                x += step_x;
            }
            y += step_y;
        }
        if cnt == 0 {
            Rgba::hex(0x4b5563)
        } else {
            Rgba::rgb(
                (sr / cnt).min(255) as u8,
                (sg / cnt).min(255) as u8,
                (sb / cnt).min(255) as u8,
            )
        }
    }

    pub fn from_photo_file(path: &std::path::Path, max_dim: u32) -> Option<Self> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "png" {
            return Self::from_png_file_max(path, max_dim);
        }
        let data = std::fs::read(path).ok()?;
        let mut dec = zune_jpeg::JpegDecoder::new(&data);
        let pixels = dec.decode().ok()?;
        let (iw, ih) = dec.dimensions()?;
        let w = iw as u32;
        let h = ih as u32;
        if w == 0 || h == 0 {
            return None;
        }
        let bpp = pixels.len() / ((w as usize) * (h as usize));
        if bpp != 3 && bpp != 4 && bpp != 1 {
            return None;
        }
        let step = ((w.max(h) + max_dim - 1) / max_dim).max(1);
        let dw = (w / step).max(1);
        let dh = (h / step).max(1);
        let mut pixmap = Pixmap::new(dw, dh)?;
        let dst = pixmap.data_mut();
        for dy in 0..dh {
            let sy = (dy * step).min(h - 1);
            for dx in 0..dw {
                let sx = (dx * step).min(w - 1);
                let si = ((sy * w + sx) as usize) * bpp;
                let di = ((dy * dw + dx) * 4) as usize;
                if bpp >= 3 {
                    dst[di] = pixels[si];
                    dst[di + 1] = pixels[si + 1];
                    dst[di + 2] = pixels[si + 2];
                    dst[di + 3] = 255;
                } else {
                    let g = pixels[si];
                    dst[di] = g;
                    dst[di + 1] = g;
                    dst[di + 2] = g;
                    dst[di + 3] = 255;
                }
            }
        }
        Some(Self::from_pixmap(pixmap))
    }

    pub fn has_opaque_corners(&self) -> bool {
        let w = self.pixmap.width();
        let h = self.pixmap.height();
        if w < 4 || h < 4 {
            return false;
        }
        let data = self.pixmap.data();
        let alpha_at = |x: u32, y: u32| -> u8 { data[((y * w + x) * 4 + 3) as usize] };
        let corners = [
            alpha_at(1, 1),
            alpha_at(w - 2, 1),
            alpha_at(1, h - 2),
            alpha_at(w - 2, h - 2),
        ];
        corners.into_iter().filter(|&a| a >= 200).count() >= 3
    }

    pub fn draw(&self, canvas: &mut Canvas, bounds: RectF, opacity: f32) {
        self.draw_rounded(canvas, bounds, 0.0, opacity, false);
    }

    pub fn draw_cover(&self, canvas: &mut Canvas, bounds: RectF, opacity: f32) {
        self.draw_rounded(canvas, bounds, 0.0, opacity, true);
    }

    pub fn draw_rounded(&self, canvas: &mut Canvas, bounds: RectF, radius: f32, opacity: f32, cover: bool) {
        if opacity <= 0.0 || bounds.w <= 0.0 || bounds.h <= 0.0 {
            return;
        }
        let iw = self.pixmap.width();
        let ih = self.pixmap.height();
        if iw == 0 || ih == 0 {
            return;
        }

        let pw = bounds.w * canvas.scale;
        let ph = bounds.h * canvas.scale;
        let img_aspect = (iw as f32) / (ih as f32);
        let box_aspect = pw / ph.max(1.0);

        // Compute draw rect + UV sub-rect for contain or cover
        let (draw_rect, uv_sub) = if cover {
            if img_aspect > box_aspect {
                let vis_u = box_aspect / img_aspect;
                let u0 = (1.0 - vis_u) * 0.5;
                (canvas.to_phys_rect(bounds), [u0, 0.0, u0 + vis_u, 1.0])
            } else {
                let vis_v = img_aspect / box_aspect;
                let v0 = (1.0 - vis_v) * 0.5;
                (canvas.to_phys_rect(bounds), [0.0, v0, 1.0, v0 + vis_v])
            }
        } else {
            let sx = pw / (iw as f32);
            let sy = ph / (ih as f32);
            let s = sx.min(sy);
            let dw = (iw as f32) * s;
            let dh = (ih as f32) * s;
            let dx = bounds.x * canvas.scale + (pw - dw) * 0.5;
            let dy = bounds.y * canvas.scale + (ph - dh) * 0.5;
            ([dx, dy, dw, dh], [0.0, 0.0, 1.0, 1.0])
        };

        let rad_phys = [(radius * canvas.scale).max(0.0); 4];

        if iw <= 512 && ih <= 512 {
            let base_uv = {
                let mut bank = AtlasBank::global().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(&uv) = bank.bitmaps.get(&self.id) {
                    uv
                } else {
                    let uv = bank.insert_rgba(iw, ih, self.pixmap.data().to_vec());
                    bank.bitmaps.insert(self.id, uv);
                    uv
                }
            };
            let du = base_uv[2] - base_uv[0];
            let dv = base_uv[3] - base_uv[1];
            let uv = [
                base_uv[0] + du * uv_sub[0],
                base_uv[1] + dv * uv_sub[1],
                base_uv[0] + du * uv_sub[2],
                base_uv[1] + dv * uv_sub[3],
            ];
            canvas.push_instance(SdfInstance {
                rect: draw_rect,
                radii: rad_phys,
                color0: [1.0, 1.0, 1.0, opacity.clamp(0.0, 1.0)],
                uv_rect: uv,
                params: [MODE_RGBA_ATLAS, 0.0, 0.0, 0.0],
                ..Default::default()
            });
        } else {
            AtlasBank::global()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_photo(self.id, iw, ih, self.pixmap.data());
            canvas.push_instance(SdfInstance {
                rect: draw_rect,
                radii: rad_phys,
                color0: [1.0, 1.0, 1.0, opacity.clamp(0.0, 1.0)],
                uv_rect: uv_sub,
                params: [MODE_PHOTO_BLIT, 0.0, 0.0, 0.0],
                ..Default::default()
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::Skin;

    #[test]
    fn origin_pill_slider_clamps_out_of_bounds_drag_and_restores_clip() {
        let mut canvas = Canvas::new(400, 120, 1.5);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin(Skin::GlassDark);
        let parent_clip = (RectF::new(4.0, 4.0, 250.0, 70.0), [10.0; 4]);
        canvas.set_clip_round_rect(Some(parent_clip));
        let expected_clip = canvas.save_clip();

        // Unfilled / negative drag (`<= 0.005`) emits track + single foreground pass without active fill
        draw_origin_pill_slider(
            &mut canvas, &icons, &mut text, &pal,
            RectF::new(10.0, 10.0, 220.0, 48.0), -3.5, "sun", "亮度", "0%", 1.0,
        );
        let n_zero = canvas.instances.len();
        assert!(n_zero >= 2);
        assert_eq!(canvas.save_clip(), expected_clip);

        // Over-drag (`frac = 4.2 > 1.0`) clamps to 100% fill and restores outer clip
        canvas.instances.clear();
        draw_origin_pill_slider(
            &mut canvas, &icons, &mut text, &pal,
            RectF::new(10.0, 10.0, 220.0, 48.0), 4.2, "volume", "音量", "100%", 1.0,
        );
        assert!(canvas.instances.len() > n_zero);
        assert_eq!(canvas.save_clip(), expected_clip);

        // Zero-sized rect must not panic
        draw_origin_pill_slider(
            &mut canvas, &icons, &mut text, &pal,
            RectF::new(0.0, 0.0, 0.0, 0.0), 0.5, "wifi", "无线", "50%", 1.0,
        );
    }

    #[test]
    fn bitmap_icon_png_decode_downscale_and_invalid_bytes() {
        assert!(BitmapIcon::from_png_bytes_max(b"", 512).is_none());
        assert!(BitmapIcon::from_png_bytes_max(b"\x89PNG\r\n\x1a\ncorrupt", 512).is_none());

        let mut png_buf = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_buf, 8, 8);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            let mut raw = vec![0u8; 8 * 8 * 4];
            for i in (0..raw.len()).step_by(4) {
                raw[i..i + 4].copy_from_slice(&[200, 100, 50, 128]);
            }
            w.write_image_data(&raw).unwrap();
        }
        let icon = BitmapIcon::from_png_bytes_max(&png_buf, 4).expect("decode + downscale 8x8 -> 4x4");
        assert_eq!((icon.pixmap.width(), icon.pixmap.height()), (4, 4));
        // Premultiplied R channel: 200 * 128 / 255 ~= 100
        let d = icon.pixmap.data();
        assert!((d[0] as i32 - 100).abs() <= 1 && d[3] == 128);
    }

    #[test]
    fn bitmap_icon_sample_avg_rgba_and_opaque_corners() {
        let mut pm = Pixmap::new(8, 8).unwrap();
        let buf = pm.data_mut();
        for i in (0..buf.len()).step_by(4) {
            // Premultiplied (100, 50, 25, 128) -> unpremultiplied ~(199, 99, 49)
            buf[i..i + 4].copy_from_slice(&[100, 50, 25, 128]);
        }
        let bmp = BitmapIcon::from_pixmap(pm);
        assert!(!bmp.has_opaque_corners()); // alpha 128 < 200
        let avg = bmp.sample_avg_rgba(-2.0, -1.0, 3.0, 5.0);
        assert!((avg.r as i32 - 199).abs() <= 2 && (avg.g as i32 - 99).abs() <= 2);

        let transparent = BitmapIcon::from_pixmap(Pixmap::new(4, 4).unwrap());
        assert_eq!(transparent.sample_avg_rgba(0.2, 0.2, 0.8, 0.8), Rgba::hex(0x4b5563));

        let mut opaque_pm = Pixmap::new(6, 6).unwrap();
        opaque_pm.data_mut().fill(255);
        assert!(BitmapIcon::from_pixmap(opaque_pm).has_opaque_corners());
    }

    #[test]
    fn bitmap_icon_contain_vs_cover_and_photo_slot_routing() {
        let mut canvas = Canvas::new(200, 200, 1.0);
        let small = BitmapIcon::from_pixmap(Pixmap::new(64, 32).unwrap());
        small.draw(&mut canvas, RectF::new(0.0, 0.0, 100.0, 0.0), 1.0);
        small.draw(&mut canvas, RectF::new(0.0, 0.0, 100.0, 100.0), 0.0);
        assert!(canvas.instances.is_empty());

        small.draw(&mut canvas, RectF::new(0.0, 0.0, 100.0, 100.0), 0.8);
        assert_eq!(canvas.instances.last().unwrap().params[0], MODE_RGBA_ATLAS);
        assert_eq!(canvas.instances.last().unwrap().rect, [0.0, 25.0, 100.0, 50.0]); // letterboxed contain

        let large = BitmapIcon::from_pixmap(Pixmap::new(600, 300).unwrap());
        {
            // Keep the transparent fixture out of concurrent wallpaper readbacks.
            // Use the renderer's usual lock order while staging and clearing the photo.
            let _renderer = crate::vk_renderer::VkRenderer::global().map(|vk| vk.lock().unwrap());
            large.draw_cover(&mut canvas, RectF::new(10.0, 20.0, 100.0, 100.0), 1.0);
            AtlasBank::global().lock().unwrap().request_wallpaper_in_photo_slot();
        }
        let inst = canvas.instances.last().unwrap();
        assert_eq!(inst.params[0], MODE_PHOTO_BLIT);
        assert!((inst.uv_rect[0] - 0.25).abs() < 1e-4 && (inst.uv_rect[2] - 0.75).abs() < 1e-4);
    }
}
