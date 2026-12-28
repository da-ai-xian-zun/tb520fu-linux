// SPDX-License-Identifier: MIT
use super::*;

use gesture::{apply_bri_drag, apply_vol_drag};

#[test]
fn nan_and_infinity_inputs_never_poison_curtain_springs_or_sliders() {
    let mut curtain = Curtain::new(Vec::new());
    let niri = NiriSnapshot::default();
    curtain.drag_open(PullWing::Right, f32::NAN, f32::NAN);
    assert!(curtain.progress.pos.is_finite());
    curtain.on_touchpad_edge_pull(PullWing::Left, f32::NAN, f32::INFINITY, false, 920.0);
    assert!(curtain.progress.pos.is_finite());
    curtain.open_with_wing(PullWing::Right);
    assert!(!curtain.on_3f_swipe_update(f32::NAN, 920.0));
    assert!(!curtain.on_topbar_scroll(100.0, f32::NEG_INFINITY, 1472.0, 920.0));
    let _ = curtain.tick(f32::NAN, &niri);
    assert!(curtain.progress.pos.is_finite());

    let mut sys = SysSnapshot {
        brightness_pct: 55,
        ..SysSnapshot::default()
    };
    apply_bri_drag(f32::NAN, RectF::new(0.0, 0.0, 200.0, 40.0), &mut sys);
    assert_eq!(sys.brightness_pct, 55);
}

#[test]
fn secondary_touch_slot_lift_does_not_clobber_active_swipe_and_close_resets_wifi() {
    let mut curtain = Curtain::new(Vec::new());
    let mut sys = SysSnapshot::default();
    let mut niri = NiriSnapshot::default();
    let mut prefs = ShellPrefs::default();
    let auto_rot = AtomicBool::new(false);
    let mut notifs = Vec::new();

    curtain.open_with_wing(PullWing::Right);
    curtain.progress.snap(1.0);
    curtain.wifi_open = true;
    curtain.wifi_spring.snap(1.0);
    curtain.last_screen_h = 920.0;

    // Primary finger (slot 0) begins bottom-handle swipe-up
    curtain.on_touch_down(0, 500.0, 900.0, &mut sys);
    curtain.on_touch_motion(0, 500.0, 450.0, &mut sys);
    assert!(curtain.progress.pos < 0.65);

    // Secondary finger (slot 1) taps and lifts -> must NOT wipe slot 0's active gesture!
    curtain.on_touch_down(1, 200.0, 200.0, &mut sys);
    curtain.on_touch_up(
        1,
        200.0,
        200.0,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert!(curtain.open, "slot 0 is still held");

    // Now primary finger (slot 0) lifts -> completes swipe-up retract and closes wifi_open!
    curtain.on_touch_up(
        0,
        500.0,
        400.0,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert!(!curtain.open);
    assert!(!curtain.wifi_open);
}
use tb520fu_ui::color::Skin;

#[test]
fn cc_hitboxes_clipped_above_embedded_osk() {
    let mut curtain = Curtain::new(Vec::new());
    curtain.open_with_wing(PullWing::Left);
    curtain.progress.snap(1.0);
    curtain.bt_open = true;
    curtain.bt_spring.snap(1.0);

    let mut canvas = Canvas::new(2944, 1840, 2.0);
    let icons = IconSet::new();
    let mut text = TextEngine::new();
    let pal = Palette::for_skin(Skin::GlassDark);
    let sys = SysSnapshot::default();
    let niri = NiriSnapshot::default();
    let prefs = ShellPrefs::default();

    let osk_inset = 360.0;
    curtain.render(
        &mut canvas,
        &icons,
        &mut text,
        &pal,
        &sys,
        &niri,
        &prefs,
        &[],
        osk_inset,
    );

    let max_allowed_y = canvas.logical_height() - 18.0 - osk_inset + 0.5;
    for (r, hit) in curtain.hits.regions() {
        assert!(
            r.y + r.h <= max_allowed_y,
            "hitbox {hit:?} extends to y={} past col_bottom_y={max_allowed_y}",
            r.y + r.h
        );
    }
}

#[test]
fn pull_down_tracks_1_to_1_and_never_stalls_at_90_percent() {
    let mut curtain = Curtain::new(Vec::new());
    let niri = NiriSnapshot::default();
    let sh = 920.0;

    // Finger dragged 90% down the screen (`828px / 920px` @ `2.0x`)
    curtain.drag_open(PullWing::Right, 828.0, sh);
    assert!((curtain.progress.pos - 0.90).abs() < 1e-4);

    // Release finger gently (`vy = 0`)
    curtain.finish_pull(PullWing::Right, 0.0, sh);
    assert!(
        curtain.is_animating(),
        "curtain must animate remaining 10% after release"
    );

    let mut redraw_frames = 0usize;
    for _ in 0..240 {
        let (rd, _unmap, _lp) = curtain.tick(1.0 / 120.0, &niri);
        if rd {
            redraw_frames += 1;
        }
        if !curtain.is_animating() {
            break;
        }
    }
    assert!(
        redraw_frames >= 10,
        "expected smooth settle frames, got {redraw_frames}"
    );
    assert!(
        (curtain.progress.pos - 1.0).abs() < 1e-6,
        "curtain must reach exact 1.0, got {}",
        curtain.progress.pos
    );
}

#[test]
fn swipe_up_from_any_non_scrolling_column_promotes_to_dismiss() {
    let mut curtain = Curtain::new(Vec::new());
    let mut canvas = Canvas::new(2944, 1840, 2.0);
    let icons = IconSet::new();
    let mut text = TextEngine::new();
    let pal = Palette::for_skin(Skin::GlassDark);
    let mut sys = SysSnapshot::default();
    let mut niri = NiriSnapshot::default();
    let mut prefs = ShellPrefs::default();
    let auto_rot = AtomicBool::new(false);
    let mut notifs = Vec::new();

    for start_x in [200.0_f32, 736.0, 1260.0] {
        curtain.open_with_wing(PullWing::Right);
        curtain.progress.snap(1.0);
        curtain.render(
            &mut canvas,
            &icons,
            &mut text,
            &pal,
            &sys,
            &niri,
            &prefs,
            &notifs,
            0.0,
        );
        assert_eq!(
            curtain.cc_scroll.max_offset(),
            0.0,
            "control center at 1472x920 (2.0x) must fit without clipping/scrolling"
        );

        curtain.on_touch_down(0, start_x, 620.0, &mut sys);
        for step in 1..=20 {
            let y = 620.0 - (step as f32) * 18.0;
            curtain.on_touch_motion(0, start_x, y, &mut sys);
        }
        assert!(
            curtain.progress.pos < 0.70,
            "upward swipe at x={start_x} must track console upward, got pos={}",
            curtain.progress.pos
        );
        curtain.on_touch_up(
            0,
            start_x,
            260.0,
            &mut sys,
            &mut niri,
            &mut prefs,
            &auto_rot,
            &mut notifs,
        );
        assert!(
            !curtain.open,
            "upward swipe at x={start_x} must close console"
        );

        // Step swipe-up tail to unmap: every single mapped frame before unmap MUST carry a non-empty blur_rect!
        for _ in 0..240 {
            let (_rd, unmap, _) = curtain.tick(1.0 / 120.0, &niri);
            if unmap {
                break;
            }
            curtain.render(
                &mut canvas,
                &icons,
                &mut text,
                &pal,
                &sys,
                &niri,
                &prefs,
                &notifs,
                0.0,
            );
            assert!(
                !canvas.blur_rects.is_empty(),
                "mapped swipe-up frame at pos={} must never drop blur_rects to empty",
                curtain.progress.pos
            );
        }
    }
}

#[test]
fn quick_toggles_include_keep_awake_and_expose_hidden_tiles_in_editor_pool() {
    let sys = SysSnapshot::default();
    let prefs = ShellPrefs::default();
    let toggles = build_quick_toggles(&sys, &prefs);
    let labels: Vec<&str> = toggles.iter().map(|t| t.2).collect();
    assert_eq!(labels.len(), 8);
    assert!(labels.contains(&"自动亮度"));
    assert!(labels.contains(&"屏幕常亮"));

    let inactive = build_inactive_toggles(&sys, &prefs);
    let pool_labels: Vec<&str> = inactive.iter().map(|t| t.2).collect();
    assert!(!pool_labels.contains(&"待机显示"));
    for real_pool_item in [
        "护眼模式",
        "阅读模式",
        "深色模式",
        "HDR 显示",
        "等比窗口",
        "静音",
        "截屏批注",
        "快速便签",
        "手写笔球",
        "角落手势",
        "剪贴板",
        "实时字幕",
        "并肩锁边",
        "锁屏",
    ] {
        assert!(
            pool_labels.contains(&real_pool_item),
            "{real_pool_item} must be available in tile editor pool"
        );
    }
}

#[test]
fn single_tile_editor_has_no_remove_badge_or_hit() {
    let mut curtain = Curtain::new(Vec::new());
    curtain.open = true;
    curtain.progress.snap(1.0);
    curtain.edit_tiles_open = true;
    let mut canvas = Canvas::new(2944, 1840, 2.0);
    let icons = IconSet::new();
    let mut text = TextEngine::new();
    let pal = Palette::for_skin(Skin::GlassDark);
    let sys = SysSnapshot::default();
    let niri = NiriSnapshot::default();
    let prefs = ShellPrefs {
        cc_tiles: vec!["auto_rotate".into()],
        ..ShellPrefs::default()
    };

    curtain.render(
        &mut canvas,
        &icons,
        &mut text,
        &pal,
        &sys,
        &niri,
        &prefs,
        &[],
        0.0,
    );

    assert!(!curtain
        .hits
        .regions()
        .any(|(_, hit)| matches!(hit, CcHit::TileEditRemove(_))));
}

#[test]
fn power_menu_and_quick_connect_drawers_behave_cleanly() {
    use crate::sys_state::{BtDevKind, BtPeripheral, WifiNetwork};
    let mut curtain = Curtain::new(Vec::new());
    let mut canvas = Canvas::new(2944, 1840, 2.0);
    let icons = IconSet::new();
    let mut text = TextEngine::new();
    let pal = Palette::for_skin(Skin::GlassDark);
    let mut sys = SysSnapshot {
        wifi_on: true,
        wifi_ssid: "Home5G".into(),
        wifi_list: vec![
            WifiNetwork {
                ssid: "Home5G".into(),
                signal: 90,
                active: true,
                secured: true,
                saved: true,
            },
            WifiNetwork {
                ssid: "GuestWiFi".into(),
                signal: 74,
                active: false,
                secured: true,
                saved: false,
            },
        ],
        bt_on: true,
        pen_docked: true,
        pen_charging: true,
        pen_pct: 100,
        bt_peripherals: vec![BtPeripheral {
            name: "Lenovo Tab Pen Pro".into(),
            mac: "02:00:00:00:4B:9F".into(),
            kind: BtDevKind::Stylus,
            battery_pct: Some(100),
            official_pen: true,
            connected: false,
            paired: true,
            charging: false,
        }],
        ..SysSnapshot::default()
    };
    let mut niri = NiriSnapshot::default();
    let mut prefs = ShellPrefs::default();
    let auto_rot = AtomicBool::new(false);
    let mut notifs = Vec::new();

    // 1. Real paired BlueZ stylus must NOT be shadowed by unclickable QI:PEN
    let bt_items = build_bt_drawer_items(&sys);
    assert_eq!(bt_items.len(), 1);
    assert_eq!(bt_items[0].mac, "02:00:00:00:4B:9F");

    // 2. Single Power button expands Reboot + Shutdown
    curtain.open_with_wing(PullWing::Right);
    curtain.progress.snap(1.0);
    curtain.render(
        &mut canvas,
        &icons,
        &mut text,
        &pal,
        &sys,
        &niri,
        &prefs,
        &notifs,
        0.0,
    );
    let pwr_rect = curtain
        .hits
        .regions()
        .find(|(_, h)| matches!(h, CcHit::HeaderPowerToggle))
        .map(|(r, _)| *r)
        .expect("HeaderPowerToggle must be rendered");
    let (px, py) = pwr_rect.center();
    curtain.on_touch_down(0, px, py, &mut sys);
    curtain.on_touch_up(
        0,
        px,
        py,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert!(curtain.power_open);
    curtain.power_spring.snap(1.0);
    curtain.render(
        &mut canvas,
        &icons,
        &mut text,
        &pal,
        &sys,
        &niri,
        &prefs,
        &notifs,
        0.0,
    );
    assert!(curtain
        .hits
        .regions()
        .any(|(_, h)| matches!(h, CcHit::PowerReboot)));
    assert!(curtain
        .hits
        .regions()
        .any(|(_, h)| matches!(h, CcHit::PowerRebootAndroid)));
    assert!(curtain
        .hits
        .regions()
        .any(|(_, h)| matches!(h, CcHit::PowerShutdown)));

    // 3. Tapping an unsaved secured Wi-Fi network opens inline WPA password input + OSK
    curtain.wifi_open = true;
    curtain.wifi_spring.snap(1.0);
    curtain.render(
        &mut canvas,
        &icons,
        &mut text,
        &pal,
        &sys,
        &niri,
        &prefs,
        &notifs,
        0.0,
    );
    let guest_rect = curtain
        .hits
        .regions()
        .find(|(_, h)| matches!(h, CcHit::WifiSelect { ssid, .. } if ssid.as_str() == "GuestWiFi"))
        .map(|(r, _)| *r)
        .expect("GuestWiFi row must be clickable");
    let (gx, gy) = guest_rect.center();
    curtain.on_touch_down(0, gx, gy, &mut sys);
    let eff = curtain.on_touch_up(
        0,
        gx,
        gy,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert_eq!(eff, CurtainEffect::OpenOskForWifiPassword);
    assert_eq!(curtain.wifi_pw_ssid.as_deref(), Some("GuestWiFi"));
}

#[test]
fn tap_blank_space_in_any_column_closes_curtain_without_misfiring_on_cards() {
    let mut curtain = Curtain::new(Vec::new());
    let mut canvas = Canvas::new(2944, 1840, 2.0);
    let icons = IconSet::new();
    let mut text = TextEngine::new();
    let pal = Palette::for_skin(Skin::GlassDark);
    let mut sys = SysSnapshot::default();
    let mut niri = NiriSnapshot::default();
    let mut prefs = ShellPrefs::default();
    let mut notifs = Vec::new();
    let auto_rot = AtomicBool::new(true);

    let render_open = |c: &mut Curtain,
                       cv: &mut Canvas,
                       tx: &mut TextEngine,
                       s: &SysSnapshot,
                       n: &NiriSnapshot,
                       p: &ShellPrefs,
                       nf: &[NotifItem]| {
        c.open = true;
        c.progress.snap(1.0);
        cv.clear(Rgba::TRANSPARENT);
        c.render(cv, &icons, tx, &pal, s, n, p, nf, 0.0);
    };

    // 1. Tap blank area inside empty Notification column -> closes curtain
    render_open(
        &mut curtain,
        &mut canvas,
        &mut text,
        &sys,
        &niri,
        &prefs,
        &notifs,
    );
    let (nx, ny) = (
        curtain.notif_panel_rect.x + curtain.notif_panel_rect.w * 0.5,
        curtain.notif_panel_rect.y + curtain.notif_panel_rect.h - 40.0,
    );
    curtain.on_touch_down(0, nx, ny, &mut sys);
    curtain.on_touch_up(
        0,
        nx,
        ny,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert!(
        !curtain.open,
        "tapping blank notification column must retract curtain"
    );

    // 2. Tap blank area below empty App Menu column -> closes curtain
    render_open(
        &mut curtain,
        &mut canvas,
        &mut text,
        &sys,
        &niri,
        &prefs,
        &notifs,
    );
    let (ax, ay) = (
        curtain.app_panel_rect.x + curtain.app_panel_rect.w * 0.5,
        curtain.app_panel_rect.y + curtain.app_panel_rect.h - 60.0,
    );
    curtain.on_touch_down(0, ax, ay, &mut sys);
    curtain.on_touch_up(
        0,
        ax,
        ay,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert!(
        !curtain.open,
        "tapping blank app menu column must retract curtain"
    );

    // 3. Tap blank area inside Control Center column (clock header blank & below tiles) -> closes curtain
    render_open(
        &mut curtain,
        &mut canvas,
        &mut text,
        &sys,
        &niri,
        &prefs,
        &notifs,
    );
    let (cx, cy) = (
        curtain.cc_panel_rect.x + 40.0,
        curtain.cc_panel_rect.y + 20.0,
    );
    curtain.on_touch_down(0, cx, cy, &mut sys);
    curtain.on_touch_up(
        0,
        cx,
        cy,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert!(
        !curtain.open,
        "tapping blank control center header must retract curtain"
    );

    render_open(
        &mut curtain,
        &mut canvas,
        &mut text,
        &sys,
        &niri,
        &prefs,
        &notifs,
    );
    let (bx, by) = (
        curtain.cc_panel_rect.x + curtain.cc_panel_rect.w * 0.5,
        curtain.cc_panel_rect.y + curtain.cc_panel_rect.h + 30.0,
    );
    curtain.on_touch_down(0, bx, by, &mut sys);
    curtain.on_touch_up(
        0,
        bx,
        by,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert!(
        !curtain.open,
        "tapping below control center panel must retract curtain"
    );

    // 4. Tap on Media Card body (non-button left side) -> stays open
    render_open(
        &mut curtain,
        &mut canvas,
        &mut text,
        &sys,
        &niri,
        &prefs,
        &notifs,
    );
    let (mx, my) = (
        curtain.media_card_rect.x + 28.0,
        curtain.media_card_rect.y + curtain.media_card_rect.h * 0.5,
    );
    curtain.on_touch_down(0, mx, my, &mut sys);
    curtain.on_touch_up(
        0,
        mx,
        my,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert!(
        curtain.open,
        "tapping media card body must not dismiss curtain"
    );

    // 5. Tap blank area inside Control Center while editing tiles -> stays open
    curtain.edit_tiles_open = true;
    render_open(
        &mut curtain,
        &mut canvas,
        &mut text,
        &sys,
        &niri,
        &prefs,
        &notifs,
    );
    curtain.on_touch_down(0, cx, cy, &mut sys);
    curtain.on_touch_up(
        0,
        cx,
        cy,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert!(
        curtain.open,
        "tapping blank area during tile edit mode must not dismiss curtain"
    );
}

#[test]
fn g30_quick_toggle_id_roundtrip_and_meta_reflection() {
    for q in QuickToggleId::ALL {
        assert_eq!(QuickToggleId::from_id(q.as_id()), Some(q));
    }
    assert_eq!(
        QuickToggleId::from_id("  high_refresh "),
        Some(QuickToggleId::HighRefresh)
    );
    assert_eq!(QuickToggleId::from_id("nonexistent_tile"), None);

    let sys = SysSnapshot {
        charge_limit: 90,
        screen_recording: true,
        ..SysSnapshot::default()
    };
    let prefs = ShellPrefs {
        skin: Skin::GlassLight,
        ..ShellPrefs::default()
    };
    assert!(QuickToggleId::BypassPower.meta(&sys, &prefs).2);
    assert!(QuickToggleId::ScreenRecord.meta(&sys, &prefs).2);
    assert!(!QuickToggleId::DarkMode.meta(&sys, &prefs).2);
}

#[test]
fn g30_tile_edit_select_swap_add_remove_and_floor_guard() {
    let mut curtain = Curtain::new(Vec::new());
    let mut sys = SysSnapshot::default();
    let mut niri = NiriSnapshot::default();
    let mut prefs = ShellPrefs::default();
    let auto_rot = AtomicBool::new(false);
    let mut notifs = Vec::new();

    prefs.cc_tiles = vec!["wifi".into()];
    // normalize_cc_tiles yields valid QuickToggleIds; set explicit two-tile list
    prefs.cc_tiles = vec!["auto_rotate".into(), "dnd".into()];
    curtain.hits.clear();
    for (rect, id) in [
        (
            RectF::new(0.0, 0.0, 40.0, 40.0),
            CcHit::TileEditSelectOrSwap(0),
        ),
        (
            RectF::new(50.0, 0.0, 40.0, 40.0),
            CcHit::TileEditSelectOrSwap(1),
        ),
        (
            RectF::new(100.0, 0.0, 40.0, 40.0),
            CcHit::TileEditAdd(QuickToggleId::Torch),
        ),
        (
            RectF::new(150.0, 0.0, 40.0, 40.0),
            CcHit::TileEditRemove(QuickToggleId::AutoRotate),
        ),
    ] {
        curtain.hits.push(rect, id);
    }
    curtain.dispatch_hit(
        10.0,
        10.0,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert_eq!(curtain.edit_selected_idx, Some(0));
    curtain.dispatch_hit(
        60.0,
        10.0,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert_eq!(curtain.edit_selected_idx, None);
    assert_eq!(
        prefs.cc_tiles,
        vec!["dnd".to_string(), "auto_rotate".to_string()]
    );

    curtain.dispatch_hit(
        110.0,
        10.0,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert!(prefs.cc_tiles.contains(&"torch".to_string()));

    // Removing down to 1 tile is allowed, but removing the last remaining tile is blocked
    prefs.cc_tiles = vec!["auto_rotate".into()];
    curtain.dispatch_hit(
        160.0,
        10.0,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert_eq!(prefs.cc_tiles.len(), 1);
}

#[test]
fn g30_wifi_and_bt_drawers_mutually_close_each_other() {
    let mut curtain = Curtain::new(Vec::new());
    let mut sys = SysSnapshot {
        wifi_on: false,
        bt_on: false,
        ..SysSnapshot::default()
    };
    let mut niri = NiriSnapshot::default();
    let mut prefs = ShellPrefs::default();
    let auto_rot = AtomicBool::new(false);
    let mut notifs = Vec::new();

    curtain.hits.clear();
    for (rect, id) in [
        (RectF::new(0.0, 0.0, 40.0, 40.0), CcHit::WifiExpand),
        (RectF::new(50.0, 0.0, 40.0, 40.0), CcHit::BtExpand),
    ] {
        curtain.hits.push(rect, id);
    }
    curtain.dispatch_hit(
        10.0,
        10.0,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert!(curtain.wifi_open && !curtain.bt_open);
    curtain.wifi_pw_ssid = Some("CorpNet".into());
    curtain.wifi_pw_buf = "secret".into();

    let eff = curtain.dispatch_hit(
        60.0,
        10.0,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert_eq!(eff, CurtainEffect::HideInlineOsk);
    assert!(curtain.bt_open && !curtain.wifi_open);
    assert!(curtain.wifi_pw_ssid.is_none() && curtain.wifi_pw_buf.is_empty());
}

#[test]
fn g30_submit_wifi_password_rejects_missing_ssid_or_blank_secret() {
    let mut curtain = Curtain::new(Vec::new());
    assert!(!curtain.submit_wifi_password());

    curtain.wifi_pw_ssid = Some("HomeWiFi".into());
    curtain.wifi_pw_buf = "   ".into();
    assert!(!curtain.submit_wifi_password());
    assert!(curtain.wifi_pw_ssid.is_none());
    assert!(curtain.wifi_pw_buf.is_empty());
}

#[test]
fn g30_power_reboot_android_arms_confirmation_on_first_tap() {
    let mut curtain = Curtain::new(Vec::new());
    curtain.open_with_wing(PullWing::Right);
    let mut sys = SysSnapshot::default();
    let mut niri = NiriSnapshot::default();
    let mut prefs = ShellPrefs::default();
    let auto_rot = AtomicBool::new(false);
    let mut notifs = Vec::new();

    curtain.hits.clear();
    for (rect, id) in [(RectF::new(0.0, 0.0, 50.0, 50.0), CcHit::PowerRebootAndroid)] {
        curtain.hits.push(rect, id);
    }
    curtain.dispatch_hit(
        10.0,
        10.0,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert!(curtain.open);
    assert!(curtain.android_confirm_until.is_some());
}

#[test]
fn g30_touchpad_edge_pull_and_3f_swipe_state_transitions() {
    let mut curtain = Curtain::new(Vec::new());
    curtain.on_touchpad_edge_pull(PullWing::Left, 0.45, 100.0, false, 920.0);
    assert!(curtain.open && curtain.touchpad_edge_pull_active);
    assert_eq!(curtain.wing, PullWing::Left);
    assert!((curtain.progress.pos - 0.45).abs() < 1e-4);

    curtain.on_touchpad_edge_pull(PullWing::Left, 0.45, 500.0, true, 920.0);
    assert!(!curtain.touchpad_edge_pull_active && curtain.open);

    curtain.progress.snap(1.0);
    curtain.on_3f_swipe_begin();
    assert!(curtain.swipe_3f_active);
    assert!(curtain.on_3f_swipe_update(-350.0, 920.0));
    assert!(curtain.progress.pos < 0.5);
    assert!(curtain.on_3f_swipe_end(920.0));
    assert!(!curtain.swipe_3f_active);
}

#[test]
fn g30_topbar_scroll_pull_selects_wing_and_stops_cleanly() {
    let mut curtain = Curtain::new(Vec::new());
    // Upward or tiny scroll while closed is ignored
    assert!(!curtain.on_topbar_scroll(200.0, 2.0, 1472.0, 920.0));
    assert!(!curtain.on_scroll_stop(920.0));

    // Downward scroll (`dy < -0.4`) on left half opens Left wing
    assert!(curtain.on_topbar_scroll(300.0, -24.0, 1472.0, 920.0));
    assert!(curtain.scroll_pull_active);
    assert_eq!(curtain.wing, PullWing::Left);
    assert!(curtain.on_scroll_stop(920.0));
    assert!(!curtain.scroll_pull_active);
}

#[test]
fn g30_touch_cancel_settles_scrim_swipe_by_threshold() {
    let mut curtain = Curtain::new(Vec::new());
    let mut sys = SysSnapshot::default();
    curtain.open_with_wing(PullWing::Right);
    curtain.last_screen_h = 920.0;
    curtain.progress.snap(0.40);
    curtain.on_touch_down(0, 500.0, 900.0, &mut sys);
    curtain.on_touch_cancel();
    assert!(!curtain.open);

    curtain.open_with_wing(PullWing::Right);
    curtain.progress.snap(0.80);
    curtain.on_touch_down(0, 500.0, 900.0, &mut sys);
    curtain.on_touch_cancel();
    assert!(curtain.open);
    assert!((curtain.progress.target - 1.0).abs() < 1e-5);
}

#[test]
fn g30_slider_helpers_clamp_extremes_and_keep_min_brightness() {
    // Ensure async bus channel is populated so slider updates stay purely in-memory
    let _ = crate::sys_state::send_async_bus_cmd(crate::sys_state::AsyncBusCmd::FlushSliders);
    let rect = RectF::new(100.0, 200.0, 200.0, 44.0);
    let sys = SysSnapshot::default();

    // Brightness slider never drops below 2% and dispatches directly into BackendStore
    apply_bri_drag(0.0, rect, &sys);
    assert_eq!(
        crate::sys_state::BackendStore::global()
            .snapshot()
            .brightness_pct,
        2
    );
    apply_bri_drag(500.0, rect, &sys);
    assert_eq!(
        crate::sys_state::BackendStore::global()
            .snapshot()
            .brightness_pct,
        100
    );

    // Volume slider mutes at 0% and unmutes above 0%
    apply_vol_drag(50.0, rect, &sys);
    let snap0 = crate::sys_state::BackendStore::global().snapshot();
    assert_eq!(snap0.volume_pct, 0);
    assert!(snap0.muted);
    apply_vol_drag(200.0, rect, &sys);
    let snap50 = crate::sys_state::BackendStore::global().snapshot();
    assert_eq!(snap50.volume_pct, 50);
    assert!(!snap50.muted);
}

#[test]
fn g30_notif_horizontal_swipe_dismisses_single_item_and_clear_all_drains() {
    let mut curtain = Curtain::new(Vec::new());
    curtain.open_with_wing(PullWing::Left);
    curtain.notif_panel_rect = RectF::new(20.0, 60.0, 400.0, 700.0);
    curtain.hits.clear();
    for (rect, id) in [
        (
            RectF::new(30.0, 120.0, 380.0, 80.0),
            CcHit::DismissNotif(101),
        ),
        (RectF::new(320.0, 70.0, 80.0, 32.0), CcHit::ClearAllNotifs),
    ] {
        curtain.hits.push(rect, id);
    }
    let mut sys = SysSnapshot::default();
    let mut niri = NiriSnapshot::default();
    let mut prefs = ShellPrefs::default();
    let auto_rot = AtomicBool::new(false);
    let mut notifs = vec![
        NotifItem {
            id: 101,
            app_name: "Mail".into(),
            summary: "S1".into(),
            body: "B1".into(),
            time_hm: "10:00".into(),
            created_at: Instant::now(),
            has_default_action: false,
        },
        NotifItem {
            id: 102,
            app_name: "Chat".into(),
            summary: "S2".into(),
            body: "B2".into(),
            time_hm: "10:01".into(),
            created_at: Instant::now(),
            has_default_action: false,
        },
    ];

    // A slight downward press followed by a horizontal swipe dismisses only 101.
    curtain.on_touch_down(0, 80.0, 150.0, &mut sys);
    curtain.on_touch_motion(0, 80.0, 160.0, &sys);
    curtain.on_touch_motion(0, 190.0, 160.0, &sys);
    curtain.on_touch_up(
        0,
        190.0,
        155.0,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert_eq!(notifs.len(), 1);
    assert_eq!(notifs[0].id, 102);

    // Tap ClearAllNotifs empties remaining items
    curtain.on_touch_down(0, 350.0, 85.0, &mut sys);
    curtain.on_touch_up(
        0,
        350.0,
        85.0,
        &mut sys,
        &mut niri,
        &mut prefs,
        &auto_rot,
        &mut notifs,
    );
    assert!(notifs.is_empty());
}

#[test]
fn g30_notif_app_style_and_long_press_settings_pages() {
    assert_eq!(notif_app_style("Telegram Desktop").2, "chat");
    assert_eq!(notif_app_style("日程提醒").2, "cal");
    assert_eq!(notif_app_style("Thunderbird Mail").2, "mail");
    assert_eq!(notif_app_style("手写笔守护").2, "stylus");
    assert_eq!(notif_app_style("BlueZ").2, "bluetooth");
    assert_eq!(notif_app_style("OtherApp").2, "bell");

    let mut curtain = Curtain::new(Vec::new());
    curtain.hits.clear();
    for (rect, id) in [
        (RectF::new(0.0, 0.0, 30.0, 30.0), CcHit::WifiToggle),
        (
            RectF::new(40.0, 0.0, 30.0, 30.0),
            CcHit::QuickToggle(QuickToggleId::NightLight),
        ),
        (
            RectF::new(80.0, 0.0, 30.0, 30.0),
            CcHit::QuickToggle(QuickToggleId::BypassPower),
        ),
        (
            RectF::new(120.0, 0.0, 30.0, 30.0),
            CcHit::QuickToggle(QuickToggleId::LockScreen),
        ),
    ] {
        curtain.hits.push(rect, id);
    }
    assert_eq!(
        curtain.resolve_long_press_settings_page(10.0, 10.0),
        Some("wifi")
    );
    assert_eq!(
        curtain.resolve_long_press_settings_page(50.0, 10.0),
        Some("display")
    );
    assert_eq!(
        curtain.resolve_long_press_settings_page(90.0, 10.0),
        Some("power")
    );
    assert_eq!(curtain.resolve_long_press_settings_page(130.0, 10.0), None);
}

#[test]
fn g30_bt_drawer_synthesizes_qi_pen_when_unpaired_and_sorts_connected() {
    use crate::sys_state::{BtDevKind, BtPeripheral};
    let sys = SysSnapshot {
        bt_on: true,
        pen_docked: true,
        pen_charging: false,
        pen_pct: 87,
        bt_peripherals: vec![
            BtPeripheral {
                name: "Paired Speaker".into(),
                mac: "11:22".into(),
                kind: BtDevKind::Audio,
                battery_pct: None,
                official_pen: false,
                paired: true,
                connected: false,
                charging: false,
            },
            BtPeripheral {
                name: "Active Mouse".into(),
                mac: "33:44".into(),
                kind: BtDevKind::Mouse,
                battery_pct: Some(50),
                official_pen: false,
                paired: true,
                connected: true,
                charging: false,
            },
        ],
        ..SysSnapshot::default()
    };
    let items = build_bt_drawer_items(&sys);
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].name, "Active Mouse");
    assert_eq!(items[1].name, "Paired Speaker");
    assert_eq!(items[2].mac, "QI:PEN");
    assert_eq!(items[2].battery_pct, Some(87));
}

#[test]
fn g40b_ext_display_quick_toggle_meta_subtitle_and_dispatch() {
    assert_eq!(QuickToggleId::ALL.len(), 24);
    assert_eq!(
        QuickToggleId::from_id("ext_display"),
        Some(QuickToggleId::ExtDisplay)
    );
    assert_eq!(QuickToggleId::ExtDisplay.as_id(), "ext_display");

    let sys = SysSnapshot::default();
    let prefs = ShellPrefs::default();
    let (ic, lbl, _active) = QuickToggleId::ExtDisplay.meta(&sys, &prefs);
    assert_eq!(ic, "monitor_dp");
    assert_eq!(lbl, "有线副屏");

    let ext_off = crate::sys_state::ExtDisplayTileState::default();
    assert_eq!(
        QuickToggleId::ExtDisplay.subtitle(&ext_off).as_deref(),
        Some("扩展屏")
    );
    let ext_on = crate::sys_state::ExtDisplayTileState {
        active: true,
        role: "viewer".into(),
        peer_name: "Yoga-PC".into(),
        pending: false,
        gen: 1,
    };
    assert_eq!(
        QuickToggleId::ExtDisplay.subtitle(&ext_on).as_deref(),
        Some("Yoga-PC")
    );

    let mut curtain = Curtain::new(Vec::new());
    curtain.hits.clear();
    for (rect, id) in [(
        RectF::new(10.0, 10.0, 60.0, 60.0),
        CcHit::QuickToggle(QuickToggleId::ExtDisplay),
    )] {
        curtain.hits.push(rect, id);
    }
    assert_eq!(
        curtain.resolve_long_press_settings_page(30.0, 30.0),
        Some("link")
    );

    let mut sys_mut = SysSnapshot::default();
    let mut niri = NiriSnapshot::default();
    let mut prefs_mut = ShellPrefs::default();
    let auto_rot = AtomicBool::new(false);
    let mut notifs = Vec::new();
    let eff = curtain.dispatch_hit(
        30.0,
        30.0,
        &mut sys_mut,
        &mut niri,
        &mut prefs_mut,
        &auto_rot,
        &mut notifs,
    );
    let expected = !crate::sys_state::ext_display_state().active;
    assert_eq!(eff, CurtainEffect::ToggleExtDisplay { enabled: expected });
}

fn opened() -> Curtain {
    let mut view = Curtain::new(Vec::new());
    view.open = true;
    view.progress.snap(1.0);
    view.wing = PullWing::Right;
    view.last_screen_h = 920.0;
    view.cc_panel_rect = RectF::new(0.0, 0.0, 360.0, 640.0);
    view
}

fn draw(view: &mut Curtain, sys: &SysSnapshot, portrait: bool, inset: f32) {
    let (w, h) = if portrait { (1840, 2944) } else { (2944, 1840) };
    view.render(
        &mut Canvas::new(w, h, 2.0),
        &IconSet::new(),
        &mut TextEngine::new(),
        &Palette::for_skin(Skin::GlassDark),
        sys,
        &NiriSnapshot::default(),
        &ShellPrefs::default(),
        &[],
        inset,
    );
}

fn release(view: &mut Curtain, sys: &SysSnapshot, x: f32, y: f32) -> CurtainEffect {
    view.on_touch_up(
        0,
        x,
        y,
        sys,
        &mut NiriSnapshot::default(),
        &mut ShellPrefs::default(),
        &AtomicBool::new(false),
        &mut Vec::new(),
    )
}

fn wifi_snapshot() -> SysSnapshot {
    SysSnapshot {
        wifi_on: true,
        wifi_link: WifiLinkState::Disconnected,
        wifi_list: (0..12)
            .map(|i| crate::sys_state::WifiNetwork {
                ssid: format!("AP-{i}"),
                signal: 50,
                active: false,
                secured: true,
                saved: false,
            })
            .collect(),
        ..Default::default()
    }
}

#[test]
fn drawer_wheel_hands_off_to_parent_then_sheet() {
    let mut view = opened();
    view.wifi_open = true;
    view.wifi_drawer_rect = view.cc_panel_rect;
    view.wifi_scroll.set_lengths(300.0, 100.0);
    view.cc_scroll.set_lengths(800.0, 640.0);
    assert!(view.on_scroll(120.0, 150.0, 200.0));
    assert_eq!(view.wifi_scroll.offset(), 200.0);
    assert_eq!(view.cc_scroll.offset(), 0.0);
    assert!(view.on_scroll(120.0, 150.0, 200.0));
    assert_eq!(view.cc_scroll.offset(), 160.0);
    assert!(!view.scroll_pull_active);
    assert!(view.on_scroll(120.0, 150.0, 30.0));
    assert!(view.scroll_pull_active && view.progress.pos < 1.0);
}

#[test]
fn bluetooth_swipe_at_end_transfers_to_controls_before_dismiss() {
    let sys = SysSnapshot::default();
    let mut view = opened();
    view.bt_open = true;
    view.bt_drawer_rect = view.cc_panel_rect;
    view.bt_scroll.set_lengths(250.0, 100.0);
    view.bt_scroll.on_wheel(150.0);
    view.cc_scroll.set_lengths(800.0, 640.0);
    view.on_touch_down(0, 100.0, 200.0, &sys);
    view.on_touch_motion(0, 100.0, 140.0, &sys);
    assert!(view.cc_scroll.is_dragging());
    assert_eq!(view.bt_scroll.offset(), 150.0);
    assert_eq!(view.progress.pos, 1.0);
    view.on_touch_cancel();
    assert!(!view.cc_scroll.is_dragging() && !view.is_animating());
}

#[test]
fn tick_advances_all_flings_and_stops_requesting_frames() {
    let mut view = opened();
    let niri = NiriSnapshot::default();
    for scroll in [
        &mut view.wifi_scroll,
        &mut view.bt_scroll,
        &mut view.cc_scroll,
        &mut view.notif_scroll,
    ] {
        scroll.set_lengths(800.0, 200.0);
        scroll.on_touch_down(180.0, 0);
        scroll.on_touch_move(100.0, 30);
        assert!(scroll.on_touch_up(35));
    }
    assert!(view.is_animating());
    assert!(view.tick(1.0 / 120.0, &niri).0);
    for scroll in [
        &view.wifi_scroll,
        &view.bt_scroll,
        &view.cc_scroll,
        &view.notif_scroll,
    ] {
        assert!(scroll.offset() > 72.0);
    }
    for _ in 0..480 {
        view.tick(1.0 / 120.0, &niri);
    }
    assert!(!view.is_animating());
    assert!(!view.tick(1.0 / 120.0, &niri).0);
}

#[test]
fn stopping_a_moving_list_never_activates_slider_or_tile() {
    let mut view = opened();
    let sys = SysSnapshot::default();
    view.cc_scroll.set_lengths(1000.0, 640.0);
    view.cc_scroll.on_touch_down(200.0, 0);
    view.cc_scroll.on_touch_move(130.0, 30);
    view.cc_scroll.on_touch_up(34);
    view.vol_rect = view.cc_panel_rect;
    view.hits.push(view.cc_panel_rect, CcHit::HeaderPowerToggle);
    view.on_touch_down(0, 110.0, 125.0, &sys);
    assert!(matches!(view.gesture, ActiveGesture::List { .. }));
    release(&mut view, &sys, 110.0, 125.0);
    assert!(!view.power_open && !view.is_animating());
}

#[test]
fn out_of_bounds_cancel_and_close_leave_no_hidden_motion() {
    let mut view = opened();
    let sys = SysSnapshot::default();
    view.cc_scroll.set_lengths(950.0, 640.0);
    view.on_touch_down(0, 80.0, 90.0, &sys);
    view.on_touch_motion(0, 80.0, 180.0, &sys);
    assert!(view.cc_scroll.offset() < 0.0);
    view.on_touch_cancel();
    assert_eq!(view.cc_scroll.offset(), 0.0);
    view.on_touch_down(0, 80.0, 90.0, &sys);
    view.on_touch_motion(0, 80.0, 180.0, &sys);
    release(&mut view, &sys, 80.0, 180.0);
    assert!(view.scrolling());
    view.close();
    assert!(!view.scrolling());
}

#[test]
fn touch_cancel_clears_scroll_pull_before_timeout_settles_sheet() {
    let mut view = opened();
    view.progress.snap(0.40);

    assert!(view.on_scroll(120.0, 150.0, 100.0));
    assert!(view.scroll_pull_active);
    assert!(view.scroll_pull_last_at.is_some());
    assert!(view.progress.pos < 0.40);

    view.on_touch_cancel();

    assert!(!view.scroll_pull_active);
    assert_eq!(view.scroll_pull_last_at, None);
    assert_eq!(view.scroll_pull_vy, 0.0);
    assert!(!view.open);

    // A later idle tick must not resurrect the cancelled axis pull.
    for _ in 0..40 {
        view.tick(1.0 / 120.0, &NiriSnapshot::default());
    }
    assert!(!view.scroll_pull_active);

    view.open = true;
    view.progress.snap(0.40);
    view.on_3f_swipe_begin();
    assert!(view.swipe_3f_active);
    view.on_touch_cancel();
    assert!(!view.swipe_3f_active && !view.open);
}

#[test]
fn wifi_selection_survives_reordering_without_retargeting_the_tap() {
    let mut view = opened();
    let mut sys = wifi_snapshot();
    view.wifi_open = true;
    view.wifi_spring.snap(1.0);
    draw(&mut view, &sys, false, 0.0);
    let (x, y) = view
        .hits
        .regions()
        .find(|(_, hit)| matches!(hit, CcHit::WifiSelect { .. }))
        .unwrap()
        .0
        .center();
    view.on_touch_down(0, x, y, &sys);
    sys.wifi_list.swap(0, 1);
    draw(&mut view, &sys, false, 0.0);
    assert_eq!(release(&mut view, &sys, x, y), CurtainEffect::None);
    assert!(view.wifi_pw_ssid.is_none());
}

#[test]
fn password_last_row_reveals_caret_above_keyboard_and_clips_hits() {
    let mut view = opened();
    let sys = wifi_snapshot();
    view.wifi_open = true;
    view.wifi_spring.snap(1.0);
    view.wifi_pw_ssid = Some("AP-11".into());
    view.reveal_password = true;
    view.wifi_pw_buf = "x".repeat(100);
    draw(&mut view, &sys, false, 500.0);
    let (cx, cy, _, h) = view.wifi_pw_caret_rect.unwrap();
    assert!(cy + h <= 402);
    assert_eq!(
        view.hits.hit_test(cx as f32, cy as f32),
        Some(CcHit::WifiPasswordInput)
    );
    let mut actions = 0;
    for (r, h) in view.hits.regions() {
        if matches!(
            h,
            CcHit::WifiSelect { .. } | CcHit::WifiSubmitPassword | CcHit::WifiClear
        ) {
            assert!(r.y >= view.wifi_drawer_rect.y && r.y + r.h <= 402.01);
            actions += 1;
        }
    }
    assert!(actions >= 3 && actions < 12);
    let (x, y) = view
        .hits
        .regions()
        .find(|(_, h)| **h == CcHit::WifiClear)
        .unwrap()
        .0
        .center();
    view.on_touch_down(0, x, y, &sys);
    release(&mut view, &sys, x, y);
    assert!(view.wifi_pw_buf.is_empty());
    assert!(view.wifi_pw_ssid.is_some());
}

#[test]
fn portrait_tab_switch_discards_control_actions() {
    let mut view = opened();
    let sys = SysSnapshot::default();
    draw(&mut view, &sys, true, 0.0);
    let (x, y) = view
        .hits
        .regions()
        .find(|(_, h)| **h == CcHit::PortraitTab(PortraitTab::Apps))
        .unwrap()
        .0
        .center();
    view.on_touch_down(0, x, y, &sys);
    release(&mut view, &sys, x, y);
    draw(&mut view, &sys, true, 0.0);
    assert_eq!(view.portrait_tab, PortraitTab::Apps);
    assert_eq!(view.hits.len(), 2);
    assert_eq!(view.vol_rect.h, 0.0);
}

#[test]
fn android_confirmation_blocks_underlying_controls_and_wheel() {
    let mut view = opened();
    let sys = SysSnapshot::default();
    view.power_open = true;
    view.power_spring.snap(1.0);
    view.android_confirm_until = Some(Instant::now() + std::time::Duration::from_secs(3));
    draw(&mut view, &sys, false, 0.0);
    assert!(view
        .hits
        .regions()
        .any(|(_, h)| *h == CcHit::ConfirmAndroid));
    let (x, y) = view.vol_rect.center();
    assert_eq!(view.hits.hit_test(x, y), None);
    assert!(!view.on_scroll(x, y, 15.0));
    view.on_touch_down(0, x, y, &sys);
    assert!(matches!(view.gesture, ActiveGesture::Modal { .. }));
    release(&mut view, &sys, x, y);
    assert!(view.android_confirm_until.is_none() && view.open);
}

#[test]
fn narrow_landscape_keeps_columns_disjoint_and_fully_covered_sheet_drops_hits() {
    let mut view = opened();
    let sys = wifi_snapshot();
    let mut canvas = Canvas::new(2048, 1440, 2.0);
    let mut text = TextEngine::new();
    let icons = IconSet::new();
    for inset in [0.0, 690.0] {
        view.render(
            &mut canvas,
            &icons,
            &mut text,
            &Palette::for_skin(Skin::GlassLight),
            &sys,
            &NiriSnapshot::default(),
            &ShellPrefs::default(),
            &[],
            inset,
        );
        if inset == 0.0 {
            assert!(view.cc_panel_rect.w > 0.0 && view.notif_panel_rect.w > 0.0);
            assert!(view
                .cc_panel_rect
                .intersect(view.notif_panel_rect)
                .is_none());
            assert_eq!(view.app_panel_rect.w, 0.0);
        } else {
            assert!(view.hits.is_empty());
            assert_eq!(view.vol_rect.h, 0.0);
            assert_eq!(view.cc_panel_rect.h, 0.0);
        }
    }
}

#[test]
fn clipped_drawer_does_not_request_additional_compositor_blur() {
    let mut view = opened();
    view.wifi_open = true;
    let mut canvas = Canvas::new(2944, 1840, 2.0);
    let mut text = TextEngine::new();
    let icons = IconSet::new();
    for phase in [0.4, 1.0] {
        view.wifi_spring.snap(phase);
        view.render(
            &mut canvas,
            &icons,
            &mut text,
            &Palette::for_skin(Skin::GlassDark),
            &wifi_snapshot(),
            &NiriSnapshot::default(),
            &ShellPrefs::default(),
            &[],
            0.0,
        );
        assert_eq!(canvas.blur_rects.len(), 1);
        assert_eq!(
            view.hits
                .regions()
                .any(|(_, hit)| matches!(hit, CcHit::WifiSelect { .. })),
            phase > 0.75
        );
    }
}

#[test]
fn touch_slop_at_lower_edge_prevents_a_tap_before_sheet_promotion() {
    let mut view = opened();
    let sys = SysSnapshot::default();
    view.hits.push(view.cc_panel_rect, CcHit::HeaderPowerToggle);
    view.on_touch_down(0, 120.0, 80.0, &sys);
    view.on_touch_motion(0, 120.0, 70.0, &sys);
    release(&mut view, &sys, 120.0, 70.0);
    assert!(!view.power_open && view.open);
}
