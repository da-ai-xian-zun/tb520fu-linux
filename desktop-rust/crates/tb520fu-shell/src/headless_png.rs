// SPDX-License-Identifier: MIT
//! Offline headless PNG scene renderer (`tb520fu-shell --render-png`) using synthetic fixture data.
//! Extracted out of `main.rs` so production shell daemon code stays free of mock fixtures.

use std::time::Instant;

use tb520fu_osk::fcitx::KimpanelEvent;
use tb520fu_osk::layouts::KbMode;
use tb520fu_osk::render::OskRenderer;
use tb520fu_osk::state::OskState;
use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::color::{Palette, Rgba, Skin};
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::TextEngine;

use crate::curtain::Curtain;
use crate::ime_popup::ImePopupState;
use crate::lockscreen::Lockscreen;
use crate::niri_ipc::{ExternalOutput, NiriSnapshot, WindowInfo, WorkspaceInfo};
use crate::notifications::{BannerOsdView, NotifItem};
use crate::statusbar::{PullWing, StatusBar, BAR_HEIGHT};
use crate::stylus_tools::{AnnotItem, CompanionTools, InkStroke, StrokePt};
use crate::sys_state::{
    scan_desktop_apps, BtDevKind, BtPeripheral, ShellPrefs, SysSnapshot, WifiNetwork,
};
use crate::{composite_subcanvas, inline_osk_origin};

pub fn run_headless_png(out_path: &str, args: &[String]) -> Result<(), String> {
    // no compositor here: glass samples the scene's own pre-blurred wallpaper
    tb520fu_ui::canvas::set_own_backdrop_default(true);
    let sw = 1472u32;
    let sh = 920u32;
    let scale = 2.0_f32;
    let pw = ((sw as f32) * scale).round() as u32;
    let ph = ((sh as f32) * scale).round() as u32;

    let mut scene = "console-right";
    let mut skin = Skin::GlassDark;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--scene" if i + 1 < args.len() => {
                scene = args[i + 1].as_str();
                i += 1;
            }
            "--skin" if i + 1 < args.len() => {
                skin = Skin::from_name(&args[i + 1]);
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    if matches!(scene, "console-wifi-light" | "ime-popup-light") {
        skin = Skin::GlassLight;
    }

    let pal = Palette::for_skin(skin);
    let icons = IconSet::new();
    let mut text = TextEngine::new();
    let mut prefs = ShellPrefs::default();
    prefs.skin = skin;
    prefs.night_light = false;

    let mut sys = SysSnapshot {
        time_hm: "14:36".into(),
        time_hms: "14:36:00".into(),
        net_speed_bps: 0,
        date_short: "11月14日 周六".into(),
        date_long: "11月14日 星期六".into(),
        bat_pct: 84,
        bat_charging: true,
        usb_online: true,
        bat_watts: 22.5,
        bat_temp_c: 31.4,
        pen_docked: true,
        pen_charging: false,
        pen_pct: 98,
        pen_hover: false,
        pen_action_seq: 0,
        pen_action_code: 0,
        brightness_pct: 68,
        autobright: true,
        lux: 245.0,
        torch: false,
        charge_limit: 90,
        volume_pct: 62,
        muted: false,
        mic_muted: false,
        wifi_on: true,
        wifi_ssid: "YogaPad-5G".into(),
        wifi_signal: 92,
        wifi_list: vec![
            WifiNetwork {
                ssid: "YogaPad-5G".into(),
                signal: 92,
                active: true,
                secured: true,
                saved: true,
            },
            WifiNetwork {
                ssid: "HomeLab-WiFi7".into(),
                signal: 81,
                active: false,
                secured: true,
                saved: true,
            },
            WifiNetwork {
                ssid: "TB520FU-Hotspot".into(),
                signal: 66,
                active: false,
                secured: true,
                saved: false,
            },
        ],
        bt_on: true,
        bt_device: "Sony WH-1000XM5".into(),
        bt_peripherals: vec![
            BtPeripheral {
                name: "Sony WH-1000XM5".into(),
                mac: "AA:11:22:33:44:55".into(),
                kind: BtDevKind::Audio,
                battery_pct: Some(82),
                official_pen: false,
                connected: true,
                paired: true,
                charging: false,
            },
            BtPeripheral {
                name: "MX Anywhere 3S".into(),
                mac: "BB:11:22:33:44:55".into(),
                kind: BtDevKind::Mouse,
                battery_pct: Some(18),
                official_pen: false,
                connected: true,
                paired: true,
                charging: false,
            },
            BtPeripheral {
                name: "Keychron K3 Pro".into(),
                mac: "CC:11:22:33:44:55".into(),
                kind: BtDevKind::Keyboard,
                battery_pct: Some(64),
                official_pen: false,
                connected: true,
                paired: true,
                charging: false,
            },
        ],
        power_profile: "balanced".into(),
        media_playing: true,
        media_title: "Clair de Lune".into(),
        media_artist: "Claude Debussy".into(),
        screen_recording: false,
    };

    if scene == "console-empty" {
        sys.brightness_pct = 10;
    }

    // Pure-blood Niri "左一右二" ("left full-height 1, right stacked 2") + occupied WS 2 + trailing empty WS 3 `○`!
    let mut niri = NiriSnapshot {
        connected: true,
        workspaces: vec![
            WorkspaceInfo {
                id: 1,
                idx: 1,
                output: "DSI-1".into(),
                is_active: true,
                is_focused: true,
            },
            WorkspaceInfo {
                id: 2,
                idx: 2,
                output: "DSI-1".into(),
                is_active: false,
                is_focused: false,
            },
        ],
        windows: vec![
            WindowInfo {
                id: 10,
                title: "nvim — desktop-rust".into(),
                app_id: "foot".into(),
                workspace_id: Some(1),
                is_focused: true,
                col_index: Some(1),
                row_index: Some(1),
                tile_width: 718.0,
                tile_height: 850.0,
                ..Default::default()
            },
            WindowInfo {
                id: 11,
                title: "Firefox".into(),
                app_id: "firefox".into(),
                workspace_id: Some(1),
                is_focused: false,
                col_index: Some(2),
                row_index: Some(1),
                tile_width: 718.0,
                tile_height: 430.0,
                ..Default::default()
            },
            WindowInfo {
                id: 12,
                title: "cargo test".into(),
                app_id: "foot".into(),
                workspace_id: Some(1),
                is_focused: false,
                col_index: Some(2),
                row_index: Some(2),
                tile_width: 718.0,
                tile_height: 408.0,
                ..Default::default()
            },
            WindowInfo {
                id: 20,
                title: "Rnote".into(),
                app_id: "rnote".into(),
                workspace_id: Some(2),
                is_focused: false,
                col_index: Some(1),
                row_index: Some(1),
                tile_width: 1200.0,
                tile_height: 850.0,
                ..Default::default()
            },
        ],
        overview: false,
        external_dp: Some(ExternalOutput {
            name: "DP-1".into(),
            enabled: true,
        }),
    };

    let mut notifs = vec![
        NotifItem {
            id: 1,
            app_name: "手写笔".into(),
            summary: "Tab Pen Pro 已充满".into(),
            body: "电量 98%".into(),
            time_hm: "14:20".into(),
            created_at: Instant::now(),
            has_default_action: false,
        },
        NotifItem {
            id: 2,
            app_name: "蓝牙".into(),
            summary: "MX Anywhere 3S 电量偏低".into(),
            body: "剩余电量 18%".into(),
            time_hm: "14:32".into(),
            created_at: Instant::now(),
            has_default_action: false,
        },
    ];
    if matches!(scene, "empty-home" | "console-empty") {
        notifs.clear();
    }
    if scene == "empty-home" {
        niri.windows.clear();
        niri.workspaces.truncate(1);
    }

    let mut desktop = Canvas::new(pw, ph, scale);
    desktop.set_screen_context(0.0, 0.0, sw as f32, sh as f32);

    if scene == "lockscreen-glance" {
        let mut lock = Lockscreen::new_session_lock(None);
        let mut osk = OskState::new(sw, sh);
        let mut osk_ren = OskRenderer::new();
        let mut osk_sub = Canvas::new(64, 64, scale);
        lock.enter_lock(&mut osk, false);
        lock.render(
            &mut desktop,
            &icons,
            &mut text,
            &pal,
            &sys,
            &notifs,
            &mut osk,
            &mut osk_ren,
            &mut osk_sub,
        );
        return desktop.save_png(out_path);
    }
    if scene == "lockscreen" {
        let mut lock = Lockscreen::new_session_lock(None);
        let mut osk = OskState::new(sw, sh);
        let mut osk_ren = OskRenderer::new();
        let mut osk_sub = Canvas::new(64, 64, scale);
        lock.enter_lock(&mut osk, false);
        lock.open_auth_stage(&mut osk, true);
        lock.auth_reveal.snap(1.0);
        osk.slide_y.snap(0.0);
        lock.pw_buf = "debian".into();
        lock.render(
            &mut desktop,
            &icons,
            &mut text,
            &pal,
            &sys,
            &notifs,
            &mut osk,
            &mut osk_ren,
            &mut osk_sub,
        );
        return desktop.save_png(out_path);
    }
    if scene == "standby" {
        let mut lock = Lockscreen::new_session_lock(None);
        let mut osk = OskState::new(sw, sh);
        let mut osk_ren = OskRenderer::new();
        let mut osk_sub = Canvas::new(64, 64, scale);
        lock.enter_lock(&mut osk, true);
        lock.render(
            &mut desktop,
            &icons,
            &mut text,
            &pal,
            &sys,
            &notifs,
            &mut osk,
            &mut osk_ren,
            &mut osk_sub,
        );
        return desktop.save_png(out_path);
    }
    if scene == "standby-frame" {
        let mut lock = Lockscreen::new_session_lock(None);
        let mut osk = OskState::new(sw, sh);
        let mut osk_ren = OskRenderer::new();
        let mut osk_sub = Canvas::new(64, 64, scale);
        lock.enter_lock(&mut osk, true);
        lock.set_standby_page(1);
        lock.page_spring.snap(1.0);
        lock.render(
            &mut desktop,
            &icons,
            &mut text,
            &pal,
            &sys,
            &notifs,
            &mut osk,
            &mut osk_ren,
            &mut osk_sub,
        );
        return desktop.save_png(out_path);
    }
    if scene == "annot" {
        let mut tools = CompanionTools::new();
        tools.annot_open = true;
        tools.annot_items.push(AnnotItem::Pen(InkStroke {
            color: Rgba::hex(0xff453a),
            base_width: 5.5,
            pts: vec![
                StrokePt { x: 380.0, y: 310.0, pressure: 0.7 },
                StrokePt { x: 520.0, y: 265.0, pressure: 0.9 },
                StrokePt { x: 690.0, y: 295.0, pressure: 0.85 },
                StrokePt { x: 840.0, y: 250.0, pressure: 0.6 },
            ],
        }));
        tools.render(&mut desktop, &icons, &mut text, &pal, &sys, &niri, &prefs);
        return desktop.save_png(out_path);
    }

    // Render TB520FU stock wallpaper + clean borderless Niri "左一右二" tiled windows (8px radius)
    desktop.clear(Rgba::hex(0x0b1120));
    desktop.draw_wallpaper_background(RectF::new(0.0, 0.0, sw as f32, sh as f32), 1.0);

    if scene != "empty-home" {
        let wy = (BAR_HEIGHT as f32) + 12.0;
        let wh = (sh as f32) - wy - 12.0;
        let left_w = (sw as f32) * 0.5 - 18.0;
        let left_win = RectF::new(12.0, wy, left_w, wh);
        desktop.draw_soft_shadow(left_win, 8.0, 14.0, 5.0, 0.34);
        desktop.fill_round_rect(left_win, 8.0, Rgba::rgba_f(14, 19, 30, 0.88));
        desktop.stroke_round_rect(left_win, 8.0, 2.0, pal.acc.with_alpha(0.85));

        let rx = 12.0 + left_w + 12.0;
        let rw = (sw as f32) - rx - 12.0;
        let rh_top = wh * 0.52 - 6.0;
        let top_right = RectF::new(rx, wy, rw, rh_top);
        let bot_right = RectF::new(rx, wy + rh_top + 12.0, rw, wh - rh_top - 12.0);
        for wr in [top_right, bot_right] {
            desktop.draw_soft_shadow(wr, 8.0, 14.0, 5.0, 0.30);
            desktop.fill_round_rect(wr, 8.0, Rgba::rgba_f(18, 24, 38, 0.84));
            desktop.stroke_round_rect(wr, 8.0, 1.0, Rgba::rgba_f(255, 255, 255, 0.12));
        }
    }

    // TopBar (`46px`)
    let bar_ph = ((BAR_HEIGHT as f32) * scale).round() as u32;
    let mut bar_canvas = Canvas::new(pw, bar_ph, scale);
    bar_canvas.set_screen_context(0.0, 0.0, sw as f32, sh as f32);
    let mut bar = StatusBar::new();
    bar.sync_target(&niri);
    bar.glass_reveal.snap(bar.glass_reveal.target);
    bar.sync_media(&sys);
    bar.media_reveal.snap(bar.media_reveal.target);
    if scene == "topbar-osd" {
        bar.show_volume_osd(68, false);
        bar.osd_reveal.snap(1.0);
        bar.osd_val.snap(0.68);
    } else if scene == "topbar-osd-bri" {
        bar.show_brightness_osd(76);
        bar.osd_reveal.snap(1.0);
        bar.osd_val.snap(0.76);
    }
    bar.step(0.35, true, &niri);
    bar.render(
        &mut bar_canvas,
        &icons,
        &mut text,
        &pal,
        &sys,
        &niri,
        &prefs,
        notifs.len(),
    );
    composite_subcanvas(&mut desktop, &bar_canvas, 0.0, 0.0);

    if scene == "notif-banner" {
        let mut banner = BannerOsdView::default();
        if let Some(first) = notifs.first().cloned() {
            banner.push_banner(first);
            banner.reveal.snap(1.0);
        }
        let bw = 460u32;
        let bh = 104u32;
        let ox = ((sw - bw) as f32) * 0.5;
        let oy = 52.0_f32;
        let mut b_canvas = Canvas::new(
            ((bw as f32) * scale).round() as u32,
            ((bh as f32) * scale).round() as u32,
            scale,
        );
        b_canvas.set_screen_context(ox, oy, sw as f32, sh as f32);
        let _ = banner.render(&mut b_canvas, &icons, &mut text, &pal);
        composite_subcanvas(&mut desktop, &b_canvas, ox, oy);
    }

    // Companion Tools (Window Pill Menu + Media Popup / QuickNote)
    let mut tools = CompanionTools::new();
    if scene == "island-quicknote" {
        tools.island_open = true;
        tools.sync_island(&sys);
        tools.island_reveal.snap(1.0);
        tools.note_open = true;
        tools.note_focused = true;
        tools.note_text = "阅读摘录\n- Debussy: Suite bergamasque\n- Wayland fractional-scale-v1".into();
    } else if scene == "win-menu" {
        tools.open_window_menu(10, 371.0, (BAR_HEIGHT as f32) + 12.0, false);
    }
    let mut tools_canvas = Canvas::new(pw, ph, scale);
    tools_canvas.set_screen_context(0.0, 0.0, sw as f32, sh as f32);
    tools.render(
        &mut tools_canvas,
        &icons,
        &mut text,
        &pal,
        &sys,
        &niri,
        &prefs,
    );
    composite_subcanvas(&mut desktop, &tools_canvas, 0.0, 0.0);

    if matches!(scene, "ime-popup" | "ime-popup-light") {
        // Draw simulated editor text + live caret inside the left tiled window, then composite
        // our OriginOS frosted-glass Pinyin candidate bar right below the caret!
        let sample_line = "debian@tb520fu:~$ 正在使用实体键盘输入中文";
        text.draw_in_rect(
            &mut desktop,
            sample_line,
            RectF::new(34.0, 210.0, 640.0, 28.0),
            16.0,
            tb520fu_ui::text::FontWeight::Normal,
            Rgba::WHITE.with_alpha(0.92),
            cosmic_text::Align::Left,
        );
        let (lw_txt, _) = text.measure(
            sample_line,
            16.0,
            tb520fu_ui::text::FontWeight::Normal,
            scale,
        );
        let caret_x = (34.0 + lw_txt + 3.0).round() as i32;
        let caret_y = 213i32;
        desktop.fill_round_rect(
            RectF::new(caret_x as f32, caret_y as f32, 2.0, 22.0),
            1.0,
            pal.acc,
        );

        let mut popup = ImePopupState::new();
        popup.apply_event(KimpanelEvent::Enable(true));
        popup.apply_event(KimpanelEvent::ShowPreedit(true));
        popup.apply_event(KimpanelEvent::ShowLookupTable(true));
        popup.apply_event(KimpanelEvent::Preedit {
            text: "ni'hao'shi'jie".into(),
            attr: String::new(),
        });
        popup.apply_event(KimpanelEvent::PreeditCaret(14));
        popup.apply_event(KimpanelEvent::LookupTable {
            labels: vec!["1.".into(), "2.".into(), "3.".into(), "4.".into(), "5.".into()],
            candidates: vec![
                "你好世界".into(),
                "你好时节".into(),
                "拟好".into(),
                "霓虹".into(),
                "逆行".into(),
            ],
            has_prev: false,
            has_next: true,
            cursor: 0,
            layout: 2,
        });
        popup.reveal.snap(1.0);
        popup.measure_layout(&mut text, scale, sw as f32);
        let _ = popup.tick(
            0.016,
            false,
            sw as f32,
            sh as f32,
            Some((caret_x, caret_y, 2, 22)),
            None,
        );
        let mut ime_canvas = Canvas::new(
            ((popup.surf_w as f32) * scale).round() as u32,
            ((popup.surf_h as f32) * scale).round() as u32,
            scale,
        );
        ime_canvas.set_screen_context(
            popup.margin_left as f32,
            popup.margin_top as f32,
            sw as f32,
            sh as f32,
        );
        let _ = popup.render(&mut ime_canvas, &mut text, &pal);
        composite_subcanvas(
            &mut desktop,
            &ime_canvas,
            popup.margin_left as f32,
            popup.margin_top as f32,
        );
        return desktop.save_png(out_path);
    }

    if matches!(
        scene,
        "console-right"
            | "console-empty"
            | "console-left-bt"
            | "console-wifi-light"
            | "controls"
            | "cc-edit"
    ) {
        let mut curtain = Curtain::new(scan_desktop_apps());
        curtain.open = true;
        curtain.progress.snap(1.0);
        if scene == "console-left-bt" {
            curtain.wing = PullWing::Left;
            curtain.bt_open = true;
            curtain.bt_spring.snap(1.0);
            curtain.app_menu.search_focused = true;
            curtain.app_menu.query = "f".into();
        } else if scene == "console-wifi-light" {
            curtain.wing = PullWing::Right;
            curtain.wifi_open = true;
            curtain.wifi_spring.snap(1.0);
        } else if scene == "cc-edit" {
            curtain.wing = PullWing::Right;
            curtain.edit_tiles_open = true;
        } else {
            curtain.wing = PullWing::Right;
        }

        let mut osk_inset = 0.0_f32;
        let mut osk_opt: Option<(OskState, OskRenderer)> = None;
        if scene == "console-left-bt" {
            let mut osk = OskState::new(sw, sh);
            osk.prefs.skin = skin;
            osk.pal = pal;
            osk.prefs.mode = KbMode::Split;
            osk.enter_label = Some("打开");
            osk.rebuild_geometry();
            osk.shown = true;
            osk.slide_y.snap(0.0);
            osk_inset = osk.metrics.kb_h + 12.0;
            osk_opt = Some((osk, OskRenderer::new()));
        }

        let mut cc_canvas = Canvas::new(pw, ph, scale);
        cc_canvas.set_screen_context(0.0, 0.0, sw as f32, sh as f32);
        curtain.render(
            &mut cc_canvas,
            &icons,
            &mut text,
            &pal,
            &sys,
            &niri,
            &prefs,
            &notifs,
            osk_inset,
        );
        composite_subcanvas(&mut desktop, &cc_canvas, 0.0, 0.0);

        if let Some((mut osk, mut osk_ren)) = osk_opt {
            let (ox, oy) = inline_osk_origin(&osk, sw as f32, sh as f32);
            let mut osk_canvas = Canvas::new(
                ((osk.metrics.surf_w as f32) * scale).round() as u32,
                ((osk.metrics.surf_h as f32) * scale).round() as u32,
                scale,
            );
            osk_canvas.set_screen_context(ox, oy, sw as f32, sh as f32);
            osk_ren.render(&mut osk, &mut osk_canvas);
            composite_subcanvas(&mut desktop, &osk_canvas, ox, oy);
        }
    }

    desktop.save_png(out_path)
}

