// SPDX-License-Identifier: MIT
use super::{set_autobright, set_charge_limit, sync_display_ctm_and_hz, ShellPrefs};
use std::sync::{mpsc, OnceLock};
use tb520fu_sys::config::ConfigStore;

/// Only the changed preference crosses the queue. An external settings update
/// between two taps must not be replaced by an earlier full ShellPrefs snapshot.
pub(super) enum BackendIntent {
    Set(&'static str, String),
    AutoBrightness(bool),
    ChargeLimit(u8),
}

impl BackendIntent {
    pub fn send(self) {
        static WORKER: OnceLock<mpsc::Sender<BackendIntent>> = OnceLock::new();
        let sender = WORKER.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<BackendIntent>();
            std::thread::spawn(move || {
                for intent in rx {
                    intent.apply();
                }
            });
            tx
        });
        if sender.send(self).is_err() {
            eprintln!("Control center settings worker stopped");
        }
    }

    pub fn tiles(prefs: &ShellPrefs) {
        if let Ok(value) = serde_json::to_string(&prefs.cc_tiles) {
            Self::Set("cc_tiles", value).send();
        }
    }

    fn apply(self) {
        match self {
            Self::AutoBrightness(on) => set_autobright(on),
            Self::ChargeLimit(pct) => set_charge_limit(pct),
            Self::Set(field, value) => {
                let store = ConfigStore::global();
                if store.apply_kv(field, &value).is_err() {
                    eprintln!("Control center preference write failed for {field}");
                    return;
                }
                let prefs = ShellPrefs::from_config_store(store);
                if matches!(field, "high_refresh" | "night_light" | "reading_mode") {
                    sync_display_ctm_and_hz(&prefs, false);
                }
                prefs.sync_in_memory_snapshot();
            }
        }
    }
}
