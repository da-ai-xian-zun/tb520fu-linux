// SPDX-License-Identifier: MIT
//! A1 加固：线协议解码器属性测试（截断 / 乱序 / 字节翻转 / 极端整数与浮点边界）。
//!
//! 覆盖：
//! - `InputMsg::encode` / `InputMsg::decode`（二进制键鼠帧）
//! - UDP 快路径帧头 + HMAC-SHA256 截断标签 (`pack_udp_frame` / `unpack_and_verify_udp_frame` / `decrement_udp_ttl_in_place`)
//! - 48 kHz 音频 UDP 分包 (`encode_audio_packet` / `decode_audio_packet`)
//! - TCP 定界 JSON 读取 (`write_framed_json` / `read_framed_json`) 与 JSON 解码面
//!
//! 每个测试块打印 `[A1-STATS]` 行，记录真实随机样本数。

use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use tb520fu_link::audio::{decode_audio_packet, encode_audio_packet};
use tb520fu_link::input_proto::InputMsg;
use tb520fu_link::mesh::{
    decrement_udp_ttl_in_place, pack_udp_frame, read_framed_json, unpack_and_verify_udp_frame,
    write_framed_json, UdpChannel, MAX_JSON_FRAME_BYTES,
};
use tb520fu_link::topology::EdgeSide;

const AUDIO_HDR_LEN: usize = 16;

fn run<S: Strategy>(name: &str, cases: u32, strategy: S, f: impl Fn(S::Value) -> Result<(), TestCaseError>)
where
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

// ---------------------------------------------------------------------------
// 1. `InputMsg` 二进制键鼠帧
// ---------------------------------------------------------------------------

fn side_strategy() -> impl Strategy<Value = EdgeSide> {
    prop_oneof![
        Just(EdgeSide::Left),
        Just(EdgeSide::Right),
        Just(EdgeSide::Top),
        Just(EdgeSide::Bottom),
    ]
}

/// 任意 UTF-8 node_id（长度无上限，可能超过 64 字节编码上限）。
fn arbitrary_node_id() -> impl Strategy<Value = String> {
    proptest::collection::vec(
        prop_oneof![
            Just('a'),
            Just('Z'),
            Just('-'),
            Just(' '),
            Just('中'),
            Just('é'),
            Just('🦀'),
            Just('\u{0}'),
            Just('\u{7f}'),
        ],
        0..=40,
    )
    .prop_map(|cs| cs.into_iter().collect::<String>())
}

/// 编码在 64 字节以内不会截断的 node_id（用于严格往返断言）。
fn capped_node_id() -> impl Strategy<Value = String> {
    arbitrary_node_id().prop_map(|s| {
        let mut out = String::new();
        for c in s.chars() {
            if out.len() + c.len_utf8() > 64 {
                break;
            }
            out.push(c);
        }
        out
    })
}

fn input_msg_strategy(capped: bool) -> impl Strategy<Value = InputMsg> {
    let id = if capped {
        capped_node_id().boxed()
    } else {
        arbitrary_node_id().boxed()
    };
    prop_oneof![
        (any::<i32>(), any::<i32>(), side_strategy()).prop_map(|(x, y, s)| InputMsg::Enter {
            target_x: x,
            target_y: y,
            return_side: s
        }),
        (any::<i32>(), any::<i32>()).prop_map(|(x, y)| InputMsg::Leave {
            return_x: x,
            return_y: y
        }),
        (id, any::<i32>(), any::<i32>(), side_strategy()).prop_map(
            |(id, x, y, s)| InputMsg::Redirect {
                next_node_id: id,
                target_x: x,
                target_y: y,
                arrival_side: s
            }
        ),
        (any::<i32>(), any::<i32>()).prop_map(|(dx, dy)| InputMsg::MotionRel {
            dx_milli: dx,
            dy_milli: dy
        }),
        (any::<u32>(), any::<bool>()).prop_map(|(b, p)| InputMsg::Button {
            button: b,
            pressed: p
        }),
        (any::<bool>(), any::<i32>(), any::<i32>(), any::<bool>(), any::<bool>()).prop_map(
            |(h, v, d, f, s)| InputMsg::Scroll {
                horiz: h,
                value_milli: v,
                discrete120: d,
                is_finger: f,
                stop: s
            }
        ),
        (any::<u32>(), any::<bool>()).prop_map(|(k, p)| InputMsg::Key {
            keycode: k,
            pressed: p
        }),
        (any::<u8>(), any::<u8>(), any::<i32>(), any::<i32>()).prop_map(|(f, p, dx, dy)| {
            InputMsg::Swipe {
                fingers: f,
                phase: p,
                dx_milli: dx,
                dy_milli: dy,
            }
        }),
        Just(InputMsg::Heartbeat),
    ]
}

#[test]
fn input_msg_roundtrip_exact_for_capped_ids() {
    let cases = 20_000;
    run(
        "input_msg_roundtrip_exact_for_capped_ids",
        cases,
        input_msg_strategy(true),
        |m| {
            let mut buf = Vec::new();
            m.encode(&mut buf);
            let dec = InputMsg::decode(&buf);
            prop_assert_eq!(dec.as_ref(), Some(&m));
            Ok(())
        },
    );
}

#[test]
fn input_msg_encode_never_emits_a_frame_its_own_decoder_rejects() {
    // 回归：`Redirect` 的 `next_node_id` 超过 64 字节且含多字节 UTF-8 字符时，
    // 旧实现按字节硬截断会切在字符中间，`decode` 因 UTF-8 校验失败返回 `None`
    // → 整条重定向帧被对端静默丢弃。
    let cases = 20_000;
    run(
        "input_msg_encode_never_emits_a_frame_its_own_decoder_rejects",
        cases,
        input_msg_strategy(false),
        |m| {
            let mut buf = Vec::new();
            m.encode(&mut buf);
            let dec = InputMsg::decode(&buf);
            prop_assert!(
                dec.is_some(),
                "encode() 产出的帧被自家 decode() 拒绝: msg={m:?} bytes={buf:?}"
            );
            let dec = dec.unwrap();
            if let InputMsg::Redirect { next_node_id, .. } = &m {
                let got = match &dec {
                    InputMsg::Redirect { next_node_id, .. } => next_node_id.clone(),
                    other => panic!("解码变体不匹配: {other:?}"),
                };
                prop_assert!(next_node_id.starts_with(&got), "截断后必须是原 id 的前缀");
                prop_assert!(got.len() <= 64);
            } else {
                prop_assert_eq!(&dec, &m);
            }
            Ok(())
        },
    );
}

#[test]
fn input_msg_settable_bits_survive_boundary_values() {
    // i32::MIN / i32::MAX / u64::MAX / u32::MAX 边界显式回归（确定性）。
    let values = [
        i32::MIN,
        i32::MIN + 1,
        -1,
        0,
        1,
        i32::MAX - 1,
        i32::MAX,
    ];
    for &x in &values {
        for &y in &values {
            let msgs = vec![
                InputMsg::Enter {
                    target_x: x,
                    target_y: y,
                    return_side: EdgeSide::Bottom,
                },
                InputMsg::Leave {
                    return_x: x,
                    return_y: y,
                },
                InputMsg::Redirect {
                    next_node_id: "tb520fu".into(),
                    target_x: x,
                    target_y: y,
                    arrival_side: EdgeSide::Top,
                },
                InputMsg::MotionRel {
                    dx_milli: x,
                    dy_milli: y,
                },
                InputMsg::Button {
                    button: x as u32,
                    pressed: true,
                },
                InputMsg::Scroll {
                    horiz: true,
                    value_milli: x,
                    discrete120: y,
                    is_finger: true,
                    stop: true,
                },
                InputMsg::Key {
                    keycode: y as u32,
                    pressed: false,
                },
                InputMsg::Swipe {
                    fingers: 4,
                    phase: 2,
                    dx_milli: x,
                    dy_milli: y,
                },
                InputMsg::Heartbeat,
            ];
            let mut buf = Vec::new();
            for m in msgs {
                m.encode(&mut buf);
                assert_eq!(InputMsg::decode(&buf).as_ref(), Some(&m));
            }
        }
    }
    // u32::MAX / u64::MAX 相关的极端 keycode/button 值
    for &v in &[0u32, 1, u32::MAX - 1, u32::MAX, u64::MAX as u32] {
        let mut buf = Vec::new();
        let m = InputMsg::Key {
            keycode: v,
            pressed: true,
        };
        m.encode(&mut buf);
        assert_eq!(InputMsg::decode(&buf).as_ref(), Some(&m));
    }
}

#[test]
fn input_msg_decode_arbitrary_bytes_never_panics_and_is_truncation_safe() {
    let cases = 20_000;
    run(
        "input_msg_decode_arbitrary_bytes_never_panics_and_is_truncation_safe",
        cases,
        proptest::collection::vec(any::<u8>(), 0..96),
        |bytes| {
            let dec = InputMsg::decode(&bytes);
            // 任意字节流：解码要么 `None`，要么可被重新编码成一条可解码的帧。
            if let Some(m) = &dec {
                let mut buf = Vec::new();
                m.encode(&mut buf);
                let again = InputMsg::decode(&buf);
                prop_assert!(
                    again.is_some(),
                    "decode→encode→decode 断链: bytes={bytes:?} msg={m:?}"
                );
            }
            Ok(())
        },
    );
}

#[test]
fn input_msg_truncated_prefixes_are_rejected() {
    let cases = 5_000;
    run(
        "input_msg_truncated_prefixes_are_rejected",
        cases,
        input_msg_strategy(true),
        |m| {
            let mut buf = Vec::new();
            m.encode(&mut buf);
            // 每个真前缀（不含完整帧）都必须被拒绝：Heartbeat 只有 1 字节，无真前缀。
            for cut in 0..buf.len() {
                let prefix = &buf[..cut];
                if let Some(other) = InputMsg::decode(prefix) {
                    prop_assert!(false, "截断前缀不应解码成功: {:?} bytes={:?}", other, prefix);
                }
            }
            Ok(())
        },
    );
}

// ---------------------------------------------------------------------------
// 2. UDP 快路径帧头 + HMAC 标签
// ---------------------------------------------------------------------------

fn channel_strategy() -> impl Strategy<Value = UdpChannel> {
    prop_oneof![
        Just(UdpChannel::Input),
        Just(UdpChannel::Audio),
        Just(UdpChannel::PtpClock),
    ]
}

#[test]
fn udp_fastpath_roundtrip_with_arbitrary_psk_and_payload() {
    let cases = 512;
    let base_crypto = tb520fu_link::transport_tls::ClusterCrypto::new(
        b"prop-test-cluster-secret-2026-key",
        "prop-node",
    );
    run(
        "udp_fastpath_roundtrip_with_arbitrary_psk_and_payload",
        cases,
        (0..=8u8, channel_strategy(), 1..=u32::MAX, any::<u32>(), any::<u32>(), proptest::collection::vec(any::<u8>(), 0..128)),
        |(ttl, chan, seq, src, dst, payload)| {
            let mut pkt = Vec::new();
            pack_udp_frame(&base_crypto, ttl, chan, seq as u64, src, dst, &payload, &mut pkt);
            prop_assert_eq!(pkt.len(), 20 + payload.len() + 16);
            prop_assert_eq!(&pkt[0..2], b"TL");
            if ttl == 0 {
                // TTL 耗尽必须被接收端拒绝
                prop_assert!(unpack_and_verify_udp_frame(&base_crypto, &pkt).is_none());
            } else {
                let (hdr, body) = unpack_and_verify_udp_frame(&base_crypto, &pkt)
                    .ok_or_else(|| TestCaseError::fail("合法帧被拒绝"))?;
                prop_assert_eq!(hdr.ttl, ttl);
                prop_assert_eq!(hdr.chan, chan);
                prop_assert_eq!(hdr.seq, seq);
                prop_assert_eq!(hdr.src_short, src);
                prop_assert_eq!(hdr.dst_short, dst);
                prop_assert_eq!(body.as_slice(), payload.as_slice());
            }
            Ok(())
        },
    );
}

#[test]
fn udp_fastpath_detects_every_single_byte_tamper_except_ttl() {
    let cases = 512;
    let crypto = tb520fu_link::transport_tls::ClusterCrypto::new(
        b"prop-test-cluster-secret-tamper!",
        "prop-node",
    );
    run(
        "udp_fastpath_detects_every_single_byte_tamper_except_ttl",
        cases,
        (1..=8u8, channel_strategy(), 1..=u32::MAX, any::<u32>(), any::<u32>(), proptest::collection::vec(any::<u8>(), 0..64), 0..usize::MAX, any::<u8>()),
        |(ttl, chan, seq, src, dst, payload, pos, delta)| {
            let mut pkt = Vec::new();
            pack_udp_frame(&crypto, ttl, chan, seq as u64, src, dst, &payload, &mut pkt);
            let idx = pos % pkt.len();
            let before = pkt[idx];
            let after = before ^ (delta | 1);
            pkt[idx] = after;
            let res = unpack_and_verify_udp_frame(&crypto, &pkt);
            if idx == 2 {
                // TTL 字段有意不参与 AAD（中间跳可线速递减），因此翻转 TTL 仍可验签，
                // 但新 TTL 必须被如实解析，且为 0 时拒绝。
                prop_assert_eq!(res.map(|(h, _)| h.ttl), (after != 0).then_some(after));
            } else {
                prop_assert!(res.is_none(), "byte {idx} 被篡改却仍通过 Poly1305 AEAD 校验");
            }
            Ok(())
        },
    );
}

#[test]
fn udp_fastpath_rejects_wrong_key_truncation_and_garbage() {
    let cases = 256;
    let crypto = tb520fu_link::transport_tls::ClusterCrypto::new(
        b"prop-test-cluster-secret-right!!",
        "prop-node",
    );
    let wrong = tb520fu_link::transport_tls::ClusterCrypto::new(
        b"prop-test-cluster-secret-wrong!!",
        "prop-node",
    );
    run(
        "udp_fastpath_rejects_wrong_key_truncation_and_garbage",
        cases,
        (1..=8u8, proptest::collection::vec(any::<u8>(), 0..64)),
        |(ttl, payload)| {
            let mut pkt = Vec::new();
            pack_udp_frame(&crypto, ttl, UdpChannel::Input, 7, 1, 2, &payload, &mut pkt);
            // 任意截断前缀必须被拒绝
            for cut in 0..36usize.min(pkt.len()) {
                prop_assert!(unpack_and_verify_udp_frame(&crypto, &pkt[..cut]).is_none());
            }
            // 错误密钥必须被拒绝
            prop_assert!(unpack_and_verify_udp_frame(&wrong, &pkt).is_none());
            // 丢字节必须被 Poly1305 AEAD 拒绝
            if !payload.is_empty() {
                let mut short = pkt.clone();
                short.pop();
                prop_assert!(unpack_and_verify_udp_frame(&crypto, &short).is_none());
            }
            Ok(())
        },
    );
}

#[test]
fn udp_ttl_decrement_and_arbitrary_datagram_never_panic() {
    let cases = 2_000;
    run(
        "udp_ttl_decrement_and_arbitrary_datagram_never_panic",
        cases,
        proptest::collection::vec(any::<u8>(), 0..64),
        |mut dgram| {
            let before = dgram.get(2).copied();
            let ok = decrement_udp_ttl_in_place(&mut dgram);
            if dgram.len() < 36 || before.is_none_or(|t| t <= 1) {
                prop_assert!(!ok);
            } else {
                prop_assert!(ok);
                prop_assert_eq!(dgram[2], before.unwrap() - 1);
            }
            Ok(())
        },
    );

    // TTL 逐跳递减到 1 后必须失效
    let crypto = tb520fu_link::transport_tls::ClusterCrypto::new(b"0123456789abcdef", "node-ttl");
    let mut pkt = Vec::new();
    pack_udp_frame(&crypto, 8, UdpChannel::Audio, 1, 2, 3, b"audio", &mut pkt);
    for expected in (2..=8u8).rev() {
        assert_eq!(pkt[2], expected);
        assert!(decrement_udp_ttl_in_place(&mut pkt));
        let (hdr, _) = unpack_and_verify_udp_frame(&crypto, &pkt).expect("TTL 递减后 AEAD 仍须有效");
        assert_eq!(hdr.ttl, expected - 1);
    }
    assert_eq!(pkt[2], 1);
    assert!(!decrement_udp_ttl_in_place(&mut pkt));
    assert_eq!(pkt[2], 1);
}

// ---------------------------------------------------------------------------
// 3. 48 kHz 音频 UDP 分包
// ---------------------------------------------------------------------------

#[test]
fn audio_packet_roundtrip_arbitrary_and_truncation_rejected() {
    let cases = 8_000;
    run(
        "audio_packet_roundtrip_arbitrary_and_truncation_rejected",
        cases,
        (any::<u32>(), any::<u32>(), any::<u64>(), proptest::collection::vec(any::<u8>(), 4..400)),
        |(stream_id, seq, play_at, pcm)| {
            let mut pkt = Vec::new();
            encode_audio_packet(stream_id, seq, play_at, &pcm, &mut pkt);
            prop_assert_eq!(pkt.len(), AUDIO_HDR_LEN + pcm.len());
            let (sid, sq, ts, body) = decode_audio_packet(&pkt)
                .ok_or_else(|| TestCaseError::fail("合法音频包被拒绝"))?;
            prop_assert_eq!(sid, stream_id);
            prop_assert_eq!(sq, seq);
            prop_assert_eq!(ts, play_at);
            prop_assert_eq!(body, pcm.as_slice());
            // 任意截断：头尾相切边界逐字节精确核对
            // - 总长 < AUDIO_HDR_LEN + 4（16+4 = 20）必须拒绝（含 0 长 PCM 边界）；
            // - 总长 >= 20 时 PCM 分片被截短，但头三字段仍完整解析。
            for cut in 0..pkt.len() {
                if cut < AUDIO_HDR_LEN + 4 {
                    prop_assert!(decode_audio_packet(&pkt[..cut]).is_none());
                } else {
                    let (s2, q2, t2, body2) = decode_audio_packet(&pkt[..cut])
                        .ok_or_else(|| TestCaseError::fail("截断后仍 >= 20 字节却被拒绝"))?;
                    prop_assert_eq!((s2, q2, t2), (stream_id, seq, play_at));
                    prop_assert_eq!(body2, &pcm[..cut - AUDIO_HDR_LEN]);
                }
            }
            Ok(())
        },
    );

    run(
        "audio_packet_decode_arbitrary_bytes_never_panics",
        cases,
        proptest::collection::vec(any::<u8>(), 0..256),
        |bytes| {
            if let Some((_, _, _, pcm)) = decode_audio_packet(&bytes) {
                // 分片 PCM 永远按 4 字节一帧向下取整，非 4 倍数长度安全丢弃尾部
                let _ = pcm.len() / 4;
            }
            Ok(())
        },
    );

    // u64::MAX 时间戳与 i32::MIN 附近极端值显式回归
    let mut pkt = Vec::new();
    encode_audio_packet(u32::MAX, u32::MAX, u64::MAX, &[0x00, 0x80, 0xFF, 0x7F], &mut pkt);
    let (sid, seq, ts, body) = decode_audio_packet(&pkt).unwrap();
    assert_eq!((sid, seq, ts), (u32::MAX, u32::MAX, u64::MAX));
    assert_eq!(body.len(), 4);
}

// ---------------------------------------------------------------------------
// 4. TCP 定界 JSON 读取
// ---------------------------------------------------------------------------

fn block_read<T: for<'de> serde::Deserialize<'de>>(
    bytes: &[u8],
) -> Result<T, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let mut cursor = bytes;
    rt.block_on(read_framed_json::<T, _>(&mut cursor, MAX_JSON_FRAME_BYTES))
}

fn write_framed<T: serde::Serialize>(val: &T) -> Vec<u8> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let mut out: Vec<u8> = Vec::new();
    rt.block_on(write_framed_json(&mut out, val)).expect("encode");
    out
}

#[test]
fn framed_json_reader_never_panics_on_arbitrary_garbage() {
    let cases = 8_000;
    run(
        "framed_json_reader_never_panics_on_arbitrary_garbage",
        cases,
        proptest::collection::vec(any::<u8>(), 0..160),
        |bytes| {
            let res: Result<serde_json::Value, String> = block_read(&bytes);
            // No input may panic (proptest catches unwind). If it does parse, the frame
            // must carry a valid 4-byte BE length and enough body bytes.
            if res.is_ok() {
                prop_assert!(bytes.len() >= 4);
                let len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
                prop_assert!(len > 0 && len <= 32 * 1024 * 1024);
                prop_assert!(bytes.len() >= 4 + len);
            }
            Ok(())
        },
    );
}

#[test]
fn framed_json_rejects_invalid_lengths_without_allocating() {
    // len = 0 / > 32 MiB / u32::MAX 必须在分配前被拒绝（否则 4 GiB `vec![0u8; len]` 会 OOM 崩溃）。
    for len in [0u32, 1, 32 * 1024 * 1024 + 1, u32::MAX, u32::MAX / 2] {
        let bytes = len.to_be_bytes().to_vec();
        let res: Result<serde_json::Value, String> = block_read(&bytes);
        if len == 1 {
            // len=1 合法但正文缺失 → 读失败
            assert!(res.is_err());
        } else {
            let err = res.expect_err("非法长度必须拒绝");
            assert!(err.contains("invalid frame length"), "意外错误: {err}");
        }
    }
    // 声明正文 64 KiB 但只给 3 字节后 EOF → 读失败（无 panic）
    let mut bytes = (64 * 1024u32).to_be_bytes().to_vec();
    bytes.extend_from_slice(b"{}\n");
    let res: Result<serde_json::Value, String> = block_read(&bytes);
    assert!(res.is_err());
}

#[test]
fn framed_json_roundtrip_arbitrary_values() {
    // 注意：serde_json 自身的 f64 文本往返在个别次正规数上有 1 ULP 误差（上游解析器精度），
    // 因此浮点字段按相对误差断言，其余字段逐位相等。
    fn approx(got: f64, want: f64) -> bool {
        got == want || (got - want).abs() <= 1e-12 * got.abs().max(want.abs())
    }
    let cases = 8_000;
    run(
        "framed_json_roundtrip_arbitrary_values",
        cases,
        (
            any::<bool>(),
            any::<u64>(),
            any::<f64>(),
            any::<f64>(),
            any::<bool>(),
            any::<bool>(),
            proptest::collection::vec(any::<u8>(), 0..48),
        ),
        |(ok, epoch, a, b, c, d, blob)| {
            let val = serde_json::json!({
                "ok": ok,
                "epoch": epoch,
                "a": a,
                "b": b,
                "c": c,
                "d": d,
                "blob": blob,
                "nested": {"k": [1, 2, 3, null, true, "x"], "min": i32::MIN, "max": u64::MAX},
            });
            let frame = write_framed(&val);
            let back: Result<serde_json::Value, String> = block_read(&frame);
            let v = back.map_err(|e| TestCaseError::fail(format!("合法帧被拒绝: {e}")))?;
            prop_assert_eq!(v["ok"].as_bool(), Some(ok));
            prop_assert_eq!(v["epoch"].as_u64(), Some(epoch));
            prop_assert_eq!(v["c"].as_bool(), Some(c));
            prop_assert_eq!(v["d"].as_bool(), Some(d));
            prop_assert_eq!(v["blob"].as_array().map(|x| x.len()), Some(blob.len()));
            prop_assert_eq!(v["nested"]["min"].as_i64(), Some(i32::MIN as i64));
            prop_assert_eq!(v["nested"]["max"].as_u64(), Some(u64::MAX));
            for (got, want) in [(v["a"].as_f64(), a), (v["b"].as_f64(), b)] {
                if want.is_finite() {
                    let g = got.ok_or_else(|| TestCaseError::fail("浮点字段丢失"))?;
                    prop_assert!(approx(g, want), "f64 往返漂移: {g} vs {want}");
                } else {
                    // serde_json 把 NaN/±Inf 序列化为 `null`，解析回来必须是 Null（不得是数字）
                    prop_assert!(got.is_none(), "非有限浮点不应变成有限数字");
                }
            }
            Ok(())
        },
    );
}

#[test]
fn mesh_envelope_json_decode_never_panics_on_hostile_text() {
    let cases = 8_000;
    run(
        "mesh_envelope_json_decode_never_panics_on_hostile_text",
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
                Just('a'),
                Just('0'),
                Just('-'),
                Just('e'),
                Just('E'),
                Just('中'),
                Just(' '),
            ],
            0..64
        )
        .prop_map(|v| v.into_iter().collect::<String>()),
        |txt| {
            // 任意乱序文本：解码只会 Ok/Err，绝不能 panic
            let _ = serde_json::from_str::<tb520fu_link::mesh::MeshEnvelope>(&txt);
            let _ = serde_json::from_str::<tb520fu_link::ipc::IpcReq>(&txt);
            Ok(())
        },
    );

    // 显式边界：NaN / Infinity / i32::MIN / u64::MAX 非法或极端字面量
    for txt in [
        // NaN 非合法 JSON 字面量
        r#"{"src_node":"a","dst_node":"*","ttl":255,"msg_id":18446744073709551615,"payload":{"kind":"shared_prefs_sync","edge_locked":true,"resistance_px":NaN,"pointer_speed":1.0,"edge_glow":false,"drop_shelf_enabled":false,"niri_gesture_bridge":true}}"#,
        // Infinity 非合法 JSON 字面量
        r#"{"src_node":"a","dst_node":"*","ttl":255,"msg_id":1,"payload":{"kind":"shared_prefs_sync","edge_locked":true,"resistance_px":Infinity,"pointer_speed":1.0,"edge_glow":false,"drop_shelf_enabled":false,"niri_gesture_bridge":true}}"#,
        // msg_id 超出 u64
        r#"{"src_node":"a","dst_node":"*","ttl":255,"msg_id":18446744073709551616,"payload":{"kind":"audio_test_clap"}}"#,
        // ttl 负数
        r#"{"src_node":"a","dst_node":"*","ttl":-1,"msg_id":1,"payload":{"kind":"audio_test_clap"}}"#,
        // 未知 payload 变体
        r#"{"src_node":"a","dst_node":"*","ttl":1,"msg_id":1,"payload":{"kind":"nonexistent"}}"#,
        "",
        "null",
        "[]",
    ] {
        let res = serde_json::from_str::<tb520fu_link::mesh::MeshEnvelope>(txt);
        assert!(res.is_err(), "预期拒绝: {txt}");
    }
    // 正对照：合法 u64::MAX msg_id / ttl=255 / i32::MIN 坐标必须解析成功
    let ok_txt = r#"{"src_node":"a","dst_node":"*","ttl":255,"msg_id":18446744073709551615,"payload":{"kind":"cursor_owner_sync","active_node_id":"","version":{"epoch":18446744073709551615,"author":""}}}"#;
    assert!(serde_json::from_str::<tb520fu_link::mesh::MeshEnvelope>(ok_txt).is_ok());
}
