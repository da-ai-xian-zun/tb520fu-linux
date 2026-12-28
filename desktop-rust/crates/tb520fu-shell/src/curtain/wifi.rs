// SPDX-License-Identifier: MIT
use super::connectivity::{PASSWORD, ROW};
use super::*;
use tb520fu_ui::svg_icons::wifi_icon_for_signal;

pub(super) struct WifiRows<'a> {
    pub sys: &'a SysSnapshot,
    pub link: &'a WifiLinkState,
    pub editing: Option<&'a str>,
    pub password: &'a str,
    pub interactive: bool,
}

impl WifiRows<'_> {
    pub fn draw(
        &self,
        ui: &mut Scope<'_>,
        list: RectF,
        offset: f32,
    ) -> Option<(i32, i32, i32, i32)> {
        let mut caret = None;
        let mut y = list.y - offset;
        for net in &self.sys.wifi_list {
            if y >= list.y + list.h {
                break;
            }
            let row = RectF::new(list.x, y + 2.0, list.w, ROW - 4.0);
            y += ROW;
            let editing = self.editing == Some(net.ssid.as_str());
            if y > list.y {
                let failed =
                    matches!(self.link, WifiLinkState::Failed { ssid } if ssid == &net.ssid);
                let connecting = self.link.connecting_ssid() == Some(net.ssid.as_str());
                let value;
                let status = if net.active && self.link.is_connected() {
                    "已连接"
                } else if failed {
                    "连接失败"
                } else if connecting {
                    "连接中"
                } else {
                    let prefix = if net.saved {
                        "已保存 · "
                    } else if net.secured {
                        "加密 · "
                    } else {
                        ""
                    };
                    value = format!("{prefix}{}%", net.signal);
                    &value
                };
                let icon = if failed {
                    "wifi_alert"
                } else if connecting {
                    "wifi_connecting"
                } else {
                    wifi_icon_for_signal(net.signal)
                };
                let hit = RowId::new(&net.ssid)
                    .filter(|_| self.interactive)
                    .map(|ssid| CcHit::WifiSelect {
                        ssid,
                        secured: net.secured,
                        saved: net.saved,
                        active: net.active,
                    });
                ui.list_row_item(
                    row,
                    ListRowItem {
                        leading: Some(RowLeading::Icon(icon)),
                        title: &net.ssid,
                        subtitle: None,
                        trailing: RowTrailing::Text(status),
                        pressed: editing || net.active,
                        hit,
                    },
                );
            }
            if editing {
                let mut field = RectF::new(list.x, y + 3.0, list.w, PASSWORD - 6.0);
                y += PASSWORD;
                let submit = field.cut_right(66.0, 8.0);
                let masked = "•".repeat(self.password.chars().count());
                caret = ui
                    .inline_text_field_with_caret(
                        field,
                        InlineTextField {
                            icon: Some("lock"),
                            placeholder: "密码",
                            value: &masked,
                            cursor: masked.len(),
                            preedit: None,
                            focused: true,
                            hit: self.interactive.then_some(CcHit::WifiPasswordInput),
                            clear_hit: self.interactive.then_some(CcHit::WifiClear),
                        },
                    )
                    .map(|r| {
                        (
                            r.x.round() as i32,
                            r.y.round() as i32,
                            2,
                            r.h.round() as i32,
                        )
                    });
                ui.canvas.fill_round_rect(submit, 18.0, ui.pal.acc);
                ui.text.draw_in_rect(
                    ui.canvas,
                    "连接",
                    submit,
                    13.0,
                    FontWeight::SemiBold,
                    ui.pal.pill_fill,
                    Align::Center,
                );
                if self.interactive && !self.password.trim().is_empty() {
                    ui.register_hit(submit, CcHit::WifiSubmitPassword);
                }
            }
        }
        caret
    }
}
