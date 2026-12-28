// SPDX-License-Identifier: MIT
use serde_json::Value;
use std::sync::Arc;
use tb520fu_sys::bluetooth::BtSnapshot;
use tb520fu_sys::config::UnifiedConfig;
use tb520fu_sys::posture::PhysicalPosture;
use tb520fu_sys::wifi::WifiState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Page {
    Appearance,
    Display,
    Window,
    ControlCenter,
    Power,
    Hardware,
    Notifications,
    Input,
    Osk,
    Topbar,
    Network,
    Devices,
}

pub(crate) const PAGES: [(Page, &str, &str); 12] = [
    (Page::Appearance, "外观", "theme"),
    (Page::Display, "显示", "display"),
    (Page::Window, "窗口", "split"),
    (Page::ControlCenter, "控制中心", "grid"),
    (Page::Power, "电源", "battery_charging"),
    (Page::Hardware, "硬件", "sliders"),
    (Page::Notifications, "通知", "bell"),
    (Page::Input, "输入", "mouse"),
    (Page::Osk, "软键盘", "keyboard"),
    (Page::Topbar, "顶栏", "dock"),
    (Page::Network, "网络", "wifi"),
    (Page::Devices, "设备与互联", "link_mesh"),
];

impl Page {
    /// Includes the long-press destinations sent by the shell control center.
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "appearance" => Self::Appearance,
            "display" => Self::Display,
            "window" => Self::Window,
            "control_center" => Self::ControlCenter,
            "power" => Self::Power,
            "hardware" | "sys" | "sound" => Self::Hardware,
            "notifications" | "notif" => Self::Notifications,
            "input" | "pen" => Self::Input,
            "osk" => Self::Osk,
            "topbar" => Self::Topbar,
            "network" | "wifi" => Self::Network,
            "devices" | "bt" | "link" => Self::Devices,
            _ => return None,
        })
    }

    pub fn title(self) -> &'static str {
        PAGES[self as usize].1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Field(pub &'static str, pub &'static str);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    Toggle,
    Text(&'static str),
    Number(i32),
    Percent(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Edit(pub Field, pub Change);

impl Field {
    pub fn read(self, cfg: &UnifiedConfig) -> Option<Value> {
        cfg.get_schema_field_json(self.0, self.1)
    }
}

impl Edit {
    // Resolve a toggle against the latest locked value, including preceding taps.
    pub fn apply(self, cfg: &mut UnifiedConfig) -> bool {
        let Self(field, change) = self;
        let value = match change {
            Change::Toggle => match field.read(cfg) {
                Some(Value::Bool(on)) => Value::Bool(!on),
                _ => return false,
            },
            Change::Text(s) => s.into(),
            Change::Number(n) => n.into(),
            Change::Percent(n) => (f64::from(n) / 100.0).into(),
        };
        cfg.set_schema_field_json(field.0, field.1, &value)
    }
}

#[derive(Default)]
pub(crate) struct Devices {
    pub bluetooth: Option<BtSnapshot>,
    pub posture: Option<PhysicalPosture>,
    pub peers: Option<usize>,
}

pub(crate) enum Event {
    Config(Arc<UnifiedConfig>),
    Saved(Arc<UnifiedConfig>, Edit),
    Failed(Edit),
    WatchUnavailable,
    Network(Option<WifiState>),
    Devices(Devices),
    SystemResult { page: Page, message: Option<String> },
    Closed,
}

pub(crate) struct Model {
    pub page: Page,
    pub config: Arc<UnifiedConfig>,
    pub network: Option<WifiState>,
    pub devices: Devices,
    pub failed: Option<Edit>,
    pub watching: bool,
    pub system_error: Option<String>,
}

impl Model {
    pub fn new(config: Arc<UnifiedConfig>) -> Self {
        Self {
            page: Page::Appearance,
            config,
            network: None,
            devices: Devices::default(),
            failed: None,
            watching: true,
            system_error: None,
        }
    }

    pub fn accept(&mut self, event: Event) {
        match event {
            Event::Config(cfg) => self.config = cfg,
            Event::Saved(cfg, edit) => {
                self.config = cfg;
                if self.failed.is_some_and(|e| e.0 == edit.0) {
                    self.failed = None;
                }
            }
            Event::Failed(edit) => self.failed = Some(edit),
            Event::WatchUnavailable => self.watching = false,
            Event::Network(state) => self.network = state,
            Event::Devices(state) => self.devices = state,
            Event::SystemResult { page, message } => {
                if self.page == page {
                    self.system_error = message;
                }
            }
            Event::Closed => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages;
    use tb520fu_sys::config::CONFIG_SCHEMA;

    #[test]
    fn navigation_order_and_titles_are_stable() {
        assert_eq!(
            PAGES.map(|(page, _, _)| page.title()),
            [
                "外观",
                "显示",
                "窗口",
                "控制中心",
                "电源",
                "硬件",
                "通知",
                "输入",
                "软键盘",
                "顶栏",
                "网络",
                "设备与互联",
            ]
        );
        for (index, (page, _, _)) in PAGES.iter().enumerate() {
            assert_eq!(*page as usize, index);
        }
    }

    #[test]
    fn shell_long_press_destinations_open_the_expected_pages() {
        for (name, page) in [
            ("wifi", Page::Network),
            ("bt", Page::Devices),
            ("display", Page::Display),
            ("power", Page::Power),
            ("pen", Page::Input),
            ("sound", Page::Hardware),
            ("notif", Page::Notifications),
            ("sys", Page::Hardware),
            ("link", Page::Devices),
        ] {
            assert_eq!(Page::parse(name), Some(page));
        }
        assert_eq!(Page::parse("unknown"), None);
    }

    #[test]
    fn failed_edit_preserves_last_snapshot_and_can_be_retried() {
        let original = Arc::new(UnifiedConfig::default());
        let mut model = Model::new(original.clone());
        let edit = Edit(Field("display", "night_light"), Change::Toggle);
        model.accept(Event::Failed(edit));
        assert!(Arc::ptr_eq(&original, &model.config));
        model.accept(Event::Config(original.clone()));
        assert_eq!(model.failed, Some(edit));
        let mut next = (*original).clone();
        assert!(edit.apply(&mut next));
        model.accept(Event::Saved(Arc::new(next), edit));
        assert!(model.config.display.night_light);
        assert_eq!(model.failed, None);
    }

    #[test]
    fn every_schema_field_has_one_settings_page_binding() {
        for meta in CONFIG_SCHEMA {
            let field = Field(meta.section, meta.key);
            let count = PAGES
                .iter()
                .filter(|(page, _, _)| pages::fields(*page).contains(&field))
                .count();
            assert_eq!(count, 1, "{}.{}", meta.section, meta.key);
        }
    }

    #[test]
    fn bounded_edits_use_config_store_normalization() {
        let mut cfg = UnifiedConfig::default();
        assert!(Edit(Field("window", "gaps"), Change::Number(100)).apply(&mut cfg));
        assert_eq!(cfg.window.gaps, 64);
        assert!(Edit(Field("hardware", "charge_limit"), Change::Number(1)).apply(&mut cfg));
        assert_eq!(cfg.hardware.charge_limit, 50);
        assert!(Edit(Field("display", "ext_position"), Change::Text("diagonal")).apply(&mut cfg));
        assert_eq!(cfg.display.ext_position, "right");
        assert!(!Edit(Field("window", "missing"), Change::Toggle).apply(&mut cfg));
    }

    #[test]
    fn system_error_is_visible_until_successful_refresh() {
        let mut model = Model::new(Arc::new(UnifiedConfig::default()));
        model.page = Page::Network;
        model.accept(Event::SystemResult {
            page: Page::Network,
            message: Some("操作失败".into()),
        });
        assert_eq!(model.system_error.as_deref(), Some("操作失败"));
        model.accept(Event::SystemResult {
            page: Page::Network,
            message: None,
        });
        assert!(model.system_error.is_none());
    }
}
