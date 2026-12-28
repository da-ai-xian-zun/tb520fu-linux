// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, Mutex};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

pub const AGENT_PATH: &str = "/fyi/tb520fu/SettingsAgent";

/// Minimum continuous BLE link duration before an unresolved/unauthenticated Lenovo Pen
/// connection is surfaced to the UI (filters 2-second `PIN or Key Missing` flaps).
pub const PEN_BLE_DEBOUNCE_MS: u64 = 2800;

/// Device category priority for Bluetooth peripheral tie-breaking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum BtDevKind {
    Stylus = 0,
    Keyboard = 1,
    Mouse = 2,
    Audio = 3,
    Gamepad = 4,
    Other = 5,
}

impl BtDevKind {
    pub fn icon_name(self) -> &'static str {
        match self {
            Self::Stylus => "stylus",
            Self::Keyboard => "keyboard",
            Self::Mouse => "mouse",
            Self::Audio => "headphones",
            Self::Gamepad => "gamepad",
            Self::Other => "bluetooth",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Stylus => "手写笔",
            Self::Keyboard => "键盘",
            Self::Mouse => "鼠标",
            Self::Audio => "音频设备",
            Self::Gamepad => "游戏手柄",
            Self::Other => "蓝牙外设",
        }
    }

    pub fn from_bluez_hints(icon_hint: &str, name: &str) -> Self {
        let ic = icon_hint.to_ascii_lowercase();
        let nm = name.to_ascii_lowercase();
        if ic.contains("tablet") {
            Self::Stylus
        } else if ic.contains("keyboard") {
            Self::Keyboard
        } else if ic.contains("mouse") {
            Self::Mouse
        } else if ic.contains("audio") || ic.contains("headset") || ic.contains("headphones") {
            Self::Audio
        } else if ic.contains("gaming") || ic.contains("joypad") {
            Self::Gamepad
        } else if has_ascii_word(&nm, "pen")
            || nm.contains("stylus")
            || nm.contains("pencil")
            || is_official_pen(name)
        {
            Self::Stylus
        } else if nm.contains("keyboard") || nm.contains("keychron") || nm.contains("hhkb") {
            Self::Keyboard
        } else if nm.contains("mouse") || nm.contains("mx master") || nm.contains("trackpad") {
            Self::Mouse
        } else if nm.contains("buds")
            || nm.contains("inzone")
            || nm.contains("xm")
            || nm.contains("airpods")
            || nm.contains("head")
        {
            Self::Audio
        } else if nm.contains("controller") || nm.contains("xbox") || nm.contains("dualsense") {
            Self::Gamepad
        } else {
            Self::Other
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtPeripheral {
    pub name: String,
    pub mac: String,
    pub kind: BtDevKind,
    pub battery_pct: Option<u8>,
    pub official_pen: bool,
    pub paired: bool,
    pub connected: bool,
    pub charging: bool,
}

impl BtPeripheral {
    pub fn short_label(&self) -> String {
        if self.official_pen {
            return "Tab Pen".into();
        }
        let trimmed = self.name.trim();
        if trimmed.chars().count() <= 12 {
            trimmed.to_string()
        } else {
            let s: String = trimmed.chars().take(11).collect();
            format!("{s}…")
        }
    }
}

#[derive(Debug, Clone)]
pub struct BtDeviceItem {
    pub path: String,
    pub mac: String,
    pub name: String,
    pub kind_label: String,
    pub paired: bool,
    pub connected: bool,
    pub battery: Option<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct BtState {
    pub enabled: bool,
    pub discovering: bool,
    pub paired: Vec<BtDeviceItem>,
    pub discovered: Vec<BtDeviceItem>,
}

#[derive(Debug, Clone, Default)]
pub struct BtSnapshot {
    pub enabled: bool,
    pub discovering: bool,
    pub peripherals: Vec<BtPeripheral>,
    pub pending_pen_recheck: bool,
}

#[derive(Debug)]
pub struct PairingPrompt {
    pub device_path: String,
    pub device_name: String,
    pub passkey: String,
    pub responder: oneshot::Sender<bool>,
}

/// Stateful debounce + GATT battery cache for official Lenovo Tab Pen Pro/Plus BLE links.
/// Shared across `tb520fu-shell` and `tb520fu-settings` so both filter transient 2-second
/// unauthenticated BLE flaps (`PIN or Key Missing` / `read_pnpid_cb`) identically.
#[derive(Debug, Default)]
pub struct BtPenTracker {
    ble_pen_since: HashMap<String, Instant>,
    ble_pen_bat_cache: HashMap<String, u8>,
}

impl BtPenTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.ble_pen_since.clear();
        self.ble_pen_bat_cache.clear();
    }

    /// Stabilize an official stylus BLE connection and battery reading.
    /// Returns `(stable_connected, resolved_battery_pct, pending_pen_recheck)`.
    pub fn stabilize_official_pen(
        &mut self,
        mac: &str,
        connected: bool,
        services_resolved: bool,
        ble_bat: Option<u8>,
        now: Instant,
    ) -> (bool, Option<u8>, bool) {
        let bat = if let Some(p) = ble_bat {
            self.ble_pen_bat_cache.insert(mac.to_string(), p);
            Some(p)
        } else if connected {
            self.ble_pen_bat_cache.get(mac).copied()
        } else {
            self.ble_pen_bat_cache.remove(mac);
            None
        };

        if !connected {
            self.ble_pen_since.remove(mac);
            return (false, bat, false);
        }
        if ble_bat.is_some() || services_resolved {
            self.ble_pen_since.entry(mac.to_string()).or_insert(now);
            return (true, bat, false);
        }
        let since = *self.ble_pen_since.entry(mac.to_string()).or_insert(now);
        if now.saturating_duration_since(since) >= Duration::from_millis(PEN_BLE_DEBOUNCE_MS) {
            (true, bat, false)
        } else {
            (false, bat, true)
        }
    }
}

fn has_ascii_word(lower_s: &str, word: &str) -> bool {
    lower_s
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == word)
}

fn parse_delimited_mac_octets(s: &str) -> Option<[&str; 6]> {
    let t = s.trim();
    if t.len() != 17 {
        return None;
    }
    let sep = if t.contains(':') && !t.contains('-') {
        ':'
    } else if t.contains('-') && !t.contains(':') {
        '-'
    } else {
        return None;
    };
    let mut out = [""; 6];
    let mut parts = t.split(sep);
    for slot in &mut out {
        let p = parts.next()?;
        if p.len() != 2 || !p.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *slot = p;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(out)
}

pub fn is_official_pen(name: &str) -> bool {
    let nl = name.to_ascii_lowercase();
    (has_ascii_word(&nl, "lenovo") && has_ascii_word(&nl, "pen"))
        || (has_ascii_word(&nl, "tab") && has_ascii_word(&nl, "pen"))
        || nl.contains("ap500u")
        || nl.contains("ap501u")
}

pub fn looks_like_raw_mac(s: &str) -> bool {
    parse_delimited_mac_octets(s).is_some()
}

pub fn device_path_from_mac(mac: &str) -> String {
    if let Some(octets) = parse_delimited_mac_octets(mac) {
        return format!(
            "/org/bluez/hci0/dev_{}_{}_{}_{}_{}_{}",
            octets[0].to_ascii_uppercase(),
            octets[1].to_ascii_uppercase(),
            octets[2].to_ascii_uppercase(),
            octets[3].to_ascii_uppercase(),
            octets[4].to_ascii_uppercase(),
            octets[5].to_ascii_uppercase(),
        );
    }
    String::new()
}

/// Read kernel HID/BLE peripheral battery lookup table (`lowercase_model -> capacity`).
/// Explicitly excludes tablet battery/charger nodes and `lenovo-pen` (ADSP Qi register
/// retains stale last-docked percentage when undocked; BLE GATT `org.bluez.Battery1` is
/// authoritative when undocked).
pub fn read_sysfs_hid_batteries() -> Vec<(String, u8)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/sys/class/power_supply") else {
        return out;
    };
    for e in rd.flatten() {
        let dir_name = e.file_name().to_string_lossy().into_owned();
        if dir_name.starts_with("qcom-battmgr")
            || dir_name.starts_with("ucsi-")
            || dir_name == "lenovo-pen"
        {
            continue;
        }
        let p = e.path();
        if fs::read_to_string(p.join("present"))
            .ok()
            .is_some_and(|s| s.trim() == "0")
        {
            continue;
        }
        let Some(cap) = fs::read_to_string(p.join("capacity"))
            .ok()
            .and_then(|s| s.trim().parse::<u8>().ok())
        else {
            continue;
        };
        let model = fs::read_to_string(p.join("model_name"))
            .unwrap_or(dir_name)
            .trim()
            .to_ascii_lowercase();
        if !model.is_empty() {
            out.push((model, cap.min(100)));
        }
    }
    out
}

/// Order connected peripherals for the top status bar:
/// 1. Official Lenovo Tab Pen Pro/Plus ALWAYS #1:
///    - While physically docked (`pen_docked == true`), use Qi wireless cradle telemetry (`pen_pct`).
///    - Once removed (`pen_docked == false`), NEVER leak Qi's stale last-docked firmware value;
///      use BlueZ `org.bluez.Battery1` real-time reading (`ble_pen.battery_pct`).
/// 2. Other connected Bluetooth peripherals sorted by ascending remaining battery `%`
///    (`None` after known percentages), tie-broken by `BtDevKind` then `name`.
pub fn sort_topbar_peripherals(
    bt_on: bool,
    bt_peripherals: &[BtPeripheral],
    pen_docked: bool,
    pen_charging: bool,
    pen_pct: i32,
) -> Vec<BtPeripheral> {
    let mut out: Vec<BtPeripheral> = Vec::new();

    if let Some(ble_pen) = bt_peripherals.iter().find(|d| d.official_pen && d.connected) {
        let mut p = ble_pen.clone();
        if pen_docked && pen_pct >= 0 {
            p.battery_pct = Some(pen_pct.clamp(0, 100) as u8);
        }
        p.charging = pen_docked && pen_charging;
        out.push(p);
    } else if pen_docked {
        let paired_pen_name = bt_peripherals
            .iter()
            .find(|d| d.official_pen)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "Lenovo Tab Pen Pro".into());
        out.push(BtPeripheral {
            name: paired_pen_name,
            mac: "QI:PEN".into(),
            kind: BtDevKind::Stylus,
            battery_pct: (pen_pct >= 0).then_some(pen_pct.clamp(0, 100) as u8),
            official_pen: true,
            paired: true,
            connected: true,
            charging: pen_charging,
        });
    }

    if bt_on {
        let mut others: Vec<BtPeripheral> = bt_peripherals
            .iter()
            .filter(|d| d.connected && !d.official_pen)
            .cloned()
            .collect();
        others.sort_by(|a, b| {
            let pa = a.battery_pct.unwrap_or(255);
            let pb = b.battery_pct.unwrap_or(255);
            pa.cmp(&pb)
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| a.name.cmp(&b.name))
        });
        out.extend(others);
    }

    out
}

type ManagedMap = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

fn evaluate_bluez_objects(
    objs: &ManagedMap,
    include_discovered: bool,
    tracker: &mut BtPenTracker,
    sysfs_bats: &[(String, u8)],
    now: Instant,
) -> (bool, bool, Vec<(String, BtPeripheral)>, bool) {
    let mut enabled = false;
    let mut discovering = false;
    for ifaces in objs.values() {
        if let Some(adp) = ifaces.get("org.bluez.Adapter1") {
            let powered = adp
                .get("Powered")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false);
            if powered {
                enabled = true;
                discovering = adp
                    .get("Discovering")
                    .and_then(|v| bool::try_from(v).ok())
                    .unwrap_or(false);
                break;
            }
        }
    }

    if !enabled {
        tracker.clear();
        return (false, false, Vec::new(), false);
    }

    let mut rows: Vec<(String, BtPeripheral)> = Vec::new();
    let mut pending_pen_recheck = false;

    for (path, ifaces) in objs {
        let Some(dev) = ifaces.get("org.bluez.Device1") else {
            continue;
        };
        let mac = dev
            .get("Address")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("")
            .trim()
            .to_string();
        if mac.is_empty() {
            continue;
        }
        let paired = dev
            .get("Paired")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        let connected = dev
            .get("Connected")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        let services_resolved = dev
            .get("ServicesResolved")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        let raw_name = dev
            .get("Name")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("")
            .trim();
        let name = dev
            .get("Alias")
            .and_then(|v| <&str>::try_from(v).ok())
            .or_else(|| dev.get("Name").and_then(|v| <&str>::try_from(v).ok()))
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            continue;
        }
        if !paired
            && !connected
            && (!include_discovered
                || raw_name.is_empty()
                || looks_like_raw_mac(&name)
                || name.eq_ignore_ascii_case(&mac))
        {
            continue;
        }

        let icon_hint = dev
            .get("Icon")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("")
            .trim();
        let ble_bat = ifaces
            .get("org.bluez.Battery1")
            .and_then(|b| b.get("Percentage"))
            .and_then(|v| u8::try_from(v).ok())
            .map(|p| p.min(100));

        let official_pen = is_official_pen(&name);
        let (stable_connected, mut bat) = if official_pen {
            let (st_conn, b, recheck) = tracker.stabilize_official_pen(
                &mac,
                connected,
                services_resolved,
                ble_bat,
                now,
            );
            pending_pen_recheck |= recheck;
            (st_conn, b)
        } else {
            (connected, ble_bat)
        };

        if !official_pen && bat.is_none() {
            let nl = name.to_ascii_lowercase();
            let mac_l = mac.to_ascii_lowercase();
            for (m, cap) in sysfs_bats {
                if m.contains(&nl) || nl.contains(m) || m.contains(&mac_l) {
                    bat = Some(*cap);
                    break;
                }
            }
        }

        let kind = if official_pen {
            BtDevKind::Stylus
        } else {
            BtDevKind::from_bluez_hints(icon_hint, &name)
        };

        rows.push((
            path.to_string(),
            BtPeripheral {
                name,
                mac,
                kind,
                battery_pct: bat,
                official_pen,
                paired,
                connected: stable_connected,
                charging: false,
            },
        ));
    }

    rows.sort_by(|(_, a), (_, b)| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| b.paired.cmp(&a.paired))
            .then_with(|| a.name.cmp(&b.name))
    });

    (enabled, discovering, rows, pending_pen_recheck)
}

/// Incremental in-memory BlueZ `ObjectManager` mirror for `BtActor`:
/// - Seeds once via `GetManagedObjects` (with timeout) on startup or after `bluetoothd` reconnect.
/// - Consumes `InterfacesAdded`, `InterfacesRemoved`, and `PropertiesChanged` signals directly in
///   O(1) memory (`0` extra D-Bus RPCs!), filtering out non-UI BLE advertisement noise (`RSSI`,
///   `ManufacturerData`, `ServiceData`, `TxPower`) without waking the UI render loop.
#[derive(Debug, Default)]
pub struct BluezCache {
    objs: Option<ManagedMap>,
}

impl BluezCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_seeded(&self) -> bool {
        self.objs.is_some()
    }

    pub fn clear(&mut self) {
        self.objs = None;
    }

    pub async fn seed(&mut self, sys_bus: &zbus::Connection) -> bool {
        let Ok(Ok(reply)) = tokio::time::timeout(
            Duration::from_secs(3),
            sys_bus.call_method(
                Some("org.bluez"),
                "/",
                Some("org.freedesktop.DBus.ObjectManager"),
                "GetManagedObjects",
                &(),
            ),
        )
        .await
        else {
            return false;
        };
        let Ok(map) = reply.body().deserialize::<ManagedMap>() else {
            return false;
        };
        self.objs = Some(map);
        true
    }

    /// Apply a BlueZ D-Bus signal in-memory. Returns `true` if a UI-relevant property changed.
    pub fn apply_signal(&mut self, msg: &zbus::Message) -> bool {
        let Some(ref mut objs) = self.objs else {
            return true;
        };
        let hdr = msg.header();
        let iface = hdr.interface().map(|i| i.as_str()).unwrap_or("");
        let member = hdr.member().map(|m| m.as_str()).unwrap_or("");

        match (iface, member) {
            ("org.freedesktop.DBus.ObjectManager", "InterfacesAdded") => {
                type AddedPayload = (
                    OwnedObjectPath,
                    HashMap<String, HashMap<String, OwnedValue>>,
                );
                let Ok((path, added_ifaces)) = msg.body().deserialize::<AddedPayload>() else {
                    return false;
                };
                let relevant = added_ifaces.keys().any(|k| is_ui_relevant_bluez_iface(k));
                let entry = objs.entry(path).or_default();
                for (k, v) in added_ifaces {
                    entry.insert(k, v);
                }
                relevant
            }
            ("org.freedesktop.DBus.ObjectManager", "InterfacesRemoved") => {
                type RemovedPayload = (OwnedObjectPath, Vec<String>);
                let Ok((path, removed_ifaces)) = msg.body().deserialize::<RemovedPayload>() else {
                    return false;
                };
                let relevant = removed_ifaces.iter().any(|k| is_ui_relevant_bluez_iface(k));
                if let Some(entry) = objs.get_mut(&path) {
                    for k in removed_ifaces {
                        entry.remove(&k);
                    }
                    if entry.is_empty() {
                        objs.remove(&path);
                    }
                }
                relevant
            }
            ("org.freedesktop.DBus.Properties", "PropertiesChanged") => {
                let Some(raw_path) = hdr.path().map(|p| p.to_owned()) else {
                    return false;
                };
                let path = OwnedObjectPath::from(raw_path);
                type PropsPayload = (String, HashMap<String, OwnedValue>, Vec<String>);
                let Ok((target_iface, changed, invalidated)) =
                    msg.body().deserialize::<PropsPayload>()
                else {
                    return false;
                };
                if !is_ui_relevant_bluez_iface(&target_iface) {
                    return false;
                }
                let mut ui_dirty = false;
                let entry = objs.entry(path).or_default();
                let props = entry.entry(target_iface.clone()).or_default();
                for (k, v) in changed {
                    if is_ui_relevant_bluez_prop(&target_iface, &k) {
                        ui_dirty = true;
                    }
                    props.insert(k, v);
                }
                for k in invalidated {
                    if is_ui_relevant_bluez_prop(&target_iface, &k) {
                        ui_dirty = true;
                    }
                    props.remove(&k);
                }
                ui_dirty
            }
            _ => false,
        }
    }

    pub fn snapshot(
        &self,
        include_discovered: bool,
        tracker: &mut BtPenTracker,
    ) -> Option<BtSnapshot> {
        let objs = self.objs.as_ref()?;
        let sysfs_bats = read_sysfs_hid_batteries();
        let (enabled, discovering, rows, pending_pen_recheck) =
            evaluate_bluez_objects(objs, include_discovered, tracker, &sysfs_bats, Instant::now());
        let peripherals = rows.into_iter().map(|(_, p)| p).collect();
        Some(BtSnapshot {
            enabled,
            discovering,
            peripherals,
            pending_pen_recheck,
        })
    }
}

fn is_ui_relevant_bluez_iface(iface: &str) -> bool {
    matches!(
        iface,
        "org.bluez.Adapter1" | "org.bluez.Device1" | "org.bluez.Battery1"
    )
}

fn is_ui_relevant_bluez_prop(iface: &str, prop: &str) -> bool {
    match iface {
        "org.bluez.Adapter1" => matches!(prop, "Powered" | "Discovering"),
        "org.bluez.Device1" => matches!(
            prop,
            "Address" | "Name" | "Alias" | "Icon" | "Paired" | "Connected" | "ServicesResolved"
        ),
        "org.bluez.Battery1" => prop == "Percentage",
        _ => false,
    }
}

async fn collect_bluez_objects(
    sys_bus: &zbus::Connection,
    include_discovered: bool,
    tracker: &mut BtPenTracker,
) -> Option<(bool, bool, Vec<(String, BtPeripheral)>, bool)> {
    let reply = sys_bus
        .call_method(
            Some("org.bluez"),
            "/",
            Some("org.freedesktop.DBus.ObjectManager"),
            "GetManagedObjects",
            &(),
        )
        .await
        .ok()?;
    let objs = reply.body().deserialize::<ManagedMap>().ok()?;
    let sysfs_bats = read_sysfs_hid_batteries();
    Some(evaluate_bluez_objects(
        &objs,
        include_discovered,
        tracker,
        &sysfs_bats,
        Instant::now(),
    ))
}

/// 0-fork BlueZ D-Bus snapshot for `tb520fu-shell` (with pen BLE debounce + HID battery fallback).
pub async fn query_bt_snapshot(
    sys_bus: &zbus::Connection,
    include_discovered: bool,
    tracker: &mut BtPenTracker,
) -> Option<BtSnapshot> {
    let (enabled, discovering, rows, pending_pen_recheck) =
        collect_bluez_objects(sys_bus, include_discovered, tracker).await?;
    let peripherals = rows.into_iter().map(|(_, p)| p).collect();
    Some(BtSnapshot {
        enabled,
        discovering,
        peripherals,
        pending_pen_recheck,
    })
}

/// 0-fork BlueZ D-Bus state for `tb520fu-settings` using the same shared `BtPenTracker`
/// (pen BLE debounce, BLE GATT battery cache, Qi isolation, and HID sysfs battery fallback).
pub async fn get_bt_state_tracked(
    sys_bus: &zbus::Connection,
    pen_docked_level: Option<u8>,
    tracker: &mut BtPenTracker,
) -> BtState {
    let Some((enabled, discovering, rows, _)) =
        collect_bluez_objects(sys_bus, true, tracker).await
    else {
        return BtState::default();
    };
    if !enabled {
        return BtState {
            enabled: false,
            discovering: false,
            paired: Vec::new(),
            discovered: Vec::new(),
        };
    }

    let mut paired = Vec::new();
    let mut discovered = Vec::new();
    for (path, p) in rows {
        let mut battery = p.battery_pct;
        if p.official_pen {
            if let Some(qi_lvl) = pen_docked_level {
                battery = Some(qi_lvl.min(100));
            }
        }
        let item = BtDeviceItem {
            path,
            mac: p.mac,
            name: p.name,
            kind_label: p.kind.label_zh().to_string(),
            paired: p.paired,
            connected: p.connected,
            battery,
        };
        if p.paired {
            paired.push(item);
        } else {
            discovered.push(item);
        }
    }

    paired.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| a.name.cmp(&b.name))
    });
    discovered.sort_by(|a, b| a.name.cmp(&b.name));

    BtState {
        enabled,
        discovering,
        paired,
        discovered,
    }
}

pub async fn get_bt_state(sys_bus: &zbus::Connection, pen_docked_level: Option<u8>) -> BtState {
    let mut tracker = BtPenTracker::new();
    get_bt_state_tracked(sys_bus, pen_docked_level, &mut tracker).await
}

pub async fn set_bt_enabled(sys_bus: &zbus::Connection, enabled: bool) -> bool {
    sys_bus
        .call_method(
            Some("org.bluez"),
            "/org/bluez/hci0",
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &("org.bluez.Adapter1", "Powered", Value::from(enabled)),
        )
        .await
        .is_ok()
}

pub async fn set_bt_discovery(sys_bus: &zbus::Connection, start: bool) -> bool {
    let method = if start {
        "StartDiscovery"
    } else {
        "StopDiscovery"
    };
    sys_bus
        .call_method(
            Some("org.bluez"),
            "/org/bluez/hci0",
            Some("org.bluez.Adapter1"),
            method,
            &(),
        )
        .await
        .is_ok()
}

pub async fn toggle_bt_connection(
    sys_bus: &zbus::Connection,
    dev_path: &str,
    currently_connected: bool,
) -> bool {
    let method = if currently_connected {
        "Disconnect"
    } else {
        "Connect"
    };
    sys_bus
        .call_method(
            Some("org.bluez"),
            dev_path,
            Some("org.bluez.Device1"),
            method,
            &(),
        )
        .await
        .is_ok()
}

/// Pair (if needed), trust, and connect/disconnect a Bluetooth device by MAC over BlueZ D-Bus.
pub async fn toggle_bt_device_by_mac(
    sys_bus: &zbus::Connection,
    mac: &str,
    disconnect: bool,
    paired: bool,
) -> bool {
    let dev_path = device_path_from_mac(mac);
    if dev_path.is_empty() {
        return false;
    }
    if disconnect {
        return toggle_bt_connection(sys_bus, &dev_path, true).await;
    }
    if !paired {
        let _ = sys_bus
            .call_method(
                Some("org.bluez"),
                dev_path.as_str(),
                Some("org.bluez.Device1"),
                "Pair",
                &(),
            )
            .await;
        let _ = sys_bus
            .call_method(
                Some("org.bluez"),
                dev_path.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "Set",
                &("org.bluez.Device1", "Trusted", Value::from(true)),
            )
            .await;
    }
    toggle_bt_connection(sys_bus, &dev_path, false).await
}

pub async fn pair_and_connect_bt(sys_bus: &zbus::Connection, dev_path: &str) -> Result<(), String> {
    sys_bus
        .call_method(
            Some("org.bluez"),
            dev_path,
            Some("org.bluez.Device1"),
            "Pair",
            &(),
        )
        .await
        .map_err(|e| format!("配对失败: {e}"))?;

    let _ = sys_bus
        .call_method(
            Some("org.bluez"),
            dev_path,
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &("org.bluez.Device1", "Trusted", Value::from(true)),
        )
        .await;

    let _ = sys_bus
        .call_method(
            Some("org.bluez"),
            dev_path,
            Some("org.bluez.Device1"),
            "Connect",
            &(),
        )
        .await;
    Ok(())
}

pub async fn forget_bt_device(sys_bus: &zbus::Connection, dev_path: &str) {
    let Ok(obj_path) = ObjectPath::try_from(dev_path) else {
        return;
    };
    let _ = sys_bus
        .call_method(
            Some("org.bluez"),
            "/org/bluez/hci0",
            Some("org.bluez.Adapter1"),
            "RemoveDevice",
            &(obj_path,),
        )
        .await;
}

/// `org.bluez.Agent1` implementation (`DisplayYesNo`) so pairing headphones/keyboards
/// displays a 6-digit passkey confirmation dialog directly inside `tb520fu-settings`.
pub struct BluezAgentIface {
    sys_bus: zbus::Connection,
    prompt_tx: mpsc::UnboundedSender<PairingPrompt>,
    pending_cancel: Arc<Mutex<Option<oneshot::Sender<bool>>>>,
}

impl BluezAgentIface {
    pub fn new(
        sys_bus: zbus::Connection,
        prompt_tx: mpsc::UnboundedSender<PairingPrompt>,
    ) -> Self {
        Self {
            sys_bus,
            prompt_tx,
            pending_cancel: Arc::new(Mutex::new(None)),
        }
    }

    async fn resolve_device_name(&self, dev_path: &str) -> String {
        self.sys_bus
            .call_method(
                Some("org.bluez"),
                dev_path,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.bluez.Device1", "Alias"),
            )
            .await
            .ok()
            .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
            .and_then(|v| String::try_from(v).ok())
            .unwrap_or_else(|| "蓝牙设备".into())
    }
}

#[zbus::interface(name = "org.bluez.Agent1")]
impl BluezAgentIface {
    #[zbus(name = "Release")]
    async fn release(&self) {}

    #[zbus(name = "RequestConfirmation")]
    async fn request_confirmation(
        &self,
        device: OwnedObjectPath,
        passkey: u32,
    ) -> zbus::fdo::Result<()> {
        let name = self.resolve_device_name(device.as_str()).await;
        let (tx, rx) = oneshot::channel();
        let _ = self.prompt_tx.send(PairingPrompt {
            device_path: device.to_string(),
            device_name: name,
            passkey: format!("{passkey:06}"),
            responder: tx,
        });
        match rx.await {
            Ok(true) => Ok(()),
            _ => Err(zbus::fdo::Error::Failed("Rejected".into())),
        }
    }

    #[zbus(name = "RequestAuthorization")]
    async fn request_authorization(&self, device: OwnedObjectPath) -> zbus::fdo::Result<()> {
        let name = self.resolve_device_name(device.as_str()).await;
        let (tx, rx) = oneshot::channel();
        let _ = self.prompt_tx.send(PairingPrompt {
            device_path: device.to_string(),
            device_name: name,
            passkey: "授权连接".into(),
            responder: tx,
        });
        match rx.await {
            Ok(true) => Ok(()),
            _ => Err(zbus::fdo::Error::Failed("Rejected".into())),
        }
    }

    #[zbus(name = "AuthorizeService")]
    async fn authorize_service(
        &self,
        device: OwnedObjectPath,
        uuid: String,
    ) -> zbus::fdo::Result<()> {
        // only auto-allow passive HID/stylus/audio/battery profiles from paired peers;
        // require explicit user confirmation for network/serial/OBEX/phonebook profiles.
        let lower = uuid.trim().to_ascii_lowercase();
        let short_id = lower
            .strip_suffix("-0000-1000-8000-00805f9b34fb")
            .and_then(|p| p.strip_prefix("0000"))
            .unwrap_or(lower.as_str());
        let is_safe_peripheral_profile = matches!(
            short_id,
            "110a" | "110b" | "110d" // A2DP Source / Sink / Advanced Audio
            | "110c" | "110e" | "110f" // AVRCP
            | "1108" | "1112" | "111e" | "111f" // HSP / HFP
            | "1124" | "1812" // Classic HID / BLE HOGP (stylus & keyboard)
            | "180f" | "180a" | "1800" | "1801" // Battery / DeviceInfo / GAP / GATT
        );
        if is_safe_peripheral_profile {
            return Ok(());
        }

        let name = self.resolve_device_name(&device).await;
        let (tx, rx) = oneshot::channel();
        let _ = self.prompt_tx.send(PairingPrompt {
            device_path: device.to_string(),
            device_name: name,
            passkey: format!("授权服务 {short_id}"),
            responder: tx,
        });
        match tokio::time::timeout(std::time::Duration::from_secs(30), rx).await {
            Ok(Ok(true)) => Ok(()),
            _ => Err(zbus::fdo::Error::Failed("Rejected".into())),
        }
    }

    #[zbus(name = "DisplayPasskey")]
    async fn display_passkey(&self, _device: OwnedObjectPath, _passkey: u32, _entered: u16) {}

    #[zbus(name = "Cancel")]
    async fn cancel(&self) {
        if let Some(tx) = self.pending_cancel.lock().await.take() {
            let _ = tx.send(false);
        }
    }
}

pub async fn register_pairing_agent(
    sys_bus: &zbus::Connection,
    prompt_tx: mpsc::UnboundedSender<PairingPrompt>,
) -> bool {
    let iface = BluezAgentIface::new(sys_bus.clone(), prompt_tx);
    let _ = sys_bus.object_server().at(AGENT_PATH, iface).await;
    let Ok(path) = ObjectPath::try_from(AGENT_PATH) else {
        return false;
    };
    let ok = sys_bus
        .call_method(
            Some("org.bluez"),
            "/org/bluez",
            Some("org.bluez.AgentManager1"),
            "RegisterAgent",
            &(path.clone(), "DisplayYesNo"),
        )
        .await
        .is_ok();
    if ok {
        let _ = sys_bus
            .call_method(
                Some("org.bluez"),
                "/org/bluez",
                Some("org.bluez.AgentManager1"),
                "RequestDefaultAgent",
                &(path,),
            )
            .await;
    }
    ok
}

pub async fn unregister_pairing_agent(sys_bus: &zbus::Connection) {
    if let Ok(path) = ObjectPath::try_from(AGENT_PATH) {
        let _ = sys_bus
            .call_method(
                Some("org.bluez"),
                "/org/bluez",
                Some("org.bluez.AgentManager1"),
                "UnregisterAgent",
                &(path,),
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pen_tracker_filters_transient_ble_flaps_and_caches_gatt_battery() {
        let mut tracker = BtPenTracker::new();
        let t0 = Instant::now();
        let mac = "02:00:00:00:4B:9F";

        // Unauthenticated transient connect (no Battery1, services_resolved=false) -> suppressed + recheck scheduled
        let (conn, bat, recheck) = tracker.stabilize_official_pen(mac, true, false, None, t0);
        assert!(!conn);
        assert_eq!(bat, None);
        assert!(recheck);

        // Still under 2.8s -> stays suppressed
        let (conn, _, recheck) = tracker.stabilize_official_pen(
            mac,
            true,
            false,
            None,
            t0 + Duration::from_millis(2000),
        );
        assert!(!conn);
        assert!(recheck);

        // GATT battery arrives -> immediately promoted to stable connected and cached
        let (conn, bat, recheck) = tracker.stabilize_official_pen(
            mac,
            true,
            true,
            Some(74),
            t0 + Duration::from_millis(2100),
        );
        assert!(conn);
        assert_eq!(bat, Some(74));
        assert!(!recheck);

        // Momentary Battery1 omission while still connected -> retains cached 74%
        let (conn, bat, _) = tracker.stabilize_official_pen(
            mac,
            true,
            true,
            None,
            t0 + Duration::from_millis(2500),
        );
        assert!(conn);
        assert_eq!(bat, Some(74));

        // Disconnect clears cache + debounce timestamp
        let (conn, bat, recheck) = tracker.stabilize_official_pen(
            mac,
            false,
            false,
            None,
            t0 + Duration::from_millis(3000),
        );
        assert!(!conn);
        assert_eq!(bat, None);
        assert!(!recheck);

        // Sustained >=2.8s link without Battery1 eventually promotes
        let t1 = t0 + Duration::from_secs(10);
        assert!(!tracker.stabilize_official_pen(mac, true, false, None, t1).0);
        let (conn, _, recheck) = tracker.stabilize_official_pen(
            mac,
            true,
            false,
            None,
            t1 + Duration::from_millis(PEN_BLE_DEBOUNCE_MS),
        );
        assert!(conn);
        assert!(!recheck);
    }

    #[test]
    fn sort_topbar_peripherals_isolates_qi_from_ble_and_sorts_by_battery() {
        let devs = vec![
            BtPeripheral {
                name: "Lenovo Tab Pen Pro".into(),
                mac: "02:00:00:00:4B:9F".into(),
                kind: BtDevKind::Stylus,
                battery_pct: Some(68),
                official_pen: true,
                paired: true,
                connected: true,
                charging: false,
            },
            BtPeripheral {
                name: "Sony WH-1000XM5".into(),
                mac: "AA:11".into(),
                kind: BtDevKind::Audio,
                battery_pct: Some(82),
                official_pen: false,
                paired: true,
                connected: true,
                charging: false,
            },
            BtPeripheral {
                name: "MX Anywhere 3S".into(),
                mac: "BB:22".into(),
                kind: BtDevKind::Mouse,
                battery_pct: Some(18),
                official_pen: false,
                paired: true,
                connected: true,
                charging: false,
            },
        ];

        // Undocked: MUST keep BLE 68%, ignoring stale Qi 100%
        let undocked = sort_topbar_peripherals(true, &devs, false, true, 100);
        assert_eq!(undocked.len(), 3);
        assert!(undocked[0].official_pen);
        assert_eq!(undocked[0].battery_pct, Some(68));
        assert!(!undocked[0].charging);
        assert_eq!(undocked[1].name, "MX Anywhere 3S");
        assert_eq!(undocked[2].name, "Sony WH-1000XM5");

        // Docked: Qi 96% overrides BLE while magnetically docked
        let docked = sort_topbar_peripherals(true, &devs, true, true, 96);
        assert_eq!(docked[0].battery_pct, Some(96));
        assert!(docked[0].charging);
    }

    #[test]
    fn official_pen_and_bluez_hints_cover_categories_case_and_suspects() {
        // 构造样例：官方手写笔型号与大小写匹配及非官方笔排除
        for pen in ["Lenovo Tab Pen Pro", "lenovo tab pen plus", "Tab Pen", "AP500U", "ap501u"] {
            assert!(is_official_pen(pen), "expected official pen: {pen}");
        }
        for other in ["", "Apple Pencil", "Surface Slim Pen", "Lenovo ThinkPad Keyboard", "Lenovo Buds"] {
            assert!(!is_official_pen(other), "expected non-official: {other}");
        }
        // 构造样例：名称含 "open" 的联想耳机（如 "Lenovo Open Earbuds"）不误判为官方手写笔
        assert!(!is_official_pen("Lenovo Open Earbuds"));

        // 构造样例：BtDevKind::from_bluez_hints 全 6 类图标与名称推断
        assert_eq!(BtDevKind::from_bluez_hints("input-tablet", "Wacom"), BtDevKind::Stylus);
        assert_eq!(BtDevKind::from_bluez_hints("", "Apple Pencil"), BtDevKind::Stylus);
        assert_eq!(BtDevKind::from_bluez_hints("input-keyboard", "K380"), BtDevKind::Keyboard);
        assert_eq!(BtDevKind::from_bluez_hints("", "Keychron K2"), BtDevKind::Keyboard);
        assert_eq!(BtDevKind::from_bluez_hints("input-mouse", "G304"), BtDevKind::Mouse);
        assert_eq!(BtDevKind::from_bluez_hints("", "MX Master 3S"), BtDevKind::Mouse);
        assert_eq!(BtDevKind::from_bluez_hints("audio-headset", "QC45"), BtDevKind::Audio);
        assert_eq!(BtDevKind::from_bluez_hints("", "INZONE Buds"), BtDevKind::Audio);
        assert_eq!(BtDevKind::from_bluez_hints("input-gaming", "8BitDo"), BtDevKind::Gamepad);
        assert_eq!(BtDevKind::from_bluez_hints("", "DualSense Wireless Controller"), BtDevKind::Gamepad);
        assert_eq!(BtDevKind::from_bluez_hints("", ""), BtDevKind::Other);
        assert_eq!(BtDevKind::from_bluez_hints("phone", "Pixel 9"), BtDevKind::Other);

        // 构造样例：优先参考明确 icon_hint 且名称匹配使用词边界，"OpenRun Pro" 不误判为手写笔
        assert_eq!(BtDevKind::from_bluez_hints("audio-headset", "OpenRun Pro"), BtDevKind::Audio);
        assert_eq!(BtDevKind::from_bluez_hints("", "OpenRun Pro"), BtDevKind::Other);
    }

    #[test]
    fn mac_helpers_cover_casing_separators_invalid_and_suspects() {
        // 构造样例：looks_like_raw_mac 大小写、冒号/连字符/紧凑格式与非法长度/字符
        assert!(looks_like_raw_mac("02:00:00:00:4B:9F"));
        assert!(looks_like_raw_mac("aa:bb:cc:dd:ee:ff"));
        assert!(looks_like_raw_mac("AA-BB-CC-DD-EE-FF"));
        assert!(!looks_like_raw_mac("  001122aabbcc\n"));
        assert!(!looks_like_raw_mac(""));
        assert!(!looks_like_raw_mac("02:00:00:00:4B"));
        assert!(!looks_like_raw_mac("02:00:00:00:4B:9F:00"));
        assert!(!looks_like_raw_mac("GG:00:00:00:4B:9F"));
        assert!(!looks_like_raw_mac("Sony WH-1000XM5"));

        // 构造样例：严格要求 6 组两位十六进制与统一 ':'/'-' 分隔符，拒绝纯 12 位数字与畸形分隔串
        assert!(!looks_like_raw_mac("123456789012"));
        assert!(!looks_like_raw_mac("---deadbeefcafe---"));
        assert!(!looks_like_raw_mac("02:00-00:00:4B:9F"));

        // 构造样例：device_path_from_mac 大小写及首尾空白转换
        assert_eq!(
            device_path_from_mac("02:00:00:00:4B:9F"),
            "/org/bluez/hci0/dev_02_00_00_00_4B_9F"
        );
        assert_eq!(
            device_path_from_mac("  aa:bb:cc:11:22:ef\n"),
            "/org/bluez/hci0/dev_AA_BB_CC_11_22_EF"
        );

        // 构造样例：连字符 MAC 统一规范化为下划线 D-Bus ObjectPath，非法/空输入返回空串拒绝构造畸形路径
        assert_eq!(
            device_path_from_mac("aa-bb-cc-dd-ee-ff"),
            "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"
        );
        assert_eq!(device_path_from_mac(""), "");
        assert_eq!(device_path_from_mac("not-a-mac"), "");
    }

    #[test]
    fn bluez_cache_filters_ble_rssi_spam_and_tracks_incremental_signals() {
        assert!(is_ui_relevant_bluez_iface("org.bluez.Device1"));
        assert!(is_ui_relevant_bluez_iface("org.bluez.Battery1"));
        assert!(!is_ui_relevant_bluez_iface("org.bluez.GattCharacteristic1"));
        assert!(!is_ui_relevant_bluez_prop("org.bluez.Device1", "RSSI"));
        assert!(!is_ui_relevant_bluez_prop("org.bluez.Device1", "ManufacturerData"));
        assert!(is_ui_relevant_bluez_prop("org.bluez.Device1", "Connected"));
        assert!(is_ui_relevant_bluez_prop("org.bluez.Battery1", "Percentage"));

        let mut cache = BluezCache::new();
        assert!(!cache.is_seeded());
        let mut root = ManagedMap::new();
        let mut adp_ifaces = HashMap::new();
        let mut adp_props = HashMap::new();
        adp_props.insert("Powered".into(), OwnedValue::from(true));
        adp_ifaces.insert("org.bluez.Adapter1".into(), adp_props);
        root.insert(
            OwnedObjectPath::try_from("/org/bluez/hci0").unwrap(),
            adp_ifaces,
        );
        cache.objs = Some(root);
        let mut tracker = BtPenTracker::new();
        let snap = cache.snapshot(false, &mut tracker).unwrap();
        assert!(snap.enabled);
        assert!(snap.peripherals.is_empty());
    }
}
