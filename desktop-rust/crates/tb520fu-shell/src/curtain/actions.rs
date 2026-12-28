// SPDX-License-Identifier: MIT
use super::*;

impl Curtain {
    pub(super) fn resolve_long_press_settings_page(&self, x: f32, y: f32) -> Option<&'static str> {
        match self.hits.hit_test(x, y)? {
            CcHit::WifiToggle | CcHit::WifiExpand => Some("wifi"),
            CcHit::BtToggle | CcHit::BtExpand => Some("bt"),
            CcHit::QuickToggle(
                QuickToggleId::AutoRotate
                | QuickToggleId::AutoBrightness
                | QuickToggleId::HighRefresh
                | QuickToggleId::NightLight
                | QuickToggleId::ReadingMode
                | QuickToggleId::DarkMode
                | QuickToggleId::Hdr
                | QuickToggleId::AspectScale,
            ) => Some("display"),
            CcHit::QuickToggle(QuickToggleId::KeepAwake | QuickToggleId::BypassPower) => {
                Some("power")
            }
            CcHit::QuickToggle(
                QuickToggleId::VirtualKeyboard | QuickToggleId::PenOrb | QuickToggleId::PenCorners,
            ) => Some("pen"),
            CcHit::QuickToggle(QuickToggleId::Mute | QuickToggleId::LiveCaptions) => Some("sound"),
            CcHit::QuickToggle(QuickToggleId::Dnd) => Some("notif"),
            CcHit::QuickToggle(QuickToggleId::Torch) => Some("sys"),
            CcHit::QuickToggle(QuickToggleId::LinkEdgeLock | QuickToggleId::ExtDisplay) => {
                Some("link")
            }
            _ => None,
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_hit(
        &mut self,
        x: f32,
        y: f32,
        sys: &SysSnapshot,
        _niri: &mut NiriSnapshot,
        prefs: &mut ShellPrefs,
        auto_rotate_flag: &AtomicBool,
        notifs: &mut Vec<NotifItem>,
    ) -> CurtainEffect {
        let Some(hit) = self.hits.hit_test(x, y) else {
            return CurtainEffect::None;
        };
        HapticEngine::global().pulse_norm(HapticKind::Tick, x / self.last_screen_w);

        match hit {
            CcHit::PortraitTab(t) => {
                self.portrait_tab = t;
            }
            CcHit::HeaderTileEditToggle => {
                crate::sys_state::request_gpu_boost(450);
                self.edit_tiles_open = !self.edit_tiles_open;
                self.edit_selected_idx = None;
                self.cc_scroll.scroll_into_view(0.0, 0.0, 0.0);
                if self.edit_tiles_open {
                    self.wifi_open = false;
                    set_wifi_drawer_open(false);
                    self.wifi_spring.set_target(0.0);
                    self.bt_open = false;
                    self.bt_spring.set_target(0.0);
                    set_bt_discovery(false);
                    self.wifi_pw_ssid = None;
                    self.wifi_pw_buf.clear();
                    return CurtainEffect::HideInlineOsk;
                }
            }
            CcHit::TileEditSelectOrSwap(idx) => {
                let mut cur = tb520fu_sys::config::normalize_cc_tiles(&prefs.cc_tiles);
                if idx < cur.len() {
                    match self.edit_selected_idx {
                        None => {
                            self.edit_selected_idx = Some(idx);
                        }
                        Some(prev) if prev == idx => {
                            self.edit_selected_idx = None;
                        }
                        Some(prev) if prev < cur.len() => {
                            let item = cur.remove(prev);
                            cur.insert(idx, item);
                            self.edit_selected_idx = None;
                            prefs.cc_tiles = cur;
                            BackendIntent::tiles(prefs);
                        }
                        Some(_) => {
                            self.edit_selected_idx = Some(idx);
                        }
                    }
                }
            }
            CcHit::TileEditRemove(qid) => {
                let mut cur = tb520fu_sys::config::normalize_cc_tiles(&prefs.cc_tiles);
                if cur.len() > 1 {
                    cur.retain(|id| id != qid.as_id());
                    if !cur.is_empty() {
                        prefs.cc_tiles = cur;
                        self.edit_selected_idx = None;
                        BackendIntent::tiles(prefs);
                    }
                }
            }
            CcHit::TileEditAdd(qid) => {
                let mut cur = tb520fu_sys::config::normalize_cc_tiles(&prefs.cc_tiles);
                let id_str = qid.as_id().to_string();
                if !cur.contains(&id_str) {
                    cur.push(id_str);
                    prefs.cc_tiles = cur;
                    self.edit_selected_idx = None;
                    BackendIntent::tiles(prefs);
                }
            }
            CcHit::TileEditReset => {
                prefs.cc_tiles = tb520fu_sys::config::DEFAULT_CC_TILES
                    .iter()
                    .map(|&s| s.to_string())
                    .collect();
                self.edit_selected_idx = None;
                BackendIntent::tiles(prefs);
            }
            CcHit::HeaderPowerToggle => {
                crate::sys_state::request_gpu_boost(450);
                self.power_open = !self.power_open;
                self.android_confirm_until = None;
                self.power_spring
                    .set_target(if self.power_open { 1.0 } else { 0.0 });
            }
            CcHit::PowerReboot => {
                self.close();
                system_reboot();
            }

            CcHit::PowerRebootAndroid => {
                self.android_confirm_until =
                    Some(Instant::now() + std::time::Duration::from_millis(3800));
            }
            CcHit::ConfirmAndroid => {
                if self
                    .android_confirm_until
                    .take()
                    .is_some_and(|end| Instant::now() < end)
                {
                    self.close();
                    system_reboot_android();
                }
            }
            CcHit::CancelAndroid => self.android_confirm_until = None,
            CcHit::PowerShutdown => {
                self.close();
                system_poweroff();
            }
            CcHit::WifiToggle => {
                let next = !sys.wifi_on;
                set_wifi_enabled(next);
                if next && self.wifi_open {
                    self.wifi_scan_until =
                        Some(Instant::now() + std::time::Duration::from_millis(4200));
                    trigger_wifi_scan();
                } else if !next {
                    self.wifi_pw_ssid = None;
                    self.wifi_pw_buf.clear();
                    return CurtainEffect::HideInlineOsk;
                }
            }
            CcHit::WifiExpand => {
                crate::sys_state::request_gpu_boost(500);
                self.wifi_open = !self.wifi_open;
                set_wifi_drawer_open(self.wifi_open);
                self.wifi_spring
                    .set_target(if self.wifi_open { 1.0 } else { 0.0 });
                if self.wifi_open {
                    self.wifi_scroll.scroll_into_view(0.0, 0.0, 0.0);
                    if self.bt_open {
                        self.bt_open = false;
                        self.bt_spring.set_target(0.0);
                        set_bt_discovery(false);
                    }
                    if sys.wifi_on {
                        self.wifi_scan_until =
                            Some(Instant::now() + std::time::Duration::from_millis(4200));
                        trigger_wifi_scan();
                    }
                } else {
                    self.wifi_pw_ssid = None;
                    self.wifi_pw_buf.clear();
                    return CurtainEffect::HideInlineOsk;
                }
            }
            CcHit::WifiRescan => {
                if sys.wifi_on {
                    self.wifi_scan_until =
                        Some(Instant::now() + std::time::Duration::from_millis(4200));
                    trigger_wifi_scan();
                }
            }
            CcHit::WifiSelect {
                ssid,
                secured,
                saved,
                active,
            } => {
                let ssid = ssid.as_str();
                if !sys.wifi_on
                    || !sys.wifi_list.iter().any(|net| {
                        net.ssid == ssid
                            && net.saved == saved
                            && net.secured == secured
                            && net.active == active
                    })
                {
                    return CurtainEffect::None;
                }
                let ssid = ssid.to_owned();
                if active {
                    return CurtainEffect::None;
                }
                if saved || !secured {
                    self.wifi_pw_ssid = None;
                    self.wifi_pw_buf.clear();
                    connect_wifi_ssid(ssid);
                    return CurtainEffect::HideInlineOsk;
                }
                if self.wifi_pw_ssid.as_deref() == Some(ssid.as_str()) {
                    self.wifi_pw_ssid = None;
                    self.wifi_pw_buf.clear();
                    return CurtainEffect::HideInlineOsk;
                }
                self.wifi_pw_ssid = Some(ssid);
                self.reveal_password = true;
                self.wifi_pw_buf.clear();
                return CurtainEffect::OpenOskForWifiPassword;
            }
            CcHit::WifiClear => self.wifi_pw_buf.clear(),
            CcHit::WifiPasswordInput => {
                return CurtainEffect::OpenOskForWifiPassword;
            }
            CcHit::WifiSubmitPassword => {
                if self.submit_wifi_password() {
                    return CurtainEffect::HideInlineOsk;
                }
            }
            CcHit::BtToggle => {
                let next = !sys.bt_on;
                set_bt_enabled(next);
                if next && self.bt_open {
                    set_bt_discovery(true);
                } else if !next {
                    set_bt_discovery(false);
                }
            }
            CcHit::BtExpand => {
                crate::sys_state::request_gpu_boost(500);
                self.bt_open = !self.bt_open;
                self.bt_spring
                    .set_target(if self.bt_open { 1.0 } else { 0.0 });
                if self.bt_open {
                    self.bt_scroll.scroll_into_view(0.0, 0.0, 0.0);
                    if self.wifi_open {
                        self.wifi_open = false;
                        set_wifi_drawer_open(false);
                        self.wifi_spring.set_target(0.0);
                        self.wifi_pw_ssid = None;
                        self.wifi_pw_buf.clear();
                    }
                    if sys.bt_on {
                        set_bt_discovery(true);
                    }
                    return CurtainEffect::HideInlineOsk;
                } else {
                    set_bt_discovery(false);
                }
            }
            CcHit::BtRescan => {
                if sys.bt_on {
                    set_bt_discovery(true);
                }
            }
            CcHit::BtDevice {
                mac,
                connected,
                paired,
            } => {
                if !sys.bt_on
                    || !sys.bt_peripherals.iter().any(|d| {
                        d.mac == mac.as_str() && d.connected == connected && d.paired == paired
                    })
                {
                    return CurtainEffect::None;
                }
                let mac = mac.as_str().to_owned();
                toggle_bt_device_mac(mac, connected, paired);
            }
            CcHit::MediaPrev => media_cmd("previous"),
            CcHit::MediaPlayPause => {
                media_cmd("play-pause");
            }
            CcHit::MediaNext => media_cmd("next"),
            CcHit::ClearAllNotifs => {
                for n in notifs.drain(..) {
                    crate::notifications::notify_dismissed(n.id);
                }
            }
            CcHit::DismissNotif(id) => {
                let activate = notifs.iter().any(|n| n.id == id && n.has_default_action);
                notifs.retain(|n| n.id != id);
                if activate {
                    crate::notifications::invoke_default_action(id);
                    self.close();
                } else {
                    crate::notifications::notify_dismissed(id);
                }
            }
            CcHit::QuickToggle(qid) => {
                return self.activate_quick_toggle(qid, sys, prefs, auto_rotate_flag);
            }
        }
        CurtainEffect::None
    }
}
