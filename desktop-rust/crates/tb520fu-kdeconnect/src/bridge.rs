// SPDX-License-Identifier: MIT
//! Desktop session bridge (`org.freedesktop.Notifications` over `zbus` + Wayland clipboard)
//! and offline `MockDesktopBridge` for deterministic tests.
use crate::packet::MAX_PACKET_LINE_BYTES;
use std::{
    collections::HashMap, future::Future, io, pin::Pin, process::Stdio,
    sync::{atomic::{AtomicU32, Ordering}, Mutex}, time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Command, sync::Mutex as AsyncMutex, time::timeout};
use zbus::zvariant::Value;

pub const MAX_NOTIFICATION_ID_BYTES: usize = 128;
pub const MAX_NOTIF_APP_CHARS: usize = 64;
pub const MAX_NOTIF_SUMMARY_CHARS: usize = 120;
pub const MAX_NOTIF_BODY_CHARS: usize = 500;
const CLIP_CMD_TIMEOUT: Duration = Duration::from_millis(1500);

pub type BridgeFuture<'a, T> = Pin<Box<dyn Future<Output = io::Result<T>> + Send + 'a>>;

pub trait DesktopBridge: Send + Sync {
    fn notify<'a>(&'a self, app_name: &'a str, replaces_id: u32, summary: &'a str, body: &'a str) -> BridgeFuture<'a, u32>;
    fn close_notification(&self, id: u32) -> BridgeFuture<'_, ()>;
    fn get_clipboard_text(&self) -> BridgeFuture<'_, Option<String>>;
    fn set_clipboard_text<'a>(&'a self, text: &'a str) -> BridgeFuture<'a, ()>;
}

fn is_bidi_override(c: char) -> bool { matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}') }

pub fn sanitize_notif_single_line(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if ch.is_control() || is_bidi_override(ch) {
            if matches!(ch, '\n' | '\r' | '\t') && !out.ends_with(' ') && !out.is_empty() { out.push(' '); }
            continue;
        }
        out.push(ch);
        if out.chars().count() >= max_chars { break; }
    }
    out.trim().to_string()
}

pub fn sanitize_notif_body(s: &str, max_chars: usize) -> String {
    let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::new();
    for ch in normalized.chars() {
        if ch == '\t' { out.push(' '); }
        else if ch == '\n' { out.push('\n'); }
        else if ch.is_control() || is_bidi_override(ch) { continue; }
        else { out.push(ch); }
        if out.chars().count() >= max_chars { break; }
    }
    out.trim().to_string()
}

pub fn format_human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes < 1024 { format!("{bytes} B") }
    else if (bytes as f64) < MIB { format!("{:.1} KiB", bytes as f64 / KIB) }
    else if (bytes as f64) < GIB { format!("{:.1} MiB", bytes as f64 / MIB) }
    else { format!("{:.2} GiB", bytes as f64 / GIB) }
}

#[derive(Default)]
pub struct ZbusDesktopBridge {
    conn: AsyncMutex<Option<zbus::Connection>>,
}

impl ZbusDesktopBridge {
    pub fn new() -> Self { Self::default() }
    async fn session_conn(&self) -> io::Result<zbus::Connection> {
        let mut g = self.conn.lock().await;
        if let Some(c) = g.as_ref() { return Ok(c.clone()); }
        let c = zbus::Connection::session().await.map_err(|e| io::Error::other(format!("dbus session: {e}")))?;
        *g = Some(c.clone());
        Ok(c)
    }
}

impl DesktopBridge for ZbusDesktopBridge {
    fn notify<'a>(&'a self, app_name: &'a str, replaces_id: u32, summary: &'a str, body: &'a str) -> BridgeFuture<'a, u32> {
        Box::pin(async move {
            let conn = self.session_conn().await?;
            let (actions, hints) = (Vec::<&str>::new(), HashMap::<&str, Value<'_>>::new());
            let reply = conn.call_method(
                Some("org.freedesktop.Notifications"), "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"), "Notify",
                &(app_name, replaces_id, "phone", summary, body, actions, hints, -1i32),
            ).await.map_err(|e| io::Error::other(format!("Notify failed: {e}")))?;
            reply.body().deserialize::<u32>().map_err(|e| io::Error::other(format!("Notify decode: {e}")))
        })
    }

    fn close_notification(&self, id: u32) -> BridgeFuture<'_, ()> {
        Box::pin(async move {
            let conn = self.session_conn().await?;
            conn.call_method(
                Some("org.freedesktop.Notifications"), "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"), "CloseNotification", &(id,),
            ).await.map_err(|e| io::Error::other(format!("CloseNotification failed: {e}")))?;
            Ok(())
        })
    }

    fn get_clipboard_text(&self) -> BridgeFuture<'_, Option<String>> {
        Box::pin(async move {
            let out = timeout(CLIP_CMD_TIMEOUT, Command::new("wl-paste")
                .args(["--no-newline", "--type", "text/plain;charset=utf-8"])
                .stdin(Stdio::null()).stderr(Stdio::null()).output(),
            ).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "wl-paste timeout"))??;
            if !out.status.success() || out.stdout.len() > MAX_PACKET_LINE_BYTES { return Ok(None); }
            Ok(String::from_utf8(out.stdout).ok().filter(|s| !s.is_empty()))
        })
    }

    fn set_clipboard_text<'a>(&'a self, text: &'a str) -> BridgeFuture<'a, ()> {
        Box::pin(async move {
            let mut child = Command::new("wl-copy").args(["--type", "text/plain;charset=utf-8"])
                .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(text.as_bytes()).await?;
                stdin.shutdown().await?;
            }
            let st = timeout(CLIP_CMD_TIMEOUT, child.wait()).await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "wl-copy timeout"))??;
            st.success().then_some(()).ok_or_else(|| io::Error::other("wl-copy exited non-zero"))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedNotification {
    pub id: u32,
    pub replaces_id: u32,
    pub app_name: String,
    pub summary: String,
    pub body: String,
}

#[derive(Default)]
struct MockInner {
    notifications: Vec<RecordedNotification>,
    closed_ids: Vec<u32>,
    clipboard: Option<String>,
    clipboard_writes: Vec<String>,
}

pub struct MockDesktopBridge {
    next_id: AtomicU32,
    inner: Mutex<MockInner>,
}

impl Default for MockDesktopBridge { fn default() -> Self { Self::new() } }

impl MockDesktopBridge {
    pub fn new() -> Self { Self { next_id: AtomicU32::new(1), inner: Mutex::new(MockInner::default()) } }
    pub fn notifications(&self) -> Vec<RecordedNotification> { self.inner.lock().map(|g| g.notifications.clone()).unwrap_or_default() }
    pub fn closed_ids(&self) -> Vec<u32> { self.inner.lock().map(|g| g.closed_ids.clone()).unwrap_or_default() }
    pub fn clipboard_writes(&self) -> Vec<String> { self.inner.lock().map(|g| g.clipboard_writes.clone()).unwrap_or_default() }
    pub fn current_clipboard(&self) -> Option<String> { self.inner.lock().ok().and_then(|g| g.clipboard.clone()) }
    pub fn seed_local_clipboard(&self, text: impl Into<String>) { if let Ok(mut g) = self.inner.lock() { g.clipboard = Some(text.into()); } }
}

impl DesktopBridge for MockDesktopBridge {
    fn notify<'a>(&'a self, app_name: &'a str, replaces_id: u32, summary: &'a str, body: &'a str) -> BridgeFuture<'a, u32> {
        let id = if replaces_id != 0 { replaces_id } else { self.next_id.fetch_add(1, Ordering::Relaxed) };
        if let Ok(mut g) = self.inner.lock() {
            g.notifications.push(RecordedNotification { id, replaces_id, app_name: app_name.into(), summary: summary.into(), body: body.into() });
        }
        Box::pin(async move { Ok(id) })
    }
    fn close_notification(&self, id: u32) -> BridgeFuture<'_, ()> {
        if let Ok(mut g) = self.inner.lock() { g.closed_ids.push(id); }
        Box::pin(async move { Ok(()) })
    }
    fn get_clipboard_text(&self) -> BridgeFuture<'_, Option<String>> {
        let cur = self.current_clipboard();
        Box::pin(async move { Ok(cur) })
    }
    fn set_clipboard_text<'a>(&'a self, text: &'a str) -> BridgeFuture<'a, ()> {
        let owned = text.to_string();
        if let Ok(mut g) = self.inner.lock() { g.clipboard = Some(owned.clone()); g.clipboard_writes.push(owned); }
        Box::pin(async move { Ok(()) })
    }
}
