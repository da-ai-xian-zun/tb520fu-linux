// SPDX-License-Identifier: MIT
//! OriginOS liquid-glass Clipboard History floating overlay (`tb520fu-tools` layer).
//!
//! Captures both UTF-8 text and `image/png` entries from `zwlr-data-control-v1` (including
//! cross-device pastes injected by `tb520fu-clipd`), persists text entries with `0600`
//! permissions, and supports pin/unpin, single-item delete, clear-unpinned, and 1-tap copy.

mod history;
mod images;
mod persistence;
#[cfg(test)]
mod tests;
mod view;

use crate::tool_storage::{Worker, TEXT_LIMIT};
use cosmic_text::Align;
use persistence::{HistoryEvent, HistoryIo};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::color::{Palette, Rgba};
use tb520fu_ui::haptics::{HapticEngine, HapticKind};
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::{FontWeight, TextEngine};
use tb520fu_ui::widgets::{BitmapIcon, HitTable, KineticScroll, UiScope};

const MAX_HISTORY_ITEMS: usize = 24;
const MAX_IMAGE_ITEMS: usize = 6;
const TEXT_ROW_H: f32 = 68.0;
const IMG_ROW_H: f32 = 76.0;
const ROW_GAP: f32 = 8.0;
#[derive(Clone)]
pub enum ClipKind {
    Text(String),
    Image {
        png: std::sync::Arc<Vec<u8>>,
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
    pub from_clipd: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipPopupAction {
    None,
    Dismiss,
    SelectText(String),
    SelectPng(Vec<u8>),
    Changed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipHit {
    ClearUnpinned,
    Close,
    Select(u64),
    TogglePin(u64),
    Delete(u64),
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

struct Press {
    slot: i32,
    x: f32,
    y: f32,
    hit: Option<ClipHit>,
    in_list: bool,
}

pub struct ClipboardHistoryState {
    pub open: bool,
    entries: Vec<ClipEntry>,
    next_id: u64,
    scroll: KineticScroll,
    clock: Instant,
    card_rect: RectF,
    list_clip: RectF,
    hits: HitTable<ClipHit>,
    drag: Option<Press>,
    last_screen_w: f32,
    io: Option<HistoryIo>,
}

impl Default for ClipboardHistoryState {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardHistoryState {
    pub fn new() -> Self {
        Self::with_wakeup(None)
    }

    pub(crate) fn with_wakeup(wakeup: Option<i32>) -> Self {
        let mut state = Self::new_in_memory();
        state.io = Some(HistoryIo::start(wakeup));
        state
    }

    pub(crate) fn new_in_memory() -> Self {
        Self {
            open: false,
            entries: Vec::with_capacity(MAX_HISTORY_ITEMS),
            // Reserve lower ids for persisted entries, including same-second ties.
            next_id: MAX_HISTORY_ITEMS as u64 + 1,
            scroll: KineticScroll::new(0.0, 0.0, 1.0),
            clock: Instant::now(),
            card_rect: RectF::default(),
            list_clip: RectF::default(),
            hits: HitTable::default(),
            drag: None,
            last_screen_w: 1472.0,
            io: None,
        }
    }

    pub fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open = true;
            self.scroll.on_wheel(-self.scroll.offset());
        }
    }

    pub fn cancel_touch(&mut self) {
        self.drag = None;
        self.scroll.stop();
    }

    pub fn close(&mut self) {
        self.open = false;
        self.cancel_touch();
        self.hits.clear();
    }

    pub fn is_animating(&self) -> bool {
        self.open && self.scroll.is_animating()
    }

    pub fn tick(&mut self, dt: f32) -> bool {
        self.open && self.scroll.step(dt)
    }

    pub fn scroll_by(&mut self, dy: f32) -> bool {
        if !self.open || self.scroll.max_offset() <= 0.5 {
            return false;
        }
        let previous = self.scroll.offset();
        self.scroll.on_wheel(dy);
        self.scroll.offset() != previous
    }

    fn time_ms(&self) -> u64 {
        self.clock.elapsed().as_millis() as u64
    }

    pub fn on_touch_down(&mut self, slot: i32, x: f32, y: f32) -> bool {
        if !self.open {
            return false;
        }
        if self.drag.is_some() {
            return true;
        }
        if !self.card_rect.contains(x, y) {
            self.close();
            return true;
        }
        let in_list = self.list_clip.contains(x, y);
        if in_list {
            self.scroll.on_touch_down(y, self.time_ms());
        }
        self.drag = Some(Press {
            slot,
            x,
            y,
            hit: self.hits.hit_test(x, y),
            in_list,
        });
        true
    }

    pub fn on_touch_motion(&mut self, slot: i32, _x: f32, y: f32) -> bool {
        self.drag
            .as_ref()
            .is_some_and(|d| d.slot == slot && d.in_list)
            && self.scroll.on_touch_move(y, self.time_ms())
    }

    pub fn on_touch_up(&mut self, slot: i32, x: f32, y: f32) -> ClipPopupAction {
        if !self.open {
            return ClipPopupAction::Dismiss;
        }
        if !self.drag.as_ref().is_some_and(|d| d.slot == slot) {
            return ClipPopupAction::None;
        }
        let press = self.drag.take().unwrap();
        if (press.in_list && self.scroll.on_touch_up(self.time_ms()))
            || (x - press.x).hypot(y - press.y) > 18.0
            || self.hits.hit_test(x, y) != press.hit
        {
            return ClipPopupAction::None;
        }
        let Some(hit) = press.hit else {
            return ClipPopupAction::None;
        };
        HapticEngine::global().pulse_norm(HapticKind::Tick, x / self.last_screen_w);
        self.activate(hit)
    }
}
