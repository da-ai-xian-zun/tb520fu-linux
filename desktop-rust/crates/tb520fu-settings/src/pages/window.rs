// SPDX-License-Identifier: MIT
use crate::model::Field;

pub(crate) const FIELDS: &[Field] = &[
    Field("window", "width_presets"),
    Field("window", "aspect_locked_presets"),
    Field("window", "center_focused_column"),
    Field("window", "launch_mode"),
    Field("window", "gaps"),
    Field("window", "outer_flush"),
    Field("window", "corner_radius"),
    Field("window", "focus_ring"),
    Field("window", "border_width"),
    Field("window", "border_color"),
    Field("window", "animation_speed"),
];
