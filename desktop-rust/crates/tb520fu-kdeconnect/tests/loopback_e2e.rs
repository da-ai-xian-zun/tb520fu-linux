// SPDX-License-Identifier: MIT
use serde_json::json;
use std::{
    fs, io, net::{IpAddr, Ipv4Addr, SocketAddr}, os::unix::fs::PermissionsExt,
    path::PathBuf, sync::atomic::{AtomicUsize, Ordering}, time::Duration,
};
use tb520fu_kdeconnect::{
    extract_x509_subject_cn,
    packet::{read_bounded_line, sanitize_filename, NetworkPacket, PayloadTransferInfo, PACKET_IDENTITY, PACKET_SHARE_REQUEST},
    sha256_hex, tls::accept_tls_server, DeviceIdentityTls, IdentityInfo, NotificationEvent, PeerConfig, PeerEvent, PeerNode,
};
use tokio::{io::AsyncWriteExt, net::{TcpListener, TcpStream}, sync::broadcast, time::timeout};

static SEQ: AtomicUsize = AtomicUsize::new(1);

fn temp_state_dir(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("tb520fu_kdeconnect_{tag}_{}_{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir temp state");
    dir
}

fn loopback_cfg(dir: PathBuf, name: &str, proto: u32, auto_accept: bool) -> PeerConfig {
    let mut cfg = PeerConfig::new(dir);
    cfg.device_name = name.into();
    cfg.bind_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    cfg.tcp_port = Some(0);
    cfg.udp_port = 0;
    cfg.protocol_version = proto;
    cfg.auto_accept_pair = auto_accept;
    cfg
}

async fn next_ev<F: FnMut(&PeerEvent) -> bool>(rx: &mut broadcast::Receiver<PeerEvent>, mut pred: F) -> PeerEvent {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(ev) = rx.recv().await {
                if pred(&ev) { return ev; }
            }
        }
    }).await.expect("timed out waiting for PeerEvent")
}

#[tokio::test]
async fn unit_packet_bounds_filename_sanitization_and_der_cn() {
    assert_eq!(sanitize_filename("../../evil.txt").unwrap(), "evil.txt");
    assert_eq!(sanitize_filename(r"..\..\win\note.md").unwrap(), "note.md");
    assert!(sanitize_filename("..hidden.pdf").is_err());
    assert!(sanitize_filename(".bashrc").is_err());
    assert!(sanitize_filename("evil\0.txt").is_err());
    assert_eq!(sanitize_filename("/etc/passwd").unwrap(), "passwd");
    for bad in ["../../../", "..", ".", ""] { assert!(sanitize_filename(bad).is_err()); }
    let line = b"0123456789abcdef\n";
    assert!(read_bounded_line(&mut io::Cursor::new(&line[..]), 8).await.is_err());
    assert_eq!(read_bounded_line(&mut io::Cursor::new(&line[..]), 32).await.unwrap().unwrap(), line);
    let dir = temp_state_dir("ut_cn");
    let id_under = "android_01234567_89ab_cdef_01234567";
    let tls = DeviceIdentityTls::generate_with_id(&dir, id_under).unwrap();
    assert_eq!(extract_x509_subject_cn(tls.cert_der.as_ref()).as_deref(), Some(id_under));
    assert_eq!(DeviceIdentityTls::load_or_generate(&dir).unwrap().cert_sha256_hex, tls.cert_sha256_hex);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_loopback_discovery_pair_and_four_plugins_v7() {
    let (dir_a, dir_b) = (temp_state_dir("a_v7"), temp_state_dir("b_v7"));
    let ha = PeerNode::start(loopback_cfg(dir_a.clone(), "Tablet-A", 7, false)).await.unwrap();
    let hb = PeerNode::start(loopback_cfg(dir_b.clone(), "Phone-B", 7, false)).await.unwrap();
    let (mut rx_a, mut rx_b) = (ha.subscribe(), hb.subscribe());

    ha.announce_to(hb.udp_addr().unwrap()).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Connected { trusted: false, .. })).await;
    next_ev(&mut rx_b, |e| matches!(e, PeerEvent::Connected { trusted: false, .. })).await;

    hb.send_ping(ha.device_id(), Some("unpaired".into())).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Rejected { reason, .. } if reason.contains("unpaired"))).await;

    hb.request_pair(ha.device_id()).await.unwrap();
    let req_ev = next_ev(&mut rx_a, |e| matches!(e, PeerEvent::PairRequested { .. })).await;
    assert!(matches!(req_ev, PeerEvent::PairRequested { ref cert_sha256, .. } if cert_sha256 == hb.cert_sha256()));
    ha.respond_pair(hb.device_id(), true).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Paired { .. })).await;
    next_ev(&mut rx_b, |e| matches!(e, PeerEvent::Paired { .. })).await;
    assert_eq!(fs::metadata(dir_a.join("trusted_devices.json")).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::metadata(dir_a.join("device_key.pem")).unwrap().permissions().mode() & 0o777, 0o600);

    hb.send_ping(ha.device_id(), Some("找平板！".into())).await.unwrap();
    assert_eq!(next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Ping { .. })).await, PeerEvent::Ping { device_id: hb.device_id().into(), message: Some("找平板！".into()) });
    ha.send_ping(hb.device_id(), None).await.unwrap();
    assert_eq!(next_ev(&mut rx_b, |e| matches!(e, PeerEvent::Ping { .. })).await, PeerEvent::Ping { device_id: ha.device_id().into(), message: None });

    assert!(ha.send_clipboard(hb.device_id(), "hello-from-tablet", true).await.unwrap());
    let clip = next_ev(&mut rx_b, |e| matches!(e, PeerEvent::Clipboard { .. })).await;
    assert!(matches!(clip, PeerEvent::Clipboard { ref content, .. } if content == "hello-from-tablet"));
    assert!(!hb.send_clipboard(ha.device_id(), "hello-from-tablet", false).await.unwrap());

    let notif = NotificationEvent {
        id: "notif-42".into(), app_name: Some("Messages".into()), title: Some("验证码".into()),
        text: Some("您的登录验证码是 839201".into()), ticker: None, is_cancel: false,
        is_clearable: true, silent: false, time: Some("1732610000000".into()),
        request_reply_id: Some("reply-1".into()), actions: vec!["复制".into(), "标记已读".into()],
    };
    hb.send_notification(ha.device_id(), &notif).await.unwrap();
    assert_eq!(next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Notification { .. })).await, PeerEvent::Notification { device_id: hb.device_id().into(), notification: notif });

    let payload: Vec<u8> = (0..65_537u32).map(|i| ((i.wrapping_mul(31) ^ 0xa5) & 0xff) as u8).collect();
    let (expected_sha, src_file) = (sha256_hex(&payload), dir_b.join("sample.bin"));
    fs::write(&src_file, &payload).unwrap();
    hb.send_file(ha.device_id(), &src_file).await.unwrap();
    let PeerEvent::FileReceived { filename, saved_path, size, sha256, .. } = next_ev(&mut rx_a, |e| matches!(e, PeerEvent::FileReceived { .. })).await else { panic!("expected FileReceived") };
    assert_eq!((filename.as_str(), size, sha256.as_str()), ("sample.bin", payload.len() as u64, expected_sha.as_str()));
    assert_eq!(fs::read(&saved_path).unwrap(), payload);

    let evil_bytes = b"contained-inside-downloads";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let evil_port = listener.local_addr().unwrap().port();
    let (b_tls, a_id, a_fp) = (DeviceIdentityTls::load_or_generate(&dir_b).unwrap(), ha.device_id().to_string(), ha.cert_sha256().to_string());
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let (mut tls_s, _) = accept_tls_server(tcp, &b_tls, Some(a_id), Some(a_fp)).await.unwrap();
        tls_s.write_all(evil_bytes).await.unwrap();
        tls_s.shutdown().await.unwrap();
    });
    let mut raw_body = serde_json::Map::new();
    raw_body.insert("filename".into(), json!("../../evil.txt"));
    let mut evil_pkt = NetworkPacket::new(PACKET_SHARE_REQUEST, raw_body);
    evil_pkt.payload_size = Some(evil_bytes.len() as u64);
    evil_pkt.payload_transfer_info = Some(PayloadTransferInfo { port: evil_port });
    hb.send_raw_packet(ha.device_id(), &evil_pkt).await.unwrap();

    let PeerEvent::FileReceived { saved_path, sha256, .. } = next_ev(&mut rx_a, |e| matches!(e, PeerEvent::FileReceived { filename, .. } if filename == "evil.txt")).await else { panic!("expected evil.txt") };
    assert_eq!(sha256, sha256_hex(evil_bytes));
    assert_eq!(PathBuf::from(&saved_path), fs::canonicalize(dir_a.join("downloads")).unwrap().join("evil.txt"));
    assert!(!dir_a.join("evil.txt").exists());
    for d in [&dir_a, &dir_b] { let _ = fs::remove_dir_all(d); }
}

#[tokio::test]
async fn e2e_reject_wrong_cert_fingerprint_unpair_and_v8_spoof() {
    let (dir_a, dir_b) = (temp_state_dir("a_v8"), temp_state_dir("b_v8"));
    let ha = PeerNode::start(loopback_cfg(dir_a.clone(), "Tablet-V8", 8, true)).await.unwrap();
    let hb = PeerNode::start(loopback_cfg(dir_b.clone(), "Phone-V8", 8, true)).await.unwrap();
    let mut rx_a = ha.subscribe();

    let (b_id, a_addr) = (hb.device_id().to_string(), SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), ha.tcp_port()));
    hb.connect_to(a_addr).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Connected { protocol_version: 8, .. })).await;
    hb.request_pair(ha.device_id()).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Paired { .. })).await;

    let dir_imp = temp_state_dir("impostor");
    DeviceIdentityTls::generate_with_id(&dir_imp, &b_id).unwrap();
    let imp = PeerNode::start(loopback_cfg(dir_imp.clone(), "Fake-B", 8, true)).await.unwrap();
    assert!(imp.connect_to(a_addr).await.is_err());
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Rejected { device_id, .. } if device_id == &b_id)).await;

    let dir_swap = temp_state_dir("swap");
    let swap_tls = DeviceIdentityTls::load_or_generate(&dir_swap).unwrap();
    let mut tcp = TcpStream::connect(a_addr).await.unwrap();
    let plain = IdentityInfo {
        device_id: swap_tls.device_id.clone(), device_name: "Swap".into(), device_type: "phone".into(),
        protocol_version: 8, tcp_port: Some(1716), target_device_id: Some(ha.device_id().into()),
        target_protocol_version: Some(8), incoming_capabilities: vec![], outgoing_capabilities: vec![],
    };
    tcp.write_all(&plain.to_packet().to_wire_line().unwrap()).await.unwrap();
    let (mut tls_s, _) = accept_tls_server(tcp, &swap_tls, None, None).await.unwrap();
    let altered = json!({ "deviceId": "ffffffffffffffffffffffffffffffff", "deviceName": "Swap", "protocolVersion": 8 });
    let _ = tls_s.write_all(&NetworkPacket::from_body(PACKET_IDENTITY, &altered).to_wire_line().unwrap()).await;
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Rejected { reason, .. } if reason.contains("v8 encrypted identity mismatch"))).await;

    hb.unpair(ha.device_id()).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Unpaired { .. })).await;
    hb.send_ping(ha.device_id(), None).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Rejected { reason, .. } if reason.contains("unpaired"))).await;
    for d in [&dir_a, &dir_b, &dir_imp, &dir_swap] { let _ = fs::remove_dir_all(d); }
}

#[tokio::test]
async fn e2e_phase2_unpaired_blocks_clipboard_notification_and_share() {
    use std::sync::Arc;
    use tb520fu_kdeconnect::{packet::{ClipboardEvent, PACKET_NOTIFICATION}, DesktopBridge, MockDesktopBridge};
    let (dir_a, dir_b) = (temp_state_dir("p2_unp_a"), temp_state_dir("p2_unp_b"));
    let mock = Arc::new(MockDesktopBridge::new());
    let ha = PeerNode::start_with_bridge(loopback_cfg(dir_a.clone(), "Tablet-P2", 8, false), Some(mock.clone() as Arc<dyn DesktopBridge>)).await.unwrap();
    let hb = PeerNode::start(loopback_cfg(dir_b.clone(), "Phone-P2", 8, false)).await.unwrap();
    let (mut rx_a, mut rx_b) = (ha.subscribe(), hb.subscribe());

    ha.announce_to(hb.udp_addr().unwrap()).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Connected { trusted: false, .. })).await;
    next_ev(&mut rx_b, |e| matches!(e, PeerEvent::Connected { trusted: false, .. })).await;

    assert!(hb.send_clipboard(ha.device_id(), "secret", false).await.is_err());
    let f_unp = dir_b.join("unp.bin");
    fs::write(&f_unp, b"unpaired").unwrap();
    assert!(hb.send_file(ha.device_id(), &f_unp).await.is_err());

    hb.send_raw_packet(ha.device_id(), &ClipboardEvent { content: "rogue".into(), timestamp: None, is_connect: false }.to_packet()).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Rejected { reason, .. } if reason.contains("kdeconnect.clipboard"))).await;

    hb.send_raw_packet(ha.device_id(), &NetworkPacket::from_body(PACKET_NOTIFICATION, &json!({ "id": "n-1", "title": "Spoof", "text": "No" }))).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Rejected { reason, .. } if reason.contains("kdeconnect.notification"))).await;

    let mut sb = serde_json::Map::new();
    sb.insert("filename".into(), json!("rogue.bin"));
    let mut sp = NetworkPacket::new(PACKET_SHARE_REQUEST, sb);
    sp.payload_size = Some(4);
    sp.payload_transfer_info = Some(PayloadTransferInfo { port: 1739 });
    hb.send_raw_packet(ha.device_id(), &sp).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Rejected { reason, .. } if reason.contains("kdeconnect.share.request"))).await;

    assert!(mock.clipboard_writes().is_empty() && mock.notifications().is_empty());
    assert!(!dir_a.join("downloads/rogue.bin").exists());
    for d in [&dir_a, &dir_b] { let _ = fs::remove_dir_all(d); }
}

#[tokio::test]
async fn e2e_phase2_restart_trust_store_dbus_notif_and_clipboard_echo() {
    use std::{os::unix::fs::symlink, sync::Arc};
    use tb520fu_kdeconnect::{
        packet::PACKET_NOTIFICATION, send_ctl_request, spawn_ctl_server, write_atomic_0600,
        CtlRequest, DesktopBridge, MockDesktopBridge, PairAction, TrustStore,
    };
    let (dir_a, dir_b) = (temp_state_dir("p2_pers_a"), temp_state_dir("p2_pers_b"));
    let mock1 = Arc::new(MockDesktopBridge::new());
    let ha = PeerNode::start_with_bridge(loopback_cfg(dir_a.clone(), "Tablet-Pers", 8, false), Some(mock1.clone() as Arc<dyn DesktopBridge>)).await.unwrap();
    let ctl = dir_a.join("ctl.sock");
    spawn_ctl_server(&ctl, ha.clone()).unwrap();

    let hb = PeerNode::start(loopback_cfg(dir_b.clone(), "Phone-Pers", 8, false)).await.unwrap();
    let (mut rx_a, mut rx_b) = (ha.subscribe(), hb.subscribe());
    ha.announce_to(hb.udp_addr().unwrap()).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Connected { trusted: false, .. })).await;
    next_ev(&mut rx_b, |e| matches!(e, PeerEvent::Connected { trusted: false, .. })).await;

    hb.request_pair(ha.device_id()).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::PairRequested { .. })).await;
    let pr = send_ctl_request(&ctl, &CtlRequest::Pair { device_id: hb.device_id().into() }, Duration::from_secs(5)).await.unwrap();
    assert_eq!((pr.ok, pr.pair_action), (true, Some(PairAction::AcceptedIncoming)));
    next_ev(&mut rx_b, |e| matches!(e, PeerEvent::Paired { .. })).await;
    assert_eq!(fs::metadata(&dir_a).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(dir_a.join("trusted_devices.json")).unwrap().permissions().mode() & 0o777, 0o600);
    let st_resp = send_ctl_request(&ctl, &CtlRequest::Status, Duration::from_secs(3)).await.unwrap().status.unwrap();
    assert_eq!((st_resp.running, st_resp.trusted_peers, st_resp.connected_peers), (true, 1, 1));

    let (saved_id, saved_fp) = (ha.device_id().to_string(), ha.cert_sha256().to_string());
    drop(ha);

    // Symlink & 0644 permission guards on state files
    let sym_dir = temp_state_dir("p2_sym");
    let outside = dir_b.join("outside.json");
    fs::write(&outside, b"{}").unwrap();
    symlink(&outside, sym_dir.join("trusted_devices.json")).unwrap();
    assert!(TrustStore::load(&sym_dir).is_err());
    assert!(write_atomic_0600(&sym_dir, "trusted_devices.json", b"{}").is_err());
    let _ = fs::remove_dir_all(&sym_dir);

    // Restart Tablet from 0600 TrustStore -> immediate trusted=true reconnect without re-pairing
    let mock2 = Arc::new(MockDesktopBridge::new());
    let ha2 = PeerNode::start_with_bridge(loopback_cfg(dir_a.clone(), "Tablet-Pers", 8, false), Some(mock2.clone() as Arc<dyn DesktopBridge>)).await.unwrap();
    assert_eq!((ha2.device_id(), ha2.cert_sha256()), (saved_id.as_str(), saved_fp.as_str()));
    let mut rx_a2 = ha2.subscribe();
    hb.connect_to(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), ha2.tcp_port())).await.unwrap();
    next_ev(&mut rx_a2, |e| matches!(e, PeerEvent::Connected { trusted: true, .. })).await;
    next_ev(&mut rx_b, |e| matches!(e, PeerEvent::Connected { trusted: true, .. })).await;

    // Notifications: control-char strip, duplicate/silent/oversized-id ignore, and cancel -> CloseNotification
    let n1 = NotificationEvent {
        id: "n-101".into(), app_name: Some("短信\x1b[31m".into()), title: Some("验证码\n标题".into()),
        text: Some("登录码 918273\0\x07".into()), ticker: None, is_cancel: false, is_clearable: true,
        silent: false, time: None, request_reply_id: None, actions: vec![],
    };
    hb.send_notification(ha2.device_id(), &n1).await.unwrap();
    next_ev(&mut rx_a2, |e| matches!(e, PeerEvent::Notification { .. })).await;
    hb.send_notification(ha2.device_id(), &n1).await.unwrap(); // duplicate id ignored
    let mut n_silent = n1.clone(); n_silent.id = "n-silent".into(); n_silent.silent = true;
    hb.send_notification(ha2.device_id(), &n_silent).await.unwrap();
    next_ev(&mut rx_a2, |e| matches!(e, PeerEvent::Notification { notification, .. } if notification.id == "n-silent")).await;
    let mut n_long = n1.clone(); n_long.id = "z".repeat(200);
    hb.send_notification(ha2.device_id(), &n_long).await.unwrap();

    hb.send_raw_packet(ha2.device_id(), &NetworkPacket::from_body(PACKET_NOTIFICATION, &json!({ "id": "n-101", "isClear": true }))).await.unwrap();
    next_ev(&mut rx_a2, |e| matches!(e, PeerEvent::Notification { notification, .. } if notification.is_cancel)).await;

    let recs = mock2.notifications();
    assert_eq!(recs.len(), 1);
    assert_eq!((recs[0].app_name.as_str(), recs[0].summary.as_str(), recs[0].body.as_str()), ("短信[31m", "验证码 标题", "登录码 918273"));
    assert_eq!(mock2.closed_ids(), vec![recs[0].id]);

    // Clipboard sync + SHA-256 3s anti-echo cooldown
    assert!(hb.send_clipboard(ha2.device_id(), "inbound-clip", false).await.unwrap());
    next_ev(&mut rx_a2, |e| matches!(e, PeerEvent::Clipboard { content, .. } if content == "inbound-clip")).await;
    assert_eq!(mock2.current_clipboard().as_deref(), Some("inbound-clip"));
    assert_eq!(ha2.sync_local_clipboard_once().await.unwrap(), 0); // echo suppressed!
    mock2.seed_local_clipboard("fresh-tablet-clip");
    assert_eq!(ha2.sync_local_clipboard_once().await.unwrap(), 1);
    next_ev(&mut rx_b, |e| matches!(e, PeerEvent::Clipboard { content, .. } if content == "fresh-tablet-clip")).await;
    assert!(!ha2.send_clipboard(hb.device_id(), "inbound-clip", false).await.unwrap()); // still inside 3s inbound cooldown!

    for d in [&dir_a, &dir_b] { let _ = fs::remove_dir_all(d); }
}

#[tokio::test]
async fn e2e_phase2_share_collision_rename_traversal_truncation_and_oversize() {
    use std::sync::Arc;
    use tb520fu_kdeconnect::{DesktopBridge, MockDesktopBridge};
    let (dir_a, dir_b) = (temp_state_dir("p2_shr_a"), temp_state_dir("p2_shr_b"));
    let mock = Arc::new(MockDesktopBridge::new());
    let mut cfg_a = loopback_cfg(dir_a.clone(), "Tablet-Shr", 7, true);
    cfg_a.max_share_bytes = 4096;
    let ha = PeerNode::start_with_bridge(cfg_a, Some(mock.clone() as Arc<dyn DesktopBridge>)).await.unwrap();
    let hb = PeerNode::start(loopback_cfg(dir_b.clone(), "Phone-Shr", 7, true)).await.unwrap();
    let (mut rx_a, mut rx_b) = (ha.subscribe(), hb.subscribe());

    ha.announce_to(hb.udp_addr().unwrap()).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Connected { .. })).await;
    next_ev(&mut rx_b, |e| matches!(e, PeerEvent::Connected { .. })).await;
    hb.request_pair(ha.device_id()).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Paired { .. })).await;
    next_ev(&mut rx_b, |e| matches!(e, PeerEvent::Paired { .. })).await;

    // Collision non-overwrite: doc.txt -> doc (1).txt -> doc (2).txt + completion notification
    for (idx, bytes, exp) in [(0, b"v0".as_slice(), "doc.txt"), (1, b"v1-keep".as_slice(), "doc (1).txt"), (2, b"v2-keep".as_slice(), "doc (2).txt")] {
        let sub = dir_b.join(format!("c{idx}"));
        fs::create_dir_all(&sub).unwrap();
        let src = sub.join("doc.txt");
        fs::write(&src, bytes).unwrap();
        hb.send_file(ha.device_id(), &src).await.unwrap();
        let PeerEvent::FileReceived { filename, saved_path, .. } = next_ev(&mut rx_a, |e| matches!(e, PeerEvent::FileReceived { .. })).await else { panic!() };
        assert_eq!(filename, exp);
        assert_eq!(fs::read(saved_path).unwrap(), bytes);
    }
    assert_eq!(fs::read(dir_a.join("downloads/doc.txt")).unwrap(), b"v0");
    assert_eq!(fs::read(dir_a.join("downloads/doc (1).txt")).unwrap(), b"v1-keep");
    assert!(mock.notifications().iter().any(|n| n.summary == "已接收文件" && n.body.contains("doc (2).txt")));

    // Traversal (`../../etc/passwd`, `/etc/hosts`) contained; `\0` & hidden `.ssh` rejected
    for raw_name in ["evil\0.bin", ".bashrc", "../../.ssh"] {
        let mut b = serde_json::Map::new();
        b.insert("filename".into(), json!(raw_name));
        let mut p = NetworkPacket::new(PACKET_SHARE_REQUEST, b);
        p.payload_size = Some(4);
        p.payload_transfer_info = Some(PayloadTransferInfo { port: 1740 });
        hb.send_raw_packet(ha.device_id(), &p).await.unwrap();
        next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Rejected { reason, .. } if reason.contains("invalid share.request"))).await;
    }

    // Oversize (> 4096) & truncated payload rejected with zero leftover .part files
    let mut ob = serde_json::Map::new();
    ob.insert("filename".into(), json!("big.iso"));
    let mut op = NetworkPacket::new(PACKET_SHARE_REQUEST, ob);
    op.payload_size = Some(8192);
    op.payload_transfer_info = Some(PayloadTransferInfo { port: 1741 });
    hb.send_raw_packet(ha.device_id(), &op).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Rejected { reason, .. } if reason.contains("max_share_bytes"))).await;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tport = listener.local_addr().unwrap().port();
    let (b_tls, a_id, a_fp) = (DeviceIdentityTls::load_or_generate(&dir_b).unwrap(), ha.device_id().to_string(), ha.cert_sha256().to_string());
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let (mut tls_s, _) = accept_tls_server(tcp, &b_tls, Some(a_id), Some(a_fp)).await.unwrap();
        tls_s.write_all(b"short").await.unwrap();
        tls_s.shutdown().await.unwrap();
    });
    let mut tb = serde_json::Map::new();
    tb.insert("filename".into(), json!("trunc.bin"));
    let mut tp = NetworkPacket::new(PACKET_SHARE_REQUEST, tb);
    tp.payload_size = Some(64);
    tp.payload_transfer_info = Some(PayloadTransferInfo { port: tport });
    hb.send_raw_packet(ha.device_id(), &tp).await.unwrap();
    next_ev(&mut rx_a, |e| matches!(e, PeerEvent::Rejected { reason, .. } if reason.contains("truncated"))).await;
    assert!(!dir_a.join("downloads/trunc.bin").exists());
    assert!(fs::read_dir(dir_a.join("downloads")).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains(".part.")));

    for d in [&dir_a, &dir_b] { let _ = fs::remove_dir_all(d); }
}
