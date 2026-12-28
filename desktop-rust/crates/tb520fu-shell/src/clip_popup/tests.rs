// SPDX-License-Identifier: MIT
use super::*;
use std::fs;
use view::{format_bytes, format_rel_time};
#[cfg(test)]
mod g25_fix_03_tests {
    use super::*;
    use tb520fu_ui::color::Skin;

    #[test]
    fn partially_scrolled_row_buttons_never_escape_list_viewport_into_header() {
        let mut st = ClipboardHistoryState::new_in_memory();
        for i in 0..12 {
            let mut png =
                b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x10\x00\x00\x00\x10".to_vec();
            png.extend_from_slice(&(i as u32).to_be_bytes());
            st.push_png(png);
        }
        for i in 0..5 {
            st.push_text(format!("row-{i}"));
        }
        st.toggle();
        st.scroll.set_lengths(600.0, 400.0);
        st.scroll.on_wheel(50.0); // top image row has only 26px visible inside list_r
        let pal = Palette::for_skin(Skin::GlassDark);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let mut canvas = Canvas::new(1472, 920, 1.0);
        st.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);

        for (r, hit) in st.hits.regions() {
            if matches!(hit, ClipHit::Delete(_) | ClipHit::TogglePin(_)) {
                assert!(
                    r.y >= st.list_clip.y - 0.01
                        && r.y + r.h <= st.list_clip.y + st.list_clip.h + 0.01
                );
            }
        }
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;
    use tb520fu_ui::color::Skin;

    #[test]
    fn dedup_pin_clear_and_select_flow() {
        let mut st = ClipboardHistoryState::new_in_memory();
        st.push_text("first".into());
        st.push_text("second".into());
        st.push_text("first".into());
        assert_eq!(st.entries().len(), 2);
        assert!(matches!(&st.entries()[0].kind, ClipKind::Text(t) if t == "first"));

        // Open, render, pin the first item, then clear unpinned -> pinned item survives
        st.toggle();
        let pal = Palette::for_skin(Skin::GlassLight);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let mut canvas = Canvas::new(1472 * 2, 920 * 2, 2.0);
        st.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);

        let first_id = st.entries()[0].id;
        let pin_r = st
            .hits
            .regions()
            .find(|(_, h)| matches!(h, ClipHit::TogglePin(id) if *id == first_id))
            .map(|(r, _)| *r)
            .expect("pin hit");
        let (px, py) = pin_r.center();
        assert!(st.on_touch_down(1, px, py));
        assert_eq!(st.on_touch_up(1, px, py), ClipPopupAction::Changed);
        assert!(st.entries()[0].pinned);

        st.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);
        let clr_r = st
            .hits
            .regions()
            .find(|(_, h)| matches!(h, ClipHit::ClearUnpinned))
            .map(|(r, _)| *r)
            .expect("clear hit");
        let (cx, cy) = clr_r.center();
        assert!(st.on_touch_down(1, cx, cy));
        assert_eq!(st.on_touch_up(1, cx, cy), ClipPopupAction::Changed);
        assert_eq!(st.entries().len(), 1);
        assert!(matches!(&st.entries()[0].kind, ClipKind::Text(t) if t == "first"));

        // Selecting the remaining row returns SelectText and closes the popup
        st.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);
        let sel_r = st
            .hits
            .regions()
            .find(|(_, h)| matches!(h, ClipHit::Select(id) if *id == first_id))
            .map(|(r, _)| *r)
            .expect("select hit");
        let (sx, sy) = (sel_r.x + 24.0, sel_r.y + 24.0);
        assert!(st.on_touch_down(1, sx, sy));
        assert_eq!(
            st.on_touch_up(1, sx, sy),
            ClipPopupAction::SelectText("first".into())
        );
        assert!(!st.open);
    }

    #[test]
    fn caps_image_entries_without_evicting_pinned() {
        let mut st = ClipboardHistoryState::new_in_memory();
        for i in 0..(MAX_IMAGE_ITEMS + 3) {
            let mut fake_png =
                b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x10\x00\x00\x00\x10".to_vec();
            fake_png.extend_from_slice(&(i as u32).to_be_bytes());
            st.push_png(fake_png);
        }
        assert_eq!(st.entries().len(), MAX_IMAGE_ITEMS);
    }

    #[test]
    fn rejects_empty_whitespace_oversized_text_and_malformed_png() {
        let mut st = ClipboardHistoryState::new_in_memory();
        st.push_text(String::new());
        st.push_text("   \n\t\r  ".into());
        st.push_text("x".repeat(256 * 1024 + 1));
        assert!(st.entries().is_empty());

        st.push_png(vec![1, 2, 3]);
        st.push_png(b"not-a-png-header-at-all-24b!".to_vec());
        st.push_png(
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x00\x00\x00\x00\x10".to_vec(),
        );
        st.push_png(
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x10\x01\x00\x00\x00\x10".to_vec(),
        );
        assert!(st.entries().is_empty());
    }

    #[test]
    fn persistence_roundtrip_enforces_0600_permissions_and_skips_images() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!(
            "tb520fu_clip_persist_{}_{}.json",
            std::process::id(),
            now_epoch()
        ));
        let _ = fs::remove_file(&path);
        let mut st = ClipboardHistoryState::new_in_memory();

        st.push_text("alpha".into());
        st.push_text_with_origin("beta".into(), true);
        st.entries[0].pinned = true;

        st.push_png(
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x08\x00\x00\x00\x08".to_vec(),
        );

        assert!(persistence::save(&path, st.snapshot()));
        let mode = fs::metadata(&path)
            .expect("saved json")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let mut loaded = ClipboardHistoryState::new_in_memory();
        loaded.merge_saved(persistence::load(&path));
        assert_eq!(loaded.entries().len(), 2);
        assert!(loaded.entries()[0].pinned && loaded.entries()[0].from_clipd);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn history_cap_evicts_oldest_unpinned_first_preserving_pinned_items() {
        let mut st = ClipboardHistoryState::new_in_memory();
        st.push_text("pinned-forever".into());
        st.entries[0].pinned = true;
        for i in 0..(MAX_HISTORY_ITEMS + 6) {
            st.push_text(format!("item-{i}"));
        }
        assert_eq!(st.entries().len(), MAX_HISTORY_ITEMS);
        assert!(st.entries()[0].pinned);
        assert!(matches!(&st.entries()[0].kind, ClipKind::Text(t) if t == "pinned-forever"));
    }

    #[test]
    fn touch_scroll_threshold_prevents_accidental_selection_and_outside_tap_closes() {
        let mut st = ClipboardHistoryState::new_in_memory();
        for i in 0..14 {
            st.push_text(format!("scroll-row-{i}"));
        }
        st.toggle();
        let pal = Palette::for_skin(Skin::GlassDark);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let mut canvas = Canvas::new(1472, 920, 1.0);
        st.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);
        assert!(st.scroll.max_offset() > 50.0);

        let (cx, cy) = st.list_clip.center();
        assert!(st.on_touch_down(0, cx, cy));
        assert!(st.on_touch_motion(0, cx, cy - 48.0));
        assert_eq!(st.on_touch_up(0, cx, cy - 48.0), ClipPopupAction::None);
        assert!(st.open && st.scroll.offset() > 0.0);
        assert!(st.on_touch_down(0, 12.0, 12.0));
        assert!(!st.open);
    }

    #[test]
    fn rel_time_and_byte_formatters_cover_all_units_and_clock_skew() {
        assert_eq!(format_rel_time(2000, 1900), "刚刚");
        assert_eq!(format_rel_time(1000, 1044), "刚刚");
        assert_eq!(format_rel_time(1000, 1045), "1 分钟前");
        assert_eq!(format_rel_time(1000, 8200), "2 小时前");
        assert_eq!(format_rel_time(1000, 173_800), "2 天前");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2 KB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.0 MB");
    }

    #[test]
    fn single_item_delete_removes_target_and_keeps_neighbors() {
        let mut st = ClipboardHistoryState::new_in_memory();
        st.push_text("keep-me".into());
        st.push_text("delete-me".into());
        st.toggle();
        let pal = Palette::for_skin(Skin::GlassLight);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let mut canvas = Canvas::new(1472, 920, 1.0);
        st.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);

        let target_id = st.entries()[0].id;
        let (dx, dy) = st
            .hits
            .regions()
            .find(|(_, h)| matches!(h, ClipHit::Delete(id) if *id == target_id))
            .expect("del")
            .0
            .center();
        assert!(st.on_touch_down(0, dx, dy));
        assert_eq!(st.on_touch_up(0, dx, dy), ClipPopupAction::Changed);
        assert_eq!(st.entries().len(), 1);
    }
}

#[test]
fn legacy_rows_and_late_startup_merge_keep_pins_and_new_origin() {
    let saved=serde_json::from_str(r#"[{"text":"pinned","pinned":true,"ts_epoch":2},{"text":"legacy","pinned":false,"ts_epoch":1}]"#).unwrap();
    let mut state = ClipboardHistoryState::new_in_memory();
    state.push_text_with_origin("pinned".into(), true);
    state.merge_saved(saved);
    assert_eq!(state.entries.len(), 2);
    assert!(state.entries[0].pinned && state.entries[0].from_clipd);
    assert!(!state.entries[1].from_clipd);
    state.push_text("pinned".into());
    assert!(state.entries[0].pinned && !state.entries[0].from_clipd);
    assert_eq!(state.entries.len(), 2);
}

#[test]
fn thumbnail_respects_byte_and_header_limits_and_selection_keeps_original() {
    let mut state = ClipboardHistoryState::new_in_memory();
    let mut pixmap = tiny_skia::Pixmap::new(512, 128).unwrap();
    pixmap.fill(tiny_skia::Color::WHITE);
    let valid = pixmap.encode_png().unwrap();
    let mut bytes = valid.clone();
    bytes.resize(8 * 1024 * 1024 + 1, 0);
    state.push_png(bytes);
    let mut bytes = valid.clone();
    bytes[12] = 0;
    state.push_png(bytes);
    assert!(state.entries().is_empty());
    state.push_png_with_origin(valid.clone(), true);
    let entry = &state.entries[0];
    assert!(entry.from_clipd);
    let ClipKind::Image {
        thumb: Some(thumb), ..
    } = &entry.kind
    else {
        panic!("missing thumbnail")
    };
    assert_eq!((thumb.pixmap.width(), thumb.pixmap.height()), (256, 64));
    assert_eq!(
        state.activate(ClipHit::Select(entry.id)),
        ClipPopupAction::SelectPng(valid)
    );
}

#[test]
fn reordered_rows_cancel_taps_and_fling_never_selects_a_row() {
    let mut state = ClipboardHistoryState::new_in_memory();
    for i in 0..20 {
        state.push_text(format!("row-{i}"));
    }
    state.toggle();
    let mut canvas = Canvas::new(420, 620, 1.0);
    let mut text = TextEngine::new();
    let icons = IconSet::new();
    let pal = Palette::for_skin(tb520fu_ui::color::Skin::GlassLight);
    let mut render = |state: &mut ClipboardHistoryState| {
        canvas.clear(Rgba::TRANSPARENT);
        state.render(&mut canvas, &icons, &mut text, &pal, 420.0, 620.0);
    };
    render(&mut state);
    let (x, y) = (state.list_clip.x + 80.0, state.list_clip.y + 34.0);
    state.on_touch_down(4, x, y);
    state.push_text("new".into());
    render(&mut state);
    assert_eq!(state.on_touch_up(4, x, y), ClipPopupAction::None);
    let y = y + 230.0;
    state.on_touch_down(1, x, y);
    state.clock -= std::time::Duration::from_millis(40);
    assert!(state.on_touch_motion(1, x, y - 68.0));
    assert_eq!(state.on_touch_up(2, x, y), ClipPopupAction::None);
    assert_eq!(state.on_touch_up(1, x, y - 68.0), ClipPopupAction::None);
    let offset = state.scroll.offset();
    assert!(state.is_animating() && state.tick(1.0 / 120.0));
    assert!(state.scroll.offset() > offset);
    render(&mut state);
    state.on_touch_down(3, x, y);
    assert_eq!(state.on_touch_up(3, x, y), ClipPopupAction::None);
    assert!(!state.is_animating());
    state.on_touch_down(3, x, y);
    state.cancel_touch();
    assert_eq!(state.on_touch_up(3, x, y), ClipPopupAction::None);
    assert!(state.open);
    state.close();
    assert!(!state.tick(1.0 / 120.0));
}
