// SPDX-License-Identifier: MIT

//! A1 加固：数值路径不变量属性测试。

//! - `compute_cross_mic_speaker_volumes`（病态/秩亏观测矩阵、极端静音/爆音输入）
//! - `DriftResampler`（极端比率跳变、增益边界、状态不粘死）
//! - `topology.rs`（多屏旋转 / 奇异切边 / 越界坐标整数溢出）
//!
//! 每个测试块打印 `[A1-STATS]` 行，记录真实随机样本数。

use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use tb520fu_link::audio::{
    compute_cross_mic_speaker_volumes, AcousticProbeReport, DriftResampler,
};
use tb520fu_link::topology::{
    collapse_disconnected_components, compute_shared_edges_for_node, normalize_canvas_origin,
    snap_dragged_node, EdgeSide, NodePlacement, NodeScreenInfo, OutputGeom, ResolvedNodeRect,
    ArrangementProfile, SharedEdgeSegment, TopologyStore, TopologyVersion,
};

fn run<S: Strategy>(
    name: &str,
    cases: u32,
    strategy: S,
    f: impl Fn(S::Value) -> Result<(), TestCaseError>,
) where
    S::Value: std::fmt::Debug,
{
    let cfg = ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    let mut runner = TestRunner::new(cfg);
    runner
        .run(&strategy, |v| f(v))
        .unwrap_or_else(|e| panic!("{name} 属性失败: {e}"));
    eprintln!("[A1-STATS] {name}: {cases} samples");
}

fn speaker_ids(m: usize) -> Vec<String> {
    (0..m).map(|i| format!("spk{i}")).collect()
}

// ---------------------------------------------------------------------------
// 1. compute_cross_mic_speaker_volumes
// ---------------------------------------------------------------------------

fn extreme_f32() -> impl Strategy<Value = f32> {
    prop_oneof![
             any::<f32>(),
        Just(f32::NAN),
        Just(f32::INFINITY),
        Just(f32::NEG_INFINITY),
        Just(f32::MAX),
        Just(f32::MIN),
        Just(-120.0),
        Just(0.0),
    ]
}

fn cross_mic_matrix() -> impl Strategy<Value = (Vec<String>, Vec<AcousticProbeReport>)> {
    (2..=5usize).prop_flat_map(|m| {
        proptest::collection::vec(
            (
                any::<bool>(),
                prop_oneof![Just(m), Just(0usize), any::<usize>()],
                extreme_f32(),
                proptest::collection::vec(extreme_f32(), m..=m),
            ),
            0..4,
        )
        .prop_map(move |rec| {
            let ids = speaker_ids(m);
            let reports = rec
                .into_iter()
                .map(|(ok, sel, delta, rms)| {
                    let recorder_node_id = if sel >= m {
                        "outsider".to_string()
                    } else {
                        ids[sel % m].clone()
                    };
                    AcousticProbeReport {
                        ok,
                        recorder_node_id,
                        rms_db: rms,
                        repeat_delta_ms: delta,
                        ..Default::default()
                    }
                })
                .collect();
            (ids, reports)
        })
    })
}

#[test]
fn cross_mic_volumes_never_panic_and_stay_in_pipewire_range() {
    let cases = 10_000;
    run(
        "cross_mic_volumes_never_panic_and_stay_in_pipewire_range",
        cases,
        cross_mic_matrix(),
        |(ids, reports)| {
            let a = compute_cross_mic_speaker_volumes(&ids, &reports);
            let b = compute_cross_mic_speaker_volumes(&ids, &reports);
            prop_assert_eq!(&a, &b);
            if let Some(v) = a {
                prop_assert_eq!(v.len(), ids.len());
                for x in &v {
                    prop_assert!((45..=140).contains(x));
                }
            }
            Ok(())
        },
    );
}

fn moderate_matrix() -> impl Strategy<Value = (Vec<String>, Vec<AcousticProbeReport>)> {
    (2..=4usize).prop_flat_map(|m| {
        proptest::collection::vec(
            (
                prop_oneof![Just(m), Just(0usize)],
                proptest::collection::vec(-80.0f32..-10.0f32, m..=m),
                (0.0f32..30.0f32),
            ),
            1..=4,
        )
        .prop_map(move |rec| {
            let ids = speaker_ids(m);
            let mut rec = rec; rec[0].0 = m; let reports = rec
                .into_iter()
                .map(|(sel, rms, delta)| {
                    let recorder_node_id = if sel >= m {
                        "outsider".to_string()
                    } else {
                        ids[sel % m].clone()
                    };
                    AcousticProbeReport {
                        ok: true,
                        recorder_node_id,
                        rms_db: rms,
                        repeat_delta_ms: delta,
                        ..Default::default()
                    }
                })
                .collect();
            (ids, reports)
        })
    })
}

#[test]
fn cross_mic_volumes_shift_and_permutation_invariance() {
    let cases = 10_000;
    run(
        "cross_mic_volumes_shift_and_permutation_invariance",
        cases,
        moderate_matrix(),
        |(ids, reports)| {
            let m = ids.len();
            let base = compute_cross_mic_speaker_volumes(&ids, &reports)
                .ok_or_else(|| TestCaseError::fail("中等声压输入应能求解"))?;
            // 1) 每支麦克风整体增益平移 +6.5 dB 不改变相对结果
            let shifted: Vec<AcousticProbeReport> = reports
                .iter()
                .map(|r| {
                    let mut c = r.clone();
                    for v in c.rms_db.iter_mut() {
                        *v += 6.5;
                    }
                    c
                })
                .collect();
            let s2 = compute_cross_mic_speaker_volumes(&ids, &shifted)
                .ok_or_else(|| TestCaseError::fail("平移后应可解"))?;
            for (a, b) in base.iter().zip(s2.iter()) {
                prop_assert!(a.abs_diff(*b) <= 1, "增益平移越界: {base:?} vs {s2:?}");
            }
            // 2) 环形置换扬声器 → 结果同样置换
            let mut ids_rot = ids.clone();
            ids_rot.rotate_left(1);
            let reps_rot: Vec<AcousticProbeReport> = reports
                .iter()
                .map(|r| {
                    let mut c = r.clone();
                    c.rms_db.rotate_left(1);
                    c
                })
                .collect();
            let r2 = compute_cross_mic_speaker_volumes(&ids_rot, &reps_rot)
                .ok_or_else(|| TestCaseError::fail("置换后应可解"))?;
            for i in 0..m {
                let rot_val = r2[(i + m - 1) % m];
                prop_assert!(base[i].abs_diff(rot_val) <= 1, "置换不对称: {base:?} vs {r2:?}");
            }
            Ok(())
        },
    );
}

#[test]
fn cross_mic_volumes_deterministic_edges() {
    let ids: Vec<String> = vec!["a".into(), "b".into(), "c".into()];
    let mk = |rec: &str, rms: Vec<f32>| AcousticProbeReport {
        recorder_node_id: rec.into(),
        ok: true,
        rms_db: rms,
        repeat_delta_ms: 0.0,

        ..Default::default()
    };
    // 1) 等声压 -> 各扬声器音量相同
    let equal = vec![
        mk("mic1", vec![-30.0, -30.0, -30.0]),
        mk("outsider", vec![-40.0, -40.0, -40.0]),
    ];
    let v = compute_cross_mic_speaker_volumes(&ids, &equal).expect("等声压可解");
    assert!(v.windows(2).all(|w| w[0] == w[1]), "等声压应等音量: {v:?}");

    // 2) b 在所有麦克风上都更响 +10 dB -> 其 volume_pct 必须更低
    let loud = vec![
        mk("mic1", vec![-30.0, -20.0, -30.0]),
        mk("outsider", vec![-40.0, -30.0, -40.0]),
    ];
    let v = compute_cross_mic_speaker_volumes(&ids, &loud).expect("可解");
    assert!(v[1] < v[0] && v[1] < v[2], "更响的扬声器必须压低音量: {v:?}");

    // 3) 秩亏：2 个扬声器但只有本机麦克风（听不到 2 个远端扬声器）-> None
    let ids2: Vec<String> = vec!["a".into(), "b".into()];
    let rank_def = vec![mk("a", vec![-30.0, -25.0])];
    assert!(compute_cross_mic_speaker_volumes(&ids2, &rank_def).is_none());
    // rms_db 长度错位 / 全 NaN 也必须拒绝
    assert!(compute_cross_mic_speaker_volumes(&ids, &[mk("mic1", vec![-30.0, -25.0])]).is_none());
    let nan_only = vec![mk("mic1", vec![f32::NAN, f32::NAN, f32::NAN])];
    assert!(compute_cross_mic_speaker_volumes(&ids, &nan_only).is_none());

    // 4) 极端静音 / 爆音：不 panic，输出始终在 PipeWire 45..=140 区间
    for lv in [-120.0f32, 0.0, 40.0, 1e30, -1e30, f32::MAX, f32::MIN] {
        let reps = vec![
            mk("mic1", vec![lv, lv, lv]),
            mk("outsider", vec![lv, lv, lv]),
        ];
        if let Some(v) = compute_cross_mic_speaker_volumes(&ids, &reps) {
            assert!(v.iter().all(|x| (45..=140).contains(x)), "lv={lv} -> {v:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// 2. DriftResampler
// ---------------------------------------------------------------------------

#[test]
fn drift_resampler_extreme_ratio_and_gain_never_panic() {
    let cases = 10_000;
    let ratio_strat = prop_oneof![
        any::<f64>(),
        Just(f64::NAN),
        Just(f64::INFINITY),
        Just(f64::NEG_INFINITY),
        Just(0.0),
        Just(-1.0),
        Just(1e300),
        Just(-1e300),
        Just(0.994),
        Just(1.006),
    ];
    let gain_strat = prop_oneof![
        Just(0.0f32),
        Just(1.0),
        Just(1.5),
        Just(f32::NAN),
        Just(f32::INFINITY),
        any::<f32>(),
    ];
    run(
        "drift_resampler_extreme_ratio_and_gain_never_panic",
        cases,
        (
            proptest::collection::vec((any::<i16>(), any::<i16>()), 0..=64),
            any::<usize>(),
            ratio_strat,
            gain_strat.clone(),
            gain_strat,
        ),
        |(input, out_frames, ratio, gl, gr)| {
            let out_frames = out_frames % 192 + 1;
            let mut r = DriftResampler::default();
            let mut out = Vec::new();
            let consumed = r.process(&input, out_frames, ratio, gl, gr, &mut out);
            prop_assert_eq!(out.len(), out_frames * 4);
            prop_assert!(consumed <= input.len());
            if input.is_empty() {
                prop_assert_eq!(consumed, 0);
                prop_assert!(out.iter().all(|b| *b == 0));
            }
            if !ratio.is_nan() {
                prop_assert!(r.frac_pos.is_finite());
                prop_assert!(r.frac_pos >= 0.0 && r.frac_pos < 1.0);
            }
            Ok(())
        },
    );
}

#[test]
fn drift_resampler_gain_bounds_hold() {
    let cases = 5_000;
    run(
        "drift_resampler_gain_bounds_hold",
        cases,
        (
            proptest::collection::vec((any::<i16>(), any::<i16>()), 1..=64),
            0..400usize,
            prop_oneof![Just(0.994f64), Just(1.0), Just(1.006)],
        ),
        |(input, out_frames, ratio)| {
            let out_frames = out_frames % 64 + 1;
            let min_l = input.iter().map(|x| x.0).min().unwrap();
            let max_l = input.iter().map(|x| x.0).max().unwrap();
            let min_r = input.iter().map(|x| x.1).min().unwrap();
            let max_r = input.iter().map(|x| x.1).max().unwrap();
            let mut r = DriftResampler::default();
            let mut out = Vec::new();
            let _ = r.process(&input, out_frames, ratio, 1.0, 1.0, &mut out);
            prop_assert_eq!(out.len(), out_frames * 4);
            for c in out.chunks_exact(4) {
                let l = i16::from_le_bytes([c[0], c[1]]);
                let rr = i16::from_le_bytes([c[2], c[3]]);
                prop_assert!(l >= min_l && l <= max_l);
                prop_assert!(rr >= min_r && rr <= max_r);
            }
            // 增益 0 时必须全静音
            let mut r2 = DriftResampler::default();
            let mut out2 = Vec::new();
            let _ = r2.process(&input, out_frames, ratio, 0.0, 0.0, &mut out2);
            prop_assert!(out2.iter().all(|b| *b == 0));
            Ok(())
        },
    );
}

#[test]
fn drift_resampler_nan_ratio_must_not_poison_state() {
    let mut r = DriftResampler::default();
    let input: Vec<(i16, i16)> = (0..220).map(|i| (8000 - i as i16, -8000 + i as i16)).collect();
    let mut out = Vec::new();
    let _ = r.process(&input, 192, f64::NAN, 1.0, 1.0, &mut out);
    let consumed = r.process(&input, 192, 1.0, 1.0, 1.0, &mut out);
    assert!(consumed > 0);
    assert!(r.frac_pos.is_finite(), "NaN 比率不得污染 frac_pos");
    assert!(r.frac_pos >= 0.0 && r.frac_pos < 1.0);
    #[allow(clippy::needless_range_loop)]
    let any_audio = out.chunks_exact(4).any(|c| c[0] != 0 || c[2] != 0);
    assert!(any_audio, "后续正常比率必须恢复出声，不能永久静音");
}

// ---------------------------------------------------------------------------
// 3. topology.rs
// ---------------------------------------------------------------------------

fn any_output() -> impl Strategy<Value = OutputGeom> {
    (any::<i32>(), any::<i32>(), any::<i32>(), any::<i32>(), any::<u32>())
        .prop_map(|(x, y, w, h, sm)| OutputGeom {
            name: "o".to_string(),
            x, y, w, h,
            scale_milli: sm,
        })
}

#[test]
fn topology_normalized_bounds_never_panic() {
    let cases = 10_000;
    run(
        "topology_normalized_bounds_never_panic",
        cases,
        proptest::collection::vec(any_output(), 0..=3),
        |outputs| {
            let n = NodeScreenInfo {
                node_id: "n".into(),
                display_name: "n".into(),
                outputs,
            };
            let (bw, bh, outs) = n.normalized_bounds();
            prop_assert!(bw >= 1 && bh >= 1);
            for o in &outs {
                prop_assert!(o.w >= 1 && o.h >= 1);
                prop_assert!(o.x >= 0 && o.y >= 0);
            }
            Ok(())
        },
    );
}

fn any_cluster() -> impl Strategy<Value = Vec<NodeScreenInfo>> {
    (2..=3usize).prop_flat_map(|n| {
        proptest::collection::vec(
            proptest::collection::vec(any_output(), 0..=2),
            n..=n,
        )
        .prop_map(move |outs| {
            outs.into_iter()
                .enumerate()
                .map(|(i, outputs)| NodeScreenInfo {
                    node_id: format!("n{i}"),
                    display_name: format!("N{i}"),
                    outputs,
                })
                .collect()
        })
    })
}

fn any_segment() -> impl Strategy<Value = SharedEdgeSegment> {
    (
        any::<i32>(), any::<i32>(), any::<i32>(), any::<i32>(),
        any::<i32>(), any::<i32>(), any::<i32>(), any::<i32>(),
        0..4u8,
    )
        .prop_map(|(ls, le, ps, pe, ox, oy, ow, oh, side)| SharedEdgeSegment {
            local_node_id: "a".to_string(),
            local_output: "o".to_string(),
            side: EdgeSide::Right,
            local_start: ls,
            local_end: le,
            peer_node_id: "b".to_string(),
            peer_output: "p".to_string(),
            peer_start: ps,
            peer_end: pe,
            peer_out_x: ox,
            peer_out_y: oy,
            peer_out_w: ow,
            peer_out_h: oh,
            peer_side: match side {
                0 => EdgeSide::Left,
                1 => EdgeSide::Right,
                2 => EdgeSide::Top,
                _ => EdgeSide::Bottom,
            },
        })
}

fn any_rect() -> impl Strategy<Value = ResolvedNodeRect> {
    (0..3u8).prop_flat_map(|id| {
        (any::<i32>(), any::<i32>(), 1..=4000i32, 1..=4000i32).prop_map(move |(x, y, w, h)| {
            let n = format!("n{id}");
            let outputs = vec![OutputGeom::new("o", 0, 0, w, h, 1000)];
            ResolvedNodeRect {
                node_id: n.clone(),
                display_name: n,
                x, y, w, h,
                origin_shift_x: 0,
                origin_shift_y: 0,
                outputs,
            }
        })
    })
}

#[test]
fn topology_map_to_peer_desktop_never_panics() {
    let cases = 10_000;
    run(
        "topology_map_to_peer_desktop_never_panics",
        cases,
        (any_segment(), any::<i32>(), any::<usize>()),
        |(seg, off, sel)| {
            let (px, py) = seg.map_to_peer_desktop(off);
            let _ = (px, py);
            prop_assert!(seg.len_px() >= 0);
            let _ = seg.contains_offset(off);
            // 退化几何：1 像素宽/高的对端输出也必须安全钳制而不是 panic
            let mut tiny = seg.clone();
            tiny.peer_out_h = 1;
            tiny.peer_out_w = 1;
            let _ = tiny.map_to_peer_desktop(sel as i32);
            let _ = tiny.map_to_peer_desktop(i32::MIN);
            Ok(())
        },
    );
}

#[test]
fn topology_resolve_commit_and_shared_edges_never_panic() {
    let cases = 10_000;
    run(
        "topology_resolve_commit_and_shared_edges_never_panic",
        cases,
        (any_cluster(), any::<i32>()),
        |(nodes, off)| {
            let mut store = TopologyStore::default();
            let first_id = nodes[0].node_id.clone();
            let r1 = store.resolve_for_online_nodes(&nodes);
            prop_assert_eq!(r1.len(), nodes.len());
            store.commit_placements(&first_id, &r1);
            let r2 = store.resolve_for_online_nodes(&nodes);
                        prop_assert_eq!(r2.len(), nodes.len());
            for r in &r2 {
                let segs = compute_shared_edges_for_node(&r2, &r.node_id);
                for s in &segs {
                    prop_assert!(s.len_px() >= 0);
                    let _ = s.map_to_peer_desktop(off);
                }
            }
            // 去掉首个节点（模拟中间节点离线）仍需塌缩并可解析
            let subset: Vec<NodeScreenInfo> = nodes.iter().skip(1).cloned().collect();
            if !subset.is_empty() {
                let r3 = store.resolve_for_online_nodes(&subset);
                prop_assert_eq!(r3.len(), subset.len());
                let _ = collapse_disconnected_components(r3);
            }
            Ok(())
        },
    );
}

#[test]
fn topology_rect_math_never_panics() {
    let cases = 10_000;
    run(
        "topology_rect_math_never_panics",
        cases,
        (
            proptest::collection::vec(any_rect(), 1..=3),
            any::<i32>(),
            any::<i32>(),
        ),
        |(rects, dx, dy)| {
            let _ = snap_dragged_node(&rects, "n0", dx, dy, 100, 100);
            let norm = normalize_canvas_origin(rects.clone());
            prop_assert_eq!(norm.len(), rects.len());
            let coll = collapse_disconnected_components(rects.clone());
            prop_assert_eq!(coll.len(), rects.len());
            for r in &rects {
                for s in compute_shared_edges_for_node(&rects, &r.node_id) {
                    let _ = s.map_to_peer_desktop(dx);
                }
            }
            Ok(())
        },
    );
}


#[test]
fn topology_crdt_merge_and_commit_epoch_saturates() {
    let mut remote = TopologyStore::default();
    remote.profiles.insert(
        "n0|n1".to_string(),
        ArrangementProfile {
            version: TopologyVersion { epoch: u64::MAX, author: "peer".into() },
            placements: vec![NodePlacement {
                node_id: "n0".into(),
                x: i32::MAX,
                y: i32::MIN,
                last_w: i32::MAX,
                last_h: i32::MAX,
            }],
        },
    );
    let mut local = TopologyStore::default();
    assert!(local.merge_from(&remote));
    assert!(!local.merge_from(&remote));
    let rect = ResolvedNodeRect {
        node_id: "n0".into(),
        display_name: "n0".into(),
        x: i32::MAX,
        y: i32::MIN,
        w: 100,
        h: 100,
        origin_shift_x: 0,
        origin_shift_y: 0,
        outputs: vec![OutputGeom::new("o", 0, 0, 100, 100, 1000)],
    };
    let ver = local.commit_placements("n0", &[rect]);
    assert_eq!(ver.epoch, u64::MAX);
    let nodes = vec![
        NodeScreenInfo {
            node_id: "n0".into(),
            display_name: "n0".into(),
            outputs: vec![OutputGeom::new("o", 0, 0, 100, 100, 1000)],
        },
        NodeScreenInfo {
            node_id: "n1".into(),
            display_name: "n1".into(),
            outputs: vec![OutputGeom::new("o", 0, 0, 100, 100, 1000)],
        },
    ];
    let rects = local.resolve_for_online_nodes(&nodes);
    let segs = compute_shared_edges_for_node(&rects, "n0");
    for s in &segs {
        let _ = s.map_to_peer_desktop(0);
    }
    let _ = snap_dragged_node(&rects, "n0", i32::MAX - 10, i32::MIN + 10, 100, 100);
}
