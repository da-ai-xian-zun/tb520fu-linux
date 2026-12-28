// SPDX-License-Identifier: MIT
//! Settings / configuration structures for the B5 sensor features.
//!
//! Both features are **off by default** and are intended to be surfaced as
//! switches in `tb520fu-settings` (see `SensorSettings::settings_rows()` for a
//! ready-made row description).  The structures serialize to JSON/TOML so the
//! settings crate can embed them without changing behaviour elsewhere.

use serde::{Deserialize, Serialize};

pub use crate::ctm::AutoColorTempConfig;

/// Explicit security classification of the local face unlock backend.
///
/// The B5 wake + face path (ToF presence wake + front-camera RGB ArcFace
/// INT8) is **strictly weaker** than a 3D structured-light / IR depth
/// biometric: it can be spoofed by a photograph or video of the owner and is
/// not liveness-certified.  The settings UI must display this warning next to
/// the switch and keep the feature off by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecurityLevel {
    /// Photo/video spoofable RGB-only biometric, weaker than 3D structured light.
    Weak,
    /// Reserved for hardware 3D structured-light / IR depth (not this path).
    Strong3dStructuredLight,
}

impl SecurityLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            SecurityLevel::Weak => "weak",
            SecurityLevel::Strong3dStructuredLight => "3d-structured-light",
        }
    }
}

/// Human-readable warning shown in the settings page (Chinese + English).
pub const SECURITY_WARNING_ZH: &str = "安全等级：弱（RGB 前摄 + ToF 靠近唤醒 + ArcFace INT8 本地比对），\
低于 3D 结构光/红外深度人脸；可被照片或视频欺骗，未做活体认证。默认关闭，仅在 3D 结构光不可用时作为可选回退。";
pub const SECURITY_WARNING_EN: &str = "Security level: WEAK (ToF presence wake + RGB front camera + local ArcFace INT8). \
Weaker than 3D structured-light / IR depth face unlock: spoofable by a photo or video, no liveness certification. \
Off by default; optional fallback only.";

/// Configuration for the presence wake + optional local face unlock backend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresenceWakeConfig {
    /// Master switch. Default: off.
    pub enabled: bool,
    /// Ask the local face backend to confirm identity after waking the screen.
    pub require_face_confirmation: bool,
    /// Security classification surfaced to the settings page.
    pub security_level: SecurityLevel,
    /// Minimum sensor accuracy (0..3) required to trust a presence event.
    pub min_accuracy: i32,
    /// Presence must be continuously detected for this long before waking.
    pub debounce_ms: u64,
    /// Minimum time between two presence wake triggers.
    pub cooldown_ms: u64,
    /// Time the face verification may take before relocking.
    pub face_timeout_ms: u64,
    /// Maximum failed face attempts inside `attempt_window_ms` before lockout.
    pub max_attempts: u32,
    /// Sliding window for counting failed face attempts.
    pub attempt_window_ms: u64,
    /// Lockout duration after too many failed face attempts.
    pub lockout_ms: u64,
    /// Directory containing the local ONNX models.
    pub models_dir: String,
    /// SCRFD detector model file name (INT8 quantized).
    pub scrfd_model: String,
    /// ArcFace recognition model file name (INT8 quantized).
    pub arcface_model: String,
    /// SCRFD square input resolution in pixels.
    pub scrfd_input_size: u32,
    /// ArcFace embedding dimension (w600k_r50 = 512).
    pub embedding_dim: usize,
    /// Whether the models are INT8 quantized (informational, checked by loader).
    pub int8_quantized: bool,
    /// Cosine similarity acceptance threshold (ArcFace calibrated).
    pub min_similarity: f32,
    /// Required margin between best and second-best enrolled identity.
    pub min_margin: f32,
}

impl Default for PresenceWakeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            require_face_confirmation: true,
            security_level: SecurityLevel::Weak,
            min_accuracy: 2,
            debounce_ms: 300,
            cooldown_ms: 8_000,
            face_timeout_ms: 2_500,
            max_attempts: 3,
            attempt_window_ms: 60_000,
            lockout_ms: 300_000,
            models_dir: "/var/lib/tb520fu/face-models".into(),
            scrfd_model: "scrfd_320_int8.onnx".into(),
            arcface_model: "arcface_w600k_r50_int8.onnx".into(),
            scrfd_input_size: 320,
            embedding_dim: 512,
            int8_quantized: true,
            min_similarity: 0.50,
            min_margin: 0.10,
        }
    }
}

impl PresenceWakeConfig {
    /// Clamp hostile / nonsense settings to safe values (never loosens the
    /// security classification; `security_level` stays weak for this path).
    pub fn sanitized(&self) -> Self {
        let mut c = self.clone();
        c.security_level = SecurityLevel::Weak;
        c.min_accuracy = c.min_accuracy.clamp(0, 3);
        if c.debounce_ms > 5_000 {
            c.debounce_ms = 5_000;
        }
        if c.cooldown_ms < 1_000 {
            c.cooldown_ms = 1_000;
        }
        if c.face_timeout_ms < 200 {
            c.face_timeout_ms = 200;
        }
        if c.face_timeout_ms > 30_000 {
            c.face_timeout_ms = 30_000;
        }
        c.max_attempts = c.max_attempts.clamp(1, 10);
        if c.attempt_window_ms < 1_000 {
            c.attempt_window_ms = 1_000;
        }
        if c.lockout_ms < 1_000 {
            c.lockout_ms = 1_000;
        }
        if !c.min_similarity.is_finite() || !(0.05..=0.99).contains(&c.min_similarity) {
            c.min_similarity = 0.50;
        }
        if !c.min_margin.is_finite() || !(0.0..=0.5).contains(&c.min_margin) {
            c.min_margin = 0.10;
        }
        if c.embedding_dim != 128 && c.embedding_dim != 512 {
            c.embedding_dim = 512;
        }
        if c.scrfd_input_size < 64 || c.scrfd_input_size > 1024 {
            c.scrfd_input_size = 320;
        }
        c
    }

    /// Full path of the SCRFD detector model.
    pub fn scrfd_path(&self) -> std::path::PathBuf {
        std::path::Path::new(&self.models_dir).join(&self.scrfd_model)
    }

    /// Full path of the ArcFace recognition model.
    pub fn arcface_path(&self) -> std::path::PathBuf {
        std::path::Path::new(&self.models_dir).join(&self.arcface_model)
    }

    /// Settings row metadata (label, default, warning) for the UI.
    pub fn settings_row(&self) -> SettingsRow {
        SettingsRow {
            id: "presence_wake_face_unlock",
            label_zh: "靠近唤醒 + 本地人脸解锁（可选，安全等级：弱）",
            label_en: "Presence wake + local face unlock (optional, security: weak)",
            default_enabled: false,
            security_level: self.security_level,
            warning_zh: SECURITY_WARNING_ZH,
            warning_en: SECURITY_WARNING_EN,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsRow {
    pub id: &'static str,
    pub label_zh: &'static str,
    pub label_en: &'static str,
    pub default_enabled: bool,
    pub security_level: SecurityLevel,
    pub warning_zh: &'static str,
    pub warning_en: &'static str,
}

/// Top-level B5 sensor settings block (serializable as `[sensors]` TOML).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SensorSettings {
    #[serde(default)]
    pub auto_color_temp: AutoColorTempConfig,
    #[serde(default)]
    pub presence_wake: PresenceWakeConfig,
}

impl SensorSettings {
    /// Sanitize both sub-configs.
    pub fn sanitized(&self) -> Self {
        Self {
            auto_color_temp: self.auto_color_temp.sanitized(),
            presence_wake: self.presence_wake.sanitized(),
        }
    }

    /// Example TOML with both switches off (for `~/.config/tb520fu/config.toml`
    /// integration by the settings crate).
    pub fn default_toml() -> &'static str {
        r#"[sensors.auto_color_temp]
# 原彩显示: tcs3408 CCT -> Bradford 色适应 -> 3x3 CTM (Niri 0003)
enabled = false
min_cct_k = 2500.0
max_cct_k = 10000.0
smoothing_alpha = 0.15
hysteresis_k = 60.0
max_step_k = 400.0
min_lux = 5.0
require_min_lux = false

[sensors.presence_wake]
# 靠近唤醒 + 本地轻量人脸解锁（安全等级：弱，低于 3D 结构光，默认关闭）
enabled = false
require_face_confirmation = true
security_level = "weak"
min_accuracy = 2
debounce_ms = 300
cooldown_ms = 8000
face_timeout_ms = 2500
max_attempts = 3
attempt_window_ms = 60000
lockout_ms = 300000
models_dir = "/var/lib/tb520fu/face-models"
scrfd_model = "scrfd_320_int8.onnx"
arcface_model = "arcface_w600k_r50_int8.onnx"
scrfd_input_size = 320
embedding_dim = 512
int8_quantized = true
min_similarity = 0.50
min_margin = 0.10
"#
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_off_and_weak() {
        let s = SensorSettings::default();
        assert!(!s.auto_color_temp.enabled);
        assert!(!s.presence_wake.enabled);
        assert_eq!(s.presence_wake.security_level, SecurityLevel::Weak);
        assert!(s.presence_wake.require_face_confirmation);
        let row = s.presence_wake.settings_row();
        assert!(!row.default_enabled);
        assert!(row.warning_zh.contains("弱"));
        assert!(row.warning_en.contains("WEAK"));
        assert!(row.warning_en.contains("3D structured-light"));
    }

    #[test]
    fn default_toml_parses_and_roundtrips() {
        let parsed: toml::Value = toml::from_str(SensorSettings::default_toml()).unwrap();
        let sensors = parsed.get("sensors").unwrap();
        let act = sensors.get("auto_color_temp").unwrap();
        assert_eq!(act.get("enabled").unwrap().as_bool(), Some(false));
        let pw = sensors.get("presence_wake").unwrap();
        assert_eq!(pw.get("enabled").unwrap().as_bool(), Some(false));
        assert_eq!(pw.get("security_level").unwrap().as_str(), Some("weak"));

        let round: SensorSettings =
            toml::from_str(SensorSettings::default_toml()).unwrap();
        assert_eq!(round, SensorSettings::default());
    }

    #[test]
    fn sanitize_cannot_upgrade_security_or_unbounded_timers() {
        let hostile = PresenceWakeConfig {
            enabled: true,
            security_level: SecurityLevel::Strong3dStructuredLight,
            min_accuracy: 99,
            debounce_ms: 999_999,
            cooldown_ms: 10,
            face_timeout_ms: 10,
            max_attempts: 1000,
            attempt_window_ms: 1,
            lockout_ms: 0,
            min_similarity: 2.5,
            min_margin: f32::NAN,
            embedding_dim: 7,
            ..Default::default()
        };
        let c = hostile.sanitized();
        assert_eq!(c.security_level, SecurityLevel::Weak, "cannot claim 3D structured light");
        assert_eq!(c.min_accuracy, 3);
        assert!(c.debounce_ms <= 5_000);
        assert!(c.cooldown_ms >= 1_000);
        assert!(c.face_timeout_ms >= 200);
        assert!(c.max_attempts <= 10);
        assert!(c.lockout_ms >= 1_000);
        assert!(c.min_similarity >= 0.05 && c.min_similarity <= 0.99);
        assert!(c.min_margin >= 0.0 && c.min_margin <= 0.5);
        assert_eq!(c.embedding_dim, 512);
    }

    #[test]
    fn settings_json_serializes_security_warning() {
        let s = SensorSettings::default();
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["presence_wake"]["security_level"], "weak");
        assert_eq!(json["auto_color_temp"]["enabled"], false);
    }
}
