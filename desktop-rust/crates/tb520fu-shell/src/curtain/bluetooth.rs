// SPDX-License-Identifier: MIT
use super::connectivity::ROW;
use super::*;
use crate::sys_state::BtPeripheral;

pub(super) fn rows(
    ui: &mut Scope<'_>,
    list: RectF,
    devices: &[BtPeripheral],
    offset: f32,
    interactive: bool,
) {
    for (i, dev) in devices.iter().enumerate() {
        let row = RectF::new(
            list.x,
            list.y + ROW * i as f32 - offset + 2.0,
            list.w,
            ROW - 4.0,
        );
        if row.intersect(list).is_none() {
            continue;
        }
        let dock = dev.mac == "QI:PEN";
        let battery;
        let status = if dev.connected {
            let state = if dock { "磁吸" } else { "已连接" };
            if let Some(pct) = dev.battery_pct {
                battery = format!("{state} · {pct}%");
                &battery
            } else {
                state
            }
        } else if dev.paired {
            "已配对"
        } else {
            "配对"
        };
        let hit = RowId::new(&dev.mac)
            .filter(|_| interactive && !dock)
            .map(|mac| CcHit::BtDevice {
                mac,
                connected: dev.connected,
                paired: dev.paired,
            });
        ui.list_row_item(
            row,
            ListRowItem {
                title: &dev.name,
                leading: Some(RowLeading::Icon(dev.kind.icon_name())),
                subtitle: None,
                trailing: RowTrailing::Text(status),
                hit,
                pressed: dev.connected && !dock,
            },
        );
        if dev.connected && dev.battery_pct.is_some_and(|p| p <= 20) {
            ui.canvas
                .fill_round_rect(row.align_box(5.0, 5.0, 1.0, 0.5), 2.5, ui.pal.warn);
        }
    }
}

pub(super) fn build_bt_drawer_items(sys: &SysSnapshot) -> Vec<crate::sys_state::BtPeripheral> {
    let mut list: Vec<crate::sys_state::BtPeripheral> =
        Vec::with_capacity(sys.bt_peripherals.len() + 1);
    for d in &sys.bt_peripherals {
        let mut item = d.clone();
        if item.official_pen && sys.pen_docked && sys.pen_pct >= 0 {
            item.battery_pct = Some(sys.pen_pct.clamp(0, 100) as u8);
            item.charging = sys.pen_charging;
        }
        list.push(item);
    }
    list.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| b.paired.cmp(&a.paired))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.name.cmp(&b.name))
    });
    if sys.pen_docked && !list.iter().any(|d| d.official_pen) {
        list.push(crate::sys_state::BtPeripheral {
            name: "Lenovo Tab Pen Pro".into(),
            mac: "QI:PEN".into(),
            kind: crate::sys_state::BtDevKind::Stylus,
            battery_pct: (sys.pen_pct >= 0).then_some(sys.pen_pct.clamp(0, 100) as u8),
            official_pen: true,
            paired: true,
            connected: true,
            charging: sys.pen_charging,
        });
    }
    list
}
