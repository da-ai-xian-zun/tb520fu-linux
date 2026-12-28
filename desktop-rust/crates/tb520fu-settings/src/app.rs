// SPDX-License-Identifier: MIT
use std::time::Instant;

use serde_json::Value;
use tb520fu_sys::posture::PhysicalPosture;
use tb520fu_sys::wifi::{WifiLinkState, WiredLinkState};
use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::color::{AccentColor, Palette, Rgba, Skin};
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::{Align, FontWeight, TextEngine};
use tb520fu_ui::wayland::{UiEvent, WaylandApp};
use tb520fu_ui::widgets::{
    HitTable, KineticScroll, ListRowItem, RowLeading, RowTrailing, SegmentedTabs, UiScope,
    WidgetTextCache,
};

use crate::model::{Change, Edit, Event, Field, Model, Page, PAGES};
use crate::pages;
use crate::runtime::{BackendIntent, Runtime, SystemIntent};

type Ui<'a> = UiScope<'a, Hit>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    Page(Page),
    Edit(Edit),
    WifiScan,
    WifiToggle(bool),
    WifiConnect(usize),
    BluetoothToggleRadio(bool),
    BluetoothToggle(usize),
    DevicesRefresh,
    Close,
}

struct Press {
    slot: i32,
    point: (f32, f32),
    hit: Option<Hit>,
    pane: Option<usize>,
}

struct Pane {
    area: RectF,
    scroll: KineticScroll,
}

impl Default for Pane {
    fn default() -> Self {
        Self {
            area: RectF::default(),
            scroll: KineticScroll::new(0.0, 0.0, 1.0),
        }
    }
}

impl Pane {
    fn layout(&mut self, area: RectF, length: f32) {
        self.area = area;
        self.scroll.set_lengths(length, area.h);
    }

    fn thumb(&self, ui: &mut Ui<'_>) {
        let mut area = self.area;
        if let Some(thumb) = self.scroll.thumb_rect(area.cut_right(3.0, 0.0), 32.0) {
            ui.canvas.fill_round_rect(thumb, 1.5, ui.pal.ink3);
        }
    }
}

#[derive(Default)]
pub(crate) struct View {
    icons: IconSet,
    text: TextEngine,
    cache: WidgetTextCache,
    hits: HitTable<Hit>,
    panes: [Pane; 2],
    press: Option<Press>,
}

impl View {
    fn cancel(&mut self) {
        self.press = None;
        for pane in &mut self.panes {
            pane.scroll.stop();
        }
    }

    fn input(&mut self, event: UiEvent) -> Option<Hit> {
        match event {
            UiEvent::Closed { .. }
            | UiEvent::KeyPress {
                evdev_code: 1,
                pressed: true,
            } => return Some(Hit::Close),
            UiEvent::Configured { .. } | UiEvent::TouchCancel { .. } => self.cancel(),
            UiEvent::TouchDown {
                slot,
                x,
                y,
                time_ms,
                ..
            } if self.press.is_none() => {
                let pane = self.panes.iter().position(|p| p.area.contains(x, y));
                if let Some(i) = pane {
                    self.panes[i].scroll.on_touch_down(y, time_ms.into());
                }
                self.press = Some(Press {
                    slot,
                    point: (x, y),
                    hit: self.hits.hit_test(x, y),
                    pane,
                });
            }
            UiEvent::TouchMotion {
                slot,
                x,
                y,
                time_ms,
                ..
            } => {
                let press = self.press.as_mut().filter(|p| p.slot == slot)?;
                if let Some(i) = press.pane {
                    if self.panes[i].scroll.on_touch_move(y, time_ms.into()) {
                        press.hit = None;
                    }
                }
                if (x - press.point.0).abs() > 10.0 || (y - press.point.1).abs() > 10.0 {
                    press.hit = None;
                }
            }
            UiEvent::TouchUp { slot, time_ms, .. }
                if self.press.as_ref().is_some_and(|p| p.slot == slot) =>
            {
                let press = self.press.take()?;
                if let Some(i) = press.pane {
                    if self.panes[i].scroll.on_touch_up(time_ms.into()) {
                        return None;
                    }
                }
                return press
                    .hit
                    .filter(|hit| self.hits.hit_test(press.point.0, press.point.1) == Some(*hit));
            }
            UiEvent::Scroll { x, y, dy, .. } => {
                self.cancel();
                if let Some(pane) = self.panes.iter_mut().find(|p| p.area.contains(x, y)) {
                    pane.scroll.on_wheel(dy);
                }
            }
            _ => {}
        }
        None
    }

    pub fn draw(&mut self, model: &Model, canvas: &mut Canvas) {
        let cfg = &model.config.appearance;
        let pal = Palette::for_skin_and_accent(
            Skin::from_name(&cfg.skin),
            AccentColor::from_name(&cfg.accent),
        );
        self.text.font_scale = cfg.font_scale;
        let screen = RectF::new(0.0, 0.0, canvas.logical_width(), canvas.logical_height());
        canvas.clear(Rgba::TRANSPARENT);
        if canvas.own_backdrop && pal.glass {
            canvas.draw_wallpaper_background(screen, 1.0);
        }
        canvas.fill_glass_panel(screen, 0.0, &pal, 1.0);
        self.hits.clear();
        let mut ui = UiScope::new(
            canvas,
            &self.icons,
            &mut self.text,
            &pal,
            &mut self.hits,
            1.0,
        )
        .with_text_cache(&mut self.cache);
        let compact = screen.w < 740.0;
        let gap = if compact { 8.0 } else { 20.0 };
        let mut body = screen.pad(gap, gap);
        let mut nav = body.cut_left(
            if compact {
                54.0
            } else {
                (screen.w * 0.23).clamp(220.0, 288.0)
            },
            gap,
        );
        ui.canvas.fill_round_rect(nav, 24.0, pal.card);
        let nav_header = nav.cut_top(if compact { 58.0 } else { 84.0 }, 0.0);
        if compact {
            ui.icons.draw(
                ui.canvas,
                "settings",
                nav_header.align_box(24.0, 24.0, 0.5, 0.5),
                pal.icon,
                2.0,
            );
        } else {
            title(&mut ui, nav_header.pad(24.0, 0.0), "系统设置", 23.0);
        }
        nav = nav.pad(if compact { 3.0 } else { 10.0 }, 6.0);
        let step = if compact { 52.0 } else { 56.0 };
        let [menu, page] = &mut self.panes;
        let resized = menu.area != nav;
        menu.layout(nav, step * PAGES.len() as f32);
        if resized {
            let y = model.page as usize as f32 * step;
            menu.scroll.scroll_into_view(y, y + step, 0.0);
        }
        ui.with_clip(nav, [0.0; 4], |ui| {
            for (i, (id, label, icon)) in PAGES.iter().copied().enumerate() {
                let rect = RectF::new(
                    nav.x,
                    nav.y + step * i as f32 - menu.scroll.offset(),
                    nav.w,
                    step - 4.0,
                );
                if rect.intersect(nav).is_none() {
                    continue;
                }
                let selected = id == model.page;
                if selected {
                    ui.canvas.fill_round_rect(rect, 16.0, pal.acc_soft);
                }
                let color = if selected {
                    pal.active_drawer_ink
                } else {
                    pal.icon
                };
                let mut text = rect;
                let slot = text.cut_left(if compact { rect.w } else { 50.0 }, 0.0);
                ui.icons.draw(
                    ui.canvas,
                    icon,
                    slot.align_box(22.0, 22.0, 0.5, 0.5),
                    color,
                    2.0,
                );
                if !compact {
                    ui.text.draw_in_rect(
                        ui.canvas,
                        label,
                        text,
                        16.0,
                        FontWeight::SemiBold,
                        if selected { color } else { pal.ink },
                        Align::Left,
                    );
                }
                ui.register_hit(rect, Hit::Page(id));
            }
        });
        menu.thumb(&mut ui);

        body = body.align_box(960.0, body.h, 0.5, 0.0);
        let mut header = body.cut_top(if compact { 58.0 } else { 84.0 }, 0.0);
        let close = header.cut_right(48.0, 4.0).align_box(44.0, 44.0, 0.5, 0.5);
        ui.canvas.fill_round_rect(close, 22.0, pal.card);
        ui.icons
            .draw(ui.canvas, "close", close.pad(12.0, 12.0), pal.icon, 2.0);
        ui.register_hit(close, Hit::Close);
        title(
            &mut ui,
            header.pad(6.0, 0.0),
            model.page.title(),
            if compact { 20.0 } else { 27.0 },
        );
        if let Some(edit) = model.failed {
            let rect = body.cut_top(52.0, 8.0);
            let mut row = ListRowItem::new("保存失败", None);
            row.leading = Some(RowLeading::Dot(pal.danger));
            row.trailing = RowTrailing::PillButton {
                label: "重试",
                hit: Hit::Edit(edit),
            };
            ui.list_row_item(rect, row);
        } else if !model.watching {
            let rect = body.cut_top(44.0, 8.0);
            title(&mut ui, rect, "同步暂停", 15.0);
        } else if let Some(error) = model.system_error.as_deref() {
            let rect = body.cut_top(44.0, 8.0);
            let mut row = ListRowItem::new("系统", None);
            row.leading = Some(RowLeading::Dot(pal.danger));
            row.trailing = RowTrailing::Text(error);
            ui.list_row_item(rect, row);
        }
        let rows = rows(model);
        let length = rows.iter().map(|r| r.height(body.w)).sum::<f32>();
        page.layout(body, length);
        ui.with_clip(body, [0.0; 4], |ui| {
            let mut y = body.y - page.scroll.offset();
            for row in rows {
                let h = row.height(body.w);
                let rect = RectF::new(body.x, y, body.w, h - 8.0);
                if rect.intersect(body).is_some() {
                    row.draw(ui, rect, model);
                }
                y += h;
            }
        });
        page.thumb(&mut ui);
    }
}

fn title(ui: &mut Ui<'_>, rect: RectF, label: &str, size: f32) {
    ui.text.draw_ellipsized(
        ui.canvas,
        label,
        rect,
        size,
        FontWeight::Bold,
        ui.pal.ink,
        Align::Left,
    );
}

pub fn run(page: &str) -> Result<(), String> {
    let initial = Page::parse(page).ok_or_else(|| format!("unknown settings page: {page}"))?;
    let mut wl = WaylandApp::connect()?;
    tb520fu_ui::vk_renderer::VkRenderer::global().ok_or("Vulkan unavailable")?;
    let id = wl.create_window("tb520fu-settings", "系统设置")?;
    let runtime = Runtime::start().map_err(|e| e.to_string())?;
    let mut view = View::default();
    let mut canvas = Canvas::new(1, 1, 1.0);
    let mut model = None;
    let mut dirty = true;
    let mut closing = false;
    let mut last = Instant::now();
    loop {
        for event in runtime.events.try_iter() {
            if matches!(event, Event::Closed) {
                return if closing {
                    Ok(())
                } else {
                    Err("configuration worker stopped".into())
                };
            }
            match (&mut model, event) {
                (None, Event::Config(cfg)) => {
                    let mut first = Model::new(cfg);
                    first.page = initial;
                    model = Some(first);
                    runtime.refresh(initial);
                }
                (Some(model), event) => {
                    // List indices belong to the snapshot that registered them.
                    if matches!(
                        (model.page, &event),
                        (Page::Network, Event::Network(_)) | (Page::Devices, Event::Devices(_))
                    ) {
                        view.hits.clear();
                        if let Some(press) = &mut view.press {
                            press.hit = None;
                        }
                    }
                    model.accept(event);
                }
                _ => {}
            }
            dirty = true;
        }
        for event in wl.poll_events()? {
            if closing
                || matches!(
                    event,
                    UiEvent::Frame { .. } | UiEvent::PointerActivity { .. }
                )
            {
                continue;
            }
            dirty = true;
            match view.input(event) {
                Some(Hit::Close) => {
                    closing = true;
                    wl.destroy_surface(id);
                    runtime.submit(BackendIntent::Close)?;
                }
                Some(Hit::Page(page)) => {
                    if let Some(m) = &mut model {
                        m.page = page;
                        m.system_error = None;
                        view.panes[1] = Pane::default();
                        view.hits.clear();
                        runtime.refresh(page);
                    }
                }
                Some(Hit::Edit(edit)) => runtime.submit(BackendIntent::Apply(edit))?,
                Some(Hit::WifiScan) => runtime.system(SystemIntent::WifiScan)?,
                Some(Hit::WifiToggle(enabled)) => {
                    runtime.system(SystemIntent::WifiToggle(enabled))?
                }
                Some(Hit::WifiConnect(index)) => {
                    if let Some(ssid) = model
                        .as_ref()
                        .and_then(|m| m.network.as_ref())
                        .and_then(|n| n.networks.get(index))
                        .map(|ap| ap.ssid.clone())
                    {
                        runtime.system(SystemIntent::WifiConnect(ssid))?;
                    }
                }
                Some(Hit::BluetoothToggleRadio(enabled)) => {
                    runtime.system(SystemIntent::BluetoothToggleRadio(enabled))?
                }
                Some(Hit::BluetoothToggle(index)) => {
                    if let Some(device) = model
                        .as_ref()
                        .and_then(|m| m.devices.bluetooth.as_ref())
                        .and_then(|bt| bt.peripherals.get(index))
                    {
                        runtime.system(SystemIntent::BluetoothToggle {
                            mac: device.mac.clone(),
                            connected: device.connected,
                            paired: device.paired,
                        })?;
                    }
                }
                Some(Hit::DevicesRefresh) => runtime.system(SystemIntent::LinkRefresh)?,
                None => {}
            }
        }
        let mut timeout = -1;
        if !closing && dirty && wl.frame_ready(id) {
            if let (Some((w, h, scale)), Some(model)) = (wl.surface_geometry(id), model.as_ref()) {
                let now = Instant::now();
                let dt = (now - last).as_secs_f32().min(0.05);
                last = now;
                for pane in &mut view.panes {
                    pane.scroll.step(dt);
                }
                canvas.resize(
                    (w as f32 * scale).round() as u32,
                    (h as f32 * scale).round() as u32,
                    scale,
                );
                canvas.set_screen_context(0.0, 0.0, w as f32, h as f32);
                view.draw(model, &mut canvas);
                if wl.present(id, &canvas, false) {
                    dirty = view.panes.iter().any(|p| p.scroll.is_animating());
                } else {
                    timeout = 250;
                }
            }
        }
        if !wl.has_queued_events() {
            runtime.wait(wl.raw_fd(), timeout)?;
        }
    }
}

enum Row<'a> {
    Section(&'static str),
    Skins,
    Accents,
    Toggle(&'static str, Field),
    Choices(&'static str, Field, &'static [(&'static str, Change)]),
    Status(&'a str, &'static str, String),
    StatusField(&'a str, &'static str, String, Field),
    ActionStatus(&'a str, &'static str, String, Hit),
    Schema(Field),
}

impl Row<'_> {
    fn height(&self, w: f32) -> f32 {
        match self {
            Self::Section(_) => 54.0,
            Self::Skins if w < 520.0 => 288.0,
            Self::Skins => 182.0,
            Self::Choices(..) | Self::Accents if w < 620.0 => 112.0,
            _ => 76.0,
        }
    }

    fn draw(self, ui: &mut Ui<'_>, rect: RectF, model: &Model) {
        let cfg = &model.config;
        match self {
            Self::Section(label) => {
                title(ui, rect.pad(6.0, 0.0), label, 16.0);
                return;
            }
            Self::Skins => {
                draw_skins(ui, rect, model);
                return;
            }
            _ => {}
        }
        ui.canvas.fill_round_rect(rect, 20.0, ui.pal.card);
        let rect = rect.pad(if rect.w > 500.0 { 10.0 } else { 0.0 }, 0.0);
        match self {
            Self::Status(label, icon, value) | Self::StatusField(label, icon, value, _) => {
                let mut row = ListRowItem::new(label, None);
                row.leading = Some(RowLeading::Icon(icon));
                row.trailing = RowTrailing::Text(&value);
                ui.list_row_item(rect, row);
            }
            Self::ActionStatus(label, icon, value, hit) => {
                let mut row = ListRowItem::new(label, Some(hit));
                row.leading = Some(RowLeading::Icon(icon));
                row.trailing = RowTrailing::Text(&value);
                ui.list_row_item(rect, row);
            }
            Self::Toggle(label, field) => {
                let Some(on) = field.read(cfg).and_then(|v| v.as_bool()) else {
                    return;
                };
                let hit = Hit::Edit(Edit(field, Change::Toggle));
                let mut row = ListRowItem::new(label, Some(hit));
                row.trailing = RowTrailing::Switch {
                    on,
                    anim_t: if on { 1.0 } else { 0.0 },
                    toggle_hit: Some(hit),
                };
                ui.list_row_item(rect, row);
            }
            Self::Choices(label, field, options) => {
                let slot = choice_area(ui, rect, label);
                let Some(current) = field.read(cfg) else {
                    return;
                };
                let active = options.iter().position(|&(_, v)| match v {
                    Change::Text(t) => current == t,
                    Change::Number(n) => current == n,
                    Change::Percent(n) => current
                        .as_f64()
                        .is_some_and(|v| (100.0 * v - n as f64).abs() < 0.01),
                    Change::Toggle => false,
                });
                let segments: Vec<_> = options
                    .iter()
                    .map(|&(name, v)| (name, Hit::Edit(Edit(field, v))))
                    .collect();
                if let Some(pos) = active {
                    ui.segmented_tabs(
                        slot,
                        SegmentedTabs {
                            segments: &segments,
                            active_pos: pos as f32,
                        },
                    );
                } else {
                    // A custom value from another writer must not highlight a different preset.
                    for (i, &(name, hit)) in segments.iter().enumerate() {
                        let cell = slot.grid_cell(segments.len(), 1, i, 0, 2.0, 0.0);
                        ui.canvas.fill_round_rect(cell, cell.h * 0.5, ui.pal.fn_key);
                        ui.text.draw_in_rect(
                            ui.canvas,
                            name,
                            cell,
                            14.0,
                            FontWeight::Medium,
                            ui.pal.ink,
                            Align::Center,
                        );
                        ui.register_hit(cell, hit);
                    }
                }
            }
            Self::Schema(field) => draw_schema(ui, rect, model, field),
            Self::Accents => {
                let slot = choice_area(ui, rect, "强调色");
                for (i, accent) in AccentColor::ALL.iter().enumerate() {
                    let cell = slot.grid_cell(6, 1, i, 0, 0.0, 0.0);
                    let dot = cell.align_box(32.0, 32.0, 0.5, 0.5);
                    let sample = Palette::for_skin_and_accent(ui.pal.skin, *accent);
                    ui.canvas.fill_round_rect(dot, 16.0, sample.acc);
                    if cfg.appearance.accent == accent.as_str() {
                        ui.icons
                            .draw(ui.canvas, "check", dot.pad(6.0, 6.0), sample.pill_fill, 2.4);
                    }
                    ui.register_hit(
                        cell,
                        Hit::Edit(Edit(
                            Field("appearance", "accent"),
                            Change::Text(accent.as_str()),
                        )),
                    );
                }
            }
            _ => unreachable!(),
        }
    }

    fn field(&self) -> Option<Field> {
        match self {
            Self::Skins => Some(Field("appearance", "skin")),
            Self::Accents => Some(Field("appearance", "accent")),
            Self::Toggle(_, field) | Self::Choices(_, field, _) | Self::Schema(field) => {
                Some(*field)
            }
            Self::StatusField(_, _, _, field) => Some(*field),
            Self::Section(_) | Self::Status(..) | Self::ActionStatus(..) => None,
        }
    }
}

fn choice_area(ui: &mut Ui<'_>, rect: RectF, label: &str) -> RectF {
    let mut body = rect.pad(14.0, 0.0);
    let slot = if rect.h > 80.0 {
        body.cut_bottom(58.0, 0.0)
    } else {
        body.cut_right(400.0, 12.0)
    };
    ui.list_row_item(body, ListRowItem::new(label, None));
    slot.align_box(slot.w, 44.0, 0.5, 0.5)
}

fn draw_schema(ui: &mut Ui<'_>, rect: RectF, model: &Model, field: Field) {
    let Some(value) = field.read(&model.config) else {
        return;
    };
    if let Some(on) = value.as_bool() {
        let hit = Hit::Edit(Edit(field, Change::Toggle));
        let mut row = ListRowItem::new(pages::label(field), Some(hit));
        row.trailing = RowTrailing::Switch {
            on,
            anim_t: if on { 1.0 } else { 0.0 },
            toggle_hit: Some(hit),
        };
        ui.list_row_item(rect, row);
        return;
    }
    let text = schema_value_text(&value);
    let mut row = ListRowItem::new(pages::label(field), None);
    row.leading = Some(RowLeading::Icon("sliders"));
    row.trailing = RowTrailing::Text(&text);
    ui.list_row_item(rect, row);
}

fn schema_value_text(value: &Value) -> String {
    match value {
        Value::String(s) if s.is_empty() => "未设置".into(),
        Value::String(s) => s.clone(),
        Value::Array(items) => items.len().to_string(),
        Value::Number(n) => n
            .as_f64()
            .map(|v| {
                if (v - v.round()).abs() < f64::EPSILON {
                    format!("{}", v as i64)
                } else {
                    format!("{v:.2}")
                }
            })
            .unwrap_or_default(),
        Value::Bool(on) => if *on { "开启" } else { "关闭" }.into(),
        Value::Null | Value::Object(_) => String::new(),
    }
}

fn draw_skins(ui: &mut Ui<'_>, rect: RectF, model: &Model) {
    let cols = if rect.w < 520.0 { 2 } else { 4 };
    let accent = AccentColor::from_name(&model.config.appearance.accent);
    for (i, (skin, name)) in [
        (Skin::GlassLight, "浅色玻璃"),
        (Skin::GlassDark, "深色玻璃"),
        (Skin::SolidLight, "浅色"),
        (Skin::SolidDark, "深色"),
    ]
    .into_iter()
    .enumerate()
    {
        let card = rect.grid_cell(cols, 4 / cols, i % cols, i / cols, 10.0, 10.0);
        let sample = Palette::for_skin_and_accent(skin, accent);
        let selected = ui.pal.skin == skin;
        ui.canvas.fill_round_rect(
            card,
            20.0,
            if selected {
                ui.pal.acc_soft
            } else {
                ui.pal.card
            },
        );
        let mut preview = card.pad_edges(10.0, 10.0, 0.0, 10.0);
        let caption = preview.cut_bottom(46.0, 0.0);
        ui.canvas.fill_round_rect(preview, 12.0, sample.mat);
        let mut frame = preview.pad(8.0, 8.0);
        let side = frame.cut_left(frame.w * 0.28, 6.0);
        ui.canvas.fill_round_rect(side, 7.0, sample.card);
        ui.canvas.fill_round_rect(
            side.pad(3.0, 4.0).align_box(side.w, 10.0, 0.0, 0.1),
            5.0,
            sample.acc,
        );
        for n in 0..3 {
            let row = frame.grid_cell(1, 3, 0, n, 0.0, 4.0);
            ui.canvas.fill_round_rect(row, 6.0, sample.key);
            ui.canvas.fill_round_rect(
                row.pad(4.0, 0.0).align_box(row.w * 0.4, 4.0, 0.0, 0.5),
                2.0,
                sample.ink3,
            );
        }
        if selected {
            let badge = preview.pad(6.0, 6.0).align_box(24.0, 24.0, 1.0, 0.0);
            ui.canvas.fill_round_rect(badge, 12.0, sample.acc);
            ui.icons.draw(
                ui.canvas,
                "check",
                badge.pad(4.0, 4.0),
                sample.pill_fill,
                2.5,
            );
        }
        ui.text.draw_in_rect(
            ui.canvas,
            name,
            caption,
            14.0,
            FontWeight::SemiBold,
            ui.pal.ink,
            Align::Center,
        );
        ui.register_hit(
            card,
            Hit::Edit(Edit(
                Field("appearance", "skin"),
                Change::Text(skin.as_str()),
            )),
        );
    }
}

fn rows(model: &Model) -> Vec<Row<'_>> {
    use Change::{Number as N, Percent as P, Text as T};
    use Row::*;
    let cfg = &model.config;
    const CORNERS: &[(&str, Change)] = &[
        ("无", T("none")),
        ("便签", T("quick_note")),
        ("批注", T("screenshot_annot")),
        ("控制台", T("console")),
        ("控制中心", T("control_center")),
    ];
    let mut output = match model.page {
        Page::Appearance => vec![
            Section("主题"),
            Skins,
            Accents,
            Choices(
                "壁纸",
                Field("appearance", "wallpaper"),
                &[
                    ("标准", T("stock")),
                    ("暖色", T("warm")),
                    ("极光", T("aurora")),
                    ("星云", T("nebula")),
                    ("雪景", T("snow")),
                ],
            ),
            Section("文字"),
            Choices(
                "字体大小",
                Field("appearance", "font_scale"),
                &[
                    ("80%", P(80)),
                    ("100%", P(100)),
                    ("120%", P(120)),
                    ("140%", P(140)),
                ],
            ),
        ],
        Page::Display => vec![
            Section("屏幕"),
            Choices(
                "显示缩放",
                Field("display", "scale"),
                &[
                    ("150%", P(150)),
                    ("175%", P(175)),
                    ("200%", P(200)),
                    ("225%", P(225)),
                ],
            ),
            Toggle("高刷新率", Field("display", "high_refresh")),
            Toggle("自动旋转", Field("display", "auto_rotate")),
            Section("色彩"),
            Toggle("高动态范围", Field("display", "hdr")),
            Choices(
                "峰值亮度",
                Field("display", "hdr_peak_nits"),
                &[
                    ("650", N(650)),
                    ("800", N(800)),
                    ("900", N(900)),
                    ("950", N(950)),
                ],
            ),
            Toggle("护眼模式", Field("display", "night_light")),
            Toggle("阅读模式", Field("display", "reading_mode")),
            Toggle("外接显示", Field("display", "ext_enabled")),
            Choices(
                "排列方向",
                Field("display", "ext_position"),
                &[("左", T("left")), ("上", T("above")), ("右", T("right"))],
            ),
        ],
        Page::Window => vec![
            Choices(
                "窗口间距",
                Field("window", "gaps"),
                &[("0", N(0)), ("4", N(4)), ("8", N(8)), ("12", N(12))],
            ),
            Toggle("贴边", Field("window", "outer_flush")),
            Toggle("聚焦边框", Field("window", "focus_ring")),
            Toggle("等比缩放", Field("window", "aspect_locked_presets")),
            Choices(
                "聚焦列对齐",
                Field("window", "center_focused_column"),
                &[
                    ("靠左", T("never")),
                    ("溢出居中", T("on-overflow")),
                    ("始终居中", T("always")),
                ],
            ),
            Choices(
                "启动模式",
                Field("window", "launch_mode"),
                &[("新列", T("new-col")), ("新工作区", T("new-ws"))],
            ),
            Choices(
                "窗口圆角",
                Field("window", "corner_radius"),
                &[("0", N(0)), ("16", N(16)), ("24", N(24)), ("48", N(48))],
            ),
            Choices(
                "边框宽度",
                Field("window", "border_width"),
                &[("0", N(0)), ("1", N(1)), ("2", N(2)), ("4", N(4))],
            ),
            Choices(
                "动画速度",
                Field("window", "animation_speed"),
                &[
                    ("25%", P(25)),
                    ("50%", P(50)),
                    ("100%", P(100)),
                    ("150%", P(150)),
                    ("300%", P(300)),
                ],
            ),
        ],
        Page::ControlCenter => vec![
            StatusField(
                "磁贴",
                "grid",
                cfg.control_center.tiles.len().to_string(),
                Field("control_center", "tiles"),
            ),
            StatusField(
                "常用应用",
                "pin",
                cfg.control_center.favorites.len().to_string(),
                Field("control_center", "favorites"),
            ),
        ],
        Page::Power => vec![
            Choices(
                "性能模式",
                Field("power", "profile"),
                &[
                    ("省电", T("power-saver")),
                    ("均衡", T("balanced")),
                    ("性能", T("performance")),
                ],
            ),
            Toggle("屏幕常亮", Field("power", "keep_awake")),
            Toggle("保持常亮设置", Field("power", "keep_awake_persist")),
            Choices(
                "自动锁屏",
                Field("power", "lock_secs"),
                &[
                    ("永不", N(-1)),
                    ("60", N(60)),
                    ("120", N(120)),
                    ("300", N(300)),
                    ("600", N(600)),
                ],
            ),
            Choices(
                "自动休眠",
                Field("power", "suspend_secs"),
                &[
                    ("关闭", N(0)),
                    ("300", N(300)),
                    ("600", N(600)),
                    ("1800", N(1800)),
                ],
            ),
        ],
        Page::Hardware => vec![
            Toggle("自动亮度", Field("hardware", "autobright")),
            Choices(
                "充电上限",
                Field("hardware", "charge_limit"),
                &[("80%", N(80)), ("90%", N(90)), ("100%", N(100))],
            ),
        ],
        Page::Notifications => vec![
            Toggle("勿扰模式", Field("notifications", "dnd")),
            Toggle("全屏勿扰", Field("notifications", "dnd_fullscreen")),
            Toggle("勿扰时段", Field("notifications", "dnd_schedule_enabled")),
            Choices(
                "锁屏通知",
                Field("notifications", "lock_notif_mode"),
                &[
                    ("全部", T("full")),
                    ("摘要", T("redact")),
                    ("隐藏", T("hide")),
                ],
            ),
            Choices(
                "横幅时长",
                Field("notifications", "banner_timeout_ms"),
                &[
                    ("1500", N(1500)),
                    ("3000", N(3000)),
                    ("4200", N(4200)),
                    ("8000", N(8000)),
                ],
            ),
            Choices(
                "开始时间",
                Field("notifications", "dnd_start"),
                &[
                    ("21:00", T("21:00")),
                    ("22:00", T("22:00")),
                    ("23:00", T("23:00")),
                    ("00:00", T("00:00")),
                ],
            ),
            Choices(
                "结束时间",
                Field("notifications", "dnd_end"),
                &[
                    ("06:00", T("06:00")),
                    ("07:00", T("07:00")),
                    ("08:00", T("08:00")),
                    ("09:00", T("09:00")),
                ],
            ),
        ],
        Page::Input => vec![
            Toggle("轻触点按", Field("input", "tp_tap")),
            Toggle("自然滚动", Field("input", "tp_natural_scroll")),
            Choices(
                "触控板速度",
                Field("input", "tp_speed_pct"),
                &[
                    ("25%", N(25)),
                    ("55%", N(55)),
                    ("75%", N(75)),
                    ("100%", N(100)),
                ],
            ),
            Toggle("大写锁定", Field("input", "kb_caps_ctrl")),
            Choices(
                "输入法切换",
                Field("input", "ime_trigger"),
                &[
                    ("Ctrl 空格", T("ctrl-space")),
                    ("Shift L", T("shift-l")),
                    ("Super 空格", T("super-space")),
                ],
            ),
            Toggle("笔悬浮球", Field("input", "pen_orb")),
            Toggle("角落手势", Field("input", "pen_corners")),
            Choices(
                "取笔动作",
                Field("input", "pen_slot_action"),
                &[
                    ("无动作", T("none")),
                    ("快速便签", T("quick_note")),
                    ("悬浮笔工具环", T("pen_orb")),
                ],
            ),
            Choices("左角动作", Field("input", "corner_left"), CORNERS),
            Choices("右角动作", Field("input", "corner_right"), CORNERS),
        ],
        Page::Osk => vec![
            Choices(
                "键盘形态",
                Field("osk", "mode"),
                &[
                    ("停靠", T("dock")),
                    ("分离", T("split")),
                    ("悬浮", T("float")),
                    ("侧边", T("side")),
                ],
            ),
            Toggle("按键音", Field("osk", "sound_on")),
            Choices(
                "键盘高度",
                Field("osk", "height_scale"),
                &[
                    ("75%", P(75)),
                    ("100%", P(100)),
                    ("125%", P(125)),
                    ("135%", P(135)),
                ],
            ),
            Choices(
                "按键音色",
                Field("osk", "sound"),
                &[("标准", T("std")), ("柔和", T("soft")), ("机械", T("mech"))],
            ),
            Choices(
                "按键音量",
                Field("osk", "sound_volume"),
                &[
                    ("0", N(0)),
                    ("3", N(3)),
                    ("5", N(5)),
                    ("8", N(8)),
                    ("10", N(10)),
                ],
            ),
            Choices(
                "触感强度",
                Field("osk", "haptic_level"),
                &[("0", N(0)), ("1", N(1)), ("3", N(3)), ("5", N(5))],
            ),
            Toggle("按键气泡", Field("osk", "bubble")),
            Toggle("滑动输入", Field("osk", "flick")),
            Toggle("滑动光标", Field("osk", "cursor_swipe")),
            Toggle("按键高光", Field("osk", "tap_glow")),
            Toggle("符号锁定", Field("osk", "sym_lock")),
        ],
        Page::Topbar => vec![
            Toggle("秒数", Field("topbar", "show_seconds")),
            Toggle("电量百分比", Field("topbar", "show_battery_pct")),
            Toggle("充电功率", Field("topbar", "show_power_w")),
            Toggle("网速", Field("topbar", "show_netspeed")),
            Toggle("收纳托盘", Field("topbar", "tray_collapse")),
        ],
        Page::Network => network_rows(model),
        Page::Devices => device_rows(model),
    };
    for &field in pages::fields(model.page) {
        if !output.iter().any(|row| row.field() == Some(field)) {
            output.push(Schema(field));
        }
    }
    output
}

fn network_rows(model: &Model) -> Vec<Row<'_>> {
    use Row::*;
    let Some(net) = &model.network else {
        return vec![
            Status("无线局域网", "wifi", "不可用".into()),
            Status("有线网络", "ethernet", "不可用".into()),
        ];
    };
    let state = match &net.link {
        WifiLinkState::RadioOff => "已关闭",
        WifiLinkState::Disconnected => "未连接",
        WifiLinkState::Connecting { .. } => "连接中",
        WifiLinkState::Connected { .. } => "已连接",
        WifiLinkState::Failed { .. } => "连接失败",
    };
    let mut rows = vec![
        Section("无线局域网"),
        ActionStatus(
            "无线局域网",
            "wifi",
            state.into(),
            Hit::WifiToggle(!net.enabled),
        ),
        ActionStatus("搜索", "search", String::new(), Hit::WifiScan),
    ];
    match &net.link {
        WifiLinkState::Connected { ssid, signal } | WifiLinkState::Connecting { ssid, signal } => {
            rows.push(Status(
                ssid,
                tb520fu_ui::svg_icons::wifi_icon_for_signal(*signal),
                format!("{}%", signal),
            ))
        }
        WifiLinkState::Failed { ssid } => rows.push(Status(ssid, "wifi_alert", "连接失败".into())),
        _ => {}
    }
    if matches!(net.link, WifiLinkState::Connected { .. }) {
        if let Some(detail) = &net.active {
            if !detail.ip4.is_empty() {
                rows.push(Status("IP 地址", "globe", detail.ip4.clone()));
            }
        }
    }
    if net.enabled && net.networks.iter().any(|n| !n.in_use) {
        rows.push(Section("其他网络"));
        for (index, n) in net.networks.iter().enumerate().filter(|(_, n)| !n.in_use) {
            let value = format!("{}%", n.strength);
            if n.saved || !n.secure {
                rows.push(ActionStatus(
                    &n.ssid,
                    if n.secure { "lock" } else { "wifi" },
                    value,
                    Hit::WifiConnect(index),
                ));
            } else {
                rows.push(Status(
                    &n.ssid,
                    if n.secure { "lock" } else { "wifi" },
                    value,
                ));
            }
        }
    }
    rows.push(Section("有线网络"));
    rows.push(match &net.wired {
        WiredLinkState::Disconnected => Status("以太网", "ethernet", "未连接".into()),
        WiredLinkState::Connected { kind, .. } => {
            Status(kind.label_zh(), "ethernet", "已连接".into())
        }
    });
    rows
}

fn device_rows(model: &Model) -> Vec<Row<'_>> {
    use Row::*;
    let devices = &model.devices;
    let state = match &devices.bluetooth {
        None => "不可用",
        Some(bt) if bt.enabled => "已开启",
        _ => "已关闭",
    };
    let mut rows = vec![
        ActionStatus(
            "蓝牙",
            "bluetooth",
            state.into(),
            Hit::BluetoothToggleRadio(!devices.bluetooth.as_ref().is_some_and(|bt| bt.enabled)),
        ),
        ActionStatus("刷新", "search", String::new(), Hit::DevicesRefresh),
    ];
    if let Some(bt) = &devices.bluetooth {
        for (index, dev) in bt.peripherals.iter().enumerate() {
            let status = if dev.connected {
                "已连接"
            } else {
                "未连接"
            };
            rows.push(ActionStatus(
                &dev.name,
                dev.kind.icon_name(),
                status.into(),
                Hit::BluetoothToggle(index),
            ));
        }
    }
    let posture = match devices.posture {
        Some(PhysicalPosture::LaptopDocked) => "笔记本",
        Some(PhysicalPosture::FoldedTablet) => "折叠",
        Some(PhysicalPosture::DetachedTablet) => "平板",
        Some(PhysicalPosture::LidClosed) => "合盖",
        None => "不可用",
    };
    rows.push(Status("姿态", "keyboard_pogo", posture.into()));
    rows.push(Status(
        "并肩互联",
        "link_mesh",
        devices
            .peers
            .map_or_else(|| "未连接".into(), |n| n.to_string()),
    ));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tb520fu_sys::config::{UnifiedConfig, CONFIG_SCHEMA};

    fn down(x: f32, y: f32) -> UiEvent {
        UiEvent::TouchDown {
            surface: 1,
            slot: 0,
            x,
            y,
            time_ms: 10,
        }
    }
    fn up() -> UiEvent {
        UiEvent::TouchUp {
            surface: 1,
            slot: 0,
            time_ms: 60,
        }
    }
    fn center(view: &View, target: Hit) -> (f32, f32) {
        view.hits
            .regions()
            .find(|(_, hit)| **hit == target)
            .unwrap()
            .0
            .center()
    }

    #[test]
    fn every_page_has_visible_navigation_and_only_valid_schema_edits() {
        let mut model = Model::new(Arc::new(UnifiedConfig::default()));
        let mut canvas = Canvas::new(2944, 1840, 2.0);
        let mut view = View::default();
        for (page, _, _) in PAGES {
            model.page = page;
            view.draw(&model, &mut canvas);
            for (dest, _, _) in PAGES {
                let hit = Hit::Page(dest);
                let (x, y) = center(&view, hit);
                assert_eq!(view.hits.hit_test(x, y), Some(hit));
            }
            let mut fields = Vec::new();
            for (rect, action) in view.hits.regions() {
                let Hit::Edit(edit) = *action else { continue };
                assert!(!matches!(page, Page::Network | Page::Devices));
                let (x, y) = rect.center();
                assert_eq!(view.hits.hit_test(x, y), Some(*action));
                let Field(section, key) = edit.0;
                assert!(CONFIG_SCHEMA
                    .iter()
                    .any(|f| (f.section, f.key) == (section, key)));
                let mut cfg = (*model.config).clone();
                assert!(edit.apply(&mut cfg), "{edit:?}");
                if !fields.contains(&key) {
                    fields.push(key);
                }
            }
            if page == Page::Topbar {
                assert_eq!(
                    fields,
                    [
                        "show_seconds",
                        "show_battery_pct",
                        "show_power_w",
                        "show_netspeed",
                        "tray_collapse"
                    ]
                );
            }
            if page == Page::Notifications {
                assert_eq!(
                    fields,
                    [
                        "dnd",
                        "dnd_fullscreen",
                        "dnd_schedule_enabled",
                        "lock_notif_mode",
                        "banner_timeout_ms",
                        "dnd_start",
                        "dnd_end"
                    ]
                );
            }
        }
    }

    #[test]
    fn small_window_scroll_clips_hits_and_cancels_taps() {
        let mut view = View::default();
        let mut canvas = Canvas::new(640, 600, 2.0);
        let mut model = Model::new(Arc::new(UnifiedConfig::default()));
        model.page = Page::Display;
        view.draw(&model, &mut canvas);
        let action = Hit::Edit(Edit(Field("display", "high_refresh"), Change::Toggle));
        let (x, y) = center(&view, action);
        assert_eq!(view.input(down(x, y)), None);
        assert_eq!(view.input(up()), Some(action));
        view.input(down(x, y));
        view.input(UiEvent::TouchCancel { surface: 1 });
        assert_eq!(view.input(up()), None);
        view.input(down(x, y));
        view.input(UiEvent::TouchMotion {
            surface: 1,
            slot: 0,
            x,
            y: y - 80.0,
            time_ms: 42,
        });
        assert_eq!(view.input(up()), None);
        assert!(view.panes[1].scroll.offset() > 0.0);
        for pane in &mut view.panes {
            pane.scroll.on_wheel(3000.0);
        }
        view.draw(&model, &mut canvas);
        let (x, y) = center(&view, Hit::Page(Page::Devices));
        view.input(down(x, y));
        assert_eq!(view.input(up()), Some(Hit::Page(Page::Devices)));
        for (r, hit) in view.hits.regions() {
            let area = match hit {
                Hit::Page(_) => view.panes[0].area,
                Hit::Edit(_) => view.panes[1].area,
                Hit::WifiScan
                | Hit::WifiToggle(_)
                | Hit::WifiConnect(_)
                | Hit::BluetoothToggleRadio(_)
                | Hit::BluetoothToggle(_)
                | Hit::DevicesRefresh => view.panes[1].area,
                Hit::Close => continue,
            };
            assert_eq!(r.intersect(area), Some(*r));
        }
        let (x, y) = center(&view, Hit::Close);
        view.input(down(x, y));
        assert_eq!(view.input(up()), Some(Hit::Close));
        assert_eq!(view.input(UiEvent::Closed { surface: 1 }), Some(Hit::Close));
        assert_eq!(
            view.input(UiEvent::KeyPress {
                evdev_code: 1,
                pressed: true
            }),
            Some(Hit::Close)
        );
    }
}
