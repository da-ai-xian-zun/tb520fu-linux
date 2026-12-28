// SPDX-License-Identifier: MIT
use crate::model::Field;

pub(crate) const FIELDS: &[Field] = &[
    Field("topbar", "show_power_w"),
    Field("topbar", "show_netspeed"),
    Field("topbar", "show_seconds"),
    Field("topbar", "show_battery_pct"),
    Field("topbar", "tray_collapse"),
];
