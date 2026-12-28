// SPDX-License-Identifier: MIT
use crate::model::Field;

pub(crate) const FIELDS: &[Field] = &[
    Field("input", "tp_tap"),
    Field("input", "tp_natural_scroll"),
    Field("input", "tp_speed_pct"),
    Field("input", "kb_caps_ctrl"),
    Field("input", "ime_trigger"),
    Field("input", "pen_corners"),
    Field("input", "pen_orb"),
    Field("input", "pen_slot_action"),
    Field("input", "corner_left"),
    Field("input", "corner_right"),
];
