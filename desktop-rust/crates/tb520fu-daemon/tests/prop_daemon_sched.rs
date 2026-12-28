// SPDX-License-Identifier: MIT
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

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
            let expected = if hi > 0 && lo <= hi {
                Some((lo, hi))
            } else {
                None
            };
            prop_assert_eq!(parse_gpu_freq_bounds(&text), expected);
            Ok(())
        },
    );
}
