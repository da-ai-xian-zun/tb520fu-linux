// SPDX-License-Identifier: MIT
//! Presence wake (`ads610x` dToF `presence` 65614 / `wake_presence` 65619) +
//! optional local lightweight face unlock backend.
//!
//! Pure state machine; no hardware access.  The desktop layer feeds ToF
//! presence events and an "screen is now on" ack, executes the returned
//! [`WakeAction`] (wake screen via logind/Niri, open front camera, run the
//! face backend, unlock or relock via PAM/greetd).
//!
//! Security: this path is explicitly [`SecurityLevel::Weak`] and weaker than
//! 3D structured-light / IR depth biometrics; it is **off by default**
//! (`PresenceWakeConfig::enabled == false`), and the settings switch must show
//! [`crate::config::SECURITY_WARNING_ZH`] / [`crate::config::SECURITY_WARNING_EN`].

use serde::{Deserialize, Serialize};

use crate::config::{PresenceWakeConfig, SecurityLevel, SECURITY_WARNING_EN};
use crate::face::{verify_embedding, Embedding, FaceThreshold, MatchReason};

/// Security note exposed to the settings UI / CLI.
pub fn security_note() -> &'static str {
    SECURITY_WARNING_EN
}

/// Security level of this wake+face path. Always weak (never 3D structured light).
pub const SECURITY_LEVEL: SecurityLevel = SecurityLevel::Weak;

/// Input event from the libssc bridge (`ssc-sensord` NDJSON `presence` event)
/// plus screen state.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PresenceEvent {
    /// Person present in front of the ToF (`data[0] >= 0.5`).
    pub present: bool,
    /// Event originated from the vendor `wake_presence` (65619) sensor.
    pub wake: bool,
    /// Raw sensor value (finite, sanitized).
    pub raw: f32,
    /// SSC accuracy 0..3.
    pub accuracy: i32,
    /// Monotonic milliseconds.
    pub now_ms: u64,
    /// Screen is currently locked.
    pub screen_locked: bool,
    /// Screen is currently on.
    pub screen_on: bool,
}

impl PresenceEvent {
    /// Construct a sanitized event (NaN/Inf raw becomes 0.0).
    pub fn sanitized(mut self) -> Self {
        if !self.raw.is_finite() {
            self.raw = 0.0;
        }
        self.accuracy = self.accuracy.clamp(0, 3);
        self
    }
}

/// Action requested by the state machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WakeAction {
    Ignore { reason: &'static str },
    /// Ask the desktop layer to turn the screen on (ToF presence wake).
    WakeScreen { reason: &'static str },
    /// The screen came on after a presence wake; run local face verification.
    StartFaceVerify { timeout_ms: u64 },
    /// Identity confirmed; unlock via PAM/greetd.
    Unlock { score: f32, method: &'static str },
    /// Verification failed / timed out / presence left; keep locked.
    Relock { reason: &'static str },
    /// Too many failures; enter lockout until `until_ms` (also relocks).
    LockOut { until_ms: u64, reason: &'static str },
}

impl WakeAction {
    pub fn is_ignore(&self) -> bool {
        matches!(self, WakeAction::Ignore { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    /// Presence wake emitted; waiting for the screen to actually turn on.
    ScreenOnPending { since_ms: u64 },
    /// Screen on; waiting for the face backend result before deadline.
    FaceVerifying { deadline_ms: u64 },
    LockedOut { until_ms: u64 },
}

/// Presence wake + face unlock state machine.
#[derive(Debug, Clone)]
pub struct WakeStateMachine {
    cfg: PresenceWakeConfig,
    state: State,
    present_since_ms: Option<u64>,
    cooldown_until_ms: u64,
    failures_ms: Vec<u64>,
    last_unlock_score: Option<f32>,
}

impl WakeStateMachine {
    pub fn new(cfg: PresenceWakeConfig) -> Self {
        let cfg = cfg.sanitized();
        Self {
            cfg,
            state: State::Idle,
            present_since_ms: None,
            cooldown_until_ms: 0,
            failures_ms: Vec::new(),
            last_unlock_score: None,
        }
    }

    pub fn from_settings(settings: &crate::config::SensorSettings) -> Self {
        Self::new(settings.presence_wake.clone())
    }

    pub fn config(&self) -> &PresenceWakeConfig {
        &self.cfg
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.cfg.enabled = enabled;
        if !enabled {
            self.state = State::Idle;
            self.present_since_ms = None;
        }
    }

    pub fn security_level(&self) -> SecurityLevel {
        // Never reports anything stronger than weak for this path.
        SECURITY_LEVEL
    }

    pub fn is_verifying(&self) -> bool {
        matches!(self.state, State::FaceVerifying { .. })
    }

    pub fn is_locked_out(&self, now_ms: u64) -> bool {
        matches!(self.state, State::LockedOut { until_ms } if now_ms < until_ms)
    }

    pub fn last_unlock_score(&self) -> Option<f32> {
        self.last_unlock_score
    }

    fn prune_failures(&mut self, now_ms: u64) {
        let window = self.cfg.attempt_window_ms;
        self.failures_ms
            .retain(|&t| now_ms.saturating_sub(t) <= window && t <= now_ms);
    }

    fn record_failure(&mut self, now_ms: u64) -> u32 {
        self.prune_failures(now_ms);
        self.failures_ms.push(now_ms);
        self.failures_ms.len() as u32
    }

    fn fail_or_lock(&mut self, now_ms: u64, reason: &'static str) -> WakeAction {
        let n = self.record_failure(now_ms);
        self.present_since_ms = None;
        if n >= self.cfg.max_attempts {
            let until = now_ms.saturating_add(self.cfg.lockout_ms);
            self.state = State::LockedOut { until_ms: until };
            WakeAction::LockOut {
                until_ms: until,
                reason: "max_face_attempts",
            }
        } else {
            self.state = State::Idle;
            WakeAction::Relock { reason }
        }
    }

    /// Handle a ToF presence event.
    pub fn on_presence(&mut self, ev: PresenceEvent) -> WakeAction {
        let ev = ev.sanitized();
        let now = ev.now_ms;

        if !self.cfg.enabled {
            return WakeAction::Ignore {
                reason: "disabled_by_default_setting",
            };
        }

        // Expire lockout first.
        if let State::LockedOut { until_ms } = self.state {
            if now >= until_ms {
                self.state = State::Idle;
                self.failures_ms.clear();
            } else {
                return WakeAction::Ignore { reason: "lockout" };
            }
        }

        // While verifying, a presence loss cancels the attempt and relocks.
        if matches!(self.state, State::FaceVerifying { .. }) {
            if !ev.present {
                self.present_since_ms = None;
                return match self.fail_or_lock(now, "presence_lost_during_verify") {
                    WakeAction::LockOut { until_ms, reason } => {
                        WakeAction::LockOut { until_ms, reason }
                    }
                    _ => WakeAction::Relock {
                        reason: "presence_lost_during_verify",
                    },
                };
            }
            return WakeAction::Ignore {
                reason: "verification_in_progress",
            };
        }

        if ev.accuracy < self.cfg.min_accuracy {
            return WakeAction::Ignore {
                reason: "low_accuracy",
            };
        }

        if !ev.screen_locked {
            self.present_since_ms = None;
            return WakeAction::Ignore {
                reason: "screen_not_locked",
            };
        }

        if !ev.present {
            self.present_since_ms = None;
            return WakeAction::Ignore {
                reason: "no_presence",
            };
        }

        // Cooldown dominates debounce: while cooling down, repeated presence
        // must not keep a stale debounce timer alive.
        if now < self.cooldown_until_ms {
            return WakeAction::Ignore { reason: "cooldown" };
        }

        let since = *self.present_since_ms.get_or_insert(now);
        if now.saturating_sub(since) < self.cfg.debounce_ms {
            return WakeAction::Ignore {
                reason: "debounce",
            };
        }

        if ev.screen_on {
            return WakeAction::Ignore {
                reason: "screen_already_on",
            };
        }

        // Trigger a single wake; arm cooldown immediately so repeated ToF
        // events while the panel powers up cannot re-trigger.
        self.cooldown_until_ms = now.saturating_add(self.cfg.cooldown_ms);
        self.present_since_ms = Some(now);
        self.state = State::ScreenOnPending { since_ms: now };
        WakeAction::WakeScreen {
            reason: if ev.wake { "wake_presence" } else { "presence" },
        }
    }

    /// Desktop layer notifies that the screen is on after a wake request.
    pub fn on_screen_on(&mut self, now_ms: u64) -> WakeAction {
        if !self.cfg.enabled {
            self.state = State::Idle;
            return WakeAction::Ignore {
                reason: "disabled_by_default_setting",
            };
        }
        match self.state {
            State::ScreenOnPending { .. } => {
                if self.cfg.require_face_confirmation {
                    let deadline = now_ms.saturating_add(self.cfg.face_timeout_ms);
                    self.state = State::FaceVerifying {
                        deadline_ms: deadline,
                    };
                    WakeAction::StartFaceVerify {
                        timeout_ms: self.cfg.face_timeout_ms,
                    }
                } else {
                    self.state = State::Idle;
                    WakeAction::Unlock {
                        score: 0.0,
                        method: "presence-only-weak",
                    }
                }
            }
            _ => WakeAction::Ignore {
                reason: "no_pending_wake",
            },
        }
    }

    /// Feed the local face verification result.
    pub fn on_face_result(&mut self, accepted: bool, score: f32, now_ms: u64) -> WakeAction {
        if !self.cfg.enabled {
            return WakeAction::Ignore {
                reason: "disabled_by_default_setting",
            };
        }
        if !matches!(self.state, State::FaceVerifying { .. }) {
            return WakeAction::Ignore {
                reason: "not_verifying",
            };
        }
        let score = if score.is_finite() {
            score.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        if accepted {
            self.state = State::Idle;
            self.last_unlock_score = Some(score);
            return WakeAction::Unlock {
                score,
                method: "face-arcface-int8",
            };
        }
        match self.fail_or_lock(now_ms, "face_rejected") {
            WakeAction::LockOut { until_ms, reason } => {
                WakeAction::LockOut { until_ms, reason }
            }
            _ => WakeAction::Relock {
                reason: "face_rejected",
            },
        }
    }

    /// Convenience: run a probe embedding against enrolled templates for the
    /// current verification state.
    pub fn on_face_embedding(
        &mut self,
        probe: &Embedding,
        enrolled: &[Embedding],
        now_ms: u64,
    ) -> WakeAction {
        if !self.cfg.enabled {
            return WakeAction::Ignore {
                reason: "disabled_by_default_setting",
            };
        }
        if !matches!(self.state, State::FaceVerifying { .. }) {
            return WakeAction::Ignore {
                reason: "not_verifying",
            };
        }
        let thr = FaceThreshold::from_config(&self.cfg);
        match verify_embedding(probe, enrolled, thr) {
            Ok(decision) => self.on_face_result(decision.accepted, decision.best_similarity, now_ms),
            Err(_) => self.on_face_result(false, 0.0, now_ms),
        }
    }

    /// Periodic tick: handle face verification timeout and lockout expiry.
    pub fn tick(&mut self, now_ms: u64) -> WakeAction {
        if !self.cfg.enabled {
            return WakeAction::Ignore {
                reason: "disabled_by_default_setting",
            };
        }
        match self.state {
            State::FaceVerifying { deadline_ms } if now_ms >= deadline_ms => {
                match self.fail_or_lock(now_ms, "face_timeout") {
                    WakeAction::LockOut { until_ms, reason } => {
                        WakeAction::LockOut { until_ms, reason }
                    }
                    _ => WakeAction::Relock {
                        reason: "face_timeout",
                    },
                }
            }
            State::LockedOut { until_ms } if now_ms >= until_ms => {
                self.state = State::Idle;
                self.failures_ms.clear();
                WakeAction::Ignore {
                    reason: "lockout_expired",
                }
            }
            _ => WakeAction::Ignore { reason: "idle" },
        }
    }

    /// Screen turned off / device locked: reset transient state.
    pub fn on_screen_off_or_lock(&mut self, now_ms: u64) {
        self.present_since_ms = None;
        // Keep lockout across screen-off so a failed attack cannot reset by
        // toggling the screen.
        if !matches!(self.state, State::LockedOut { .. }) {
            self.state = State::Idle;
        }
        let _ = now_ms;
    }

    /// Test helper: force cooldown on (deterministic).
    #[doc(hidden)]
    pub fn force_cooldown_until(&mut self, until_ms: u64) {
        self.cooldown_until_ms = until_ms;
    }

    /// Serialize current state for diagnostics.
    pub fn status_json(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled": self.cfg.enabled,
            "security_level": self.security_level().as_str(),
            "weaker_than_3d_structured_light": self.security_level() == SecurityLevel::Weak,
            "state": match self.state {
                State::Idle => "idle",
                State::ScreenOnPending { .. } => "screen_on_pending",
                State::FaceVerifying { .. } => "face_verifying",
                State::LockedOut { .. } => "locked_out",
            },
            "require_face_confirmation": self.cfg.require_face_confirmation,
            "failures_in_window": self.failures_ms.len(),
            "last_unlock_score": self.last_unlock_score,
        })
    }
}

// Re-exported for callers that only need the verification reason mapping.
#[allow(dead_code)]
pub(crate) fn match_reason_accepted(r: MatchReason) -> bool {
    r == MatchReason::Accept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled_cfg() -> PresenceWakeConfig {
        PresenceWakeConfig {
            enabled: true,
            debounce_ms: 200,
            cooldown_ms: 5_000,
            face_timeout_ms: 1_000,
            max_attempts: 2,
            attempt_window_ms: 30_000,
            lockout_ms: 10_000,
            ..Default::default()
        }
    }

    fn ev(now_ms: u64, present: bool) -> PresenceEvent {
        PresenceEvent {
            present,
            wake: true,
            raw: if present { 1.0 } else { 0.0 },
            accuracy: 3,
            now_ms,
            screen_locked: true,
            screen_on: false,
        }
    }

    #[test]
    fn disabled_by_default_never_wakes() {
        let mut sm = WakeStateMachine::new(PresenceWakeConfig::default());
        assert!(!sm.config().enabled);
        let a = sm.on_presence(ev(0, true));
        assert_eq!(
            a,
            WakeAction::Ignore {
                reason: "disabled_by_default_setting"
            }
        );
        let a = sm.on_presence(ev(1_000, true));
        assert!(a.is_ignore());
        assert!(sm.on_screen_on(5_000).is_ignore());
        assert!(sm.tick(60_000).is_ignore());
        assert_eq!(sm.security_level(), SecurityLevel::Weak);
    }

    #[test]
    fn debounce_then_wake_then_face_unlock() {
        let mut sm = WakeStateMachine::new(enabled_cfg());
        // first presence starts debounce
        assert_eq!(
            sm.on_presence(ev(1_000, true)),
            WakeAction::Ignore { reason: "debounce" }
        );
        // too early
        assert_eq!(
            sm.on_presence(ev(1_150, true)),
            WakeAction::Ignore { reason: "debounce" }
        );
        // sustained >= 200 ms => WakeScreen
        assert_eq!(
            sm.on_presence(ev(1_200, true)),
            WakeAction::WakeScreen {
                reason: "wake_presence"
            }
        );
        // screen comes on -> start face verify
        assert_eq!(
            sm.on_screen_on(1_400),
            WakeAction::StartFaceVerify { timeout_ms: 1_000 }
        );
        assert!(sm.is_verifying());
        // face matches
        let a = sm.on_face_result(true, 0.62, 1_800);
        assert_eq!(
            a,
            WakeAction::Unlock {
                score: 0.62,
                method: "face-arcface-int8"
            }
        );
        assert!(!sm.is_verifying());
        assert_eq!(sm.last_unlock_score(), Some(0.62));
    }

    #[test]
    fn screen_not_locked_or_low_accuracy_ignored() {
        let mut sm = WakeStateMachine::new(enabled_cfg());
        let mut e = ev(0, true);
        e.screen_locked = false;
        assert_eq!(
            sm.on_presence(e),
            WakeAction::Ignore {
                reason: "screen_not_locked"
            }
        );
        let mut e = ev(0, true);
        e.accuracy = 1;
        assert_eq!(
            sm.on_presence(e),
            WakeAction::Ignore { reason: "low_accuracy" }
        );
        // Not present: no wake
        assert_eq!(
            sm.on_presence(ev(0, false)),
            WakeAction::Ignore { reason: "no_presence" }
        );
    }

    #[test]
    fn cooldown_prevents_retrigger() {
        let mut sm = WakeStateMachine::new(enabled_cfg());
        sm.on_presence(ev(0, true)); // debounce start
        assert!(matches!(
            sm.on_presence(ev(200, true)),
            WakeAction::WakeScreen { .. }
        ));
        // screen on -> verify; face fails -> relock (attempt 1)
        sm.on_screen_on(300);
        assert_eq!(
            sm.on_face_result(false, 0.1, 400),
            WakeAction::Relock {
                reason: "face_rejected"
            }
        );
        // Within cooldown (5 s): ignore even if present long enough
        assert_eq!(
            sm.on_presence(ev(1_000, true)),
            WakeAction::Ignore { reason: "cooldown" }
        );
        assert_eq!(
            sm.on_presence(ev(2_000, true)),
            WakeAction::Ignore { reason: "cooldown" }
        );
        // After cooldown and debounce: can wake again
        assert!(sm.on_presence(ev(5_500, true)).is_ignore()); // debounce start
        assert!(matches!(
            sm.on_presence(ev(5_700, true)),
            WakeAction::WakeScreen { .. }
        ));
    }

    #[test]
    fn face_timeout_relocks_and_second_timeout_locks_out() {
        let mut sm = WakeStateMachine::new(enabled_cfg());
        sm.on_presence(ev(0, true));
        assert!(matches!(
            sm.on_presence(ev(200, true)),
            WakeAction::WakeScreen { .. }
        ));
        sm.on_screen_on(300); // deadline 1_300
        assert_eq!(
            sm.tick(1_200),
            WakeAction::Ignore { reason: "idle" },
            "not timed out yet"
        );
        assert_eq!(
            sm.tick(1_300),
            WakeAction::Relock {
                reason: "face_timeout"
            }
        );
        assert!(!sm.is_verifying());

        // Second wake after cooldown, second timeout -> lockout
        sm.on_presence(ev(5_200, true)); // after cooldown 5_200 >= 5_200
        assert_eq!(
            sm.on_presence(ev(6_000, true)),
            WakeAction::WakeScreen {
                reason: "wake_presence"
            }
        );
        sm.on_screen_on(6_100);
        match sm.tick(7_200) {
            WakeAction::LockOut { until_ms, reason } => {
                assert_eq!(reason, "max_face_attempts");
                assert_eq!(until_ms, 7_200 + 10_000);
            }
            other => panic!("expected LockOut, got {other:?}"),
        }
        assert!(sm.is_locked_out(8_000));
        assert_eq!(
            sm.on_presence(ev(8_000, true)),
            WakeAction::Ignore { reason: "lockout" }
        );
        // lockout expiry
        assert_eq!(
            sm.tick(17_200),
            WakeAction::Ignore {
                reason: "lockout_expired"
            }
        );
        assert!(!sm.is_locked_out(17_200));
    }

    #[test]
    fn presence_lost_during_verify_relocks() {
        let mut sm = WakeStateMachine::new(enabled_cfg());
        sm.on_presence(ev(0, true));
        sm.on_presence(ev(200, true));
        sm.on_screen_on(300);
        assert!(sm.is_verifying());
        assert_eq!(
            sm.on_presence(ev(500, false)),
            WakeAction::Relock {
                reason: "presence_lost_during_verify"
            }
        );
        assert!(!sm.is_verifying());
        assert!(sm.failures_ms.len() == 1);
    }

    #[test]
    fn require_face_confirmation_false_unlocks_with_presence_only_flag() {
        let mut cfg = enabled_cfg();
        cfg.require_face_confirmation = false;
        let mut sm = WakeStateMachine::new(cfg.clone());
        sm.on_presence(ev(0, true));
        assert!(matches!(
            sm.on_presence(ev(200, true)),
            WakeAction::WakeScreen { .. }
        ));
        assert_eq!(
            sm.on_screen_on(300),
            WakeAction::Unlock {
                score: 0.0,
                method: "presence-only-weak"
            }
        );
        // sanitized config also keeps weak security classification
        assert_eq!(sm.security_level(), SecurityLevel::Weak);
    }

    #[test]
    fn embedding_verification_integrates_with_state_machine() {
        let mut sm = WakeStateMachine::new(enabled_cfg());
        sm.on_presence(ev(0, true));
        sm.on_presence(ev(200, true));
        sm.on_screen_on(300);

        let enrolled_probe = Embedding::from_raw(&[1.0, 0.0, 0.0, 0.0]).unwrap();
        let genuine = Embedding::from_raw(&[0.99, 0.14, 0.0, 0.0]).unwrap();
        let impostor = Embedding::from_raw(&[0.0, 1.0, 0.0, 0.0]).unwrap();

        let a = sm.on_face_embedding(&impostor, &[genuine.clone()], 500);
        assert_eq!(a, WakeAction::Relock { reason: "face_rejected" });

        // cooldown then genuine
        sm.on_presence(ev(6_000, true));
        assert!(matches!(
            sm.on_presence(ev(6_300, true)),
            WakeAction::WakeScreen { .. }
        ));
        sm.on_screen_on(6_400);
        let a = sm.on_face_embedding(&enrolled_probe, &[genuine], 6_700);
        match a {
            WakeAction::Unlock { score, method } => {
                assert!(score > 0.98);
                assert_eq!(method, "face-arcface-int8");
            }
            other => panic!("expected Unlock, got {other:?}"),
        }
    }

    #[test]
    fn status_json_reports_weak_security() {
        let sm = WakeStateMachine::new(enabled_cfg());
        let j = sm.status_json();
        assert_eq!(j["security_level"], "weak");
        assert_eq!(j["weaker_than_3d_structured_light"], true);
        assert!(security_note().contains("WEAK"));
        assert!(security_note().contains("3D structured-light"));
    }
}
