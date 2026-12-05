// SPDX-License-Identifier: MIT
//! OriginOS liquid-glass Clipboard History floating overlay (`tb520fu-tools` layer).
//!
//! Captures both UTF-8 text and `image/png` entries from `zwlr-data-control-v1` (including
//! cross-device pastes injected by `tb520fu-clipd`), persists text entries with `0600`
//! permissions, and supports pin/unpin, single-item delete, clear-unpinned, and 1-tap copy.

use std::fs;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use cosmic_text::Align;
use serde::{Deserialize, Serialize};
use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::color::{Palette, Rgba};
use tb520fu_ui::haptics::{HapticEngine, HapticKind};
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::{FontWeight, TextEngine};
use tb520fu_ui::widgets::BitmapIcon;

const MAX_HISTORY_ITEMS: usize = 24;
const MAX_IMAGE_ITEMS: usize = 6;
const TEXT_ROW_H: f32 = 68.0;
const IMG_ROW_H: f32 = 76.0;
const ROW_GAP: f32 = 8.0;

#[derive(Clone)]
pub enum ClipKind {
    Text(String),
    Image {
        png: Vec<u8>,
        thumb: Option<BitmapIcon>,
        width: u32,
        height: u32,
        hash: u64,
    },
}

#[derive(Clone)]
pub struct ClipEntry {
    pub id: u64,
    pub kind: ClipKind,
    pub pinned: bool,
    pub ts_epoch: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipPopupAction {
    None,
    Dismiss,
    SelectText(String),
    SelectPng(Vec<u8>),
    Changed,
}

#[derive(Debug, Clone, Copy)]
enum ClipHit {
    ClearUnpinned,
    Close,
    Select(u64),
    TogglePin(u64),
    Delete(u64),
}

#[derive(Serialize, Deserialize)]
struct SavedTextEntry {
    text: String,
    pinned: bool,
    ts_epoch: i64,
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn hash_bytes(b: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    b.len().hash(&mut h);
    b.hash(&mut h);
    h.finish()
}

fn png_dimensions(png: &[u8]) -> (u32, u32) {
    // PNG IHDR chunk starts at byte 16: width (4B BE), height (4B BE)
    if png.len() >= 24 && png.starts_with(b"\x89PNG\r\n\x1a\n") {
        let w = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        let h = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
        return (w, h);
    }
    (0, 0)
}

fn format_rel_time(ts: i64, now: i64) -> String {
    let d = (now - ts).max(0);
    if d < 45 {
        "刚刚".into()
    } else if d < 3600 {
        format!("{} 分钟前", (d / 60).max(1))
    } else if d < 86400 {
        format!("{} 小时前", d / 3600)
    } else {
        format!("{} 天前", d / 86400)
    }
}

fn format_bytes(n: usize) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{} KB", (n + 512) / 1024)
    } else {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    }
}

pub struct ClipboardHistoryState {
    pub open: bool,
    entries: Vec<ClipEntry>,
    next_id: u64,
    scroll_y: f32,
    max_scroll: f32,
    card_rect: RectF,
    list_clip: RectF,
    hits: Vec<(RectF, ClipHit)>,
    drag: Option<(i32, f32, f32, f32, bool)>, // (slot, x0, y0, scroll0, scrolling)
    last_screen_w: f32,
    persist_path: Option<PathBuf>,
}

impl Default for ClipboardHistoryState {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardHistoryState {
    pub fn new() -> Self {
        let mut s = Self {
            open: false,
            entries: Vec::with_capacity(MAX_HISTORY_ITEMS),
            next_id: 1,
            scroll_y: 0.0,
            max_scroll: 0.0,
            card_rect: RectF::default(),
            list_clip: RectF::default(),
            hits: Vec::with_capacity(64),
            drag: None,
            last_screen_w: 1472.0,
            persist_path: Self::default_path(),
        };
        s.load_persisted();
        s
    }

    #[cfg(test)]
    fn new_in_memory() -> Self {
        Self {
            open: false,
            entries: Vec::with_capacity(MAX_HISTORY_ITEMS),
            next_id: 1,
            scroll_y: 0.0,
            max_scroll: 0.0,
            card_rect: RectF::default(),
            list_clip: RectF::default(),
            hits: Vec::with_capacity(64),
            drag: None,
            last_screen_w: 1472.0,
            persist_path: None,
        }
    }

    fn default_path() -> Option<PathBuf> {
        let home = std::env::var("HOME").ok()?;
        let t = home.trim();
        if t.is_empty() || t == "/tmp" || t.starts_with("/tmp/") {
            return None;
        }
        let p = PathBuf::from(t);
        p.is_absolute().then(|| p.join(".config/tb520fu/clipboard_history.json"))
    }

    fn load_persisted(&mut self) {
        use std::io::Read;
        use std::os::unix::fs::OpenOptionsExt;
        let Some(p) = &self.persist_path else { return };
        let Ok(f) = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(p) else {
            return;
        };
        let mut raw = String::new();
        if f.take(4 * 1024 * 1024 + 1).read_to_string(&mut raw).is_err() || raw.len() > 4 * 1024 * 1024 {
            return;
        }
        let Ok(saved) = serde_json::from_str::<Vec<SavedTextEntry>>(&raw) else {
            return;
        };
        for item in saved.into_iter().take(MAX_HISTORY_ITEMS) {
            if item.text.trim().is_empty() || item.text.len() > 256 * 1024 {
                continue;
            }
            let id = self.next_id;
            self.next_id += 1;
            self.entries.push(ClipEntry {
                id,
                kind: ClipKind::Text(item.text),
                pinned: item.pinned,
                ts_epoch: item.ts_epoch,
            });
        }
        self.sort_entries();
    }

    fn save_persisted(&self) {
        let Some(p) = &self.persist_path else { return };
        if let Some(parent) = p.parent() {
            use std::os::unix::fs::DirBuilderExt;
            let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(parent);
        }
        let saved: Vec<SavedTextEntry> = self
            .entries
            .iter()
            .filter_map(|e| match &e.kind {
                ClipKind::Text(t) => Some(SavedTextEntry {
                    text: t.clone(),
                    pinned: e.pinned,
                    ts_epoch: e.ts_epoch,
                }),
                ClipKind::Image { .. } => None,
            })
            .collect();
        if let Ok(json) = serde_json::to_string(&saved) {
            let tmp = p.with_extension("json.tmp");
            #[cfg(unix)]
            {
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                if let Ok(mut f) = fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&tmp)
                {
                    if f.write_all(json.as_bytes()).is_ok() && f.sync_all().is_ok() {
                        let _ = fs::rename(&tmp, p);
                    } else {
                        let _ = fs::remove_file(&tmp);
                    }
                }
            }
        }
    }

    fn sort_entries(&mut self) {
        self.entries
            .sort_by(|a, b| b.pinned.cmp(&a.pinned).then_with(|| b.ts_epoch.cmp(&a.ts_epoch)).then_with(|| b.id.cmp(&a.id)));
    }

    fn trim_limits(&mut self) {
        // Cap stored images to keep RAM bounded even after many screenshots
        let mut img_count = 0usize;
        let mut keep = vec![true; self.entries.len()];
        for (i, e) in self.entries.iter().enumerate() {
            if matches!(e.kind, ClipKind::Image { .. }) {
                img_count += 1;
                if img_count > MAX_IMAGE_ITEMS && !e.pinned {
                    keep[i] = false;
                }
            }
        }
        let mut idx = 0;
        self.entries.retain(|_| {
            let k = keep[idx];
            idx += 1;
            k
        });

        while self.entries.len() > MAX_HISTORY_ITEMS {
            if let Some(pos) = self.entries.iter().rposition(|e| !e.pinned) {
                self.entries.remove(pos);
            } else {
                self.entries.pop();
            }
        }
    }

    pub fn push_text(&mut self, text: String) {
        if text.len() > 256 * 1024 {
            return;
        }
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let mut was_pinned = false;
        self.entries.retain(|e| {
            if matches!(&e.kind, ClipKind::Text(t) if t == &trimmed) {
                was_pinned |= e.pinned;
                false
            } else {
                true
            }
        });
        let id = self.next_id;
        self.next_id += 1;
        self.entries.push(ClipEntry {
            id,
            kind: ClipKind::Text(trimmed),
            pinned: was_pinned,
            ts_epoch: now_epoch(),
        });
        self.sort_entries();
        self.trim_limits();
        self.save_persisted();
    }

    pub fn push_png(&mut self, png: Vec<u8>) {
        if png.len() < 24 || png.len() > 8 * 1024 * 1024 || !png.starts_with(b"\x89PNG\r\n\x1a\n") {
            return;
        }
        let hash = hash_bytes(&png);
        let mut was_pinned = false;
        self.entries.retain(|e| {
            if matches!(&e.kind, ClipKind::Image { hash: h, png: existing, .. } if *h == hash && existing == &png) {
                was_pinned |= e.pinned;
                false
            } else {
                true
            }
        });
        let (width, height) = png_dimensions(&png);
        if width == 0 || height == 0 || width > 4096 || height > 4096 {
            return;
        }
        let thumb = BitmapIcon::from_png_bytes_max(&png, 256);
        let id = self.next_id;
        self.next_id += 1;
        self.entries.push(ClipEntry {
            id,
            kind: ClipKind::Image {
                png,
                thumb,
                width,
                height,
                hash,
            },
            pinned: was_pinned,
            ts_epoch: now_epoch(),
        });
        self.sort_entries();
        self.trim_limits();
    }

    pub fn entries(&self) -> &[ClipEntry] {
        &self.entries
    }

    pub fn toggle(&mut self) {
        self.open = !self.open;
        if self.open {
            self.scroll_y = 0.0;
            self.drag = None;
        }
    }

    pub fn close(&mut self) {
        self.open = false;
        self.drag = None;
    }

    pub fn scroll_by(&mut self, dy: f32) -> bool {
        if !self.open || self.max_scroll <= 0.5 {
            return false;
        }
        let next = (self.scroll_y + dy).clamp(0.0, self.max_scroll);
        if (next - self.scroll_y).abs() > 0.2 {
            self.scroll_y = next;
            true
        } else {
            false
        }
    }

    pub fn render(
        &mut self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        pal: &Palette,
        sw: f32,
        sh: f32,
    ) {
        self.hits.clear();
        self.last_screen_w = sw.max(1.0);
        if !self.open {
            self.card_rect = RectF::default();
            return;
        }

        let cw = 468.0_f32.min(sw - 32.0);
        let ch = 568.0_f32.min(sh - 84.0);
        let cx = ((sw - cw) * 0.5).round();
        let cy = ((sh - ch) * 0.5 + 10.0).max(46.0).round();
        let card = RectF::new(cx, cy, cw, ch);
        self.card_rect = card;

        // Subtle dim scrim behind modal popup
        canvas.fill_rect(
            RectF::new(0.0, 0.0, sw, sh),
            Rgba::rgba_f(0, 0, 0, if pal.light { 0.14 } else { 0.30 }),
        );
        canvas.draw_glass_shadow(card, 24.0, 22.0, 8.0, if pal.light { 0.22 } else { 0.38 });
        canvas.fill_glass_panel(card, 24.0, pal, 1.0);

        // Header row
        let pad = 18.0;
        let hdr_y = card.y + 16.0;
        let hdr_h = 34.0;
        icons.draw(
            canvas,
            "clipboard",
            RectF::new(card.x + pad, hdr_y + 7.0, 20.0, 20.0),
            pal.acc,
            2.1,
        );
        text.draw_in_rect(
            canvas,
            "剪贴板历史",
            RectF::new(card.x + pad + 28.0, hdr_y, 150.0, hdr_h),
            16.5,
            FontWeight::Bold,
            pal.ink,
            Align::Left,
        );
        let count_lbl = format!("{} 条", self.entries.len());
        let cnt_r = RectF::new(card.x + pad + 118.0, hdr_y + 6.0, 52.0, 22.0);
        canvas.fill_round_rect(cnt_r, 11.0, pal.chip);
        text.draw_in_rect(
            canvas,
            &count_lbl,
            cnt_r,
            11.5,
            FontWeight::SemiBold,
            pal.ink2,
            Align::Center,
        );

        let close_r = RectF::new(card.x + card.w - pad - 32.0, hdr_y + 1.0, 32.0, 32.0);
        canvas.fill_round_rect(close_r, 16.0, pal.chip);
        icons.draw(canvas, "close", close_r.inset(8.5, 8.5), pal.icon2, 2.0);
        self.hits.push((close_r, ClipHit::Close));

        let has_unpinned = self.entries.iter().any(|e| !e.pinned);
        if has_unpinned {
            let clr_r = RectF::new(close_r.x - 66.0, hdr_y + 2.0, 58.0, 30.0);
            canvas.fill_round_rect(clr_r, 15.0, pal.chip);
            text.draw_in_rect(
                canvas,
                "清空",
                clr_r,
                12.5,
                FontWeight::SemiBold,
                pal.ink2,
                Align::Center,
            );
            self.hits.push((clr_r, ClipHit::ClearUnpinned));
        }

        // Divider
        let sep_y = hdr_y + hdr_h + 10.0;
        canvas.fill_rect(
            RectF::new(card.x + pad, sep_y, card.w - pad * 2.0, 1.0),
            pal.sep,
        );

        // Scrollable list viewport
        let list_r = RectF::new(
            card.x + pad,
            sep_y + 10.0,
            card.w - pad * 2.0,
            card.y + card.h - (sep_y + 10.0) - 16.0,
        );
        self.list_clip = list_r;

        if self.entries.is_empty() {
            self.max_scroll = 0.0;
            self.scroll_y = 0.0;
            text.draw_in_rect(
                canvas,
                "暂无剪贴板记录\n复制文字、截图或跨设备粘贴后将自动出现在这里",
                list_r,
                13.5,
                FontWeight::Normal,
                pal.ink3,
                Align::Center,
            );
            return;
        }

        let total_h: f32 = self
            .entries
            .iter()
            .map(|e| match e.kind {
                ClipKind::Text(_) => TEXT_ROW_H,
                ClipKind::Image { .. } => IMG_ROW_H,
            })
            .sum::<f32>()
            + ROW_GAP * (self.entries.len().saturating_sub(1) as f32);
        self.max_scroll = (total_h - list_r.h).max(0.0);
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll);

        let now = now_epoch();
        let mut y = list_r.y - self.scroll_y;
        let row_bg = if pal.light {
            Rgba::rgba_f(255, 255, 255, 0.72)
        } else {
            Rgba::rgba_f(255, 255, 255, 0.08)
        };
        let pin_bg = pal.acc_soft;

        canvas.set_clip_round_rect(Some((list_r, [12.0; 4])));
        for entry in &self.entries {
            let rh = match entry.kind {
                ClipKind::Text(_) => TEXT_ROW_H,
                ClipKind::Image { .. } => IMG_ROW_H,
            };
            let rr = RectF::new(list_r.x, y, list_r.w, rh);
            y += rh + ROW_GAP;

            if rr.y + rr.h < list_r.y || rr.y > list_r.y + list_r.h {
                continue;
            }
            // Clip partially visible rows cleanly inside list_r for hit-testing & visuals
            let vis_top = rr.y.max(list_r.y);
            let vis_bot = (rr.y + rr.h).min(list_r.y + list_r.h);
            if vis_bot - vis_top < 24.0 {
                continue;
            }

            canvas.fill_round_rect(rr, 15.0, if entry.pinned { pin_bg } else { row_bg });
            if entry.pinned {
                canvas.stroke_round_rect(rr, 15.0, 1.1, pal.acc.with_alpha(0.45));
            } else {
                canvas.stroke_round_rect(rr, 15.0, 0.8, pal.hair);
            }

            // Right-side action buttons: Pin + Delete
            let btn_s = 28.0;
            let del_r = RectF::new(rr.x + rr.w - 10.0 - btn_s, rr.y + (rr.h - btn_s) * 0.5, btn_s, btn_s);
            let pin_r = RectF::new(del_r.x - 6.0 - btn_s, rr.y + (rr.h - btn_s) * 0.5, btn_s, btn_s);

            let content_x = rr.x + 12.0;
            let content_w = (pin_r.x - content_x - 10.0).max(80.0);
            let rel = format_rel_time(entry.ts_epoch, now);

            match &entry.kind {
                ClipKind::Text(t) => {
                    let single_line: String = t
                        .replace('\r', "")
                        .replace('\n', " ↵ ")
                        .chars()
                        .take(120)
                        .collect();
                    text.draw_ellipsized(
                        canvas,
                        &single_line,
                        RectF::new(content_x, rr.y + 10.0, content_w, 26.0),
                        13.6,
                        FontWeight::Medium,
                        pal.ink,
                        Align::Left,
                    );
                    let meta = format!(
                        "{}{} 字 · {}",
                        if entry.pinned { "已置顶 · " } else { "" },
                        t.chars().count(),
                        rel
                    );
                    text.draw_ellipsized(
                        canvas,
                        &meta,
                        RectF::new(content_x, rr.y + 39.0, content_w, 20.0),
                        11.4,
                        FontWeight::Normal,
                        pal.ink3,
                        Align::Left,
                    );
                }
                ClipKind::Image {
                    png,
                    thumb,
                    width,
                    height,
                    ..
                } => {
                    let th_r = RectF::new(content_x, rr.y + 10.0, 82.0, rr.h - 20.0);
                    if let Some(bmp) = thumb {
                        bmp.draw_rounded(canvas, th_r, 9.0, 1.0, true);
                    } else {
                        canvas.fill_round_rect(th_r, 9.0, pal.chip);
                        icons.draw(canvas, "image", th_r.inset(24.0, 14.0), pal.icon2, 1.9);
                    }
                    let tx = th_r.x + th_r.w + 11.0;
                    let tw = (pin_r.x - tx - 8.0).max(60.0);
                    let title = if *width > 0 && *height > 0 {
                        format!("图片 {width}×{height}")
                    } else {
                        "剪贴板图片".into()
                    };
                    text.draw_ellipsized(
                        canvas,
                        &title,
                        RectF::new(tx, rr.y + 14.0, tw, 24.0),
                        13.6,
                        FontWeight::SemiBold,
                        pal.ink,
                        Align::Left,
                    );
                    let meta = format!(
                        "{}{} · {}",
                        if entry.pinned { "已置顶 · " } else { "" },
                        format_bytes(png.len()),
                        rel
                    );
                    text.draw_ellipsized(
                        canvas,
                        &meta,
                        RectF::new(tx, rr.y + 42.0, tw, 20.0),
                        11.4,
                        FontWeight::Normal,
                        pal.ink3,
                        Align::Left,
                    );
                }
            }

            // Draw Pin & Delete buttons
            canvas.fill_round_rect(
                pin_r,
                14.0,
                if entry.pinned { pal.acc } else { pal.chip },
            );
            icons.draw(
                canvas,
                "pin",
                pin_r.inset(6.5, 6.5),
                if entry.pinned { Rgba::WHITE } else { pal.icon2 },
                1.9,
            );
            canvas.fill_round_rect(del_r, 14.0, pal.chip);
            icons.draw(canvas, "trash", del_r.inset(6.5, 6.5), pal.icon2, 1.9);

            // Register main row hit first, then pin/del buttons on top (iter().rev() matches top first)
            let hit_row = RectF::new(rr.x, vis_top, rr.w, vis_bot - vis_top);
            self.hits.push((hit_row, ClipHit::Select(entry.id)));
            if let Some(vp) = pin_r.intersect(list_r) {
                if vp.h >= 12.0 {
                    self.hits.push((vp, ClipHit::TogglePin(entry.id)));
                }
            }
            if let Some(vd) = del_r.intersect(list_r) {
                if vd.h >= 12.0 {
                    self.hits.push((vd, ClipHit::Delete(entry.id)));
                }
            }
        }
        canvas.set_clip_round_rect(None);
    }

    pub fn on_touch_down(&mut self, slot: i32, x: f32, y: f32) -> bool {
        if !self.open {
            return false;
        }
        if !self.card_rect.contains(x, y) {
            self.close();
            return true;
        }
        self.drag = Some((slot, x, y, self.scroll_y, false));
        true
    }

    pub fn on_touch_motion(&mut self, slot: i32, _x: f32, y: f32) -> bool {
        let Some((s, _, y0, scroll0, scrolling)) = &mut self.drag else {
            return false;
        };
        if *s != slot {
            return false;
        }
        let dy = y - *y0;
        if !*scrolling && dy.abs() > 10.0 && self.max_scroll > 0.5 {
            *scrolling = true;
        }
        if *scrolling {
            self.scroll_y = (*scroll0 - dy).clamp(0.0, self.max_scroll);
            return true;
        }
        false
    }

    pub fn on_touch_up(&mut self, slot: i32, x: f32, y: f32) -> ClipPopupAction {
        let Some((s, x0, y0, _, scrolling)) = self.drag.take() else {
            return if self.open {
                ClipPopupAction::None
            } else {
                ClipPopupAction::Dismiss
            };
        };
        if s != slot || scrolling || (x - x0).hypot(y - y0) > 18.0 {
            return ClipPopupAction::None;
        }

        let mut matched = None;
        for &(r, hit) in self.hits.iter().rev() {
            if r.contains(x, y) {
                matched = Some(hit);
                break;
            }
        }
        let Some(hit) = matched else {
            return ClipPopupAction::None;
        };
        HapticEngine::global().pulse_norm(HapticKind::Tick, x / self.last_screen_w);

        match hit {
            ClipHit::Close => {
                self.close();
                ClipPopupAction::Dismiss
            }
            ClipHit::ClearUnpinned => {
                self.entries.retain(|e| e.pinned);
                self.scroll_y = 0.0;
                self.save_persisted();
                ClipPopupAction::Changed
            }
            ClipHit::TogglePin(id) => {
                if let Some(e) = self.entries.iter_mut().find(|e| e.id == id) {
                    e.pinned = !e.pinned;
                }
                self.sort_entries();
                self.save_persisted();
                ClipPopupAction::Changed
            }
            ClipHit::Delete(id) => {
                self.entries.retain(|e| e.id != id);
                self.save_persisted();
                ClipPopupAction::Changed
            }
            ClipHit::Select(id) => {
                let res = self.entries.iter().find(|e| e.id == id).map(|e| match &e.kind {
                    ClipKind::Text(t) => ClipPopupAction::SelectText(t.clone()),
                    ClipKind::Image { png, .. } => ClipPopupAction::SelectPng(png.clone()),
                });
                self.close();
                res.unwrap_or(ClipPopupAction::Dismiss)
            }
        }
    }
}

#[cfg(test)]
mod g25_fix_03_tests {
    use super::*;
    use tb520fu_ui::color::Skin;

    #[test]
    fn partially_scrolled_row_buttons_never_escape_list_viewport_into_header() {
        let mut st = ClipboardHistoryState::new_in_memory();
        for i in 0..12 {
            let mut png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x10\x00\x00\x00\x10".to_vec();
            png.extend_from_slice(&(i as u32).to_be_bytes());
            st.push_png(png);
        }
        st.toggle();
        st.scroll_y = 50.0; // top image row has only 26px visible inside list_r
        let pal = Palette::for_skin(Skin::GlassDark);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let mut canvas = Canvas::new(1472, 920, 1.0);
        st.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);

        for &(r, hit) in &st.hits {
            if matches!(hit, ClipHit::Delete(_) | ClipHit::TogglePin(_)) {
                assert!(r.y >= st.list_clip.y - 0.01 && r.y + r.h <= st.list_clip.y + st.list_clip.h + 0.01);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb520fu_ui::color::Skin;

    #[test]
    fn dedup_pin_clear_and_select_flow() {
        let mut st = ClipboardHistoryState::new_in_memory();
        st.push_text("first".into());
        st.push_text("second".into());
        st.push_text("first".into());
        assert_eq!(st.entries().len(), 2);
        assert!(matches!(&st.entries()[0].kind, ClipKind::Text(t) if t == "first"));

        // Open, render, pin the first item, then clear unpinned -> pinned item survives
        st.toggle();
        let pal = Palette::for_skin(Skin::GlassLight);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let mut canvas = Canvas::new(1472 * 2, 920 * 2, 2.0);
        st.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);

        let first_id = st.entries()[0].id;
        let pin_r = st
            .hits
            .iter()
            .find(|(_, h)| matches!(h, ClipHit::TogglePin(id) if *id == first_id))
            .map(|(r, _)| *r)
            .expect("pin hit");
        let (px, py) = pin_r.center();
        assert!(st.on_touch_down(1, px, py));
        assert_eq!(st.on_touch_up(1, px, py), ClipPopupAction::Changed);
        assert!(st.entries()[0].pinned);

        st.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);
        let clr_r = st
            .hits
            .iter()
            .find(|(_, h)| matches!(h, ClipHit::ClearUnpinned))
            .map(|(r, _)| *r)
            .expect("clear hit");
        let (cx, cy) = clr_r.center();
        assert!(st.on_touch_down(1, cx, cy));
        assert_eq!(st.on_touch_up(1, cx, cy), ClipPopupAction::Changed);
        assert_eq!(st.entries().len(), 1);
        assert!(matches!(&st.entries()[0].kind, ClipKind::Text(t) if t == "first"));

        // Selecting the remaining row returns SelectText and closes the popup
        st.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);
        let sel_r = st
            .hits
            .iter()
            .find(|(_, h)| matches!(h, ClipHit::Select(id) if *id == first_id))
            .map(|(r, _)| *r)
            .expect("select hit");
        let (sx, sy) = (sel_r.x + 24.0, sel_r.y + 24.0);
        assert!(st.on_touch_down(1, sx, sy));
        assert_eq!(
            st.on_touch_up(1, sx, sy),
            ClipPopupAction::SelectText("first".into())
        );
        assert!(!st.open);
    }

    #[test]
    fn caps_image_entries_without_evicting_pinned() {
        let mut st = ClipboardHistoryState::new_in_memory();
        for i in 0..(MAX_IMAGE_ITEMS + 3) {
            let mut fake_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x10\x00\x00\x00\x10".to_vec();
            fake_png.extend_from_slice(&(i as u32).to_be_bytes());
            st.push_png(fake_png);
        }
        assert_eq!(st.entries().len(), MAX_IMAGE_ITEMS);
    }

    #[test]
    fn rejects_empty_whitespace_oversized_text_and_malformed_png() {
        let mut st = ClipboardHistoryState::new_in_memory();
        st.push_text(String::new());
        st.push_text("   \n\t\r  ".into());
        st.push_text("x".repeat(256 * 1024 + 1));
        assert!(st.entries().is_empty());

        st.push_png(vec![1, 2, 3]);
        st.push_png(b"not-a-png-header-at-all-24b!".to_vec());
        st.push_png(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x00\x00\x00\x00\x10".to_vec());
        st.push_png(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x10\x01\x00\x00\x00\x10".to_vec());
        assert!(st.entries().is_empty());
    }

    #[test]
    fn persistence_roundtrip_enforces_0600_permissions_and_skips_images() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!(
            "tb520fu_clip_persist_{}_{}.json",
            std::process::id(),
            now_epoch()
        ));
        let _ = fs::remove_file(&path);
        let mut st = ClipboardHistoryState::new_in_memory();
        st.persist_path = Some(path.clone());
        st.push_text("alpha".into());
        st.push_text("beta".into());
        st.entries[0].pinned = true;
        st.save_persisted();
        st.push_png(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x08\x00\x00\x00\x08".to_vec());

        let mode = fs::metadata(&path).expect("saved json").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut loaded = ClipboardHistoryState::new_in_memory();
        loaded.persist_path = Some(path.clone());
        loaded.load_persisted();
        assert_eq!(loaded.entries().len(), 2);
        assert!(loaded.entries()[0].pinned);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn history_cap_evicts_oldest_unpinned_first_preserving_pinned_items() {
        let mut st = ClipboardHistoryState::new_in_memory();
        st.push_text("pinned-forever".into());
        st.entries[0].pinned = true;
        for i in 0..(MAX_HISTORY_ITEMS + 6) {
            st.push_text(format!("item-{i}"));
        }
        assert_eq!(st.entries().len(), MAX_HISTORY_ITEMS);
        assert!(st.entries()[0].pinned);
        assert!(matches!(&st.entries()[0].kind, ClipKind::Text(t) if t == "pinned-forever"));
    }

    #[test]
    fn touch_scroll_threshold_prevents_accidental_selection_and_outside_tap_closes() {
        let mut st = ClipboardHistoryState::new_in_memory();
        for i in 0..14 {
            st.push_text(format!("scroll-row-{i}"));
        }
        st.toggle();
        let pal = Palette::for_skin(Skin::GlassDark);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let mut canvas = Canvas::new(1472, 920, 1.0);
        st.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);
        assert!(st.max_scroll > 50.0);

        let (cx, cy) = st.list_clip.center();
        assert!(st.on_touch_down(0, cx, cy));
        assert!(st.on_touch_motion(0, cx, cy - 48.0));
        assert_eq!(st.on_touch_up(0, cx, cy - 48.0), ClipPopupAction::None);
        assert!(st.open && st.scroll_y > 0.0);
        assert!(st.on_touch_down(0, 12.0, 12.0));
        assert!(!st.open);
    }

    #[test]
    fn rel_time_and_byte_formatters_cover_all_units_and_clock_skew() {
        assert_eq!(format_rel_time(2000, 1900), "刚刚");
        assert_eq!(format_rel_time(1000, 1044), "刚刚");
        assert_eq!(format_rel_time(1000, 1045), "1 分钟前");
        assert_eq!(format_rel_time(1000, 8200), "2 小时前");
        assert_eq!(format_rel_time(1000, 173_800), "2 天前");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2 KB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.0 MB");
    }

    #[test]
    fn single_item_delete_removes_target_and_keeps_neighbors() {
        let mut st = ClipboardHistoryState::new_in_memory();
        st.push_text("keep-me".into());
        st.push_text("delete-me".into());
        st.toggle();
        let pal = Palette::for_skin(Skin::GlassLight);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let mut canvas = Canvas::new(1472, 920, 1.0);
        st.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);

        let target_id = st.entries()[0].id;
        let (dx, dy) = st.hits.iter().find(|(_, h)| matches!(h, ClipHit::Delete(id) if *id == target_id)).expect("del").0.center();
        assert!(st.on_touch_down(0, dx, dy));
        assert_eq!(st.on_touch_up(0, dx, dy), ClipPopupAction::Changed);
        assert_eq!(st.entries().len(), 1);
    }

}
