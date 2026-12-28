// SPDX-License-Identifier: MIT
use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::time::Duration;

use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

/// Explicit Wi-Fi link lifecycle state eliminating `(wifi_on, wifi_ssid)` boolean conflation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum WifiLinkState {
    #[default]
    RadioOff,
    Disconnected,
    Connecting {
        ssid: String,
        signal: u8,
    },
    Connected {
        ssid: String,
        signal: u8,
    },
    Failed {
        ssid: String,
    },
}

impl WifiLinkState {
    pub fn is_radio_on(&self) -> bool {
        !matches!(self, Self::RadioOff)
    }

    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    pub fn is_connecting(&self) -> bool {
        matches!(self, Self::Connecting { .. })
    }

    pub fn connected_ssid(&self) -> &str {
        match self {
            Self::Connected { ssid, .. } => ssid.as_str(),
            _ => "",
        }
    }

    pub fn connecting_ssid(&self) -> Option<&str> {
        match self {
            Self::Connecting { ssid, .. } if !ssid.is_empty() => Some(ssid.as_str()),
            _ => None,
        }
    }

    pub fn signal_pct(&self) -> u8 {
        match self {
            Self::Connected { signal, .. } | Self::Connecting { signal, .. } => *signal,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WiredKind {
    UsbTether,
    DockEthernet,
}

impl WiredKind {
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::UsbTether => "USB 共享网络",
            Self::DockEthernet => "有线拓展坞以太网",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum WiredLinkState {
    #[default]
    Disconnected,
    Connected {
        iface: String,
        kind: WiredKind,
        ip4: String,
    },
}

impl WiredLinkState {
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }
}

/// Classification of incoming NetworkManager D-Bus signals so `Device.Statistics` (`RxBytes`/`TxBytes`
/// 1 Hz traffic counters) and background neighbor AP RSSI noise never trigger full D-Bus waterfalls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NmSignalRelevance {
    Ignore,
    SettingsChanged,
    AccessPointChanged,
    CoreStateChanged,
}

pub fn classify_nm_signal(msg: &zbus::Message, active_ap_path: &str) -> NmSignalRelevance {
    let hdr = msg.header();
    let path = hdr.path().map(|p| p.as_str()).unwrap_or("");
    let member = hdr.member().map(|m| m.as_str()).unwrap_or("");
    if path.is_empty() {
        return NmSignalRelevance::Ignore;
    }
    // Check `PropertiesChanged` payload interface first: `Device.Statistics` updates every second
    // on the `/org/freedesktop/NetworkManager/Devices/<N>` path and MUST be dropped in O(1)!
    if member == "PropertiesChanged" {
        if let Ok((iface, changed, _invalidated)) = msg
            .body()
            .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
        {
            if iface == "org.freedesktop.NetworkManager.Device.Statistics" {
                return NmSignalRelevance::Ignore;
            }
            if iface == "org.freedesktop.NetworkManager.AccessPoint" {
                if !active_ap_path.is_empty() && active_ap_path != "/" && path == active_ap_path {
                    if changed.contains_key("Strength") || changed.contains_key("Ssid") {
                        return NmSignalRelevance::CoreStateChanged;
                    }
                }
                return NmSignalRelevance::AccessPointChanged;
            }
            if iface.starts_with("org.freedesktop.NetworkManager.Settings") {
                return NmSignalRelevance::SettingsChanged;
            }
        }
    }
    if path.starts_with("/org/freedesktop/NetworkManager/Settings") {
        return NmSignalRelevance::SettingsChanged;
    }
    if path.starts_with("/org/freedesktop/NetworkManager/AccessPoint/") {
        if !active_ap_path.is_empty() && active_ap_path != "/" && path == active_ap_path {
            return NmSignalRelevance::CoreStateChanged;
        }
        return NmSignalRelevance::AccessPointChanged;
    }
    NmSignalRelevance::CoreStateChanged
}

/// Pure, deterministic NetworkManager Wi-Fi link classifier:
/// - `Connected` STRICTLY requires `dev_state == 100 (NM_DEVICE_STATE_ACTIVATED)` AND a live
///   non-root `active_ap_path` (`!= "/"`). When a hotspot powers off, `wpa_supplicant` immediately
///   clears `ActiveAccessPoint` to `"/"` even while NM holds `dev_state == 100` for its 15-second
///   roaming link-timeout grace window — dropping out of `Connected` immediately (<200 ms)!
/// - During `dev_state` `40..=90` (`PREPARE..=SECONDARIES`), NM sets `ActiveAccessPoint` to the
///   candidate AP being associated; this MUST classify as `Connecting`, NEVER `Connected`!
pub fn classify_wifi_device_state(
    enabled: bool,
    dev_state: u32,
    active_ap_path: &str,
    ap_ssid: &str,
    ap_signal: u8,
    active_conn_id: &str,
) -> WifiLinkState {
    if !enabled {
        return WifiLinkState::RadioOff;
    }
    let has_live_ap = !active_ap_path.is_empty() && active_ap_path != "/";
    let target_ssid = if !ap_ssid.trim().is_empty() {
        ap_ssid.trim().to_string()
    } else {
        active_conn_id.trim().to_string()
    };

    match dev_state {
        100 => {
            if has_live_ap && !target_ssid.is_empty() {
                WifiLinkState::Connected {
                    ssid: target_ssid,
                    signal: ap_signal,
                }
            } else if !target_ssid.is_empty() {
                // `wpa_supplicant` lost the BSS (`ActiveAccessPoint == "/"`), NM is in 15s roaming grace
                WifiLinkState::Connecting {
                    ssid: target_ssid,
                    signal: 0,
                }
            } else {
                WifiLinkState::Disconnected
            }
        }
        40..=90 => WifiLinkState::Connecting {
            ssid: target_ssid,
            signal: if has_live_ap { ap_signal } else { 0 },
        },
        120 => {
            if target_ssid.is_empty() {
                WifiLinkState::Disconnected
            } else {
                WifiLinkState::Failed { ssid: target_ssid }
            }
        }
        _ => WifiLinkState::Disconnected,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiAp {
    pub ssid: String,
    pub strength: u8,
    pub secure: bool,
    pub security_label: String,
    pub in_use: bool,
    pub saved: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WifiConnectionDetail {
    pub ssid: String,
    pub security: String,
    pub signal: u8,
    pub ip4: String,
    pub gateway: String,
    pub mac: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WifiState {
    pub enabled: bool,
    pub link: WifiLinkState,
    pub wired: WiredLinkState,
    pub active: Option<WifiConnectionDetail>,
    pub wired_summary: Option<String>,
    pub networks: Vec<WifiAp>,
}

impl WifiState {
    /// Returns networks suitable for the shell Control Center list: active AP first (if any),
    /// followed by saved/strongest APs, truncated to `max_len`.
    pub fn shell_networks(&self, max_len: usize) -> Vec<WifiAp> {
        let mut out = Vec::with_capacity(self.networks.len() + 1);
        if let Some(act) = &self.active {
            if !act.ssid.is_empty() {
                let secure = !act.security.starts_with("开放");
                out.push(WifiAp {
                    ssid: act.ssid.clone(),
                    strength: act.signal,
                    secure,
                    security_label: act.security.clone(),
                    in_use: true,
                    saved: true,
                });
            }
        }
        for ap in &self.networks {
            if !out.iter().any(|x| x.ssid == ap.ssid) {
                out.push(ap.clone());
            }
        }
        out.sort_by(|a, b| {
            b.in_use
                .cmp(&a.in_use)
                .then_with(|| b.saved.cmp(&a.saved))
                .then_with(|| b.strength.cmp(&a.strength))
                .then_with(|| a.ssid.cmp(&b.ssid))
        });
        out.truncate(max_len);
        out
    }
}

/// Decode NetworkManager `AccessPoint.Ssid` (`ay`) into a trimmed UTF-8 string.
pub fn decode_ssid_bytes(val: &OwnedValue) -> String {
    let v: &Value<'_> = val;
    if let Value::Array(arr) = v {
        let mut bytes = Vec::with_capacity(arr.len());
        for elem in arr.iter() {
            if let Ok(b) = u8::try_from(elem) {
                bytes.push(b);
            }
        }
        return String::from_utf8_lossy(&bytes).trim().to_string();
    }
    if let Ok(bytes) = Vec::<u8>::try_from(val.clone()) {
        return String::from_utf8_lossy(&bytes).trim().to_string();
    }
    String::new()
}

/// Convert NetworkManager `Flags` / `WpaFlags` / `RsnFlags` bitmasks into `(secure, label)`.
pub fn format_ap_security_label(flags: u32, wpa_flags: u32, rsn_flags: u32) -> (bool, String) {
    const NM_802_11_AP_FLAGS_PRIVACY: u32 = 0x0000_0001;
    const NM_802_11_AP_SEC_KEY_MGMT_PSK: u32 = 0x0000_0100;
    const NM_802_11_AP_SEC_KEY_MGMT_802_1X: u32 = 0x0000_0200;
    const NM_802_11_AP_SEC_KEY_MGMT_SAE: u32 = 0x0000_0400;
    const NM_802_11_AP_SEC_KEY_MGMT_OWE: u32 = 0x0000_0800;
    const NM_802_11_AP_SEC_KEY_MGMT_OWE_TM: u32 = 0x0000_1000;
    const NM_802_11_AP_SEC_KEY_MGMT_EAP_SUITE_B_192: u32 = 0x0000_2000;
    const CREDENTIAL_KEY_MGMT: u32 = NM_802_11_AP_SEC_KEY_MGMT_PSK
        | NM_802_11_AP_SEC_KEY_MGMT_802_1X
        | NM_802_11_AP_SEC_KEY_MGMT_SAE
        | NM_802_11_AP_SEC_KEY_MGMT_EAP_SUITE_B_192;

    let has_owe = (rsn_flags & (NM_802_11_AP_SEC_KEY_MGMT_OWE | NM_802_11_AP_SEC_KEY_MGMT_OWE_TM)) != 0;
    if wpa_flags == 0 && has_owe && (rsn_flags & CREDENTIAL_KEY_MGMT) == 0 {
        return (false, "开放 (OWE)".into());
    }

    let secure = (flags & NM_802_11_AP_FLAGS_PRIVACY) != 0 || wpa_flags != 0 || rsn_flags != 0;
    if !secure {
        return (false, "开放".into());
    }
    let has_8021x = ((rsn_flags | wpa_flags) & NM_802_11_AP_SEC_KEY_MGMT_802_1X) != 0;
    let has_suite_b = (rsn_flags & NM_802_11_AP_SEC_KEY_MGMT_EAP_SUITE_B_192) != 0;
    let has_sae = (rsn_flags & NM_802_11_AP_SEC_KEY_MGMT_SAE) != 0;
    let has_rsn_psk = (rsn_flags & NM_802_11_AP_SEC_KEY_MGMT_PSK) != 0;
    let label = if has_8021x {
        "WPA2/WPA3 企业"
    } else if has_suite_b {
        "WPA3 企业"
    } else if has_sae && has_rsn_psk {
        "WPA2 / WPA3"
    } else if has_sae {
        "WPA3"
    } else if rsn_flags != 0 {
        "WPA2"
    } else if wpa_flags != 0 {
        "WPA"
    } else {
        "WEP"
    };
    (true, label.into())
}

async fn nm_get_all_props(
    sys_bus: &zbus::Connection,
    path: &str,
    iface: &str,
) -> Option<HashMap<String, OwnedValue>> {
    sys_bus
        .call_method(
            Some("org.freedesktop.NetworkManager"),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &(iface,),
        )
        .await
        .ok()?
        .body()
        .deserialize::<HashMap<String, OwnedValue>>()
        .ok()
}

fn extract_first_ipv4(addr_data_val: &OwnedValue) -> String {
    let v: &Value<'_> = addr_data_val;
    if let Value::Array(arr) = v {
        for item in arr.iter() {
            if let Value::Dict(dict) = item {
                for (k, val) in dict.iter() {
                    if <&str>::try_from(k).ok() == Some("address") {
                        let inner = match val {
                            Value::Value(boxed) => boxed.as_ref(),
                            other => other,
                        };
                        if let Ok(ip) = <&str>::try_from(inner) {
                            let trimmed = ip.trim();
                            if !trimmed.is_empty() {
                                return trimmed.to_string();
                            }
                        }
                    }
                }
            }
        }
    }
    String::new()
}

async fn read_ip4_config(sys_bus: &zbus::Connection, ip4_path: &str) -> (String, String) {
    if ip4_path.is_empty() || ip4_path == "/" {
        return (String::new(), String::new());
    }
    let Some(props) = nm_get_all_props(
        sys_bus,
        ip4_path,
        "org.freedesktop.NetworkManager.IP4Config",
    )
    .await
    else {
        return (String::new(), String::new());
    };
    let ip4 = props
        .get("AddressData")
        .map(extract_first_ipv4)
        .unwrap_or_default();
    let gw = props
        .get("Gateway")
        .and_then(|v| <&str>::try_from(v).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    (ip4, gw)
}

async fn read_active_conn_id(sys_bus: &zbus::Connection, ac_path: &str) -> String {
    if ac_path.is_empty() || ac_path == "/" {
        return String::new();
    }
    nm_get_prop(
        sys_bus,
        ac_path,
        "org.freedesktop.NetworkManager.Connection.Active",
        "Id",
    )
    .await
    .and_then(|v| String::try_from(v).ok())
    .map(|s| s.trim().to_string())
    .unwrap_or_default()
}

async fn fetch_saved_ssids(conn: &zbus::Connection) -> HashSet<String> {
    let mut saved = HashSet::new();
    let Ok(reply) = conn
        .call_method(
            Some("org.freedesktop.NetworkManager"),
            "/org/freedesktop/NetworkManager/Settings",
            Some("org.freedesktop.NetworkManager.Settings"),
            "ListConnections",
            &(),
        )
        .await
    else {
        return saved;
    };
    let Ok(paths) = reply.body().deserialize::<Vec<OwnedObjectPath>>() else {
        return saved;
    };
    for p in paths.into_iter().take(64) {
        let Ok(r) = conn
            .call_method(
                Some("org.freedesktop.NetworkManager"),
                p.as_str(),
                Some("org.freedesktop.NetworkManager.Settings.Connection"),
                "GetSettings",
                &(),
            )
            .await
        else {
            continue;
        };
        type SettingsMap = HashMap<String, HashMap<String, OwnedValue>>;
        let Ok(map) = r.body().deserialize::<SettingsMap>() else {
            continue;
        };
        if let Some(w) = map.get("802-11-wireless") {
            if let Some(ssid_val) = w.get("ssid") {
                let s = decode_ssid_bytes(ssid_val);
                if !s.is_empty() {
                    saved.insert(s);
                }
            }
        }
        if let Some(c) = map.get("connection") {
            let is_wifi = c
                .get("type")
                .and_then(|v| <&str>::try_from(v).ok())
                .is_some_and(|t| t == "802-11-wireless");
            if is_wifi {
                if let Some(id) = c.get("id").and_then(|v| <&str>::try_from(v).ok()) {
                    let s = id.trim();
                    if !s.is_empty() {
                        saved.insert(s.to_string());
                    }
                }
            }
        }
    }
    saved
}

/// Pure 0-fork NetworkManager D-Bus Wi-Fi + Ethernet telemetry query shared by both
/// `tb520fu-shell` (`include_wired = false`) and `tb520fu-settings` (`include_wired = true`).
pub async fn get_wifi_state_cached(
    sys_bus: &zbus::Connection,
    cached_wifi_dev: &mut Option<OwnedObjectPath>,
    include_wired: bool,
) -> WifiState {
    let enabled = nm_get_prop(
        sys_bus,
        "/org/freedesktop/NetworkManager",
        "org.freedesktop.NetworkManager",
        "WirelessEnabled",
    )
    .await
    .and_then(|v| bool::try_from(v).ok())
    .unwrap_or(false);

    struct WifiDevMeta {
        path: OwnedObjectPath,
        state: u32,
        hwaddr: String,
        ip4_path: String,
        active_conn_path: String,
    }

    let mut wired_summary: Option<String> = None;
    let mut wifi_meta: Option<WifiDevMeta> = None;

    // Fast path when wired summary isn't needed and we already cached the Wi-Fi device path.
    if !include_wired && enabled {
        if let Some(ref cached) = *cached_wifi_dev {
            if let Some(props) = nm_get_all_props(
                sys_bus,
                cached.as_str(),
                "org.freedesktop.NetworkManager.Device",
            )
            .await
            {
                let dt = props
                    .get("DeviceType")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                if dt == 2 {
                    wifi_meta = Some(WifiDevMeta {
                        path: cached.clone(),
                        state: props
                            .get("State")
                            .and_then(|v| u32::try_from(v).ok())
                            .unwrap_or(0),
                        hwaddr: props
                            .get("HwAddress")
                            .and_then(|v| <&str>::try_from(v).ok())
                            .unwrap_or("")
                            .to_string(),
                        ip4_path: props
                            .get("Ip4Config")
                            .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
                            .map(|o| o.to_string())
                            .unwrap_or_default(),
                        active_conn_path: props
                            .get("ActiveConnection")
                            .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
                            .map(|o| o.to_string())
                            .unwrap_or_default(),
                    });
                } else {
                    *cached_wifi_dev = None;
                }
            } else {
                *cached_wifi_dev = None;
            }
        }
    }

    if include_wired || (enabled && wifi_meta.is_none()) {
        if let Ok(reply) = sys_bus
            .call_method(
                Some("org.freedesktop.NetworkManager"),
                "/org/freedesktop/NetworkManager",
                Some("org.freedesktop.NetworkManager"),
                "GetDevices",
                &(),
            )
            .await
        {
            if let Ok(devs) = reply.body().deserialize::<Vec<OwnedObjectPath>>() {
                for dev in devs {
                    let Some(props) = nm_get_all_props(
                        sys_bus,
                        dev.as_str(),
                        "org.freedesktop.NetworkManager.Device",
                    )
                    .await
                    else {
                        continue;
                    };
                    let dt = props
                        .get("DeviceType")
                        .and_then(|v| u32::try_from(v).ok())
                        .unwrap_or(0);
                    let state = props
                        .get("State")
                        .and_then(|v| u32::try_from(v).ok())
                        .unwrap_or(0);
                    // NM_DEVICE_TYPE_ETHERNET == 1, NM_DEVICE_STATE_ACTIVATED == 100
                    if include_wired && wired_summary.is_none() && dt == 1 && state == 100 {
                        let iface = props
                            .get("Interface")
                            .and_then(|v| <&str>::try_from(v).ok())
                            .unwrap_or("")
                            .trim();
                        if !iface.is_empty() {
                            let ip4_path = props
                                .get("Ip4Config")
                                .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
                                .map(|o| o.to_string())
                                .unwrap_or_default();
                            let ac_path = props
                                .get("ActiveConnection")
                                .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
                                .map(|o| o.to_string())
                                .unwrap_or_default();
                            let (ip, _) = read_ip4_config(sys_bus, &ip4_path).await;
                            let conn = read_active_conn_id(sys_bus, &ac_path).await;
                            let kind = if iface.starts_with("usb")
                                || conn.to_ascii_lowercase().contains("usb")
                            {
                                "USB 共享网络"
                            } else {
                                "有线拓展坞以太网"
                            };
                            wired_summary = Some(if ip.is_empty() {
                                format!("{kind} ({iface}) 已连接")
                            } else {
                                format!("{kind} ({iface}) · IP {ip}")
                            });
                        }
                    }
                    // NM_DEVICE_TYPE_WIFI == 2
                    if wifi_meta.is_none() && dt == 2 {
                        *cached_wifi_dev = Some(dev.clone());
                        wifi_meta = Some(WifiDevMeta {
                            path: dev,
                            state,
                            hwaddr: props
                                .get("HwAddress")
                                .and_then(|v| <&str>::try_from(v).ok())
                                .unwrap_or("")
                                .to_string(),
                            ip4_path: props
                                .get("Ip4Config")
                                .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
                                .map(|o| o.to_string())
                                .unwrap_or_default(),
                            active_conn_path: props
                                .get("ActiveConnection")
                                .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
                                .map(|o| o.to_string())
                                .unwrap_or_default(),
                        });
                    }
                }
            }
        }
    }

    if !enabled {
        let wired = parse_wired_summary_to_state(wired_summary.as_deref());
        return WifiState {
            enabled: false,
            link: WifiLinkState::RadioOff,
            wired,
            active: None,
            wired_summary,
            networks: Vec::new(),
        };
    }

    let saved = fetch_saved_ssids(sys_bus).await;
    let mut active_ap_path = String::new();
    let mut active_ap_ssid = String::new();
    let mut active_ap_sig = 0u8;
    let mut active_ap_sec = "WPA2/WPA3".to_string();
    let mut by_ssid: HashMap<String, WifiAp> = HashMap::new();
    let mut active: Option<WifiConnectionDetail> = None;
    let mut link = WifiLinkState::Disconnected;

    if let Some(meta) = wifi_meta {
        let is_activated = meta.state == 100;
        if let Some(wprops) = nm_get_all_props(
            sys_bus,
            meta.path.as_str(),
            "org.freedesktop.NetworkManager.Device.Wireless",
        )
        .await
        {
            active_ap_path = wprops
                .get("ActiveAccessPoint")
                .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
                .map(|o| o.to_string())
                .unwrap_or_default();

            let ap_paths: Vec<String> = wprops
                .get("AccessPoints")
                .map(|v| {
                    let mut out = Vec::new();
                    let v_ref: &Value<'_> = v;
                    if let Value::Array(arr) = v_ref {
                        for e in arr.iter() {
                            if let Value::ObjectPath(op) = e {
                                out.push(op.as_str().to_string());
                            }
                        }
                    }
                    out
                })
                .unwrap_or_default();

            for ap_path in ap_paths.into_iter().take(64) {
                if ap_path.is_empty() || ap_path == "/" {
                    continue;
                }
                let Some(props) = nm_get_all_props(
                    sys_bus,
                    &ap_path,
                    "org.freedesktop.NetworkManager.AccessPoint",
                )
                .await
                else {
                    continue;
                };
                let ssid = props.get("Ssid").map(decode_ssid_bytes).unwrap_or_default();
                if ssid.is_empty() {
                    continue;
                }
                let strength = props
                    .get("Strength")
                    .and_then(|v| u8::try_from(v).ok())
                    .unwrap_or(0)
                    .min(100);
                let flags = props
                    .get("Flags")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let wpa_flags = props
                    .get("WpaFlags")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let rsn_flags = props
                    .get("RsnFlags")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let (secure, security_label) = format_ap_security_label(flags, wpa_flags, rsn_flags);
                let is_target_ap = ap_path == active_ap_path;
                let in_use = is_activated && is_target_ap;
                let is_saved = in_use || saved.contains(&ssid);

                if is_target_ap {
                    active_ap_ssid = ssid.clone();
                    active_ap_sig = strength;
                    active_ap_sec = security_label.clone();
                }

                let cand = WifiAp {
                    ssid: ssid.clone(),
                    strength,
                    secure,
                    security_label,
                    in_use,
                    saved: is_saved,
                };
                match by_ssid.get_mut(&ssid) {
                    Some(existing) => {
                        if cand.in_use {
                            existing.in_use = true;
                            existing.strength = existing.strength.max(cand.strength);
                            existing.secure |= cand.secure;
                            existing.saved = true;
                            existing.security_label = cand.security_label;
                        } else if !existing.in_use && cand.strength > existing.strength {
                            let prev_saved = existing.saved;
                            let prev_secure = existing.secure;
                            *existing = cand;
                            existing.saved |= prev_saved;
                            existing.secure |= prev_secure;
                        } else {
                            existing.saved |= cand.saved;
                            existing.secure |= cand.secure;
                        }
                    }
                    None => {
                        by_ssid.insert(ssid, cand);
                    }
                }
            }
        }

        let conn_id = if active_ap_ssid.is_empty() && !meta.active_conn_path.is_empty() && meta.active_conn_path != "/" {
            read_active_conn_id(sys_bus, &meta.active_conn_path).await
        } else {
            String::new()
        };
        link = classify_wifi_device_state(
            true,
            meta.state,
            &active_ap_path,
            &active_ap_ssid,
            active_ap_sig,
            &conn_id,
        );

        if let WifiLinkState::Connected { ref ssid, signal } = link {
            let (ip4, gateway) = if include_wired {
                read_ip4_config(sys_bus, &meta.ip4_path).await
            } else {
                (String::new(), String::new())
            };
            active = Some(WifiConnectionDetail {
                ssid: ssid.clone(),
                security: active_ap_sec,
                signal,
                ip4,
                gateway,
                mac: meta.hwaddr,
            });
        }
    }

    let mut networks: Vec<WifiAp> = by_ssid.into_values().filter(|ap| !ap.in_use).collect();
    networks.sort_by(|a, b| {
        b.saved
            .cmp(&a.saved)
            .then_with(|| b.strength.cmp(&a.strength))
            .then_with(|| a.ssid.cmp(&b.ssid))
    });

    let wired = parse_wired_summary_to_state(wired_summary.as_deref());
    WifiState {
        enabled,
        link,
        wired,
        active,
        wired_summary,
        networks,
    }
}

fn parse_wired_summary_to_state(summary: Option<&str>) -> WiredLinkState {
    let Some(s) = summary else {
        return WiredLinkState::Disconnected;
    };
    let kind = if s.starts_with("USB") {
        WiredKind::UsbTether
    } else {
        WiredKind::DockEthernet
    };
    let iface = s
        .split_once('(')
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(i, _)| i.trim().to_string())
        .unwrap_or_default();
    let ip4 = s
        .split_once("IP ")
        .map(|(_, ip)| ip.trim().to_string())
        .unwrap_or_default();
    WiredLinkState::Connected { iface, kind, ip4 }
}

/// Stateful incremental NetworkManager Wi-Fi & Ethernet monitor for `NetActor`:
/// - Caches saved connection SSIDs (re-queried ONLY on `/Settings` signals, eliminating up to 64
///   `GetSettings` D-Bus calls per refresh).
/// - Splits **closed-drawer fast path** (`<= 4` property reads, `0` neighbor AP queries, `< 2 ms`)
///   from **open-drawer scan path** (bounded per-RPC timeouts + automatic retry signal on timeout).
#[derive(Debug, Default)]
pub struct WifiMonitor {
    wifi_dev: Option<OwnedObjectPath>,
    active_ap_path: String,
    saved_ssids: Option<HashSet<String>>,
    cached_networks: Vec<WifiAp>,
}

impl WifiMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active_ap_path(&self) -> &str {
        &self.active_ap_path
    }

    pub fn invalidate_saved_ssids(&mut self) {
        self.saved_ssids = None;
    }

    pub fn reset_device_cache(&mut self) {
        self.wifi_dev = None;
        self.active_ap_path.clear();
    }

    /// Refresh Wi-Fi + wired Ethernet state.
    /// - When `scan_neighbors == false`, skips neighbor `AccessPoints` enumeration completely!
    /// - Returns `Err(())` if a core D-Bus call timed out so the caller can schedule a fast `1.5s` retry.
    pub async fn refresh(
        &mut self,
        sys_bus: &zbus::Connection,
        scan_neighbors: bool,
    ) -> Result<WifiState, ()> {
        const RPC_TIMEOUT: Duration = Duration::from_millis(2200);
        let enabled_val = tokio::time::timeout(
            RPC_TIMEOUT,
            nm_get_prop(
                sys_bus,
                "/org/freedesktop/NetworkManager",
                "org.freedesktop.NetworkManager",
                "WirelessEnabled",
            ),
        )
        .await
        .map_err(|_| ())?;
        let enabled = enabled_val
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);

        // Always inspect devices (typically 5-7 objects on TB520FU) so wired `usb0` / dock Ethernet
        // is detected in real time alongside `wlp1s0`!
        let devs_reply = tokio::time::timeout(
            RPC_TIMEOUT,
            sys_bus.call_method(
                Some("org.freedesktop.NetworkManager"),
                "/org/freedesktop/NetworkManager",
                Some("org.freedesktop.NetworkManager"),
                "GetDevices",
                &(),
            ),
        )
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
        let devs = devs_reply
            .body()
            .deserialize::<Vec<OwnedObjectPath>>()
            .map_err(|_| ())?;

        struct DevSnap {
            path: OwnedObjectPath,
            state: u32,
            hwaddr: String,
            active_conn_path: String,
        }

        let mut wired = WiredLinkState::Disconnected;
        let mut wired_summary: Option<String> = None;
        let mut wifi_dev: Option<DevSnap> = None;

        for dev in devs {
            let Ok(Some(props)) = tokio::time::timeout(
                RPC_TIMEOUT,
                nm_get_all_props(
                    sys_bus,
                    dev.as_str(),
                    "org.freedesktop.NetworkManager.Device",
                ),
            )
            .await
            else {
                continue;
            };
            let dt = props
                .get("DeviceType")
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);
            let state = props
                .get("State")
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);

            if dt == 1 && state == 100 && !wired.is_connected() {
                let iface = props
                    .get("Interface")
                    .and_then(|v| <&str>::try_from(v).ok())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !iface.is_empty() {
                    let ac_path = props
                        .get("ActiveConnection")
                        .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
                        .map(|o| o.to_string())
                        .unwrap_or_default();
                    let conn_id = tokio::time::timeout(
                        RPC_TIMEOUT,
                        read_active_conn_id(sys_bus, &ac_path),
                    )
                    .await
                    .unwrap_or_default();
                    let kind = if iface.starts_with("usb")
                        || conn_id.to_ascii_lowercase().contains("usb")
                        || conn_id == "tb520fu-link"
                    {
                        WiredKind::UsbTether
                    } else {
                        WiredKind::DockEthernet
                    };
                    wired_summary = Some(format!("{} ({iface}) 已连接", kind.label_zh()));
                    wired = WiredLinkState::Connected {
                        iface,
                        kind,
                        ip4: String::new(),
                    };
                }
            } else if dt == 2 && wifi_dev.is_none() {
                self.wifi_dev = Some(dev.clone());
                wifi_dev = Some(DevSnap {
                    path: dev,
                    state,
                    hwaddr: props
                        .get("HwAddress")
                        .and_then(|v| <&str>::try_from(v).ok())
                        .unwrap_or("")
                        .to_string(),
                    active_conn_path: props
                        .get("ActiveConnection")
                        .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
                        .map(|o| o.to_string())
                        .unwrap_or_default(),
                });
            }
        }

        if !enabled {
            self.active_ap_path.clear();
            self.cached_networks.clear();
            return Ok(WifiState {
                enabled: false,
                link: WifiLinkState::RadioOff,
                wired,
                active: None,
                wired_summary,
                networks: Vec::new(),
            });
        }

        let Some(meta) = wifi_dev else {
            self.active_ap_path.clear();
            return Ok(WifiState {
                enabled: true,
                link: WifiLinkState::Disconnected,
                wired,
                active: None,
                wired_summary,
                networks: Vec::new(),
            });
        };

        let wprops = tokio::time::timeout(
            RPC_TIMEOUT,
            nm_get_all_props(
                sys_bus,
                meta.path.as_str(),
                "org.freedesktop.NetworkManager.Device.Wireless",
            ),
        )
        .await
        .map_err(|_| ())?
        .ok_or(())?;

        let active_ap_path = wprops
            .get("ActiveAccessPoint")
            .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
            .map(|o| o.to_string())
            .unwrap_or_default();
        self.active_ap_path = active_ap_path.clone();

        let mut active_ap_ssid = String::new();
        let mut active_ap_sig = 0u8;
        let mut active_ap_sec = "WPA2 / WPA3".to_string();

        if !active_ap_path.is_empty() && active_ap_path != "/" {
            if let Ok(Some(ap_props)) = tokio::time::timeout(
                RPC_TIMEOUT,
                nm_get_all_props(
                    sys_bus,
                    &active_ap_path,
                    "org.freedesktop.NetworkManager.AccessPoint",
                ),
            )
            .await
            {
                active_ap_ssid = ap_props
                    .get("Ssid")
                    .map(decode_ssid_bytes)
                    .unwrap_or_default();
                active_ap_sig = ap_props
                    .get("Strength")
                    .and_then(|v| u8::try_from(v).ok())
                    .unwrap_or(0)
                    .min(100);
                let flags = ap_props
                    .get("Flags")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let wpa_flags = ap_props
                    .get("WpaFlags")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let rsn_flags = ap_props
                    .get("RsnFlags")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                active_ap_sec = format_ap_security_label(flags, wpa_flags, rsn_flags).1;
            }
        }

        let conn_id = if active_ap_ssid.is_empty()
            && !meta.active_conn_path.is_empty()
            && meta.active_conn_path != "/"
        {
            tokio::time::timeout(
                RPC_TIMEOUT,
                read_active_conn_id(sys_bus, &meta.active_conn_path),
            )
            .await
            .unwrap_or_default()
        } else {
            String::new()
        };

        let link = classify_wifi_device_state(
            true,
            meta.state,
            &active_ap_path,
            &active_ap_ssid,
            active_ap_sig,
            &conn_id,
        );

        let active = match &link {
            WifiLinkState::Connected { ssid, signal } => Some(WifiConnectionDetail {
                ssid: ssid.clone(),
                security: active_ap_sec.clone(),
                signal: *signal,
                ip4: String::new(),
                gateway: String::new(),
                mac: meta.hwaddr.clone(),
            }),
            _ => None,
        };

        if scan_neighbors {
            if self.saved_ssids.is_none() {
                if let Ok(s) = tokio::time::timeout(
                    Duration::from_secs(3),
                    fetch_saved_ssids(sys_bus),
                )
                .await
                {
                    self.saved_ssids = Some(s);
                }
            }
            let empty_saved = HashSet::new();
            let saved = self.saved_ssids.as_ref().unwrap_or(&empty_saved);
            let is_activated = matches!(link, WifiLinkState::Connected { .. });

            let ap_paths: Vec<String> = wprops
                .get("AccessPoints")
                .map(|v| {
                    let mut out = Vec::new();
                    let v_ref: &Value<'_> = v;
                    if let Value::Array(arr) = v_ref {
                        for e in arr.iter() {
                            if let Value::ObjectPath(op) = e {
                                out.push(op.as_str().to_string());
                            }
                        }
                    }
                    out
                })
                .unwrap_or_default();

            let mut by_ssid: HashMap<String, WifiAp> = HashMap::new();
            for ap_path in ap_paths.into_iter().take(48) {
                if ap_path.is_empty() || ap_path == "/" {
                    continue;
                }
                let Ok(Some(props)) = tokio::time::timeout(
                    Duration::from_millis(800),
                    nm_get_all_props(
                        sys_bus,
                        &ap_path,
                        "org.freedesktop.NetworkManager.AccessPoint",
                    ),
                )
                .await
                else {
                    return Err(());
                };
                let ssid = props.get("Ssid").map(decode_ssid_bytes).unwrap_or_default();
                if ssid.is_empty() {
                    continue;
                }
                let strength = props
                    .get("Strength")
                    .and_then(|v| u8::try_from(v).ok())
                    .unwrap_or(0)
                    .min(100);
                let flags = props
                    .get("Flags")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let wpa_flags = props
                    .get("WpaFlags")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let rsn_flags = props
                    .get("RsnFlags")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let (secure, security_label) =
                    format_ap_security_label(flags, wpa_flags, rsn_flags);
                let in_use = is_activated && ap_path == active_ap_path;
                let is_saved = in_use || saved.contains(&ssid);

                let cand = WifiAp {
                    ssid: ssid.clone(),
                    strength,
                    secure,
                    security_label,
                    in_use,
                    saved: is_saved,
                };
                match by_ssid.get_mut(&ssid) {
                    Some(existing) => {
                        if cand.in_use {
                            existing.in_use = true;
                            existing.strength = existing.strength.max(cand.strength);
                            existing.secure |= cand.secure;
                            existing.saved = true;
                            existing.security_label = cand.security_label;
                        } else if !existing.in_use && cand.strength > existing.strength {
                            let prev_saved = existing.saved;
                            let prev_secure = existing.secure;
                            *existing = cand;
                            existing.saved |= prev_saved;
                            existing.secure |= prev_secure;
                        } else {
                            existing.saved |= cand.saved;
                            existing.secure |= cand.secure;
                        }
                    }
                    None => {
                        by_ssid.insert(ssid, cand);
                    }
                }
            }
            let mut nets: Vec<WifiAp> = by_ssid.into_values().filter(|ap| !ap.in_use).collect();
            nets.sort_by(|a, b| {
                b.saved
                    .cmp(&a.saved)
                    .then_with(|| b.strength.cmp(&a.strength))
                    .then_with(|| a.ssid.cmp(&b.ssid))
            });
            self.cached_networks = nets;
        } else {
            // Fast path: keep non-active cached neighbors coherent without D-Bus enumeration.
            let active_ssid = link.connected_ssid();
            for ap in &mut self.cached_networks {
                ap.in_use = !active_ssid.is_empty() && ap.ssid == active_ssid;
            }
            self.cached_networks.retain(|ap| !ap.in_use);
        }

        Ok(WifiState {
            enabled: true,
            link,
            wired,
            active,
            wired_summary,
            networks: self.cached_networks.clone(),
        })
    }
}

pub async fn get_wifi_state(sys_bus: &zbus::Connection) -> WifiState {
    let mut cache = None;
    get_wifi_state_cached(sys_bus, &mut cache, true).await
}

pub async fn set_airplane_mode(sys_bus: &zbus::Connection, airplane: bool) {
    let radio_on = !airplane;
    if !set_wifi_enabled_dbus(sys_bus, radio_on).await {
        set_wifi_enabled(radio_on);
    }
    let _ = crate::bluetooth::set_bt_enabled(sys_bus, radio_on).await;
}

async fn nm_get_prop(
    sys_bus: &zbus::Connection,
    path: &str,
    iface: &str,
    prop: &str,
) -> Option<OwnedValue> {
    sys_bus
        .call_method(
            Some("org.freedesktop.NetworkManager"),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(iface, prop),
        )
        .await
        .ok()?
        .body()
        .deserialize::<OwnedValue>()
        .ok()
}

async fn find_wifi_device_path(sys_bus: &zbus::Connection) -> Option<OwnedObjectPath> {
    let reply = sys_bus
        .call_method(
            Some("org.freedesktop.NetworkManager"),
            "/org/freedesktop/NetworkManager",
            Some("org.freedesktop.NetworkManager"),
            "GetDevices",
            &(),
        )
        .await
        .ok()?;
    let devs = reply.body().deserialize::<Vec<OwnedObjectPath>>().ok()?;
    for dev in devs {
        let dt = nm_get_prop(
            sys_bus,
            dev.as_str(),
            "org.freedesktop.NetworkManager.Device",
            "DeviceType",
        )
        .await
        .and_then(|v| u32::try_from(v).ok());
        // NM_DEVICE_TYPE_WIFI == 2
        if dt == Some(2) {
            return Some(dev);
        }
    }
    None
}

async fn find_saved_wifi_connection(
    sys_bus: &zbus::Connection,
    ssid: &str,
) -> Option<(OwnedObjectPath, Option<String>)> {
    let reply = sys_bus
        .call_method(
            Some("org.freedesktop.NetworkManager"),
            "/org/freedesktop/NetworkManager/Settings",
            Some("org.freedesktop.NetworkManager.Settings"),
            "ListConnections",
            &(),
        )
        .await
        .ok()?;
    let paths = reply.body().deserialize::<Vec<OwnedObjectPath>>().ok()?;
    for p in paths {
        let Ok(r) = sys_bus
            .call_method(
                Some("org.freedesktop.NetworkManager"),
                p.as_str(),
                Some("org.freedesktop.NetworkManager.Settings.Connection"),
                "GetSettings",
                &(),
            )
            .await
        else {
            continue;
        };
        type SettingsMap = HashMap<String, HashMap<String, OwnedValue>>;
        let Ok(map) = r.body().deserialize::<SettingsMap>() else {
            continue;
        };
        let is_wifi = map
            .get("connection")
            .and_then(|c| c.get("type"))
            .and_then(|v| <&str>::try_from(v).ok())
            .is_some_and(|t| t == "802-11-wireless");
        if !is_wifi {
            continue;
        }
        let mut matched = false;
        if let Some(w) = map.get("802-11-wireless") {
            if let Some(ssid_val) = w.get("ssid") {
                if let Ok(bytes) = Vec::<u8>::try_from(ssid_val.clone()) {
                    if String::from_utf8_lossy(&bytes).trim() == ssid {
                        matched = true;
                    }
                }
            }
        }
        if !matched {
            if let Some(id) = map
                .get("connection")
                .and_then(|c| c.get("id"))
                .and_then(|v| <&str>::try_from(v).ok())
            {
                if id.trim() == ssid {
                    matched = true;
                }
            }
        }
        if matched {
            let uuid = map
                .get("connection")
                .and_then(|c| c.get("uuid"))
                .and_then(|v| String::try_from(v.clone()).ok());
            return Some((p, uuid));
        }
    }
    None
}

async fn find_best_ap_for_ssid(
    sys_bus: &zbus::Connection,
    dev_path: &str,
    ssid: &str,
) -> Option<(OwnedObjectPath, bool)> {
    let reply = sys_bus
        .call_method(
            Some("org.freedesktop.NetworkManager"),
            dev_path,
            Some("org.freedesktop.NetworkManager.Device.Wireless"),
            "GetAllAccessPoints",
            &(),
        )
        .await
        .ok()?;
    let aps = reply.body().deserialize::<Vec<OwnedObjectPath>>().ok()?;
    let mut best: Option<(OwnedObjectPath, u8, bool)> = None;
    for ap in aps {
        let Some(ssid_val) = nm_get_prop(
            sys_bus,
            ap.as_str(),
            "org.freedesktop.NetworkManager.AccessPoint",
            "Ssid",
        )
        .await
        else {
            continue;
        };
        let Ok(bytes) = Vec::<u8>::try_from(ssid_val) else {
            continue;
        };
        if String::from_utf8_lossy(&bytes).trim() != ssid {
            continue;
        }
        let strength = nm_get_prop(
            sys_bus,
            ap.as_str(),
            "org.freedesktop.NetworkManager.AccessPoint",
            "Strength",
        )
        .await
        .and_then(|v| u8::try_from(v).ok())
        .unwrap_or(0);
        let wpa_flags = nm_get_prop(
            sys_bus,
            ap.as_str(),
            "org.freedesktop.NetworkManager.AccessPoint",
            "WpaFlags",
        )
        .await
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
        let rsn_flags = nm_get_prop(
            sys_bus,
            ap.as_str(),
            "org.freedesktop.NetworkManager.AccessPoint",
            "RsnFlags",
        )
        .await
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
        // Pure WPA3-SAE (NM_802_11_AP_SEC_KEY_MGMT_SAE = 0x400, PSK = 0x100)
        let sae_only = (rsn_flags & 0x400) != 0 && (rsn_flags & 0x100) == 0 && (wpa_flags & 0x100) == 0;
        if best.as_ref().is_none_or(|(_, s, _)| strength > *s) {
            best = Some((ap, strength, sae_only));
        }
    }
    best.map(|(p, _, sae_only)| (p, sae_only))
}

pub async fn set_wifi_enabled_dbus(sys_bus: &zbus::Connection, enabled: bool) -> bool {
    sys_bus
        .call_method(
            Some("org.freedesktop.NetworkManager"),
            "/org/freedesktop/NetworkManager",
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &(
                "org.freedesktop.NetworkManager",
                "WirelessEnabled",
                Value::from(enabled),
            ),
        )
        .await
        .is_ok()
}

pub fn set_wifi_enabled(enabled: bool) {
    let _ = Command::new("nmcli")
        .args(["radio", "wifi", if enabled { "on" } else { "off" }])
        .status();
}

/// Request a Wi-Fi rescan directly over NetworkManager D-Bus (authorized via polkit; no root daemon `nmcli`).
pub async fn trigger_wifi_scan_dbus(sys_bus: &zbus::Connection) -> bool {
    let Some(dev_path) = find_wifi_device_path(sys_bus).await else {
        return false;
    };
    let opts: HashMap<&str, Value<'_>> = HashMap::new();
    sys_bus
        .call_method(
            Some("org.freedesktop.NetworkManager"),
            dev_path.as_str(),
            Some("org.freedesktop.NetworkManager.Device.Wireless"),
            "RequestScan",
            &(opts,),
        )
        .await
        .is_ok()
}

pub fn trigger_wifi_scan() {
    let dbus_ok = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .is_some_and(|rt| {
            rt.block_on(async {
                let Ok(bus) = zbus::Connection::system().await else {
                    return false;
                };
                trigger_wifi_scan_dbus(&bus).await
            })
        });
    if !dbus_ok {
        let _ = Command::new("nmcli")
            .args(["device", "wifi", "rescan"])
            .status();
    }
}

/// Connect to a Wi-Fi network directly over NetworkManager D-Bus so credentials never pass through
/// root daemon CLI subprocesses or `/proc/<pid>/cmdline` argv.
pub async fn connect_wifi_dbus(
    sys_bus: &zbus::Connection,
    ssid: &str,
    password: Option<&str>,
) -> bool {
    let trimmed = ssid.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return false;
    }
    let clean_pw = password.map(str::trim).filter(|s| !s.is_empty());
    if clean_pw.is_some_and(|p| p.contains('\0')) {
        return false;
    }

    let Some(dev_path) = find_wifi_device_path(sys_bus).await else {
        return false;
    };
    let root_obj = ObjectPath::try_from("/").expect("static root object path");
    let saved_conn = find_saved_wifi_connection(sys_bus, trimmed).await;

    // Case 1: Saved network without a new password -> activate existing NM profile directly.
    if clean_pw.is_none() {
        if let Some((conn_path, _)) = &saved_conn {
            if sys_bus
                .call_method(
                    Some("org.freedesktop.NetworkManager"),
                    "/org/freedesktop/NetworkManager",
                    Some("org.freedesktop.NetworkManager"),
                    "ActivateConnection",
                    &(conn_path, &dev_path, &root_obj),
                )
                .await
                .is_ok()
            {
                return true;
            }
        }
    }

    let best_ap = find_best_ap_for_ssid(sys_bus, dev_path.as_str(), trimmed).await;
    let sae_only = best_ap.as_ref().is_some_and(|(_, sae)| *sae);

    let mut conn_section: HashMap<&str, Value<'_>> = HashMap::new();
    conn_section.insert("type", Value::from("802-11-wireless"));
    conn_section.insert("id", Value::from(trimmed));

    let mut wireless_section: HashMap<&str, Value<'_>> = HashMap::new();
    wireless_section.insert("ssid", Value::from(trimmed.as_bytes().to_vec()));
    wireless_section.insert("mode", Value::from("infrastructure"));

    let mut settings: HashMap<&str, HashMap<&str, Value<'_>>> = HashMap::new();
    if let Some(pw) = clean_pw {
        let mut sec_section: HashMap<&str, Value<'_>> = HashMap::new();
        sec_section.insert("key-mgmt", Value::from(if sae_only { "sae" } else { "wpa-psk" }));
        sec_section.insert("psk", Value::from(pw));
        settings.insert("802-11-wireless-security", sec_section);
    }

    // Case 2: Updating password on an already-saved profile -> Update + ActivateConnection.
    if let (Some(_), Some((conn_path, uuid_opt))) = (clean_pw, &saved_conn) {
        if let Some(uuid) = uuid_opt {
            conn_section.insert("uuid", Value::from(uuid.as_str()));
        }
        let mut upd_settings = HashMap::new();
        upd_settings.insert("connection", conn_section.clone());
        upd_settings.insert("802-11-wireless", wireless_section.clone());
        if let Some(sec) = settings.get("802-11-wireless-security") {
            upd_settings.insert("802-11-wireless-security", sec.clone());
        }
        if sys_bus
            .call_method(
                Some("org.freedesktop.NetworkManager"),
                conn_path.as_str(),
                Some("org.freedesktop.NetworkManager.Settings.Connection"),
                "Update",
                &(upd_settings,),
            )
            .await
            .is_ok()
            && sys_bus
                .call_method(
                    Some("org.freedesktop.NetworkManager"),
                    "/org/freedesktop/NetworkManager",
                    Some("org.freedesktop.NetworkManager"),
                    "ActivateConnection",
                    &(conn_path, &dev_path, &root_obj),
                )
                .await
                .is_ok()
        {
            return true;
        }
    }

    // Case 3: New connection (open or PSK/SAE) -> AddAndActivateConnection via D-Bus.
    conn_section.remove("uuid");
    settings.insert("connection", conn_section);
    settings.insert("802-11-wireless", wireless_section);

    let specific_obj: ObjectPath<'_> = best_ap
        .as_ref()
        .map(|(p, _)| p.as_ref())
        .unwrap_or_else(|| root_obj.clone());

    sys_bus
        .call_method(
            Some("org.freedesktop.NetworkManager"),
            "/org/freedesktop/NetworkManager",
            Some("org.freedesktop.NetworkManager"),
            "AddAndActivateConnection",
            &(settings, &dev_path, &specific_obj),
        )
        .await
        .is_ok()
}

pub fn connect_wifi(ssid: &str, password: Option<&str>) {
    let trimmed = ssid.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return;
    }
    let clean_pw = password.map(str::trim).filter(|s| !s.is_empty());
    let dbus_ok = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .is_some_and(|rt| {
            rt.block_on(async {
                let Ok(bus) = zbus::Connection::system().await else {
                    return false;
                };
                connect_wifi_dbus(&bus, trimmed, clean_pw).await
            })
        });
    // Never pass Wi-Fi passphrases via `nmcli` CLI argv (visible in `/proc/<pid>/cmdline`).
    // Only allow passwordless saved-connection activation fallback when D-Bus is unavailable.
    if !dbus_ok && clean_pw.is_none() && !trimmed.starts_with('-') {
        let _ = Command::new("nmcli")
            .args(["connection", "up", "id", trimmed])
            .status();
    }
}

pub async fn forget_wifi(sys_bus: &zbus::Connection, ssid: &str) {
    let target = ssid.trim();
    if target.is_empty() {
        return;
    }
    let mut deleted_via_dbus = false;
    if let Ok(reply) = sys_bus
        .call_method(
            Some("org.freedesktop.NetworkManager"),
            "/org/freedesktop/NetworkManager/Settings",
            Some("org.freedesktop.NetworkManager.Settings"),
            "ListConnections",
            &(),
        )
        .await
    {
        if let Ok(paths) = reply.body().deserialize::<Vec<OwnedObjectPath>>() {
            for p in paths {
                let Ok(r) = sys_bus
                    .call_method(
                        Some("org.freedesktop.NetworkManager"),
                        p.as_str(),
                        Some("org.freedesktop.NetworkManager.Settings.Connection"),
                        "GetSettings",
                        &(),
                    )
                    .await
                else {
                    continue;
                };
                type SettingsMap = HashMap<String, HashMap<String, OwnedValue>>;
                let Ok(map) = r.body().deserialize::<SettingsMap>() else {
                    continue;
                };
                let mut matches = false;
                if let Some(c) = map.get("connection") {
                    if c.get("id")
                        .and_then(|v| <&str>::try_from(v).ok())
                        .is_some_and(|id| id == target)
                    {
                        matches = true;
                    }
                }
                if let Some(w) = map.get("802-11-wireless") {
                    if let Some(ssid_val) = w.get("ssid") {
                        if let Ok(bytes) = Vec::<u8>::try_from(ssid_val.clone()) {
                            if String::from_utf8_lossy(&bytes).trim() == target {
                                matches = true;
                            }
                        }
                    }
                }
                if matches
                    && sys_bus
                        .call_method(
                            Some("org.freedesktop.NetworkManager"),
                            p.as_str(),
                            Some("org.freedesktop.NetworkManager.Settings.Connection"),
                            "Delete",
                            &(),
                        )
                        .await
                        .is_ok()
                {
                    deleted_via_dbus = true;
                }
            }
        }
    }
    if !deleted_via_dbus && !target.starts_with('-') {
        let _ = Command::new("nmcli")
            .args(["connection", "delete", "id", target])
            .status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_nm_security_flags_accurately() {
        assert_eq!(format_ap_security_label(0, 0, 0), (false, "开放".into()));
        assert_eq!(format_ap_security_label(1, 0, 0), (true, "WEP".into()));
        assert_eq!(format_ap_security_label(1, 0x100, 0), (true, "WPA".into()));
        assert_eq!(format_ap_security_label(1, 0, 0x100), (true, "WPA2".into()));
        assert_eq!(format_ap_security_label(1, 0, 0x400), (true, "WPA3".into()));
        assert_eq!(
            format_ap_security_label(1, 0, 0x500),
            (true, "WPA2 / WPA3".into())
        );
        assert_eq!(
            format_ap_security_label(1, 0, 0x200),
            (true, "WPA2/WPA3 企业".into())
        );
    }

    #[test]
    fn shell_networks_places_active_first_then_saved_then_strongest() {
        let st = WifiState {
            enabled: true,
            link: WifiLinkState::Connected {
                ssid: "Home5G".into(),
                signal: 84,
            },
            wired: WiredLinkState::Disconnected,
            active: Some(WifiConnectionDetail {
                ssid: "Home5G".into(),
                security: "WPA2 / WPA3".into(),
                signal: 84,
                ip4: "192.168.1.100".into(),
                gateway: "192.168.1.1".into(),
                mac: "02:00:00:11:22:33".into(),
            }),
            wired_summary: None,
            networks: vec![
                WifiAp {
                    ssid: "GuestOpen".into(),
                    strength: 95,
                    secure: false,
                    security_label: "开放".into(),
                    in_use: false,
                    saved: false,
                },
                WifiAp {
                    ssid: "OfficeSaved".into(),
                    strength: 60,
                    secure: true,
                    security_label: "WPA2".into(),
                    in_use: false,
                    saved: true,
                },
            ],
        };
        let list = st.shell_networks(18);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].ssid, "Home5G");
        assert!(list[0].in_use);
        assert_eq!(list[1].ssid, "OfficeSaved");
        assert!(list[1].saved);
        assert_eq!(list[2].ssid, "GuestOpen");
        assert!(!list[2].secure);
    }

    #[test]
    fn format_ap_security_label_covers_flag_combinations_and_suspects() {
        // 构造样例：开放（含带 WPS 非隐私位）、WEP、WPA1、WPA1+WPA2 混排、WPA3、过渡模式及企业版组合
        assert_eq!(format_ap_security_label(0x2 | 0x4 | 0x8, 0, 0), (false, "开放".into()));
        assert_eq!(format_ap_security_label(0x9, 0, 0), (true, "WEP".into()));
        assert_eq!(format_ap_security_label(0, 0x104, 0), (true, "WPA".into()));
        assert_eq!(format_ap_security_label(0x1, 0x144, 0x188), (true, "WPA2".into()));
        assert_eq!(format_ap_security_label(0x1, 0, 0x488), (true, "WPA3".into()));
        assert_eq!(format_ap_security_label(0x1, 0x104, 0x588), (true, "WPA2 / WPA3".into()));
        assert_eq!(format_ap_security_label(0x1, 0x200, 0), (true, "WPA2/WPA3 企业".into()));
        assert_eq!(format_ap_security_label(0x1, 0, 0x600), (true, "WPA2/WPA3 企业".into()));
        assert_eq!(
            format_ap_security_label(u32::MAX, u32::MAX, u32::MAX),
            (true, "WPA2/WPA3 企业".into())
        );

        // 构造样例：Wi-Fi 6 OWE / OWE-TM 增强开放网络无需密码（secure=false），WPA3-Enterprise Suite-B 192-bit 识别为企业网络
        assert_eq!(format_ap_security_label(0, 0, 0x888), (false, "开放 (OWE)".into()));
        assert_eq!(format_ap_security_label(0x1, 0, 0x1088), (false, "开放 (OWE)".into()));
        assert_eq!(format_ap_security_label(0x1, 0, 0x2000), (true, "WPA3 企业".into()));
    }

    #[test]
    fn classify_wifi_device_state_rejects_powered_off_hotspot_and_roaming_grace() {
        // 1. Radio off
        assert_eq!(
            classify_wifi_device_state(false, 100, "/ap/1", "HomeWiFi", 90, "HomeWiFi"),
            WifiLinkState::RadioOff
        );
        // 2. Genuine activated link (`state == 100` AND non-root `ActiveAccessPoint`)
        assert_eq!(
            classify_wifi_device_state(true, 100, "/org/freedesktop/NetworkManager/AccessPoint/7", "HomeWiFi", 92, "HomeWiFi"),
            WifiLinkState::Connected {
                ssid: "HomeWiFi".into(),
                signal: 92
            }
        );
        // 3. Hotspot transmitter just powered off: `wpa_supplicant` dropped `ActiveAccessPoint` to `"/"`,
        //    even though NM holds `Device.State == 100` for its 15s roaming timeout!
        assert_eq!(
            classify_wifi_device_state(true, 100, "/", "", 0, "TestHotspot"),
            WifiLinkState::Connecting {
                ssid: "TestHotspot".into(),
                signal: 0
            }
        );
        // 4. NM auto-reconnecting (`CONFIG == 50` / `PREPARE == 40`) to a stale BSS in cache:
        //    `ActiveAccessPoint` points to `TestHotspot`, MUST be `Connecting`, NEVER `Connected`!
        assert_eq!(
            classify_wifi_device_state(true, 50, "/org/freedesktop/NetworkManager/AccessPoint/4", "TestHotspot", 72, "TestHotspot"),
            WifiLinkState::Connecting {
                ssid: "TestHotspot".into(),
                signal: 72
            }
        );
        // 5. Failed & Disconnected states
        assert_eq!(
            classify_wifi_device_state(true, 120, "/", "", 0, "TestHotspot"),
            WifiLinkState::Failed {
                ssid: "TestHotspot".into()
            }
        );
        assert_eq!(
            classify_wifi_device_state(true, 30, "/", "", 0, ""),
            WifiLinkState::Disconnected
        );
    }
}
