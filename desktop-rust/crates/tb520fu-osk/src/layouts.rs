// SPDX-License-Identifier: MIT
use serde::{Deserialize, Serialize};
use tb520fu_ui::canvas::RectF;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum KbMode {
    #[default]
    Dock,
    Split,
    Float,
    Side,
}

impl KbMode {
    pub fn from_name(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "split" => Self::Split,
            "float" => Self::Float,
            "side" => Self::Side,
            _ => Self::Dock,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dock => "dock",
            Self::Split => "split",
            Self::Float => "float",
            Self::Side => "side",
        }
    }

    /// True when the side-docked vertical-column keyboard is active (landscape only;
    /// in portrait it automatically falls back to bottom-docked horizontal QWERTY
    /// so the keyboard's short edge always squeezes the tablet's long edge).
    pub fn is_side_landscape(self, portrait: bool) -> bool {
        self == Self::Side && !portrait
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum KbLayout {
    #[default]
    Main,
    Num,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    #[default]
    Zh,
    En,
    Ja,
}

impl Lang {
    pub fn is_cjk(self) -> bool {
        matches!(self, Self::Zh | Self::Ja)
    }

    pub fn next(self) -> Self {
        match self {
            Self::Zh => Self::En,
            Self::En => Self::Zh, // Toggle Zh <-> En directly (most ergonomic on Chinese tablet; Ja reachable in LayoutPicker)
            Self::Ja => Self::Zh,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Char,
    Punct,
    Digit,
    Del,
    Space,
    Enter,
    Shift,
    Sep,
    Sym,
    Num,
    Back,
    Lang,
    List,
}

#[derive(Debug, Clone)]
pub struct KeyDef {
    pub id: &'static str,
    pub k: &'static str,
    pub kind: KeyKind,
    pub x: f32,
    pub w: f32,
    pub row: usize,
    pub row_span: usize,
    pub fn_tint: bool,
    pub send: bool,
    pub ch: &'static str,
    pub rect: RectF,
}

#[derive(Debug, Clone, Copy)]
pub struct KbMetrics {
    pub u: f32,
    pub fs: f32,
    pub band_h: f32,
    pub key_h: f32,
    pub bot_h: f32,
    pub kb_w: f32,
    pub kb_h: f32,
    pub fpad: f32,
    pub surf_w: u32,
    pub surf_h: u32,
    pub portrait: bool,
    pub split_half_frac: f32,
}

impl KbMetrics {
    pub fn compute(mode: KbMode, hadj: f32, screen_w: u32, screen_h: u32) -> Self {
        let sw = (screen_w.max(480)) as f32;
        let sh = (screen_h.max(360)) as f32;
        let portrait = sw < sh;
        let u = (sw.min(sh) / 1003.0).clamp(0.80, 1.25);
        let hadj = hadj.clamp(0.80, 1.25);

        if mode.is_side_landscape(portrait) {
            let kb_w = (358.0 * u * hadj).round().clamp(250.0, 340.0);
            let band_h = (48.0 * u).round();
            let bot_h = (8.0 * u).round();
            // Full height below the 36px TopBar exclusive_zone (`BAR_HEIGHT = 36`)
            let kb_h = (sh - 36.0).max(360.0).round();
            let key_h = (kb_h - band_h - bot_h).max(240.0);
            return Self {
                u,
                fs: 0.84,
                band_h,
                key_h,
                bot_h,
                kb_w,
                kb_h,
                fpad: 0.0,
                surf_w: kb_w as u32,
                surf_h: kb_h as u32,
                portrait,
                split_half_frac: 0.0,
            };
        }

        let (design_w, band, key_h_base, bot, fs) = match mode {
            KbMode::Float => (485.0, 61.0, 279.0 * hadj, 30.0, 0.83),
            KbMode::Split => (
                sw / u,
                76.0,
                (if portrait { 301.0 } else { 296.0 }) * hadj,
                16.0,
                0.94,
            ),
            KbMode::Dock | KbMode::Side => (
                sw / u,
                76.0,
                (if portrait { 301.0 } else { 296.0 }) * hadj,
                16.0,
                1.0,
            ),
        };

        let band_h = (band * u).round();
        let key_h = (key_h_base * u).round();
        let bot_h = (bot * u).round();
        let kb_h = band_h + key_h + bot_h;
        let kb_w = if mode == KbMode::Float {
            (design_w * u).round()
        } else {
            sw
        };
        let fpad = if mode == KbMode::Float { (20.0 * u).round() } else { 0.0 };
        let surf_w = (kb_w + 2.0 * fpad).round() as u32;
        let surf_h = (kb_h + 2.0 * fpad).round() as u32;
        let split_half_frac = if portrait { 258.0 / 640.0 } else { 265.0 / 1024.0 };

        Self {
            u,
            fs,
            band_h,
            key_h,
            bot_h,
            kb_w,
            kb_h,
            fpad,
            surf_w,
            surf_h,
            portrait,
            split_half_frac,
        }
    }

    /// Compute click-through `wl_region` rectangles in surface-local logical coordinates.
    pub fn input_regions(&self, mode: KbMode, split_glass_active: bool, slide_y: f32) -> Vec<RectF> {
        let bx = self.fpad;
        let by = self.fpad + slide_y.max(0.0);
        let bh = (self.kb_h - slide_y.max(0.0)).max(0.0);
        if bh <= 1.0 {
            return Vec::new();
        }
        if mode.is_side_landscape(self.portrait) {
            let sx = (slide_y.max(0.0)) * (self.kb_w / self.kb_h.max(1.0));
            let rw = (self.kb_w - sx).max(0.0);
            if rw <= 1.0 {
                return Vec::new();
            }
            return vec![RectF::new(bx + sx, self.fpad, rw, self.kb_h)];
        }
        if mode == KbMode::Float {
            vec![RectF::new(bx, by, self.kb_w, bh)]
        } else if split_glass_active {
            let half_w = (self.kb_w * self.split_half_frac).ceil();
            let top_h = self.band_h.min(bh);
            let rem_h = (bh - top_h).max(0.0);
            let mut out = vec![RectF::new(bx, by, self.kb_w, top_h)];
            if rem_h > 0.0 {
                out.push(RectF::new(bx, by + top_h, half_w, rem_h));
                out.push(RectF::new(bx + self.kb_w - half_w, by + top_h, half_w, rem_h));
            }
            out
        } else {
            vec![RectF::new(bx, by, self.kb_w, bh)]
        }
    }
}

pub fn hint_for(k: &str, zh: bool) -> Option<&'static str> {
    if zh {
        match k {
            "q" => Some("1"), "w" => Some("2"), "e" => Some("3"), "r" => Some("4"), "t" => Some("5"),
            "y" => Some("6"), "u" => Some("7"), "i" => Some("8"), "o" => Some("9"), "p" => Some("0"),
            "a" => Some("~"), "s" => Some("!"), "d" => Some("@"), "f" => Some("#"), "g" => Some("%"),
            "h" => Some("“"), "j" => Some("”"), "k" => Some("*"), "l" => Some("?"),
            "z" => Some("("), "x" => Some(")"), "c" => Some("-"), "v" => Some("_"), "b" => Some("："),
            "n" => Some("；"), "m" => Some("/"),
            _ => None,
        }
    } else {
        match k {
            "q" => Some("1"), "w" => Some("2"), "e" => Some("3"), "r" => Some("4"), "t" => Some("5"),
            "y" => Some("6"), "u" => Some("7"), "i" => Some("8"), "o" => Some("9"), "p" => Some("0"),
            "a" => Some("~"), "s" => Some("!"), "d" => Some("@"), "f" => Some("#"), "g" => Some("%"),
            "h" => Some("'"), "j" => Some("&"), "k" => Some("*"), "l" => Some("?"),
            "z" => Some("("), "x" => Some(")"), "c" => Some("-"), "v" => Some("_"), "b" => Some(":"),
            "n" => Some(";"), "m" => Some("\\"),
            _ => None,
        }
    }
}

pub fn alternates_for(k: &str, zh: bool) -> Vec<String> {
    let upper = k.to_ascii_uppercase();
    let lower = k.to_string();
    let hint = hint_for(k, zh).unwrap_or("").to_string();
    let mut items = if k == "a" || k == "q" {
        vec![hint, upper, lower]
    } else if k == "l" || k == "p" {
        vec![upper, lower, hint]
    } else {
        vec![upper, hint, lower]
    };
    items.retain(|s| !s.is_empty());
    if !zh {
        let accents: &[&str] = match k {
            "a" => &["à", "á", "â", "ä"],
            "e" => &["è", "é", "ê", "ë"],
            "i" => &["ì", "í", "î", "ï"],
            "o" => &["ò", "ó", "ô", "ö"],
            "u" => &["ù", "ú", "û", "ü"],
            "c" => &["ç"],
            "n" => &["ñ"],
            "y" => &["ÿ"],
            _ => &[],
        };
        for &a in accents {
            items.push(a.to_string());
        }
    }
    items
}

pub const NUM_LIST: &[&str] = &[
    "@", "%", "/", "-", "+", "*", ":", "#", "_", "(", ")", "=", "¥", "$",
];

pub const SYM_CATS: &[(&str, &[&str])] = &[
    (
        "中文",
        &[
            "，", "。", "？", "！", "～", "、", "：", "#", "；", "％", "*", "——", "……", "&", "·",
            "$", "（", "）", "‘", "’", "“", "”", "［", "］", "『", "』", "〔", "〕", "{", "}",
            "【", "】", "¥", "￡", "‖", "〖", "〗", "《", "》", "「", "」", "｜", "〈", "〉",
        ],
    ),
    (
        "英文",
        &[
            "!", "@", "#", "$", "%", "^", "&", "*", "(", ")", "-", "_", "=", "+", "[", "]", "{",
            "}", "\\", "|", ";", ":", "'", "\"", ",", ".", "<", ">", "/", "?", "~", "`",
        ],
    ),
    (
        "网络",
        &[
            ".", ":", "/", "@", "-", "_", "http://", "https://", "www.", ".com", ".cn", ".net",
            ".org", ".io", "ssh://",
        ],
    ),
    (
        "数学",
        &[
            "+", "−", "×", "÷", "=", "≠", "≈", "±", "≤", "≥", "<", ">", "%", "‰", "√", "∞", "∑",
            "∏", "∫", "∠", "⊥", "∥", "∵", "∴", "°", "′", "″", "π", "∈", "∉", "⊆", "∪", "∩",
        ],
    ),
    (
        "序号",
        &[
            "①", "②", "③", "④", "⑤", "⑥", "⑦", "⑧", "⑨", "⑩", "⑴", "⑵", "⑶", "⑷", "⑸", "⑹", "⑺",
            "⑻", "⑼", "⑽", "Ⅰ", "Ⅱ", "Ⅲ", "Ⅳ", "Ⅴ", "Ⅵ", "Ⅶ", "Ⅷ", "Ⅸ", "Ⅹ",
        ],
    ),
    (
        "箭头",
        &[
            "←", "↑", "→", "↓", "↖", "↗", "↘", "↙", "↔", "↕", "⇐", "⇒", "⇑", "⇓", "⇔", "⟵", "⟶",
            "➜", "➔", "↩", "↪", "⤴", "⤵",
        ],
    ),
    (
        "特殊",
        &[
            "★", "☆", "○", "●", "◎", "◇", "◆", "□", "■", "△", "▲", "※", "§", "№", "♪", "♫", "✓",
            "✗", "℃", "℉", "©", "®", "™", "€", "…", "·", "–",
        ],
    ),
];

pub const EMOJI_CATS: &[(&str, &str)] = &[
    ("最近", "😂🙏👍😊❤️🤣😭😘🥰👌🎉🔥😅🤔😁👏💪🙌😎🥳😴🤗😋🌹☕🍜🚗✅"),
    ("表情", "😀😃😄😁😆😅🤣😂🙂🙃😉😊😇🥰😍🤩😘😗😚😋😛😜🤪😝🤑🤗🤭🤫🤔🤐🤨😐😑😶😏😒🙄😬😌😔😪🤤😴😷🤒🤕🤢🤮🥵🥶🥴😵🤯🤠🥳😎🤓🧐😕😟🙁😮😯😲😳🥺😢😭😱😤😡😠👋🤚✋👌✌️🤞👍👎✊👊👏🙌🤝🙏💪"),
    ("自然", "🐶🐱🐭🐹🐰🦊🐻🐼🐨🐯🦁🐮🐷🐸🐵🐔🐧🐦🐤🦆🦅🦉🐺🐴🦄🐝🦋🐢🐍🐙🦀🐬🐳🦈🌸🌹🌻🌲🍀🍁🌙⭐☀️🌈❄️"),
    ("美食", "🍏🍎🍐🍊🍋🍌🍉🍇🍓🍒🍑🥭🍍🥝🍅🥑🥦🍄🍞🥐🧀🥚🍳🥓🥩🍗🍔🍟🍕🌭🥪🌮🍜🍲🍛🍣🍱🥟🍤🍙🍚🍧🍨🍦🍰🎂🍮🍭🍬🍫🍿🍩🍪☕🍵🧋🥤🍺🍻🥂🍷"),
    ("活动", "⚽🏀🏈⚾🎾🏐🏉🎱🏓🏸🥅⛳🏹🎣🥊🎿🏂🏋️🏊🚴🎮🕹️🎲🧩🎯🎳🎸🎹🎺🎻🥁🎤🎧🎬🎨"),
    ("物品", "⌚📱💻⌨️🖥️🖨️🖱️💾📷📸📹🎥📞📺⏰⏳🔋🔌💡🔦💰💳💎🔧🔨⚙️🧰🔑🚪🎁🎈📦📝📚📖🔖🔗📎✂️📌📍"),
];

const QWERTY: [&str; 26] = [
    "q", "w", "e", "r", "t", "y", "u", "i", "o", "p", "a", "s", "d", "f", "g", "h", "j", "k", "l",
    "z", "x", "c", "v", "b", "n", "m",
];

#[allow(clippy::too_many_arguments)]
fn mk(
    id: &'static str,
    k: &'static str,
    kind: KeyKind,
    x: f32,
    w: f32,
    row: usize,
    row_span: usize,
    fn_tint: bool,
    send: bool,
    ch: &'static str,
) -> KeyDef {
    KeyDef {
        id,
        k,
        kind,
        x,
        w,
        row,
        row_span,
        fn_tint,
        send,
        ch,
        rect: RectF::default(),
    }
}

fn sep_key(zh: bool, ja: bool, x: f32, w: f32) -> KeyDef {
    if ja {
        mk("chouon", "chouon", KeyKind::Punct, x, w, 2, 1, true, false, "ー")
    } else if zh {
        mk("sep", "sep", KeyKind::Sep, x, w, 2, 1, true, false, "")
    } else {
        mk("shift", "shift", KeyKind::Shift, x, w, 2, 1, true, false, "")
    }
}

fn comma_ch(zh: bool, ja: bool) -> &'static str {
    if ja { "、" } else if zh { "，" } else { "," }
}

fn period_ch(zh: bool) -> &'static str {
    if zh { "。" } else { "." }
}

/// Build positioned `KeyDef` list in keyboard-body-local coordinates (`x` in `0..kb_w`, `y` in `band_h..band_h+key_h`).
pub fn build_keys(mode: KbMode, layout: KbLayout, lang: Lang, m: &KbMetrics) -> Vec<KeyDef> {
    let zh = lang.is_cjk();
    let ja = lang == Lang::Ja;
    if mode.is_side_landscape(m.portrait) && layout == KbLayout::Main {
        // 5-column vertical QWERTY filling the right-edge exclusive_zone:
        // Col 0 (outer): 1..9, 0 (`sd1..sd9, sd0` — types digits normally; selects IME candidates / pages while composing)
        // Col 1: Q..P (10) | Col 2: A..L (9) | Col 3: Sep/Shift + Z..M + Sym + 123 (10)
        // Col 4: Del + Comma + Space + Period + Lang + Enter (weighted vertical heights)
        let pad_x = (5.0 * m.u).round();
        let pad_y = (6.0 * m.u).round();
        let gap_x = (4.0 * m.u).round();
        let gap_y = (5.0 * m.u).round();
        let col_weights = [0.86_f32, 1.0, 1.0, 1.0, 1.0];
        let cols = col_weights.len();
        let total_col_wt: f32 = col_weights.iter().sum();
        let avail_w = (m.kb_w - 2.0 * pad_x - ((cols - 1) as f32) * gap_x).max(120.0);
        let usable_h = (m.key_h - 2.0 * pad_y).max(120.0);
        let mut out = Vec::with_capacity(46);

        let mut col_xs = [0.0_f32; 5];
        let mut col_ws = [0.0_f32; 5];
        let mut acc_x = pad_x;
        for i in 0..cols {
            let w = (avail_w * (col_weights[i] / total_col_wt)).max(22.0);
            col_xs[i] = acc_x;
            col_ws[i] = w;
            acc_x += w + gap_x;
        }

        let mut push_col = |col_idx: usize, items: Vec<(KeyDef, f32)>| {
            let cx = col_xs[col_idx];
            let cw = col_ws[col_idx];
            let n = items.len();
            let total_gap = if n > 1 { ((n - 1) as f32) * gap_y } else { 0.0 };
            let total_w: f32 = items.iter().map(|(_, wt)| *wt).sum();
            let avail_h = (usable_h - total_gap).max(1.0);
            let mut y = m.band_h + pad_y;
            for (mut kd, wt) in items {
                let h = avail_h * (wt / total_w);
                kd.rect = RectF::new(cx, y, cw, h);
                out.push(kd);
                y += h + gap_y;
            }
        };

        // Col 0 (outermost column left of Q..P): 1..9, 0 (`sd1..sd9, sd0`)
        const SIDE_DIGS: [(&str, &str); 10] = [
            ("sd1", "1"),
            ("sd2", "2"),
            ("sd3", "3"),
            ("sd4", "4"),
            ("sd5", "5"),
            ("sd6", "6"),
            ("sd7", "7"),
            ("sd8", "8"),
            ("sd9", "9"),
            ("sd0", "0"),
        ];
        push_col(
            0,
            SIDE_DIGS
                .iter()
                .map(|&(id, dc)| (mk(id, id, KeyKind::Digit, 0.0, 0.0, 0, 1, true, false, dc), 1.0))
                .collect(),
        );

        // Col 1: Q..P
        push_col(
            1,
            QWERTY[0..10]
                .iter()
                .map(|&k| (mk(k, k, KeyKind::Char, 0.0, 0.0, 1, 1, false, false, ""), 1.0))
                .collect(),
        );
        // Col 2: A..L
        push_col(
            2,
            QWERTY[10..19]
                .iter()
                .map(|&k| (mk(k, k, KeyKind::Char, 0.0, 0.0, 2, 1, false, false, ""), 1.0))
                .collect(),
        );
        // Col 3: Sep/Shift + Z..M + Sym + 123
        let mut col3 = Vec::with_capacity(10);
        col3.push((sep_key(zh, ja, 0.0, 0.0), 1.0));
        for &k in &QWERTY[19..26] {
            col3.push((mk(k, k, KeyKind::Char, 0.0, 0.0, 3, 1, false, false, ""), 1.0));
        }
        col3.push((mk("sym", "sym", KeyKind::Sym, 0.0, 0.0, 3, 1, true, false, ""), 1.0));
        col3.push((mk("123", "123", KeyKind::Num, 0.0, 0.0, 3, 1, true, false, ""), 1.0));
        push_col(3, col3);

        // Col 4: Del + Comma + Space + Period + Lang + Enter
        push_col(
            4,
            vec![
                (mk("del", "del", KeyKind::Del, 0.0, 0.0, 4, 1, true, false, ""), 1.3),
                (mk("comma", "comma", KeyKind::Punct, 0.0, 0.0, 4, 1, false, false, comma_ch(zh, ja)), 0.9),
                (mk("space", "space", KeyKind::Space, 0.0, 0.0, 4, 1, false, false, " "), 3.2),
                (mk("period", "period", KeyKind::Punct, 0.0, 0.0, 4, 1, false, false, period_ch(zh)), 0.9),
                (mk("lang", "lang", KeyKind::Lang, 0.0, 0.0, 4, 1, true, false, ""), 1.0),
                (mk("enter", "enter", KeyKind::Enter, 0.0, 0.0, 4, 1, true, true, ""), 2.0),
            ],
        );
        return out;
    }

    if mode.is_side_landscape(m.portrait) && layout == KbLayout::Num {
        // Dedicated 4-column × 7-row vertical Numpad & math strip for `KbMode::Side` (`~328 × 833 px`)
        let pad_x = (6.0 * m.u).round();
        let pad_y = (7.0 * m.u).round();
        let gap_x = (5.0 * m.u).round();
        let gap_y = (6.0 * m.u).round();
        let cols = 4usize;
        let cw = ((m.kb_w - 2.0 * pad_x - ((cols - 1) as f32) * gap_x) / (cols as f32)).max(24.0);
        let usable_h = (m.key_h - 2.0 * pad_y).max(70.0);
        let row_wts = [0.88_f32, 1.05, 1.05, 1.05, 1.02, 0.88, 1.07];
        let total_wt: f32 = row_wts.iter().sum();
        let total_gap_y = ((row_wts.len() - 1) as f32) * gap_y;
        let avail_h = (usable_h - total_gap_y).max(28.0);

        let rows: [[KeyDef; 4]; 7] = [
            [
                mk("plus", "plus", KeyKind::Digit, 0.0, 0.0, 0, 1, true, false, "+"),
                mk("minus", "minus", KeyKind::Digit, 0.0, 0.0, 0, 1, true, false, "-"),
                mk("mul", "mul", KeyKind::Digit, 0.0, 0.0, 0, 1, true, false, "*"),
                mk("div", "div", KeyKind::Digit, 0.0, 0.0, 0, 1, true, false, "/"),
            ],
            [
                mk("d1", "d1", KeyKind::Digit, 0.0, 0.0, 1, 1, false, false, "1"),
                mk("d2", "d2", KeyKind::Digit, 0.0, 0.0, 1, 1, false, false, "2"),
                mk("d3", "d3", KeyKind::Digit, 0.0, 0.0, 1, 1, false, false, "3"),
                mk("del", "del", KeyKind::Del, 0.0, 0.0, 1, 1, true, false, ""),
            ],
            [
                mk("d4", "d4", KeyKind::Digit, 0.0, 0.0, 2, 1, false, false, "4"),
                mk("d5", "d5", KeyKind::Digit, 0.0, 0.0, 2, 1, false, false, "5"),
                mk("d6", "d6", KeyKind::Digit, 0.0, 0.0, 2, 1, false, false, "6"),
                mk("dot", "dot", KeyKind::Digit, 0.0, 0.0, 2, 1, true, false, "."),
            ],
            [
                mk("d7", "d7", KeyKind::Digit, 0.0, 0.0, 3, 1, false, false, "7"),
                mk("d8", "d8", KeyKind::Digit, 0.0, 0.0, 3, 1, false, false, "8"),
                mk("d9", "d9", KeyKind::Digit, 0.0, 0.0, 3, 1, false, false, "9"),
                mk("at", "at", KeyKind::Digit, 0.0, 0.0, 3, 1, true, false, "@"),
            ],
            [
                mk("lparen", "lparen", KeyKind::Digit, 0.0, 0.0, 4, 1, true, false, "("),
                mk("d0", "d0", KeyKind::Digit, 0.0, 0.0, 4, 1, false, false, "0"),
                mk("rparen", "rparen", KeyKind::Digit, 0.0, 0.0, 4, 1, true, false, ")"),
                mk("eq", "eq", KeyKind::Digit, 0.0, 0.0, 4, 1, true, false, "="),
            ],
            [
                mk("colon", "colon", KeyKind::Digit, 0.0, 0.0, 5, 1, true, false, ":"),
                mk("under", "under", KeyKind::Digit, 0.0, 0.0, 5, 1, true, false, "_"),
                mk("hash", "hash", KeyKind::Digit, 0.0, 0.0, 5, 1, true, false, "#"),
                mk("pct", "pct", KeyKind::Digit, 0.0, 0.0, 5, 1, true, false, "%"),
            ],
            [
                mk("back", "back", KeyKind::Back, 0.0, 0.0, 6, 1, true, false, ""),
                mk("sym", "sym", KeyKind::Sym, 0.0, 0.0, 6, 1, true, false, ""),
                mk("space", "space", KeyKind::Space, 0.0, 0.0, 6, 1, true, false, " "),
                mk("enter", "enter", KeyKind::Enter, 0.0, 0.0, 6, 1, true, true, ""),
            ],
        ];

        let mut out = Vec::with_capacity(28);
        let mut y = m.band_h + pad_y;
        for (ri, row) in rows.into_iter().enumerate() {
            let rh = avail_h * (row_wts[ri] / total_wt);
            for (ci, mut kd) in row.into_iter().enumerate() {
                let x = pad_x + (ci as f32) * (cw + gap_x);
                kd.rect = RectF::new(x, y, cw, rh);
                out.push(kd);
            }
            y += rh + gap_y;
        }
        return out;
    }

    let (mut defs, cw, ch, ry, kh): (Vec<KeyDef>, f32, f32, [f32; 4], f32) = if layout == KbLayout::Num {
        let mut l = Vec::new();
        let xs = [195.0, 409.0, 623.0];
        const DIGS: [(&str, &str); 9] = [
            ("d1", "1"), ("d2", "2"), ("d3", "3"),
            ("d4", "4"), ("d5", "5"), ("d6", "6"),
            ("d7", "7"), ("d8", "8"), ("d9", "9"),
        ];
        l.push(mk("list", "list", KeyKind::List, 8.0, 179.0, 0, 3, true, false, ""));
        for (idx, &(id, dc)) in DIGS.iter().enumerate() {
            l.push(mk(id, id, KeyKind::Digit, xs[idx % 3], 206.0, idx / 3, 1, false, false, dc));
        }
        l.push(mk("del", "del", KeyKind::Del, 837.0, 179.0, 0, 1, true, false, ""));
        l.push(mk("dot", "dot", KeyKind::Digit, 837.0, 179.0, 1, 1, true, false, "."));
        l.push(mk("at", "at", KeyKind::Digit, 837.0, 179.0, 2, 1, true, false, "@"));
        l.push(mk("sym", "sym", KeyKind::Sym, 8.0, 179.0, 3, 1, true, false, ""));
        l.push(mk("back", "back", KeyKind::Back, 195.0, 129.0, 3, 1, true, false, ""));
        l.push(mk("d0", "d0", KeyKind::Digit, 332.0, 360.0, 3, 1, false, false, "0"));
        l.push(mk("space", "space", KeyKind::Space, 700.0, 129.0, 3, 1, true, false, " "));
        l.push(mk("enter", "enter", KeyKind::Enter, 837.0, 179.0, 3, 1, true, false, ""));
        (l, 1024.0, 222.0, [4.0, 60.0, 116.0, 172.0], 50.0)
    } else if mode == KbMode::Float {
        let mut l = Vec::new();
        for (i, &k) in QWERTY[0..10].iter().enumerate() {
            l.push(mk(k, k, KeyKind::Char, 5.0 + 36.0 * (i as f32), 30.0, 0, 1, false, false, ""));
        }
        for (i, &k) in QWERTY[10..19].iter().enumerate() {
            l.push(mk(k, k, KeyKind::Char, 23.0 + 36.0 * (i as f32), 30.0, 1, 1, false, false, ""));
        }
        l.push(sep_key(zh, ja, 5.0, 48.0));
        for (i, &k) in QWERTY[19..26].iter().enumerate() {
            l.push(mk(k, k, KeyKind::Char, 59.0 + 36.0 * (i as f32), 30.0, 2, 1, false, false, ""));
        }
        l.push(mk("del", "del", KeyKind::Del, 311.0, 48.0, 2, 1, true, false, ""));
        l.push(mk("sym", "sym", KeyKind::Sym, 5.0, 48.0, 3, 1, true, false, ""));
        l.push(mk("123", "123", KeyKind::Num, 59.0, 39.0, 3, 1, true, false, ""));
        l.push(mk("comma", "comma", KeyKind::Punct, 104.0, 30.0, 3, 1, false, false, comma_ch(zh, ja)));
        l.push(mk("space", "space", KeyKind::Space, 140.0, 86.0, 3, 1, false, false, " "));
        l.push(mk("period", "period", KeyKind::Punct, 232.0, 30.0, 3, 1, false, false, period_ch(zh)));
        l.push(mk("lang", "lang", KeyKind::Lang, 268.0, 37.0, 3, 1, true, false, ""));
        l.push(mk("enter", "enter", KeyKind::Enter, 311.0, 48.0, 3, 1, true, true, ""));
        (l, 364.0, 210.0, [3.0, 57.0, 111.0, 165.0], 44.0)
    } else if mode == KbMode::Split {
        let mut l = Vec::new();
        let p = 46.0;
        let w = 42.0;
        for (i, &k) in QWERTY[0..5].iter().enumerate() {
            l.push(mk(k, k, KeyKind::Char, 8.0 + p * (i as f32), w, 0, 1, false, false, ""));
        }
        for (i, &k) in QWERTY[5..10].iter().enumerate() {
            l.push(mk(k, k, KeyKind::Char, 790.0 + p * (i as f32), w, 0, 1, false, false, ""));
        }
        for (i, &k) in QWERTY[10..15].iter().enumerate() {
            l.push(mk(k, k, KeyKind::Char, 29.0 + p * (i as f32), w, 1, 1, false, false, ""));
        }
        // Right half includes duplicate ergonomic 'g' (`g2`), matching OriginOS split pad!
        let right_r1 = [("g2", "g"), ("h", "h"), ("j", "j"), ("k", "k"), ("l", "l")];
        for (i, &(id, k)) in right_r1.iter().enumerate() {
            l.push(mk(id, k, KeyKind::Char, 767.0 + p * (i as f32), w, 1, 1, false, false, ""));
        }
        l.push(sep_key(zh, ja, 8.0, 63.0));
        for (i, &k) in QWERTY[19..23].iter().enumerate() {
            l.push(mk(k, k, KeyKind::Char, 75.0 + p * (i as f32), w, 2, 1, false, false, ""));
        }
        // Right half includes duplicate ergonomic 'v' (`v2`)
        let right_r2 = [("v2", "v"), ("b", "b"), ("n", "n"), ("m", "m")];
        for (i, &(id, k)) in right_r2.iter().enumerate() {
            l.push(mk(id, k, KeyKind::Char, 769.0 + p * (i as f32), w, 2, 1, false, false, ""));
        }
        l.push(mk("del", "del", KeyKind::Del, 953.0, 63.0, 2, 1, true, false, ""));
        l.push(mk("sym", "sym", KeyKind::Sym, 8.0, 64.0, 3, 1, true, false, ""));
        l.push(mk("123", "123", KeyKind::Num, 76.0, 42.0, 3, 1, true, false, ""));
        l.push(mk("comma", "comma", KeyKind::Punct, 122.0, 44.0, 3, 1, false, false, comma_ch(zh, ja)));
        l.push(mk("space", "space", KeyKind::Space, 170.0, 86.0, 3, 1, false, false, " "));
        l.push(mk("space2", "space", KeyKind::Space, 768.0, 88.0, 3, 1, false, false, " "));
        l.push(mk("period", "period", KeyKind::Punct, 860.0, 42.0, 3, 1, false, false, period_ch(zh)));
        l.push(mk("lang", "lang", KeyKind::Lang, 906.0, 42.0, 3, 1, true, false, ""));
        l.push(mk("enter", "enter", KeyKind::Enter, 952.0, 64.0, 3, 1, true, true, ""));

        if m.portrait {
            for d in &mut l {
                if d.x >= 512.0 {
                    d.x -= 384.0;
                }
            }
            (l, 640.0, 222.0, [4.0, 60.0, 116.0, 172.0], 50.0)
        } else {
            (l, 1024.0, 222.0, [4.0, 60.0, 116.0, 172.0], 50.0)
        }
    } else if m.portrait {
        let mut l = Vec::new();
        for (i, &k) in QWERTY[0..10].iter().enumerate() {
            l.push(mk(k, k, KeyKind::Char, 8.0 + 64.0 * (i as f32), 56.0, 0, 1, false, false, ""));
        }
        for (i, &k) in QWERTY[10..19].iter().enumerate() {
            l.push(mk(k, k, KeyKind::Char, 36.0 + 64.0 * (i as f32), 56.0, 1, 1, false, false, ""));
        }
        l.push(sep_key(zh, ja, 8.0, 84.0));
        for (i, &k) in QWERTY[19..26].iter().enumerate() {
            l.push(mk(k, k, KeyKind::Char, 100.0 + 64.0 * (i as f32), 56.0, 2, 1, false, false, ""));
        }
        l.push(mk("del", "del", KeyKind::Del, 548.0, 84.0, 2, 1, true, false, ""));
        if zh {
            l.push(mk("sym", "sym", KeyKind::Sym, 8.0, 84.0, 3, 1, true, false, ""));
            l.push(mk("123", "123", KeyKind::Num, 100.0, 59.0, 3, 1, true, false, ""));
        } else {
            l.push(mk("sym", "sym", KeyKind::Sym, 8.0, 38.0, 3, 1, true, false, ""));
            l.push(mk("123", "123", KeyKind::Num, 54.0, 38.0, 3, 1, true, false, ""));
            l.push(mk("at", "at", KeyKind::Punct, 100.0, 59.0, 3, 1, false, false, "@"));
        }
        l.push(mk("comma", "comma", KeyKind::Punct, 167.0, 59.0, 3, 1, false, false, comma_ch(zh, ja)));
        l.push(mk("space", "space", KeyKind::Space, 234.0, 172.0, 3, 1, false, false, " "));
        l.push(mk("period", "period", KeyKind::Punct, 414.0, 59.0, 3, 1, false, false, period_ch(zh)));
        l.push(mk("lang", "lang", KeyKind::Lang, 481.0, 59.0, 3, 1, true, false, ""));
        l.push(mk("enter", "enter", KeyKind::Enter, 548.0, 84.0, 3, 1, true, true, ""));
        (l, 640.0, 206.0, [4.0, 56.0, 108.0, 160.0], 46.0)
    } else {
        let mut l = Vec::new();
        for (i, &k) in QWERTY[0..10].iter().enumerate() {
            let x = if i == 0 {
                8.0
            } else if i == 9 {
                924.0
            } else {
                108.0 + 102.0 * ((i - 1) as f32)
            };
            let w = if i == 0 || i == 9 { 92.0 } else { 94.0 };
            l.push(mk(k, k, KeyKind::Char, x, w, 0, 1, false, false, ""));
        }
        for (i, &k) in QWERTY[10..19].iter().enumerate() {
            l.push(mk(k, k, KeyKind::Char, 57.0 + 102.0 * (i as f32), 94.0, 1, 1, false, false, ""));
        }
        l.push(sep_key(zh, ja, 8.0, 143.0));
        for (i, &k) in QWERTY[19..26].iter().enumerate() {
            l.push(mk(k, k, KeyKind::Char, 159.0 + 102.0 * (i as f32), 94.0, 2, 1, false, false, ""));
        }
        l.push(mk("del", "del", KeyKind::Del, 873.0, 143.0, 2, 1, true, false, ""));
        if zh {
            l.push(mk("sym", "sym", KeyKind::Sym, 8.0, 143.0, 3, 1, true, false, ""));
            l.push(mk("123", "123", KeyKind::Num, 159.0, 94.0, 3, 1, true, false, ""));
        } else {
            l.push(mk("sym", "sym", KeyKind::Sym, 8.0, 67.0, 3, 1, true, false, ""));
            l.push(mk("123", "123", KeyKind::Num, 83.0, 68.0, 3, 1, true, false, ""));
            l.push(mk("at", "at", KeyKind::Punct, 159.0, 94.0, 3, 1, false, false, "@"));
        }
        l.push(mk("comma", "comma", KeyKind::Punct, 261.0, 94.0, 3, 1, false, false, comma_ch(zh, ja)));
        l.push(mk("space", "space", KeyKind::Space, 363.0, 298.0, 3, 1, false, false, " "));
        l.push(mk("period", "period", KeyKind::Punct, 669.0, 94.0, 3, 1, false, false, period_ch(zh)));
        l.push(mk("lang", "lang", KeyKind::Lang, 771.0, 94.0, 3, 1, true, false, ""));
        l.push(mk("enter", "enter", KeyKind::Enter, 873.0, 143.0, 3, 1, true, true, ""));
        (l, 1024.0, 222.0, [4.0, 60.0, 116.0, 172.0], 50.0)
    };

    let sx = m.kb_w / cw;
    let sy = m.key_h / ch;
    for d in &mut defs {
        let top = m.band_h + ry[d.row] * sy;
        let span_end_row = (d.row + d.row_span - 1).min(3);
        let h = (ry[span_end_row] + kh - ry[d.row]) * sy;
        d.rect = RectF::new(d.x * sx, top, d.w * sx, h);
    }
    defs
}

/// Shared `KbMode::Side` Symbols subpanel geometry (`render_symbols` & `tap_symbols` stay 1:1 aligned).
#[derive(Debug, Clone, Copy)]
pub struct SideSymbolsGeom {
    /// 4×2 top header pills: `0..7` = `SYM_CATS`, `7` = `锁定` toggle.
    pub cat_rects: [RectF; 8],
    pub grid_rect: RectF,
    pub cols: usize,
    pub cw: f32,
    pub ch: f32,
    /// Bottom 4-button action bar: `[返回, 空格, 退格, 回车]`.
    pub bot_rects: [RectF; 4],
}

impl SideSymbolsGeom {
    pub fn compute(m: &KbMetrics, sym_cat: usize) -> Self {
        let u = m.u;
        let inset = 8.0 * u;
        let full_w = (m.kb_w - 2.0 * inset).max(120.0);
        let cat_gap_x = 5.0 * u;
        let cat_gap_y = 4.0 * u;
        let cat_h = 33.0 * u;
        let cat_w = (full_w - 3.0 * cat_gap_x) / 4.0;
        let cat_y0 = m.band_h + 5.0 * u;
        let cat_y1 = cat_y0 + cat_h + cat_gap_y;
        let mut cat_rects = [RectF::default(); 8];
        for (i, slot) in cat_rects.iter_mut().enumerate() {
            let c = (i % 4) as f32;
            let y = if i < 4 { cat_y0 } else { cat_y1 };
            *slot = RectF::new(inset + c * (cat_w + cat_gap_x), y, cat_w, cat_h);
        }

        let bot_h = 46.0 * u;
        let bot_y = m.kb_h - m.bot_h - bot_h;
        let bot_gap = 5.0 * u;
        let wts = [1.0_f32, 1.32, 0.92, 1.04];
        let wt_sum: f32 = wts.iter().sum();
        let avail_bw = (full_w - 3.0 * bot_gap).max(80.0);
        let mut bot_rects = [RectF::default(); 4];
        let mut bx = inset;
        for i in 0..4 {
            let bw = avail_bw * (wts[i] / wt_sum);
            bot_rects[i] = RectF::new(bx, bot_y, bw, bot_h);
            bx += bw + bot_gap;
        }

        let grid_top = cat_y1 + cat_h + 6.0 * u;
        let grid_h = (bot_y - 6.0 * u - grid_top).max(52.0 * u);
        let grid_rect = RectF::new(inset, grid_top, full_w, grid_h);
        let cols = if sym_cat == 2 { 3 } else { 5 };
        let cw = full_w / (cols as f32);
        let ch = 52.0 * u;

        Self {
            cat_rects,
            grid_rect,
            cols,
            cw,
            ch,
            bot_rects,
        }
    }
}

/// Shared `KbMode::Side` Emoji subpanel geometry (`render_emoji` & `tap_emoji`).
#[derive(Debug, Clone, Copy)]
pub struct SideEmojiGeom {
    pub grid_rect: RectF,
    pub cols: usize,
    pub cw: f32,
    pub ch: f32,
    pub cat_track_rect: RectF,
    pub cat_w: f32,
    pub back_rect: RectF,
    pub del_rect: RectF,
}

impl SideEmojiGeom {
    pub fn compute(m: &KbMetrics) -> Self {
        let u = m.u;
        let inset = 8.0 * u;
        let full_w = (m.kb_w - 2.0 * inset).max(120.0);
        let act_h = 42.0 * u;
        let act_y = m.kb_h - m.bot_h - act_h;
        let act_gap = 6.0 * u;
        let half_w = (full_w - act_gap) * 0.5;
        let back_rect = RectF::new(inset, act_y, half_w, act_h);
        let del_rect = RectF::new(inset + half_w + act_gap, act_y, half_w, act_h);

        let cat_h = 35.0 * u;
        let cat_y = act_y - 5.0 * u - cat_h;
        let cat_track_rect = RectF::new(inset, cat_y, full_w, cat_h);
        let cat_w = full_w / (EMOJI_CATS.len() as f32);

        let grid_top = m.band_h + 6.0 * u;
        let grid_h = (cat_y - 6.0 * u - grid_top).max(54.0 * u);
        let grid_rect = RectF::new(inset, grid_top, full_w, grid_h);
        let cols = 5usize;
        let cw = full_w / (cols as f32);
        let ch = 54.0 * u;

        Self {
            grid_rect,
            cols,
            cw,
            ch,
            cat_track_rect,
            cat_w,
            back_rect,
            del_rect,
        }
    }
}

/// Shared `KbMode::Side` Candidates subpanel geometry (`render_candidates_panel` & `tap_candidates`).
#[derive(Debug, Clone, Copy)]
pub struct SideCandidatesGeom {
    pub grid_rect: RectF,
    pub cols: usize,
    pub cw: f32,
    pub ch: f32,
    pub bot_rects: [RectF; 3],
}

impl SideCandidatesGeom {
    pub fn compute(m: &KbMetrics) -> Self {
        let u = m.u;
        let inset = 8.0 * u;
        let full_w = (m.kb_w - 2.0 * inset).max(120.0);
        let bot_h = 44.0 * u;
        let bot_y = m.kb_h - m.bot_h - bot_h;
        let bot_gap = 6.0 * u;
        let bw = (full_w - 2.0 * bot_gap) / 3.0;
        let bot_rects = [
            RectF::new(inset, bot_y, bw, bot_h),
            RectF::new(inset + bw + bot_gap, bot_y, bw, bot_h),
            RectF::new(inset + 2.0 * (bw + bot_gap), bot_y, bw, bot_h),
        ];

        let grid_top = m.band_h + 6.0 * u;
        let grid_h = (bot_y - 6.0 * u - grid_top).max(56.0 * u);
        let grid_rect = RectF::new(inset, grid_top, full_w, grid_h);
        let cols = 3usize;
        let cw = full_w / (cols as f32);
        let ch = 56.0 * u;

        Self {
            grid_rect,
            cols,
            cw,
            ch,
            bot_rects,
        }
    }
}

/// Shared Toolbox grid geometry (`render_toolbox` & `tap_toolbox`), capping tile height in `KbMode::Side`.
pub fn toolbox_cell_geom(
    m: &KbMetrics,
    is_float: bool,
    is_side: bool,
    tile_count: usize,
) -> (f32, f32, f32, usize, f32, f32) {
    let u = m.u;
    let inset = 12.5 * u;
    let gap = if is_side { 9.0 * u } else { 12.0 * u };
    let top_y = m.band_h + 6.0 * u;
    let cols = if is_side {
        2
    } else if is_float {
        4
    } else {
        6
    };
    let grid_w = (m.kb_w - 2.0 * inset).max(80.0);
    let grid_h = (m.kb_h - top_y - m.bot_h).max(80.0);
    let cw = (grid_w - ((cols - 1) as f32) * gap) / (cols as f32);
    let rows = (tile_count.max(1) + cols - 1) / cols;
    let raw_ch = (grid_h - ((rows - 1) as f32) * gap) / (rows as f32);
    let ch = if is_side { raw_ch.min(78.0 * u) } else { raw_ch };
    (inset, gap, top_y, cols, cw, ch)
}

/// Shared LayoutPicker card geometry (`render_layout_picker` & `tap_layout_picker`).
pub fn layout_picker_rects(m: &KbMetrics, is_side: bool) -> ([RectF; 5], f32, [RectF; 4]) {
    let u = m.u;
    let inset = if is_side { 10.0 * u } else { 16.0 * u };
    let gap = if is_side { 8.0 * u } else { 12.0 * u };
    let w = (m.kb_w - 2.0 * inset).max(120.0);
    let row1_y = m.band_h + 36.0 * u;

    if is_side {
        let ch = 60.0 * u;
        let cw3 = (w - 2.0 * gap) / 3.0;
        let cw2 = (w - gap) * 0.5;
        let r1_b = row1_y + ch + gap;
        let lang_rects = [
            RectF::new(inset, row1_y, cw3, ch),
            RectF::new(inset + cw3 + gap, row1_y, cw3, ch),
            RectF::new(inset + 2.0 * (cw3 + gap), row1_y, cw3, ch),
            RectF::new(inset, r1_b, cw2, ch),
            RectF::new(inset + cw2 + gap, r1_b, cw2, ch),
        ];
        let mode_title_y = r1_b + ch + 14.0 * u;
        let m_y0 = mode_title_y + 28.0 * u;
        let m_y1 = m_y0 + ch + gap;
        let mode_rects = [
            RectF::new(inset, m_y0, cw2, ch),
            RectF::new(inset + cw2 + gap, m_y0, cw2, ch),
            RectF::new(inset, m_y1, cw2, ch),
            RectF::new(inset + cw2 + gap, m_y1, cw2, ch),
        ];
        (lang_rects, mode_title_y, mode_rects)
    } else {
        let ch = 74.0 * u;
        let cw1 = (w - 4.0 * gap) / 5.0;
        let mut lang_rects = [RectF::default(); 5];
        for (i, slot) in lang_rects.iter_mut().enumerate() {
            *slot = RectF::new(inset + (i as f32) * (cw1 + gap), row1_y, cw1, ch);
        }
        let mode_title_y = row1_y + 78.0 * u + 8.0 * u;
        let row2_y = row1_y + 78.0 * u + 36.0 * u;
        let cw2 = (w - 3.0 * gap) / 4.0;
        let mut mode_rects = [RectF::default(); 4];
        for (i, slot) in mode_rects.iter_mut().enumerate() {
            *slot = RectF::new(inset + (i as f32) * (cw2 + gap), row2_y, cw2, ch);
        }
        (lang_rects, mode_title_y, mode_rects)
    }
}

/// Shared Feedback subpanel geometry (`feedback_vol_rect`, `render_feedback`, `tap_feedback`).
#[derive(Debug, Clone, Copy)]
pub struct FeedbackPanelGeom {
    pub vol_title_rect: RectF,
    pub vol_rect: RectF,
    pub style_title_rect: RectF,
    pub style_track_rect: RectF,
    pub style_rects: [RectF; 3],
}

impl FeedbackPanelGeom {
    pub fn compute(m: &KbMetrics) -> Self {
        let u = m.u;
        let inset = 16.0 * u;
        let col_w = (m.kb_w - 2.0 * inset).max(120.0);
        let vol_title_rect = RectF::new(inset, m.band_h + 12.0 * u, col_w, 26.0 * u);
        let vol_rect = RectF::new(inset, m.band_h + 44.0 * u, col_w, 54.0 * u);
        let style_title_rect = RectF::new(inset, m.band_h + 104.0 * u, col_w, 24.0 * u);
        let style_y = m.band_h + 132.0 * u;
        let style_track_rect = RectF::new(inset, style_y, col_w, 54.0 * u);
        let sw = (col_w - 16.0 * u) / 3.0;
        let mut style_rects = [RectF::default(); 3];
        for (i, slot) in style_rects.iter_mut().enumerate() {
            *slot = RectF::new(
                inset + 4.0 * u + (i as f32) * (sw + 4.0 * u),
                style_y + 4.0 * u,
                sw,
                46.0 * u,
            );
        }
        Self {
            vol_title_rect,
            vol_rect,
            style_title_rect,
            style_track_rect,
            style_rects,
        }
    }
}

/// Shared TextEdit subpanel geometry (`edit_trackpad_rect`, `render_text_edit`, `tap_text_edit`).
#[derive(Debug, Clone, Copy)]
pub struct TextEditPanelGeom {
    pub pad_rect: RectF,
    pub cross_rects: [RectF; 7],
    pub bot_rects: [RectF; 5],
}

impl TextEditPanelGeom {
    pub const CROSS_GRID: [(usize, usize); 7] = [
        (0, 0),
        (1, 0),
        (2, 0),
        (0, 1),
        (1, 1),
        (2, 1),
        (1, 2),
    ];

    pub fn compute(m: &KbMetrics, stacked: bool) -> Self {
        let u = m.u;
        let inset = 12.5 * u;
        let gap = 12.0 * u;
        let row_h = 58.0 * u;
        let top_y = m.band_h + 6.0 * u;
        let area_w = (m.kb_w - 2.0 * inset).max(120.0);
        let area_h = (m.kb_h - top_y - m.bot_h).max(120.0);
        let act_w = (area_w - 4.0 * gap) / 5.0;
        let pw = if stacked { area_w } else { 3.0 * act_w + 2.0 * gap };
        let ph = if stacked {
            (area_h - row_h - 2.0 * gap) * 0.48
        } else {
            area_h - row_h - gap
        };
        let pad_rect = RectF::new(inset, top_y, pw, ph);

        let cross_x = if stacked { inset } else { pad_rect.x + pad_rect.w + gap };
        let cross_y = if stacked { pad_rect.y + pad_rect.h + gap } else { top_y };
        let cross_w = if stacked { area_w } else { inset + area_w - cross_x };
        let cross_h = pad_rect.h;
        let bw = (cross_w - 20.0 * u) / 3.0;
        let bh = (cross_h - 20.0 * u) / 3.0;
        let mut cross_rects = [RectF::default(); 7];
        for (i, &(c, r)) in Self::CROSS_GRID.iter().enumerate() {
            cross_rects[i] = RectF::new(
                cross_x + (c as f32) * (bw + 10.0 * u),
                cross_y + (r as f32) * (bh + 10.0 * u),
                bw,
                bh,
            );
        }

        let bot_y = top_y + area_h - row_h;
        let mut bot_rects = [RectF::default(); 5];
        for (i, slot) in bot_rects.iter_mut().enumerate() {
            *slot = RectF::new(inset + (i as f32) * (act_w + gap), bot_y, act_w, row_h);
        }
        Self {
            pad_rect,
            cross_rects,
            bot_rects,
        }
    }
}

/// Shared `Dock`/`Split`/`Float` Symbols subpanel geometry (`render_symbols` & `tap_symbols`).
#[derive(Debug, Clone, Copy)]
pub struct DockSymbolsGeom {
    pub grid_rect: RectF,
    pub cols: usize,
    pub cw: f32,
    pub ch: f32,
    pub right_rects: [RectF; 3],
    pub back_rect: RectF,
    pub cat_track_rect: RectF,
    pub cat_w: f32,
    pub lock_rect: RectF,
}

impl DockSymbolsGeom {
    pub fn compute(m: &KbMetrics, is_float: bool, sym_cat: usize) -> Self {
        let u = m.u;
        let inset = 12.5 * u;
        let gap = 10.0 * u;
        let row_h = 56.0 * u;
        let top_y = m.band_h + 6.0 * u;
        let bar_y = m.kb_h - m.bot_h - row_h;
        let grid_h = (bar_y - top_y - 10.0 * u).max(54.0 * u);
        let right_w = if is_float { 74.0 * u } else { 108.0 * u };
        let grid_w = (m.kb_w - 2.0 * inset - right_w - gap).max(100.0);
        let grid_rect = RectF::new(inset, top_y, grid_w, grid_h);
        let cols = if is_float { 5 } else if sym_cat == 1 { 11 } else { 10 };
        let cw = grid_w / (cols as f32);
        let ch = grid_h / 3.0;

        let rx = m.kb_w - inset - right_w;
        let rh = (grid_h - 12.0 * u) / 3.0;
        let mut right_rects = [RectF::default(); 3];
        for (i, slot) in right_rects.iter_mut().enumerate() {
            *slot = RectF::new(rx, top_y + (i as f32) * (rh + 6.0 * u), right_w, rh);
        }

        let back_rect = RectF::new(inset, bar_y, 84.0 * u, row_h);
        let mid_x = inset + 92.0 * u;
        let mid_w = (m.kb_w - 2.0 * inset - 192.0 * u).max(70.0);
        let cat_track_rect = RectF::new(mid_x, bar_y, mid_w, row_h);
        let cat_w = mid_w / (SYM_CATS.len() as f32);
        let lock_rect = RectF::new(m.kb_w - inset - 92.0 * u, bar_y, 92.0 * u, row_h);

        Self {
            grid_rect,
            cols,
            cw,
            ch,
            right_rects,
            back_rect,
            cat_track_rect,
            cat_w,
            lock_rect,
        }
    }
}

/// Shared `Dock`/`Split`/`Float` Emoji subpanel geometry (`render_emoji` & `tap_emoji`).
#[derive(Debug, Clone, Copy)]
pub struct DockEmojiGeom {
    pub grid_rect: RectF,
    pub cols: usize,
    pub cw: f32,
    pub ch: f32,
    pub back_rect: RectF,
    pub cat_track_rect: RectF,
    pub cat_w: f32,
    pub del_rect: RectF,
}

impl DockEmojiGeom {
    pub fn compute(m: &KbMetrics, is_float: bool) -> Self {
        let u = m.u;
        let inset = 12.5 * u;
        let row_h = 56.0 * u;
        let top_y = m.band_h + 6.0 * u;
        let bar_y = m.kb_h - m.bot_h - row_h;
        let grid_h = (bar_y - top_y - 10.0 * u).max(56.0 * u);
        let grid_w = (m.kb_w - 2.0 * inset).max(120.0);
        let grid_rect = RectF::new(inset, top_y, grid_w, grid_h);
        let cols = if is_float { 7 } else { 13 };
        let cw = grid_w / (cols as f32);
        let ch = 56.0 * u;

        let back_rect = RectF::new(inset, bar_y, 84.0 * u, row_h);
        let mid_x = inset + 92.0 * u;
        let mid_w = (m.kb_w - 2.0 * inset - 184.0 * u).max(70.0);
        let cat_track_rect = RectF::new(mid_x, bar_y, mid_w, row_h);
        let cat_w = mid_w / (EMOJI_CATS.len() as f32);
        let del_rect = RectF::new(m.kb_w - inset - 84.0 * u, bar_y, 84.0 * u, row_h);

        Self {
            grid_rect,
            cols,
            cw,
            ch,
            back_rect,
            cat_track_rect,
            cat_w,
            del_rect,
        }
    }
}

/// Shared `Dock`/`Split`/`Float` Candidates subpanel geometry (`render_candidates_panel` & `tap_candidates`).
#[derive(Debug, Clone, Copy)]
pub struct DockCandidatesGeom {
    pub grid_rect: RectF,
    pub cols: usize,
    pub cw: f32,
    pub ch: f32,
    pub right_rects: [RectF; 3],
}

impl DockCandidatesGeom {
    pub fn compute(m: &KbMetrics, is_float: bool) -> Self {
        let u = m.u;
        let inset = 12.5 * u;
        let gap = 10.0 * u;
        let top_y = m.band_h + 6.0 * u;
        let area_h = (m.kb_h - top_y - m.bot_h).max(62.0 * u);
        let right_w = if is_float { 78.0 * u } else { 112.0 * u };
        let grid_w = (m.kb_w - 2.0 * inset - right_w - gap).max(100.0);
        let grid_rect = RectF::new(inset, top_y, grid_w, area_h);
        let cols = if is_float { 3 } else { 6 };
        let cw = grid_w / (cols as f32);
        let ch = 62.0 * u;

        let rx = m.kb_w - inset - right_w;
        let rh = (area_h - 16.0 * u) / 3.0;
        let mut right_rects = [RectF::default(); 3];
        for (i, slot) in right_rects.iter_mut().enumerate() {
            *slot = RectF::new(rx, top_y + (i as f32) * (rh + 8.0 * u), right_w, rh);
        }

        Self {
            grid_rect,
            cols,
            cw,
            ch,
            right_rects,
        }
    }
}

/// Shared Clipboard subpanel geometry (`render_clipboard` & `tap_clipboard`).
#[derive(Debug, Clone, Copy)]
pub struct ClipboardPanelGeom {
    pub clear_hit_rect: RectF,
    pub cat_rects: [RectF; 4],
    pub grid_rect: RectF,
    pub cols: usize,
    pub cw: f32,
    pub ch: f32,
    pub gap: f32,
    pub pin_hit_w: f32,
}

impl ClipboardPanelGeom {
    pub fn compute(m: &KbMetrics, single_col: bool) -> Self {
        let u = m.u;
        let inset = 12.5 * u;
        let cat_y = m.band_h + 8.0 * u;
        let cat_gap = 6.0 * u;
        let cw_cat = ((m.kb_w - 2.0 * inset - 3.0 * cat_gap) / 4.0).min(84.0 * u);
        let mut cat_rects = [RectF::default(); 4];
        for (i, slot) in cat_rects.iter_mut().enumerate() {
            *slot = RectF::new(inset + (i as f32) * (cw_cat + cat_gap), cat_y, cw_cat, 36.0 * u);
        }

        let gap = 10.0 * u;
        let grid_y = m.band_h + 54.0 * u;
        let grid_h = (m.kb_h - grid_y - m.bot_h).max(82.0 * u);
        let grid_w = (m.kb_w - 2.0 * inset).max(120.0);
        let grid_rect = RectF::new(inset, grid_y, grid_w, grid_h);
        let cols = if single_col { 1 } else { 3 };
        let cw = (grid_w - ((cols - 1) as f32) * gap) / (cols as f32);
        let ch = 82.0 * u;
        let clear_hit_rect = RectF::new((m.kb_w - 110.0 * u).max(0.0), 0.0, 110.0 * u, m.band_h);

        Self {
            clear_hit_rect,
            cat_rects,
            grid_rect,
            cols,
            cw,
            ch,
            gap,
            pin_hit_w: 46.0 * u,
        }
    }

    pub fn card_local_rect(&self, idx: usize, scroll_y: f32) -> RectF {
        let c = idx % self.cols;
        let r = idx / self.cols;
        RectF::new(
            self.grid_rect.x + (c as f32) * (self.cw + self.gap),
            self.grid_rect.y + (r as f32) * (self.ch + self.gap) - scroll_y,
            self.cw,
            self.ch,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_layout_leaves_center_gap_click_through() {
        let m = KbMetrics::compute(KbMode::Split, 1.0, 1682, 1051);
        let keys = build_keys(KbMode::Split, KbLayout::Main, Lang::Zh, &m);
        let regions = m.input_regions(KbMode::Split, true, 0.0);
        assert_eq!(regions.len(), 3, "band + left half + right half");

        let center_x = m.kb_w * 0.5;
        let mid_y = m.band_h + m.key_h * 0.5;
        assert!(
            !regions.iter().any(|r| r.contains(center_x, mid_y)),
            "center gap of split keyboard must be click-through!"
        );
        for k in &keys {
            let (cx, cy) = k.rect.center();
            assert!(
                regions.iter().any(|r| r.contains(cx, cy)),
                "every split key ({}) must sit inside an active input region",
                k.id
            );
        }
    }

    #[test]
    fn metrics_and_keys_in_bounds_across_modes_orientations_and_hadj() {
        let screens = [(1472, 920), (920, 1472), (2944, 1840), (320, 240)];
        let modes = [KbMode::Dock, KbMode::Split, KbMode::Float, KbMode::Side];
        let layouts = [KbLayout::Main, KbLayout::Num];
        let langs = [Lang::Zh, Lang::En, Lang::Ja];
        for &(sw, sh) in &screens {
            for &hadj in &[0.5_f32, 1.0, 1.5] {
                for &mode in &modes {
                    let m = KbMetrics::compute(mode, hadj, sw, sh);
                    assert!(m.u >= 0.80 && m.u <= 1.25);
                    assert!(m.kb_w > 0.0 && m.kb_h > 0.0 && m.key_h > 0.0 && m.band_h > 0.0);
                    assert!(m.surf_w >= m.kb_w as u32 && m.surf_h >= m.kb_h as u32);
                    assert_eq!(m.portrait, sw.max(480) < sh.max(360));

                    let m_clamped_low = KbMetrics::compute(mode, 0.80, sw, sh);
                    let m_clamped_high = KbMetrics::compute(mode, 1.25, sw, sh);
                    if mode.is_side_landscape(m.portrait) {
                        if hadj < 0.80 {
                            assert_eq!(m.kb_w, m_clamped_low.kb_w);
                        } else if hadj > 1.25 {
                            assert_eq!(m.kb_w, m_clamped_high.kb_w);
                        }
                    } else if hadj < 0.80 {
                        assert_eq!(m.key_h, m_clamped_low.key_h);
                    } else if hadj > 1.25 {
                        assert_eq!(m.key_h, m_clamped_high.key_h);
                    }

                    for &lay in &layouts {
                        for &lang in &langs {
                            let keys = build_keys(mode, lay, lang, &m);
                            assert!(!keys.is_empty());
                            for (i, k) in keys.iter().enumerate() {
                                assert!(k.rect.w > 0.0 && k.rect.h > 0.0, "non-positive key {}", k.id);
                                assert!(
                                    k.rect.x >= -0.5 && k.rect.x + k.rect.w <= m.kb_w + 0.5,
                                    "key {} x out of [0, {}]: {:?}",
                                    k.id,
                                    m.kb_w,
                                    k.rect
                                );
                                assert!(
                                    k.rect.y >= m.band_h - 0.5
                                        && k.rect.y + k.rect.h <= m.band_h + m.key_h + 1.0,
                                    "key {} y out of band..band+key_h: {:?}",
                                    k.id,
                                    k.rect
                                );
                                for (j, other) in keys.iter().enumerate() {
                                    if i != j {
                                        let (cx, cy) = k.rect.center();
                                        assert!(
                                            !other.rect.contains(cx, cy),
                                            "key {} center overlaps {} in {:?}/{:?}/{:?} {}x{}",
                                            k.id,
                                            other.id,
                                            mode,
                                            lay,
                                            lang,
                                            sw,
                                            sh
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn functional_keys_present_and_uniquely_hittable_in_landscape_and_portrait() {
        for &(sw, sh) in &[(1472, 920), (920, 1472)] {
            for &mode in &[KbMode::Dock, KbMode::Split, KbMode::Float, KbMode::Side] {
                for &lang in &[Lang::Zh, Lang::En, Lang::Ja] {
                    let m = KbMetrics::compute(mode, 1.0, sw, sh);
                    let keys = build_keys(mode, KbLayout::Main, lang, &m);
                    for req in ["space", "del", "enter", "lang", "sym", "123"] {
                        let found = keys.iter().find(|k| k.id == req);
                        assert!(found.is_some(), "missing {req} in {mode:?} {lang:?} {sw}x{sh}");
                        let r = found.unwrap().rect;
                        let (cx, cy) = r.center();
                        let hit = keys.iter().find(|k| k.rect.contains(cx, cy)).unwrap();
                        assert_eq!(hit.id, req);
                    }
                    let expected_r2_lead = match lang {
                        Lang::Zh => ("sep", KeyKind::Sep),
                        Lang::En => ("shift", KeyKind::Shift),
                        Lang::Ja => ("chouon", KeyKind::Punct),
                    };
                    assert!(keys
                        .iter()
                        .any(|k| k.id == expected_r2_lead.0 && k.kind == expected_r2_lead.1));
                    if mode == KbMode::Dock && lang == Lang::En {
                        assert!(keys.iter().any(|k| k.id == "at" && k.ch == "@"));
                    }
                    if mode == KbMode::Split {
                        assert!(keys.iter().any(|k| k.id == "space2" && k.kind == KeyKind::Space));
                        assert!(keys.iter().any(|k| k.id == "g2" && k.k == "g"));
                        assert!(keys.iter().any(|k| k.id == "v2" && k.k == "v"));
                    }
                }
            }
        }
    }

    #[test]
    fn split_portrait_wings_respect_center_click_through_gap() {
        let m = KbMetrics::compute(KbMode::Split, 1.0, 920, 1472);
        assert!(m.portrait);
        let keys = build_keys(KbMode::Split, KbLayout::Main, Lang::Zh, &m);
        let regions = m.input_regions(KbMode::Split, true, 0.0);
        assert_eq!(regions.len(), 3);
        let center_x = m.kb_w * 0.5;
        let mid_y = m.band_h + m.key_h * 0.5;
        assert!(!regions.iter().any(|r| r.contains(center_x, mid_y)));
        for k in &keys {
            let (cx, cy) = k.rect.center();
            assert!(
                regions.iter().any(|r| r.contains(cx, cy)),
                "portrait split key {} at ({cx}, {cy}) outside active wings {:?}",
                k.id,
                regions
            );
        }
    }

    #[test]
    fn num_layout_spans_and_digit_mapping() {
        let m = KbMetrics::compute(KbMode::Dock, 1.0, 1472, 920);
        let keys = build_keys(KbMode::Dock, KbLayout::Num, Lang::Zh, &m);
        let list_k = keys.iter().find(|k| k.id == "list").expect("list key");
        let d1_k = keys.iter().find(|k| k.id == "d1").expect("d1 key");
        assert_eq!(list_k.kind, KeyKind::List);
        assert!(list_k.rect.h > d1_k.rect.h * 2.5, "list sidebar spans 3 rows");
        for d in 0..=9 {
            let id = format!("d{d}");
            let expected = d.to_string();
            let kd = keys.iter().find(|k| k.id == id).expect(&id);
            assert_eq!(kd.kind, KeyKind::Digit);
            assert_eq!(kd.ch, expected);
        }
        assert!(keys.iter().any(|k| k.id == "back" && k.kind == KeyKind::Back));
        assert!(keys.iter().any(|k| k.id == "dot" && k.ch == "."));
        assert!(keys.iter().any(|k| k.id == "at" && k.ch == "@"));
    }

    #[test]
    fn input_regions_cover_slide_animation_and_panel_override() {
        let m_split = KbMetrics::compute(KbMode::Split, 1.0, 1472, 920);
        assert!(m_split.input_regions(KbMode::Split, true, m_split.kb_h + 5.0).is_empty());
        assert_eq!(m_split.input_regions(KbMode::Split, false, 0.0).len(), 1);
        let half_slid = m_split.input_regions(KbMode::Split, true, m_split.band_h + 10.0);
        assert_eq!(half_slid.len(), 3);

        let m_float = KbMetrics::compute(KbMode::Float, 1.0, 1472, 920);
        assert!(m_float.fpad > 0.0);
        let r_float = m_float.input_regions(KbMode::Float, false, 0.0);
        assert_eq!(r_float.len(), 1);
        assert_eq!(r_float[0].x, m_float.fpad);
        assert_eq!(r_float[0].y, m_float.fpad);
        assert_eq!(r_float[0].w, m_float.kb_w);
        assert_eq!(r_float[0].h, m_float.kb_h);
    }

    #[test]
    fn hint_for_and_alternates_for_zh_vs_en() {
        assert_eq!(hint_for("q", true), Some("1"));
        assert_eq!(hint_for("h", true), Some("“"));
        assert_eq!(hint_for("h", false), Some("'"));
        assert_eq!(hint_for("b", true), Some("："));
        assert_eq!(hint_for("b", false), Some(":"));
        assert_eq!(hint_for("m", true), Some("/"));
        assert_eq!(hint_for("m", false), Some("\\"));
        assert_eq!(hint_for("unknown", false), None);

        let alts_a_en = alternates_for("a", false);
        assert_eq!(&alts_a_en[0..3], &["~", "A", "a"]);
        assert!(alts_a_en.iter().any(|s| s == "ä"));

        let alts_a_zh = alternates_for("a", true);
        assert_eq!(alts_a_zh, vec!["~", "A", "a"]);

        let alts_p_en = alternates_for("p", false);
        assert_eq!(alts_p_en, vec!["P", "p", "0"]);
    }

    #[test]
    fn lang_cycle_and_punctuation_localization() {
        assert!(Lang::Zh.is_cjk() && Lang::Ja.is_cjk() && !Lang::En.is_cjk());
        assert_eq!(Lang::Zh.next(), Lang::En);
        assert_eq!(Lang::En.next(), Lang::Zh);
        assert_eq!(Lang::Ja.next(), Lang::Zh);
        assert_eq!(KbMode::Dock.as_str(), "dock");
        assert_eq!(KbMode::Split.as_str(), "split");
        assert_eq!(KbMode::Float.as_str(), "float");

        let m = KbMetrics::compute(KbMode::Dock, 1.0, 1472, 920);
        let k_zh = build_keys(KbMode::Dock, KbLayout::Main, Lang::Zh, &m);
        let k_ja = build_keys(KbMode::Dock, KbLayout::Main, Lang::Ja, &m);
        let k_en = build_keys(KbMode::Dock, KbLayout::Main, Lang::En, &m);
        assert_eq!(k_zh.iter().find(|k| k.id == "comma").unwrap().ch, "，");
        assert_eq!(k_zh.iter().find(|k| k.id == "period").unwrap().ch, "。");
        assert_eq!(k_ja.iter().find(|k| k.id == "comma").unwrap().ch, "、");
        assert_eq!(k_ja.iter().find(|k| k.id == "period").unwrap().ch, "。");
        assert_eq!(k_en.iter().find(|k| k.id == "comma").unwrap().ch, ",");
        assert_eq!(k_en.iter().find(|k| k.id == "period").unwrap().ch, ".");
    }

    #[test]
    fn emoji_and_symbol_tables_non_empty() {
        assert!(!NUM_LIST.is_empty());
        for &(name, items) in SYM_CATS {
            assert!(!name.is_empty() && !items.is_empty());
            assert!(items.iter().all(|s| !s.is_empty()));
        }
        for &(name, raw) in EMOJI_CATS {
            assert!(!name.is_empty() && !raw.is_empty());
        }
    }

    #[test]
    fn side_landscape_symbols_and_num_have_natural_button_aspect_ratios() {
        let m = KbMetrics::compute(KbMode::Side, 1.0, 1472, 920);
        assert!(KbMode::Side.is_side_landscape(m.portrait));

        let sg = SideSymbolsGeom::compute(&m, 0);
        let aspect = sg.cw / sg.ch;
        assert!(
            (0.95..=1.65).contains(&aspect),
            "side symbol button aspect ratio must be near-square, got {aspect:.2} ({}x{})",
            sg.cw,
            sg.ch
        );
        for cr in &sg.cat_rects {
            assert!(cr.w >= 60.0, "side category pill too narrow: {}", cr.w);
        }

        let num_keys = build_keys(KbMode::Side, KbLayout::Num, Lang::Zh, &m);
        for d in 0..=9 {
            let id = format!("d{d}");
            let kd = num_keys.iter().find(|k| k.id == id).expect(&id);
            assert!(kd.rect.w >= 60.0 && kd.rect.h <= 140.0);
        }
    }
}
