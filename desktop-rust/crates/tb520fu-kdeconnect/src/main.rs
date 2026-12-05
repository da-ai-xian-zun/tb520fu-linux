// SPDX-License-Identifier: MIT
use serde_json::json;
use std::{env, io::{self, Read, Write}, net::SocketAddr, path::{Path, PathBuf}, sync::Arc, time::Duration};
use tb520fu_kdeconnect::{
    default_ctl_socket_path, send_ctl_request, spawn_ctl_server, CtlRequest, DaemonStatus,
    DesktopBridge, DeviceEntry, DeviceIdentityTls, PeerConfig, PeerEvent, PeerNode, TrustStore, ZbusDesktopBridge,
};

fn usage() -> ! {
    eprintln!(
        "Usage:\n  tb520fu-kdeconnect daemon [--port P] [--udp-port U] [--state-dir DIR] [--download-dir DIR] [--max-share-bytes N] [--ctl-sock PATH] [--protocol-version 7|8] [--auto-accept-pair] [--no-desktop-bridge]\n  tb520fu-kdeconnect status [--state-dir DIR] [--ctl-sock PATH]\n  tb520fu-kdeconnect list [--state-dir DIR] [--ctl-sock PATH]\n  tb520fu-kdeconnect pair <device_id|host:port> [--state-dir DIR] [--ctl-sock PATH] [--protocol-version 7|8] [--unpair]\n  tb520fu-kdeconnect unpair <device_id> [--state-dir DIR] [--ctl-sock PATH]\n  tb520fu-kdeconnect send-clipboard <device_id> [text] [--state-dir DIR] [--ctl-sock PATH]\n  tb520fu-kdeconnect ping <host:port> [--message MSG] [--state-dir DIR] [--protocol-version 7|8]\n  tb520fu-kdeconnect send-clip <host:port> <text> [--state-dir DIR] [--protocol-version 7|8]\n  tb520fu-kdeconnect send-file <host:port> <path> [--state-dir DIR] [--protocol-version 7|8]"
    );
    std::process::exit(2);
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let mut args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") { usage(); }
    let cmd = args.remove(0);
    let mut cfg = PeerConfig::desktop_default();
    let (mut ctl_sock_opt, mut explicit_dl, mut no_bridge) = (None::<PathBuf>, false, false);
    let (mut msg, mut unpair, mut pos, mut i) = (None, false, Vec::new(), 0);
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                i += 1;
                cfg.state_dir = PathBuf::from(args.get(i).unwrap_or_else(|| usage()));
                if !explicit_dl && cmd != "daemon" { cfg.download_dir = cfg.state_dir.join("downloads"); }
            }
            "--download-dir" => { i += 1; cfg.download_dir = PathBuf::from(args.get(i).unwrap_or_else(|| usage())); explicit_dl = true; }
            "--max-share-bytes" => { i += 1; cfg.max_share_bytes = args.get(i).and_then(|s| s.parse().ok()).unwrap_or_else(|| usage()); }
            "--ctl-sock" => { i += 1; ctl_sock_opt = Some(PathBuf::from(args.get(i).unwrap_or_else(|| usage()))); }
            "--port" => { i += 1; cfg.tcp_port = Some(args.get(i).and_then(|s| s.parse().ok()).unwrap_or_else(|| usage())); }
            "--udp-port" => { i += 1; cfg.udp_port = args.get(i).and_then(|s| s.parse().ok()).unwrap_or_else(|| usage()); }
            "--protocol-version" => { i += 1; cfg.protocol_version = args.get(i).and_then(|s| s.parse().ok()).unwrap_or_else(|| usage()); }
            "--message" | "-m" => { i += 1; msg = Some(args.get(i).unwrap_or_else(|| usage()).clone()); }
            "--auto-accept-pair" => cfg.auto_accept_pair = true,
            "--no-desktop-bridge" => no_bridge = true,
            "--unpair" => unpair = true,
            _ => pos.push(args[i].clone()),
        }
        i += 1;
    }
    let ctl_sock = ctl_sock_opt.unwrap_or_else(|| default_ctl_socket_path(&cfg.state_dir));

    match cmd.as_str() {
        "daemon" => {
            let bridge = (!no_bridge).then(|| Arc::new(ZbusDesktopBridge::new()) as Arc<dyn DesktopBridge>);
            let h = PeerNode::start_with_bridge(cfg.clone(), bridge).await?;
            spawn_ctl_server(&ctl_sock, h.clone())?;
            let mut rx = h.subscribe();
            let _ = h.broadcast_discovery(cfg.udp_port).await;
            println!("{}", json!({
                "event": "listening", "device_id": h.device_id(), "cert_sha256": h.cert_sha256(),
                "tcp_port": h.tcp_port(), "udp_port": h.udp_addr()?.port(), "protocol_version": cfg.protocol_version,
                "download_dir": cfg.download_dir, "ctl_sock": ctl_sock,
            }));
            let _ = io::stdout().flush();
            loop {
                tokio::select! {
                    Ok(ev) = rx.recv() => { println!("{}", serde_json::to_string(&ev).unwrap_or_default()); let _ = io::stdout().flush(); }
                    _ = tokio::signal::ctrl_c() => break,
                }
            }
            let _ = std::fs::remove_file(&ctl_sock);
            return Ok(());
        }
        "status" => {
            if let Ok(Some(st)) = send_ctl_request(&ctl_sock, &CtlRequest::Status, Duration::from_secs(3)).await.map(|r| r.status) {
                println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
                return Ok(());
            }
            let (tls, trust) = (DeviceIdentityTls::load_or_generate(&cfg.state_dir)?, TrustStore::load(&cfg.state_dir)?);
            println!("{}", serde_json::to_string_pretty(&DaemonStatus {
                running: false, device_id: tls.device_id, device_name: cfg.device_name, cert_sha256: tls.cert_sha256_hex,
                tcp_port: 0, udp_port: 0, protocol_version: cfg.protocol_version, connected_peers: 0, trusted_peers: trust.len(),
                state_dir: cfg.state_dir.to_string_lossy().into_owned(), download_dir: cfg.download_dir.to_string_lossy().into_owned(),
            }).unwrap_or_default());
            return Ok(());
        }
        "list" => {
            if let Ok(Some(devs)) = send_ctl_request(&ctl_sock, &CtlRequest::List, Duration::from_secs(3)).await.map(|r| r.devices) {
                println!("{}", serde_json::to_string_pretty(&devs).unwrap_or_default());
                return Ok(());
            }
            let devs: Vec<DeviceEntry> = TrustStore::load(&cfg.state_dir)?.list().into_iter().map(|d| DeviceEntry {
                device_id: d.device_id, name: d.device_name, cert_sha256: d.cert_sha256, protocol_version: d.protocol_version,
                trusted: true, connected: false, pending_pair_request: false, paired_at: Some(d.paired_at),
            }).collect();
            println!("{}", serde_json::to_string_pretty(&devs).unwrap_or_default());
            return Ok(());
        }
        "unpair" => {
            let target = pos.first().unwrap_or_else(|| usage()).clone();
            if let Ok(resp) = send_ctl_request(&ctl_sock, &CtlRequest::Unpair { device_id: target.clone() }, Duration::from_secs(5)).await {
                if !resp.ok { return Err(io::Error::other(resp.error.unwrap_or_else(|| "unpair failed".into()))); }
                println!("{}", json!({ "event": "unpaired", "device_id": target }));
                return Ok(());
            }
            let removed = TrustStore::load(&cfg.state_dir)?.remove(&target)?;
            println!("{}", json!({ "event": "unpaired", "device_id": target, "removed": removed }));
            return Ok(());
        }
        "send-clipboard" => {
            let device_id = pos.first().unwrap_or_else(|| usage()).clone();
            let content = if let Some(c) = pos.get(1) { c.clone() }
                else if let Ok(Some(clip)) = ZbusDesktopBridge::new().get_clipboard_text().await { clip }
                else { let mut s = String::new(); io::stdin().read_to_string(&mut s)?; s };
            let resp = send_ctl_request(&ctl_sock, &CtlRequest::SendClipboard { device_id: device_id.clone(), content }, Duration::from_secs(5)).await?;
            if !resp.ok { return Err(io::Error::other(resp.error.unwrap_or_else(|| "send-clipboard failed".into()))); }
            println!("{}", json!({ "event": "clipboard_sent", "device_id": device_id, "sent": resp.sent.unwrap_or(false) }));
            return Ok(());
        }
        "pair" if pos.first().is_some_and(|s| s.parse::<SocketAddr>().is_err()) => {
            let device_id = pos.first().unwrap().clone();
            let req = if unpair { CtlRequest::Unpair { device_id: device_id.clone() } } else { CtlRequest::Pair { device_id: device_id.clone() } };
            let resp = send_ctl_request(&ctl_sock, &req, Duration::from_secs(35)).await?;
            if !resp.ok { return Err(io::Error::other(resp.error.unwrap_or_else(|| "pair failed".into()))); }
            println!("{}", json!({ "event": if unpair { "unpaired" } else { "paired" }, "device_id": device_id, "action": resp.pair_action }));
            return Ok(());
        }
        _ => {}
    }

    cfg.udp_port = 0;
    cfg.tcp_port = Some(0);
    cfg.clipboard_poll_interval = None;
    let addr: SocketAddr = pos.first().and_then(|s| s.parse().ok()).unwrap_or_else(|| usage());
    let h = PeerNode::start(cfg).await?;
    let mut rx = h.subscribe();
    let peer_id = h.connect_to(addr).await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Ok(ev) = rx.recv().await {
            if matches!(ev, PeerEvent::Connected { ref device_id, .. } if device_id == &peer_id) { return Ok(()); }
        }
        Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed"))
    }).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect timeout"))??;

    match cmd.as_str() {
        "pair" if unpair => h.unpair(&peer_id).await?,
        "pair" => {
            h.request_pair(&peer_id).await?;
            tokio::time::timeout(Duration::from_secs(30), async {
                while let Ok(ev) = rx.recv().await {
                    match ev {
                        PeerEvent::Paired { ref device_id, .. } if device_id == &peer_id => return Ok(()),
                        PeerEvent::Unpaired { ref device_id, ref reason } if device_id == &peer_id => {
                            return Err(io::Error::new(io::ErrorKind::PermissionDenied, reason.clone()))
                        }
                        _ => {}
                    }
                }
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "disconnected"))
            }).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "pair timed out"))??;
        }
        "ping" => h.send_ping(&peer_id, msg).await?,
        "send-clip" => { let _ = h.send_clipboard(&peer_id, pos.get(1).unwrap_or_else(|| usage()), false).await?; }
        "send-file" => h.send_file(&peer_id, Path::new(pos.get(1).unwrap_or_else(|| usage()))).await?,
        _ => usage(),
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    Ok(())
}
