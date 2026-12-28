// SPDX-License-Identifier: MIT
//! Single Source of Truth (SSOT) pure-Rust system control, configuration, and telemetry
//! library for Lenovo TB520FU.
//!
//! Shared by `tb520fu-shell`, `tb520fu-settings`, `tb520fu-osk`, and CLI tools without
//! coupling to any GUI toolkit or shell rendering loop.

pub mod audio;
pub mod bluetooth;
pub mod config;
pub mod daemon;
pub mod default_apps;
pub mod journal;
pub mod niri_cfg;
pub mod osk_ime;
pub mod pogo_kb;
pub mod posture;
pub mod power_idle;
pub mod secret_store;
pub mod shell_prefs;
pub mod system_info;
pub mod wallpaper;
pub mod wifi;
