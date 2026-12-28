// SPDX-License-Identifier: MIT
//! A1 加固：daemon Unix Socket 16 KiB 行协议与 IPC JSON 解析面属性测试。

use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};
use std::io::{BufReader, Cursor};

use tb520fu_daemon::protocol::{read_bounded_line, DaemonReq, MAX_IPC_LINE_BYTES};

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

/// 单行 ASCII 输入（含换行符），用于精确断言截断/超限语义。
fn ascii_line_input() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(
        prop_oneof![Just(b'a'), Just(b' '), Just(b'\n'), Just(b'\r')],
        0..200,
    )
}

#[test]
fn daemon_read_bounded_line_ascii_exact_semantics() {
    let cases = 10_000;
    run(
        "daemon_read_bounded_line_ascii_exact_semantics",
        cases,
        (ascii_line_input(), 0..=160usize),
        |(bytes, max_bytes)| {
            let first_line_len = match bytes.iter().position(|&b| b == b'\n') {
                Some(i) => i + 1,
                None => bytes.len(),
            };
            let mut reader = BufReader::new(Cursor::new(bytes.clone()));
            let mut line = String::new();
            let res = read_bounded_line(&mut reader, &mut line, max_bytes);
            if first_line_len <= max_bytes {
                prop_assert_eq!(res, Ok(first_line_len));
                prop_assert_eq!(line.as_bytes(), &bytes[..first_line_len]);
            } else {
                prop_assert!(res.is_err(), "超限行必须拒绝: {bytes:?} max={max_bytes}");
                prop_assert!(line.is_empty(), "超限后必须清空缓冲: {line:?}");
            }
            Ok(())
        },
    );
}

#[test]
fn daemon_read_bounded_line_arbitrary_bytes_never_panics() {
    let cases = 5_000;
    run(
        "daemon_read_bounded_line_arbitrary_bytes_never_panics",
        cases,
        (
            proptest::collection::vec(any::<u8>(), 0..300),
            0..=256usize,
        ),
        |(bytes, max_bytes)| {
            let mut reader = BufReader::new(Cursor::new(bytes.clone()));
            let mut line = String::new();
            match read_bounded_line(&mut reader, &mut line, max_bytes) {
                Ok(n) => {
                    prop_assert!(n <= max_bytes);
                    prop_assert_eq!(line.len(), n);
                }
                Err(e) => {
                    prop_assert!(!e.is_empty());
                }
            }
            Ok(())
        },
    );
}

#[test]
fn daemon_read_bounded_line_boundary_and_invalid_utf8() {
    // 精确边界：行长（含换行）= max_bytes 接受，多 1 字节必须拒绝。
    for max_bytes in [1usize, 2, 16, 64, 256] {
        for payload_len in [0usize, 1, max_bytes - 1, max_bytes, max_bytes + 1] {
            let mut input = vec![b'a'; payload_len];
            input.push(b'\n');
            let mut reader = BufReader::new(Cursor::new(input));
            let mut line = String::new();
            let res = read_bounded_line(&mut reader, &mut line, max_bytes);
            if payload_len + 1 <= max_bytes {
                assert_eq!(res, Ok(payload_len + 1));
                assert_eq!(line.len(), payload_len + 1);
                assert!(line.ends_with('\n'));
            } else {
                assert!(res.is_err());
                assert!(line.is_empty());
            }
        }
    }
    // 非法 UTF-8 字节不得 panic，必须是 Err。
    let mut reader = BufReader::new(Cursor::new(vec![0xffu8, 0xfe, b'\n']));
    let mut line = String::new();
    assert!(read_bounded_line(&mut reader, &mut line, MAX_IPC_LINE_BYTES).is_err());

    // 16 KiB 真实上限：超限大行（无换行）必须拒绝，不分配巨型 String 或 panic。
    let huge = vec![b'x'; MAX_IPC_LINE_BYTES + 1];
    let mut reader = BufReader::new(Cursor::new(huge));
    let mut line = String::new();
    let err = read_bounded_line(&mut reader, &mut line, MAX_IPC_LINE_BYTES).unwrap_err();
    assert!(err.contains("exceeds maximum line length"));
    assert!(line.is_empty());
}

#[test]
fn daemon_req_json_decode_never_panics_on_hostile_text() {
    let cases = 5_000;
    run(
        "daemon_req_json_decode_never_panics_on_hostile_text",
        cases,
        proptest::collection::vec(
            prop_oneof![
                Just('{'),
                Just('}'),
                Just('"'),
                Just(':'),
                Just(','),
                Just('['),
                Just(']'),
                Just('\\'),
                Just('\n'),
                Just('a'),
                Just('0'),
                Just('-'),
                Just('e'),
                Just('E'),
                Just('中'),
                Just(' '),
            ],
            0..64,
        )
        .prop_map(|v| v.into_iter().collect::<String>()),
        |txt| {
            let parsed = serde_json::from_str::<DaemonReq>(&txt);
            if let Ok(req) = parsed {
                let round = serde_json::to_string(&req)
                    .map_err(|e| TestCaseError::fail(format!("已解析但序列化失败: {e}")));
                let round = round?;
                prop_assert!(serde_json::from_str::<DaemonReq>(&round).is_ok());
            }
            Ok(())
        },
    );

    // 显式边界：NaN / Infinity / 越界整数 / 缺少必需字段必须安全拒绝。
    for txt in [
        r#"{"cmd":"set_brightness","percent":NaN}"#,
        r#"{"cmd":"set_brightness","percent":Infinity}"#,
        r#"{"cmd":"set_brightness","percent":256}"#,
        r#"{"cmd":"set_brightness","percent":-1}"#,
        r#"{"cmd":"set_hbm","level":18446744073709551616}"#,
        r#"{"cmd":"edr","raw":9223372036854775808}"#,
        r#"{"cmd":"set_torch"}"#,
        r#"{"cmd":"nonexistent"}"#,
        "",
        "null",
        "[]",
    ] {
        assert!(
            serde_json::from_str::<DaemonReq>(txt).is_err(),
            "预期拒绝: {txt}"
        );
    }
    // 正对照：u8::MAX / i64::MIN / 缺省 default 字段必须解析成功。
    let ok = r#"{"cmd":"edr","raw":-9223372036854775808}"#;
    let parsed = serde_json::from_str::<DaemonReq>(ok);
    assert!(parsed.is_ok(), "合法 i64::MIN 请求被拒绝: {parsed:?}");
}
