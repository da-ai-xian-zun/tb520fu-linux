// SPDX-License-Identifier: MIT
use super::*;
use annotation::{
    build_mosaic_cells, draw_arrow, draw_highlighter_polyline, draw_ink_polyline,
    kim_capillary_pen_pressure,
};
use background::{load_note_bounded, save_note_atomic};
use captions::tail_fit_caption_line;
use std::fs;
#[cfg(test)]
mod g25_fix_02_tests {
    use super::*;

    #[test]
    fn mosaic_rejects_nan_clips_offscreen_and_note_saves_0600() {
        assert!(
            build_mosaic_cells(RectF::new(f32::NAN, 0.0, 50.0, 50.0), None, 800.0, 600.0)
                .is_empty()
        );
        let off = build_mosaic_cells(RectF::new(-40.0, -40.0, 64.0, 64.0), None, 800.0, 600.0);
        assert!(!off.is_empty());
        assert!(off.iter().all(|(r, _)| r.x >= 0.0 && r.y >= 0.0));

        let p = std::env::temp_dir().join(format!("tb520fu_note_fix02_{}.txt", std::process::id()));
        let _ = fs::remove_file(&p);
        save_note_atomic(&p, "example-note");
        assert_eq!(load_note_bounded(&p).as_deref(), Some("example-note"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&p).expect("meta").permissions().mode() & 0o777,
            0o600
        );
        let _ = fs::remove_file(&p);
    }
}

#[cfg(test)]
mod overlay_tests {
    use super::*;
    use tb520fu_ui::color::Skin;

    #[test]
    fn tray_menu_keeps_tools_layer_mapped() {
        let mut tools = CompanionTools::in_memory();
        let prefs = ShellPrefs::default();
        let niri = NiriSnapshot::default();
        assert!(!tools.has_visible_layer(&prefs, &niri));
        tools.tray_menu = Some(crate::tray::TrayMenuState::new(
            "x".into(),
            vec![],
            100.0,
            36.0,
        ));
        assert!(tools.has_visible_layer(&prefs, &niri));
    }

    #[test]
    fn island_pop_smoothly_retracts_on_dismiss_while_immediately_releasing_input() {
        let mut tools = CompanionTools::in_memory();
        let mut canvas = Canvas::new(2944, 1840, 2.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin(Skin::GlassLight);
        let niri = NiriSnapshot::default();
        let prefs = ShellPrefs::default();
        let mut sys = SysSnapshot::default();
        sys.media_playing = true;
        sys.media_title = "做文具的得力，也出M.2固态硬盘".into();

        tools.island_open = true;
        tools.sync_island(&sys);
        tools.island_reveal.snap(1.0);
        let open_regions = tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        assert_eq!(open_regions.len(), 1, "open IslandPop captures outside tap");
        assert!(!canvas.blur_rects.is_empty());

        // Dismiss IslandPop: input region must release immediately, while visual card smoothly retracts!
        tools.island_open = false;
        for _ in 0..8 {
            assert!(tools.tick(1.0 / 120.0, &sys, &prefs));
        }
        assert!(tools.has_visible_layer(&prefs, &niri));
        let closing_regions =
            tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        assert!(
            closing_regions.is_empty(),
            "closing IslandPop must pass clicks straight through immediately"
        );
        assert!(
            !canvas.blur_rects.is_empty(),
            "blur rect must remain >= MIN_BLUR_SIDE without popping off mid-close"
        );
        let br = canvas.blur_rects[0].rect;
        assert!(
            br.w > 248.0 && br.w < 372.0,
            "expected shrinking width, got {}",
            br.w
        );
        assert!(
            br.h >= 52.0 && br.h < 76.0,
            "expected shrinking height >= 52px, got {}",
            br.h
        );

        for _ in 0..100 {
            tools.tick(1.0 / 120.0, &sys, &prefs);
        }
        assert!(!tools.has_visible_layer(&prefs, &niri));
    }

    #[test]
    fn annotation_tools_mosaic_arrow_rect_and_clip_popup_layer() {
        let mut tools = CompanionTools::in_memory();
        let prefs = ShellPrefs::default();
        let niri = NiriSnapshot::default();
        assert!(!tools.has_visible_layer(&prefs, &niri));

        // Clipboard popup keeps tools layer mapped
        tools.clip_popup.toggle();
        assert!(tools.has_visible_layer(&prefs, &niri));
        tools.clip_popup.close();
        assert!(!tools.has_visible_layer(&prefs, &niri));

        // Annotation shapes + mosaic cell generation
        tools.annot_open = true;
        tools.last_screen_w = 1472.0;
        tools.last_screen_h = 920.0;
        let mut sys = SysSnapshot::default();

        tools.annot_tool = AnnotTool::Mosaic;
        assert!(tools.on_touch_down(1, 100.0, 100.0, 1472.0, 920.0, &prefs));
        assert!(tools.on_touch_motion(1, 160.0, 148.0));
        let _ = tools.on_touch_up(1, 160.0, 148.0, &mut sys, &niri);
        assert!(matches!(
            tools.annot_items.last(),
            Some(AnnotItem::Mosaic { cells, .. }) if cells.len() >= 16
        ));

        tools.annot_tool = AnnotTool::Arrow;
        assert!(tools.on_touch_down(2, 200.0, 200.0, 1472.0, 920.0, &prefs));
        assert!(tools.on_touch_motion(2, 340.0, 260.0));
        let _ = tools.on_touch_up(2, 340.0, 260.0, &mut sys, &niri);
        assert_eq!(tools.annot_items.len(), 2);
        assert!(matches!(tools.annot_items[1], AnnotItem::Arrow { .. }));
    }
}

#[cfg(test)]
mod live_captions_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    #[test]
    fn live_captions_tail_fit_keeps_newest_words_visible() {
        let mut text = TextEngine::new();
        let short = "你好，世界！";
        assert_eq!(
            tail_fit_caption_line(&mut text, short, 14.2, FontWeight::Medium, 2.0, 420.0),
            short
        );
        let long = "这是一段连续不间断播放的实时视频语音字幕测试文本用来确保最新说出的结尾词语始终留在胶囊右侧可见区域之内";
        let fitted = tail_fit_caption_line(&mut text, long, 14.2, FontWeight::Medium, 2.0, 260.0);
        assert!(fitted.starts_with('…'));
        assert!(fitted.ends_with("可见区域之内"));
    }

    #[test]
    fn live_captions_asr_socket_e2e_rolling_history_pause_and_zero_residue_close() {
        let sock_path =
            std::env::temp_dir().join(format!("tb520fu_shell_cap_e2e_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);

        let mut tools = CompanionTools::in_memory();
        let mut prefs = ShellPrefs {
            live_captions: false,
            ..Default::default()
        };
        let sys = SysSnapshot::default();

        // 1. Disabled -> zero connections, zero redraws
        assert!(!tools.poll_asr(&prefs));
        assert!(!tools.tick(0.016, &sys, &prefs));

        // 2. Missing socket -> graceful fallback status without panic
        let missing = std::env::temp_dir().join(format!(
            "tb520fu_shell_cap_missing_{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);
        tools.set_asr_socket_path(Some(missing));
        prefs.live_captions = true;
        assert!(tools.poll_asr(&prefs));
        let mut got_err_status = false;
        for _ in 0..80 {
            let _ = tools.poll_asr(&prefs);
            if tools.caption_status.is_some() {
                got_err_status = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            got_err_status,
            "missing socket must populate fallback status"
        );
        prefs.live_captions = false;
        assert!(tools.poll_asr(&prefs));
        assert!(tools.caption_status.is_none());

        // 3. Real UnixListener fake server: start(system) -> 3 finals + 1 partial -> rolling 2 lines -> stop
        let listener = UnixListener::bind(&sock_path).unwrap();
        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept system captions client");
            conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut rdr = BufReader::new(conn.try_clone().unwrap());
            let mut line = String::new();
            rdr.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), r#"{"cmd":"start","source":"system"}"#);

            for msg in [
                r#"{"type":"final","text":"第一句历史字幕","seq":1}"#,
                r#"{"type":"final","text":"第二句历史字幕","seq":2}"#,
                r#"{"type":"final","text":"第三句保留字幕","seq":3}"#,
                r#"{"type":"partial","text":"正在播报第四句…","seq":4}"#,
            ] {
                conn.write_all(msg.as_bytes()).unwrap();
                conn.write_all(b"\n").unwrap();
            }
            conn.flush().unwrap();

            let mut stop_line = String::new();
            let n = rdr.read_line(&mut stop_line).unwrap();
            assert!(n > 0, "expected stop command on live_captions=false");
            assert_eq!(stop_line.trim(), r#"{"cmd":"stop"}"#);
        });

        tools.set_asr_socket_path(Some(sock_path.clone()));
        prefs.live_captions = true;
        assert!(tools.poll_asr(&prefs));

        let mut synced = false;
        for _ in 0..120 {
            let _ = tools.poll_asr(&prefs);
            if tools.caption_partial == "正在播报第四句…" && tools.caption_history.len() == 2
            {
                synced = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(synced, "expected 2 rolling finals + active partial");
        assert_eq!(
            tools.caption_history.iter().cloned().collect::<Vec<_>>(),
            vec!["第二句历史字幕".to_string(), "第三句保留字幕".to_string()]
        );

        // Toggle off -> sends {"cmd":"stop"}, closes socket, leaves zero residual text
        prefs.live_captions = false;
        assert!(tools.poll_asr(&prefs));
        assert!(tools.caption_history.is_empty());
        assert!(tools.caption_partial.is_empty());
        assert!(!tools.poll_asr(&prefs));

        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn corner_action_parses_all_variants_and_unknown_defaults_to_none() {
        assert_eq!(CornerAction::parse("quick_note"), CornerAction::QuickNote);
        assert_eq!(
            CornerAction::parse("screenshot_annot"),
            CornerAction::ScreenshotAnnot
        );
        assert_eq!(CornerAction::parse("console"), CornerAction::Console);
        assert_eq!(
            CornerAction::parse("control_center"),
            CornerAction::ControlCenter
        );
        assert_eq!(CornerAction::parse("none"), CornerAction::None);
        assert_eq!(CornerAction::parse("QUICK_NOTE"), CornerAction::None);
    }

    #[test]
    fn build_mosaic_cells_degenerate_huge_and_bitmap_sampling() {
        assert!(
            build_mosaic_cells(RectF::new(0.0, 0.0, 1.5, 40.0), None, 1472.0, 920.0).is_empty()
        );
        assert!(build_mosaic_cells(RectF::new(0.0, 0.0, 40.0, 40.0), None, 0.0, 920.0).is_empty());
        let huge = build_mosaic_cells(RectF::new(0.0, 0.0, 9999.0, 9999.0), None, 4096.0, 4096.0);
        assert_eq!(huge.len(), 140 * 90);

        let mut pm = tiny_skia::Pixmap::new(16, 16).expect("pixmap");
        {
            let d = pm.data_mut();
            for i in (0..d.len()).step_by(4) {
                d[i..i + 4].copy_from_slice(&[200, 40, 20, 255]);
            }
        }
        let bmp = BitmapIcon::from_pixmap(pm);
        let sampled =
            build_mosaic_cells(RectF::new(20.0, 20.0, 24.0, 24.0), Some(&bmp), 100.0, 100.0);
        assert_eq!((sampled.len(), sampled[0].1), (4, Rgba::rgb(200, 40, 20)));
    }

    #[test]
    fn annotation_pen_highlighter_degenerate_drop_undo_and_clear() {
        let mut tools = CompanionTools::in_memory();
        tools.annot_open = true;
        tools.last_screen_w = 1472.0;
        tools.last_screen_h = 920.0;
        let prefs = ShellPrefs::default();
        let niri = NiriSnapshot::default();
        let mut sys = SysSnapshot::default();

        tools.annot_tool = AnnotTool::Pen;
        assert!(tools.on_touch_down(0, 100.0, 100.0, 1472.0, 920.0, &prefs));
        assert!(tools.on_touch_motion(0, 180.0, 120.0));
        let _ = tools.on_touch_up(0, 180.0, 120.0, &mut sys, &niri);
        assert!(tools.annot_predicted.is_empty() && tools.annot_items.len() == 1);

        tools.annot_tool = AnnotTool::Rect;
        assert!(tools.on_touch_down(0, 300.0, 300.0, 1472.0, 920.0, &prefs));
        assert!(tools.on_touch_motion(0, 302.0, 303.0));
        let _ = tools.on_touch_up(0, 302.0, 303.0, &mut sys, &niri);
        assert_eq!(tools.annot_items.len(), 1, "tiny <6px rect must be dropped");

        tools.annot_tool = AnnotTool::Highlighter;
        assert!(tools.on_touch_down(0, 120.0, 220.0, 1472.0, 920.0, &prefs));
        assert!(tools.on_touch_motion(0, 260.0, 220.0));
        let _ = tools.on_touch_up(0, 260.0, 220.0, &mut sys, &niri);
        assert_eq!(tools.annot_items.len(), 2);

        let mut canvas = Canvas::new(1472, 920, 1.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = tb520fu_ui::color::Palette::for_skin(tb520fu_ui::color::Skin::GlassDark);
        let _ = tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);

        let (ux, uy) = tools
            .hits
            .regions()
            .find(|(_, h)| matches!(h, ToolHit::AnnotUndo))
            .expect("undo")
            .0
            .center();
        assert!(tools.on_touch_down(1, ux, uy, 1472.0, 920.0, &prefs));
        let _ = tools.on_touch_up(1, ux, uy, &mut sys, &niri);
        assert_eq!(tools.annot_items.len(), 1);

        let (cx, cy) = tools
            .hits
            .regions()
            .find(|(_, h)| matches!(h, ToolHit::AnnotClear))
            .expect("clear")
            .0
            .center();
        assert!(tools.on_touch_down(1, cx, cy, 1472.0, 920.0, &prefs));
        let _ = tools.on_touch_up(1, cx, cy, &mut sys, &niri);
        assert!(tools.annot_items.is_empty());
    }

    #[test]
    fn draw_primitives_handle_empty_single_point_and_short_arrows() {
        let mut canvas = Canvas::new(400, 300, 1.0);
        draw_ink_polyline(&mut canvas, &[], Rgba::WHITE, 4.0);
        draw_highlighter_polyline(&mut canvas, &[], Rgba::WHITE, 12.0);
        draw_arrow(&mut canvas, 50.0, 50.0, 51.0, 50.5, 4.0, Rgba::WHITE);
        assert!(canvas.instances.is_empty());

        let pt = StrokePt {
            x: 40.0,
            y: 40.0,
            pressure: 0.8,
        };
        draw_ink_polyline(&mut canvas, &[pt], Rgba::WHITE, 4.0);
        draw_highlighter_polyline(&mut canvas, &[pt], Rgba::WHITE, 12.0);
        assert_eq!(canvas.instances.len(), 2);
        draw_arrow(&mut canvas, 20.0, 20.0, 120.0, 80.0, 4.0, Rgba::WHITE);
        assert_eq!(canvas.instances.len(), 5);
    }

    #[test]
    fn g47_one_euro_zero_overshoot_and_kim_capillary_pen_profile() {
        let mut f = OneEuro1D::new(0.0);
        // Step input 0 -> 200 px at 240 Hz (`dt = 1/240`): convex filter must NEVER overshoot 200.0
        let mut prev = 0.0_f32;
        for _ in 0..120 {
            let (pos, _) = f.filter(200.0, 1.0 / 240.0);
            assert!(
                pos >= prev && pos <= 200.0,
                "1-Euro step must be monotone & zero-overshoot: {pos}"
            );
            prev = pos;
        }
        assert!((prev - 200.0).abs() < 1.0);

        // Kim PRL parabolic capillary entry grows strictly over 0..9.5 px and wet-ink slows thicker than fast strokes
        let p_tip = kim_capillary_pen_pressure(0.0, 50.0);
        let p_mid = kim_capillary_pen_pressure(3.0, 50.0);
        let p_settled_slow = kim_capillary_pen_pressure(12.0, 20.0);
        let p_settled_fast = kim_capillary_pen_pressure(12.0, 1200.0);
        assert!(p_tip < p_mid && p_mid < p_settled_slow);
        assert!(p_settled_slow > p_settled_fast);
    }

    #[test]
    fn window_pill_menu_toggles_and_auto_closes_on_overview_or_outside_tap() {
        let mut tools = CompanionTools::in_memory();
        let mut canvas = Canvas::new(1472, 920, 1.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = tb520fu_ui::color::Palette::for_skin(tb520fu_ui::color::Skin::GlassLight);
        let sys = SysSnapshot::default();
        let prefs = ShellPrefs::default();
        let mut niri = NiriSnapshot {
            windows: vec![crate::niri_ipc::WindowInfo {
                id: 77,
                is_floating: true,
                tile_width: 600.0,
                tile_height: 480.0,
                ..Default::default()
            }],
            ..Default::default()
        };

        tools.open_window_menu(77, 736.0, 48.0, true);
        tools.open_window_menu(77, 736.0, 48.0, true);
        assert!(tools.win_menu.is_none());

        tools.open_window_menu(77, 736.0, 48.0, true);
        let _ = tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        assert!(tools
            .hits
            .regions()
            .any(|(_, h)| matches!(h, ToolHit::WinMoveToTiling(77))));
        assert!(tools.on_touch_down(0, 10.0, 800.0, 1472.0, 920.0, &prefs));
        assert!(tools.win_menu.is_none());

        tools.open_window_menu(77, 736.0, 48.0, true);
        niri.overview = true;
        let _ = tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        assert!(tools.win_menu.is_none());
    }

    #[test]
    fn quick_note_drag_focus_and_ime_caret_rect() {
        let mut tools = CompanionTools::in_memory();
        tools.note_open = true;
        tools.note_text = "测试便签".into();
        tools.note_ime_preedit = "ni".into();
        let mut canvas = Canvas::new(1472, 920, 1.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = tb520fu_ui::color::Palette::for_skin(tb520fu_ui::color::Skin::GlassLight);
        let mut sys = SysSnapshot::default();
        let niri = NiriSnapshot::default();
        let prefs = ShellPrefs::default();

        let _ = tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        let (hx, hy) = tools.note_header_rect.center();
        assert!(tools.on_touch_down(0, hx, hy, 1472.0, 920.0, &prefs));
        assert!(tools.on_touch_motion(0, hx - 120.0, hy + 50.0));
        let _ = tools.on_touch_up(0, hx - 120.0, hy + 50.0, &mut sys, &niri);
        assert!(tools.note_pos.0 < 1000.0);

        let _ = tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        let (bx, by) = tools
            .hits
            .regions()
            .find(|(_, h)| matches!(h, ToolHit::NoteFocusInput))
            .expect("body")
            .0
            .center();
        assert!(tools.on_touch_down(1, bx, by, 1472.0, 920.0, &prefs));
        assert_eq!(
            tools.on_touch_up(1, bx, by, &mut sys, &niri),
            ToolEffect::FocusQuickNoteOsk
        );
        let _ = tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        assert!(tools.note_caret_rect.is_some());
    }

    #[test]
    fn corner_swipe_triggers_configured_actions_once_per_gesture() {
        let mut tools = CompanionTools::in_memory();
        let mut prefs = ShellPrefs {
            pen_corners: true,
            corner_left: "console".into(),
            corner_right: "quick_note".into(),
            ..Default::default()
        };
        let mut sys = SysSnapshot::default();
        let niri = NiriSnapshot::default();
        let _ = tools.tick(0.016, &sys, &prefs);

        assert!(tools.on_touch_down(0, 12.0, 910.0, 1472.0, 920.0, &prefs));
        assert!(!tools.on_touch_motion(0, 20.0, 900.0));
        assert!(tools.on_touch_motion(0, 60.0, 850.0));
        assert!(!tools.on_touch_motion(0, 90.0, 820.0));
        assert_eq!(
            tools.on_touch_up(0, 90.0, 820.0, &mut sys, &niri),
            ToolEffect::OpenConsole
        );

        assert!(tools.on_touch_down(1, 1460.0, 912.0, 1472.0, 920.0, &prefs));
        assert!(tools.on_touch_motion(1, 1410.0, 850.0));
        assert_eq!(
            tools.on_touch_up(1, 1410.0, 850.0, &mut sys, &niri),
            ToolEffect::FocusQuickNoteOsk
        );
        prefs.pen_corners = false;
        assert!(tools.note_open && tools.note_focused);
    }

    #[test]
    fn live_captions_long_error_truncates_cleanly() {
        let sock_path =
            std::env::temp_dir().join(format!("tb520fu_shell_cap_err_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = std::os::unix::net::UnixListener::bind(&sock_path).expect("bind");
        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            // Closing before the client writes its start request produces a
            // connection error instead of exercising ASR error handling.
            let mut start = String::new();
            BufReader::new(&conn).read_line(&mut start).unwrap();
            assert_eq!(start.trim(), r#"{"cmd":"start","source":"system"}"#);
            conn.write_all(b"{\"type\":\"error\",\"msg\":\"0123456789abcdefghijklmnopqrstuvwxyz0123456789\"}\n").unwrap();
            conn.flush().unwrap();
        });

        let mut tools = CompanionTools::in_memory();
        tools.set_asr_socket_path(Some(sock_path.clone()));
        let mut prefs = ShellPrefs {
            live_captions: true,
            ..Default::default()
        };
        let _ = tools.poll_asr(&prefs);
        for _ in 0..80 {
            let _ = tools.poll_asr(&prefs);
            if tools.caption_status.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(tools.caption_status.as_deref(), Some("识别失败"));
        prefs.live_captions = false;
        let _ = tools.poll_asr(&prefs);
        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }
}

#[cfg(test)]
mod pve_c4_tests {
    use super::*;
    use tb520fu_link::pen_slot::PenSlotAction;

    #[test]
    fn c4_pen_slot_removed_summon_opens_quick_note_or_pen_orb() {
        let mut tools = CompanionTools::in_memory();
        let mut prefs = ShellPrefs::default();
        assert!(!tools.note_open && !tools.note_focused && !prefs.pen_orb && !tools.orb_expanded);

        assert_eq!(
            tools.summon_pen_slot_action(PenSlotAction::None, &mut prefs),
            ToolEffect::None
        );
        assert!(!tools.note_open && !prefs.pen_orb);

        assert_eq!(
            tools.summon_pen_slot_action(PenSlotAction::QuickNote, &mut prefs),
            ToolEffect::FocusQuickNoteOsk
        );
        assert!(tools.note_open && tools.note_focused);

        let mut prefs2 = ShellPrefs::default();
        assert_eq!(
            tools.summon_pen_slot_action(PenSlotAction::PenOrb, &mut prefs2),
            ToolEffect::None
        );
        assert!(prefs2.pen_orb && tools.orb_expanded);
    }
}

#[test]
fn annotation_toolbar_fits_narrow_windows_and_cancel_drops_only_active_stroke() {
    let mut tools = CompanionTools::in_memory();
    tools.annot_open = true;
    let icons = IconSet::new();
    let mut text = TextEngine::new();
    let pal = Palette::for_skin(tb520fu_ui::color::Skin::GlassDark);
    let prefs = ShellPrefs::default();
    let sys = SysSnapshot::default();
    let niri = NiriSnapshot::default();
    for width in [320, 420, 1472] {
        let mut canvas = Canvas::new(width, 640, 1.0);
        tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        assert_eq!(tools.hits.len(), 18);
        for (r, id) in tools.hits.regions() {
            let (x, y) = r.center();
            assert!(r.x >= 0.0 && r.x + r.w <= width as f32 && r.y + r.h <= 640.0);
            assert!(tools.annot_bar_rect.contains(x, y));
            assert_eq!(tools.hits.hit_test(x, y), Some(*id));
        }
    }
    for slot in 1..=2 {
        tools.on_touch_down(slot, 50.0, 100.0, 1472.0, 640.0, &prefs);
        tools.on_touch_motion(slot, 160.0, 120.0);
        if slot == 1 {
            tools.on_touch_up(slot, 160.0, 120.0, &sys, &niri);
        }
    }
    assert_eq!(tools.annot_items.len(), 2);
    tools.on_touch_cancel();
    assert_eq!(tools.annot_items.len(), 1);
    let (x, y) = tools
        .hits
        .regions()
        .find(|(_, h)| **h == ToolHit::AnnotClear)
        .unwrap()
        .0
        .center();
    tools.on_touch_down(1, x, y, 1472.0, 640.0, &prefs);
    tools.on_touch_cancel();
    tools.on_touch_up(1, x, y, &sys, &niri);
    assert_eq!(tools.annot_items.len(), 1);
}
