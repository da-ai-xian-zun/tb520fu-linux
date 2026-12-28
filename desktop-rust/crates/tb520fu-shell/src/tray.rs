// SPDX-License-Identifier: MIT
//! SNI system tray: `org.kde.StatusNotifierWatcher` + host +
//! `com.canonical.dbusmenu` client on a dedicated D-Bus thread (zero fork,
//! zero polling), rendering resident icons into the 36px top bar and their
//! menus as an anchored liquid-glass popup on the tools layer.
//!
//! Thread model mirrors `spawn_fcitx_bridge`: current-thread tokio + LocalSet,
//! interface methods only queue jobs, per-item tasks own their signal streams
//! and talk to the UI through `std::sync::mpsc` + eventfd wakeup.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::color::{Palette, Rgba};
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::{FontWeight, TextEngine};
use tb520fu_ui::widgets::BitmapIcon;
use zbus::zvariant::{OwnedValue, Value};

use crate::statusbar::BAR_HEIGHT;

/// Bar tray icon edge (logical px), same optical size as the status glyphs.
pub const TRAY_ICON: f32 = 16.8;

// ---------------- UI-facing snapshots ----------------

#[derive(Clone)]
pub struct TrayItemView {
    pub id: String,
    pub title: String,
    pub icon: Option<BitmapIcon>,
    /// SNI `Passive`: registered but hidden until the app asks for attention.
    pub passive: bool,
    pub has_menu: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuKind {
    Leaf,
    Separator,
    Submenu,
}

#[derive(Clone)]
pub struct MenuNode {
    pub id: i32,
    pub label: String,
    pub icon: Option<BitmapIcon>,
    pub enabled: bool,
    pub visible: bool,
    pub kind: MenuKind,
    /// `(is_radio, is_on)` for checkmark / radio items.
    pub toggle: Option<(bool, bool)>,
    pub children: Vec<MenuNode>,
}

pub enum TrayEvent {
    Items(Vec<TrayItemView>),
    Menu { item_id: String, nodes: Vec<MenuNode> },
    MenuClosed { item_id: String },
}

pub enum TrayCmd {
    OpenMenu { item_id: String },
    Click { item_id: String, menu_id: i32 },
    CloseMenu { item_id: String },
    Activate { item_id: String, x: i32, y: i32 },
    ContextMenu { item_id: String, x: i32, y: i32 },
}

// ---------------- internals ----------------

enum Job {
    Add { service: String, bus: String, path: String },
}

enum ItemCmd {
    Activate(i32, i32),
    ContextMenu(i32, i32),
    OpenMenu,
    Click(i32),
    CloseMenu,
    /// Re-read item properties after a failed icon load (appindicator writes its
    /// temp PNG asynchronously; `NewIcon` can outrun the file). Carries the attempt.
    RetryRefresh(u8),
}

#[derive(Default)]
struct Shared {
    order: Vec<String>,
    snaps: HashMap<String, TrayItemView>,
    menu_open: HashMap<String, bool>,
    item_txs: HashMap<String, tokio::sync::mpsc::UnboundedSender<ItemCmd>>,
    host_registered: bool,
}

struct UiNotifier {
    tx: std::sync::mpsc::Sender<TrayEvent>,
    wakeup_fd: Option<i32>,
}

impl UiNotifier {
    fn send(&self, ev: TrayEvent) {
        if self.tx.send(ev).is_ok() {
            if let Some(fd) = self.wakeup_fd {
                let one: u64 = 1;
                unsafe {
                    libc::write(fd, &one as *const u64 as *const libc::c_void, 8);
                }
            }
        }
    }

    fn items(&self, shared: &Arc<Mutex<Shared>>) {
        let sh = shared.lock().unwrap_or_else(|e| e.into_inner());
        let views: Vec<TrayItemView> = sh
            .order
            .iter()
            .filter_map(|id| sh.snaps.get(id).cloned())
            .collect();
        drop(sh);
        self.send(TrayEvent::Items(views));
    }
}

struct WatcherIface {
    shared: Arc<Mutex<Shared>>,
    job_tx: tokio::sync::mpsc::UnboundedSender<Job>,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl WatcherIface {
    async fn register_status_notifier_item(
        &self,
        service: &str,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let Some(sender) = hdr.sender() else {
            return Ok(());
        };
        let sender = sender.to_string();
        let (bus, path) = if service.starts_with('/') {
            (sender.clone(), service.to_string())
        } else {
            (service.to_string(), "/StatusNotifierItem".to_string())
        };
        let _ = self.job_tx.send(Job::Add {
            service: service.to_string(),
            bus,
            path,
        });
        Ok(())
    }

    async fn register_status_notifier_host(&self, service: &str) -> zbus::fdo::Result<()> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .host_registered = true;
        let _ = service;
        Ok(())
    }

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .order
            .clone()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .host_registered
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;
}

/// Drain a `zbus::MessageStream` without a `futures-util` dependency (same
/// pattern as `sys_state.rs` / `tb520fu-osk::fcitx`).
async fn next_bus_msg(stream: &mut zbus::MessageStream) -> Option<zbus::Message> {
    loop {
        let item = std::future::poll_fn(|cx| {
            zbus::export::futures_core::Stream::poll_next(std::pin::Pin::new(&mut *stream), cx)
        })
        .await?;
        if let Ok(msg) = item {
            return Some(msg);
        }
    }
}

async fn signal_stream_async(
    conn: &zbus::Connection,
    sender: &str,
    interface: &str,
) -> Option<zbus::MessageStream> {
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(sender)
        .ok()?
        .interface(interface)
        .ok()?
        .build();
    zbus::MessageStream::for_match_rule(rule, conn, Some(32))
        .await
        .ok()
}

// ---------------- icon / menu decoding ----------------

/// SNI `IconPixmap` is ARGB32 in network byte order (big-endian A,R,G,B),
/// straight alpha; `BitmapIcon` wants premultiplied RGBA (same as the
/// gdk-pixbuf path in `sys_state`).
pub fn argb_to_icon(w: i32, h: i32, bytes: &[u8]) -> Option<BitmapIcon> {
    if w <= 0 || h <= 0 || w > 512 || h > 512 || bytes.len() != (w as usize) * (h as usize) * 4 {
        return None;
    }
    let mut pixmap = tiny_skia::Pixmap::new(w as u32, h as u32)?;
    let dst = pixmap.data_mut();
    let mut any_visible = false;
    for i in 0..(w as usize * h as usize) {
        let a = bytes[i * 4] as u32;
        let r = bytes[i * 4 + 1] as u32;
        let g = bytes[i * 4 + 2] as u32;
        let b = bytes[i * 4 + 3] as u32;
        if a > 8 {
            any_visible = true;
        }
        dst[i * 4] = (r * a / 255) as u8;
        dst[i * 4 + 1] = (g * a / 255) as u8;
        dst[i * 4 + 2] = (b * a / 255) as u8;
        dst[i * 4 + 3] = a as u8;
    }
    if !any_visible {
        return None;
    }
    Some(BitmapIcon::from_pixmap(pixmap))
}

/// Prefer a pixmap near the 2x bar icon size; fall back to the largest sane one.
pub fn best_pixmap(pix: &[(i32, i32, Vec<u8>)]) -> Option<&(i32, i32, Vec<u8>)> {
    pix.iter()
        .filter(|(w, h, _)| *w > 0 && *h > 0 && *w <= 64 && *h <= 64)
        .filter(|(w, _, _)| *w >= 32)
        .min_by_key(|(w, _, _)| *w)
        .or_else(|| {
            pix.iter()
                .filter(|(w, h, _)| *w > 0 && *h > 0 && *w <= 128 && *h <= 128)
                .max_by_key(|(w, _, _)| *w)
        })
        .or_else(|| pix.first())
}

fn pixmap_icon(pix: &[(i32, i32, Vec<u8>)]) -> Option<BitmapIcon> {
    let (w, h, bytes) = best_pixmap(pix)?;
    argb_to_icon(*w, *h, bytes)
}

/// Resolve an SNI item's icon from an absolute path, `IconThemePath` (used by
/// libappindicator / Tauri `tray-icon`), or the standard icon themes.
pub fn resolve_tray_icon(icon_name: &str, icon_theme_path: &str, id: &str) -> Option<BitmapIcon> {
    let name = icon_name.trim();
    if name.is_empty() {
        return None;
    }
    let direct = std::path::Path::new(name);
    let has_parent_traversal = direct
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir));
    if has_parent_traversal {
        return None;
    }
    if direct.is_absolute() && direct.is_file() {
        if let Some(ic) = crate::sys_state::load_icon_file_128(direct) {
            return Some(ic);
        }
    }
    let tpath = icon_theme_path.trim();
    if !tpath.is_empty() && !direct.is_absolute() {
        let base = std::path::Path::new(tpath);
        if base.is_dir() {
            for p in [
                base.join(name),
                base.join(format!("{name}.png")),
                base.join(format!("{name}.svg")),
                base.join(format!("{name}.svgz")),
            ] {
                if p.is_file() {
                    if let Some(ic) = crate::sys_state::load_icon_file_128(&p) {
                        return Some(ic);
                    }
                }
            }
        }
    }
    crate::sys_state::resolve_desktop_icon(name, id)
}

/// KDE accel markers: `_File` -> `File`, `__literal` -> `_literal`.
pub fn strip_accel(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut it = label.chars().peekable();
    while let Some(c) = it.next() {
        if c == '_' {
            if it.peek() == Some(&'_') {
                out.push('_');
                it.next();
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `a{sv}` values arrive variant-wrapped on the wire; unwrap one level.
fn prop_str<'p>(props: &'p HashMap<String, Value<'_>>, key: &str) -> Option<&'p str> {
    match unwrapped(props.get(key)?) {
        Value::Str(s) => Some(s.as_str()),
        _ => None,
    }
}

fn prop_bool(props: &HashMap<String, Value<'_>>, key: &str, default: bool) -> bool {
    match props.get(key).map(unwrapped) {
        Some(Value::Bool(b)) => *b,
        _ => default,
    }
}

fn prop_i32(props: &HashMap<String, Value<'_>>, key: &str, default: i32) -> i32 {
    match props.get(key).map(unwrapped) {
        Some(Value::I32(i)) => *i,
        _ => default,
    }
}

fn prop_bytes(props: &HashMap<String, Value<'_>>, key: &str) -> Option<Vec<u8>> {
    match unwrapped(props.get(key)?) {
        Value::Array(arr) => {
            if arr.len() > 512 * 512 * 4 {
                return None;
            }
            let mut out = Vec::with_capacity(arr.len());
            for v in arr.iter() {
                match v {
                    Value::U8(b) => out.push(*b),
                    _ => return None,
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// Tolerate variant-wrapped fields from odd implementations.
fn unwrapped<'a, 'b>(mut v: &'a Value<'b>) -> &'a Value<'b> {
    while let Value::Value(inner) = v {
        v = inner;
    }
    v
}

const MAX_MENU_DEPTH: usize = 8;
const MAX_MENU_CHILDREN: usize = 256;
const MAX_MENU_TOTAL_NODES: usize = 512;

fn parse_node_depth(
    v: &Value<'_>,
    depth: usize,
    rem_nodes: &mut usize,
    ancestor_ids: &mut std::collections::HashSet<i32>,
) -> Option<MenuNode> {
    if depth >= MAX_MENU_DEPTH || *rem_nodes == 0 {
        return None;
    }
    let Value::Structure(st) = unwrapped(v) else {
        return None;
    };
    let fields = st.fields();
    if fields.len() < 3 {
        return None;
    }
    let id = match unwrapped(&fields[0]) {
        Value::I32(i) => *i,
        _ => return None,
    };
    if !ancestor_ids.insert(id) {
        return None;
    }
    *rem_nodes -= 1;
    let props: HashMap<String, Value<'_>> = match unwrapped(&fields[1]) {
        Value::Dict(d) => d
            .iter()
            .filter_map(|(k, v)| match k {
                Value::Str(s) => Some((s.as_str().to_string(), v.try_clone().ok()?)),
                _ => None,
            })
            .collect(),
        _ => HashMap::new(),
    };
    let children = if depth + 1 < MAX_MENU_DEPTH && *rem_nodes > 0 {
        match unwrapped(&fields[2]) {
            Value::Array(arr) => arr
                .iter()
                .take(MAX_MENU_CHILDREN)
                .filter_map(|c| parse_node_depth(c, depth + 1, rem_nodes, ancestor_ids))
                .collect(),
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    ancestor_ids.remove(&id);
    let kind = if prop_str(&props, "type") == Some("separator") {
        MenuKind::Separator
    } else if prop_str(&props, "children-display") == Some("submenu") || !children.is_empty() {
        MenuKind::Submenu
    } else {
        MenuKind::Leaf
    };
    let toggle = match prop_str(&props, "toggle-type") {
        Some("checkmark") => Some((false, prop_i32(&props, "toggle-state", 0) == 1)),
        Some("radio") => Some((true, prop_i32(&props, "toggle-state", 0) == 1)),
        _ => None,
    };
    let icon = prop_bytes(&props, "icon-data")
        .and_then(|b| {
            // icon-data has no width/height props in the wild; assume square
            // from byte length (ARGB32). Non-square blobs are rejected.
            let px = b.len() / 4;
            let side = (px as f64).sqrt() as i32;
            if side * side == px as i32 {
                argb_to_icon(side, side, &b)
            } else {
                None
            }
        })
        .or_else(|| {
            prop_str(&props, "icon-name")
                .and_then(|n| crate::sys_state::resolve_desktop_icon(n, n))
        });
    Some(MenuNode {
        id,
        label: strip_accel(prop_str(&props, "label").unwrap_or("")),
        icon,
        enabled: prop_bool(&props, "enabled", true),
        visible: prop_bool(&props, "visible", true),
        kind,
        toggle,
        children,
    })
}

pub fn parse_menu_children(vals: &[OwnedValue]) -> Vec<MenuNode> {
    let mut rem_nodes = MAX_MENU_TOTAL_NODES;
    let mut seen_ids = std::collections::HashSet::new();
    vals.iter()
        .take(MAX_MENU_CHILDREN)
        .filter_map(|ov| parse_node_depth(ov, 0, &mut rem_nodes, &mut seen_ids))
        .collect()
}

const SNI_RPC_TIMEOUT: Duration = Duration::from_millis(1500);

async fn fetch_menu(
    conn: &zbus::Connection,
    bus: &str,
    menu_path: &str,
) -> Option<Vec<MenuNode>> {
    tokio::time::timeout(SNI_RPC_TIMEOUT, async {
        let p = zbus::Proxy::new(conn, bus, menu_path, "com.canonical.dbusmenu")
            .await
            .ok()?;
        let _ = p.call_method("AboutToShow", &(0i32)).await;
        let reply = p
            .call_method("GetLayout", &(0i32, -1i32, Vec::<String>::new()))
            .await
            .ok()?;
        let (_rev, layout): (u32, (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>)) =
            reply.body().deserialize().ok()?;
        Some(parse_menu_children(&layout.2))
    })
    .await
    .ok()
    .flatten()
}

// ---------------- per-item task ----------------

async fn emit_watcher_signal(
    conn: &zbus::Connection,
    unreg: bool,
    service: &str,
) {
    if let Ok(iface_ref) = conn
        .object_server()
        .interface::<_, WatcherIface>("/StatusNotifierWatcher")
        .await
    {
        let emitter = iface_ref.signal_emitter();
        let _ = if unreg {
            WatcherIface::status_notifier_item_unregistered(emitter, service).await
        } else {
            WatcherIface::status_notifier_item_registered(emitter, service).await
        };
    }
}

async fn refresh_item(
    proxy: &zbus::Proxy<'_>,
    id: &str,
    shared: &Arc<Mutex<Shared>>,
    ui: &UiNotifier,
) {
    refresh_item_inner(proxy, id, shared, ui, 0).await;
}

async fn sni_prop_or<T>(proxy: &zbus::Proxy<'_>, prop: &str, default: T) -> T
where
    T: TryFrom<OwnedValue>,
    T::Error: Into<zbus::Error>,
{
    match tokio::time::timeout(SNI_RPC_TIMEOUT, proxy.get_property::<T>(prop)).await {
        Ok(Ok(v)) => v,
        _ => default,
    }
}

async fn refresh_item_inner(
    proxy: &zbus::Proxy<'_>,
    id: &str,
    shared: &Arc<Mutex<Shared>>,
    ui: &UiNotifier,
    retry: u8,
) {
    let title: String = sni_prop_or(proxy, "Title", String::new()).await;
    let status: String = sni_prop_or(proxy, "Status", "Active".into()).await;
    let icon_name: String = sni_prop_or(proxy, "IconName", String::new()).await;
    let icon_theme_path: String = sni_prop_or(proxy, "IconThemePath", String::new()).await;
    let pix: Vec<(i32, i32, Vec<u8>)> = sni_prop_or(proxy, "IconPixmap", Vec::new()).await;
    let menu: zbus::zvariant::OwnedObjectPath = sni_prop_or(
        proxy,
        "Menu",
        zbus::zvariant::ObjectPath::from_str_unchecked("/").into(),
    )
    .await;
    let new_icon = pixmap_icon(&pix).or_else(|| resolve_tray_icon(&icon_name, &icon_theme_path, id));
    // Icon file not written yet (or IconName still empty right at registration):
    // retry with uncached D-Bus reads instead of stranding a fallback `[C]` badge.
    let retry_needed = new_icon.is_none() && retry < 3;
    if retry_needed {
        let tx = shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .item_txs
            .get(id)
            .cloned();
        if let Some(tx) = tx {
            let delay_ms = [200u64, 600, 1500][retry as usize];
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                let _ = tx.send(ItemCmd::RetryRefresh(retry + 1));
            });
        }
    }
    let icon = if new_icon.is_some() {
        new_icon
    } else if retry_needed {
        // Keep the previous valid icon during transient file-swap retries.
        shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snaps
            .get(id)
            .and_then(|prev| prev.icon.clone())
    } else {
        None
    };
    let view = TrayItemView {
        id: id.to_string(),
        title,
        icon,
        passive: status == "Passive",
        has_menu: menu.as_str() != "/" && !menu.as_str().is_empty(),
    };
    {
        let mut sh = shared.lock().unwrap_or_else(|e| e.into_inner());
        sh.snaps.insert(id.to_string(), view);
    }
    ui.items(shared);
}

async fn item_task(
    rpc_conn: zbus::Connection,
    sig_conn: zbus::Connection,
    service: String,
    bus: String,
    path: String,
    shared: Arc<Mutex<Shared>>,
    ui: UiNotifier,
) {
    let id = service.clone();
    // Disable zbus property caching: SNI items (especially libappindicator /
    // Tauri tray-icon) emit `NewIcon` / `NewIconThemePath` rather than
    // `org.freedesktop.DBus.Properties.PropertiesChanged`, so a cached proxy
    // permanently returns the stale initial `IconName`.
    let Ok(proxy_builder) = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(&rpc_conn)
        .destination(bus.as_str())
        .and_then(|b| b.path(path.as_str()))
        .and_then(|b| b.interface("org.kde.StatusNotifierItem"))
    else {
        return;
    };
    let Ok(proxy) = proxy_builder
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
    else {
        return;
    };
    // Subscribe all bounded `MessageStream`s on `sig_conn` (never on `rpc_conn`) so
    // bursty SNI signals can never stall `rpc_conn`'s `SocketReader` during outgoing RPCs.
    let mut item_stream =
        match signal_stream_async(&sig_conn, &bus, "org.kde.StatusNotifierItem").await {
            Some(s) => s,
            None => return,
        };
    let mut menu_stream =
        match signal_stream_async(&sig_conn, &bus, "com.canonical.dbusmenu").await {
            Some(s) => s,
            None => return,
        };
    let owner_rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .ok()
        .and_then(|b| b.member("NameOwnerChanged").ok())
        .map(|b| b.build());
    let mut owner_stream = match owner_rule {
        Some(rule) => match zbus::MessageStream::for_match_rule(rule, &sig_conn, Some(32)).await {
            Ok(s) => s,
            Err(_) => return,
        },
        None => return,
    };

    let (item_tx, mut item_rx) = tokio::sync::mpsc::unbounded_channel::<ItemCmd>();
    {
        let mut sh = shared.lock().unwrap_or_else(|e| e.into_inner());
        if sh.snaps.contains_key(&id) {
            return; // duplicate registration
        }
        sh.order.push(id.clone());
        sh.item_txs.insert(id.clone(), item_tx);
    }
    refresh_item(&proxy, &id, &shared, &ui).await;
    emit_watcher_signal(&rpc_conn, false, &service).await;

    let mut menu_proxy: Option<zbus::Proxy<'_>> = None;
    let mut menu_path = String::new();

    loop {
        tokio::select! {
            m = next_bus_msg(&mut item_stream) => {
                let Some(m) = m else { break; };
                match m.header().member().map(|s| s.as_str()) {
                    Some("NewIcon")
                    | Some("NewIconThemePath")
                    | Some("NewOverlayIcon")
                    | Some("NewAttentionIcon")
                    | Some("NewStatus")
                    | Some("NewTitle") => {
                        refresh_item(&proxy, &id, &shared, &ui).await;
                    }
                    _ => {}
                }
            }
            m = next_bus_msg(&mut menu_stream) => {
                let Some(m) = m else { break; };
                if m.header().member().map(|s| s.as_str()) == Some("LayoutUpdated") {
                    let open = shared.lock().unwrap_or_else(|e| e.into_inner())
                        .menu_open.get(&id).copied().unwrap_or(false);
                    if open && !menu_path.is_empty() {
                        if let Some(nodes) = fetch_menu(&rpc_conn, &bus, &menu_path).await {
                            ui.send(TrayEvent::Menu { item_id: id.clone(), nodes });
                        }
                    }
                }
            }
            m = next_bus_msg(&mut owner_stream) => {
                let Some(m) = m else { break; };
                if let Ok((name, _old, new)) = m.body().deserialize::<(String, String, String)>() {
                    if name == bus {
                        if new.is_empty() {
                            break; // owner gone: unregister below
                        }
                        refresh_item(&proxy, &id, &shared, &ui).await;
                    }
                }
            }
            c = item_rx.recv() => {
                let Some(c) = c else { break; };
                match c {
                    ItemCmd::Activate(x, y) => {
                        let _ = tokio::time::timeout(
                            SNI_RPC_TIMEOUT,
                            proxy.call_method("Activate", &(x, y)),
                        )
                        .await;
                    }
                    ItemCmd::ContextMenu(x, y) => {
                        let _ = tokio::time::timeout(
                            SNI_RPC_TIMEOUT,
                            proxy.call_method("ContextMenu", &(x, y)),
                        )
                        .await;
                    }
                    ItemCmd::OpenMenu => {
                        let mp: zbus::zvariant::OwnedObjectPath = match tokio::time::timeout(
                            SNI_RPC_TIMEOUT,
                            proxy.get_property("Menu"),
                        )
                        .await
                        {
                            Ok(Ok(p)) => p,
                            _ => continue,
                        };
                        menu_path = mp.as_str().to_string();
                        if menu_path.is_empty() || menu_path == "/" {
                            ui.send(TrayEvent::MenuClosed { item_id: id.clone() });
                            continue;
                        }
                        if let Some(nodes) = fetch_menu(&rpc_conn, &bus, &menu_path).await {
                            menu_proxy = tokio::time::timeout(
                                SNI_RPC_TIMEOUT,
                                zbus::Proxy::new_owned(
                                    rpc_conn.clone(),
                                    bus.clone(),
                                    menu_path.clone(),
                                    "com.canonical.dbusmenu".to_string(),
                                ),
                            )
                            .await
                            .ok()
                            .and_then(|r| r.ok());
                            shared.lock().unwrap_or_else(|e| e.into_inner())
                                .menu_open.insert(id.clone(), true);
                            ui.send(TrayEvent::Menu { item_id: id.clone(), nodes });
                        }
                    }
                    ItemCmd::Click(mid) => {
                        if let Some(mp) = &menu_proxy {
                            let ts = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs() as u32;
                            let _ = tokio::time::timeout(
                                SNI_RPC_TIMEOUT,
                                mp.call_method("Event", &(mid, "clicked", Value::U32(0), ts)),
                            )
                            .await;
                            let _ = tokio::time::timeout(
                                SNI_RPC_TIMEOUT,
                                mp.call_method("Event", &(0i32, "closed", Value::U32(0), ts)),
                            )
                            .await;
                        }
                        shared.lock().unwrap_or_else(|e| e.into_inner())
                            .menu_open.insert(id.clone(), false);
                        ui.send(TrayEvent::MenuClosed { item_id: id.clone() });
                    }
                    ItemCmd::CloseMenu => {
                        if let Some(mp) = &menu_proxy {
                            let ts = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs() as u32;
                            let _ = tokio::time::timeout(
                                SNI_RPC_TIMEOUT,
                                mp.call_method("Event", &(0i32, "closed", Value::U32(0), ts)),
                            )
                            .await;
                        }
                        shared.lock().unwrap_or_else(|e| e.into_inner())
                            .menu_open.insert(id.clone(), false);
                        ui.send(TrayEvent::MenuClosed { item_id: id.clone() });
                    }
                    ItemCmd::RetryRefresh(n) => {
                        refresh_item_inner(&proxy, &id, &shared, &ui, n).await;
                    }
                }
            }
        }
    }

    // Unregister: drop snapshot + channel, tell watcher subscribers & the UI.
    {
        let mut sh = shared.lock().unwrap_or_else(|e| e.into_inner());
        sh.order.retain(|x| x != &id);
        sh.snaps.remove(&id);
        sh.item_txs.remove(&id);
        sh.menu_open.remove(&id);
    }
    emit_watcher_signal(&rpc_conn, true, &service).await;
    ui.items(&shared);
    ui.send(TrayEvent::MenuClosed { item_id: id });
}

// ---------------- bridge spawn ----------------

pub fn spawn_tray_bridge(
    wakeup_fd: Option<i32>,
) -> (
    tokio::sync::mpsc::UnboundedSender<TrayCmd>,
    std::sync::mpsc::Receiver<TrayEvent>,
) {
    let (ev_tx, ev_rx) = std::sync::mpsc::channel::<TrayEvent>();
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<TrayCmd>();
    let ui = UiNotifier {
        tx: ev_tx,
        wakeup_fd,
    };
    let _ = std::thread::Builder::new()
        .name("tb520fu-tray-dbus".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            let local = tokio::task::LocalSet::new();
            rt.block_on(local.run_until(async move {
                let Ok(conn) = zbus::Connection::session().await else {
                    return;
                };
                // Dedicated signal-only session bus connection so bounded SNI/dbusmenu
                // `MessageStream`s never stall `conn`'s `SocketReader` during outgoing RPCs.
                let sig_conn = match zbus::connection::Builder::session() {
                    Ok(b) => b.build().await.unwrap_or_else(|_| conn.clone()),
                    Err(_) => conn.clone(),
                };
                let shared = Arc::new(Mutex::new(Shared::default()));
                let (job_tx, mut job_rx) = tokio::sync::mpsc::unbounded_channel::<Job>();
                let _ = conn
                    .object_server()
                    .at(
                        "/StatusNotifierWatcher",
                        WatcherIface {
                            shared: shared.clone(),
                            job_tx,
                        },
                    )
                    .await;
                if conn
                    .request_name("org.kde.StatusNotifierWatcher")
                    .await
                    .is_err()
                {
                    return;
                }
                // We are the host: apps gate icon visibility on this property.
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .host_registered = true;
                if let Ok(iface_ref) = conn
                    .object_server()
                    .interface::<_, WatcherIface>("/StatusNotifierWatcher")
                    .await
                {
                    let _ = WatcherIface::status_notifier_host_registered(
                        iface_ref.signal_emitter(),
                        "org.kde.StatusNotifierWatcher",
                    )
                    .await;
                }
                ui.items(&shared);
                loop {
                    tokio::select! {
                        j = job_rx.recv() => {
                            match j {
                                Some(Job::Add { service, bus, path }) => {
                                    tokio::task::spawn_local(item_task(
                                        conn.clone(),
                                        sig_conn.clone(),
                                        service,
                                        bus,
                                        path,
                                        shared.clone(),
                                        UiNotifier { tx: ui.tx.clone(), wakeup_fd: ui.wakeup_fd },
                                    ));
                                }
                                None => break,
                            }
                        }
                        c = cmd_rx.recv() => {
                            let Some(c) = c else { break; };
                            let (id, icmd) = match c {
                                TrayCmd::OpenMenu { item_id } => (item_id, ItemCmd::OpenMenu),
                                TrayCmd::Click { item_id, menu_id } => (item_id, ItemCmd::Click(menu_id)),
                                TrayCmd::CloseMenu { item_id } => (item_id, ItemCmd::CloseMenu),
                                TrayCmd::Activate { item_id, x, y } => (item_id, ItemCmd::Activate(x, y)),
                                TrayCmd::ContextMenu { item_id, x, y } => (item_id, ItemCmd::ContextMenu(x, y)),
                            };
                            let tx = shared.lock().unwrap_or_else(|e| e.into_inner())
                                .item_txs.get(&id).cloned();
                            if let Some(tx) = tx {
                                let _ = tx.send(icmd);
                            }
                        }
                    }
                }
            }));
        });
    (cmd_tx, ev_rx)
}

// ---------------- anchored liquid-glass menu popup (tools layer) ----------------

pub enum TrayMenuAction {
    None,
    LeafClick(i32),
    Dismiss,
}

pub struct TrayMenuState {
    pub item_id: String,
    pub nodes: Vec<MenuNode>,
    /// Anchor: tray icon center-x / bar bottom-y.
    pub ax: f32,
    pub ay: f32,
    expanded: Vec<i32>,
    scroll: f32,
    max_scroll: f32,
    rect: RectF,
    hits: Vec<(RectF, i32)>,
    press: Option<(i32, f32, f32, f32, bool)>, // slot, x0, y0, scroll0, scrolling
}

const MENU_W: f32 = 236.0;
const ROW_H: f32 = 34.0;
const SEP_H: f32 = 9.0;
const MENU_PAD: f32 = 7.0;

impl TrayMenuState {
    pub fn new(item_id: String, nodes: Vec<MenuNode>, ax: f32, ay: f32) -> Self {
        Self {
            item_id,
            nodes,
            ax,
            ay,
            expanded: Vec::new(),
            scroll: 0.0,
            max_scroll: 0.0,
            rect: RectF::default(),
            hits: Vec::with_capacity(24),
            press: None,
        }
    }

    /// Flattened visible rows: `(node index path id, depth, kind)`; submenus
    /// expand accordion-style in place (touch friendly, single column).
    fn rows(&self) -> Vec<(i32, u32, MenuKind)> {
        fn walk(nodes: &[MenuNode], depth: u32, expanded: &[i32], out: &mut Vec<(i32, u32, MenuKind)>) {
            for n in nodes {
                if !n.visible {
                    continue;
                }
                out.push((n.id, depth, n.kind));
                if n.kind == MenuKind::Submenu && expanded.contains(&n.id) {
                    walk(&n.children, depth + 1, expanded, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.nodes, 0, &self.expanded, &mut out);
        out
    }

    fn find<'a>(nodes: &'a [MenuNode], id: i32) -> Option<&'a MenuNode> {
        for n in nodes {
            if n.id == id {
                return Some(n);
            }
            if let Some(f) = Self::find(&n.children, id) {
                return Some(f);
            }
        }
        None
    }

    pub fn render(
        &mut self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        pal: &Palette,
        sw: f32,
        sh: f32,
    ) -> Vec<RectF> {
        self.hits.clear();
        let rows = self.rows();
        let content_h: f32 = rows
            .iter()
            .map(|(_, _, k)| if *k == MenuKind::Separator { SEP_H } else { ROW_H })
            .sum();
        let max_h = (sh - BAR_HEIGHT as f32 - 26.0).max(120.0);
        let card_h = (content_h + MENU_PAD * 2.0).min(max_h);
        self.max_scroll = (content_h + MENU_PAD * 2.0 - card_h).max(0.0);
        self.scroll = self.scroll.clamp(0.0, self.max_scroll);
        let mw = MENU_W.min(sw - 24.0);
        let mx = (self.ax - mw * 0.5).clamp(12.0, (sw - mw - 12.0).max(12.0));
        let my = (self.ay + 8.0).clamp(BAR_HEIGHT as f32 + 6.0, (sh - card_h - 12.0).max(40.0));
        let card = RectF::new(mx, my, mw, card_h);
        self.rect = card;
        let rad = 18.0_f32;

        let monet = tb520fu_ui::vk_renderer::active_wallpaper_monet();
        canvas.draw_glass_shadow(card, rad, 16.0, 5.0, if pal.light { 0.18 } else { 0.30 });
        if pal.glass {
            let (glass_tint, glass_rim, sheen) = if pal.light {
                (
                    Rgba::rgb(244, 247, 255).lerp(monet.accent, 0.14).with_alpha(0.56),
                    Rgba::rgba_f(255, 255, 255, 0.82),
                    0.065,
                )
            } else {
                (
                    Rgba::rgb(64, 72, 92).lerp(monet.accent, 0.18).with_alpha(0.48),
                    Rgba::WHITE.lerp(monet.accent, 0.22).with_alpha(0.38),
                    0.085,
                )
            };
            canvas.fill_glass_corners_styled(card, [rad; 4], pal, glass_tint, glass_rim, sheen, 1.0);
        } else {
            canvas.fill_round_rect(card, rad, pal.card);
            canvas.stroke_round_rect(card, rad, 1.0, pal.hair);
        }

        let ink = pal.ink;
        let mut cy = my + MENU_PAD - self.scroll;
        for (id, depth, kind) in rows {
            let rh = if kind == MenuKind::Separator { SEP_H } else { ROW_H };
            let row = RectF::new(mx + 5.0, cy, mw - 10.0, rh);
            if kind == MenuKind::Separator {
                if row.y + rh > my + 4.0 && row.y < my + card_h - 4.0 {
                    canvas.fill_round_rect(
                        RectF::new(mx + 12.0, cy + SEP_H * 0.5 - 0.5, mw - 24.0, 1.0),
                        0.5,
                        pal.sep.with_alpha(0.8),
                    );
                }
            } else if row.y + rh > my + 2.0 && row.y < my + card_h - 2.0 {
                let Some(node) = Self::find(&self.nodes, id) else {
                    cy += rh;
                    continue;
                };
                let alpha = if node.enabled { 1.0 } else { 0.38 };
                let indent = depth as f32 * 12.0;
                if node.enabled {
                    self.hits.push((row, id));
                }
                let mut tx = row.x + 9.0 + indent;
                if let Some(bmp) = &node.icon {
                    bmp.draw_rounded(
                        canvas,
                        RectF::new(tx, cy + (rh - 18.0) * 0.5, 18.0, 18.0),
                        4.0,
                        alpha,
                        false,
                    );
                    tx += 25.0;
                }
                let label_w = row.x + row.w - tx - 26.0;
                text.draw_in_rect(
                    canvas,
                    &node.label,
                    RectF::new(tx, cy, label_w.max(20.0), rh),
                    13.2,
                    FontWeight::SemiBold,
                    ink.with_alpha(alpha),
                    tb520fu_ui::text::Align::Left,
                );
                let gx = row.x + row.w - 22.0;
                if let Some((_, on)) = node.toggle {
                    if on {
                        icons.draw(
                            canvas,
                            "check",
                            RectF::new(gx, cy + (rh - 14.0) * 0.5, 14.0, 14.0),
                            pal.acc.with_alpha(alpha),
                            2.2,
                        );
                    }
                } else if kind == MenuKind::Submenu {
                    icons.draw(
                        canvas,
                        if self.expanded.contains(&id) { "chevron_up" } else { "chevron_right" },
                        RectF::new(gx, cy + (rh - 14.0) * 0.5, 14.0, 14.0),
                        pal.ink3.with_alpha(alpha),
                        2.0,
                    );
                }
            }
            cy += rh;
        }
        vec![card]
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        self.rect.contains(x, y)
    }

    pub fn on_touch_down(&mut self, slot: i32, x: f32, y: f32) -> bool {
        if !self.rect.contains(x, y) {
            return false;
        }
        self.press = Some((slot, x, y, self.scroll, false));
        true
    }

    pub fn on_touch_motion(&mut self, slot: i32, _x: f32, y: f32) -> bool {
        let Some(p) = &mut self.press else {
            return false;
        };
        if p.0 != slot {
            return false;
        }
        let dy = y - p.2;
        if !p.4 && dy.abs() > 8.0 && self.max_scroll > 0.0 {
            p.4 = true;
        }
        if p.4 {
            self.scroll = (p.3 - dy).clamp(0.0, self.max_scroll);
        }
        true
    }

    pub fn on_touch_up(&mut self, slot: i32, x: f32, y: f32) -> TrayMenuAction {
        let Some(p) = self.press.take() else {
            return TrayMenuAction::None;
        };
        if p.0 != slot {
            return TrayMenuAction::None;
        }
        if p.4 {
            return TrayMenuAction::None;
        }
        if (x - p.1).hypot(y - p.2) > 14.0 {
            return TrayMenuAction::None;
        }
        if !self.rect.contains(x, y) {
            return TrayMenuAction::Dismiss;
        }
        for (r, id) in self.hits.iter().rev() {
            if r.contains(x, y) {
                let Some(node) = Self::find(&self.nodes, *id) else {
                    return TrayMenuAction::None;
                };
                if node.kind == MenuKind::Submenu {
                    if self.expanded.contains(id) {
                        self.expanded.retain(|x| x != id);
                    } else {
                        self.expanded.push(*id);
                    }
                    self.scroll = self.scroll.clamp(0.0, self.max_scroll);
                    return TrayMenuAction::None;
                }
                return TrayMenuAction::LeafClick(*id);
            }
        }
        TrayMenuAction::None
    }

    pub fn on_touch_cancel(&mut self) {
        self.press = None;
    }

    pub fn on_scroll(&mut self, dy: f32) -> bool {
        if self.max_scroll <= 0.0 {
            return false;
        }
        self.scroll = (self.scroll - dy).clamp(0.0, self.max_scroll);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argb_conversion_premultiplies_and_rejects_empty() {
        // 2x1: half-transparent red + fully transparent blue
        let bytes = vec![128, 255, 0, 0, 0, 0, 0, 255];
        let icon = argb_to_icon(2, 1, &bytes).unwrap();
        let d = icon.pixmap.data();
        assert_eq!(&d[0..4], &[128, 0, 0, 128]);
        assert_eq!(&d[4..8], &[0, 0, 0, 0]);
        assert!(argb_to_icon(2, 1, &[0; 8]).is_none());
        assert!(argb_to_icon(2, 1, &[1, 2, 3]).is_none());
    }

    #[test]
    fn best_pixmap_prefers_near_2x_size() {
        let small = (16, 16, vec![0u8; 16 * 16 * 4]);
        let mid = (48, 48, vec![0u8; 48 * 48 * 4]);
        let big = (256, 256, vec![0u8; 256 * 256 * 4]);
        let pix = vec![big.clone(), small.clone(), mid.clone()];
        assert_eq!(best_pixmap(&pix).unwrap().0, 48);
        let pix2 = vec![big.clone(), small.clone()];
        assert_eq!(best_pixmap(&pix2).unwrap().0, 16);
    }

    #[test]
    fn accel_strips_single_keeps_double() {
        assert_eq!(strip_accel("_File"), "File");
        assert_eq!(strip_accel("a__b"), "a_b");
        assert_eq!(strip_accel("plain"), "plain");
    }

    fn node_val(
        id: i32,
        label: &str,
        extra: Vec<(&str, Value<'static>)>,
        children: Vec<OwnedValue>,
    ) -> OwnedValue {
        let mut props: HashMap<String, Value<'static>> = HashMap::new();
        props.insert("label".into(), Value::Str(label.to_string().into()));
        for (k, v) in extra {
            props.insert(k.into(), v);
        }
        let dict = zbus::zvariant::Dict::from(props);
        let arr = zbus::zvariant::Array::from(children);
        // Raw fields like the wire format `(ia{sv}av)`; the tuple `From` impl
        // would variant-wrap containers, which DBusMenu does not send.
        let mut b = zbus::zvariant::StructureBuilder::new();
        b.push_value(Value::I32(id));
        b.push_value(Value::Dict(dict));
        b.push_value(Value::Array(arr));
        OwnedValue::try_from(Value::Structure(b.build().unwrap())).unwrap()
    }

    #[test]
    fn menu_parse_kinds_toggles_visibility() {
        let leaf = node_val(1, "_Quit", vec![("enabled", Value::Bool(false))], vec![]);
        let sep = node_val(2, "", vec![("type", Value::Str("separator".into()))], vec![]);
        let chk = node_val(
            3,
            "TUN",
            vec![
                ("toggle-type", Value::Str("checkmark".into())),
                ("toggle-state", Value::I32(1)),
            ],
            vec![],
        );
        let hidden = node_val(4, "Hidden", vec![("visible", Value::Bool(false))], vec![]);
        let sub = node_val(
            5,
            "Proxies",
            vec![("children-display", Value::Str("submenu".into()))],
            vec![leaf.clone()],
        );
        let nodes = parse_menu_children(&[leaf, sep, chk, hidden, sub]);
        assert_eq!(nodes.len(), 5);
        assert_eq!(nodes[0].label, "Quit");
        assert!(!nodes[0].enabled);
        assert_eq!(nodes[1].kind, MenuKind::Separator);
        assert_eq!(nodes[2].toggle, Some((false, true)));
        assert!(!nodes[3].visible);
        assert_eq!(nodes[4].kind, MenuKind::Submenu);
        assert_eq!(nodes[4].children.len(), 1);
    }

    #[test]
    fn menu_rows_expand_accordion_and_tap_hits_leaf() {
        let leaf = node_val(11, "Rule", vec![], vec![]);
        let sub = node_val(
            10,
            "Mode",
            vec![("children-display", Value::Str("submenu".into()))],
            vec![leaf],
        );
        let nodes = parse_menu_children(&[sub]);
        let mut st = TrayMenuState::new("x".into(), nodes, 700.0, 36.0);
        let mut canvas = Canvas::new(64, 64, 2.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin_and_accent(
            tb520fu_ui::color::Skin::GlassDark,
            tb520fu_ui::color::AccentColor::Blue,
        );
        st.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);
        assert_eq!(st.rows().len(), 1); // collapsed
        assert!(st.on_touch_down(0, st.rect.x + 40.0, st.rect.y + 12.0));
        assert!(matches!(st.on_touch_up(0, st.rect.x + 40.0, st.rect.y + 12.0), TrayMenuAction::None));
        st.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);
        assert_eq!(st.rows().len(), 2); // expanded
        let leaf_y = st.rect.y + MENU_PAD + ROW_H + 10.0;
        assert!(st.on_touch_down(0, st.rect.x + 60.0, leaf_y));
        match st.on_touch_up(0, st.rect.x + 60.0, leaf_y) {
            TrayMenuAction::LeafClick(id) => assert_eq!(id, 11),
            other => panic!("expected leaf click, got {:?}", matches!(other, TrayMenuAction::None)),
        }
    }

    #[test]
    fn menu_parser_caps_recursion_depth_at_max_menu_depth() {
        let mut cur = node_val(20, "deepest", vec![], vec![]);
        for id in (0..20).rev() {
            cur = node_val(id, &format!("lvl-{id}"), vec![], vec![cur]);
        }
        let nodes = parse_menu_children(&[cur]);
        assert_eq!(nodes.len(), 1);
        let mut depth = 1;
        let mut n = &nodes[0];
        while let Some(child) = n.children.first() {
            depth += 1;
            n = child;
        }
        assert_eq!(depth, MAX_MENU_DEPTH);
    }

    #[test]
    fn resolve_tray_icon_supports_absolute_and_icon_theme_path() {
        let dir = std::env::temp_dir().join(format!(
            "tb520fu-tray-icon-test-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let png_path = dir.join("clash-verge-1.png");
        let mut canvas = Canvas::new(16, 16, 1.0);
        canvas.fill_round_rect(RectF::new(0.0, 0.0, 16.0, 16.0), 4.0, Rgba::rgb(40, 200, 80));
        let bytes = canvas.encode_png_bytes().expect("encode test png");
        std::fs::write(&png_path, bytes).expect("write test png");

        // 1) Absolute path (Clash Verge / Tauri tray-icon style)
        assert!(resolve_tray_icon(png_path.to_str().unwrap(), "", "clash").is_some());
        // 2) Relative name + IconThemePath (libappindicator style)
        assert!(resolve_tray_icon("clash-verge-1", dir.to_str().unwrap(), "clash").is_some());
        // 3) Missing file returns None
        assert!(resolve_tray_icon("clash-verge-missing", dir.to_str().unwrap(), "clash").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
