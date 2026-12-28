// SPDX-License-Identifier: MIT
//! Event-driven magnetic keyboard & 2-in-1 physical posture watcher.
//!
//! Backed by `tb520fu_sys::posture` (`poll(2)` on `/dev/input/by-path` `inotify`,
//! `platform-888000.serial-event` `EV_SW` stream, `NETLINK_KOBJECT_UEVENT`, and kernel `0012`
//! `serial1-0/{posture,lid_closed,tablet_mode}` sysfs) — zero 500 ms timer polling.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use tb520fu_sys::posture::{spawn_posture_watcher, PhysicalPosture, SharedPosture};

use crate::fcitx::FcitxCmd;

#[derive(Clone)]
pub struct KbdState {
    pub present: Arc<AtomicBool>,
    pub tablet_mode: Arc<AtomicBool>,
    inner: SharedPosture,
}

impl Default for KbdState {
    fn default() -> Self {
        Self::new()
    }
}

impl KbdState {
    pub fn new() -> Self {
        let inner = SharedPosture::new();
        Self {
            present: inner.kbd_present.clone(),
            tablet_mode: inner.tablet_mode.clone(),
            inner,
        }
    }

    pub fn posture(&self) -> PhysicalPosture {
        self.inner.posture()
    }

    pub fn refresh(&self) -> (bool, bool) {
        let p = self.inner.refresh();
        (p != PhysicalPosture::DetachedTablet, p.is_touch_primary())
    }

    pub fn should_prime(&self) -> bool {
        self.inner.should_prime_osk()
    }
}

pub fn spawn_kbd_watcher(
    state: KbdState,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<FcitxCmd>,
) {
    spawn_posture_watcher(state.inner, move |prev, next| {
        tb520fu_sys::journal::info(
            "tb520fu-osk",
            "posture_changed",
            serde_json::json!({
                "prev": format!("{prev:?}"),
                "next": format!("{next:?}"),
            }),
        );
        if !prev.is_touch_primary() && next.is_touch_primary() {
            let _ = cmd_tx.send(FcitxCmd::PrimeOnScreenMode);
        }
    });
}
