// SPDX-License-Identifier: MIT
//! A1 加固：daemon 自动亮度/HBM 与调度解析数值不变量属性测试。

use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use tb520fu_daemon::autobright::{
    curve, hbm_gain_for_level, AutoBrightConf, AutoBrightCore, HbmPolicy,
};
use tb520fu_daemon::sched::parse_gpu_freq_bounds;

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
        .unwrap_or_else(|e| panic!("{name} property failed: {e}"));
    eprintln!("[A1-STATS] {name}: {cases} samples");
}

#[test]
fn daemon_autobright_curve_bounded_and_monotonic() {
    let cases = 10_000;
    run(
        "daemon_autobright_curve_bounded_and_monotonic",
        cases,
        (
            prop_oneof![
                any::<f64>(),
                Just(f64::NAN),
                Just(f64::INFINITY),
                Just(f64::NEG_INFINITY),
                Just(-1.0),
                Just(0.0),
                Just(1e300),
            ],
            any::<f64>(),
        ),
        |(x, y)| {
            let cx = curve(x);
            prop_assert!(cx.is_finite());
            prop_assert!((0.015..=1.0).contains(&cx), "curve({x}) = {cx}");
            let cy = curve(y);
            prop_assert!(cy.is_finite());
            prop_assert!((0.015..=1.0).contains(&cy), "curve({y}) = {cy}");
            if x.is_finite() && y.is_finite() {
                let (lo, hi) = if x <= y { (x, y) } else { (y, x) };
                prop_assert!(
                    curve(lo) <= curve(hi) + 1e-12,
                    "曲线必须单调: curve({lo}) > curve({hi})"
                );
            }
            Ok(())
        },
    );
}

#[test]
fn daemon_hbm_gain_table_is_bounded_and_monotonic() {
    let mut prev = 0.0;
    for lv in 0..=255u8 {
        let g = hbm_gain_for_level(lv);
        assert!(g.is_finite());
        assert!((1.0..=1.4).contains(&g), "level {lv} gain {g}");
        if lv <= 2 {
            assert!(g >= prev);
            prev = g;
        } else {
            assert_eq!(g, 1.0);
        }
    }
    assert_eq!(hbm_gain_for_level(0), 1.0);
}

#[test]
fn daemon_autobright_core_random_inputs_never_panic() {
    let cases = 5_000;
    run(
        "daemon_autobright_core_random_inputs_never_panic",
        cases,
        (
            any::<f64>(),
            1..=4096i64,
            any::<bool>(),
            any::<f64>(),
            any::<i64>(),
            0.0f64..5.0,
        ),
        |(factor, max_bright, initial_on, lux, cur_raw, dt)| {
            let conf = AutoBrightConf { enabled: true, factor };
            let mut core = AutoBrightCore::new(&conf, max_bright, initial_on, 0.0);
            prop_assert!(core.factor.is_finite());
            prop_assert!((0.25..=8.0).contains(&core.factor));
            let tf0 = core.target_frac(lux);
            prop_assert!(tf0.is_finite());
            prop_assert!((0.012..=1.0).contains(&tf0));
            core.on_reading(lux, Some(cur_raw), dt);
            let tf = core.target_frac(lux);
            prop_assert!(tf.is_finite());
            prop_assert!((0.012..=1.0).contains(&tf));
            if lux.is_finite() && lux >= 0.0 {
                prop_assert!(core.ema.is_some_and(|e| e.is_finite()));
            }
            if let Some(f) = core.learn_owner_choice(cur_raw) {
                prop_assert!(f.is_finite());
                prop_assert!((0.25..=8.0).contains(&f));
            }
            Ok(())
        },
    );
}

#[test]
fn daemon_hbm_policy_random_ops_respect_caps() {
    let cases = 5_000;
    let step_strat = (
        any::<u8>(),
        any::<u8>(),
        any::<bool>(),
        any::<f64>(),
        any::<bool>(),
        any::<u8>(),
        any::<f64>(),
        any::<f64>(),
    );
    run(
        "daemon_hbm_policy_random_ops_respect_caps",
        cases,
        proptest::collection::vec(step_strat, 0..=8),
        |steps| {
            let mut pol = HbmPolicy::new(0.0);
            for (manual, edr, als_on, als_lux, panel_on, max_hbm, bat, now) in steps {
                pol.set_manual(manual, now);
                pol.set_edr(edr);
                pol.update_als(als_on, Some(als_lux));
                let _ = pol.eval(panel_on, max_hbm, bat, now);
                prop_assert!(pol.applied_level <= 2);
                prop_assert!(pol.applied_level <= max_hbm.min(2));
                if !panel_on {
                    prop_assert_eq!(pol.applied_level, 0);
                }
                if !bat.is_finite() {
                    prop_assert_eq!(pol.applied_level, 0);
                }
                let used = pol.used_budget_secs();
                prop_assert!(used.is_finite());
                prop_assert!(used >= 0.0);
            }
            Ok(())
        },
    );
}

#[test]
fn daemon_sched_gpu_freq_parser_matches_tokens() {
    let cases = 5_000;
    let tok = prop_oneof![
        Just("100000000".to_string()),
        Just("0".to_string()),
        Just("abc".to_string()),
        Just("18446744073709551615".to_string()),
        (1u64..1_000_000_000).prop_map(|v| v.to_string()),
    ];
    run(
        "daemon_sched_gpu_freq_parser_matches_tokens",
        cases,
        proptest::collection::vec(tok, 0..20),
        |tokens| {
            let text = tokens.join(" ");
            let mut lo = u64::MAX;
            let mut hi = 0u64;
            for t in &tokens {
                if let Ok(v) = t.parse::<u64>() {
                    if v > 0 {
                        lo = lo.min(v);
                        hi = hi.max(v);
                    }
                }
            }
            let expected = if hi > 0 && lo <= hi { Some((lo, hi)) } else { None };
            prop_assert_eq!(parse_gpu_freq_bounds(&text), expected);
            Ok(())
        },
    );
}
