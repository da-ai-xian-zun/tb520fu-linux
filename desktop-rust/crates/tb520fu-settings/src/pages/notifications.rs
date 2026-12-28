// SPDX-License-Identifier: MIT
use crate::model::Field;

pub(crate) const FIELDS: &[Field] = &[
    Field("notifications", "dnd"),
    Field("notifications", "dnd_fullscreen"),
    Field("notifications", "dnd_schedule_enabled"),
    Field("notifications", "dnd_start"),
    Field("notifications", "dnd_end"),
    Field("notifications", "lock_notif_mode"),
    Field("notifications", "banner_timeout_ms"),
    Field("notifications", "seen_apps"),
    Field("notifications", "muted_apps"),
];
