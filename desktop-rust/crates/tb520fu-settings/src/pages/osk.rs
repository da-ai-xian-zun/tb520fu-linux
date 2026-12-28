// SPDX-License-Identifier: MIT
use crate::model::Field;

pub(crate) const FIELDS: &[Field] = &[
    Field("osk", "mode"),
    Field("osk", "height_scale"),
    Field("osk", "sound_on"),
    Field("osk", "sound"),
    Field("osk", "sound_volume"),
    Field("osk", "haptic_level"),
    Field("osk", "bubble"),
    Field("osk", "flick"),
    Field("osk", "cursor_swipe"),
    Field("osk", "tap_glow"),
    Field("osk", "sym_lock"),
    Field("osk", "float_x"),
    Field("osk", "float_y"),
    Field("osk", "pinned"),
    Field("osk", "recent_emoji"),
];
