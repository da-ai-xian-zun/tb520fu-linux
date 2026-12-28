// SPDX-License-Identifier: MIT
//! TB520FU B5 — pure userspace sensor policy modules.
//!
//! Two independent, hardware-free logic layers (fully unit-testable offline):
//!
//! 1. [`ctm`] — **True Tone / adaptive color temperature**:
//!    tcs3408 RGBC correlated color temperature (CCT) → validated, smoothed,
//!    clamped → Bradford chromatic adaptation (D65 reference) → 3×3 CRTC
//!    `CTM` matrix compatible with the Niri `0003` CTM output convention
//!    (row-major 3×3 linear-RGB matrix, plus DRM `s31.32` fixed-point encoding).
//!
//! 2. [`wake_unlock`] — **presence wake + local lightweight face unlock**
//!    (optional backend, **disabled by default**):
//!    ads610x dToF vendor `presence` (65614) / `wake_presence` (65619) events →
//!    debounce / cooldown / lockout state machine → screen wake request →
//!    local ONNX `SCRFD + ArcFace` INT8 face verification interface.
//!    Security level is explicitly [`config::SecurityLevel::Weak`] and strictly
//!    weaker than 3D structured light; settings UI must surface
//!    [`config::SECURITY_WARNING_EN`].
//!
//! Nothing in this crate writes to hardware: the desktop layer consumes the
//! matrices/actions and applies them through Niri/DRM and greetd/PAM.

pub mod config;
pub mod ctm;
pub mod face;
pub mod wake_unlock;

pub use config::{
    AutoColorTempConfig, PresenceWakeConfig, SecurityLevel, SensorSettings, SettingsRow,
    SECURITY_WARNING_EN, SECURITY_WARNING_ZH,
};
pub use ctm::{
    cct_to_xy_planckian, xy_to_cct_mccamy, CctSmoother, CtmDecision, CtmMatrix, CtmUpdate,
    BRADFORD_MATRIX, D65_XY,
};
pub use face::{
    verify_embedding, BackendAvailability, Embedding, FaceBackend, FaceError, FaceFrame,
    FaceThreshold, MatchDecision, MatchReason, ModelPaths, OnnxScrfdArcFaceBackend,
};
pub use wake_unlock::{
    security_note, PresenceEvent, WakeAction, WakeStateMachine, SECURITY_LEVEL,
};
