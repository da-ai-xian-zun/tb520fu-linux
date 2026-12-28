// SPDX-License-Identifier: MIT
use crate::app::View;
use crate::model::{Model, Page};
use std::sync::Arc;
use tb520fu_sys::config::UnifiedConfig;
use tb520fu_sys::wifi::{WifiAp, WifiConnectionDetail, WifiLinkState, WifiState};
use tb520fu_ui::canvas::Canvas;

pub fn render(path: &str, scene: &str) -> Result<(), String> {
    let (page, skin, narrow, long_text) = match scene {
        "settings-home" | "settings-home-light" => (Page::Appearance, "glass-light", false, false),
        "settings-home-dark" => (Page::Appearance, "glass-dark", false, false),
        "settings-display" | "settings-display-dark" => (Page::Display, "glass-dark", false, false),
        "settings-display-light" => (Page::Display, "glass-light", false, false),
        "settings-network" | "settings-network-light" => {
            (Page::Network, "glass-light", false, false)
        }
        "settings-network-dark" => (Page::Network, "glass-dark", false, false),
        "settings-narrow" => (Page::Display, "glass-light", true, false),
        "settings-long" => (Page::Network, "glass-dark", false, true),
        _ => return Err(format!("unknown scene: {scene}")),
    };
    let mut cfg = UnifiedConfig::default();
    cfg.appearance.skin = skin.into();
    let mut model = Model::new(Arc::new(cfg));
    model.page = page;
    if page == Page::Network {
        let ssid = if long_text {
            "TB520FU-演示网络-会议室-超长名称-5GHz".to_owned()
        } else {
            "YogaPad-5G".to_owned()
        };
        model.network = Some(WifiState {
            enabled: true,
            link: WifiLinkState::Connected {
                ssid: ssid.clone(),
                signal: 92,
            },
            active: Some(WifiConnectionDetail {
                ssid,
                signal: 92,
                ip4: "192.0.2.18".into(),
                ..Default::default()
            }),
            networks: if long_text {
                [
                    ("家庭网络-客厅-5GHz-高速", 81, true),
                    ("Studio-Guest-Long-SSID", 66, false),
                    ("TB520FU-实验网络-办公区", 42, true),
                ]
            } else {
                [("Home", 81, true), ("Studio", 66, false), ("", 0, false)]
            }
            .into_iter()
            .filter(|(name, _, _)| !name.is_empty())
            .map(|(name, strength, secure)| WifiAp {
                ssid: name.into(),
                strength,
                secure,
                security_label: String::new(),
                in_use: false,
                saved: secure,
            })
            .collect(),
            ..Default::default()
        });
    }
    let (width, height, logical_w, logical_h) = if narrow {
        (1280, 800, 640.0, 400.0)
    } else {
        (2944, 1840, 1472.0, 920.0)
    };
    let mut canvas = Canvas::new(width, height, 2.0);
    canvas.own_backdrop = true;
    canvas.set_screen_context(0.0, 0.0, logical_w, logical_h);
    View::default().draw(&model, &mut canvas);
    canvas.save_png(path)
}
