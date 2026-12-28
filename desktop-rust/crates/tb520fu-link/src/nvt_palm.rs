// SPDX-License-Identifier: MIT
//! NVT-ts contact-ellipse palm rejection state machine (`NVTCapacitiveTouchScreen` +
//! `NVTCapacitivePen`) with deterministic evdev trace replay helpers.
//!
//! Physical panel facts (see `docs/hw/input.md`, `docs/PVE-BATCH-WORKORDER.md` C4):
//! - `event8` (`NVTCapacitiveTouchScreen`) reports `ABS_MT_TOUCH_MAJOR` (`0x30`), raw axis range
//!   `0..=29439` x `0..=18399` (0.01 mm per unit on this panel).
//! - `NVTCapacitivePen` reports `BTN_TOOL_PEN` (`0x140`) proximity hover events.
//! - Palm-before-pen traces are observed 10..80 ms before `BTN_TOOL_PEN` enters range.
//!
//! State machine policy:
//! 1. A fresh large single-touch contact (`ABS_MT_TOUCH_MAJOR >= palm_major_min`) is held in a
//!    `stage_window_ms` (`35 ms`) staging window instead of immediately reaching the compositor.
//! 2. If `BTN_TOOL_PEN` enters proximity during the window, the staged palm contact (and all
//!    subsequent events until it lifts) is silently discarded.
//! 3. If no pen arrives within `stage_window_ms`, fingers pass. Stationary, single, oversized
//!    contacts receive one bounded extension to `palm_hold_max_ms` (`70 ms`) to cover the observed
//!    10..60 ms palm-before-pen window without delaying real finger gestures.
//! 4. Guards prevent false-kills of pure finger gestures:
//!    - contacts below `palm_major_min` are never staged,
//!    - a second simultaneous contact (two-finger pinch) immediately releases any staged contact
//!      (`max_palm_active_contacts = 1`),
//!    - a contact that travels `>= fast_slide_span` of the panel axis (`6 %` -> ~1.8 cm on the
//!      physical panel) within the window is released as a fast finger swipe.
//!
//! Everything here is pure and deterministic: timestamps are caller-supplied milliseconds and
//! no wall clock / device I/O is used, so synthetic evdev traces replay bit-for-bit.

/// Linux `input_event` type / code constants used by the filter and replay tests.
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_ABS: u16 = 0x03;
pub const EV_SW: u16 = 0x05;

pub const SYN_REPORT: u16 = 0x00;

pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_TOUCH_MAJOR: u16 = 0x30;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;
pub const ABS_MT_PRESSURE: u16 = 0x3a;

pub const BTN_TOOL_PEN: u16 = 0x140;
pub const BTN_TOUCH: u16 = 0x14a;
pub const BTN_STYLUS: u16 = 0x14b;
pub const BTN_STYLUS2: u16 = 0x14c;

pub const SW_TABLET_MODE: u16 = 0x01;
pub const SW_PEN_INSERTED: u16 = 0x0f;

/// Raw panel axis limits from `docs/hw/input.md` (touch "卡死" section: `29439 x 18399`).
pub const NVT_AXIS_X_MIN: i32 = 0;
pub const NVT_AXIS_X_MAX: i32 = 29_439;
pub const NVT_AXIS_Y_MIN: i32 = 0;
pub const NVT_AXIS_Y_MAX: i32 = 18_399;

/// Primary staging window required by the C4 work order.
pub const PALM_STAGE_WINDOW_MS: u64 = 35;
/// Bounded extension for stationary oversized contacts (covers the observed 10..60 ms case,
/// and part of the 30..80 ms community range; `B6` hardware `070008` forms the second layer).
pub const PALM_HOLD_MAX_MS: u64 = 70;
/// `ABS_MT_TOUCH_MAJOR` threshold in raw units. At 0.01 mm/unit this is 20 mm contact major axis:
/// a normal fingertip reports ~8-14 mm, a resting palm ~30-80 mm. Tune with `evtest`.
pub const PALM_MAJOR_MIN: i32 = 2_000;
/// More than this many simultaneous active contacts is always treated as a multi-finger gesture.
pub const PALM_MAX_ACTIVE_CONTACTS: usize = 1;
/// Fraction of either panel axis travelled inside the hold window that classifies a fast finger
/// swipe (~1.8 cm on the 294 mm-wide panel).
pub const FAST_SLIDE_AXIS_FRACTION: f32 = 0.06;

/// Maximum number of MT slots supported by the NVT-ts controller (protocol B slot 0..=9 plus margin).
pub const MAX_SLOTS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvdevSource {
    Touchscreen,
    Pen,
}

/// Source-tagged evdev event used by the state machine and synthetic trace tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawEvdevEvent {
    /// Milliseconds since trace start. Monotonic non-decreasing inside a trace.
    pub t_ms: u64,
    pub source: EvdevSource,
    pub ev_type: u16,
    pub code: u16,
    pub value: i32,
}

impl RawEvdevEvent {
    pub const fn touch(t_ms: u64, ev_type: u16, code: u16, value: i32) -> Self {
        Self {
            t_ms,
            source: EvdevSource::Touchscreen,
            ev_type,
            code,
            value,
        }
    }

    pub const fn pen(t_ms: u64, ev_type: u16, code: u16, value: i32) -> Self {
        Self {
            t_ms,
            source: EvdevSource::Pen,
            ev_type,
            code,
            value,
        }
    }

    pub const fn touch_syn(t_ms: u64) -> Self {
        Self::touch(t_ms, EV_SYN, SYN_REPORT, 0)
    }

    pub const fn pen_syn(t_ms: u64) -> Self {
        Self::pen(t_ms, EV_SYN, SYN_REPORT, 0)
    }

    /// True when this event is the `EV_SYN/SYN_REPORT` frame delimiter.
    pub const fn is_syn(&self) -> bool {
        self.ev_type == EV_SYN && self.code == SYN_REPORT
    }
}

/// Configurable palm rejection thresholds (all defaults calibrated for NVT-ts event8 above).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PalmRejectConfig {
    /// Primary staging window for large contacts (work order: `35 ms`).
    pub stage_window_ms: u64,
    /// Maximum hold for stationary large contacts before releasing to the compositor.
    pub palm_hold_max_ms: u64,
    /// Large-contact threshold in raw `ABS_MT_TOUCH_MAJOR` units.
    pub palm_major_min: i32,
    /// Only stage a large contact while active touching fingers `<= this` (1 = no multi-touch).
    pub max_palm_active_contacts: usize,
    /// Axis fraction moved inside the staging window that releases a fast finger slide.
    pub fast_slide_span: f32,
    pub axis_x_min: i32,
    pub axis_x_max: i32,
    pub axis_y_min: i32,
    pub axis_y_max: i32,
}

impl Default for PalmRejectConfig {
    fn default() -> Self {
        Self {
            stage_window_ms: PALM_STAGE_WINDOW_MS,
            palm_hold_max_ms: PALM_HOLD_MAX_MS,
            palm_major_min: PALM_MAJOR_MIN,
            max_palm_active_contacts: PALM_MAX_ACTIVE_CONTACTS,
            fast_slide_span: FAST_SLIDE_AXIS_FRACTION,
            axis_x_min: NVT_AXIS_X_MIN,
            axis_x_max: NVT_AXIS_X_MAX,
            axis_y_min: NVT_AXIS_Y_MIN,
            axis_y_max: NVT_AXIS_Y_MAX,
        }
    }
}

/// Cumulative counters for observability / deterministic replay assertions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PalmFilterStats {
    /// Contacts whose down frame was forwarded (fingers / pen-absent fingers).
    pub contacts_forwarded: u32,
    /// Palm contacts that were silently discarded after a pen hover event.
    pub contacts_suppressed: u32,
    /// Large contacts that entered the staging window.
    pub large_contacts_staged: u32,
    /// Staged contacts released early because they moved like a fast finger swipe.
    pub fast_slide_releases: u32,
    /// Staged contacts released early because a second finger touched down.
    pub multitouch_releases: u32,
    /// `BTN_TOOL_PEN` 0 -> 1 transitions observed.
    pub pen_hover_entries: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotPhase {
    Idle,
    /// Down frame buffered until `ABS_MT_TOUCH_MAJOR` classifies this contact.
    Probation,
    /// Large contact held in the palm staging window.
    Held,
    Passed,
    Suppressed,
}

#[derive(Debug, Clone)]
struct SlotState {
    phase: SlotPhase,
    tracking_id: i32,
    x: i32,
    y: i32,
    down_x: i32,
    down_y: i32,
    pos_x_seen: bool,
    pos_y_seen: bool,
    touch_major: i32,
    pressure: i32,
    major_seen: bool,
    down_ms: u64,
    deadline_ms: u64,
    extended: bool,
    buffered: Vec<RawEvdevEvent>,
}

impl Default for SlotState {
    fn default() -> Self {
        Self {
            phase: SlotPhase::Idle,
            tracking_id: -1,
            x: 0,
            y: 0,
            down_x: 0,
            down_y: 0,
            pos_x_seen: false,
            pos_y_seen: false,
            touch_major: 0,
            pressure: 0,
            major_seen: false,
            down_ms: 0,
            deadline_ms: 0,
            extended: false,
            buffered: Vec::new(),
        }
    }
}

/// Deterministic NVT-ts palm rejection state machine.
pub struct NvtPalmFilter {
    cfg: PalmRejectConfig,
    slots: [SlotState; MAX_SLOTS],
    current_slot: usize,
    /// `ABS_MT_SLOT` selector waiting for the next event so it can be buffered alongside a held
    /// contact or emitted before a passed event.
    pending_selector: Option<RawEvdevEvent>,
    pen_in_range: bool,
    stats: PalmFilterStats,
}

impl Default for NvtPalmFilter {
    fn default() -> Self {
        Self::new(PalmRejectConfig::default())
    }
}

impl NvtPalmFilter {
    pub fn new(cfg: PalmRejectConfig) -> Self {
        Self {
            cfg,
            slots: std::array::from_fn(|_| SlotState::default()),
            current_slot: 0,
            pending_selector: None,
            pen_in_range: false,
            stats: PalmFilterStats::default(),
        }
    }

    pub fn config(&self) -> PalmRejectConfig {
        self.cfg
    }

    pub fn stats(&self) -> PalmFilterStats {
        self.stats
    }

    pub fn reset_stats(&mut self) {
        self.stats = PalmFilterStats::default();
    }

    pub fn pen_in_range(&self) -> bool {
        self.pen_in_range
    }

    /// Earliest deadline a timed `advance(now)` call is needed for (None = only event-driven).
    pub fn next_deadline_ms(&self) -> Option<u64> {
        self.slots
            .iter()
            .filter(|s| s.phase == SlotPhase::Held)
            .map(|s| s.deadline_ms)
            .min()
    }

    fn active_contact_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.tracking_id >= 0 && s.phase != SlotPhase::Suppressed)
            .count()
    }

    fn axis_span_fraction(&self, dx: i32, dy: i32) -> f32 {
        let x_span = (self.cfg.axis_x_max - self.cfg.axis_x_min).max(1) as f32;
        let y_span = (self.cfg.axis_y_max - self.cfg.axis_y_min).max(1) as f32;
        let fx = (dx as f32).abs() / x_span;
        let fy = (dy as f32).abs() / y_span;
        fx.max(fy)
    }

    fn held_span_exceeds(&self, idx: usize) -> bool {
        let s = &self.slots[idx];
        let span = self.axis_span_fraction(s.x - s.down_x, s.y - s.down_y);
        span >= self.cfg.fast_slide_span
    }

    fn emit_slot_prefix(idx: usize, buffered: &mut Vec<RawEvdevEvent>) {
        if buffered.is_empty() {
            return;
        }
        let has_selector = buffered
            .first()
            .is_some_and(|e| e.ev_type == EV_ABS && e.code == ABS_MT_SLOT);
        if !has_selector {
            let t_ms = buffered[0].t_ms;
            buffered.insert(0, RawEvdevEvent::touch(t_ms, EV_ABS, ABS_MT_SLOT, idx as i32));
        }
    }

    fn flush_slot_as_passed(
        &mut self,
        idx: usize,
        now_ms: u64,
        out: &mut Vec<RawEvdevEvent>,
    ) {
        if matches!(self.slots[idx].phase, SlotPhase::Idle | SlotPhase::Passed) {
            return;
        }
        let mut buffered = std::mem::take(&mut self.slots[idx].buffered);
        let has_down = buffered.iter().any(|e| {
            e.ev_type == EV_ABS && e.code == ABS_MT_TRACKING_ID && e.value >= 0
        });
        if !buffered.is_empty() {
            Self::emit_slot_prefix(idx, &mut buffered);
            let last_t = buffered.iter().map(|e| e.t_ms).max().unwrap_or(now_ms);
            out.extend(buffered);
            out.push(RawEvdevEvent::touch_syn(now_ms.max(last_t)));
        }
        self.slots[idx].phase = SlotPhase::Passed;
        if has_down {
            self.stats.contacts_forwarded = self.stats.contacts_forwarded.saturating_add(1);
        }
    }

    fn suppress_slot(&mut self, idx: usize) {
        self.slots[idx].phase = SlotPhase::Suppressed;
        self.slots[idx].buffered.clear();
        self.stats.contacts_suppressed = self.stats.contacts_suppressed.saturating_add(1);
    }

    fn flush_held_on_multitouch(&mut self, now_ms: u64, out: &mut Vec<RawEvdevEvent>) {
        if self.active_contact_count() <= self.cfg.max_palm_active_contacts {
            return;
        }
        for idx in 0..MAX_SLOTS {
            if self.slots[idx].phase == SlotPhase::Held {
                self.stats.multitouch_releases = self.stats.multitouch_releases.saturating_add(1);
                self.flush_slot_as_passed(idx, now_ms, out);
            }
        }
    }

    fn resolve_probation(&mut self, idx: usize, now_ms: u64, out: &mut Vec<RawEvdevEvent>) {
        if self.slots[idx].phase != SlotPhase::Probation {
            return;
        }
        let major_seen = self.slots[idx].major_seen;
        let major = self.slots[idx].touch_major;
        if !major_seen {
            // No TOUCH_MAJOR reported for this contact: treat as an ordinary finger.
            self.flush_slot_as_passed(idx, now_ms, out);
            return;
        }
        let active = self.active_contact_count();
        let large = major >= self.cfg.palm_major_min;
        if large && active <= self.cfg.max_palm_active_contacts {
            if self.pen_in_range {
                self.suppress_slot(idx);
            } else {
                self.slots[idx].phase = SlotPhase::Held;
                self.stats.large_contacts_staged =
                    self.stats.large_contacts_staged.saturating_add(1);
            }
        } else {
            self.flush_slot_as_passed(idx, now_ms, out);
        }
    }

    fn suppress_for_pen(&mut self, now_ms: u64, out: &mut Vec<RawEvdevEvent>) {
        let palm_min = self.cfg.palm_major_min;
        for idx in 0..MAX_SLOTS {
            match self.slots[idx].phase {
                SlotPhase::Held => self.suppress_slot(idx),
                SlotPhase::Probation => {
                    if self.slots[idx].major_seen {
                        if self.slots[idx].touch_major >= palm_min {
                            self.suppress_slot(idx);
                        } else {
                            self.flush_slot_as_passed(idx, now_ms, out);
                        }
                    }
                    // Major not seen yet: leave probation; resolve_probation will suppress it when
                    // the large TOUCH_MAJOR arrives (or pass it at SYN if it was a small finger).
                }
                _ => {}
            }
        }
    }

    /// Advance the deterministic clock: flush / extend staged contacts whose deadline elapsed.
    pub fn advance(&mut self, now_ms: u64) -> Vec<RawEvdevEvent> {
        let mut out = Vec::new();
        for idx in 0..MAX_SLOTS {
            if self.slots[idx].phase != SlotPhase::Held {
                continue;
            }
            if now_ms < self.slots[idx].deadline_ms {
                continue;
            }
            let can_extend = !self.slots[idx].extended
                && self.cfg.palm_hold_max_ms > self.cfg.stage_window_ms
                && self.active_contact_count() <= self.cfg.max_palm_active_contacts
                && !self.held_span_exceeds(idx)
                && now_ms
                    <= self.slots[idx]
                        .down_ms
                        .saturating_add(self.cfg.palm_hold_max_ms);
            if can_extend {
                let s = &mut self.slots[idx];
                s.extended = true;
                s.deadline_ms = s.down_ms.saturating_add(self.cfg.palm_hold_max_ms);
                if now_ms < s.deadline_ms {
                    continue;
                }
            }
            self.flush_slot_as_passed(idx, now_ms, &mut out);
        }
        out
    }

    /// Feed one evdev event and return any events that can now be forwarded downstream.
    pub fn push(&mut self, ev: RawEvdevEvent) -> Vec<RawEvdevEvent> {
        let now_ms = ev.t_ms;
        let mut out = self.advance(now_ms);

        if ev.source == EvdevSource::Pen {
            // A pending selector from an incomplete touch frame must not be reordered behind pen.
            if let Some(sel) = self.pending_selector.take() {
                out.push(sel);
            }
            if ev.ev_type == EV_KEY && ev.code == BTN_TOOL_PEN {
                let now_in = ev.value != 0;
                if now_in && !self.pen_in_range {
                    self.stats.pen_hover_entries = self.stats.pen_hover_entries.saturating_add(1);
                }
                self.pen_in_range = now_in;
                if now_in {
                    self.suppress_for_pen(now_ms, &mut out);
                }
            }
            out.push(ev);
            return out;
        }

        let selector = self.pending_selector.take();
        self.handle_touch(ev, selector, &mut out);
        out
    }

    /// Flush every staged contact as a pass (used when a trace ends or the device disappears).
    pub fn finish(&mut self, now_ms: u64) -> Vec<RawEvdevEvent> {
        let mut out = self.advance(now_ms);
        if let Some(sel) = self.pending_selector.take() {
            out.push(sel);
        }
        for idx in 0..MAX_SLOTS {
            if matches!(self.slots[idx].phase, SlotPhase::Probation | SlotPhase::Held) {
                self.flush_slot_as_passed(idx, now_ms, &mut out);
            }
        }
        out
    }

    fn handle_touch(
        &mut self,
        ev: RawEvdevEvent,
        selector: Option<RawEvdevEvent>,
        out: &mut Vec<RawEvdevEvent>,
    ) {
        let now_ms = ev.t_ms;
        match (ev.ev_type, ev.code) {
            (EV_ABS, ABS_MT_SLOT) => {
                let new_slot = ev.value.clamp(0, MAX_SLOTS as i32 - 1) as usize;
                if let Some(sel) = selector {
                    out.push(sel);
                }
                self.current_slot = new_slot;
                match self.slots[new_slot].phase {
                    SlotPhase::Held | SlotPhase::Probation => {
                        self.slots[new_slot].buffered.push(ev);
                    }
                    SlotPhase::Suppressed => {}
                    SlotPhase::Idle | SlotPhase::Passed => {
                        self.pending_selector = Some(ev);
                    }
                }
            }
            (EV_ABS, ABS_MT_TRACKING_ID) => {
                let idx = self.current_slot;
                if ev.value >= 0 {
                    let prev = self.slots[idx].phase;
                    if matches!(prev, SlotPhase::Held | SlotPhase::Probation) {
                        // Slot reused without a lift frame: flush the old contact first.
                        self.flush_slot_as_passed(idx, now_ms, out);
                    }
                    let mut buffered = Vec::with_capacity(4);
                    if let Some(sel) = selector {
                        buffered.push(sel);
                    }
                    buffered.push(ev);
                    let s = &mut self.slots[idx];
                    s.phase = SlotPhase::Probation;
                    s.tracking_id = ev.value;
                    s.x = 0;
                    s.y = 0;
                    s.down_x = 0;
                    s.down_y = 0;
                    s.pos_x_seen = false;
                    s.pos_y_seen = false;
                    s.touch_major = 0;
                    s.pressure = 0;
                    s.major_seen = false;
                    s.down_ms = now_ms;
                    s.deadline_ms = now_ms.saturating_add(self.cfg.stage_window_ms);
                    s.extended = false;
                    s.buffered = buffered;
                    self.flush_held_on_multitouch(now_ms, out);
                } else {
                    let phase = self.slots[idx].phase;
                    match phase {
                        SlotPhase::Suppressed => {
                            // Contact was already dropped; also swallow its release.
                            self.slots[idx] = SlotState::default();
                        }
                        SlotPhase::Held | SlotPhase::Probation => {
                            if let Some(sel) = selector {
                                self.slots[idx].buffered.push(sel);
                            }
                            self.slots[idx].buffered.push(ev);
                            self.flush_slot_as_passed(idx, now_ms, out);
                            self.slots[idx] = SlotState::default();
                        }
                        SlotPhase::Passed | SlotPhase::Idle => {
                            if let Some(sel) = selector {
                                out.push(sel);
                            }
                            out.push(ev);
                            if phase == SlotPhase::Passed {
                                self.slots[idx] = SlotState::default();
                            }
                        }
                    }
                }
            }
            (
                EV_ABS,
                ABS_MT_POSITION_X | ABS_MT_POSITION_Y | ABS_MT_TOUCH_MAJOR | ABS_MT_PRESSURE,
            ) => {
                let idx = self.current_slot;
                let phase = self.slots[idx].phase;
                {
                    let s = &mut self.slots[idx];
                    match ev.code {
                        ABS_MT_POSITION_X => {
                            s.x = ev.value;
                            if !s.pos_x_seen {
                                s.pos_x_seen = true;
                                s.down_x = ev.value;
                            }
                        }
                        ABS_MT_POSITION_Y => {
                            s.y = ev.value;
                            if !s.pos_y_seen {
                                s.pos_y_seen = true;
                                s.down_y = ev.value;
                            }
                        }
                        ABS_MT_TOUCH_MAJOR => {
                            s.touch_major = ev.value;
                            s.major_seen = true;
                        }
                        ABS_MT_PRESSURE => {
                            s.pressure = ev.value;
                        }
                        _ => {}
                    }
                }
                match phase {
                    SlotPhase::Held => {
                        if let Some(sel) = selector {
                            self.slots[idx].buffered.push(sel);
                        }
                        self.slots[idx].buffered.push(ev);
                        if matches!(ev.code, ABS_MT_POSITION_X | ABS_MT_POSITION_Y)
                            && self.held_span_exceeds(idx)
                        {
                            self.stats.fast_slide_releases =
                                self.stats.fast_slide_releases.saturating_add(1);
                            self.flush_slot_as_passed(idx, now_ms, out);
                        }
                    }
                    SlotPhase::Probation => {
                        if let Some(sel) = selector {
                            self.slots[idx].buffered.push(sel);
                        }
                        self.slots[idx].buffered.push(ev);
                        if ev.code == ABS_MT_TOUCH_MAJOR {
                            self.resolve_probation(idx, now_ms, out);
                        }
                    }
                    SlotPhase::Suppressed => {}
                    SlotPhase::Idle | SlotPhase::Passed => {
                        if let Some(sel) = selector {
                            out.push(sel);
                        }
                        out.push(ev);
                    }
                }
            }
            (EV_SYN, SYN_REPORT) => {
                if let Some(sel) = selector {
                    out.push(sel);
                }
                for idx in 0..MAX_SLOTS {
                    if self.slots[idx].phase == SlotPhase::Probation {
                        self.flush_slot_as_passed(idx, now_ms, out);
                    }
                }
                let any_held = self.slots.iter().any(|s| s.phase == SlotPhase::Held);
                if !any_held {
                    out.push(ev);
                }
            }
            _ => {
                if let Some(sel) = selector {
                    out.push(sel);
                }
                out.push(ev);
            }
        }
    }
}

/// Replay a full deterministic trace (`events` must be sorted by `t_ms`) and return all
/// forwarded events plus final counters. Caller can additionally call `advance`/`finish` via
/// [`replay_trace_until`].
pub fn replay_trace(
    cfg: PalmRejectConfig,
    events: &[RawEvdevEvent],
) -> (Vec<RawEvdevEvent>, PalmFilterStats) {
    let mut filter = NvtPalmFilter::new(cfg);
    let mut out = Vec::new();
    for ev in events {
        out.extend(filter.push(*ev));
    }
    let stats = filter.stats();
    (out, stats)
}

/// Replay a trace and also advance the clock to `end_ms`, flushing any contacts whose hold
/// deadline elapsed by then (without forcing `finish()` on still-held contacts).
pub fn replay_trace_until(
    cfg: PalmRejectConfig,
    events: &[RawEvdevEvent],
    end_ms: u64,
) -> (Vec<RawEvdevEvent>, PalmFilterStats) {
    let mut filter = NvtPalmFilter::new(cfg);
    let mut out = Vec::new();
    for ev in events {
        out.extend(filter.push(*ev));
    }
    out.extend(filter.advance(end_ms));
    let stats = filter.stats();
    (out, stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact_frame(
        t_ms: u64,
        slot: i32,
        tracking_id: i32,
        x: i32,
        y: i32,
        major: i32,
        pressure: i32,
    ) -> Vec<RawEvdevEvent> {
        vec![
            RawEvdevEvent::touch(t_ms, EV_ABS, ABS_MT_SLOT, slot),
            RawEvdevEvent::touch(t_ms, EV_ABS, ABS_MT_TRACKING_ID, tracking_id),
            RawEvdevEvent::touch(t_ms, EV_ABS, ABS_MT_POSITION_X, x),
            RawEvdevEvent::touch(t_ms, EV_ABS, ABS_MT_POSITION_Y, y),
            RawEvdevEvent::touch(t_ms, EV_ABS, ABS_MT_TOUCH_MAJOR, major),
            RawEvdevEvent::touch(t_ms, EV_ABS, ABS_MT_PRESSURE, pressure),
            RawEvdevEvent::touch_syn(t_ms),
        ]
    }

    fn move_frame(
        t_ms: u64,
        slot: i32,
        x: i32,
        y: i32,
        major: i32,
        pressure: i32,
    ) -> Vec<RawEvdevEvent> {
        vec![
            RawEvdevEvent::touch(t_ms, EV_ABS, ABS_MT_SLOT, slot),
            RawEvdevEvent::touch(t_ms, EV_ABS, ABS_MT_POSITION_X, x),
            RawEvdevEvent::touch(t_ms, EV_ABS, ABS_MT_POSITION_Y, y),
            RawEvdevEvent::touch(t_ms, EV_ABS, ABS_MT_TOUCH_MAJOR, major),
            RawEvdevEvent::touch(t_ms, EV_ABS, ABS_MT_PRESSURE, pressure),
            RawEvdevEvent::touch_syn(t_ms),
        ]
    }

    fn lift_frame(t_ms: u64, slot: i32) -> Vec<RawEvdevEvent> {
        vec![
            RawEvdevEvent::touch(t_ms, EV_ABS, ABS_MT_SLOT, slot),
            RawEvdevEvent::touch(t_ms, EV_ABS, ABS_MT_TRACKING_ID, -1),
            RawEvdevEvent::touch_syn(t_ms),
        ]
    }

    fn pen_hover(t_ms: u64, in_range: bool) -> RawEvdevEvent {
        RawEvdevEvent::pen(t_ms, EV_KEY, BTN_TOOL_PEN, i32::from(in_range))
    }

    fn sorted(mut events: Vec<RawEvdevEvent>) -> Vec<RawEvdevEvent> {
        events.sort_by_key(|e| e.t_ms);
        events
    }

    fn forwarded_tracking_downs(events: &[RawEvdevEvent]) -> Vec<i32> {
        events
            .iter()
            .filter(|e| {
                e.source == EvdevSource::Touchscreen
                    && e.ev_type == EV_ABS
                    && e.code == ABS_MT_TRACKING_ID
                    && e.value >= 0
            })
            .map(|e| e.value)
            .collect()
    }

    fn forwarded_tracking_ups(events: &[RawEvdevEvent]) -> Vec<i32> {
        events
            .iter()
            .filter(|e| {
                e.source == EvdevSource::Touchscreen
                    && e.ev_type == EV_ABS
                    && e.code == ABS_MT_TRACKING_ID
                    && e.value < 0
            })
            .map(|e| e.value)
            .collect()
    }

    fn has_pen_event(events: &[RawEvdevEvent], code: u16, value: i32) -> bool {
        events.iter().any(|e| {
            e.source == EvdevSource::Pen && e.ev_type == EV_KEY && e.code == code && e.value == value
        })
    }

    #[test]
    fn c4_palm_before_pen_10_to_60ms_suppressed_with_zero_false_kills() {
        // Acceptance #1: palm lands first, pen hover enters 10..60 ms later (every integer ms
        // in the range). Every delay must drop the palm, keep the pen event, and forward a later
        // legit finger.
        for delay_ms in 10u64..=60 {
            let mut trace = Vec::new();
            // Palm contact: large ellipse (4200 raw units ~ 42 mm), stationary.
            trace.extend(contact_frame(0, 0, 7, 12_000, 9_000, 4_200, 3_100));
            trace.extend(move_frame(5, 0, 12_004, 9_002, 4_200, 3_080));
            // Pen proximity enters after `delay_ms`.
            trace.push(pen_hover(delay_ms, true));
            // A real small finger lands after pen proximity -> must pass (zero false kill).
            trace.extend(contact_frame(delay_ms + 8, 1, 8, 6_000, 5_000, 850, 180));
            trace.extend(move_frame(delay_ms + 12, 1, 6_030, 5_012, 860, 190));
            trace.extend(lift_frame(delay_ms + 16, 1));
            // Palm finally lifts; since it was never forwarded its release is swallowed.
            trace.extend(lift_frame(delay_ms + 2, 0));

            let (out, stats) = replay_trace(PalmRejectConfig::default(), &sorted(trace));
            assert_eq!(
                stats.contacts_suppressed, 1,
                "delay {delay_ms} ms: palm must be suppressed exactly once"
            );
            assert_eq!(
                stats.contacts_forwarded, 1,
                "delay {delay_ms} ms: only the legit finger may be forwarded"
            );
            let downs = forwarded_tracking_downs(&out);
            assert!(
                !downs.contains(&7),
                "delay {delay_ms} ms: palm tracking id leaked: {downs:?}"
            );
            assert!(
                downs.contains(&8),
                "delay {delay_ms} ms: legit finger false-killed: {downs:?}"
            );
            assert!(
                forwarded_tracking_ups(&out).contains(&-1),
                "delay {delay_ms} ms: legit finger up missing"
            );
            assert!(has_pen_event(&out, BTN_TOOL_PEN, 1), "pen hover lost");
            // Palm had no forwarded down/up events (zero leak).
            assert_eq!(
                out.iter()
                    .filter(|e| e.source == EvdevSource::Touchscreen && e.code == ABS_MT_TRACKING_ID && e.value == 7)
                    .count(),
                0
            );
        }
    }

    #[test]
    fn c4_palm_big_contact_move_over_window_does_not_cause_false_kill() {
        // When the staging window expires with no pen, the large contact is released and its
        // full buffered down/move frame reaches the downstream consumer.
        let mut trace = Vec::new();
        trace.extend(contact_frame(0, 0, 11, 10_000, 8_000, 3_800, 2_700));
        trace.extend(move_frame(10, 0, 10_010, 8_004, 3_800, 2_700));
        let events = sorted(trace);
        let (out, stats) = replay_trace_until(PalmRejectConfig::default(), &events, 120);
        assert_eq!(stats.contacts_suppressed, 0);
        assert_eq!(stats.contacts_forwarded, 1);
        assert_eq!(stats.large_contacts_staged, 1);
        assert_eq!(forwarded_tracking_downs(&out), vec![11]);
        assert!(out.iter().any(|e| e.code == ABS_MT_POSITION_X && e.value == 10_010));
    }

    #[test]
    fn c4_pure_finger_fast_slide_is_never_suppressed_or_delayed() {
        // Acceptance #2: pure finger fast horizontal swipe (major 900 << palm threshold).
        let mut trace = Vec::new();
        let mut t = 0u64;
        trace.extend(contact_frame(t, 0, 21, 2_000, 9_000, 900, 150));
        let mut x = 2_000;
        for _ in 0..6 {
            t += 4;
            x += 4_000;
            trace.extend(move_frame(t, 0, x, 9_006, 940, 170));
        }
        trace.extend(lift_frame(t + 4, 0));
        let raw_events = trace.len();
        let original_non_syn = trace.iter().filter(|e| !e.is_syn()).count();
        let (out, stats) = replay_trace(PalmRejectConfig::default(), &sorted(trace));
        assert_eq!(stats.contacts_suppressed, 0);
        assert_eq!(stats.contacts_forwarded, 1);
        assert_eq!(stats.large_contacts_staged, 0);
        let downs = forwarded_tracking_downs(&out);
        assert_eq!(downs, vec![21]);
        // Every touch event (down, moves, lift) was forwarded (SYNs may be duplicated).
        let forwarded_non_syn = out.iter().filter(|e| !e.is_syn()).count();
        assert_eq!(forwarded_non_syn, original_non_syn, "raw {raw_events} events");

        // Borderline: finger whose major momentarily crosses palm threshold still flushes by speed.
        let mut trace = Vec::new();
        trace.extend(contact_frame(0, 0, 22, 2_000, 9_000, 2_600, 200));
        trace.extend(move_frame(4, 0, 2_500, 9_000, 2_700, 200));
        trace.extend(move_frame(8, 0, 4_500, 9_000, 2_700, 200));
        trace.extend(move_frame(12, 0, 8_500, 9_000, 2_700, 200));
        trace.extend(lift_frame(16, 0));
        let (out, stats) = replay_trace_until(PalmRejectConfig::default(), &sorted(trace), 20);
        assert_eq!(stats.contacts_suppressed, 0);
        assert_eq!(stats.contacts_forwarded, 1);
        assert!(
            stats.fast_slide_releases >= 1,
            "speed guard must release borderline fast swipe"
        );
        assert_eq!(forwarded_tracking_downs(&out), vec![22]);
        assert!(out
            .iter()
            .any(|e| e.code == ABS_MT_POSITION_X && e.value == 8_500));
    }

    #[test]
    fn c4_two_finger_pinch_is_never_false_killed() {
        // Acceptance #3: two-finger spread/pinch gesture, both fingers normal and complementary.
        let mut trace = Vec::new();
        trace.extend(contact_frame(0, 0, 31, 10_000, 9_000, 1_100, 300));
        trace.extend(contact_frame(4, 1, 32, 14_000, 9_000, 1_050, 280));
        for step in 1..=8u64 {
            let t = 4 + step * 6;
            trace.extend(move_frame(t, 0, 10_000 - (step as i32) * 800, 9_000, 1_100, 300));
            trace.extend(move_frame(t + 2, 1, 14_000 + (step as i32) * 800, 9_000, 1_050, 280));
        }
        trace.extend(lift_frame(58, 0));
        trace.extend(lift_frame(62, 1));

        let (out, stats) = replay_trace(PalmRejectConfig::default(), &sorted(trace));
        assert_eq!(stats.contacts_suppressed, 0);
        assert_eq!(stats.contacts_forwarded, 2);
        let downs = forwarded_tracking_downs(&out);
        assert!(downs.contains(&31) && downs.contains(&32), "downs: {downs:?}");
        // All move positions reached downstream.
        for step in 1..=8i32 {
            assert!(out
                .iter()
                .any(|e| e.code == ABS_MT_POSITION_X && e.value == 10_000 - step * 800));
            assert!(out
                .iter()
                .any(|e| e.code == ABS_MT_POSITION_X && e.value == 14_000 + step * 800));
        }

        // Stress guard: first contact has palm-sized major, second finger arrives within 4 ms
        // (and pen hovers at 20 ms). Multi-touch guard must still forward BOTH fingers.
        let mut trace = Vec::new();
        trace.extend(contact_frame(0, 0, 41, 10_000, 9_000, 2_900, 700));
        trace.extend(contact_frame(4, 1, 42, 15_000, 9_000, 1_000, 250));
        trace.push(pen_hover(20, true));
        trace.extend(lift_frame(30, 0));
        trace.extend(lift_frame(34, 1));
        let (out, stats) = replay_trace_until(PalmRejectConfig::default(), &sorted(trace), 40);
        assert_eq!(stats.contacts_suppressed, 0);
        assert_eq!(stats.contacts_forwarded, 2);
        assert!(stats.multitouch_releases >= 1 || stats.large_contacts_staged == 0);
        let downs = forwarded_tracking_downs(&out);
        assert!(downs.contains(&41) && downs.contains(&42), "downs: {downs:?}");
    }

    #[test]
    fn c4_pen_already_hovering_suppresses_large_contact_immediately_and_slot_reuse_recovers() {
        // Pen enters proximity BEFORE the palm touches down: immediate suppression, no window wait.
        let mut trace = Vec::new();
        trace.push(pen_hover(0, true));
        trace.extend(contact_frame(4, 0, 51, 11_000, 7_000, 4_000, 3_000));
        trace.extend(move_frame(8, 0, 11_010, 7_005, 4_000, 3_000));
        trace.extend(lift_frame(12, 0));
        let (out, stats) = replay_trace(PalmRejectConfig::default(), &sorted(trace));
        assert_eq!(stats.contacts_suppressed, 1);
        assert_eq!(stats.contacts_forwarded, 0);
        assert!(!forwarded_tracking_downs(&out).contains(&51));
        assert!(has_pen_event(&out, BTN_TOOL_PEN, 1));

        // Pen leaves proximity, slot is reused by a real finger -> passes normally.
        let mut trace = Vec::new();
        trace.push(pen_hover(0, true));
        trace.extend(contact_frame(4, 0, 52, 11_000, 7_000, 4_000, 3_000));
        trace.extend(lift_frame(10, 0));
        trace.push(pen_hover(12, false));
        trace.extend(contact_frame(20, 0, 53, 9_000, 6_000, 900, 160));
        trace.extend(lift_frame(26, 0));
        let (out, stats) = replay_trace_until(PalmRejectConfig::default(), &sorted(trace), 30);
        assert_eq!(stats.contacts_suppressed, 1);
        assert_eq!(stats.contacts_forwarded, 1);
        let downs = forwarded_tracking_downs(&out);
        assert!(!downs.contains(&52));
        assert!(downs.contains(&53));
    }

    #[test]
    fn c4_large_contact_lift_before_window_passes_and_config_threshold_is_respected() {
        // A quick large tap that lifts inside the staging window with no pen is a finger press.
        let mut trace = Vec::new();
        trace.extend(contact_frame(0, 0, 61, 12_000, 9_000, 2_500, 800));
        trace.extend(lift_frame(12, 0));
        let (out, stats) = replay_trace_until(PalmRejectConfig::default(), &sorted(trace), 40);
        assert_eq!(stats.contacts_suppressed, 0);
        assert_eq!(stats.contacts_forwarded, 1);
        assert!(forwarded_tracking_downs(&out).contains(&61));

        // Custom threshold: a 2500-major contact is treated as an ordinary finger when raised to 3000.
        let cfg = PalmRejectConfig {
            palm_major_min: 3_000,
            ..Default::default()
        };
        let mut filter = NvtPalmFilter::new(cfg);
        let mut out = Vec::new();
        for ev in sorted(contact_frame(0, 0, 62, 12_000, 9_000, 2_500, 800)) {
            out.extend(filter.push(ev));
        }
        assert_eq!(filter.stats().large_contacts_staged, 0);
        assert!(forwarded_tracking_downs(&out).contains(&62));
    }

    #[test]
    fn c4_handoff_beyond_max_hold_documents_upper_boundary() {
        // 60 ms pen approach is the last in-spec delay; pen arriving after palm_hold_max_ms
        // (70 ms by default) intentionally releases the contact first (B6 070008 covers 60..80).
        let mut trace = Vec::new();
        trace.extend(contact_frame(0, 0, 71, 12_000, 9_000, 4_200, 3_100));
        trace.push(pen_hover(75, true));
        let (out, stats) = replay_trace_until(PalmRejectConfig::default(), &sorted(trace), 80);
        assert_eq!(stats.contacts_suppressed, 0);
        assert_eq!(stats.contacts_forwarded, 1);
        assert!(forwarded_tracking_downs(&out).contains(&71));
        // And 69 ms (inside max hold) is still suppressed.
        let mut trace = Vec::new();
        trace.extend(contact_frame(0, 0, 72, 12_000, 9_000, 4_200, 3_100));
        trace.push(pen_hover(69, true));
        let (out, stats) = replay_trace_until(PalmRejectConfig::default(), &sorted(trace), 80);
        assert_eq!(stats.contacts_suppressed, 1);
        assert_eq!(stats.contacts_forwarded, 0);
        assert!(!forwarded_tracking_downs(&out).contains(&72));
    }
}
