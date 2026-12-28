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
    if matches!(scene, "widgets-showcase" | "widgets-showcase-light") {
        let skin = if scene == "widgets-showcase-light" {
            Skin::GlassLight
        } else {
            Skin::GlassDark
        };
        let mut canvas = Canvas::new(pw, ph, scale);
        canvas.set_screen_context(0.0, 0.0, sw as f32, sh as f32);
        showcase::draw(&mut canvas, &Palette::for_skin(skin));
        return canvas.save_png(out_path);
    }
    match scene {
        "console-wifi-light" | "ime-popup-light" | "stylus-tools-light" | "clip-popup-light"
        | "annot-light" => skin = Skin::GlassLight,
        "stylus-tools-dark" | "clip-popup-dark" | "annot-dark" => skin = Skin::GlassDark,
        _ => {}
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
        bat_bypass: false,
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
        wifi_link: crate::sys_state::WifiLinkState::Connected {
            ssid: "YogaPad-5G".into(),
            signal: 92,
        },
        wifi_ssid: "YogaPad-5G".into(),
        wifi_signal: 92,
        wired_link: crate::sys_state::WiredLinkState::Disconnected,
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
        link_peers: 2,
        link_edge_locked: false,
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
        lock.enter_lock(&mut osk);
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
        lock.enter_lock(&mut osk);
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
    if matches!(scene, "annot" | "annot-dark" | "annot-light") {
        let mut tools = CompanionTools::in_memory();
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
        tools.annot_items.push(AnnotItem::Arrow {
            x0: 710.0, y0: 480.0, x1: 842.0, y1: 282.0,
            color: pal.acc, width: 5.0,
        });
        tools.annot_items.push(AnnotItem::Rect {
            rect: RectF::new(352.0, 204.0, 550.0, 156.0),
            color: pal.ink, width: 3.0,
        });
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
    let mut tools = CompanionTools::in_memory();
    if matches!(scene, "stylus-tools" | "stylus-tools-light" | "stylus-tools-dark") {
        prefs.pen_orb = true;
        prefs.live_captions = true;
        tools.orb_expanded = true;
        tools.note_open = true;
        tools.note_focused = true;
        tools.note_text = "周末行程\n周六  09:30  美术馆\n周日  14:00  中心公园\n集合地点  ".into();
        tools.note_ime_preedit = "bei men".into();
        tools.caption_history.push_back("沿着河岸向北走，过桥之后右转。".into());
        tools.caption_partial = "前方就是美术馆".into();
    } else if matches!(scene, "clip-popup" | "clip-popup-light" | "clip-popup-dark") {
        let history = &mut tools.clip_popup;
        for line in ["新建画板", "周六 09:30", "雨后，窗外的树叶映着细碎的光。", "美术馆北门", "今日行程\n美术馆 · 中心公园"] {
            history.push_text(line.into());
        }
        let mut preview = Canvas::new(320, 200, 1.0);
        preview.clear(pal.mat);
        preview.draw_wallpaper_background(RectF::new(0.0, 0.0, 320.0, 200.0), 1.0);
        history.push_png_with_origin(preview.encode_png_bytes()?, true);
        history.push_text_with_origin("周末摄影展 · 城市的光影".into(), true);
        history.push_text("14:00  中心公园".into());
        history.toggle();
    } else if scene == "island-quicknote" {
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

mod showcase {
    use super::{Canvas, IconSet, Palette, RectF, TextEngine};
    use tb520fu_ui::text::{Align, FontWeight};
    use tb520fu_ui::widgets::{
        draw_origin_pill_slider, ExpandableHeroCard, HitTable, InlineTextField, KineticScroll, ListRowItem,
        PopoverCard, QuickTileOrb, RowLeading, RowTrailing, SegmentedTabs, TileState, ToggleSwitch, UiScope,
        WidgetTextCache,
    };

    type Ui<'a> = UiScope<'a, u8>;

    pub(super) fn draw(canvas: &mut Canvas, pal: &Palette) {
        let screen = RectF::new(0.0, 0.0, canvas.logical_width(), canvas.logical_height());
        canvas.clear(pal.mat);
        canvas.draw_wallpaper_background(screen, 1.0);
        canvas.fill_rect(screen, pal.mat.with_alpha(0.78));
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let mut hits = HitTable::new();
        let mut cache = WidgetTextCache::default();
        let mut ui = UiScope::new(canvas, &icons, &mut text, pal, &mut hits, 1.0).with_text_cache(&mut cache);

        let mut page = screen.pad(56.0, 44.0);
        let mut top = page.cut_top(52.0, 28.0);
        let search = top.cut_right(286.0, 32.0);
        ui.inline_text_field(
            search,
            InlineTextField {
                icon: Some("search"),
                placeholder: "搜索",
                value: "",
                cursor: 0,
                preedit: None,
                focused: false,
                hit: Some(1),
                clear_hit: Some(2),
            },
        );
        let title = top.cut_left(154.0, 16.0);
        ui.text.draw_in_rect(ui.canvas, "控制中心", title, 34.0, FontWeight::Bold, pal.ink, Align::Left);
        ui.text.draw_in_rect(ui.canvas, "14:36", top, 21.0, FontWeight::Medium, pal.ink3, Align::Left);

        icon_strip(&mut ui, page.cut_bottom(102.0, 24.0));
        quick_controls(&mut ui, page.grid_cell(3, 1, 0, 0, 24.0, 0.0));
        connections(&mut ui, page.grid_cell(3, 1, 1, 0, 24.0, 0.0));
        settings(&mut ui, page.grid_cell(3, 1, 2, 0, 24.0, 0.0));
    }

    fn icon_strip(ui: &mut Ui<'_>, bounds: RectF) {
        let names = [
            "wifi_idle",
            "wifi_1",
            "wifi_2",
            "wifi_3",
            "wifi_connecting",
            "wifi_alert",
            "ethernet",
            "usb_tether",
            "bluetooth_idle",
            "bluetooth_connected",
            "info",
            "battery_charging",
            "sliders",
            "link_mesh",
            "display",
            "keyboard_pogo",
        ];
        ui.canvas.fill_glass_panel(bounds, 28.0, ui.pal, 1.0);
        let rail = bounds.pad(20.0, 0.0);
        for (i, name) in names.iter().enumerate() {
            let cell = rail.grid_cell(names.len(), 1, i, 0, 0.0, 0.0);
            let color = if *name == "wifi_alert" { ui.pal.danger } else { ui.pal.icon };
            ui.icons.draw(ui.canvas, name, cell.align_box(28.0, 28.0, 0.5, 0.5), color, 2.0);
        }
    }

    fn heading(ui: &mut Ui<'_>, rect: RectF, label: &str) {
        ui.text.draw_in_rect(ui.canvas, label, rect, 18.0, FontWeight::Bold, ui.pal.ink, Align::Left);
    }

    fn quick_controls(ui: &mut Ui<'_>, bounds: RectF) {
        let pal = ui.pal;
        ui.canvas.fill_glass_panel(bounds, 28.0, pal, 1.0);
        let mut body = bounds.pad(20.0, 20.0);
        let title = body.cut_top(32.0, 18.0);
        heading(ui, title, "快捷控制");
        ui.icons.draw(ui.canvas, "sliders", title.align_box(23.0, 23.0, 1.0, 0.5), pal.icon2, 2.0);
        let grid = body.cut_top(182.0, 24.0);
        let tiles = [
            (TileState::Active, "wifi_3", "无线局域网", "已连接", Some(10)),
            (TileState::Connecting, "link_mesh", "互联", "连接中", Some(11)),
            (TileState::Off, "moon_dnd", "勿扰", "已关闭", None),
            (TileState::Disabled, "display", "投屏", "不可用", None),
        ];
        for (i, (state, icon, title, status, secondary_hit)) in tiles.into_iter().enumerate() {
            let rect = grid.grid_cell(2, 2, i % 2, i / 2, 12.0, 12.0);
            ui.quick_tile_orb(
                rect,
                QuickTileOrb {
                    state,
                    icon,
                    title,
                    status: Some(status),
                    primary_hit: Some(4 + i as u8),
                    secondary_hit,
                },
            );
        }
        for (icon, label, value, frac, hit) in
            [("sun", "亮度", "68%", 0.68, 12), ("sound", "音量", "42%", 0.42, 13)]
        {
            let rect = body.cut_top(56.0, 12.0);
            draw_origin_pill_slider(ui.canvas, ui.icons, ui.text, pal, rect, frac, icon, label, value, ui.u);
            ui.register_hit(rect, hit);
        }
        let mut auto = body.cut_top(48.0, 20.0);
        ui.toggle_switch(
            auto.cut_right(48.0, 12.0),
            ToggleSwitch { on: true, anim_t: 1.0, disabled: false, hit: Some(14) },
        );
        ui.text.draw_in_rect(ui.canvas, "自动亮度", auto, 15.0, FontWeight::SemiBold, pal.ink, Align::Left);
        let tabs = body.cut_bottom(48.0, 8.0);
        heading(ui, body, "电源模式");
        ui.segmented_tabs(
            tabs,
            SegmentedTabs { segments: &[("节能", 15), ("均衡", 16), ("性能", 17)], active_pos: 1.0 },
        );
    }

    fn connections(ui: &mut Ui<'_>, mut column: RectF) {
        let wifi = column.cut_top(362.0, 20.0);
        ui.expandable_hero_card(
            wifi,
            ExpandableHeroCard {
                icon: "wifi_3",
                title: "无线局域网",
                status: "已连接",
                expand_t: 1.0,
                header_hit: Some(20),
                switch: Some(ToggleSwitch { on: true, anim_t: 1.0, disabled: false, hit: Some(21) }),
            },
            |ui, body| {
                let mut content = body.pad_edges(0.0, 8.0, 12.0, 8.0);
                let mut connected = ListRowItem::new("Studio 5G", Some(22));
                connected.leading = Some(RowLeading::Icon("wifi_3"));
                connected.trailing = RowTrailing::Check { checked: true };
                connected.pressed = true;
                ui.list_row_item(content.cut_top(56.0, 10.0), connected);
                let section = content.cut_top(36.0, 6.0).pad(14.0, 0.0);
                ui.text.draw_in_rect(
                    ui.canvas,
                    "可用网络",
                    section,
                    13.5,
                    FontWeight::Medium,
                    ui.pal.ink3,
                    Align::Left,
                );
                let networks = [
                    ("客厅", "wifi_3"),
                    ("书房", "wifi_2"),
                    ("访客", "wifi_1"),
                    ("走廊", "wifi_2"),
                    ("花园", "wifi_1"),
                ];
                let row_h = content.h / 3.0;
                let scroll = KineticScroll::new(row_h * networks.len() as f32, content.h, ui.u);
                ui.with_clip(content, [0.0; 4], |ui| {
                    for (i, (name, icon)) in networks.into_iter().enumerate() {
                        let rect = RectF::new(
                            content.x,
                            content.y + i as f32 * row_h - scroll.offset(),
                            content.w,
                            row_h,
                        );
                        let mut row = ListRowItem::new(name, Some(23 + i as u8));
                        row.leading = Some(RowLeading::Icon(icon));
                        row.trailing = RowTrailing::Chevron { value: "" };
                        ui.list_row_item(rect, row);
                    }
                    let track = content.align_box(3.0, content.h, 1.0, 0.5);
                    if let Some(thumb) = scroll.thumb_rect(track, 24.0) {
                        ui.canvas.fill_round_rect(thumb, 1.5, ui.pal.ink2.with_alpha(0.65));
                    }
                });
            },
        );

        ui.expandable_hero_card(
            column,
            ExpandableHeroCard {
                icon: "bluetooth_connected",
                title: "蓝牙",
                status: "2",
                expand_t: 1.0,
                header_hit: Some(30),
                switch: None,
            },
            |ui, body| {
                let mut rows = body.pad_edges(0.0, 8.0, 8.0, 8.0);
                for (name, icon, battery, hit) in
                    [("耳机", "headphones", "82%", 31), ("键盘", "keyboard_pogo", "64%", 32)]
                {
                    let mut row = ListRowItem::new(name, Some(hit));
                    row.leading = Some(RowLeading::Icon(icon));
                    row.trailing = RowTrailing::Text(battery);
                    ui.list_row_item(rows.cut_top(56.0, 0.0), row);
                }
                let mut mouse = ListRowItem::new("鼠标", Some(33));
                mouse.leading = Some(RowLeading::Icon("mouse"));
                mouse.trailing = RowTrailing::PillButton { label: "连接", hit: 34 };
                ui.list_row_item(rows, mouse);
            },
        );
    }

    fn settings(ui: &mut Ui<'_>, column: RectF) {
        let mut anchor = RectF::default();
        ui.expandable_hero_card(
            column,
            ExpandableHeroCard {
                icon: "settings",
                title: "系统设置",
                status: "",
                expand_t: 1.0,
                header_hit: Some(40),
                switch: None,
            },
            |ui, body| {
                let mut rows = body.pad_edges(2.0, 8.0, 12.0, 8.0);
                let input = rows.cut_top(50.0, 18.0).pad(8.0, 0.0);
                ui.inline_text_field(
                    input,
                    InlineTextField {
                        icon: Some("search"),
                        placeholder: "搜索",
                        value: "显示",
                        cursor: "显示".len(),
                        preedit: Some("qi"),
                        focused: true,
                        hit: Some(41),
                        clear_hit: Some(42),
                    },
                );
                let mut screen = ListRowItem::new("显示器", Some(43));
                screen.leading = Some(RowLeading::Icon("display"));
                screen.subtitle = Some("2944 × 1840");
                screen.trailing = RowTrailing::Chevron { value: "" };
                ui.list_row_item(rows.cut_top(68.0, 0.0), screen);
                let mut dark = ListRowItem::new("深色模式", Some(44));
                dark.leading = Some(RowLeading::Icon("theme"));
                dark.trailing = RowTrailing::Switch {
                    on: !ui.pal.light,
                    anim_t: if ui.pal.light { 0.0 } else { 1.0 },
                    toggle_hit: Some(45),
                };
                ui.list_row_item(rows.cut_top(64.0, 0.0), dark);
                anchor = rows.cut_top(64.0, 0.0);
                let mut hz = ListRowItem::new("刷新率", Some(46));
                hz.leading = Some(RowLeading::Icon("refresh_hz"));
                hz.trailing = RowTrailing::Chevron { value: "120 Hz" };
                ui.list_row_item(anchor, hz);
                for (title, icon, hit) in
                    [("护眼模式", "eye", 47), ("屏幕旋转", "rotate", 48), ("字体", "sliders", 49)]
                {
                    let mut row = ListRowItem::new(title, Some(hit));
                    row.leading = Some(RowLeading::Icon(icon));
                    row.trailing = RowTrailing::Chevron { value: "" };
                    ui.list_row_item(rows.cut_top(64.0, 0.0), row);
                }
                let mut status = ListRowItem::new("系统更新", Some(50));
                status.leading = Some(RowLeading::Dot(ui.pal.ok));
                status.trailing = RowTrailing::Text("已更新");
                ui.list_row_item(rows, status);
            },
        );
        let options = [("自动", 51), ("120 Hz", 52), ("60 Hz", 53)].map(|(name, id)| {
            let mut row = ListRowItem::new(name, Some(id));
            row.trailing = RowTrailing::Check { checked: id == 52 };
            row
        });
        ui.popover_card(column, PopoverCard { anchor: anchor.pad(10.0, 0.0), width: 194.0, items: &options });
    }
}
