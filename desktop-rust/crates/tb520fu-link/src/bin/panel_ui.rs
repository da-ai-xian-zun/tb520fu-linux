// SPDX-License-Identifier: MIT
//! Shared onscreen and headless layout. Hit regions are built inside the same clips as the artwork.
use super::*;
use tb520fu_link::audio::{
    compute_effective_member_volume_pct, normalize_member_trim_ms, pick_recommended_speaker_sink,
};
use tb520fu_link::topology::{compute_shared_edges_for_node, EdgeSide};
use tb520fu_ui::color::{AccentColor, Palette, Rgba, Skin};
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::{Align, FontWeight, TextEngine};
use tb520fu_ui::widgets::{
    HitTable, InlineTextField, KineticScroll, ListRowItem, RowLeading, RowTrailing, SegmentedTabs,
    UiScope, WidgetTextCache,
};

type Ui<'a> = UiScope<'a, Hit>;
const ZOOM: [f32; 3] = [0.8, 1.0, 1.25];

struct Press {
    slot: i32,
    x: f32,
    y: f32,
    hit: Option<Hit>,
    scroll: bool,
    slider: Option<(Slider, i16)>,
}

pub(super) struct View {
    icons: IconSet,
    text: TextEngine,
    cache: WidgetTextCache,
    hits: HitTable<Hit>,
    scroll: KineticScroll,
    body: RectF,
    transform: Transform,
    press: Option<Press>,
    pub caret: Option<RectF>,
}

impl Default for View {
    fn default() -> Self {
        Self {
            icons: IconSet::default(),
            text: TextEngine::default(),
            cache: WidgetTextCache::default(),
            hits: HitTable::new(),
            scroll: KineticScroll::new(0.0, 0.0, 1.0),
            body: RectF::default(),
            transform: Transform::default(),
            press: None,
            caret: None,
        }
    }
}

impl View {
    pub fn interacting(&self) -> bool {
        self.press.is_some()
    }
    pub fn animating(&self) -> bool {
        self.scroll.is_animating()
    }
    pub fn step(&mut self, dt: f32) {
        self.scroll.step(dt);
    }

    fn cancel(&mut self, p: &mut Panel) {
        self.press = None;
        self.scroll.stop();
        p.cancel_drag();
    }

    fn slider_at(&self, slider: Slider, x: f32) -> Option<i16> {
        let (r, _) = self
            .hits
            .regions()
            .find(|(_, id)| **id == Hit::Slide(slider))?;
        Some(slider.value((x - r.x) / r.w))
    }

    pub fn input(&mut self, p: &mut Panel, event: UiEvent) -> Option<Intent> {
        let hit = match event {
            UiEvent::Closed { .. } => Hit::Close,
            UiEvent::Configured { .. } | UiEvent::TouchCancel { .. } => {
                self.cancel(p);
                return None;
            }
            UiEvent::KeyPress {
                evdev_code,
                pressed,
            } => p.key(evdev_code, pressed)?,
            UiEvent::ImePreedit { text, .. } if p.focused => {
                p.preedit = text;
                return None;
            }
            UiEvent::ImeCommit(text) if p.focused => {
                p.insert(&text);
                return None;
            }
            UiEvent::ImeDeleteSurrounding {
                before_length,
                after_length,
            } if p.focused => {
                let start = p.cursor.saturating_sub(before_length as usize);
                let end = (p.cursor + after_length as usize).min(p.target.len());
                p.target.replace_range(start..end, "");
                p.cursor = start;
                return None;
            }
            UiEvent::Scroll { x, y, dy, .. } if self.body.contains(x, y) => {
                self.cancel(p);
                self.scroll.on_wheel(dy);
                return None;
            }
            UiEvent::TouchDown {
                slot,
                x,
                y,
                time_ms,
                ..
            } if self.press.is_none() => {
                let hit = self.hits.hit_test(x, y);
                if !matches!(hit, Some(Hit::Target | Hit::Clear)) {
                    p.focus(false);
                }
                let scroll = self.body.contains(x, y) && !matches!(hit, Some(Hit::Screen(_)));
                if scroll {
                    self.scroll.on_touch_down(y, time_ms.into());
                } else {
                    self.scroll.stop();
                }
                self.press = Some(Press {
                    slot,
                    x,
                    y,
                    hit,
                    scroll,
                    slider: None,
                });
                if let Some(Hit::Screen(i)) = hit {
                    p.begin_drag(i, self.transform);
                }
                return hit
                    .filter(|h| matches!(h, Hit::Screen(_) | Hit::Canvas))
                    .and_then(|h| p.activate(h));
            }
            UiEvent::TouchMotion {
                slot,
                x,
                y,
                time_ms,
                ..
            } => {
                let press = self.press.as_ref().filter(|a| a.slot == slot)?;
                let (dx, dy) = (x - press.x, y - press.y);
                if p.drag.is_some() {
                    p.move_drag(dx, dy);
                    return None;
                }
                if let Some(Hit::Slide(slider)) = press.hit {
                    if press.slider.is_some() || (dx.abs() >= 5.0 && dx.abs() > dy.abs()) {
                        let value = self.slider_at(slider, x)?;
                        if press.slider.is_some_and(|(_, old)| old == value) {
                            return None;
                        }
                        self.scroll.stop();
                        let press = self.press.as_mut()?;
                        press.scroll = false;
                        press.slider = Some((slider, value));
                        return slider.intent(&p.snap, Amount::Set(value));
                    }
                }
                let press = self.press.as_mut()?;
                if (press.scroll && self.scroll.on_touch_move(y, time_ms.into()))
                    || dx.abs().max(dy.abs()) > 10.0
                {
                    press.hit = None;
                }
                return None;
            }
            UiEvent::TouchUp { slot, time_ms, .. }
                if self.press.as_ref().is_some_and(|a| a.slot == slot) =>
            {
                let press = self.press.take()?;
                if let Some(d) = p.drag.take() {
                    return d.moved.then(|| p.place());
                }
                if press.slider.is_some()
                    || (press.scroll && self.scroll.on_touch_up(time_ms.into()))
                {
                    return None;
                }
                let hit = press
                    .hit
                    .filter(|h| self.hits.hit_test(press.x, press.y) == Some(*h))?;
                match hit {
                    Hit::Slide(slider) => {
                        return slider
                            .intent(&p.snap, Amount::Set(self.slider_at(slider, press.x)?))
                    }
                    Hit::Canvas | Hit::Screen(_) => return None,
                    Hit::Tab(t) if t != p.tab => {
                        self.scroll = KineticScroll::new(0.0, 0.0, 1.0);
                        self.hits.clear();
                    }
                    _ => {}
                }
                hit
            }
            _ => return None,
        };
        p.activate(hit)
    }

    pub fn draw(&mut self, p: &Panel, canvas: &mut Canvas) {
        let a = &p.config.appearance;
        let pal = Palette::for_skin_and_accent(
            Skin::from_name(&a.skin),
            AccentColor::from_name(&a.accent),
        );
        self.text.font_scale = a.font_scale;
        let screen = RectF::new(0.0, 0.0, canvas.logical_width(), canvas.logical_height());
        canvas.clear(Rgba::TRANSPARENT);
        if canvas.own_backdrop && pal.glass {
            canvas.draw_wallpaper_background(screen, 1.0);
        }
        canvas.fill_glass_panel(screen, 0.0, &pal, 1.0);
        self.hits.clear();
        self.caret = None;
        let mut ui = UiScope::new(
            canvas,
            &self.icons,
            &mut self.text,
            &pal,
            &mut self.hits,
            1.0,
        )
        .with_text_cache(&mut self.cache);
        let gap = if screen.w < 640.0 { 10.0 } else { 24.0 };
        let mut area = screen.pad(gap, gap).align_box(1200.0, screen.h, 0.5, 0.0);
        header(&mut ui, &mut area, p);
        self.body = area;
        let offset = self.scroll.offset();
        let preview = self.press.as_ref().and_then(|a| a.slider);
        let height = ui.with_clip(area, [0.0; 4], |ui| {
            let mut page = Page {
                ui,
                p,
                area,
                y: area.y - offset,
                preview,
            };
            match p.tab {
                Tab::Layout => self.transform = page.layout(),
                Tab::Audio => page.audio(),
                Tab::Feel => page.feel(),
                Tab::Network => self.caret = page.network(),
            }
            page.y - area.y + offset
        });
        self.scroll.set_lengths(height, area.h);
        if (offset - self.scroll.offset()).abs() > 0.1 {
            // A disappearing device or a taller window can clamp the old offset.
            return self.draw(p, canvas);
        }
        if let Some(r) = self.scroll.thumb_rect(area.cut_right(3.0, 0.0), 32.0) {
            ui.canvas.fill_round_rect(r, 1.5, pal.ink3);
        }
        if let Some((msg, ok, _)) = p.notice {
            let r = area.pad(8.0, 12.0).align_box(192.0, 46.0, 0.5, 1.0);
            ui.canvas
                .fill_round_rect(r, 23.0, if ok { pal.ink } else { pal.danger });
            let ink = if ok {
                pal.mat.with_alpha(1.0)
            } else {
                pal.pill_fill_ink
            };
            label(&mut ui, r, msg, 15.0, ink, Align::Center);
            ui.hits.push_barrier(r);
        }
    }
}

fn label(ui: &mut Ui<'_>, r: RectF, text: &str, size: f32, color: Rgba, align: Align) {
    ui.text
        .draw_ellipsized(ui.canvas, text, r, size, FontWeight::SemiBold, color, align);
}

fn button(ui: &mut Ui<'_>, r: RectF, text: &str, hit: Hit, active: bool) {
    let pal = ui.pal;
    ui.canvas
        .fill_round_rect(r, r.h * 0.5, if active { pal.acc } else { pal.fn_key });
    label(
        ui,
        r.pad(4.0, 0.0),
        text,
        14.0,
        if active { pal.pill_fill } else { pal.ink },
        Align::Center,
    );
    ui.register_hit(r, hit);
}

fn tabs(ui: &mut Ui<'_>, r: RectF, segments: &[(&str, Hit)], pos: usize) {
    ui.segmented_tabs(
        r,
        SegmentedTabs {
            segments,
            active_pos: pos as f32,
        },
    );
}

fn header(ui: &mut Ui<'_>, area: &mut RectF, p: &Panel) {
    let pal = ui.pal;
    let wide = area.w >= 940.0;
    let mut head = area.cut_top(52.0, if wide { 20.0 } else { 10.0 });
    let logo = head.cut_left(38.0, 10.0);
    ui.icons.draw(
        ui.canvas,
        "link_mesh",
        logo.align_box(30.0, 30.0, 0.5, 0.5),
        pal.acc_ink,
        2.2,
    );
    for (icon, hit) in [("close", Hit::Close), ("refresh_hz", Hit::Refresh)] {
        let r = head.cut_right(44.0, 8.0).align_box(44.0, 44.0, 0.5, 0.5);
        ui.canvas.fill_round_rect(r, 22.0, pal.card);
        ui.icons
            .draw(ui.canvas, icon, r.pad(12.0, 12.0), pal.ink, 2.0);
        ui.register_hit(r, hit);
    }
    let title = head.cut_left(138.0, 8.0);
    label(ui, title, "并肩控制台", 23.0, pal.ink, Align::Left);
    let status = if p.online {
        format!("{} 台在线", p.snap.nodes.len())
    } else {
        "离线".into()
    };
    let r = head.cut_right(106.0, 14.0);
    if r.w >= 56.0 {
        label(
            ui,
            r,
            &status,
            14.0,
            if p.online { pal.acc_ink } else { pal.ink2 },
            Align::Right,
        );
    }
    let nav = if wide {
        head.align_box(584.0, 48.0, 0.5, 0.5)
    } else {
        area.cut_top(48.0, 14.0)
    };
    let names = if nav.w < 430.0 {
        ["排布", "音频", "传输", "网络"]
    } else {
        ["屏幕排布", "音频矩阵", "手感与传输", "网络与设备"]
    };
    tabs(
        ui,
        nav,
        &[
            (names[0], Hit::Tab(Tab::Layout)),
            (names[1], Hit::Tab(Tab::Audio)),
            (names[2], Hit::Tab(Tab::Feel)),
            (names[3], Hit::Tab(Tab::Network)),
        ],
        p.tab as usize,
    );
}

struct Page<'a, 'b> {
    ui: &'a mut Ui<'b>,
    p: &'a Panel,
    area: RectF,
    y: f32,
    preview: Option<(Slider, i16)>,
}

impl Page<'_, '_> {
    fn row(&mut self, h: f32) -> RectF {
        let r = RectF::new(self.area.x, self.y, self.area.w, h);
        self.y += h + 10.0;
        r
    }

    fn section(&mut self, text: &str) {
        let r = self.row(34.0);
        label(
            self.ui,
            r.pad(8.0, 0.0),
            text,
            17.0,
            self.ui.pal.ink,
            Align::Left,
        );
    }

    fn card(&mut self, h: f32) -> RectF {
        let r = self.row(h);
        self.ui.canvas.fill_round_rect(r, 22.0, self.ui.pal.card);
        r.pad(10.0, 0.0)
    }

    fn pair(&mut self, a: ListRowItem<'_, Hit>, b: ListRowItem<'_, Hit>) {
        let wide = self.area.w > 700.0;
        let r = self.card(if wide { 72.0 } else { 124.0 });
        let (a_rect, b_rect) = if wide {
            r.split_h(0.5, 12.0)
        } else {
            r.split_v(0.5, 0.0)
        };
        self.ui.list_row_item(a_rect, a);
        self.ui.list_row_item(b_rect, b);
    }

    fn item(&mut self, row: ListRowItem<'_, Hit>) {
        let r = self.card(72.0);
        self.ui.list_row_item(r, row);
    }

    fn layout(&mut self) -> Transform {
        let p = self.p;
        let s = &p.snap;
        let wide = self.area.w > 665.0;
        let height = if wide {
            (self.area.h * 0.54).clamp(280.0, 440.0)
        } else {
            260.0
        };
        let mut card = self.card(height + 76.0);
        let mut tools = card.cut_top(76.0, 0.0).pad(8.0, 0.0);
        let zoom = tools
            .cut_right(if wide { 240.0 } else { 156.0 }, 8.0)
            .align_box(240.0, 44.0, 0.5, 0.5);
        tabs(
            self.ui,
            zoom,
            &[
                ("80%", Hit::Zoom(0)),
                ("100%", Hit::Zoom(1)),
                ("125%", Hit::Zoom(2)),
            ],
            p.zoom,
        );
        let active = if let Some(id) = &s.controlled_by {
            id
        } else if !s.active_cursor_node.is_empty() {
            &s.active_cursor_node
        } else {
            s.controlling_peer.as_ref().unwrap_or(&s.local_node_id)
        };
        let name = s
            .nodes
            .iter()
            .find(|n| &n.node_id == active)
            .map_or("本机", |n| n.display_name.as_str());
        let status = if s.controlled_by.is_some() {
            "受控"
        } else {
            "光标"
        };
        let heading = if p.online {
            format!("{status} · {name}")
        } else {
            "离线".into()
        };
        label(self.ui, tools, &heading, 18.0, self.ui.pal.ink, Align::Left);
        let transform = draw_map(self.ui, card.pad_edges(0.0, 0.0, 10.0, 0.0), p, active);
        let mut strip = self.card(if wide { 76.0 } else { 164.0 }).pad(6.0, 10.0);
        let mut nudges = if wide {
            strip.cut_right(210.0, 18.0)
        } else {
            strip.cut_top(44.0, 6.0)
        };
        let mut actions = if wide {
            strip.cut_right(182.0, 12.0)
        } else {
            strip.cut_bottom(44.0, 6.0)
        };
        let name = p
            .rects
            .get(p.selected)
            .map(|r| format!("{}   {} × {}", r.display_name, r.x, r.y))
            .unwrap_or_else(|| "未连接".into());
        label(
            self.ui,
            strip.pad(4.0, 0.0),
            &name,
            16.0,
            self.ui.pal.ink,
            Align::Left,
        );
        actions = actions.align_box(actions.w, 44.0, 0.5, 0.5);
        for (i, (text, hit)) in [("紧凑排布", Hit::Compact), ("重置", Hit::Reset)]
            .into_iter()
            .enumerate()
        {
            button(
                self.ui,
                actions.grid_cell(2, 1, i, 0, 6.0, 0.0),
                text,
                hit,
                false,
            );
        }
        nudges = nudges.align_box(nudges.w, 44.0, 0.5, 0.5);
        for (i, (icon, dx, dy)) in [
            ("arrow_left", -10, 0),
            ("arrow_up", 0, -10),
            ("arrow_down", 0, 10),
            ("arrow_right", 10, 0),
        ]
        .into_iter()
        .enumerate()
        {
            let r = nudges.grid_cell(4, 1, i, 0, 6.0, 0.0);
            self.ui.canvas.fill_round_rect(r, 22.0, self.ui.pal.fn_key);
            self.ui.icons.draw(
                self.ui.canvas,
                icon,
                r.align_box(18.0, 18.0, 0.5, 0.5),
                self.ui.pal.ink,
                2.0,
            );
            self.ui.register_hit(r, Hit::Nudge(dx, dy));
        }
        let output = if s.output_filter.is_empty() {
            "全部"
        } else {
            &s.output_filter
        };
        self.pair(
            choice("本机显示器", "monitor_dp", output, Hit::Output),
            switch("锁定边缘", "lock", s.edge_locked, Hit::EdgeLock),
        );
        let ext = &s.ext_display;
        let mut row = switch(
            if p.busy.contains(&Job::Display) {
                "切换中"
            } else {
                "扩展副屏"
            },
            "display",
            ext.active,
            Hit::Display,
        );
        let details = format!(
            "{}   {:.0} Hz   {:.1} MB/s   {:.1} ms",
            ext.peer_name,
            ext.fps,
            ext.mbps,
            ext.rtt_us as f32 / 1000.0
        );
        if ext.active {
            row.subtitle = Some(&details);
        }
        self.item(row);
        transform
    }

    fn audio(&mut self) {
        let p = self.p;
        let s = &p.snap;
        let mode = &s.audio.mode;
        let index = match mode {
            AudioMode::Off => 0,
            AudioMode::SinkRoute { .. } => 1,
            AudioMode::SpeakerMatrix { .. } => 2,
        };
        let mut r = self.card(76.0).pad(8.0, 0.0);
        if r.w > 590.0 {
            let title = r.cut_left(144.0, 14.0);
            label(
                self.ui,
                title,
                "播放模式",
                17.0,
                self.ui.pal.ink,
                Align::Left,
            );
        }
        tabs(
            self.ui,
            r.align_box(r.w, 46.0, 0.5, 0.5),
            &[
                ("独立播放", Hit::Mode(0)),
                ("单点汇入", Hit::Mode(1)),
                ("同步播放", Hit::Mode(2)),
            ],
            index,
        );
        let name = |id: &str| {
            s.nodes
                .iter()
                .find(|n| n.node_id == id)
                .map_or("全部", |n| n.display_name.as_str())
        };
        if let AudioMode::SinkRoute { target_node_id, .. } = mode {
            self.item(choice(
                "播放设备",
                "headphones",
                name(target_node_id),
                Hit::Route,
            ));
        }
        let AudioMode::SpeakerMatrix {
            members,
            master_volume_pct,
            spatial_2d,
            group_latency_ms,
            source_node_id,
        } = mode
        else {
            self.item(action("校准音", "music", "播放", Hit::Clap));
            self.section("音频输出");
            for n in &s.nodes {
                let sink = pick_recommended_speaker_sink(&n.audio_sinks, "");
                let desc = n
                    .audio_sinks
                    .iter()
                    .find(|s| Some(&s.name) == sink.as_ref())
                    .map_or("默认", |s| s.description.as_str());
                self.item(status(&n.display_name, "sound", desc));
            }
            return;
        };
        self.pair(
            choice("音源", "music", name(source_node_id), Hit::Source),
            switch("空间音频", "headphones", *spatial_2d, Hit::Spatial),
        );
        let mut lat = self.card(68.0).pad(8.0, 0.0);
        if lat.w > 380.0 {
            let t = lat.cut_left(106.0, 8.0);
            label(self.ui, t, "同步延迟", 16.0, self.ui.pal.ink, Align::Left);
        }
        let pos = LATENCIES
            .iter()
            .enumerate()
            .min_by_key(|(_, ms)| ms.abs_diff(*group_latency_ms))
            .map_or(0, |(i, _)| i);
        tabs(
            self.ui,
            lat.align_box(lat.w, 44.0, 0.5, 0.5),
            &[
                ("68 ms", Hit::Latency(0)),
                ("84 ms", Hit::Latency(1)),
                ("105 ms", Hit::Latency(2)),
            ],
            pos,
        );
        let wide = self.area.w > 700.0;
        let mut controls = self.card(if wide { 76.0 } else { 118.0 });
        let buttons = if wide {
            controls.cut_right(298.0, 12.0)
        } else {
            controls.cut_bottom(54.0, 0.0)
        };
        self.ui
            .list_row_item(controls, switch("音量配平", "sliders", p.level, Hit::Level));
        let buttons = buttons.align_box(buttons.w, 44.0, 0.5, 0.5);
        button(
            self.ui,
            buttons.grid_cell(2, 1, 0, 0, 8.0, 0.0),
            "校准音",
            Hit::Clap,
            false,
        );
        button(
            self.ui,
            buttons.grid_cell(2, 1, 1, 0, 8.0, 0.0),
            if p.busy.contains(&Job::Align) {
                "校准中"
            } else {
                "自动校准"
            },
            Hit::Align,
            true,
        );
        let master = self.card(74.0);
        self.slider(master, Slider::Master, *master_volume_pct as i16);
        self.section("扬声器");
        let cols = if self.area.w > 1010.0 { 2 } else { 1 };
        let h = if self.area.w < 460.0 { 302.0 } else { 238.0 };
        for (row, chunk) in s.nodes.chunks(cols).enumerate() {
            let line = self.row(h);
            for (col, n) in chunk.iter().enumerate() {
                let i = row * cols + col;
                let cell = line.grid_cell(cols, 1, col, 0, 12.0, 0.0);
                if cell.intersect(self.area).is_none() {
                    continue;
                }
                self.ui.canvas.fill_round_rect(cell, 22.0, self.ui.pal.card);
                let mut card = cell.pad(10.0, 6.0);
                let found = members.iter().find(|m| m.node_id == n.node_id);
                let fallback = panel_runtime::calibrated_member(s, n, "");
                let m = found.unwrap_or(&fallback);
                let mut member =
                    switch(&n.display_name, "display", found.is_some(), Hit::Member(i));
                let details = format!(
                    "{}%   {} ms",
                    compute_effective_member_volume_pct(*master_volume_pct, m.volume_pct),
                    normalize_member_trim_ms(members, &n.node_id)
                );
                if found.is_some() {
                    member.subtitle = Some(&details);
                }
                self.ui.list_row_item(card.cut_top(66.0, 0.0), member);
                let sink = pick_recommended_speaker_sink(&n.audio_sinks, &m.sink_name);
                let desc = n
                    .audio_sinks
                    .iter()
                    .find(|s| Some(&s.name) == sink.as_ref())
                    .map_or("默认", |s| s.description.as_str());
                let output = if n.audio_sinks.len() > 1 {
                    choice("输出", "sound", desc, Hit::Sink(i))
                } else {
                    status("输出", "sound", desc)
                };
                self.ui.list_row_item(card.cut_top(46.0, 0.0), output);
                let (vol, trim) = card.split_v(0.5, 0.0);
                self.slider(vol, Slider::Volume(i), m.volume_pct as i16);
                self.slider(trim, Slider::Trim(i), m.trim_ms);
            }
        }
    }

    fn slider(&mut self, rect: RectF, slider: Slider, base: i16) {
        let (min, max) = slider.range();
        let value = self
            .preview
            .filter(|(s, _)| *s == slider)
            .map_or(base, |(_, v)| v)
            .clamp(min, max);
        let frac = f32::from(value - min) / f32::from(max - min);
        let (name, text, steps): (&str, String, &[i16]) = match slider {
            Slider::Master => ("总音量", format!("{value}%"), &[-5, 5]),
            Slider::Volume(_) => ("音量", format!("{value}%"), &[-5, 5]),
            Slider::Trim(_) => ("延迟", format!("{value:+} ms"), &[-10, -1, 1, 10]),
            Slider::Resistance => ("过边阻力", format!("{value} px"), &[]),
            Slider::Speed => ("指针速度", format!("{:.2}×", f32::from(value) / 20.0), &[]),
        };
        let mut r = rect.pad(if rect.w < 480.0 { 4.0 } else { 12.0 }, 0.0);
        if !steps.is_empty() {
            let w = steps.len() as f32 * 46.0;
            let buttons = if rect.h > 80.0 {
                r.cut_bottom(42.0, 0.0)
            } else {
                r.cut_right(w, 8.0)
            };
            let buttons = buttons.align_box(w, 42.0, 1.0, 0.5);
            for (i, delta) in steps.iter().enumerate() {
                button(
                    self.ui,
                    buttons.grid_cell(steps.len(), 1, i, 0, 4.0, 0.0),
                    &format!("{delta:+}"),
                    Hit::Step(slider, *delta),
                    false,
                );
            }
        }
        let pal = self.ui.pal;
        let title = r.cut_left(if name.chars().count() > 2 { 76.0 } else { 40.0 }, 8.0);
        label(self.ui, title, name, 15.0, pal.ink, Align::Left);
        let value_rect = r.cut_right(76.0, 8.0);
        label(self.ui, value_rect, &text, 15.0, pal.ink, Align::Right);
        let track = r.align_box(r.w, 10.0, 0.5, 0.5);
        self.ui.canvas.fill_round_rect(track, 5.0, pal.pill_track);
        let fill = RectF {
            w: r.w * frac,
            ..track
        };
        self.ui.canvas.fill_round_rect(fill, 5.0, pal.acc);
        let knob = RectF::new(fill.x + fill.w - 9.0, r.y + r.h * 0.5 - 9.0, 18.0, 18.0);
        self.ui.canvas.fill_round_rect(knob, 9.0, pal.acc_ink);
        self.ui.register_hit(r, Hit::Slide(slider));
    }

    fn feel(&mut self) {
        let s = &self.p.snap;
        self.section("指针");
        let r = self.card(74.0);
        self.slider(r, Slider::Resistance, s.resistance_px.round() as i16);
        let r = self.card(74.0);
        self.slider(r, Slider::Speed, (s.pointer_speed * 20.0).round() as i16);
        self.pair(
            switch("边缘微光", "glow", s.edge_glow, Hit::Glow),
            switch(
                "多指手势",
                "corner_swipe",
                s.niri_gesture_bridge,
                Hit::Gestures,
            ),
        );
        self.pair(
            switch("托盘图标", "dock", s.show_tray_icon, Hit::Tray),
            switch("投递仓", "folder", s.drop_shelf_enabled, Hit::Shelf),
        );
        self.section("文件传输");
        let mut inbox = action("接收文件夹", "folder", "打开", Hit::Inbox);
        inbox.subtitle = Some(&s.inbox_dir);
        let mut mirror = switch("安卓同步", "display", s.waydroid_mirror, Hit::Mirror);
        if !s.waydroid_dir_present {
            mirror.subtitle = Some("未连接");
        }
        self.pair(inbox, mirror);
        self.section("最近传输");
        if s.recent_transfers.is_empty() {
            self.item(status("记录", "folder", "无"));
        }
        for t in &s.recent_transfers {
            let meta = format!(
                "{}   {}   {}",
                t.ts_hms,
                if t.direction == "in" {
                    "接收"
                } else {
                    "发送"
                },
                t.peer_name
            );
            let size = format_bytes(t.size_bytes);
            let mut row = status(
                &t.summary,
                if t.direction == "in" {
                    "arrow_down"
                } else {
                    "arrow_up"
                },
                &size,
            );
            row.subtitle = Some(&meta);
            self.item(row);
        }
    }

    fn network(&mut self) -> Option<RectF> {
        let p = self.p;
        let s = &p.snap;
        let wide = self.area.w > 640.0;
        self.section("添加设备");
        let mut r = self.card(if wide { 82.0 } else { 132.0 }).pad(8.0, 10.0);
        let buttons = if wide {
            r.cut_right(238.0, 12.0)
        } else {
            r.cut_bottom(46.0, 8.0)
        };
        let buttons = buttons.align_box(buttons.w, 46.0, 0.5, 0.5);
        let caret = self.ui.inline_text_field_with_caret(
            r.align_box(r.w, 50.0, 0.5, 0.5),
            InlineTextField {
                placeholder: "设备地址",
                icon: Some("user"),
                value: &p.target,
                cursor: p.cursor,
                preedit: p.preedit.as_deref(),
                focused: p.focused,
                hit: Some(Hit::Target),
                clear_hit: Some(Hit::Clear),
            },
        );
        button(
            self.ui,
            buttons.grid_cell(2, 1, 0, 0, 8.0, 0.0),
            "复制命令",
            Hit::Copy,
            false,
        );
        button(
            self.ui,
            buttons.grid_cell(2, 1, 1, 0, 8.0, 0.0),
            if p.busy.contains(&Job::Deploy) {
                "添加中"
            } else {
                "添加"
            },
            Hit::Deploy,
            true,
        );
        self.pair(
            switch("临时无线连接", "wifi", s.wifi_override, Hit::Wifi),
            status(
                "输入授权",
                "lock",
                if s.ei_token_ready {
                    "已授权"
                } else {
                    "未授权"
                },
            ),
        );
        self.section("在线设备");
        if s.nodes.is_empty() {
            self.item(status("设备", "display", "未连接"));
        }
        for n in &s.nodes {
            let mut r = self.card(if wide { 78.0 } else { 98.0 });
            let path = if n.is_local {
                format!(
                    "{}   {} × {}   {} 路输出",
                    s.desktop_env,
                    n.w,
                    n.h,
                    n.audio_sinks.len()
                )
            } else {
                format!(
                    "{}   {} 跳   {}",
                    if n.via_wireless { "无线" } else { "有线" },
                    n.hop_count,
                    n.next_hop_name
                )
            };
            let icon = if n.is_local {
                "display"
            } else if n.via_wireless {
                "wifi"
            } else {
                "ethernet"
            };
            let mut device = ListRowItem::new(&n.display_name, None);
            device.leading = Some(RowLeading::Icon(icon));
            device.subtitle = Some(&path);
            if n.is_local {
                device.trailing = RowTrailing::Text("本机");
            } else {
                let mut metrics = if wide {
                    r.cut_right(332.0, 8.0)
                } else {
                    r.cut_bottom(34.0, 0.0)
                };
                let clock = metrics.cut_right(metrics.w * 0.52, 8.0);
                let pal = self.ui.pal;
                label(
                    self.ui,
                    metrics,
                    &format!("往返   {:.2} ms", n.rtt_us as f64 / 1000.0),
                    14.0,
                    pal.ink2,
                    Align::Center,
                );
                label(
                    self.ui,
                    clock,
                    &format!("时差   {:+} μs", n.ptp_offset_us),
                    14.0,
                    pal.ink2,
                    Align::Center,
                );
            }
            self.ui.list_row_item(r, device);
        }
        self.section("网络接口");
        for i in &s.local_ifaces {
            let state = if i.active_in_mesh {
                "已加入"
            } else if i.carrier_up {
                "已连接"
            } else {
                "未连接"
            };
            let mut row = status(
                &i.name,
                if i.is_wireless { "wifi" } else { "ethernet" },
                state,
            );
            let addresses = i.addrs.join("   ");
            if !addresses.is_empty() {
                row.subtitle = Some(&addresses);
            }
            self.item(row);
        }
        if s.local_ifaces.is_empty() {
            self.item(status("接口", "ethernet", "无"));
        }
        caret
    }
}

fn status<'a>(name: &'a str, icon: &'a str, text: &'a str) -> ListRowItem<'a, Hit> {
    let mut row = ListRowItem::new(name, None);
    row.leading = Some(RowLeading::Icon(icon));
    row.trailing = RowTrailing::Text(text);
    row
}

fn action<'a>(name: &'a str, icon: &'a str, text: &'a str, hit: Hit) -> ListRowItem<'a, Hit> {
    let mut row = status(name, icon, text);
    row.hit = Some(hit);
    row.trailing = RowTrailing::PillButton { label: text, hit };
    row
}

fn choice<'a>(name: &'a str, icon: &'a str, value: &'a str, hit: Hit) -> ListRowItem<'a, Hit> {
    let mut row = status(name, icon, value);
    row.hit = Some(hit);
    row.trailing = RowTrailing::Chevron { value };
    row
}

fn switch<'a>(name: &'a str, icon: &'a str, on: bool, hit: Hit) -> ListRowItem<'a, Hit> {
    let mut row = ListRowItem::new(name, Some(hit));
    row.leading = Some(RowLeading::Icon(icon));
    row.trailing = RowTrailing::Switch {
        on,
        anim_t: if on { 1.0 } else { 0.0 },
        toggle_hit: Some(hit),
    };
    row
}

fn format_bytes(b: u64) -> String {
    match b {
        0..1024 => format!("{b} B"),
        1024..1048576 => format!("{:.1} KB", b as f64 / 1024.0),
        1048576..1073741824 => format!("{:.1} MB", b as f64 / 1048576.0),
        _ => format!("{:.2} GB", b as f64 / 1073741824.0),
    }
}

fn fit(area: RectF, p: &Panel) -> Transform {
    if let Some(d) = &p.drag {
        return d.transform;
    }
    let left = p.rects.iter().map(|r| r.x).min().unwrap_or_default() as f32;
    let top = p.rects.iter().map(|r| r.y).min().unwrap_or_default() as f32;
    let w = (p.rects.iter().map(|r| r.right()).max().unwrap_or_default() as f32 - left).max(800.0);
    let h = (p.rects.iter().map(|r| r.bottom()).max().unwrap_or_default() as f32 - top).max(600.0);
    let scale = (((area.w - 36.0) / w).min((area.h - 36.0) / h) * ZOOM[p.zoom]).clamp(0.0001, 0.42);
    Transform {
        x: area.x + (area.w - w * scale) * 0.5 - left * scale,
        y: area.y + (area.h - h * scale) * 0.5 - top * scale,
        scale,
    }
}

fn draw_map(ui: &mut Ui<'_>, area: RectF, p: &Panel, active: &str) -> Transform {
    let tr = fit(area, p);
    let scale = tr.scale;
    let pal = ui.pal;
    ui.register_hit(area, Hit::Canvas);
    ui.canvas.fill_round_rect(area, 18.0, pal.fn_key);
    ui.with_clip(area, [18.0; 4], |ui| {
        let mut y = area.y + 16.0;
        while y < area.y + area.h {
            let mut x = area.x + 16.0;
            while x < area.x + area.w {
                ui.canvas.fill_round_rect(
                    RectF::new(x, y, 2.0, 2.0),
                    1.0,
                    pal.ink3.with_alpha(0.23),
                );
                x += 26.0;
            }
            y += 26.0;
        }
        if p.rects.is_empty() {
            label(ui, area, "未连接", 18.0, pal.ink2, Align::Center);
        }
        let order = (0..p.rects.len())
            .filter(|i| *i != p.selected)
            .chain((p.selected < p.rects.len()).then_some(p.selected));
        for i in order {
            let r = &p.rects[i];
            let n = &p.snap.nodes[i];
            let bounds = RectF::new(
                tr.x + r.x as f32 * scale,
                tr.y + r.y as f32 * scale,
                r.w as f32 * scale,
                r.h as f32 * scale,
            );
            let rect = bounds.pad(3.0, 3.0);
            let selected = i == p.selected;
            let ink = if selected { pal.pill_fill } else { pal.ink };
            let soft = if selected {
                ink.with_alpha(0.8)
            } else {
                pal.ink2
            };
            ui.canvas
                .fill_round_rect(rect, 16.0, if selected { pal.acc } else { pal.mat });
            ui.register_hit(bounds, Hit::Screen(i));
            if n.node_id == active {
                let dot = rect.pad(12.0, 12.0).align_box(10.0, 10.0, 1.0, 0.0);
                ui.canvas.fill_round_rect(dot, 5.0, ink);
            }
            let short = rect.w < 115.0 || rect.h < 96.0;
            let mut text = rect.pad(6.0, 4.0).align_box(
                rect.w,
                if short {
                    32.0
                } else if rect.h >= 156.0 {
                    120.0
                } else {
                    78.0
                },
                0.5,
                0.5,
            );
            if !short && rect.h >= 156.0 {
                let icon = text.cut_top(34.0, 8.0).align_box(32.0, 32.0, 0.5, 0.5);
                ui.icons.draw(
                    ui.canvas,
                    if n.is_local { "display" } else { "monitor_dp" },
                    icon,
                    ink,
                    2.0,
                );
            }
            let name = text.cut_top(32.0, 0.0);
            label(
                ui,
                name,
                &r.display_name,
                if short { 13.0 } else { 18.0 },
                ink,
                Align::Center,
            );
            if !short {
                label(
                    ui,
                    text.cut_top(22.0, 0.0),
                    &format!("{} × {}", r.w, r.h),
                    14.0,
                    soft,
                    Align::Center,
                );
                let kind = if n.is_local {
                    "本机"
                } else if n.via_wireless {
                    "无线"
                } else if n.hop_count > 1 {
                    "多跳"
                } else {
                    "有线"
                };
                label(ui, text, kind, 13.0, soft, Align::Center);
            }
        }
        for r in &p.rects {
            for seg in compute_shared_edges_for_node(&p.rects, &r.node_id) {
                let Some(out) = r.outputs.iter().find(|o| o.name == seg.local_output) else {
                    continue;
                };
                let x = tr.x + (r.x as f32 + out.x as f32) * scale;
                let y = tr.y + (r.y as f32 + out.y as f32) * scale;
                let start = seg.local_start as f32 * scale;
                let length = ((seg.local_end - seg.local_start) as f32 * scale).max(4.0);
                let rect = match seg.side {
                    EdgeSide::Left => RectF::new(x - 2.0, y + start, 4.0, length),
                    EdgeSide::Right => {
                        RectF::new(x + out.w as f32 * scale - 2.0, y + start, 4.0, length)
                    }
                    EdgeSide::Top => RectF::new(x + start, y - 2.0, length, 4.0),
                    EdgeSide::Bottom => {
                        RectF::new(x + start, y + out.h as f32 * scale - 2.0, length, 4.0)
                    }
                };
                ui.canvas.fill_round_rect(rect, 2.0, pal.ok);
            }
        }
    });
    tr
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panel_headless::demo;
    fn down(x: f32, y: f32) -> UiEvent {
        UiEvent::TouchDown {
            surface: 1,
            slot: 0,
            x,
            y,
            time_ms: 100,
        }
    }
    fn motion(x: f32, y: f32) -> UiEvent {
        UiEvent::TouchMotion {
            surface: 1,
            slot: 0,
            x,
            y,
            time_ms: 120,
        }
    }
    fn up() -> UiEvent {
        UiEvent::TouchUp {
            surface: 1,
            slot: 0,
            time_ms: 150,
        }
    }
    fn bounds(view: &View, hit: Hit) -> RectF {
        *view
            .hits
            .regions()
            .find(|(_, h)| **h == hit)
            .unwrap_or_else(|| panic!("missing {hit:?}"))
            .0
    }

    #[test]
    fn page_aliases_and_unit_formatting() {
        for (tab, names) in [
            (Tab::Layout, &["screens", "layout", "0"][..]),
            (Tab::Audio, &["audio", "1"]),
            (Tab::Feel, &["feel", "files", "2"]),
            (Tab::Network, &["net", "network", "3"]),
        ] {
            for name in names {
                assert_eq!(Tab::parse(name), Some(tab));
            }
        }
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_bytes(1 << 30), "1.00 GB");
        for (slider, left, right) in [
            (Slider::Speed, 10, 40),
            (Slider::Resistance, 0, 36),
            (Slider::Master, 0, 100),
            (Slider::Volume(1), 0, 150),
            (Slider::Trim(1), -MAX_TRIM_MS, MAX_TRIM_MS),
        ] {
            assert_eq!((slider.value(-1.0), slider.value(2.0)), (left, right));
        }
    }

    #[test]
    fn every_page_exposes_clipped_tappable_controls_at_both_sizes() {
        for (w, h) in [(2944, 1840), (840, 1000)] {
            let mut c = Canvas::new(w, h, 2.0);
            for (tab, expected) in [
                (
                    Tab::Layout,
                    vec![
                        Hit::Screen(1),
                        Hit::Display,
                        Hit::EdgeLock,
                        Hit::Compact,
                        Hit::Nudge(10, 0),
                        Hit::Output,
                    ],
                ),
                (
                    Tab::Audio,
                    vec![
                        Hit::Member(2),
                        Hit::Sink(1),
                        Hit::Step(Slider::Trim(1), -10),
                        Hit::Slide(Slider::Master),
                        Hit::Align,
                        Hit::Source,
                        Hit::Latency(0),
                    ],
                ),
                (
                    Tab::Feel,
                    vec![
                        Hit::Slide(Slider::Resistance),
                        Hit::Slide(Slider::Speed),
                        Hit::Shelf,
                        Hit::Mirror,
                        Hit::Inbox,
                    ],
                ),
                (
                    Tab::Network,
                    vec![Hit::Target, Hit::Copy, Hit::Deploy, Hit::Wifi],
                ),
            ] {
                let mut view = View::default();
                let mut p = demo(tab, false);
                let mut seen = Vec::new();
                loop {
                    view.draw(&p, &mut c);
                    for (rect, hit) in view.hits.regions() {
                        if matches!(hit, Hit::Close | Hit::Refresh | Hit::Tab(_)) {
                            continue;
                        }
                        assert_eq!(rect.intersect(view.body), Some(*rect), "{tab:?} {hit:?}");
                        let (x, y) = rect.center();
                        if view.hits.hit_test(x, y) == Some(*hit) {
                            seen.push(*hit);
                        }
                    }
                    if view.scroll.offset() >= view.scroll.max_offset() {
                        break;
                    }
                    view.scroll.on_wheel(220.0);
                }
                for hit in expected {
                    assert!(seen.contains(&hit), "{tab:?} {w}: {hit:?}");
                }
                let (x, y) = bounds(&view, Hit::Tab(Tab::Network)).center();
                assert!(view.input(&mut p, down(x, y)).is_none());
                view.input(&mut p, up());
                assert_eq!(p.tab, Tab::Network);
            }
        }
    }

    #[test]
    fn screen_drag_freezes_transform_cancels_cleanly_and_only_commits_on_release() {
        let mut p = demo(Tab::Layout, true);
        let mut view = View::default();
        let mut c = Canvas::new(2944, 1840, 2.0);
        view.draw(&p, &mut c);
        let (x, y) = bounds(&view, Hit::Screen(1)).center();
        let before = p.rects[1].y;
        assert!(matches!(
            view.input(&mut p, down(x, y)),
            Some(Intent::Request(IpcReq::ClaimLocalCursor))
        ));
        assert!(view.input(&mut p, motion(x, y + 100.0)).is_none());
        assert_ne!(p.rects[1].y, before);
        let tr = view.transform;
        view.draw(&p, &mut c);
        assert_eq!(view.transform.scale, tr.scale);
        view.input(&mut p, UiEvent::TouchCancel { surface: 1 });
        assert_eq!(p.rects[1].y, before);
        assert!(view.input(&mut p, up()).is_none());
        view.draw(&p, &mut c);
        view.input(&mut p, down(x, y));
        view.input(&mut p, motion(x, y + 100.0));
        let Some(Intent::Request(IpcReq::SetPlacements { placements })) = view.input(&mut p, up())
        else {
            panic!()
        };
        assert_eq!(placements.len(), 3);
        assert_eq!(placements.iter().map(|r| r.2).min(), Some(0));
        assert!(!view.interacting());
        let mut reordered = (*p.snap).clone();
        reordered.nodes.swap(0, 1);
        p.accept(Arc::new(reordered));
        assert_eq!(p.rects[p.selected].node_id, "desk");
    }

    #[test]
    fn slider_distinguishes_scroll_from_adjustment_and_clamps_overshoot() {
        let mut view = View::default();
        let mut p = demo(Tab::Feel, true);
        let mut c = Canvas::new(840, 1000, 2.0);
        view.draw(&p, &mut c);
        let r = bounds(&view, Hit::Slide(Slider::Speed));
        let (x, y) = r.center();
        view.input(&mut p, down(x, y));
        assert!(matches!(
            view.input(&mut p, motion(x + r.w, y)),
            Some(Intent::Speed(40))
        ));
        assert!(view.input(&mut p, up()).is_none());
        view.input(&mut p, down(x, y));
        assert!(view.input(&mut p, motion(x, y - 80.0)).is_none());
        assert!(view.input(&mut p, up()).is_none());
        assert!(view.scroll.offset() > 0.0);
    }

    #[test]
    fn target_input_ime_deletion_enter_and_duplicate_submission() {
        let mut p = demo(Tab::Network, true);
        let mut view = View::default();
        p.activate(Hit::Target);
        view.input(&mut p, UiEvent::ImeCommit("pad".into()));
        p.key(42, true);
        p.key(3, true);
        p.key(42, false);
        view.input(&mut p, UiEvent::ImeCommit("192.0.2.19".into()));
        view.input(
            &mut p,
            UiEvent::ImeDeleteSurrounding {
                before_length: 1,
                after_length: 0,
            },
        );
        assert_eq!(p.target, "pad@192.0.2.1");
        let enter = || UiEvent::KeyPress {
            evdev_code: 28,
            pressed: true,
        };
        assert!(
            matches!(view.input(&mut p,enter()),Some(Intent::Request(IpcReq::DeployPeerSsh{target})) if target==p.target)
        );
        assert!(p.activate(Hit::Deploy).is_none());
        p.activate(Hit::Clear);
        assert!(p.target.is_empty());
        assert_eq!(p.cursor, 0);
    }
}
