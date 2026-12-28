// SPDX-License-Identifier: MIT
use super::*;

const SCALE: f32 = 0.88;
const HEADER: f32 = 68.0 * SCALE;
pub(super) const ROW: f32 = 38.0;
pub(super) const PASSWORD: f32 = 44.0;

pub(super) struct Drawer {
    t: f32,
    list_h: f32,
    empty: bool,
}

impl Drawer {
    pub fn new(t: f32, rows: usize, password: bool, scroll: &mut KineticScroll) -> Self {
        let extra = if password { PASSWORD } else { 0.0 };
        let content = rows as f32 * ROW + extra;
        let list_h = if rows == 0 {
            38.0
        } else {
            content.min(5.0 * ROW + extra * 0.5)
        };
        scroll.set_lengths(content, list_h);
        Self {
            t: t.clamp(0.0, 1.0),
            list_h,
            empty: rows == 0,
        }
    }

    pub fn height(&self) -> f32 {
        (HEADER + self.list_h + 8.0 + 16.0) * self.t
    }

    pub fn paint(
        &self,
        ui: &mut Scope<'_>,
        stack: &mut RectF,
        card: ExpandableHeroCard<'_, CcHit>,
        on: bool,
        draw: impl FnOnce(&mut Scope<'_>, RectF),
    ) -> RectF {
        if self.t <= 0.0 {
            return RectF::default();
        }
        let open = stack
            .cut_top(self.height(), 0.0)
            .pad_edges(16.0 * self.t, 0.0, 0.0, 0.0);
        let Some(visible) = ui
            .canvas
            .current_clip_rect()
            .and_then(|clip| open.intersect(clip))
        else {
            return RectF::default();
        };
        let full = RectF {
            h: HEADER + self.list_h + 8.0,
            ..open
        };
        let scale = ui.u;
        ui.u = SCALE;
        ui.with_clip(open, [22.0; 4], |ui| {
            ui.expandable_hero_card(full, card, |ui, body| {
                let list = body.pad_edges(0.0, 8.0, 8.0, 8.0);
                ui.with_clip(list, [12.0; 4], |ui| {
                    if self.empty {
                        ui.text.draw_in_rect(
                            ui.canvas,
                            if on { "暂无设备" } else { "已关闭" },
                            list,
                            13.0,
                            FontWeight::Medium,
                            ui.pal.ink3,
                            Align::Center,
                        );
                    } else {
                        draw(ui, list);
                    }
                });
            });
        });
        ui.u = scale;
        visible
    }
}

pub(super) fn header(
    title: &'static str,
    icon: &'static str,
    enabled: bool,
    scanning: bool,
    interactive: bool,
    toggle: CcHit,
    rescan: CcHit,
) -> ExpandableHeroCard<'static, CcHit> {
    ExpandableHeroCard {
        title,
        icon,
        status: if !enabled {
            ""
        } else if scanning {
            "搜索中"
        } else {
            "刷新"
        },
        header_hit: (enabled && interactive).then_some(rescan),
        switch: Some(ToggleSwitch {
            on: enabled,
            anim_t: if enabled { 1.0 } else { 0.0 },
            disabled: !interactive,
            hit: Some(toggle),
        }),
        // The outer clip reveals the entire drawer including its header.
        expand_t: 1.0,
    }
}

pub(super) fn tiles(
    ui: &mut Scope<'_>,
    row: RectF,
    sys: &SysSnapshot,
    link: &WifiLinkState,
    icons: &ConnectionIcons,
) {
    let (wifi, bt) = row.split_h(0.5, 6.0);
    let status = match link {
        WifiLinkState::RadioOff => "已关闭",
        WifiLinkState::Disconnected => "未连接",
        WifiLinkState::Connecting { .. } => "连接中",
        WifiLinkState::Failed { .. } => "连接失败",
        WifiLinkState::Connected { ssid, .. } => ssid,
    };
    ui.quick_tile_orb(
        wifi,
        QuickTileOrb {
            state: match link {
                WifiLinkState::Connecting { .. } => TileState::Connecting,
                WifiLinkState::Connected { .. } => TileState::Active,
                _ => TileState::Off,
            },
            icon: icons.wifi,
            title: "无线局域网",
            status: Some(status),
            primary_hit: Some(CcHit::WifiToggle),
            secondary_hit: Some(CcHit::WifiExpand),
        },
    );
    let count;
    let status = if !sys.bt_on {
        "已关闭"
    } else if icons.bt_count > 1 {
        count = format!("{} 台已连接", icons.bt_count);
        &count
    } else if !sys.bt_device.is_empty() {
        &sys.bt_device
    } else if icons.bt_count > 0 {
        "已连接"
    } else if is_bt_discovering() {
        "搜索中"
    } else {
        "已开启"
    };
    ui.quick_tile_orb(
        bt,
        QuickTileOrb {
            state: if icons.bt_count > 0 {
                TileState::Active
            } else {
                TileState::Off
            },
            icon: icons.bluetooth,
            title: "蓝牙",
            status: Some(status),
            primary_hit: Some(CcHit::BtToggle),
            secondary_hit: Some(CcHit::BtExpand),
        },
    );
}

pub(super) fn wired(ui: &mut Scope<'_>, rect: RectF, icons: &ConnectionIcons, sys: &SysSnapshot) {
    if let (Some(icon), WiredLinkState::Connected { kind, .. }) = (icons.wired, &sys.wired_link) {
        ui.list_row_item(
            rect,
            ListRowItem {
                leading: Some(RowLeading::Icon(icon)),
                trailing: RowTrailing::Text("已连接"),
                ..ListRowItem::new(kind.label_zh(), None)
            },
        );
    }
}
