// SPDX-License-Identifier: MIT
//! Lightweight zero-GUI-memory System Tray (`org.kde.StatusNotifierItem` + `com.canonical.dbusmenu`)
//! hosted directly inside `tb520fu-clipd` over session D-Bus (`zbus`).
//!
//! Works natively on both **KDE Plasma Wayland** (`laptop`, `workstation`, `handheld`) AND
//! **Tablet Niri `tb520fu-shell`** (`tray.rs` SNI host)!
//! - Left click (`Activate`): launches / focuses the standalone `tb520fu-link-panel` window.
//! - Right click (`com.canonical.dbusmenu` at `/MenuBar`):
//!   - 打开并肩控制台
//!   - 锁定当前屏幕边缘 (Ctrl+Alt+L) [checkmark]
//!   - 多设备扬声器同步齐奏 [checkmark]
//!   - 临时 Wi-Fi 无线添头 [checkmark]
//!   - 打开接收文件夹

use std::collections::HashMap;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Str, StructureBuilder, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayStatusView {
    pub visible: bool,
    pub peer_count: usize,
    pub edge_locked: bool,
    pub ext_display_on: bool,
    pub speaker_matrix_on: bool,
    pub wifi_override: bool,
    pub title: String,
}

impl Default for TrayStatusView {
    fn default() -> Self {
        Self {
            visible: true,
            peer_count: 0,
            edge_locked: false,
            ext_display_on: false,
            speaker_matrix_on: false,
            wifi_override: false,
            title: "并肩控制台 (独立待命)".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayQuickAction {
    OpenPanel,
    ToggleEdgeLock,
    ToggleExtDisplay,
    ToggleSpeakerMatrix,
    ToggleWifiOverride,
    OpenInboxFolder,
}

#[derive(Clone)]
pub struct TrayHandle {
    state: Arc<Mutex<(TrayStatusView, u32)>>,
    notify_tx: tokio::sync::mpsc::UnboundedSender<()>,
}

impl TrayHandle {
    pub fn update(&self, next: TrayStatusView) {
        let changed = {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if g.0 != next {
                g.0 = next;
                g.1 = g.1.wrapping_add(1).max(1);
                true
            } else {
                false
            }
        };
        if changed {
            let _ = self.notify_tx.send(());
        }
    }
}

pub fn spawn_panel_process() {
    let exe_candidate = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("tb520fu-link-panel")))
        .filter(|p| p.is_file());
    let bin = exe_candidate
        .as_deref()
        .and_then(|p| p.to_str())
        .unwrap_or("tb520fu-link-panel");
    let _ = Command::new(bin).spawn();
}

/// Render a crisp 32x32 network-byte-order ARGB32 two-screen link icon in memory
/// (cyan-blue when peers connected, amber badge when edge-locked, cool slate when standalone).
pub fn render_sni_icon_argb32(size: i32, peers: usize, locked: bool) -> (i32, i32, Vec<u8>) {
    let s = size.clamp(16, 64) as usize;
    let mut buf = vec![0u8; s * s * 4];

    let (pri_r, pri_g, pri_b) = if locked {
        (245u8, 158u8, 11u8) // Amber lock highlight
    } else if peers > 0 {
        (56u8, 189u8, 248u8) // Sky-cyan active link
    } else {
        (148u8, 163u8, 184u8) // Slate idle
    };

    let mut put = |x: usize, y: usize, a: u8, r: u8, g: u8, b: u8| {
        if x < s && y < s {
            let i = (y * s + x) * 4;
            buf[i] = a;
            buf[i + 1] = r;
            buf[i + 2] = g;
            buf[i + 3] = b;
        }
    };

    // Left monitor frame [2..17, 5..19] (scaled proportionally to `s`)
    let scale = |v: usize| (v * s) / 32;
    let draw_rect = |put_fn: &mut dyn FnMut(usize, usize, u8, u8, u8, u8),
                     x0: usize,
                     y0: usize,
                     x1: usize,
                     y1: usize,
                     border_only: bool,
                     col: (u8, u8, u8, u8)| {
        for y in y0..=y1 {
            for x in x0..=x1 {
                let on_edge = x <= x0 + 1 || x + 1 >= x1 || y <= y0 + 1 || y + 1 >= y1;
                if !border_only || on_edge {
                    put_fn(x, y, col.0, col.1, col.2, col.3);
                }
            }
        }
    };

    // Soft dark backing fill inside monitors for high contrast on both light & dark bars
    draw_rect(
        &mut put,
        scale(3),
        scale(7),
        scale(16),
        scale(20),
        false,
        (200, 15, 23, 42),
    );
    draw_rect(
        &mut put,
        scale(16),
        scale(10),
        scale(29),
        scale(24),
        false,
        (200, 15, 23, 42),
    );

    // Monitor outlines
    draw_rect(
        &mut put,
        scale(2),
        scale(6),
        scale(17),
        scale(21),
        true,
        (255, pri_r, pri_g, pri_b),
    );
    draw_rect(
        &mut put,
        scale(15),
        scale(9),
        scale(30),
        scale(25),
        true,
        (255, pri_r, pri_g, pri_b),
    );

    // Glowing shared-edge portal seam at x = scale(15..17), y = scale(10..20)
    let seam_col = if locked {
        (255, 251, 191, 36)
    } else if peers > 0 {
        (255, 52, 211, 153) // Emerald active portal seam
    } else {
        (220, 148, 163, 184)
    };
    draw_rect(
        &mut put,
        scale(15),
        scale(10),
        scale(17),
        scale(20),
        false,
        seam_col,
    );

    (s as i32, s as i32, buf)
}

struct SniIface {
    state: Arc<Mutex<(TrayStatusView, u32)>>,
    action_tx: tokio::sync::mpsc::UnboundedSender<TrayQuickAction>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl SniIface {
    #[zbus(property)]
    fn category(&self) -> &'static str {
        "Hardware"
    }

    #[zbus(property)]
    fn id(&self) -> &'static str {
        "tb520fu-link"
    }

    #[zbus(property)]
    fn title(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .title
            .clone()
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        let vis = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .visible;
        if vis { "Active" } else { "Passive" }
    }

    #[zbus(property)]
    fn icon_name(&self) -> &'static str {
        ""
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> &'static str {
        ""
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner()).0.clone();
        vec![
            render_sni_icon_argb32(32, st.peer_count, st.edge_locked),
            render_sni_icon_argb32(24, st.peer_count, st.edge_locked),
        ]
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn menu(&self) -> OwnedObjectPath {
        ObjectPath::from_str_unchecked("/MenuBar").into()
    }

    #[zbus(property)]
    fn tool_tip(&self) -> (String, Vec<(i32, i32, Vec<u8>)>, String, String) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner()).0.clone();
        let sub = if st.edge_locked {
            "屏幕边缘已锁定 (Ctrl+Alt+L 解锁)".to_string()
        } else if st.peer_count > 0 {
            format!("已连接 {} 台并肩设备 · 左键打开控制台", st.peer_count)
        } else {
            "等待有线连接入网 · 左键打开控制台".to_string()
        };
        (String::new(), Vec::new(), st.title, sub)
    }

    fn activate(&self, _x: i32, _y: i32) {
        let _ = self.action_tx.send(TrayQuickAction::OpenPanel);
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {
        let _ = self.action_tx.send(TrayQuickAction::ToggleEdgeLock);
    }

    fn context_menu(&self, _x: i32, _y: i32) {
        let _ = self.action_tx.send(TrayQuickAction::OpenPanel);
    }

    fn scroll(&self, _delta: i32, _orientation: &str) {}

    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

struct DbusMenuIface {
    state: Arc<Mutex<(TrayStatusView, u32)>>,
    action_tx: tokio::sync::mpsc::UnboundedSender<TrayQuickAction>,
}

fn make_menu_item(id: i32, label: &str, enabled: bool, checkmark: Option<bool>) -> OwnedValue {
    let mut props: HashMap<String, OwnedValue> = HashMap::new();
    props.insert(
        "label".into(),
        Value::Str(Str::from(label.to_string()))
            .try_to_owned()
            .unwrap(),
    );
    props.insert("enabled".into(), Value::Bool(enabled).try_to_owned().unwrap());
    props.insert("visible".into(), Value::Bool(true).try_to_owned().unwrap());
    if let Some(checked) = checkmark {
        props.insert(
            "toggle-type".into(),
            Value::Str(Str::from("checkmark")).try_to_owned().unwrap(),
        );
        props.insert(
            "toggle-state".into(),
            Value::I32(if checked { 1 } else { 0 })
                .try_to_owned()
                .unwrap(),
        );
    }
    let children: Vec<OwnedValue> = Vec::new();
    let st = StructureBuilder::new()
        .add_field(id)
        .add_field(props)
        .add_field(children)
        .build()
        .unwrap();
    Value::Structure(st).try_to_owned().unwrap()
}

fn make_separator(id: i32) -> OwnedValue {
    let mut props: HashMap<String, OwnedValue> = HashMap::new();
    props.insert(
        "type".into(),
        Value::Str(Str::from("separator")).try_to_owned().unwrap(),
    );
    props.insert("visible".into(), Value::Bool(true).try_to_owned().unwrap());
    let children: Vec<OwnedValue> = Vec::new();
    let st = StructureBuilder::new()
        .add_field(id)
        .add_field(props)
        .add_field(children)
        .build()
        .unwrap();
    Value::Structure(st).try_to_owned().unwrap()
}

fn build_menu_tree(st: &TrayStatusView) -> (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>) {
    let mut root_props: HashMap<String, OwnedValue> = HashMap::new();
    root_props.insert(
        "children-display".into(),
        Value::Str(Str::from("submenu")).try_to_owned().unwrap(),
    );
    let status_lbl = if st.peer_count > 0 {
        format!("已连接 {} 台设备", st.peer_count)
    } else {
        "当前无有线对端在线".to_string()
    };
    let children = vec![
        make_menu_item(1, "打开并肩控制台…", true, None),
        make_menu_item(2, &status_lbl, false, None),
        make_separator(3),
        make_menu_item(4, "锁定屏幕边缘 (Ctrl+Alt+L)", true, Some(st.edge_locked)),
        make_menu_item(
            9,
            "有线扩展副屏 (3K 120Hz)",
            st.peer_count > 0 || st.ext_display_on,
            Some(st.ext_display_on),
        ),
        make_menu_item(
            5,
            "多设备扬声器同步齐奏",
            st.peer_count > 0 || st.speaker_matrix_on,
            Some(st.speaker_matrix_on),
        ),
        make_menu_item(6, "临时 Wi-Fi 无线添头", true, Some(st.wifi_override)),
        make_separator(7),
        make_menu_item(8, "打开并肩接收文件夹", true, None),
    ];
    (0, root_props, children)
}

#[interface(name = "com.canonical.dbusmenu")]
impl DbusMenuIface {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        "normal"
    }

    fn get_layout(
        &self,
        parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> (u32, (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>)) {
        let (st, rev) = self.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if parent_id == 0 {
            (rev, build_menu_tree(&st))
        } else {
            (rev, (parent_id, HashMap::new(), Vec::new()))
        }
    }

    fn get_group_properties(
        &self,
        _ids: Vec<i32>,
        _property_names: Vec<String>,
    ) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        Vec::new()
    }

    fn get_property(&self, _id: i32, _name: &str) -> OwnedValue {
        Value::Str(Str::from("")).try_to_owned().unwrap()
    }

    fn event(&self, id: i32, event_id: &str, _data: OwnedValue, _timestamp: u32) {
        if event_id != "clicked" {
            return;
        }
        let act = match id {
            1 => Some(TrayQuickAction::OpenPanel),
            4 => Some(TrayQuickAction::ToggleEdgeLock),
            9 => Some(TrayQuickAction::ToggleExtDisplay),
            5 => Some(TrayQuickAction::ToggleSpeakerMatrix),
            6 => Some(TrayQuickAction::ToggleWifiOverride),
            8 => Some(TrayQuickAction::OpenInboxFolder),
            _ => None,
        };
        if let Some(a) = act {
            let _ = self.action_tx.send(a);
        }
    }

    fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        for (id, ev, data, ts) in events {
            self.event(id, &ev, data, ts);
        }
        Vec::new()
    }

    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    fn about_to_show_group(&self, _ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        (Vec::new(), Vec::new())
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;
}

pub fn spawn_sni_tray(
    initial: TrayStatusView,
    action_tx: tokio::sync::mpsc::UnboundedSender<TrayQuickAction>,
) -> TrayHandle {
    let state = Arc::new(Mutex::new((initial, 1u32)));
    let (notify_tx, mut notify_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let state_bg = state.clone();

    tokio::spawn(async move {
        let Ok(conn) = zbus::Connection::session().await else {
            return;
        };
        let pid = std::process::id();
        let bus_name = format!("org.kde.StatusNotifierItem-{pid}-1");
        let sni = SniIface {
            state: state_bg.clone(),
            action_tx: action_tx.clone(),
        };
        let menu = DbusMenuIface {
            state: state_bg.clone(),
            action_tx,
        };
        let _ = conn.object_server().at("/StatusNotifierItem", sni).await;
        let _ = conn.object_server().at("/MenuBar", menu).await;
        let _ = conn.request_name(bus_name.as_str()).await;

        let register_once = |c: zbus::Connection, name: String| async move {
            let _ = c
                .call_method(
                    Some("org.kde.StatusNotifierWatcher"),
                    "/StatusNotifierWatcher",
                    Some("org.kde.StatusNotifierWatcher"),
                    "RegisterStatusNotifierItem",
                    &(name.as_str()),
                )
                .await;
        };
        register_once(conn.clone(), bus_name.clone()).await;

        let mut re_reg = tokio::time::interval(Duration::from_secs(12));
        re_reg.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                Some(()) = notify_rx.recv() => {
                    let (st, rev) = state_bg.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if let Ok(iref) = conn.object_server().interface::<_, SniIface>("/StatusNotifierItem").await {
                        let em = iref.signal_emitter();
                        let _ = SniIface::new_icon(em).await;
                        let _ = SniIface::new_title(em).await;
                        let _ = SniIface::new_tool_tip(em).await;
                        let _ = SniIface::new_status(em, if st.visible { "Active" } else { "Passive" }).await;
                    }
                    if let Ok(mref) = conn.object_server().interface::<_, DbusMenuIface>("/MenuBar").await {
                        let _ = DbusMenuIface::layout_updated(mref.signal_emitter(), rev, 0).await;
                    }
                }
                _ = re_reg.tick() => {
                    // Ensure tray recovers seamlessly if KDE plasmashell or tb520fu-shell restarts
                    register_once(conn.clone(), bus_name.clone()).await;
                }
            }
        }
    });

    TrayHandle { state, notify_tx }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sni_icon_and_dbusmenu_layout_cover_all_states_cleanly() {
        let (w, h, argb) = render_sni_icon_argb32(32, 2, false);
        assert_eq!((w, h, argb.len()), (32, 32, 32 * 32 * 4));
        assert!(argb.chunks_exact(4).any(|px| px[0] == 255 && px[2] > 180));

        let st = TrayStatusView {
            visible: true,
            peer_count: 2,
            edge_locked: true,
            speaker_matrix_on: true,
            wifi_override: false,
            ext_display_on: true,
            title: "并肩控制台 (2 台在线)".into(),
        };
        let (root_id, props, children) = build_menu_tree(&st);
        assert_eq!(root_id, 0);
        assert!(props.contains_key("children-display"));
        assert_eq!(children.len(), 9);
    }
}
