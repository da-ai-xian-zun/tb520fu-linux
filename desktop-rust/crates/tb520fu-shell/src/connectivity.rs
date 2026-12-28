// SPDX-License-Identifier: MIT
use crate::sys_state::{SysSnapshot, WifiLinkState, WiredKind, WiredLinkState};
use tb520fu_ui::svg_icons::{bluetooth_icon, wifi_icon, wired_icon, WifiIconState};

/// One snapshot supplies both presentations. Wired access can coexist with
/// a failed Wi-Fi association, so keep the two indicators independent.
pub(crate) struct ConnectionIcons {
    pub wifi: &'static str,
    pub wired: Option<&'static str>,
    pub bluetooth: &'static str,
    pub bt_count: usize,
}

impl ConnectionIcons {
    pub fn new(sys: &SysSnapshot, wifi: &WifiLinkState) -> Self {
        let wifi = wifi_icon(match wifi {
            WifiLinkState::RadioOff => WifiIconState::RadioOff,
            WifiLinkState::Disconnected => WifiIconState::Disconnected,
            WifiLinkState::Connecting { .. } => WifiIconState::Connecting,
            WifiLinkState::Connected { signal, .. } => WifiIconState::Connected(*signal),
            WifiLinkState::Failed { .. } => WifiIconState::Failed,
        });
        let wired = wired_icon(
            sys.wired_link.is_connected(),
            matches!(
                sys.wired_link,
                WiredLinkState::Connected {
                    kind: WiredKind::UsbTether,
                    ..
                }
            ),
        );
        let bt_count = if sys.bt_on {
            sys.bt_peripherals
                .iter()
                .filter(|d| d.connected)
                .count()
                .max(usize::from(!sys.bt_device.is_empty()))
        } else {
            0
        };
        Self {
            wifi,
            wired,
            bluetooth: bluetooth_icon(sys.bt_on, bt_count),
            bt_count,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wifi_states_and_signal_boundaries_use_the_same_mapping() {
        let mut sys = SysSnapshot {
            wifi_on: true,
            ..Default::default()
        };
        for (state, icon) in [
            (WifiLinkState::Disconnected, "wifi_idle"),
            (
                WifiLinkState::Connecting {
                    signal: 50,
                    ssid: "guest".into(),
                },
                "wifi_connecting",
            ),
            (
                WifiLinkState::Failed {
                    ssid: "guest".into(),
                },
                "wifi_alert",
            ),
        ] {
            sys.wifi_link = state;
            assert_eq!(
                ConnectionIcons::new(&sys, &sys.effective_wifi_link()).wifi,
                icon
            );
        }
        for (signal, icon) in [
            (0, "wifi_1"),
            (33, "wifi_1"),
            (34, "wifi_2"),
            (66, "wifi_2"),
            (67, "wifi_3"),
            (100, "wifi_3"),
        ] {
            sys.wifi_link = WifiLinkState::Connected {
                ssid: "guest".into(),
                signal,
            };
            assert_eq!(
                ConnectionIcons::new(&sys, &sys.effective_wifi_link()).wifi,
                icon
            );
        }
        sys.wifi_on = false;
        assert_eq!(
            ConnectionIcons::new(&sys, &sys.effective_wifi_link()).wifi,
            "wifi_off"
        );
    }

    #[test]
    fn concurrent_wired_network_does_not_hide_a_wifi_failure() {
        let mut sys = SysSnapshot {
            wifi_on: true,
            wifi_link: WifiLinkState::Failed {
                ssid: "guest".into(),
            },
            ..Default::default()
        };
        for (kind, name) in [
            (WiredKind::UsbTether, "usb_tether"),
            (WiredKind::DockEthernet, "ethernet"),
        ] {
            sys.wired_link = WiredLinkState::Connected {
                iface: "eth0".into(),
                ip4: String::new(),
                kind,
            };
            let icons = ConnectionIcons::new(&sys, &sys.effective_wifi_link());
            assert_eq!(icons.wired, Some(name));
            assert_eq!(icons.wifi, "wifi_alert");
        }
    }

    #[test]
    fn bluetooth_legacy_device_and_radio_off() {
        let mut sys = SysSnapshot {
            bt_on: true,
            ..Default::default()
        };
        let link = sys.effective_wifi_link();
        assert_eq!(
            ConnectionIcons::new(&sys, &link).bluetooth,
            "bluetooth_idle"
        );
        sys.bt_device = "Headset".into();
        assert_eq!(
            ConnectionIcons::new(&sys, &link).bluetooth,
            "bluetooth_connected"
        );
        sys.bt_on = false;
        assert_eq!(ConnectionIcons::new(&sys, &link).bluetooth, "bluetooth_off");
    }
}
