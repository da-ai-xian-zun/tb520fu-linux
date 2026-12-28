// SPDX-License-Identifier: MIT
use crate::model::Field;

pub(crate) const FIELDS: &[Field] = &[
    Field("display", "scale"),
    Field("display", "hdr"),
    Field("display", "hdr_peak_nits"),
    Field("display", "high_refresh"),
    Field("display", "auto_rotate"),
    Field("display", "night_light"),
    Field("display", "reading_mode"),
    Field("display", "ext_name"),
    Field("display", "ext_enabled"),
    Field("display", "ext_mode"),
    Field("display", "ext_position"),
];
