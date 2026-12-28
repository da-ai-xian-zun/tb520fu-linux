// SPDX-License-Identifier: MIT
//! Offline face embedding regression set (all vectors are SYNTHETIC).
//!
//! Covers genuine, impostor, threshold boundary, ambiguous margin, multiple
//! enrolled identities, dimension mismatch, zero vector, NaN and empty input.
//! Replace the fixture with real ArcFace INT8 embeddings once ONNX models and
//! portrait assets are available on the tablet.

use serde_json::Value;
use tb520fu_sensors::face::{
    verify_embedding, Embedding, FaceError, FaceThreshold, MatchReason,
};

fn to_vec(v: &Value) -> Vec<f32> {
    v.as_array()
        .expect("array")
        .iter()
        .map(|x| {
            if x.is_null() {
                f32::NAN
            } else if let Some(s) = x.as_str() {
                match s {
                    "NaN" | "nan" => f32::NAN,
                    "Inf" | "inf" | "Infinity" | "+Inf" => f32::INFINITY,
                    "-Inf" | "-inf" | "-Infinity" => f32::NEG_INFINITY,
                    other => panic!("unknown sentinel {other}"),
                }
            } else {
                x.as_f64().expect("number") as f32
            }
        })
        .collect()
}

#[test]
fn offline_face_regression_fixture_passes() {
    let raw = include_str!("fixtures/face_regression.json");
    let fixture: Value = serde_json::from_str(raw).expect("fixture json");
    assert_eq!(fixture["schema"], "tb520fu.face-regression.v1");
    assert_eq!(fixture["synthetic"], true);
    assert!(fixture["note"].as_str().unwrap().contains("synthetic"));

    let cases = fixture["cases"].as_array().expect("cases");
    assert!(cases.len() >= 12, "regression set too small: {}", cases.len());

    let mut counts = std::collections::BTreeMap::<String, usize>::new();

    for case in cases {
        let name = case["name"].as_str().unwrap();
        let expect = case["expect"].as_str().unwrap();
        *counts.entry(expect.to_string()).or_default() += 1;

        let raw_probe = to_vec(&case["probe"]);
        let threshold = FaceThreshold {
            min_similarity: case["threshold"]["min_similarity"].as_f64().unwrap() as f32,
            min_margin: case["threshold"]["min_margin"].as_f64().unwrap() as f32,
        };

        // Enrolled templates must be valid normalizable embeddings.
        let enrolled: Vec<Embedding> = case["enrolled"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| Embedding::from_raw(&to_vec(e)).expect("valid enrolled vector"))
            .collect();

        let probe = Embedding::from_raw(&raw_probe);

        match expect {
            "err_dimension" => {
                let probe = probe.expect("probe should normalize");
                let err = verify_embedding(&probe, &enrolled, threshold).unwrap_err();
                assert!(
                    matches!(err, FaceError::DimensionMismatch { .. }),
                    "{name}: expected DimensionMismatch, got {err:?}"
                );
            }
            "err_zero" => {
                assert_eq!(probe, Err(FaceError::ZeroNorm), "{name}");
            }
            "err_nonfinite" => {
                assert_eq!(probe, Err(FaceError::NonFinite), "{name}");
            }
            "err_empty" => {
                assert_eq!(probe, Err(FaceError::EmptyEmbedding), "{name}");
            }
            "accept" | "reject_below" | "reject_margin" => {
                let probe = probe.expect("probe should normalize");
                let decision =
                    verify_embedding(&probe, &enrolled, threshold).expect("verify ok");
                // All numeric outputs must be finite.
                assert!(decision.best_similarity.is_finite(), "{name}");
                assert!(decision.second_best_similarity.is_finite(), "{name}");
                assert!(decision.margin.is_finite(), "{name}");
                assert!(
                    (-1.0..=1.0).contains(&decision.best_similarity),
                    "{name}: similarity out of range"
                );
                match expect {
                    "accept" => {
                        assert!(decision.accepted, "{name}: expected accept, got {decision:?}");
                        assert_eq!(decision.reason, MatchReason::Accept, "{name}");
                    }
                    "reject_below" => {
                        assert!(
                            !decision.accepted,
                            "{name}: expected reject, got {decision:?}"
                        );
                        assert_eq!(
                            decision.reason,
                            MatchReason::BelowThreshold,
                            "{name}: {decision:?}"
                        );
                    }
                    "reject_margin" => {
                        assert!(!decision.accepted, "{name}");
                        assert_eq!(decision.reason, MatchReason::MarginTooSmall, "{name}");
                        assert!(decision.margin < threshold.min_margin);
                    }
                    _ => unreachable!(),
                }
            }
            other => panic!("unknown expectation {other} in {name}"),
        }
    }

    // Coverage assertions on the regression set.
    for required in ["accept", "reject_below", "reject_margin", "err_dimension",
                     "err_zero", "err_nonfinite", "err_empty"] {
        assert!(
            counts.get(required).copied().unwrap_or(0) > 0,
            "regression set missing category {required}"
        );
    }
    assert!(counts["accept"] >= 4, "need multiple genuine cases: {counts:?}");
    assert!(counts["reject_below"] >= 3, "need multiple impostor cases: {counts:?}");
}

#[test]
fn verification_is_invariant_to_embedding_scale() {
    let a = Embedding::from_raw(&[2.0, 0.5, -0.25, 1.0]).unwrap();
    let b = Embedding::from_raw(&[4.0, 1.0, -0.5, 2.0]).unwrap();
    let sim = a.cosine_similarity(&b).unwrap();
    assert!((sim - 1.0).abs() < 1e-5, "sim={sim}");
    assert!(sim.is_finite());
}
