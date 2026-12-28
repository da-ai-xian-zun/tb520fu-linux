// SPDX-License-Identifier: MIT
use crate::model::Field;

pub(crate) const FIELDS: &[Field] = &[
    Field("power", "profile"),
    Field("power", "keep_awake"),
    Field("power", "keep_awake_persist"),
    Field("power", "lock_secs"),
    Field("power", "suspend_secs"),
];
