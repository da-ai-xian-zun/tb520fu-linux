// SPDX-License-Identifier: MIT
//! Read-only MCP (Model Context Protocol) server for the Lenovo Yoga Pad Pro 12.7 (TB520FU).
//!
//! Exposes tablet hardware and desktop status via stdio JSON-RPC 2.0 by calling read-only
//! interfaces in `tb520fu-sys`. Never listens on any network port.

pub mod protocol;

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use tb520fu_sys::{
    audio, bluetooth, config, daemon, niri_cfg, power_idle, shell_prefs, system_info, wifi,
};

pub const MAX_SUSPEND_LOG_ROWS: usize = 100;
pub const DEFAULT_SUSPEND_LOG_ROWS: usize = 20;

/// Skeleton descriptor for future opt-in write tools gated behind `--allow-write`.
#[derive(Debug, Clone, Copy)]
pub struct WriteToolSpec {
    pub name: &'static str,
    pub description: &'static str,
}

pub const ALLOWED_POWER_PROFILES: &[&str] = &["power-saver", "balanced", "performance"];

/// Reversible v2 write allowlist exposed only when `--allow-write` is enabled.
pub const WRITE_TOOL_ALLOWLIST: &[WriteToolSpec] = &[
    WriteToolSpec {
        name: "set_brightness",
        description: "设置平板内屏背光亮度百分比（1..=100 的整数），即时可逆。",
    },
    WriteToolSpec {
        name: "set_volume",
        description: "设置默认音频输出音量百分比（0..=100 的整数）及可选扬声器静音开关（muted），即时可逆。",
    },
    WriteToolSpec {
        name: "set_power_profile",
        description: "切换系统性能与功耗档位（仅允许 \"power-saver\" | \"balanced\" | \"performance\"）。",
    },
    WriteToolSpec {
        name: "set_high_refresh",
        description: "开启或关闭内屏动态 120Hz 高刷新率策略（false 锁定 60Hz 省电模式）。",
    },
    WriteToolSpec {
        name: "set_dnd",
        description: "开启或关闭桌面勿扰模式（专注免打扰），即时可逆。",
    },
];

/// High-risk operations permanently forbidden even when `--allow-write` is enabled.
pub const FORBIDDEN_WRITE_TOOLS: &[&str] = &[
    "power_off",
    "shutdown",
    "reboot",
    "reboot_android",
    "boot_android",
    "change_password",
    "set_password",
    "connect_wifi",
    "set_wifi_credentials",
    "forget_wifi",
    "set_charge_limit",
    "set_bypass_charge",
    "write_register",
    "flash_partition",
    "exec_shell",
    "run_command",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PowerStatusDto {
    pub battery_percent: u8,
    pub charging: bool,
    pub usb_online: bool,
    pub charge_limit_percent: u8,
    pub bypass_active: bool,
    pub battery_maintenance: Option<bool>,
    pub power_profile: String,
    pub power_watts: f32,
    pub battery_temp_c: f32,
    pub battery_health_pct: u8,
    pub skin_temp_c: Option<f32>,
    pub cpu_temp_c: Option<f32>,
    pub thermal_throttled: Option<bool>,
    pub pen_docked: bool,
    pub pen_charging: Option<bool>,
    pub pen_level: i32,
    pub daemon_reachable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExternalDisplayDto {
    pub name: String,
    pub enabled: bool,
    pub current_mode: String,
    pub position: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DisplayStatusDto {
    pub brightness_percent: Option<u8>,
    pub autobright_enabled: Option<bool>,
    pub ambient_lux: Option<f64>,
    pub hbm_level: Option<u8>,
    pub max_hbm_level: Option<u8>,
    pub hbm_throttled: Option<bool>,
    pub edr_active: Option<bool>,
    pub high_refresh_enabled: bool,
    pub dsi_refresh_hz: Option<f64>,
    pub dsi_current_mode: Option<String>,
    pub panel_powered_on: Option<bool>,
    pub dsi_scale: f64,
    pub dsi_hdr_enabled: bool,
    pub dsi_hdr_peak_nits: u16,
    pub external_output: Option<ExternalDisplayDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioEndpointDto {
    pub id: u32,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioStatusDto {
    pub output_volume_percent: u8,
    pub output_muted: bool,
    pub input_volume_percent: u8,
    pub input_muted: bool,
    pub outputs: Vec<AudioEndpointDto>,
    pub inputs: Vec<AudioEndpointDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveWifiDto {
    pub ssid: String,
    pub security: String,
    pub signal_percent: u8,
    pub ipv4: String,
    pub gateway: String,
    pub mac: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BluetoothConnectedDto {
    pub name: String,
    pub mac: String,
    pub kind: String,
    pub battery_percent: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetworkStatusDto {
    pub wifi_enabled: bool,
    pub wifi_active: Option<ActiveWifiDto>,
    pub wired_summary: Option<String>,
    pub bluetooth_enabled: bool,
    pub bluetooth_discovering: bool,
    pub bluetooth_connected_devices: Vec<BluetoothConnectedDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SuspendLogRowDto {
    pub started_at: String,
    pub duration: String,
    pub delta_capacity: String,
    pub average_power: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SuspendLogDto {
    pub limit: usize,
    pub count: usize,
    pub entries: Vec<SuspendLogRowDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SystemInfoDto {
    pub kernel: String,
    pub os_pretty: String,
    pub hostname: String,
    pub current_user: String,
    pub uptime: Option<String>,
    pub uptime_secs: Option<u64>,
    pub memory_total: String,
    pub memory_available_mib: Option<u64>,
    pub memory_total_mib: Option<u64>,
    pub root_storage: String,
    pub timezone: String,
    pub locale: String,
    pub ntp_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PowerTelemetryDto {
    pub realtime_watts: Option<f64>,
    pub signed_watts: Option<f64>,
    pub current_ma: Option<f64>,
    pub voltage_mv: Option<f64>,
    pub discharging: Option<bool>,
    pub skin_temp_c: Option<f32>,
    pub cpu_temp_c: Option<f32>,
    pub battery_temp_c: Option<f32>,
    pub thermal_throttled: Option<bool>,
    pub thermal_source: String,
    pub bypass_active: bool,
    pub charge_limit_percent: u8,
    pub power_profile: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LinkAndContainerStatusDto {
    pub usb_link_present: bool,
    pub usb_link_carrier: bool,
    pub usb_operstate: String,
    pub lan_mouse_active: Option<bool>,
    pub lan_mouse_enabled: Option<bool>,
    pub clipd_active: Option<bool>,
    pub clipd_enabled: Option<bool>,
    pub output_filter: String,
    pub peer_outputs: Vec<String>,
    pub waydroid_zui_unit_active: Option<bool>,
    pub waydroid_container_active: Option<bool>,
    pub waydroid_lxc_running: bool,
    pub zui_kmod_loaded: bool,
    pub dnd_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrightnessUpdateDto {
    pub brightness_percent: u8,
    pub autobright_enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VolumeUpdateDto {
    pub output_volume_percent: u8,
    pub output_muted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PowerProfileUpdateDto {
    pub power_profile: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HighRefreshUpdateDto {
    pub high_refresh_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DndUpdateDto {
    pub dnd_enabled: bool,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait SysBackend: Send + Sync {
    fn power_status(&self) -> BoxFuture<'_, Result<PowerStatusDto, String>>;
    fn power_telemetry(&self) -> BoxFuture<'_, Result<PowerTelemetryDto, String>>;
    fn display_status(&self) -> BoxFuture<'_, Result<DisplayStatusDto, String>>;
    fn audio_status(&self) -> BoxFuture<'_, Result<AudioStatusDto, String>>;
    fn network_status(&self) -> BoxFuture<'_, Result<NetworkStatusDto, String>>;
    fn link_and_container_status(&self) -> BoxFuture<'_, Result<LinkAndContainerStatusDto, String>>;
    fn suspend_log(&self, limit: usize) -> BoxFuture<'_, Result<SuspendLogDto, String>>;
    fn system_info(&self) -> BoxFuture<'_, Result<SystemInfoDto, String>>;

    fn set_brightness(&self, percent: u8) -> BoxFuture<'_, Result<BrightnessUpdateDto, String>>;
    fn set_volume(
        &self,
        percent: u8,
        muted: Option<bool>,
    ) -> BoxFuture<'_, Result<VolumeUpdateDto, String>>;
    fn set_power_profile(
        &self,
        profile: String,
    ) -> BoxFuture<'_, Result<PowerProfileUpdateDto, String>>;
    fn set_high_refresh(&self, enabled: bool) -> BoxFuture<'_, Result<HighRefreshUpdateDto, String>>;
    fn set_dnd(&self, enabled: bool) -> BoxFuture<'_, Result<DndUpdateDto, String>>;
}

/// Production backend delegating strictly to existing read functions in `tb520fu-sys`.
#[derive(Debug, Default)]
pub struct RealSysBackend;

impl SysBackend for RealSysBackend {
    fn power_status(&self) -> BoxFuture<'_, Result<PowerStatusDto, String>> {
        Box::pin(async move {
            let daemon_st = tokio::task::spawn_blocking(daemon::get_status)
                .await
                .map_err(|e| format!("join error: {e}"))?
                .ok();

            let fallback_cfg = if daemon_st.is_none() {
                Some(
                    tokio::task::spawn_blocking(config::load_or_migrate)
                        .await
                        .map_err(|e| format!("join error: {e}"))?,
                )
            } else {
                None
            };

            let charge_limit = daemon_st
                .as_ref()
                .map(|d| d.charge_limit)
                .or_else(|| fallback_cfg.as_ref().map(|c| c.hardware.charge_limit))
                .unwrap_or(90);

            let (bat, therm) = tokio::task::spawn_blocking(move || {
                (daemon::read_battery_snapshot(charge_limit), daemon::read_thermal_snapshot())
            })
            .await
            .map_err(|e| format!("join error: {e}"))?;

            let power_profile = if let Some(ref d) = daemon_st {
                d.power_profile.clone()
            } else if let Ok(sys_bus) = zbus::Connection::system().await {
                power_idle::get_power_profile(&sys_bus).await
            } else {
                fallback_cfg
                    .as_ref()
                    .map(|c| c.power.profile.clone())
                    .unwrap_or_else(|| "balanced".into())
            };

            let (pen_docked, pen_charging, pen_level) = if let Some(ref d) = daemon_st {
                (d.pen_docked, Some(d.pen_charging), d.pen_level)
            } else {
                let (docked, level) = tokio::task::spawn_blocking(daemon::read_pen_qi_sysfs)
                    .await
                    .map_err(|e| format!("join error: {e}"))?;
                (docked, None, level)
            };

            Ok(PowerStatusDto {
                battery_percent: bat.percent,
                charging: bat.charging,
                usb_online: bat.usb_online,
                charge_limit_percent: charge_limit,
                bypass_active: daemon_st
                    .as_ref()
                    .map(|d| d.bypass_active)
                    .unwrap_or(bat.bypass_active),
                battery_maintenance: daemon_st.as_ref().map(|d| d.battery_maintenance),
                power_profile,
                power_watts: bat.watts,
                battery_temp_c: bat.temp_c,
                battery_health_pct: bat.health_pct,
                skin_temp_c: daemon_st.as_ref().map(|d| d.skin_temp_c).or(therm.skin_temp_c),
                cpu_temp_c: daemon_st.as_ref().map(|d| d.cpu_temp_c).or(therm.cpu_temp_c),
                thermal_throttled: daemon_st.as_ref().map(|d| d.thermal_throttled).or(therm.thermal_throttled),
                pen_docked,
                pen_charging,
                pen_level,
                daemon_reachable: daemon_st.is_some(),
            })
        })
    }

    fn display_status(&self) -> BoxFuture<'_, Result<DisplayStatusDto, String>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(|| {
                let daemon_st = daemon::get_status().ok();
                let brightness_percent = daemon_st
                    .as_ref()
                    .map(|d| d.brightness_pct)
                    .or_else(daemon::read_backlight_pct_sysfs);
                let panel_powered_on = daemon::read_dsi_panel_dpms_on();
                let prefs = niri_cfg::load_managed_prefs();
                let niri_snap = niri_cfg::query_niri_outputs();

                DisplayStatusDto {
                    brightness_percent,
                    autobright_enabled: daemon_st.as_ref().map(|d| d.autobright),
                    ambient_lux: daemon_st.as_ref().map(|d| d.lux),
                    hbm_level: daemon_st.as_ref().map(|d| d.hbm),
                    max_hbm_level: daemon_st.as_ref().map(|d| d.max_hbm),
                    hbm_throttled: daemon_st.as_ref().map(|d| d.hbm_throttled),
                    edr_active: daemon_st.as_ref().map(|d| d.edr),
                    high_refresh_enabled: prefs.dsi_high_refresh,
                    dsi_refresh_hz: niri_snap.dsi_refresh_hz,
                    dsi_current_mode: niri_snap.dsi_current_mode,
                    panel_powered_on,
                    dsi_scale: niri_snap.dsi_scale,
                    dsi_hdr_enabled: prefs.dsi_hdr,
                    dsi_hdr_peak_nits: prefs.dsi_hdr_peak,
                    external_output: niri_snap.external.map(|ext| ExternalDisplayDto {
                        name: ext.name,
                        enabled: ext.enabled,
                        current_mode: ext.current_mode,
                        position: ext.pos,
                    }),
                }
            })
            .await
            .map_err(|e| format!("join error: {e}"))
        })
    }

    fn audio_status(&self) -> BoxFuture<'_, Result<AudioStatusDto, String>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(|| {
                let st = audio::get_audio_state();
                let levels = audio::read_default_levels();
                AudioStatusDto {
                    output_volume_percent: levels.out_vol_pct.unwrap_or(st.out_vol_pct),
                    output_muted: levels.out_muted.unwrap_or(st.out_muted),
                    input_volume_percent: levels.mic_vol_pct.unwrap_or(st.mic_vol_pct),
                    input_muted: levels.mic_muted.unwrap_or(st.mic_muted),
                    outputs: st
                        .sinks
                        .into_iter()
                        .map(|n| AudioEndpointDto {
                            id: n.id,
                            name: n.name,
                            is_default: n.is_default,
                        })
                        .collect(),
                    inputs: st
                        .sources
                        .into_iter()
                        .map(|n| AudioEndpointDto {
                            id: n.id,
                            name: n.name,
                            is_default: n.is_default,
                        })
                        .collect(),
                }
            })
            .await
            .map_err(|e| format!("join error: {e}"))
        })
    }

    fn network_status(&self) -> BoxFuture<'_, Result<NetworkStatusDto, String>> {
        Box::pin(async move {
            let sys_bus = zbus::Connection::system()
                .await
                .map_err(|e| format!("system D-Bus connection failed: {e}"))?;

            let pen_docked_lvl = tokio::task::spawn_blocking(|| {
                if let Ok(d) = daemon::get_status() {
                    if d.pen_docked && (0..=100).contains(&d.pen_level) {
                        return Some(d.pen_level as u8);
                    }
                    None
                } else {
                    let (docked, lvl) = daemon::read_pen_qi_sysfs();
                    if docked && (0..=100).contains(&lvl) {
                        Some(lvl as u8)
                    } else {
                        None
                    }
                }
            })
            .await
            .map_err(|e| format!("join error: {e}"))?;

            let wifi_st = wifi::get_wifi_state(&sys_bus).await;
            let bt_st = bluetooth::get_bt_state(&sys_bus, pen_docked_lvl).await;

            let connected = bt_st
                .paired
                .into_iter()
                .filter(|d| d.connected)
                .map(|d| BluetoothConnectedDto {
                    name: d.name,
                    mac: d.mac,
                    kind: d.kind_label,
                    battery_percent: d.battery,
                })
                .collect();

            Ok(NetworkStatusDto {
                wifi_enabled: wifi_st.enabled,
                wifi_active: wifi_st.active.map(|a| ActiveWifiDto {
                    ssid: a.ssid,
                    security: a.security,
                    signal_percent: a.signal,
                    ipv4: a.ip4,
                    gateway: a.gateway,
                    mac: a.mac,
                }),
                wired_summary: wifi_st.wired_summary,
                bluetooth_enabled: bt_st.enabled,
                bluetooth_discovering: bt_st.discovering,
                bluetooth_connected_devices: connected,
            })
        })
    }

    fn suspend_log(&self, limit: usize) -> BoxFuture<'_, Result<SuspendLogDto, String>> {
        Box::pin(async move {
            let rows = tokio::task::spawn_blocking(move || daemon::read_suspend_logs(limit))
                .await
                .map_err(|e| format!("join error: {e}"))?;
            let entries: Vec<SuspendLogRowDto> = rows
                .into_iter()
                .map(|r| SuspendLogRowDto {
                    started_at: r.started_at,
                    duration: r.duration,
                    delta_capacity: r.delta_cap,
                    average_power: r.avg_power,
                })
                .collect();
            Ok(SuspendLogDto {
                limit,
                count: entries.len(),
                entries,
            })
        })
    }

    fn power_telemetry(&self) -> BoxFuture<'_, Result<PowerTelemetryDto, String>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(|| {
                let rt = daemon::read_realtime_power_sysfs();
                let therm = daemon::read_thermal_snapshot();
                let daemon_st = daemon::get_status().ok();
                let cfg = config::load_or_migrate();
                let charge_limit = daemon_st.as_ref().map(|d| d.charge_limit).unwrap_or(cfg.hardware.charge_limit);
                let bat = daemon::read_battery_snapshot(charge_limit);
                PowerTelemetryDto {
                    realtime_watts: rt.map(|r| r.watts),
                    signed_watts: rt.map(|r| r.signed_watts),
                    current_ma: rt.map(|r| r.current_ma),
                    voltage_mv: rt.map(|r| r.voltage_mv),
                    discharging: rt.map(|r| r.discharging),
                    skin_temp_c: therm.skin_temp_c,
                    cpu_temp_c: therm.cpu_temp_c,
                    battery_temp_c: therm.battery_temp_c,
                    thermal_throttled: therm.thermal_throttled,
                    thermal_source: therm.source,
                    bypass_active: daemon_st.as_ref().map(|d| d.bypass_active).unwrap_or(bat.bypass_active),
                    charge_limit_percent: charge_limit,
                    power_profile: daemon_st.as_ref().map(|d| d.power_profile.clone()).unwrap_or(cfg.power.profile),
                }
            })
            .await
            .map_err(|e| format!("join error: {e}"))
        })
    }

    fn link_and_container_status(&self) -> BoxFuture<'_, Result<LinkAndContainerStatusDto, String>> {
        Box::pin(async move {
            let ses_bus = zbus::Connection::session().await.ok();
            let sys_bus = zbus::Connection::system().await.ok();
            let snap = system_info::get_link_and_container_status(ses_bus.as_ref(), sys_bus.as_ref()).await;
            let dnd_enabled = tokio::task::spawn_blocking(|| config::load_or_migrate().notifications.dnd)
                .await
                .map_err(|e| format!("join error: {e}"))?;
            Ok(LinkAndContainerStatusDto {
                usb_link_present: snap.usb_link_present,
                usb_link_carrier: snap.usb_link_carrier,
                usb_operstate: snap.usb_operstate,
                lan_mouse_active: snap.lan_mouse_active,
                lan_mouse_enabled: snap.lan_mouse_enabled,
                clipd_active: snap.clipd_active,
                clipd_enabled: snap.clipd_enabled,
                output_filter: snap.output_filter,
                peer_outputs: snap.peer_outputs,
                waydroid_zui_unit_active: snap.waydroid_zui_unit_active,
                waydroid_container_active: snap.waydroid_container_active,
                waydroid_lxc_running: snap.waydroid_lxc_running,
                zui_kmod_loaded: snap.zui_kmod_loaded,
                dnd_enabled,
            })
        })
    }

    fn system_info(&self) -> BoxFuture<'_, Result<SystemInfoDto, String>> {
        Box::pin(async move {
            let sys_bus = zbus::Connection::system()
                .await
                .map_err(|e| format!("system D-Bus connection failed: {e}"))?;
            let sum = system_info::get_system_summary(&sys_bus).await;
            let (uptime_secs, mem) = tokio::task::spawn_blocking(|| {
                (system_info::read_uptime_secs(), system_info::read_memory_snapshot())
            })
            .await
            .map_err(|e| format!("join error: {e}"))?;
            Ok(SystemInfoDto {
                kernel: sum.kernel,
                os_pretty: sum.os_pretty,
                hostname: sum.hostname,
                current_user: sum.current_user,
                uptime: uptime_secs.map(system_info::format_uptime_human),
                uptime_secs,
                memory_total: sum.ram_gb,
                memory_available_mib: mem.map(|m| m.available_mib()),
                memory_total_mib: mem.map(|m| m.total_mib()),
                root_storage: sum.storage_summary,
                timezone: sum.timezone,
                locale: sum.lang,
                ntp_enabled: sum.ntp_enabled,
            })
        })
    }

    fn set_brightness(&self, percent: u8) -> BoxFuture<'_, Result<BrightnessUpdateDto, String>> {
        Box::pin(async move {
            if !(1..=100).contains(&percent) {
                return Err(format!("brightness percent {percent} out of range 1..=100"));
            }
            let st = tokio::task::spawn_blocking(move || daemon::set_brightness(percent))
                .await
                .map_err(|e| format!("join error: {e}"))??;
            Ok(BrightnessUpdateDto {
                brightness_percent: st.brightness_pct,
                autobright_enabled: Some(st.autobright),
            })
        })
    }

    fn set_volume(&self, percent: u8, muted: Option<bool>) -> BoxFuture<'_, Result<VolumeUpdateDto, String>> {
        Box::pin(async move {
            if percent > 100 {
                return Err(format!("volume percent {percent} out of range 0..=100"));
            }
            tokio::task::spawn_blocking(move || {
                match muted {
                    Some(m) => {
                        audio::set_output_volume_raw(percent);
                        audio::set_output_mute(m);
                    }
                    None => audio::set_output_volume(percent),
                }
                let levels = audio::read_default_levels();
                Ok(VolumeUpdateDto {
                    output_volume_percent: levels.out_vol_pct.unwrap_or(percent),
                    output_muted: levels.out_muted.unwrap_or(muted.unwrap_or(false)),
                })
            })
            .await
            .map_err(|e| format!("join error: {e}"))?
        })
    }

    fn set_power_profile(&self, profile: String) -> BoxFuture<'_, Result<PowerProfileUpdateDto, String>> {
        Box::pin(async move {
            if !ALLOWED_POWER_PROFILES.contains(&profile.as_str()) {
                return Err(format!("unsupported power profile '{profile}'"));
            }
            let applied = if let Ok(sys_bus) = zbus::Connection::system().await {
                power_idle::set_power_profile(&sys_bus, &profile).await
            } else {
                let p2 = profile.clone();
                tokio::task::spawn_blocking(move || daemon::set_power_profile(&p2).is_ok())
                    .await
                    .map_err(|e| format!("join error: {e}"))?
            };
            if !applied {
                return Err(format!("failed to apply power profile '{profile}'"));
            }
            let p_cfg = profile.clone();
            let _ = tokio::task::spawn_blocking(move || {
                config::mutate(|c| c.power.profile = p_cfg)
            })
            .await;
            Ok(PowerProfileUpdateDto { power_profile: profile })
        })
    }

    fn set_high_refresh(&self, enabled: bool) -> BoxFuture<'_, Result<HighRefreshUpdateDto, String>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let prev = config::load_or_migrate();
                let next = config::mutate(|c| c.display.high_refresh = enabled)?;
                config::reconcile_downstream(Some(&prev), &next);
                Ok(HighRefreshUpdateDto {
                    high_refresh_enabled: next.display.high_refresh,
                })
            })
            .await
            .map_err(|e| format!("join error: {e}"))?
        })
    }

    fn set_dnd(&self, enabled: bool) -> BoxFuture<'_, Result<DndUpdateDto, String>> {
        Box::pin(async move {
            if let Ok(ses_bus) = zbus::Connection::session().await {
                let val_js = if enabled { "true" } else { "false" };
                if shell_prefs::set_shell_pref(&ses_bus, "dnd", val_js).await {
                    return Ok(DndUpdateDto { dnd_enabled: enabled });
                }
            }
            let next = tokio::task::spawn_blocking(move || {
                config::mutate(|c| c.notifications.dnd = enabled)
            })
            .await
            .map_err(|e| format!("join error: {e}"))??;
            Ok(DndUpdateDto { dnd_enabled: next.notifications.dnd })
        })
    }
}
