// SPDX-License-Identifier: MIT
//! Magnetic pen-slot watcher (`hall-keys` `EV_SW` / `SW_PEN_INSERTED`) and the configurable
//! "pen lifted out of the magnetic slot" quick action (`none` / `quick_note` / `pen_orb`).
//!
//! The real hardware reports `SW_PEN_INSERTED` (`0x0f`, capability bitmask `sw=0x8000` seen in
//! `docs/PVE-BATCH-WORKORDER.md` C4) as `1` while the stylus sits in its magnetic slot and `0`
//! once lifted. This module keeps the debounce/edge state machine pure and deterministic so it
//! can be unit-tested without touching `/dev/input`.

use crate::nvt_palm::{EV_SW, SW_PEN_INSERTED};

/// Selectable auto-trigger actions when the stylus is lifted from its magnetic slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PenSlotAction {
    /// Disabled (default; preserves previous shell behaviour until user opts in).
    None,
    /// Open / focus the floating Quick Note pad (速记画板).
    QuickNote,
    /// Show and expand the floating stylus tool orb (悬浮笔工具环).
    PenOrb,
}

/// `(config id, 中文 label)` table shared by `tb520fu-sys` config validation and settings/CLI.
pub const PEN_SLOT_ACTIONS: &[(&str, &str)] = &[
    ("none", "无动作"),
    ("quick_note", "快速便签"),
    ("pen_orb", "悬浮笔工具环"),
];

impl PenSlotAction {
    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "quick_note" => Self::QuickNote,
            "pen_orb" => Self::PenOrb,
            _ => Self::None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::QuickNote => "quick_note",
            Self::PenOrb => "pen_orb",
        }
    }

    pub fn is_valid_id(s: &str) -> bool {
        PEN_SLOT_ACTIONS.iter().any(|&(id, _)| id == s.trim())
    }
}

/// State transitions emitted by [`PenSlotWatcher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PenSlotEvent {
    /// Pen became stably docked in the magnetic slot (`SW_PEN_INSERTED = 1`).
    Docked,
    /// Pen was stably lifted out of the magnetic slot (`SW_PEN_INSERTED: 1 -> 0`).
    /// This is the only event that should trigger a number of quick actions.
    Removed,
}

/// Deterministic debounced magnetic pen-slot edge detector.
///
/// Inputs are explicit `now_ms` timestamps and the raw `SW_PEN_INSERTED` value (`true` = docked).
/// `prime()` seeds the initial state at startup so a pen that is already out of its slot at boot
/// never fires a spurious trigger.
#[derive(Debug, Clone)]
pub struct PenSlotWatcher {
    debounce_ms: u64,
    cooldown_ms: u64,
    stable_docked: Option<bool>,
    pending: Option<(bool, u64)>,
    last_removed_at_ms: Option<u64>,
}

impl Default for PenSlotWatcher {
    fn default() -> Self {
        Self::new(PenSlotWatcher::DEFAULT_DEBOUNCE_MS, PenSlotWatcher::DEFAULT_COOLDOWN_MS)
    }
}

impl PenSlotWatcher {
    pub const DEFAULT_DEBOUNCE_MS: u64 = 220;
    pub const DEFAULT_COOLDOWN_MS: u64 = 600;

    pub fn new(debounce_ms: u64, cooldown_ms: u64) -> Self {
        Self {
            debounce_ms,
            cooldown_ms,
            stable_docked: None,
            pending: None,
            last_removed_at_ms: None,
        }
    }

    /// Seed the initial hardware state (via `EVIOCGSW`) without producing an event.
    pub fn prime(&mut self, docked: bool) {
        self.stable_docked = Some(docked);
        self.pending = None;
    }

    /// Feed a debounced `SW_PEN_INSERTED` value. Returns a committed transition when
    /// `debounce_ms == 0`; otherwise wait for [`Self::tick`] at `next_deadline_ms()`.
    pub fn observe(&mut self, now_ms: u64, docked: bool) -> Option<PenSlotEvent> {
        if self.pending.is_none() && self.stable_docked == Some(docked) {
            return None;
        }
        if self.pending.is_some_and(|(v, _)| v == docked) {
            // Same raw level repeated: keep the original transition timestamp.
            if self.debounce_ms == 0 {
                return self.tick(now_ms);
            }
            return None;
        }
        self.pending = Some((docked, now_ms));
        if self.debounce_ms == 0 {
            return self.tick(now_ms);
        }
        None
    }

    /// Feed a raw evdev event tuple; only `EV_SW / SW_PEN_INSERTED` affects the watcher.
    pub fn observe_sw_event(
        &mut self,
        now_ms: u64,
        ev_type: u16,
        code: u16,
        value: i32,
    ) -> Option<PenSlotEvent> {
        if ev_type == EV_SW && code == SW_PEN_INSERTED {
            self.observe(now_ms, value != 0)
        } else {
            None
        }
    }

    /// When a debounce timer needs a `tick` call.
    pub fn next_deadline_ms(&self) -> Option<u64> {
        self.pending
            .map(|(_, since)| since.saturating_add(self.debounce_ms))
    }

    /// Commit a pending level change once it has remained stable for `debounce_ms`.
    pub fn tick(&mut self, now_ms: u64) -> Option<PenSlotEvent> {
        let (value, since) = self.pending?;
        if now_ms < since.saturating_add(self.debounce_ms) {
            return None;
        }
        self.pending = None;
        let prev = self.stable_docked;
        self.stable_docked = Some(value);
        if prev == Some(value) {
            return None;
        }
        match (prev, value) {
            (Some(true), false) => {
                if self
                    .last_removed_at_ms
                    .is_some_and(|t| now_ms.saturating_sub(t) < self.cooldown_ms)
                {
                    None
                } else {
                    self.last_removed_at_ms = Some(now_ms);
                    Some(PenSlotEvent::Removed)
                }
            }
            (Some(false), true) => Some(PenSlotEvent::Docked),
            // Unknown initial state: adopt it silently (prime() normally handles boot).
            (None, _) => None,
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c4_pen_slot_action_parse_and_validity() {
        assert_eq!(PenSlotAction::parse("quick_note"), PenSlotAction::QuickNote);
        assert_eq!(PenSlotAction::parse(" pen_orb "), PenSlotAction::PenOrb);
        assert_eq!(PenSlotAction::parse("none"), PenSlotAction::None);
        assert_eq!(PenSlotAction::parse("bogus"), PenSlotAction::None);
        assert!(PenSlotAction::is_valid_id("quick_note"));
        assert!(PenSlotAction::is_valid_id("pen_orb"));
        assert!(PenSlotAction::is_valid_id("none"));
        assert!(!PenSlotAction::is_valid_id("bogus"));
        for (id, _) in PEN_SLOT_ACTIONS {
            assert_eq!(PenSlotAction::parse(id).as_str(), *id);
        }
    }

    #[test]
    fn c4_pen_slot_removal_triggers_once_after_debounce() {
        let mut w = PenSlotWatcher::new(220, 600);
        w.prime(true); // pen in slot at boot
        // Removal is raw at 1000, commits at 1220.
        assert_eq!(w.observe(1000, false), None);
        assert_eq!(w.next_deadline_ms(), Some(1220));
        assert_eq!(w.tick(1219), None);
        assert_eq!(w.tick(1220), Some(PenSlotEvent::Removed));
        assert_eq!(w.next_deadline_ms(), None);
        // Holding removed emits nothing further.
        assert_eq!(w.observe(1300, false), None);
        assert_eq!(w.tick(1400), None);
        // Re-dock commits Docked, then next removal fires again after cooldown.
        assert_eq!(w.observe(2000, true), None);
        assert_eq!(w.tick(2220), Some(PenSlotEvent::Docked));
        assert_eq!(w.observe(3000, false), None);
        assert_eq!(w.tick(3220), Some(PenSlotEvent::Removed));
    }

    #[test]
    fn c4_pen_slot_already_removed_at_boot_does_not_spuriously_trigger() {
        let mut w = PenSlotWatcher::default();
        w.prime(false); // pen already out of slot at login
        assert_eq!(w.observe(500, false), None);
        assert_eq!(w.tick(900), None);
        // Inserting later records Docked, then a real removal triggers.
        assert_eq!(w.observe(1000, true), None);
        assert_eq!(w.tick(1220), Some(PenSlotEvent::Docked));
        assert_eq!(w.observe(2000, false), None);
        assert_eq!(w.tick(2220), Some(PenSlotEvent::Removed));
    }

    #[test]
    fn c4_pen_slot_bounce_inside_debounce_window_is_filtered() {
        let mut w = PenSlotWatcher::new(220, 600);
        w.prime(true);
        // Raw low for 100 ms then high again -> must not trigger removal.
        assert_eq!(w.observe(1000, false), None);
        assert_eq!(w.observe(1100, true), None);
        assert_eq!(w.tick(1100), None);
        assert_eq!(w.tick(1320), None); // commits back to stable true, no event
        assert_eq!(w.stable_docked_for_test(), Some(true));
        // A sustained removal afterwards still fires.
        assert_eq!(w.observe(2000, false), None);
        assert_eq!(w.tick(2220), Some(PenSlotEvent::Removed));
    }

    #[test]
    fn c4_pen_slot_observe_sw_event_filters_other_switches_and_edges() {
        let mut w = PenSlotWatcher::new(0, 0);
        w.prime(true);
        // Folding keyboard SW_TABLET_MODE (0x01) must be ignored.
        assert_eq!(
            w.observe_sw_event(100, crate::nvt_palm::EV_SW, crate::nvt_palm::SW_TABLET_MODE, 1),
            None
        );
        // Wrong event type ignored.
        assert_eq!(w.observe_sw_event(100, crate::nvt_palm::EV_KEY, SW_PEN_INSERTED, 0), None);
        // Real SW_PEN_INSERTED falling edge triggers immediately with zero debounce.
        assert_eq!(
            w.observe_sw_event(200, EV_SW, SW_PEN_INSERTED, 0),
            Some(PenSlotEvent::Removed)
        );
    }

    #[test]
    fn c4_pen_slot_cooldown_suppresses_rapid_duplicate_removal_bounce() {
        let mut w = PenSlotWatcher::new(10, 600);
        w.prime(true);
        w.observe(1000, false);
        assert_eq!(w.tick(1010), Some(PenSlotEvent::Removed));
        // Re-insert and remove again inside cooldown -> no duplicate trigger.
        w.observe(1020, true);
        assert_eq!(w.tick(1030), Some(PenSlotEvent::Docked));
        w.observe(1040, false);
        assert_eq!(w.tick(1050), None);
        // After cooldown a normal removal still triggers.
        w.observe(2000, true);
        assert_eq!(w.tick(2010), Some(PenSlotEvent::Docked));
        w.observe(3000, false);
        assert_eq!(w.tick(3010), Some(PenSlotEvent::Removed));
    }

    impl PenSlotWatcher {
        fn stable_docked_for_test(&self) -> Option<bool> {
            self.stable_docked
        }
    }
}
