// SPDX-License-Identifier: MIT
use serde::{Deserialize, Serialize};
use tiny_skia::Color;

/// Straight (non-premultiplied) RGBA color in sRGB space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const TRANSPARENT: Self = Self { r: 0, g: 0, b: 0, a: 0 };
    pub const WHITE: Self = Self { r: 255, g: 255, b: 255, a: 255 };
    pub const BLACK: Self = Self { r: 0, g: 0, b: 0, a: 255 };

    #[inline]
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    #[inline]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    #[inline]
    pub fn rgba_f(r: u8, g: u8, b: u8, alpha: f32) -> Self {
        let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
        Self { r, g, b, a }
    }

    #[inline]
    pub const fn hex(rgb: u32) -> Self {
        Self {
            r: ((rgb >> 16) & 0xFF) as u8,
            g: ((rgb >> 8) & 0xFF) as u8,
            b: (rgb & 0xFF) as u8,
            a: 255,
        }
    }

    #[inline]
    pub fn with_alpha(self, alpha: f32) -> Self {
        Self {
            a: ((self.a as f32) * alpha.clamp(0.0, 1.0)).round() as u8,
            ..self
        }
    }

    #[inline]
    pub fn to_vec4(self) -> [f32; 4] {
        [
            (self.r as f32) / 255.0,
            (self.g as f32) / 255.0,
            (self.b as f32) / 255.0,
            (self.a as f32) / 255.0,
        ]
    }

    #[inline]
    pub fn lerp(self, other: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        let inv = 1.0 - t;
        Self {
            r: (self.r as f32 * inv + other.r as f32 * t).round() as u8,
            g: (self.g as f32 * inv + other.g as f32 * t).round() as u8,
            b: (self.b as f32 * inv + other.b as f32 * t).round() as u8,
            a: (self.a as f32 * inv + other.a as f32 * t).round() as u8,
        }
    }

    #[inline]
    pub fn to_skia(self) -> Color {
        Color::from_rgba8(self.r, self.g, self.b, self.a)
    }
}

/// 3-Tier Liquid Glass + OriginOS/ColorOS 4 skins (`glass-dark`, `glass-light`, `solid-dark`, `solid-light`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Skin {
    #[default]
    GlassDark,
    GlassLight,
    SolidDark,
    SolidLight,
}

impl Skin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GlassDark => "glass-dark",
            Self::GlassLight => "glass-light",
            Self::SolidDark => "solid-dark",
            Self::SolidLight => "solid-light",
        }
    }

    pub fn from_name(s: &str) -> Self {
        match s {
            "glass-light" => Self::GlassLight,
            "solid-dark" => Self::SolidDark,
            "solid-light" => Self::SolidLight,
            _ => Self::GlassDark,
        }
    }

    pub fn is_light(self) -> bool {
        matches!(self, Self::GlassLight | Self::SolidLight)
    }

    pub fn is_glass(self) -> bool {
        matches!(self, Self::GlassDark | Self::GlassLight)
    }

    pub fn toggle_night(self) -> Self {
        match self {
            Self::GlassDark => Self::GlassLight,
            Self::GlassLight => Self::GlassDark,
            Self::SolidDark => Self::SolidLight,
            Self::SolidLight => Self::SolidDark,
        }
    }
}

/// System-wide accent color tokens synchronized between `tb520fu-shell`, `tb520fu-osk`, and `tb520fu-settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum AccentColor {
    #[default]
    Blue,
    Indigo,
    Teal,
    Amber,
    Rose,
    Emerald,
}

impl AccentColor {
    pub const ALL: [Self; 6] = [
        Self::Blue,
        Self::Indigo,
        Self::Teal,
        Self::Amber,
        Self::Rose,
        Self::Emerald,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blue => "blue",
            Self::Indigo => "indigo",
            Self::Teal => "teal",
            Self::Amber => "amber",
            Self::Rose => "rose",
            Self::Emerald => "emerald",
        }
    }

    pub fn from_name(s: &str) -> Self {
        match s.trim() {
            "indigo" | "purple" => Self::Indigo,
            "teal" | "cyan" => Self::Teal,
            "amber" | "orange" => Self::Amber,
            "rose" | "pink" | "red" => Self::Rose,
            "emerald" | "green" => Self::Emerald,
            _ => Self::Blue,
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::Blue => 0,
            Self::Indigo => 1,
            Self::Teal => 2,
            Self::Amber => 3,
            Self::Rose => 4,
            Self::Emerald => 5,
        }
    }

    pub fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::Indigo,
            2 => Self::Teal,
            3 => Self::Amber,
            4 => Self::Rose,
            5 => Self::Emerald,
            _ => Self::Blue,
        }
    }

    /// Returns `(acc, acc_press_light, acc_press_dark, acc_ink_light, acc_ink_dark, drawer_dark)`.
    /// Restrained architectural chroma (`C <= 0.042..0.065`) so normal running state
    /// stays quiet and preserves >= 4.7x..18x chroma pop-out for Level-4 alerts (`danger`/`warn`).
    pub fn swatches(self) -> (Rgba, Rgba, Rgba, Rgba, Rgba, Rgba) {
        match self {
            Self::Blue => (
                Rgba::hex(0x4b6a8b),
                Rgba::hex(0x3c5775),
                Rgba::hex(0x6383a6),
                Rgba::hex(0x35506e),
                Rgba::hex(0x9fb8d4),
                Rgba::hex(0xb8cce3),
            ),
            Self::Indigo => (
                Rgba::hex(0x5b608a),
                Rgba::hex(0x494e73),
                Rgba::hex(0x7378a3),
                Rgba::hex(0x454a70),
                Rgba::hex(0xa8add4),
                Rgba::hex(0xc2c6e6),
            ),
            Self::Teal => (
                Rgba::hex(0x3f7572),
                Rgba::hex(0x325e5c),
                Rgba::hex(0x568f8b),
                Rgba::hex(0x2d5957),
                Rgba::hex(0x8ec2be),
                Rgba::hex(0xb0dad7),
            ),
            Self::Amber => (
                Rgba::hex(0x8f6b3e),
                Rgba::hex(0x755630),
                Rgba::hex(0xa88252),
                Rgba::hex(0x6e502b),
                Rgba::hex(0xd4b285),
                Rgba::hex(0xe6cba6),
            ),
            Self::Rose => (
                Rgba::hex(0x8c5260),
                Rgba::hex(0x73414d),
                Rgba::hex(0xa66877),
                Rgba::hex(0x6e3c48),
                Rgba::hex(0xd49aa7),
                Rgba::hex(0xe6b8c3),
            ),
            Self::Emerald => (
                Rgba::hex(0x43735b),
                Rgba::hex(0x355c48),
                Rgba::hex(0x598c72),
                Rgba::hex(0x305743),
                Rgba::hex(0x92c2a9),
                Rgba::hex(0xb3dac6),
            ),
        }
    }
}

/// Full palette tokens derived from `Skin`, including 300px Liquid Glass tint/rim/specular tokens.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub skin: Skin,
    pub light: bool,
    pub glass: bool,
    pub mat: Rgba,
    pub glass_tint: Rgba,
    pub glass_rim: Rgba,
    pub glass_sheen: f32,
    pub hair: Rgba,
    pub key: Rgba,
    pub key_p: Rgba,
    pub fn_key: Rgba,
    pub fn_key_p: Rgba,
    pub lip: Rgba,
    pub lip_p: Rgba,
    pub edge: Rgba,
    pub ink: Rgba,
    pub ink2: Rgba,
    pub ink3: Rgba,
    pub icon: Rgba,
    pub icon2: Rgba,
    pub acc: Rgba,
    pub acc_p: Rgba,
    pub acc_ink: Rgba,
    pub active_drawer_ink: Rgba,
    pub acc_lip: Rgba,
    pub acc_soft: Rgba,
    pub pop: Rgba,
    pub pop_line: Rgba,
    pub card: Rgba,
    pub card_p: Rgba,
    pub chip: Rgba,
    pub sep: Rgba,
    pub sheet: Rgba,
    pub pill_track: Rgba,
    pub pill_fill: Rgba,
    pub pill_fill_ink: Rgba,
    pub danger: Rgba,
    pub ok: Rgba,
    pub warn: Rgba,
    pub press_sinks: bool,
}

impl Palette {
    pub fn for_skin(skin: Skin) -> Self {
        Self::for_skin_and_accent(skin, AccentColor::Blue)
    }

    pub fn for_skin_and_accent(skin: Skin, accent: AccentColor) -> Self {
        let light = skin.is_light();
        let glass = skin.is_glass();
        let (acc, acc_pl, acc_pd, ink_l, ink_d, drawer_d) = accent.swatches();
        // ISA-101 4-tier achromatic neutral bases (`C <= 0.008`, h ~= 250 deg)
        // avoiding #000000 IPS glow (`#121416`, L=0.19) and #FFFFFF glare (`#c8cbcd`, L=0.84),
        // with glare-suppressed `glass_rim <= 0.14` and `glass_sheen = 0.0`.
        let card = match skin {
            Skin::GlassLight => Rgba::rgba_f(232, 235, 238, 0.62),
            Skin::SolidLight => Rgba::hex(0xdcdee0),
            Skin::SolidDark => Rgba::hex(0x1f2224),
            Skin::GlassDark => Rgba::rgba_f(31, 34, 36, 0.66),
        };
        let ink = if light {
            Rgba::hex(0x141619)
        } else if skin == Skin::SolidDark {
            Rgba::hex(0xced1d4)
        } else {
            Rgba::rgba_f(226, 229, 232, 0.96)
        };
        Self {
            skin,
            light,
            glass,
            mat: match skin {
                Skin::GlassLight => Rgba::rgba_f(212, 215, 218, 0.64),
                Skin::SolidLight => Rgba::hex(0xc8cbcd),
                Skin::SolidDark => Rgba::hex(0x121416),
                Skin::GlassDark => Rgba::rgba_f(18, 20, 22, 0.68),
            },
            glass_tint: match skin {
                Skin::GlassLight => Rgba::rgba_f(212, 215, 218, 0.64),
                Skin::GlassDark => Rgba::rgba_f(18, 20, 22, 0.68),
                Skin::SolidLight => Rgba::hex(0xc8cbcd),
                Skin::SolidDark => Rgba::hex(0x121416),
            },
            glass_rim: if light {
                Rgba::rgba_f(20, 24, 30, 0.10)
            } else {
                Rgba::rgba_f(255, 255, 255, 0.08)
            },
            glass_sheen: 0.0,
            hair: match skin {
                Skin::GlassLight => Rgba::rgba_f(20, 24, 30, 0.08),
                Skin::SolidLight => Rgba::rgba_f(20, 24, 30, 0.07),
                Skin::SolidDark => Rgba::rgba_f(255, 255, 255, 0.07),
                Skin::GlassDark => Rgba::rgba_f(255, 255, 255, 0.08),
            },
            key: match skin {
                Skin::GlassLight => Rgba::rgba_f(255, 255, 255, 0.54),
                Skin::SolidLight => Rgba::hex(0xffffff),
                Skin::SolidDark => Rgba::hex(0x4d4d4d),
                Skin::GlassDark => Rgba::rgba_f(255, 255, 255, 0.18),
            },
            key_p: match skin {
                Skin::GlassLight => Rgba::rgba_f(255, 255, 255, 0.18),
                Skin::SolidLight => Rgba::hex(0xbfc5cf),
                Skin::SolidDark => Rgba::hex(0x5c5c5c),
                Skin::GlassDark => Rgba::rgba_f(255, 255, 255, 0.28),
            },
            fn_key: match skin {
                Skin::GlassLight => Rgba::rgba_f(150, 158, 173, 0.40),
                Skin::SolidLight => Rgba::hex(0xbfc5cf),
                Skin::SolidDark => Rgba::hex(0x333333),
                Skin::GlassDark => Rgba::rgba_f(255, 255, 255, 0.09),
            },
            fn_key_p: match skin {
                Skin::GlassLight => Rgba::rgba_f(148, 156, 173, 0.14),
                Skin::SolidLight => Rgba::hex(0x909499),
                Skin::SolidDark => Rgba::hex(0x4d4d4d),
                Skin::GlassDark => Rgba::rgba_f(255, 255, 255, 0.18),
            },
            lip: match skin {
                Skin::SolidLight => Rgba::hex(0xa7a9b0),
                Skin::SolidDark => Rgba::hex(0x131313),
                Skin::GlassLight => Rgba::rgba_f(0, 0, 0, 0.26),
                Skin::GlassDark => Rgba::rgba_f(0, 0, 0, 0.30),
            },
            lip_p: match skin {
                Skin::GlassLight => Rgba::rgba_f(0, 0, 0, 0.09),
                Skin::SolidLight | Skin::SolidDark => Rgba::TRANSPARENT,
                Skin::GlassDark => Rgba::rgba_f(0, 0, 0, 0.10),
            },
            edge: if skin == Skin::SolidDark {
                Rgba::rgba_f(255, 255, 255, 0.05)
            } else if light {
                Rgba::TRANSPARENT
            } else {
                Rgba::rgba_f(255, 255, 255, 0.07)
            },
            ink,
            ink2: if light {
                Rgba::rgba_f(31, 36, 48, 0.42)
            } else {
                Rgba::rgba_f(255, 255, 255, 0.42)
            },
            ink3: if light {
                Rgba::rgba_f(31, 36, 48, 0.64)
            } else {
                Rgba::rgba_f(255, 255, 255, 0.66)
            },
            icon: ink,
            icon2: if light {
                Rgba::hex(0x283040)
            } else {
                Rgba::rgba_f(255, 255, 255, 0.88)
            },
            acc,
            acc_p: if light { acc_pl } else { acc_pd },
            acc_ink: if light { ink_l } else { ink_d },
            // High-contrast active item ink inside Wi-Fi / BT drawers
            active_drawer_ink: if light { ink_l } else { drawer_d },
            acc_lip: match skin {
                Skin::SolidLight => acc.lerp(Rgba::BLACK, 0.62),
                Skin::GlassLight => acc.lerp(Rgba::BLACK, 0.58).with_alpha(0.45),
                _ => acc.lerp(Rgba::BLACK, 0.72).with_alpha(0.55),
            },
            acc_soft: if light {
                acc.with_alpha(0.16)
            } else {
                acc.with_alpha(0.28)
            },
            pop: if light {
                Rgba::hex(0xfcfefd)
            } else if skin == Skin::SolidDark {
                Rgba::hex(0x3e424f)
            } else {
                Rgba::hex(0x3b404e)
            },
            pop_line: if light {
                Rgba::hex(0xc5cbd6)
            } else {
                Rgba::rgba_f(255, 255, 255, 0.14)
            },
            card,
            card_p: match skin {
                Skin::GlassLight => Rgba::rgba_f(255, 255, 255, 0.78),
                Skin::SolidLight => Rgba::hex(0xdfe4ed),
                Skin::SolidDark => Rgba::hex(0x414654),
                Skin::GlassDark => Rgba::rgba_f(255, 255, 255, 0.20),
            },
            chip: match skin {
                Skin::GlassLight => Rgba::rgba_f(0, 0, 0, 0.065),
                Skin::SolidLight => Rgba::hex(0xe4e8f0),
                Skin::SolidDark => Rgba::hex(0x363a46),
                Skin::GlassDark => Rgba::rgba_f(255, 255, 255, 0.13),
            },
            sep: if light {
                Rgba::rgba_f(0, 0, 0, 0.08)
            } else {
                Rgba::rgba_f(255, 255, 255, 0.10)
            },
            sheet: match skin {
                Skin::GlassLight => Rgba::rgba_f(238, 242, 249, 0.88),
                Skin::SolidLight => Rgba::hex(0xf4f6fa),
                Skin::SolidDark => Rgba::hex(0x232731),
                Skin::GlassDark => Rgba::rgba_f(24, 28, 40, 0.86),
            },
            pill_track: if light { Rgba::rgba_f(0, 0, 0, 0.08) } else { card },
            pill_fill: if light {
                Rgba::hex(0xffffff)
            } else {
                Rgba::rgba_f(255, 255, 255, 0.94)
            },
            pill_fill_ink: Rgba::hex(0x1b1f28),
            danger: Rgba::hex(0xff453a),
            ok: Rgba::hex(0x32d74b),
            warn: Rgba::hex(0xff9f0a),
            press_sinks: light,
        }
    }
}

/// Monet palette + top-strip luminance extracted once when the wallpaper is loaded.
#[derive(Debug, Clone, Copy)]
pub struct WallpaperMonet {
    pub accent: Rgba,
    pub bar_glass_dark: Rgba,
    pub bar_glass_light: Rgba,
    pub bar_rim_dark: Rgba,
    pub top_luma: f32,
}

impl Default for WallpaperMonet {
    fn default() -> Self {
        Self::from_accent_and_luma(Rgba::hex(0xe88a48), 0.66)
    }
}

impl WallpaperMonet {
    pub fn from_accent_and_luma(accent: Rgba, top_luma: f32) -> Self {
        let tl = top_luma.clamp(0.0, 1.0);
        // Adapt dark-glass alpha to top-strip brightness so white statusbar ink stays crisp even over bright silver skies
        let dark_alpha = (0.36 + 0.32 * tl).clamp(0.36, 0.68);
        let light_alpha = (0.58 - 0.16 * tl).clamp(0.40, 0.58);
        let bar_glass_dark = Rgba::rgb(12, 16, 26).lerp(accent, 0.20).with_alpha(dark_alpha);
        let bar_glass_light = Rgba::rgb(245, 247, 252).lerp(accent, 0.18).with_alpha(light_alpha);
        let bar_rim_dark = Rgba::WHITE.lerp(accent, 0.35).with_alpha(0.18);
        Self {
            accent,
            bar_glass_dark,
            bar_glass_light,
            bar_rim_dark,
            top_luma: tl,
        }
    }

    /// Extract dominant vibrant hue via a 12-bin chroma-weighted hue histogram (so complementary
    /// hues like warm amber + cool slate never cancel into muddy brown) plus top-strip luminance.
    /// Accepts either RGBA (`stride = 4`, `(r,g,b)` at `[0,1,2]`) or BGRA (`bgra = true`, `(b,g,r)` at `[0,1,2]`).
    pub fn extract(pixels: &[u8], w: usize, h: usize, bgra: bool) -> Self {
        let Some(needed) = w.checked_mul(h).and_then(|px| px.checked_mul(4)) else {
            return Self::default();
        };
        if w == 0 || h == 0 || pixels.len() < needed {
            return Self::default();
        }

        // 1. Top ~4.5% statusbar strip true physical relative luminance
        #[inline]
        fn srgb_u8_to_lin(u: u8) -> f64 {
            let s = (u as f64) / 255.0;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        let top_h = (h / 22).clamp(1, h);
        let sx_top = (w / 96).max(1);
        let sy_top = (top_h / 6).max(1);
        let mut luma_sum = 0.0_f64;
        let mut luma_cnt = 0usize;
        for y in (0..top_h).step_by(sy_top) {
            for x in (0..w).step_by(sx_top) {
                let i = (y * w + x) * 4;
                let (r, g, b) = if bgra {
                    (srgb_u8_to_lin(pixels[i + 2]), srgb_u8_to_lin(pixels[i + 1]), srgb_u8_to_lin(pixels[i]))
                } else {
                    (srgb_u8_to_lin(pixels[i]), srgb_u8_to_lin(pixels[i + 1]), srgb_u8_to_lin(pixels[i + 2]))
                };
                luma_sum += 0.2126 * r + 0.7152 * g + 0.0722 * b;
                luma_cnt += 1;
            }
        }
        let top_luma = if luma_cnt > 0 {
            (luma_sum / (luma_cnt as f64)) as f32
        } else {
            0.5
        };

        // 2. 12-bin hue histogram across entire wallpaper
        let mut bin_w = [0.0_f64; 12];
        let mut bin_rgb = [[0.0_f64; 3]; 12];
        let sx = (w / 64).max(1);
        let sy = (h / 40).max(1);
        for y in (0..h).step_by(sy) {
            for x in (0..w).step_by(sx) {
                let i = (y * w + x) * 4;
                let (r, g, b) = if bgra {
                    (pixels[i + 2] as f32, pixels[i + 1] as f32, pixels[i] as f32)
                } else {
                    (pixels[i] as f32, pixels[i + 1] as f32, pixels[i + 2] as f32)
                };
                let max_c = r.max(g).max(b);
                let min_c = r.min(g).min(b);
                let delta = max_c - min_c;
                let chroma = delta / 255.0;
                let val = max_c / 255.0;
                if chroma < 0.12 || val < 0.12 || val > 0.97 {
                    continue;
                }
                let mut hue = if (max_c - r).abs() < 1e-3 {
                    ((g - b) / delta).rem_euclid(6.0)
                } else if (max_c - g).abs() < 1e-3 {
                    ((b - r) / delta) + 2.0
                } else {
                    ((r - g) / delta) + 4.0
                } * 60.0;
                if hue < 0.0 {
                    hue += 360.0;
                }
                let bin = (((hue / 30.0).floor() as usize) % 12).min(11);
                let wgt = (chroma * chroma * (0.35 + 0.65 * val)) as f64;
                bin_w[bin] += wgt;
                bin_rgb[bin][0] += (r as f64) * wgt;
                bin_rgb[bin][1] += (g as f64) * wgt;
                bin_rgb[bin][2] += (b as f64) * wgt;
            }
        }

        let mut best_bin = 0usize;
        let mut best_score = 0.0_f64;
        for b in 0..12 {
            if bin_w[b] > best_score {
                best_score = bin_w[b];
                best_bin = b;
            }
        }

        let accent = if best_score > 1e-5 {
            let prev = (best_bin + 11) % 12;
            let next = (best_bin + 1) % 12;
            let tw = bin_w[best_bin] + 0.35 * (bin_w[prev] + bin_w[next]);
            let mr = (bin_rgb[best_bin][0] + 0.35 * (bin_rgb[prev][0] + bin_rgb[next][0])) / tw;
            let mg = (bin_rgb[best_bin][1] + 0.35 * (bin_rgb[prev][1] + bin_rgb[next][1])) / tw;
            let mb = (bin_rgb[best_bin][2] + 0.35 * (bin_rgb[prev][2] + bin_rgb[next][2])) / tw;
            Rgba::rgb(
                mr.round().clamp(0.0, 255.0) as u8,
                mg.round().clamp(0.0, 255.0) as u8,
                mb.round().clamp(0.0, 255.0) as u8,
            )
        } else {
            Rgba::hex(0x4b83f2)
        };

        Self::from_accent_and_luma(accent, top_luma)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monet_histogram_preserves_vibrant_hue_without_muddy_cancellation() {
        let (w, h) = (64usize, 40usize);
        let mut img = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                if y < 4 {
                    // Silver top edge (#a8aeb8)
                    img[i..i + 4].copy_from_slice(&[168, 174, 184, 255]);
                } else if x < 38 {
                    // Warm coral-amber feather (#f07838)
                    img[i..i + 4].copy_from_slice(&[240, 120, 56, 255]);
                } else {
                    // Complementary cool slate-blue (#3b6898)
                    img[i..i + 4].copy_from_slice(&[59, 104, 152, 255]);
                }
            }
        }
        let m = WallpaperMonet::extract(&img, w, h, false);
        assert!(m.top_luma > 0.38 && m.top_luma < 0.48, "silver top edge linear EOTF luma (~0.42): {}", m.top_luma);
        assert!(
            m.accent.r > 200 && m.accent.r > m.accent.b + 100,
            "dominant warm coral bin must win cleanly instead of cancelling with blue: {:?}",
            m.accent
        );
    }

    #[test]
    fn monet_extreme_inputs_black_white_gray_low_chroma_and_empty() {
        let def = WallpaperMonet::default();
        assert_eq!(WallpaperMonet::extract(&[], 0, 0, false).accent, def.accent);
        assert_eq!(WallpaperMonet::extract(&[255; 12], 4, 4, false).accent, def.accent);

        let black = vec![0u8; 32 * 32 * 4];
        let mb = WallpaperMonet::extract(&black, 32, 32, false);
        assert_eq!(mb.accent, Rgba::hex(0x4b83f2));
        assert!(mb.top_luma.abs() < 1e-5);

        let white = vec![255u8; 32 * 32 * 4];
        let mw = WallpaperMonet::extract(&white, 32, 32, false);
        assert_eq!(mw.accent, Rgba::hex(0x4b83f2));
        assert!((mw.top_luma - 1.0).abs() < 1e-5);

        let mut gray_and_pastel = vec![0u8; 32 * 32 * 4];
        for i in (0..gray_and_pastel.len()).step_by(4) {
            // chroma = (140 - 120)/255 = 0.078 < 0.12 threshold
            gray_and_pastel[i..i + 4].copy_from_slice(&[140, 130, 120, 255]);
        }
        let mg = WallpaperMonet::extract(&gray_and_pastel, 32, 32, false);
        assert_eq!(mg.accent, Rgba::hex(0x4b83f2));
    }

    #[test]
    fn monet_bgra_vs_rgba_and_single_hue_wraparound() {
        let (w, h) = (32usize, 32usize);
        let mut rgba = vec![0u8; w * h * 4];
        let mut bgra = vec![0u8; w * h * 4];
        for i in 0..(w * h) {
            // Crimson-rose straddling 355..0 deg wraparound (`g < b`, `max == r`)
            rgba[i * 4..i * 4 + 4].copy_from_slice(&[230, 32, 64, 255]);
            bgra[i * 4..i * 4 + 4].copy_from_slice(&[64, 32, 230, 255]);
        }
        let m_rgba = WallpaperMonet::extract(&rgba, w, h, false);
        let m_bgra = WallpaperMonet::extract(&bgra, w, h, true);
        assert_eq!(m_rgba.accent, m_bgra.accent);
        assert!((m_rgba.top_luma - m_bgra.top_luma).abs() < 1e-6);
        assert!(m_rgba.accent.r > 200 && m_rgba.accent.b > m_rgba.accent.g);
    }

    #[test]
    fn monet_huge_dimensions_overflow_guard() {
        let m = WallpaperMonet::extract(&[0u8; 64], usize::MAX / 2, 4, false);
        assert_eq!(m.accent, WallpaperMonet::default().accent);
    }

    #[test]
    fn accent_color_all_variants_aliases_and_indices_roundtrip() {
        for (i, &acc) in AccentColor::ALL.iter().enumerate() {
            assert_eq!(acc.index(), i);
            assert_eq!(AccentColor::from_index(i), acc);
            assert_eq!(AccentColor::from_name(acc.as_str()), acc);
            let (base, pl, pd, il, id, dd) = acc.swatches();
            assert_eq!(base.a, 255);
            assert_ne!(pl, pd);
            assert_ne!(il, id);
            assert_eq!(dd.a, 255);
        }
        assert_eq!(AccentColor::from_index(999), AccentColor::Blue);
        assert_eq!(AccentColor::from_name("  purple "), AccentColor::Indigo);
        assert_eq!(AccentColor::from_name("cyan"), AccentColor::Teal);
        assert_eq!(AccentColor::from_name("orange"), AccentColor::Amber);
        assert_eq!(AccentColor::from_name("pink"), AccentColor::Rose);
        assert_eq!(AccentColor::from_name("green"), AccentColor::Emerald);
        assert_eq!(AccentColor::from_name("nonexistent"), AccentColor::Blue);
    }

    #[test]
    fn skin_and_palette_contrast_and_rgba_math_invariants() {
        fn rel_luma(c: Rgba) -> f64 {
            let lin = |u: u8| {
                let s = (u as f64) / 255.0;
                if s <= 0.04045 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
        }
        for skin in [Skin::GlassDark, Skin::GlassLight, Skin::SolidDark, Skin::SolidLight] {
            assert_eq!(Skin::from_name(skin.as_str()), skin);
            assert_eq!(skin.toggle_night().toggle_night(), skin);
            for acc in AccentColor::ALL {
                let pal = Palette::for_skin_and_accent(skin, acc);
                assert_eq!(pal.light, skin.is_light());
                assert_eq!(pal.glass, skin.is_glass());
                assert_eq!(pal.press_sinks, skin.is_light());
                if !pal.glass {
                    let (l1, l2) = (rel_luma(pal.ink), rel_luma(pal.mat));
                    let ratio = (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05);
                    assert!(ratio > 9.0, "insufficient ink/mat contrast {ratio:.2} on {skin:?}");
                }
            }
        }
        assert_eq!(Rgba::rgba_f(10, 20, 30, -3.0).a, 0);
        assert_eq!(Rgba::rgba_f(10, 20, 30, 9.0).a, 255);
        assert_eq!(Rgba::BLACK.lerp(Rgba::WHITE, -1.0), Rgba::BLACK);
        assert_eq!(Rgba::BLACK.lerp(Rgba::WHITE, 2.0), Rgba::WHITE);
    }

    #[test]
    fn premultiply_and_unpremultiply_rgba_roundtrip_boundaries() {
        for a in [0u32, 1, 2, 63, 127, 128, 254, 255] {
            for c in 0u32..=255 {
                let premul = ((c * a + 127) / 255) as u8;
                assert!((premul as u32) <= a, "premul {premul} exceeded alpha {a}");
                let straight = if a == 0 {
                    0u8
                } else if a == 255 {
                    premul
                } else {
                    (((premul as u32) * 255 + a / 2) / a).min(255) as u8
                };
                if a == 255 {
                    assert_eq!(straight, c as u8);
                } else if a >= 128 {
                    assert!((straight as i32 - c as i32).abs() <= 1);
                }
            }
        }
    }
}
