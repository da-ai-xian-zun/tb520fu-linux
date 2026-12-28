// SPDX-License-Identifier: MIT
//! Deterministic fixtures only. Rendering never starts the IPC or config workers.
use super::*;
use tb520fu_link::audio::{AudioSinkInfo, SpeakerMember};
use tb520fu_link::ipc::{ClusterNodeStatus, LocalIfaceStatus, TransferRecord};

pub(super) fn demo(tab: Tab, dark: bool) -> Panel {
    let mut p = Panel::new(tab);
    let mut cfg = UnifiedConfig::default();
    cfg.appearance.skin = if dark { "glass-dark" } else { "glass-light" }.into();
    p.config = Arc::new(cfg);
    let mut s = ClusterSnapshot {
        local_node_id: "pad".into(),
        local_display_name: "平板".into(),
        active_cursor_node: "desk".into(),
        edge_glow: true,
        niri_gesture_bridge: true,
        drop_shelf_enabled: true,
        show_tray_icon: true,
        pointer_speed: 1.15,
        resistance_px: 14.0,
        waydroid_dir_present: true,
        ei_token_ready: true,
        desktop_env: "Niri".into(),
        inbox_dir: "下载".into(),
        ..Default::default()
    };
    let mut speakers = vec![];
    for (i, (id, name, x, y, w, h)) in [
        ("pad", "平板", 0, 160, 1472, 920),
        ("desk", "工作站", 1472, 0, 1920, 1080),
        ("book", "笔记本", 3392, 80, 1600, 1000),
    ]
    .into_iter()
    .enumerate()
    {
        s.nodes.push(ClusterNodeStatus {
            node_id: id.into(),
            display_name: name.into(),
            is_local: i == 0,
            x,
            y,
            w,
            h,
            hop_count: i as u8,
            via_wireless: i == 2,
            next_hop_name: if i == 2 { "工作站" } else { name }.into(),
            rtt_us: 840 * i as u64,
            ptp_offset_us: if i == 2 { -41 } else { 12 },
            outputs: vec![OutputGeom::new("内建屏幕", 0, 0, w, h, 1000)],
            audio_sinks: vec![
                AudioSinkInfo {
                    name: "speaker".into(),
                    description: "内置扬声器".into(),
                    is_default: true,
                },
                AudioSinkInfo {
                    name: "phones".into(),
                    description: "耳机".into(),
                    is_default: false,
                },
            ],
            ..Default::default()
        });
        speakers.push(SpeakerMember {
            node_id: id.into(),
            sink_name: "speaker".into(),
            volume_pct: [85, 100, 62][i],
            trim_ms: [-10, 0, 12][i],
        });
    }
    s.audio.mode = AudioMode::SpeakerMatrix {
        source_node_id: "desk".into(),
        master_volume_pct: 72,
        members: speakers,
        spatial_2d: true,
        group_latency_ms: 84,
    };
    s.local_ifaces = vec![
        LocalIfaceStatus {
            name: "以太网".into(),
            carrier_up: true,
            active_in_mesh: true,
            addrs: vec!["192.0.2.8".into()],
            ..Default::default()
        },
        LocalIfaceStatus {
            name: "无线局域网".into(),
            carrier_up: true,
            is_wireless: true,
            addrs: vec!["192.0.2.16".into()],
            ..Default::default()
        },
    ];
    s.recent_transfers = vec![
        TransferRecord {
            ts_hms: "14:12".into(),
            direction: "in".into(),
            peer_name: "笔记本".into(),
            summary: "旅行照片".into(),
            size_bytes: 3276800,
            ..Default::default()
        },
        TransferRecord {
            ts_hms: "13:48".into(),
            direction: "out".into(),
            peer_name: "工作站".into(),
            summary: "会议记录".into(),
            size_bytes: 32768,
            ..Default::default()
        },
    ];
    p.accept(Arc::new(s));
    p
}

pub(super) fn render(path: &str, scene: &str) -> Result<(), String> {
    let name = scene
        .strip_suffix("-dark")
        .or_else(|| scene.strip_suffix("-light"))
        .unwrap_or(scene);
    let tab = name
        .strip_prefix("link-panel-")
        .and_then(Tab::parse)
        .ok_or_else(|| format!("unknown scene: {scene}"))?;
    let panel = demo(tab, scene.ends_with("-dark"));
    let mut canvas = Canvas::new(2944, 1840, 2.0);
    canvas.own_backdrop = true;
    canvas.set_screen_context(0.0, 0.0, 1472.0, 920.0);
    View::default().draw(&panel, &mut canvas);
    canvas.save_png(path)
}
