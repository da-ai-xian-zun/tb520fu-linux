// SPDX-License-Identifier: MIT
//! Local lightweight face unlock backend interface: **SCRFD + ArcFace INT8**.
//!
//! Security note: this module only compares *embeddings*. The B5 path is
//! deliberately marked [`crate::config::SecurityLevel::Weak`] and is weaker
//! than 3D structured-light / IR depth face unlock; see
//! [`crate::config::SECURITY_WARNING_EN`].
//!
//! Design:
//! * [`Embedding`] — L2-normalized, finite, non-zero feature vector.
//! * [`FaceThreshold`] / [`verify_embedding`] — cosine similarity + margin
//!   verification against enrolled embeddings, with zero-vector / NaN /
//!   dimension-mismatch guards.
//! * [`FaceBackend`] trait — `SCRFD` detection + `ArcFace` recognition contract.
//! * [`OnnxModelSet::probe`] / [`OnnxScrfdArcFaceBackend`] — checks whether the
//!   INT8 ONNX models exist and **honestly reports `Unavailable`** when they do
//!   not; `extract()` never fabricates an inference result.
//! * [`MockFaceBackend`] — deterministic offline backend for unit/regression
//!   tests only (name is explicitly `mock-*`, never selected in production).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{PresenceWakeConfig, SecurityLevel};

/// Errors returned by embedding math and face backends.
#[derive(Debug, Clone, PartialEq)]
pub enum FaceError {
    /// Empty embedding vector.
    EmptyEmbedding,
    /// Vector contains NaN or Inf.
    NonFinite,
    /// Vector norm is zero (cannot normalize).
    ZeroNorm,
    /// Vector exceeds the supported dimension cap.
    TooLarge { len: usize, max: usize },
    /// Probe and enrolled vectors have different dimensions.
    DimensionMismatch { probe: usize, enrolled: usize },
    /// No enrolled faces to compare against.
    NoEnrolled,
    /// Threshold value is invalid (NaN or out of (0, 1]).
    InvalidThreshold,
    /// Backend model file missing or unreadable.
    ModelUnavailable { path: PathBuf, reason: String },
    /// Backend is not implemented/available in this build.
    BackendUnavailable { reason: String },
    /// Frame buffer size does not match width*height*4 (RGBA8).
    InvalidFrame { expected: usize, actual: usize },
    /// No face was detected in the frame.
    NoFaceDetected,
}

impl std::fmt::Display for FaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FaceError::EmptyEmbedding => write!(f, "empty embedding"),
            FaceError::NonFinite => write!(f, "embedding contains NaN/Inf"),
            FaceError::ZeroNorm => write!(f, "embedding has zero norm"),
            FaceError::TooLarge { len, max } => write!(f, "embedding length {len} > max {max}"),
            FaceError::DimensionMismatch { probe, enrolled } => {
                write!(f, "dimension mismatch probe={probe} enrolled={enrolled}")
            }
            FaceError::NoEnrolled => write!(f, "no enrolled faces"),
            FaceError::InvalidThreshold => write!(f, "invalid similarity/margin threshold"),
            FaceError::ModelUnavailable { path, reason } => {
                write!(f, "model unavailable {}: {reason}", path.display())
            }
            FaceError::BackendUnavailable { reason } => write!(f, "backend unavailable: {reason}"),
            FaceError::InvalidFrame { expected, actual } => {
                write!(f, "invalid RGBA frame: expected {expected} bytes, got {actual}")
            }
            FaceError::NoFaceDetected => write!(f, "no face detected"),
        }
    }
}

impl std::error::Error for FaceError {}

/// Maximum embedding dimension accepted (guards absurd allocations).
pub const MAX_EMBEDDING_DIM: usize = 4096;

/// L2-normalized finite embedding vector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Embedding {
    dim: usize,
    values: Vec<f32>,
}

impl Embedding {
    /// Normalize a raw feature vector (unit L2 norm). Rejects empty, non-finite
    /// and zero vectors.
    pub fn from_raw(raw: &[f32]) -> Result<Self, FaceError> {
        if raw.is_empty() {
            return Err(FaceError::EmptyEmbedding);
        }
        if raw.len() > MAX_EMBEDDING_DIM {
            return Err(FaceError::TooLarge {
                len: raw.len(),
                max: MAX_EMBEDDING_DIM,
            });
        }
        if raw.iter().any(|v| !v.is_finite()) {
            return Err(FaceError::NonFinite);
        }
        let norm_sq: f64 = raw.iter().map(|v| (*v as f64) * (*v as f64)).sum();
        let norm = norm_sq.sqrt();
        if !norm.is_finite() || norm < 1e-9 {
            return Err(FaceError::ZeroNorm);
        }
        let mut values = Vec::with_capacity(raw.len());
        for v in raw {
            let n = (*v as f64) / norm;
            if !n.is_finite() {
                return Err(FaceError::NonFinite);
            }
            values.push(n as f32);
        }
        Ok(Self {
            dim: values.len(),
            values,
        })
    }

    /// Reconstruct from an already-normalized vector stored on disk/JSON,
    /// re-validating and re-normalizing defensively.
    pub fn from_normalized(values: Vec<f32>) -> Result<Self, FaceError> {
        Self::from_raw(&values)
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn values(&self) -> &[f32] {
        &self.values
    }

    /// Raw dot product (vectors are unit-normalized, so this equals cosine).
    pub fn dot(&self, other: &Self) -> Result<f32, FaceError> {
        if self.dim != other.dim {
            return Err(FaceError::DimensionMismatch {
                probe: self.dim,
                enrolled: other.dim,
            });
        }
        let mut sum = 0.0f64;
        for (a, b) in self.values.iter().zip(other.values.iter()) {
            sum += (*a as f64) * (*b as f64);
        }
        if !sum.is_finite() {
            return Err(FaceError::NonFinite);
        }
        Ok(sum.clamp(-1.0, 1.0) as f32)
    }

    /// Cosine similarity in `[-1, 1]` (finite, guarded).
    pub fn cosine_similarity(&self, other: &Self) -> Result<f32, FaceError> {
        self.dot(other)
    }

    /// Squared L2 distance between unit vectors (`[0, 4]`).
    pub fn squared_euclidean(&self, other: &Self) -> Result<f32, FaceError> {
        if self.dim != other.dim {
            return Err(FaceError::DimensionMismatch {
                probe: self.dim,
                enrolled: other.dim,
            });
        }
        let mut sum = 0.0f64;
        for (a, b) in self.values.iter().zip(other.values.iter()) {
            let d = (*a as f64) - (*b as f64);
            sum += d * d;
        }
        if !sum.is_finite() {
            return Err(FaceError::NonFinite);
        }
        Ok(sum as f32)
    }
}

/// Cosine acceptance thresholds for ArcFace INT8 embeddings.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FaceThreshold {
    /// Minimum cosine similarity of the best enrolled identity.
    pub min_similarity: f32,
    /// Minimum gap between best and second-best enrolled identity.
    pub min_margin: f32,
}

impl Default for FaceThreshold {
    fn default() -> Self {
        Self {
            min_similarity: 0.50,
            min_margin: 0.10,
        }
    }
}

impl FaceThreshold {
    pub fn from_config(cfg: &PresenceWakeConfig) -> Self {
        Self {
            min_similarity: cfg.min_similarity,
            min_margin: cfg.min_margin,
        }
    }

    pub fn validate(&self) -> Result<Self, FaceError> {
        if !self.min_similarity.is_finite()
            || !(0.0 < self.min_similarity && self.min_similarity <= 1.0)
        {
            return Err(FaceError::InvalidThreshold);
        }
        if !self.min_margin.is_finite() || !(0.0..=1.0).contains(&self.min_margin) {
            return Err(FaceError::InvalidThreshold);
        }
        Ok(*self)
    }
}

/// Why a verification was accepted or rejected.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchReason {
    Accept,
    BelowThreshold,
    MarginTooSmall,
}

/// Verification outcome for one probe against a set of enrolled embeddings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchDecision {
    pub accepted: bool,
    pub best_index: Option<usize>,
    pub best_similarity: f32,
    pub second_best_similarity: f32,
    pub margin: f32,
    pub reason: MatchReason,
    pub threshold: FaceThreshold,
}

/// Compare a probe embedding against enrolled identities.
///
/// Guards: empty enrollment, non-finite thresholds, dimension mismatch and NaN
/// similarity are hard errors; all numbers in the result are finite.
pub fn verify_embedding(
    probe: &Embedding,
    enrolled: &[Embedding],
    threshold: FaceThreshold,
) -> Result<MatchDecision, FaceError> {
    let threshold = threshold.validate()?;
    if enrolled.is_empty() {
        return Err(FaceError::NoEnrolled);
    }

    let mut best = f32::NEG_INFINITY;
    let mut second = f32::NEG_INFINITY;
    let mut best_idx = None;

    for (i, e) in enrolled.iter().enumerate() {
        let sim = probe.cosine_similarity(e)?;
        if !sim.is_finite() {
            return Err(FaceError::NonFinite);
        }
        if sim > best {
            second = best;
            best = sim;
            best_idx = Some(i);
        } else if sim > second {
            second = sim;
        }
    }

    let margin = if enrolled.len() >= 2 {
        (best - second).max(0.0)
    } else {
        // Only one enrolled identity: no impostor to separate from; margin
        // check is trivially satisfied.
        1.0
    };

    let (accepted, reason) = if best < threshold.min_similarity {
        (false, MatchReason::BelowThreshold)
    } else if margin < threshold.min_margin {
        (false, MatchReason::MarginTooSmall)
    } else {
        (true, MatchReason::Accept)
    };

    Ok(MatchDecision {
        accepted,
        best_index: best_idx,
        best_similarity: if best.is_finite() { best } else { 0.0 },
        second_best_similarity: if second.is_finite() { second } else { 0.0 },
        margin: if margin.is_finite() { margin } else { 0.0 },
        reason,
        threshold,
    })
}

/// Model file set for the SCRFD + ArcFace INT8 pipeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelPaths {
    pub scrfd: PathBuf,
    pub arcface: PathBuf,
    pub scrfd_input_size: u32,
    pub embedding_dim: usize,
    pub int8_quantized: bool,
}

impl ModelPaths {
    pub fn from_config(cfg: &PresenceWakeConfig) -> Self {
        Self {
            scrfd: cfg.scrfd_path(),
            arcface: cfg.arcface_path(),
            scrfd_input_size: cfg.scrfd_input_size,
            embedding_dim: cfg.embedding_dim,
            int8_quantized: cfg.int8_quantized,
        }
    }
}

/// Availability of the local face backend — never faked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BackendAvailability {
    Available { models: ModelPaths },
    Unavailable { missing: Vec<String>, reason: String },
}

impl BackendAvailability {
    pub fn is_available(&self) -> bool {
        matches!(self, BackendAvailability::Available { .. })
    }
}

/// Probe the model files without loading them.
///
/// On the TB520FU build host no ONNX runtime / model files are shipped yet, so
/// this returns `Unavailable` with the exact missing paths.  Do not replace
/// this with synthetic inference results.
pub fn probe_models(models: &ModelPaths) -> BackendAvailability {
    let mut missing = Vec::new();
    for p in [&models.scrfd, &models.arcface] {
        match std::fs::metadata(p) {
            Ok(md) if md.is_file() && md.len() > 0 => {}
            Ok(_) => missing.push(format!("{}: empty or not a regular file", p.display())),
            Err(e) => missing.push(format!("{}: {}", p.display(), e)),
        }
    }
    if missing.is_empty() {
        BackendAvailability::Available {
            models: models.clone(),
        }
    } else {
        BackendAvailability::Unavailable {
            reason: "SCRFD/ArcFace INT8 ONNX model files are missing; local face backend unavailable (no fabricated inference)".into(),
            missing,
        }
    }
}

/// RGBA8 camera frame view passed to a backend.
#[derive(Debug, Clone, Copy)]
pub struct FaceFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}

impl<'a> FaceFrame<'a> {
    pub fn new(width: u32, height: u32, rgba: &'a [u8]) -> Result<Self, FaceError> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|p| p.checked_mul(4))
            .ok_or(FaceError::InvalidFrame {
                expected: usize::MAX,
                actual: rgba.len(),
            })?;
        if rgba.len() != expected {
            return Err(FaceError::InvalidFrame {
                expected,
                actual: rgba.len(),
            });
        }
        Ok(Self {
            width,
            height,
            rgba,
        })
    }
}

/// Detection box (SCRFD output).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FaceDetection {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub score: f32,
    /// Five SCRFD landmarks (left eye, right eye, nose, mouth corners).
    pub landmarks: [[f32; 2]; 5],
}

/// Contract for a local face recognition backend.
pub trait FaceBackend {
    /// Backend identifier (e.g. `onnx-scrfd-arcface-int8` or `mock-*`).
    fn name(&self) -> &str;
    /// Honest availability status.
    fn availability(&self) -> BackendAvailability;
    /// Security classification of this backend implementation.
    fn security_level(&self) -> SecurityLevel {
        SecurityLevel::Weak
    }
    /// Detect faces (SCRFD).
    fn detect(&self, frame: &FaceFrame<'_>) -> Result<Vec<FaceDetection>, FaceError>;
    /// Extract the normalized ArcFace embedding of the largest/most central face.
    fn extract(&self, frame: &FaceFrame<'_>) -> Result<Embedding, FaceError>;
}

/// ONNX SCRFD + ArcFace INT8 backend descriptor.
///
/// This build carries no ONNX runtime dependency; the struct validates model
/// presence and exposes the contract so a later ONNX runtime integration
/// (`ort` / ONNX Runtime aarch64) can implement `detect`/`extract`.  Until
/// then every inference call returns an error instead of fabricating results.
#[derive(Debug, Clone)]
pub struct OnnxScrfdArcFaceBackend {
    models: ModelPaths,
    availability: BackendAvailability,
}

impl OnnxScrfdArcFaceBackend {
    pub fn new(models: ModelPaths) -> Self {
        let availability = probe_models(&models);
        Self {
            models,
            availability,
        }
    }

    pub fn from_config(cfg: &PresenceWakeConfig) -> Self {
        Self::new(ModelPaths::from_config(cfg))
    }

    pub fn models(&self) -> &ModelPaths {
        &self.models
    }
}

impl FaceBackend for OnnxScrfdArcFaceBackend {
    fn name(&self) -> &str {
        "onnx-scrfd-arcface-int8"
    }

    fn availability(&self) -> BackendAvailability {
        self.availability.clone()
    }

    fn detect(&self, frame: &FaceFrame<'_>) -> Result<Vec<FaceDetection>, FaceError> {
        let _ = frame;
        match &self.availability {
            BackendAvailability::Available { .. } => Err(FaceError::BackendUnavailable {
                reason: "ONNX runtime inference is not linked in this build; \
                         wire ort/onnxruntime aarch64 before enabling"
                    .into(),
            }),
            BackendAvailability::Unavailable { missing, reason } => {
                Err(FaceError::BackendUnavailable {
                    reason: format!("{reason}; missing: {}", missing.join(", ")),
                })
            }
        }
    }

    fn extract(&self, frame: &FaceFrame<'_>) -> Result<Embedding, FaceError> {
        let _ = frame;
        match &self.availability {
            BackendAvailability::Available { .. } => Err(FaceError::BackendUnavailable {
                reason: "ONNX runtime inference is not linked in this build".into(),
            }),
            BackendAvailability::Unavailable { missing, reason } => {
                Err(FaceError::BackendUnavailable {
                    reason: format!("{reason}; missing: {}", missing.join(", ")),
                })
            }
        }
    }
}

/// Deterministic offline mock backend for regression tests only.
///
/// NEVER use in production: the name starts with `mock-` so the caller can
/// refuse it when the real feature is enabled.
#[derive(Debug, Clone)]
pub struct MockFaceBackend {
    embedding: Embedding,
}

impl MockFaceBackend {
    pub fn new(raw_embedding: &[f32]) -> Result<Self, FaceError> {
        Ok(Self {
            embedding: Embedding::from_raw(raw_embedding)?,
        })
    }
}

impl FaceBackend for MockFaceBackend {
    fn name(&self) -> &str {
        "mock-face-backend-not-for-production"
    }

    fn availability(&self) -> BackendAvailability {
        BackendAvailability::Unavailable {
            reason: "mock backend: deterministic test double, production-disabled".into(),
            missing: Vec::new(),
        }
    }

    fn detect(&self, frame: &FaceFrame<'_>) -> Result<Vec<FaceDetection>, FaceError> {
        // One synthetic detection covering the whole frame.
        Ok(vec![FaceDetection {
            x: 0.0,
            y: 0.0,
            w: frame.width as f32,
            h: frame.height as f32,
            score: 1.0,
            landmarks: [[0.3, 0.3], [0.7, 0.3], [0.5, 0.5], [0.35, 0.7], [0.65, 0.7]],
        }])
    }

    fn extract(&self, _frame: &FaceFrame<'_>) -> Result<Embedding, FaceError> {
        Ok(self.embedding.clone())
    }
}

/// Default model directory helper for documentation/tests.
pub fn default_models_dir() -> &'static Path {
    Path::new("/var/lib/tb520fu/face-models")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedding_normalizes_and_guards() {
        let e = Embedding::from_raw(&[3.0, 4.0]).unwrap();
        assert_eq!(e.dim(), 2);
        assert!((e.dot(&e).unwrap() - 1.0).abs() < 1e-5);
        assert!((e.values()[0] - 0.6).abs() < 1e-5);
        assert!((e.values()[1] - 0.8).abs() < 1e-5);

        assert_eq!(Embedding::from_raw(&[]), Err(FaceError::EmptyEmbedding));
        assert_eq!(Embedding::from_raw(&[0.0, 0.0, 0.0]), Err(FaceError::ZeroNorm));
        assert_eq!(Embedding::from_raw(&[f32::NAN, 1.0]), Err(FaceError::NonFinite));
        assert_eq!(
            Embedding::from_raw(&[f32::INFINITY, 1.0]),
            Err(FaceError::NonFinite)
        );
        assert_eq!(
            Embedding::from_raw(&vec![0.1f32; MAX_EMBEDDING_DIM + 1]),
            Err(FaceError::TooLarge {
                len: MAX_EMBEDDING_DIM + 1,
                max: MAX_EMBEDDING_DIM
            })
        );
    }

    #[test]
    fn cosine_dimension_mismatch_is_error() {
        let a = Embedding::from_raw(&[1.0, 0.0, 0.0]).unwrap();
        let b = Embedding::from_raw(&[1.0, 0.0]).unwrap();
        assert_eq!(
            a.cosine_similarity(&b),
            Err(FaceError::DimensionMismatch {
                probe: 3,
                enrolled: 2
            })
        );
    }

    #[test]
    fn verification_rejects_below_threshold_and_small_margin() {
        let probe = Embedding::from_raw(&[1.0, 0.0, 0.0]).unwrap();
        let genuine = Embedding::from_raw(&[0.98, 0.20, 0.0]).unwrap();
        let impostor = Embedding::from_raw(&[0.0, 1.0, 0.0]).unwrap();
        let thr = FaceThreshold::default();

        let d = verify_embedding(&probe, &[genuine.clone()], thr).unwrap();
        assert!(d.accepted);
        assert_eq!(d.best_index, Some(0));
        assert!(d.best_similarity > 0.9);

        let d = verify_embedding(&probe, &[impostor.clone()], thr).unwrap();
        assert!(!d.accepted);
        assert_eq!(d.reason, MatchReason::BelowThreshold);
        assert!(d.best_similarity.abs() < 1e-6);

        // Two enrolled identities both above threshold but too close: margin
        // fails (ambiguous identity).
        let other = Embedding::from_raw(&[0.97, 0.24, 0.0]).unwrap();
        let d = verify_embedding(&probe, &[genuine.clone(), other], thr).unwrap();
        assert!(!d.accepted);
        assert_eq!(d.reason, MatchReason::MarginTooSmall);
    }

    #[test]
    fn verification_errors() {
        let probe = Embedding::from_raw(&[1.0, 0.0]).unwrap();
        assert_eq!(
            verify_embedding(&probe, &[], FaceThreshold::default()),
            Err(FaceError::NoEnrolled)
        );
        let bad = FaceThreshold {
            min_similarity: f32::NAN,
            min_margin: 0.1,
        };
        assert_eq!(
            verify_embedding(&probe, &[probe.clone()], bad),
            Err(FaceError::InvalidThreshold)
        );
        let bad = FaceThreshold {
            min_similarity: 0.5,
            min_margin: -1.0,
        };
        assert_eq!(
            verify_embedding(&probe, &[probe.clone()], bad),
            Err(FaceError::InvalidThreshold)
        );
    }

    #[test]
    fn onnx_backend_reports_unavailable_honestly() {
        let cfg = PresenceWakeConfig::default();
        let backend = OnnxScrfdArcFaceBackend::from_config(&cfg);
        assert_eq!(backend.name(), "onnx-scrfd-arcface-int8");
        let avail = backend.availability();
        assert!(!avail.is_available(), "no ONNX models on build host");
        match avail {
            BackendAvailability::Unavailable { missing, reason } => {
                assert!(!missing.is_empty());
                assert!(reason.contains("no fabricated inference"));
            }
            _ => panic!("expected unavailable"),
        }
        let frame = FaceFrame::new(2, 2, &[0u8; 16]).unwrap();
        let err = backend.extract(&frame).unwrap_err();
        assert!(matches!(err, FaceError::BackendUnavailable { .. }));
        assert!(backend.detect(&frame).is_err());
        assert_eq!(backend.security_level(), SecurityLevel::Weak);

        // Frame validation
        assert!(matches!(
            FaceFrame::new(2, 2, &[0u8; 15]),
            Err(FaceError::InvalidFrame { .. })
        ));
    }

    #[test]
    fn mock_backend_is_deterministic_but_marked_non_production() {
        let backend = MockFaceBackend::new(&[1.0, 2.0, 3.0]).unwrap();
        assert!(backend.name().starts_with("mock-"));
        assert!(!backend.availability().is_available());
        let frame = FaceFrame::new(4, 4, &[0u8; 64]).unwrap();
        let a = backend.extract(&frame).unwrap();
        let b = backend.extract(&frame).unwrap();
        assert_eq!(a, b);
        assert!((a.dot(&a).unwrap() - 1.0).abs() < 1e-5);
        assert_eq!(backend.detect(&frame).unwrap().len(), 1);
    }
}
