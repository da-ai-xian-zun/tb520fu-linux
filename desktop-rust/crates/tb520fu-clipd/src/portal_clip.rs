// SPDX-License-Identifier: MIT
//! `org.freedesktop.portal.Clipboard` fallback backend (GNOME Wayland).
//!
//! On compositors without `ext_data_control_manager_v1` / `wlr-data-control` (notably GNOME
//! Mutter Wayland) `tb520fu-clipd` falls back to the XDG Desktop Portal clipboard interface.
//! Following the Deskflow #9431 approach, the portal clipboard does not own a separate
//! session: it extends a `RemoteDesktop` session (`CreateSession` -> `RequestClipboard` ->
//! `SelectDevices` -> `Start`, checking `clipboard_enabled` in the `Start` response).
//!
//! Reference protocol (xdg-desktop-portal `org.freedesktop.portal.Clipboard.xml`):
//! - `RequestClipboard(session_handle, options)` before `Start`;
//! - `SetSelection(session_handle, {mime_types: as})` when we own the clipboard;
//! - `SelectionOwnerChanged(session_handle, {mime_types: as, session_is_owner: b})` signal;
//! - `SelectionRead(session_handle, mime_type) -> fd`;
//! - `SelectionTransfer(session_handle, mime_type, serial)` signal ->
//!   `SelectionWrite(session_handle, serial) -> fd` + `SelectionWriteDone(..., success)`.
//!
//! All pure protocol/degradation logic is unit-tested offline with
//! [`PortalClipboardModel`] and [`choose_clipboard_backend`]; the live zbus client cannot be
//! exercised in the container (no session bus / GNOME portal), and is clearly best-effort.

use std::collections::HashMap;
use std::io::{Read, Write};

use zbus::zvariant::{OwnedFd, OwnedObjectPath, OwnedValue, Value};

use crate::wl::{LocalClipboardEvent, RemoteClipboard};

/// Clipboard backend override from `TB520FU_CLIPD_CLIPBOARD_BACKEND` /
/// `TB520FU_CLIPBOARD_BACKEND` (`auto|ext|portal|off`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardBackendMode {
    Auto,
    ExtDataControl,
    Portal,
    Off,
}

impl ClipboardBackendMode {
    pub fn from_env() -> Self {
        for key in ["TB520FU_CLIPD_CLIPBOARD_BACKEND", "TB520FU_CLIPBOARD_BACKEND"] {
            if let Ok(v) = std::env::var(key) {
                if let Some(m) = Self::parse(&v) {
                    return m;
                }
            }
        }
        Self::Auto
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "ext" | "ext-data-control" | "wlr" | "wayland" => Some(Self::ExtDataControl),
            "portal" | "xdg-portal" => Some(Self::Portal),
            "off" | "none" | "disabled" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Effective clipboard backend after probing compositor capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardBackendChoice {
    ExtDataControl,
    Portal,
    Disabled,
}

/// Pure degradation policy: Auto prefers native `ext-data-control-v1`, falls back to the
/// portal on GNOME Wayland; explicit overrides never silently switch backends.
pub fn choose_clipboard_backend(
    mode: ClipboardBackendMode,
    ext_available: bool,
    portal_available: bool,
) -> ClipboardBackendChoice {
    match mode {
        ClipboardBackendMode::Off => ClipboardBackendChoice::Disabled,
        ClipboardBackendMode::ExtDataControl => {
            if ext_available {
                ClipboardBackendChoice::ExtDataControl
            } else {
                ClipboardBackendChoice::Disabled
            }
        }
        ClipboardBackendMode::Portal => {
            if portal_available {
                ClipboardBackendChoice::Portal
            } else {
                ClipboardBackendChoice::Disabled
            }
        }
        ClipboardBackendMode::Auto => {
            if ext_available {
                ClipboardBackendChoice::ExtDataControl
            } else if portal_available {
                ClipboardBackendChoice::Portal
            } else {
                ClipboardBackendChoice::Disabled
            }
        }
    }
}

/// Pending clipboard state owned by this portal session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalAction {
    SetSelection { mime_types: Vec<String> },
    SelectionRead { mime_type: String },
    SelectionWrite { serial: u32, mime_type: String },
    SelectionWriteDone { serial: u32, success: bool },
}

/// Pure protocol state machine for `org.freedesktop.portal.Clipboard`.
#[derive(Debug, Default, Clone)]
pub struct PortalClipboardModel {
    pub session_handle: String,
    pending: HashMap<String, Vec<u8>>,
}

impl PortalClipboardModel {
    pub fn new(session_handle: impl Into<String>) -> Self {
        Self {
            session_handle: session_handle.into(),
            pending: HashMap::new(),
        }
    }

    /// Our side wants to own the clipboard with `bytes` (text or image).
    pub fn publish_remote(&mut self, mime_types: &[&str], bytes: Vec<u8>) -> Vec<PortalAction> {
        self.pending.clear();
        let mut advertised = Vec::new();
        for m in mime_types {
            self.pending.insert((*m).to_string(), bytes.clone());
            advertised.push((*m).to_string());
        }
        vec![PortalAction::SetSelection {
            mime_types: advertised,
        }]
    }

    /// Another app/session changed the clipboard owner. Returns the MIME type we should
    /// read with `SelectionRead`, unless we are the owner (echo suppression).
    pub fn on_owner_changed(
        &self,
        session_is_owner: bool,
        mime_types: &[String],
    ) -> Option<PortalAction> {
        if session_is_owner {
            return None;
        }
        let pick = pick_readable_mime(mime_types)?;
        Some(PortalAction::SelectionRead { mime_type: pick })
    }

    /// Another participant requested our clipboard content (`SelectionTransfer`).
    /// Returns transport actions plus the bytes to write to the returned fd.
    pub fn on_selection_transfer(
        &self,
        mime_type: &str,
        serial: u32,
    ) -> (Vec<PortalAction>, Option<Vec<u8>>) {
        match self.pending.get(mime_type) {
            Some(data) => (
                vec![
                    PortalAction::SelectionWrite {
                        serial,
                        mime_type: mime_type.to_string(),
                    },
                    PortalAction::SelectionWriteDone {
                        serial,
                        success: true,
                    },
                ],
                Some(data.clone()),
            ),
            None => (
                vec![PortalAction::SelectionWriteDone {
                    serial,
                    success: false,
                }],
                None,
            ),
        }
    }
}

/// MIME priority when reading an inbound portal selection (text first, then image).
pub fn pick_readable_mime(available: &[String]) -> Option<String> {
    const PRIORITY: &[&str] = &[
        "text/plain;charset=utf-8",
        "text/plain",
        "UTF8_STRING",
        "image/png",
        "image/jpeg",
    ];
    for p in PRIORITY {
        if available.iter().any(|m| m == p) {
            return Some((*p).to_string());
        }
    }
    None
}

/// Portal fallback handle (mpsc to the dedicated portal worker thread).
#[derive(Clone)]
pub struct PortalClipHandle {
    tx: tokio::sync::mpsc::UnboundedSender<PortalCmd>,
}

pub enum PortalCmd {
    SetRemote(RemoteClipboard),
}

impl PortalClipHandle {
    pub fn set_remote(&self, payload: RemoteClipboard) {
        let _ = self.tx.send(PortalCmd::SetRemote(payload));
    }
}

/// Unified clipboard sink handle for the mesh daemon (native Wayland or portal fallback).
#[derive(Clone)]
pub enum ClipboardHandle {
    Wayland(crate::wl::WlHandle),
    Portal(PortalClipHandle),
}

impl ClipboardHandle {
    pub fn set_remote(&self, payload: RemoteClipboard) {
        match self {
            Self::Wayland(h) => h.set_remote(payload),
            Self::Portal(h) => h.set_remote(payload),
        }
    }

    pub fn is_portal(&self) -> bool {
        matches!(self, Self::Portal(_))
    }
}

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

struct PortalClient {
    conn: zbus::Connection,
}

impl PortalClient {
    async fn connect() -> Result<Self, String> {
        let conn = zbus::Connection::session()
            .await
            .map_err(|e| format!("session D-Bus: {e}"))?;
        let proxy = zbus::Proxy::new(
            &conn,
            PORTAL_BUS,
            PORTAL_PATH,
            "org.freedesktop.portal.Clipboard",
        )
        .await
        .map_err(|e| format!("Clipboard portal proxy: {e}"))?;
        let version: u32 = proxy
            .get_property("version")
            .await
            .map_err(|e| format!("org.freedesktop.portal.Clipboard unavailable: {e}"))?;
        if version < 1 {
            return Err(format!("Clipboard portal version {version} < 1"));
        }
        Ok(Self { conn })
    }
}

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

async fn portal_request_wait<F, T>(
    conn: &zbus::Connection,
    expected_req_path: &str,
    call_fut: F,
) -> Result<HashMap<String, OwnedValue>, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    use zbus::MatchRule;
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Request")
        .map_err(|e| e.to_string())?
        .member("Response")
        .map_err(|e| e.to_string())?
        .path(expected_req_path)
        .map_err(|e| e.to_string())?
        .build();
    let mut stream = zbus::MessageStream::for_match_rule(rule, conn, Some(8))
        .await
        .map_err(|e| format!("MatchRule subscribe: {e}"))?;
    let _ = call_fut.await?;
    while let Ok(Some(msg)) =
        tokio::time::timeout(std::time::Duration::from_secs(30), next_bus_msg(&mut stream)).await
    {
        let (code, results): (u32, HashMap<String, OwnedValue>) = msg
            .body()
            .deserialize()
            .map_err(|e| format!("Response body: {e}"))?;
        if code != 0 {
            return Err(format!("portal request denied/cancelled (code={code})"));
        }
        return Ok(results);
    }
    Err("portal Response timeout".into())
}

/// Portal `Request` handle object path derived from our unique bus name + `handle_token`:
/// `/org/freedesktop/portal/desktop/request/<sender>/<token>`.
pub fn portal_request_path(sender: &str, token: &str) -> String {
    format!("/org/freedesktop/portal/desktop/request/{sender}/{token}")
}

/// Extract a string from an `a{sv}` value (portal returns `s` or `o` depending on version).
fn owned_value_to_string(v: &OwnedValue) -> Option<String> {
    if let Ok(s) = <&str>::try_from(v) {
        return Some(s.to_string());
    }
    if let Ok(p) = <&zbus::zvariant::ObjectPath>::try_from(v) {
        return Some(p.as_str().to_string());
    }
    None
}

/// Extract an `as` (array of strings) from an `a{sv}` value.
fn owned_value_to_string_vec(v: &OwnedValue) -> Vec<String> {
    v.try_clone()
        .ok()
        .and_then(|owned| Vec::<String>::try_from(owned).ok())
        .unwrap_or_default()
}

fn portal_options<'a>(pairs: Vec<(&'a str, Value<'a>)>) -> HashMap<&'a str, Value<'a>> {
    pairs.into_iter().collect()
}

/// Poll one `zbus::Message` from a signal stream (`SignalStream` yields `Message`, not `Result`).
async fn next_signal<S>(stream: &mut S) -> Option<zbus::Message>
where
    S: zbus::export::futures_core::Stream<Item = zbus::Message> + Unpin,
{
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *stream).poll_next(cx)).await
}

struct PortalSession<'a> {
    clip: zbus::Proxy<'a>,
    session: OwnedObjectPath,
}

impl PortalClient {
    /// Build the `RemoteDesktop` + `Clipboard` portals and open one shared session:
    /// `CreateSession` -> `RequestClipboard` -> `SelectDevices` -> `Start` and verify the
    /// `Start` response actually reports `clipboard_enabled == true` (Deskflow #9431).
    async fn open_session(&self) -> Result<PortalSession<'_>, String> {
        let sender = self
            .conn
            .unique_name()
            .ok_or_else(|| "no unique D-Bus name".to_string())?
            .as_str()
            .trim_start_matches(':')
            .replace('.', "_");
        let pid = std::process::id();
        let rd = zbus::Proxy::new(
            &self.conn,
            PORTAL_BUS,
            PORTAL_PATH,
            "org.freedesktop.portal.RemoteDesktop",
        )
        .await
        .map_err(|e| format!("RemoteDesktop proxy: {e}"))?;
        let clip = zbus::Proxy::new(
            &self.conn,
            PORTAL_BUS,
            PORTAL_PATH,
            "org.freedesktop.portal.Clipboard",
        )
        .await
        .map_err(|e| format!("Clipboard proxy: {e}"))?;

        // 1. CreateSession -> session_handle
        let create_tok = format!("tb520fu_clipd_{pid}_create");
        let session_tok = format!("tb520fu_clipd_{pid}");
        let create_opts = portal_options(vec![
            ("handle_token", Value::from(create_tok.as_str())),
            ("session_handle_token", Value::from(session_tok.as_str())),
        ]);
        let req_path = portal_request_path(&sender, &create_tok);
        let results = portal_request_wait(&self.conn, &req_path, async {
            rd.call_method("CreateSession", &(create_opts,))
                .await
                .map(|_| ())
                .map_err(|e| format!("CreateSession: {e}"))
        })
        .await?;
        let raw_session = results
            .get("session_handle")
            .and_then(owned_value_to_string)
            .ok_or_else(|| "CreateSession Response missing session_handle".to_string())?;
        let session = OwnedObjectPath::try_from(raw_session)
            .map_err(|e| format!("invalid session_handle object path: {e}"))?;

        // 2. RequestClipboard on the SAME RemoteDesktop session (no separate session).
        let clip_tok = format!("tb520fu_clipd_{pid}_clipboard");
        let clip_opts = portal_options(vec![("handle_token", Value::from(clip_tok.as_str()))]);
        let req_path = portal_request_path(&sender, &clip_tok);
        let session_ref = session.clone();
        portal_request_wait(&self.conn, &req_path, async {
            clip.call_method("RequestClipboard", &(session_ref, clip_opts))
                .await
                .map(|_| ())
                .map_err(|e| format!("RequestClipboard: {e}"))
        })
        .await?;

        // 3. SelectDevices (keyboard | pointer) is mandatory before Start on RemoteDesktop v2.
        let dev_tok = format!("tb520fu_clipd_{pid}_devices");
        let dev_opts = portal_options(vec![
            ("handle_token", Value::from(dev_tok.as_str())),
            ("types", Value::from(1u32 | 2u32)),
        ]);
        let req_path = portal_request_path(&sender, &dev_tok);
        let session_ref = session.clone();
        portal_request_wait(&self.conn, &req_path, async {
            rd.call_method("SelectDevices", &(session_ref, dev_opts))
                .await
                .map(|_| ())
                .map_err(|e| format!("SelectDevices: {e}"))
        })
        .await?;

        // 4. Start; verify that the compositor granted clipboard access.
        let start_tok = format!("tb520fu_clipd_{pid}_start");
        let start_opts = portal_options(vec![("handle_token", Value::from(start_tok.as_str()))]);
        let req_path = portal_request_path(&sender, &start_tok);
        let session_ref = session.clone();
        let start_results = portal_request_wait(&self.conn, &req_path, async {
            rd.call_method("Start", &(session_ref, "", start_opts))
                .await
                .map(|_| ())
                .map_err(|e| format!("Start: {e}"))
        })
        .await?;
        let clipboard_enabled = start_results
            .get("clipboard_enabled")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        if !clipboard_enabled {
            return Err(
                "portal RemoteDesktop session started but clipboard_enabled=false (compositor denied clipboard)"
                    .to_string(),
            );
        }
        Ok(PortalSession { clip, session })
    }
}

fn read_portal_fd(fd: OwnedFd, cap: usize) -> std::io::Result<Vec<u8>> {
    let std_fd = std::os::fd::OwnedFd::from(fd);
    let file = std::fs::File::from(std_fd);
    let mut buf = Vec::new();
    let mut limited = file.take(cap as u64);
    limited.read_to_end(&mut buf)?;
    Ok(buf)
}

fn write_portal_fd(fd: OwnedFd, bytes: &[u8]) -> std::io::Result<()> {
    let std_fd = std::os::fd::OwnedFd::from(fd);
    let mut file = std::fs::File::from(std_fd);
    file.write_all(bytes)?;
    file.flush()
}

async fn publish_portal_selection(
    sess: &PortalSession<'_>,
    model: &mut PortalClipboardModel,
    payload: RemoteClipboard,
) -> Result<(), String> {
    let (mimes, bytes): (Vec<String>, Vec<u8>) = match payload {
        RemoteClipboard::Text { bytes } => (
            vec![
                "text/plain;charset=utf-8".to_string(),
                "text/plain".to_string(),
                "UTF8_STRING".to_string(),
            ],
            bytes.as_ref().clone(),
        ),
        RemoteClipboard::Image { mime, bytes } => (vec![mime], bytes.as_ref().clone()),
        RemoteClipboard::Files { .. } => {
            eprintln!(
                "tb520fu-clipd [portal]: file clipboard (text/uri-list) is not representable over org.freedesktop.portal.Clipboard; skipped"
            );
            return Ok(());
        }
    };
    let mime_refs: Vec<&str> = mimes.iter().map(String::as_str).collect();
    let actions = model.publish_remote(&mime_refs, bytes);
    for action in actions {
        if let PortalAction::SetSelection { mime_types } = action {
            let options = portal_options(vec![("mime_types", Value::from(mime_types))]);
            sess.clip
                .call_method("SetSelection", &(sess.session.clone(), options))
                .await
                .map_err(|e| format!("SetSelection: {e}"))?;
        }
    }
    Ok(())
}

async fn handle_owner_changed(
    sess: &PortalSession<'_>,
    model: &PortalClipboardModel,
    msg: &zbus::Message,
    local_tx: &tokio::sync::mpsc::UnboundedSender<LocalClipboardEvent>,
) -> Result<(), String> {
    let (session, options): (OwnedObjectPath, HashMap<String, OwnedValue>) = msg
        .body()
        .deserialize()
        .map_err(|e| format!("SelectionOwnerChanged body: {e}"))?;
    if session.as_str() != sess.session.as_str() {
        return Ok(());
    }
    let is_owner = options
        .get("session_is_owner")
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false);
    let mimes = options
        .get("mime_types")
        .map(owned_value_to_string_vec)
        .unwrap_or_default();
    let Some(PortalAction::SelectionRead { mime_type }) = model.on_owner_changed(is_owner, &mimes)
    else {
        return Ok(());
    };
    let reply = sess
        .clip
        .call_method(
            "SelectionRead",
            &(sess.session.clone(), mime_type.as_str()),
        )
        .await
        .map_err(|e| format!("SelectionRead: {e}"))?;
    let fd: OwnedFd = reply
        .body()
        .deserialize()
        .map_err(|e| format!("SelectionRead fd: {e}"))?;
    let cap = if mime_type.starts_with("image/") {
        4 * 1024 * 1024usize
    } else {
        1024 * 1024usize
    };
    let local_tx = local_tx.clone();
    tokio::spawn(async move {
        let read_res = tokio::task::spawn_blocking(move || read_portal_fd(fd, cap)).await;
        match read_res {
            Ok(Ok(bytes)) if !bytes.is_empty() => {
                let _ = local_tx.send(LocalClipboardEvent {
                    mime: mime_type,
                    bytes,
                });
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => eprintln!("tb520fu-clipd [portal]: SelectionRead fd read failed: {e}"),
            Err(e) => eprintln!("tb520fu-clipd [portal]: SelectionRead task join failed: {e}"),
        }
    });
    Ok(())
}

async fn handle_selection_transfer(
    sess: &PortalSession<'_>,
    model: &PortalClipboardModel,
    msg: &zbus::Message,
) -> Result<(), String> {
    let (session, mime_type, serial): (OwnedObjectPath, String, u32) = msg
        .body()
        .deserialize()
        .map_err(|e| format!("SelectionTransfer body: {e}"))?;
    if session.as_str() != sess.session.as_str() {
        return Ok(());
    }
    let (actions, data) = model.on_selection_transfer(&mime_type, serial);
    for action in actions {
        match action {
            PortalAction::SelectionWrite { serial, .. } => {
                let reply = sess
                    .clip
                    .call_method("SelectionWrite", &(sess.session.clone(), serial))
                    .await
                    .map_err(|e| format!("SelectionWrite: {e}"))?;
                let fd: OwnedFd = reply
                    .body()
                    .deserialize()
                    .map_err(|e| format!("SelectionWrite fd: {e}"))?;
                if let Some(ref bytes) = data {
                    if let Err(e) = write_portal_fd(fd, bytes) {
                        eprintln!("tb520fu-clipd [portal]: SelectionWrite fd write failed: {e}");
                    }
                }
            }
            PortalAction::SelectionWriteDone { serial, success } => {
                sess.clip
                    .call_method(
                        "SelectionWriteDone",
                        &(sess.session.clone(), serial, success),
                    )
                    .await
                    .map_err(|e| format!("SelectionWriteDone: {e}"))?;
            }
            other => {
                eprintln!("tb520fu-clipd [portal]: ignoring unexpected transfer action {other:?}");
            }
        }
    }
    Ok(())
}

async fn run_portal_worker(
    local_tx: tokio::sync::mpsc::UnboundedSender<LocalClipboardEvent>,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<PortalCmd>,
) -> Result<(), String> {
    let client = PortalClient::connect().await?;
    let sess = client.open_session().await?;
    let mut model = PortalClipboardModel::new(sess.session.as_str());
    eprintln!(
        "tb520fu-clipd [portal]: org.freedesktop.portal.Clipboard session ready ({})",
        model.session_handle
    );
    let mut owner_stream = sess
        .clip
        .receive_signal("SelectionOwnerChanged")
        .await
        .map_err(|e| format!("SelectionOwnerChanged subscribe: {e}"))?;
    let mut transfer_stream = sess
        .clip
        .receive_signal("SelectionTransfer")
        .await
        .map_err(|e| format!("SelectionTransfer subscribe: {e}"))?;
    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                None => return Ok(()),
                Some(PortalCmd::SetRemote(payload)) => {
                    if let Err(e) = publish_portal_selection(&sess, &mut model, payload).await {
                        eprintln!("tb520fu-clipd [portal]: publish selection failed: {e}");
                    }
                }
            },
            msg = next_signal(&mut owner_stream) => {
                let Some(msg) = msg else {
                    return Err("SelectionOwnerChanged stream closed".to_string());
                };
                if let Err(e) = handle_owner_changed(&sess, &model, &msg, &local_tx).await {
                    eprintln!("tb520fu-clipd [portal]: owner-changed handling failed: {e}");
                }
            }
            msg = next_signal(&mut transfer_stream) => {
                let Some(msg) = msg else {
                    return Err("SelectionTransfer stream closed".to_string());
                };
                if let Err(e) = handle_selection_transfer(&sess, &model, &msg).await {
                    eprintln!("tb520fu-clipd [portal]: selection-transfer handling failed: {e}");
                }
            }
        }
    }
}

/// Best-effort check whether an XDG desktop portal clipboard backend is even reachable.
/// Only inspects the session bus environment; the real `Clipboard` interface version and
/// `RemoteDesktop` grant are verified asynchronously inside [`run_portal_worker`].
pub fn portal_bus_available() -> bool {
    if let Ok(force) = std::env::var("TB520FU_CLIPD_PORTAL") {
        let f = force.trim().to_ascii_lowercase();
        if matches!(f.as_str(), "0" | "off" | "false" | "no") {
            return false;
        }
        if matches!(f.as_str(), "1" | "on" | "true" | "yes") {
            return true;
        }
    }
    if std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .map(|d| std::path::Path::new(&d).join("bus").exists())
        .unwrap_or(false)
}

/// Spawn the portal clipboard worker; returns immediately (failures are logged by the worker so
/// the daemon keeps running with clipboard degraded instead of exiting).
pub fn spawn_portal_clipboard(
    local_tx: tokio::sync::mpsc::UnboundedSender<LocalClipboardEvent>,
) -> Result<ClipboardHandle, String> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<PortalCmd>();
    let rt = tokio::runtime::Handle::try_current()
        .map_err(|_| "spawn_portal_clipboard requires a tokio runtime".to_string())?;
    rt.spawn(async move {
        if let Err(e) = run_portal_worker(local_tx, rx).await {
            eprintln!("tb520fu-clipd [portal]: clipboard fallback unavailable: {e}");
        }
    });
    Ok(ClipboardHandle::Portal(PortalClipHandle { tx }))
}

/// Pick the clipboard backend per [`choose_clipboard_backend`]: prefer native
/// `ext-data-control-v1`, fall back to the portal (GNOME Wayland), else report why it failed.
pub fn spawn_clipboard_backend(
    local_tx: tokio::sync::mpsc::UnboundedSender<LocalClipboardEvent>,
) -> Result<ClipboardHandle, String> {
    let mode = ClipboardBackendMode::from_env();
    if mode == ClipboardBackendMode::Portal {
        return spawn_portal_clipboard(local_tx);
    }
    let ext_res = crate::wl::spawn_wayland(local_tx.clone());
    let ext_available = ext_res.is_ok();
    let portal_available = portal_bus_available();
    match choose_clipboard_backend(mode, ext_available, portal_available) {
        ClipboardBackendChoice::ExtDataControl => {
            Ok(ClipboardHandle::Wayland(ext_res.expect("ext available")))
        }
        ClipboardBackendChoice::Portal => {
            if let Err(e) = ext_res {
                eprintln!(
                    "tb520fu-clipd: ext-data-control-v1 unavailable ({e}); falling back to org.freedesktop.portal.Clipboard"
                );
            }
            spawn_portal_clipboard(local_tx).map(|handle| {
                if handle.is_portal() {
                    eprintln!(
                        "tb520fu-clipd: clipboard backend = org.freedesktop.portal.Clipboard (portal fallback)"
                    );
                }
                handle
            })
        }
        ClipboardBackendChoice::Disabled => {
            let reason = match ext_res {
                Err(e) => e,
                Ok(_) => "clipboard backend disabled by configuration".to_string(),
            };
            Err(reason)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn backend_mode_parse_covers_aliases_and_rejects_junk() {
        assert_eq!(ClipboardBackendMode::parse("auto"), Some(ClipboardBackendMode::Auto));
        assert_eq!(ClipboardBackendMode::parse(" AUTO "), Some(ClipboardBackendMode::Auto));
        assert_eq!(ClipboardBackendMode::parse("ext"), Some(ClipboardBackendMode::ExtDataControl));
        assert_eq!(
            ClipboardBackendMode::parse("ext-data-control"),
            Some(ClipboardBackendMode::ExtDataControl)
        );
        assert_eq!(ClipboardBackendMode::parse("wlr"), Some(ClipboardBackendMode::ExtDataControl));
        assert_eq!(ClipboardBackendMode::parse("portal"), Some(ClipboardBackendMode::Portal));
        assert_eq!(ClipboardBackendMode::parse("xdg-portal"), Some(ClipboardBackendMode::Portal));
        assert_eq!(ClipboardBackendMode::parse("off"), Some(ClipboardBackendMode::Off));
        assert_eq!(ClipboardBackendMode::parse("disabled"), Some(ClipboardBackendMode::Off));
        assert_eq!(ClipboardBackendMode::parse("bogus"), None);
    }

    #[test]
    fn backend_choice_prefers_ext_then_portal_and_respects_explicit_modes() {
        use ClipboardBackendChoice as C;
        use ClipboardBackendMode as M;
        // Auto: native Wayland first, portal fallback second, disabled otherwise.
        assert_eq!(choose_clipboard_backend(M::Auto, true, true), C::ExtDataControl);
        assert_eq!(choose_clipboard_backend(M::Auto, true, false), C::ExtDataControl);
        assert_eq!(choose_clipboard_backend(M::Auto, false, true), C::Portal);
        assert_eq!(choose_clipboard_backend(M::Auto, false, false), C::Disabled);
        // Explicit overrides never silently switch to the other backend.
        assert_eq!(
            choose_clipboard_backend(M::ExtDataControl, false, true),
            C::Disabled
        );
        assert_eq!(
            choose_clipboard_backend(M::ExtDataControl, true, false),
            C::ExtDataControl
        );
        assert_eq!(choose_clipboard_backend(M::Portal, true, true), C::Portal);
        assert_eq!(choose_clipboard_backend(M::Portal, false, false), C::Disabled);
        assert_eq!(choose_clipboard_backend(M::Off, true, true), C::Disabled);
    }

    #[test]
    fn mime_priority_picks_utf8_text_then_plain_then_image() {
        let all: Vec<String> = vec![
            "image/png".into(),
            "text/plain".into(),
            "text/plain;charset=utf-8".into(),
        ];
        assert_eq!(
            pick_readable_mime(&all).as_deref(),
            Some("text/plain;charset=utf-8")
        );
        assert_eq!(
            pick_readable_mime(&["image/png".to_string(), "text/plain".to_string()]).as_deref(),
            Some("text/plain")
        );
        assert_eq!(pick_readable_mime(&["image/png".to_string()]).as_deref(), Some("image/png"));
        assert_eq!(pick_readable_mime(&["application/x-foo".to_string()]), None);
        assert_eq!(pick_readable_mime(&[]), None);
    }

    #[test]
    fn model_publish_selection_and_suppress_echo_when_owner() {
        let mut model = PortalClipboardModel::new("/org/freedesktop/portal/desktop/session/1/x");
        let actions = model.publish_remote(&["text/plain;charset=utf-8", "UTF8_STRING"], b"hello".to_vec());
        assert_eq!(
            actions,
            vec![PortalAction::SetSelection {
                mime_types: vec!["text/plain;charset=utf-8".into(), "UTF8_STRING".into()],
            }]
        );
        // We own the selection -> no SelectionRead (echo suppression, anti ping-pong).
        let mimes = vec!["text/plain;charset=utf-8".to_string()];
        assert_eq!(model.on_owner_changed(true, &mimes), None);
        // Republished content replaces the previous pending map.
        let _ = model.publish_remote(&["text/plain"], b"second".to_vec());
        let (_, data) = model.on_selection_transfer("text/plain", 7);
        assert_eq!(data.as_deref(), Some(&b"second"[..]));
    }

    #[test]
    fn model_reads_inbound_owner_change_and_transfer_unknown_mime() {
        let model = PortalClipboardModel::new("/s");
        let mimes = vec!["image/png".to_string(), "text/plain;charset=utf-8".to_string()];
        assert_eq!(
            model.on_owner_changed(false, &mimes),
            Some(PortalAction::SelectionRead {
                mime_type: "text/plain;charset=utf-8".into()
            })
        );
        // Unreadable selection advertises only unknown MIME types -> nothing to read.
        assert_eq!(model.on_owner_changed(false, &["application/x-unknown".to_string()]), None);
        // Transfer for a MIME type we never published fails cleanly (success=false, no bytes).
        let (actions, data) = model.on_selection_transfer("text/plain", 42);
        assert_eq!(
            actions,
            vec![PortalAction::SelectionWriteDone {
                serial: 42,
                success: false
            }]
        );
        assert!(data.is_none());
    }

    #[test]
    fn request_path_and_owned_value_helpers_match_portal_wire_format() {
        assert_eq!(
            portal_request_path("1_42", "tb520fu_clipd_99_create"),
            "/org/freedesktop/portal/desktop/request/1_42/tb520fu_clipd_99_create"
        );
        let s = OwnedValue::try_from(Value::from("session-str")).unwrap();
        assert_eq!(owned_value_to_string(&s).as_deref(), Some("session-str"));
        let p = OwnedValue::try_from(Value::from(
            zbus::zvariant::ObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/a").unwrap(),
        ))
        .unwrap();
        assert_eq!(
            owned_value_to_string(&p).as_deref(),
            Some("/org/freedesktop/portal/desktop/session/1/a")
        );
        let arr = OwnedValue::try_from(Value::from(vec![
            "text/plain".to_string(),
            "image/png".to_string()
        ]))
        .unwrap();
        assert_eq!(
            owned_value_to_string_vec(&arr),
            vec!["text/plain".to_string(), "image/png".to_string()]
        );
        // Wrong variant types degrade to empty instead of panicking.
        assert_eq!(owned_value_to_string_vec(&s), Vec::<String>::new());
        let num = OwnedValue::try_from(Value::from(7u32)).unwrap();
        assert!(owned_value_to_string(&num).is_none());
    }

    #[tokio::test]
    async fn portal_handle_forwards_remote_payload_and_survives_gone_worker() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PortalCmd>();
        let handle = ClipboardHandle::Portal(PortalClipHandle { tx });
        assert!(handle.is_portal());
        handle.set_remote(RemoteClipboard::Text {
            bytes: Arc::new(b"portal text".to_vec()),
        });
        match rx.recv().await {
            Some(PortalCmd::SetRemote(RemoteClipboard::Text { bytes })) => {
                assert_eq!(&**bytes, b"portal text")
            }
            _ => panic!("expected forwarded Text payload"),
        }
        drop(rx);
        // Worker gone: forwarding must not panic.
        handle.set_remote(RemoteClipboard::Text {
            bytes: Arc::new(b"after close".to_vec()),
        });
        assert!(!handle.is_portal() == false);
    }
}
