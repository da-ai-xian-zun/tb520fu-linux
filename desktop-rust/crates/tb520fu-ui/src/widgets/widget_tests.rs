// SPDX-License-Identifier: MIT
use super::*;
use crate::color::Skin;

const PANEL: RectF = RectF::new(10.0, 12.0, 180.0, 96.0);

fn with_ui(f: impl FnOnce(&mut UiScope<'_, u8>)) {
    let mut canvas = Canvas::new(400, 240, 2.0);
    let icons = IconSet::new();
    let mut text = TextEngine::new();
    let pal = Palette::for_skin(Skin::GlassDark);
    let mut hits = HitTable::new();
    f(&mut UiScope::new(
        &mut canvas,
        &icons,
        &mut text,
        &pal,
        &mut hits,
        1.0,
    ));
}

#[test]
fn overlapping_hits_prefer_the_last_painted_entry() {
    let mut hits = HitTable::new();
    hits.push(PANEL, 1);
    hits.push(PANEL.pad(6.0, 6.0), 2);
    assert_eq!(hits.hit_test(11.0, 13.0), Some(1));
    assert_eq!(hits.hit_test(17.0, 19.0), Some(2));
    assert_eq!(hits.hit_test(190.0, 32.0), None);
}

#[test]
fn barrier_stops_only_inside_its_own_bounds() {
    let mut hits = HitTable::new();
    hits.push(PANEL, 1);
    hits.push_barrier(PANEL.pad(4.0, 4.0));
    hits.push(PANEL.pad(12.0, 12.0), 2);
    assert_eq!(hits.hit_test(12.0, 14.0), Some(1));
    assert_eq!(hits.hit_test(18.0, 20.0), None);
    assert_eq!(hits.hit_test(32.0, 32.0), Some(2));
}

#[test]
fn logical_clip_query_round_trips_at_fractional_scale() {
    let mut canvas = Canvas::new(500, 300, 1.5);
    assert_eq!(canvas.current_clip_rect(), None);
    canvas.set_clip_round_rect(Some((PANEL, [8.0; 4])));
    assert_eq!(canvas.current_clip_rect(), Some(PANEL));
    canvas.clear(Rgba::TRANSPARENT);
    assert_eq!(canvas.current_clip_rect(), None);
}

#[test]
fn clipped_rows_only_accept_input_on_visible_pixels() {
    with_ui(|ui| {
        ui.canvas.set_clip_round_rect(Some((PANEL, [0.0; 4])));
        assert_eq!(
            ui.register_hit(RectF::new(0.0, -4.0, 110.0, 28.0), 1),
            Some(RectF::new(10.0, 12.0, 100.0, 12.0))
        );
        assert_eq!(
            ui.register_hit(RectF::new(12.0, 108.0, 100.0, 28.0), 2),
            None
        );
        assert_eq!(ui.register_hit(RectF::default(), 3), None);
        assert_eq!(ui.hits.len(), 1);
        assert_eq!(ui.hits.hit_test(20.0, 11.5), None);
        assert_eq!(ui.hits.hit_test(20.0, 12.0), Some(1));
    });
}

#[test]
fn nested_scopes_intersect_and_restore_both_bounds_and_radii() {
    with_ui(|ui| {
        let result = ui.with_clip(PANEL, [9.0; 4], |ui| {
            let before = ui.canvas.save_clip();
            ui.with_clip(RectF::new(0.0, 0.0, 76.0, 64.0), [4.0; 4], |ui| {
                assert_eq!(
                    ui.register_hit(PANEL, 1),
                    Some(RectF::new(10.0, 12.0, 66.0, 52.0))
                );
                ui.canvas.fill_rect(PANEL, ui.pal.ink);
                let inst = ui.canvas.instances.last().unwrap();
                assert_eq!(inst.clip_rect, [20.0, 24.0, 132.0, 104.0]);
                assert_eq!(inst.clip_radii, [18.0, 0.0, 8.0, 0.0]);
            });
            assert_eq!(ui.canvas.save_clip(), before);
            42
        });
        assert_eq!(result, 42);
        assert_eq!(ui.canvas.save_clip(), None);
    });
}

#[test]
fn disjoint_clips_emit_no_unclipped_instances_or_hits() {
    with_ui(|ui| {
        ui.canvas.fill_rect(PANEL, ui.pal.mat);
        ui.with_clip(PANEL, [0.0; 4], |ui| {
            ui.with_clip(RectF::new(0.0, 112.0, 32.0, 8.0), [0.0; 4], |ui| {
                ui.canvas.fill_glass_panel(PANEL, 10.0, ui.pal, 1.0);
                assert_eq!(ui.register_hit(PANEL, 1), None);
            });
        });
        assert!(ui.hits.is_empty());
        assert_eq!(ui.canvas.instances.len(), 1);
        assert!(ui.canvas.blur_rects.is_empty());
    });
}

#[test]
fn clip_restores_on_unwind() {
    with_ui(|ui| {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ui.with_clip(PANEL, [4.0; 4], |_| panic!("interrupted draw"));
        }));
        assert!(result.is_err());
        assert_eq!(ui.canvas.save_clip(), None);
    });
}

#[test]
fn switch_interpolates_its_thumb_and_disabled_has_no_hit() {
    with_ui(|ui| {
        let x = [0.0, 0.5, 1.0].map(|anim_t| {
            ui.toggle_switch(
                PANEL,
                ToggleSwitch {
                    on: true,
                    anim_t,
                    disabled: true,
                    hit: Some(1),
                },
            );
            ui.canvas.instances.last().unwrap().rect[0]
        });
        assert!(x[0] < x[1] && x[1] < x[2]);
        assert!((x[1] * 2.0 - x[0] - x[2]).abs() < 0.01);
        assert!(ui.hits.is_empty());
    });
}

fn tile() -> QuickTileOrb<'static, u8> {
    QuickTileOrb {
        state: TileState::Active,
        icon: "wifi_3",
        title: "无线局域网",
        status: Some("已连接"),
        primary_hit: Some(1),
        secondary_hit: Some(2),
    }
}

#[test]
fn tile_splits_actions_at_the_midpoint() {
    with_ui(|ui| {
        ui.quick_tile_orb(PANEL, tile());
        assert_eq!(ui.hits.hit_test(99.9, 32.0), Some(1));
        assert_eq!(ui.hits.hit_test(100.0, 32.0), Some(2));
        ui.hits.clear();
        ui.quick_tile_orb(
            PANEL,
            QuickTileOrb {
                secondary_hit: None,
                ..tile()
            },
        );
        assert_eq!(ui.hits.hit_test(170.0, 32.0), Some(1));
    });
}

#[test]
fn disabled_tile_drops_both_actions() {
    with_ui(|ui| {
        ui.quick_tile_orb(
            PANEL,
            QuickTileOrb {
                state: TileState::Disabled,
                ..tile()
            },
        );
        assert!(ui.hits.is_empty());
        assert!(!ui.canvas.instances.is_empty());
    });
}

#[test]
fn row_end_controls_override_only_their_own_area() {
    with_ui(|ui| {
        for trailing in [
            RowTrailing::Switch {
                on: true,
                anim_t: 1.0,
                toggle_hit: Some(2),
            },
            RowTrailing::PillButton {
                label: "连接",
                hit: 2,
            },
        ] {
            ui.hits.clear();
            let mut item = ListRowItem::new("蓝牙", Some(1));
            item.trailing = trailing;
            ui.list_row_item(PANEL, item);
            assert_eq!(ui.hits.hit_test(62.0, 60.0), Some(1));
            assert_eq!(ui.hits.hit_test(144.0, 60.0), Some(2));
        }
    });
}

fn hero(t: f32) -> ExpandableHeroCard<'static, u8> {
    ExpandableHeroCard {
        icon: "display",
        title: "显示",
        status: "120 Hz",
        expand_t: t,
        header_hit: Some(1),
        switch: None,
    }
}

#[test]
fn half_expanded_card_clips_body_without_reflow() {
    with_ui(|ui| {
        let rect = ui.expandable_hero_card(PANEL, hero(0.5), |ui, body| {
            assert_eq!(body.h, 28.0);
            assert_eq!(ui.register_hit(body, 2).unwrap().h, 14.0);
        });
        assert_eq!(rect.h, 82.0);
        assert_eq!(ui.hits.hit_test(30.0, 79.0), Some(1));
        assert_eq!(ui.hits.hit_test(30.0, 93.0), Some(2));
        assert_eq!(ui.hits.hit_test(30.0, 94.0), None);
        assert!(ui.canvas.current_clip_rect().is_none());
    });
}

#[test]
fn collapsed_card_keeps_header_switch_active_and_skips_body() {
    with_ui(|ui| {
        let mut card = hero(-1.0);
        card.switch = Some(ToggleSwitch {
            on: false,
            anim_t: 0.0,
            disabled: false,
            hit: Some(3),
        });
        let rect = ui.expandable_hero_card(PANEL, card, |_, _| panic!("collapsed"));
        assert_eq!(rect.h, 68.0);
        assert_eq!(ui.hits.hit_test(140.0, 40.0), Some(3));
        assert_eq!(ui.hits.hit_test(40.0, 40.0), Some(1));
        assert_eq!(ui.hits.hit_test(40.0, 90.0), None);
    });
}

fn input(value: &str) -> InlineTextField<'_, u8> {
    InlineTextField {
        icon: Some("search"),
        placeholder: "搜索",
        value,
        cursor: value.len(),
        preedit: None,
        focused: true,
        hit: Some(1),
        clear_hit: Some(2),
    }
}

#[test]
fn clear_button_only_claims_space_for_nonempty_text() {
    with_ui(|ui| {
        ui.inline_text_field(
            PANEL,
            InlineTextField {
                focused: false,
                ..input("")
            },
        );
        assert_eq!(ui.hits.hit_test(165.0, 60.0), Some(1));
        ui.hits.clear();
        ui.inline_text_field(PANEL, input("键盘"));
        assert_eq!(ui.hits.hit_test(165.0, 60.0), Some(2));
        assert_eq!(ui.hits.hit_test(80.0, 60.0), Some(1));
    });
}

#[test]
fn multibyte_cursor_snaps_back_to_a_valid_boundary() {
    with_ui(|ui| {
        let carets = [0, 2, 3].map(|cursor| {
            ui.inline_text_field(
                PANEL,
                InlineTextField {
                    cursor,
                    ..input("显示")
                },
            );
            ui.canvas.instances.last().unwrap().rect[0]
        });
        assert_eq!(carets[0], carets[1]);
        assert!(carets[2] > carets[0]);
    });
}

#[test]
fn preedit_underline_ends_at_visible_caret_after_long_prefix() {
    with_ui(|ui| {
        let mut field = input("无线局域网无线局域网无线局域网");
        field.preedit = Some("lu");
        ui.inline_text_field(PANEL, field);
        let last = ui.canvas.instances.len() - 1;
        let caret = ui.canvas.instances[last];
        let underline = ui.canvas.instances[last - 1];
        assert!(underline.rect[2] > 0.0);
        assert!((underline.rect[0] + underline.rect[2] - caret.rect[0]).abs() < 0.01);
        assert!(caret.rect[0] >= caret.clip_rect[0]);
        assert!(caret.rect[0] + caret.rect[2] <= caret.clip_rect[0] + caret.clip_rect[2]);
        assert_eq!(ui.canvas.save_clip(), None);
    });
}

#[test]
fn tabs_keep_independent_hits_while_thumb_is_between_segments() {
    with_ui(|ui| {
        ui.segmented_tabs(
            PANEL,
            SegmentedTabs {
                segments: &[("节能", 1), ("均衡", 2), ("性能", 3)],
                active_pos: 0.5,
            },
        );
        assert_eq!(ui.canvas.instances[1].rect[0], (PANEL.x + 30.0 + 3.0) * 2.0);
        assert_eq!(ui.hits.hit_test(20.0, 50.0), Some(1));
        assert_eq!(ui.hits.hit_test(70.0, 50.0), Some(2));
        assert_eq!(ui.hits.hit_test(130.0, 50.0), Some(3));
    });
}

#[test]
fn tabs_reject_unsupported_counts() {
    with_ui(|ui| {
        let entries = [("自动", 1); 7];
        for n in [0, 1, 7] {
            ui.segmented_tabs(
                PANEL,
                SegmentedTabs {
                    segments: &entries[..n],
                    active_pos: 1.0,
                },
            );
        }
        assert!(ui.hits.is_empty());
        assert!(ui.canvas.instances.is_empty());
        for n in 2..=6 {
            ui.hits.clear();
            ui.segmented_tabs(
                PANEL,
                SegmentedTabs {
                    segments: &entries[..n],
                    active_pos: 10.0,
                },
            );
            assert_eq!(ui.hits.len(), n);
        }
    });
}

#[test]
fn popover_shrinks_and_clamps_in_parent_coordinates() {
    assert_eq!(
        clamp_popover_rect(RectF::new(-20.0, 90.0, 220.0, 160.0), PANEL),
        PANEL
    );
    assert_eq!(
        clamp_popover_rect(RectF::new(160.0, -4.0, 80.0, 40.0), PANEL),
        RectF::new(110.0, 12.0, 80.0, 40.0)
    );
}

#[test]
fn popover_stops_hits_in_gutters_but_preserves_menu_actions() {
    with_ui(|ui| {
        ui.register_hit(PANEL, 1);
        let menu = ui.popover_card(
            PANEL,
            PopoverCard {
                anchor: RectF::new(160.0, 98.0, 30.0, 10.0),
                width: 115.0,
                items: &[ListRowItem::new("自动", Some(2))],
            },
        );
        assert!(menu.y + menu.h < 98.0);
        assert_eq!(ui.hits.hit_test(menu.x + 1.0, menu.y + 1.0), None);
        assert_eq!(ui.hits.hit_test(menu.x + 24.0, menu.y + 24.0), Some(2));
        assert_eq!(ui.hits.hit_test(20.0, 24.0), None);
        assert_eq!(ui.canvas.instances[0].params[3], 1.0);
    });
}

fn render_controls(ui: &mut UiScope<'_, u8>) {
    let area = |x: f32, y: f32| RectF::new(x, y, 230.0, 64.0);
    ui.quick_tile_orb(area(0.0, 0.0), tile());
    ui.toggle_switch(
        area(240.0, 0.0),
        ToggleSwitch {
            on: true,
            anim_t: 1.0,
            disabled: false,
            hit: Some(3),
        },
    );
    ui.segmented_tabs(
        area(0.0, 74.0),
        SegmentedTabs {
            segments: &[("自动", 4), ("手动", 5)],
            active_pos: 1.0,
        },
    );
    ui.inline_text_field(
        area(240.0, 74.0),
        InlineTextField {
            preedit: Some("ping"),
            ..input("显示")
        },
    );
    ui.expandable_hero_card(
        RectF::new(0.0, 148.0, 230.0, 132.0),
        hero(1.0),
        |ui, body| {
            let mut item = ListRowItem::new("键盘", Some(6));
            item.leading = Some(RowLeading::Icon("keyboard_pogo"));
            item.trailing = RowTrailing::PillButton {
                label: "连接",
                hit: 7,
            };
            ui.list_row_item(body, item);
        },
    );
    ui.popover_card(
        RectF::new(240.0, 148.0, 230.0, 132.0),
        PopoverCard {
            anchor: area(240.0, 84.0),
            width: 222.0,
            items: &[
                ListRowItem::new("显示", Some(8)),
                ListRowItem::new("键盘", Some(9)),
            ],
        },
    );
}

#[test]
fn every_control_renders_pixels_on_all_four_skins() {
    let mut canvas = Canvas::new(940, 560, 2.0);
    let icons = IconSet::new();
    let mut text = TextEngine::new();
    let mut cache = WidgetTextCache::default();
    let mut hits = HitTable::new();
    let mut pixels = vec![0; 940 * 560 * 4];
    for skin in [
        Skin::GlassDark,
        Skin::GlassLight,
        Skin::SolidDark,
        Skin::SolidLight,
    ] {
        let pal = Palette::for_skin(skin);
        canvas.clear(Rgba::TRANSPARENT);
        hits.clear();
        let mut ui = UiScope::new(&mut canvas, &icons, &mut text, &pal, &mut hits, 1.0)
            .with_text_cache(&mut cache);
        render_controls(&mut ui);
        assert_eq!(ui.canvas.save_clip(), None);
        assert!(canvas.render_to_wayland_argb8888(&mut pixels));
        for (x, y) in [
            (0, 0),
            (240, 0),
            (0, 74),
            (240, 74),
            (0, 148),
            (0, 216),
            (240, 156),
        ] {
            let coverage = pixels
                .chunks_exact(940 * 4)
                .skip(y * 2)
                .take(120)
                .flat_map(|row| row[x * 8..][..460 * 4].chunks_exact(4))
                .filter(|px| px[3] > 0 && px[..3] != [0; 3])
                .count();
            assert!(
                coverage > 500,
                "{skin:?} region {x} {y} had {coverage} pixels"
            );
        }
        // Active text must stand out on the same accent fill in both themes.
        let peak = pixels
            .chunks_exact(940 * 4)
            .take(128)
            .flat_map(|row| row[64 * 8..186 * 8].chunks_exact(4))
            .map(|p| p[1])
            .max()
            .unwrap();
        assert!(
            peak > pal.acc.g.saturating_add(90),
            "low contrast in {skin:?}"
        );
    }
}

#[test]
fn cached_text_replays_at_the_new_position_without_stale_clipping() {
    let mut canvas = Canvas::new(480, 240, 2.0);
    let icons = IconSet::new();
    let mut text = TextEngine::new();
    let pal = Palette::for_skin(Skin::GlassLight);
    let mut cache = WidgetTextCache::default();
    let mut hits = HitTable::<u8>::new();
    let row = ListRowItem::new("屏幕", Some(4));
    canvas.set_clip_round_rect(Some((PANEL, [12.0; 4])));
    UiScope::new(&mut canvas, &icons, &mut text, &pal, &mut hits, 1.0)
        .with_text_cache(&mut cache)
        .list_row_item(PANEL, row);
    let first = canvas.instances[0];
    assert!(first.clip_rect[2] > 0.0);
    canvas.clear(Rgba::TRANSPARENT);
    hits.clear();
    let moved = RectF {
        x: PANEL.x + 5.0,
        y: PANEL.y - 3.5,
        ..PANEL
    };
    UiScope::new(&mut canvas, &icons, &mut text, &pal, &mut hits, 1.0)
        .with_text_cache(&mut cache)
        .list_row_item(moved, row);
    let second = canvas.instances[0];
    assert_eq!(second.uv_rect, first.uv_rect);
    assert_eq!(second.rect[0], first.rect[0] + 10.0);
    assert_eq!(second.rect[1], first.rect[1] - 7.0);
    assert_eq!(second.clip_rect, [0.0; 4]);
    assert_eq!(second.clip_radii, [0.0; 4]);
    text.font_scale = 1.5;
    canvas.clear(Rgba::TRANSPARENT);
    UiScope::new(&mut canvas, &icons, &mut text, &pal, &mut hits, 1.0)
        .with_text_cache(&mut cache)
        .list_row_item(moved, row);
    assert!(canvas.instances[0].rect[3] > second.rect[3]);
}

#[test]
fn warmed_frame_matches_uncached_text_engine_output() {
    let mut canvas = Canvas::new(940, 560, 2.0);
    let icons = IconSet::new();
    let mut text = TextEngine::new();
    let pal = Palette::for_skin(Skin::GlassDark);
    let mut cache = WidgetTextCache::default();
    let mut hits = HitTable::<u8>::new();
    render_controls(&mut UiScope::new(
        &mut canvas,
        &icons,
        &mut text,
        &pal,
        &mut hits,
        1.0,
    ));
    let expected = canvas.instances.clone();
    let hit_count = hits.len();
    let capacity = canvas.instances.capacity();
    for _ in 0..3 {
        canvas.clear(Rgba::TRANSPARENT);
        hits.clear();
        render_controls(
            &mut UiScope::new(&mut canvas, &icons, &mut text, &pal, &mut hits, 1.0)
                .with_text_cache(&mut cache),
        );
        assert_eq!(hits.len(), hit_count);
        assert_eq!(canvas.instances.capacity(), capacity);
        assert_eq!(canvas.instances.len(), expected.len());
        for (cmd, original) in canvas.instances.iter().zip(&expected) {
            assert_eq!(cmd.rect, original.rect);
            assert_eq!(cmd.color0, original.color0);
            assert_eq!(cmd.uv_rect, original.uv_rect);
            assert_eq!(cmd.clip_rect, original.clip_rect);
            assert_eq!(cmd.clip_radii, original.clip_radii);
        }
    }
}
