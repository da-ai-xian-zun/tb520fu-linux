// SPDX-License-Identifier: MIT
//! Wayland `ext-data-control-v1` clipboard bridge (works identically on KDE Plasma 6 and Niri).
//!
//! All pipe reads and writes (including lazy remote file downloads) run on worker threads so the
//! Wayland event loop is never blocked.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1, ext_data_control_manager_v1, ext_data_control_offer_v1,
    ext_data_control_source_v1,
};

use crate::proto::{percent_encode_file_uri, FileManifest, MAX_BLOB_BYTES, MAX_TEXT_BYTES};

pub const MARKER_MIME: &str = "application/x-tb520fu-clipd-origin";

/// Callback invoked lazily when a local app actually pastes remote files.
pub type MaterializeFn = Arc<dyn Fn(&FileManifest) -> Result<Vec<PathBuf>, String> + Send + Sync>;

#[derive(Clone)]
pub enum RemoteClipboard {
    Text {
        bytes: Arc<Vec<u8>>,
    },
    Image {
        mime: String,
        bytes: Arc<Vec<u8>>,
    },
    Files {
        manifest: Arc<FileManifest>,
        /// Materialized top-level local paths cached on first paste so multiple MIME requests
        /// (`text/uri-list` + `x-special/gnome-copied-files`) only download the batch once.
        cached: Arc<Mutex<Option<Vec<PathBuf>>>>,
        materialize: MaterializeFn,
    },
}

#[derive(Debug)]
pub struct LocalClipboardEvent {
    pub mime: String,
    pub bytes: Vec<u8>,
}

pub enum WlCmd {
    SetRemote(RemoteClipboard),
}

#[derive(Clone)]
pub struct WlHandle {
    tx: mpsc::Sender<WlCmd>,
    wake_fd: i32,
}

impl WlHandle {
    pub fn set_remote(&self, payload: RemoteClipboard) {
        if self.tx.send(WlCmd::SetRemote(payload)).is_ok() && self.wake_fd >= 0 {
            let one: u64 = 1;
            unsafe {
                let _ = libc::write(self.wake_fd, &one as *const u64 as *const libc::c_void, 8);
            }
        }
    }
}

#[derive(Default)]
struct OfferMimes {
    is_ours: bool,
    has_uri_list: bool,
    has_gnome_files: bool,
    has_png: bool,
    has_jpeg: bool,
    has_utf8: bool,
    has_plain: bool,
    has_utf8_string: bool,
}

impl OfferMimes {
    fn pick(&self) -> Option<(&'static str, usize)> {
        if self.is_ours {
            return None;
        }
        if self.has_uri_list {
            Some(("text/uri-list", MAX_TEXT_BYTES as usize))
        } else if self.has_gnome_files {
            Some(("x-special/gnome-copied-files", MAX_TEXT_BYTES as usize))
        } else if self.has_png {
            Some(("image/png", MAX_BLOB_BYTES as usize))
        } else if self.has_jpeg {
            Some(("image/jpeg", MAX_BLOB_BYTES as usize))
        } else if self.has_utf8 {
            Some(("text/plain;charset=utf-8", MAX_TEXT_BYTES as usize))
        } else if self.has_plain {
            Some(("text/plain", MAX_TEXT_BYTES as usize))
        } else if self.has_utf8_string {
            Some(("UTF8_STRING", MAX_TEXT_BYTES as usize))
        } else {
            None
        }
    }
}

struct WlState {
    mgr: Option<ext_data_control_manager_v1::ExtDataControlManagerV1>,
    seat: Option<wl_seat::WlSeat>,
    dev: Option<ext_data_control_device_v1::ExtDataControlDeviceV1>,
    offers: HashMap<u32, (ext_data_control_offer_v1::ExtDataControlOfferV1, OfferMimes)>,
    pending_read: Option<(ext_data_control_offer_v1::ExtDataControlOfferV1, &'static str, usize)>,
    sources: HashMap<u32, (ext_data_control_source_v1::ExtDataControlSourceV1, RemoteClipboard)>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for WlState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "ext_data_control_manager_v1" => {
                    state.mgr = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(7), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WlState {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_data_control_manager_v1::ExtDataControlManagerV1, ()> for WlState {
    fn event(
        _: &mut Self,
        _: &ext_data_control_manager_v1::ExtDataControlManagerV1,
        _: ext_data_control_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_data_control_device_v1::ExtDataControlDeviceV1, ()> for WlState {
    wayland_client::event_created_child!(WlState, ext_data_control_device_v1::ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ext_data_control_offer_v1::ExtDataControlOfferV1, ()),
    ]);

    fn event(
        state: &mut Self,
        _: &ext_data_control_device_v1::ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                let oid = id.id().protocol_id();
                state.offers.insert(oid, (id, OfferMimes::default()));
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                let Some(offer) = id else {
                    return;
                };
                let oid = offer.id().protocol_id();
                if let Some((obj, info)) = state.offers.remove(&oid) {
                    if let Some((mime, cap)) = info.pick() {
                        if let Some((old, _, _)) = state.pending_read.replace((obj, mime, cap)) {
                            old.destroy();
                        }
                    } else {
                        obj.destroy();
                    }
                }
            }
            ext_data_control_device_v1::Event::PrimarySelection { id } => {
                if let Some(offer) = id {
                    let oid = offer.id().protocol_id();
                    if let Some((obj, _)) = state.offers.remove(&oid) {
                        obj.destroy();
                    }
                }
            }
            ext_data_control_device_v1::Event::Finished => {
                eprintln!("tb520fu-clipd: ext_data_control_device finished");
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_data_control_offer_v1::ExtDataControlOfferV1, ()> for WlState {
    fn event(
        state: &mut Self,
        offer: &ext_data_control_offer_v1::ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            let oid = offer.id().protocol_id();
            if let Some((_, info)) = state.offers.get_mut(&oid) {
                match mime_type.as_str() {
                    MARKER_MIME => info.is_ours = true,
                    "text/uri-list" => info.has_uri_list = true,
                    "x-special/gnome-copied-files" => info.has_gnome_files = true,
                    "image/png" => info.has_png = true,
                    "image/jpeg" => info.has_jpeg = true,
                    "text/plain;charset=utf-8" => info.has_utf8 = true,
                    "text/plain" => info.has_plain = true,
                    "UTF8_STRING" => info.has_utf8_string = true,
                    _ => {}
                }
            }
        }
    }
}

impl Dispatch<ext_data_control_source_v1::ExtDataControlSourceV1, ()> for WlState {
    fn event(
        state: &mut Self,
        source: &ext_data_control_source_v1::ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let sid = source.id().protocol_id();
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                let Some((_, payload)) = state.sources.get(&sid) else {
                    drop(fd);
                    return;
                };
                let payload = payload.clone();
                thread::spawn(move || serve_send(payload, &mime_type, fd));
            }
            ext_data_control_source_v1::Event::Cancelled => {
                if let Some((src, _)) = state.sources.remove(&sid) {
                    src.destroy();
                }
            }
            _ => {}
        }
    }
}

fn serve_send(payload: RemoteClipboard, mime_type: &str, fd: OwnedFd) {
    let mut f = std::fs::File::from(fd);
    if mime_type == MARKER_MIME {
        return;
    }
    match payload {
        RemoteClipboard::Text { bytes } => {
            let _ = f.write_all(&bytes);
        }
        RemoteClipboard::Image { bytes, .. } => {
            let _ = f.write_all(&bytes);
        }
        RemoteClipboard::Files {
            manifest,
            cached,
            materialize,
        } => {
            if mime_type == "application/x-kde-cutselection" {
                let _ = f.write_all(b"0");
                return;
            }
            let paths = {
                let mut guard = cached.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref existing) = *guard {
                    existing.clone()
                } else {
                    match materialize(&manifest) {
                        Ok(p) => {
                            *guard = Some(p.clone());
                            p
                        }
                        Err(e) => {
                            eprintln!("tb520fu-clipd: lazy file materialize failed: {e}");
                            return;
                        }
                    }
                }
            };
            let uris: Vec<String> = paths
                .iter()
                .map(|p| percent_encode_file_uri(p))
                .collect();
            let out = if mime_type == "x-special/gnome-copied-files" {
                format!("copy\n{}", uris.join("\n"))
            } else {
                // text/uri-list uses CRLF line endings per RFC 2483
                let mut s = uris.join("\r\n");
                s.push_str("\r\n");
                s
            };
            let _ = f.write_all(out.as_bytes());
        }
    }
}

fn read_offer_async(
    offer: ext_data_control_offer_v1::ExtDataControlOfferV1,
    mime: &'static str,
    cap: usize,
    conn: &Connection,
    local_tx: tokio::sync::mpsc::UnboundedSender<LocalClipboardEvent>,
) {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        offer.destroy();
        return;
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    offer.receive(mime.to_string(), write_fd.as_fd());
    drop(write_fd);
    let _ = conn.flush();
    offer.destroy();

    thread::spawn(move || {
        let mut f = std::fs::File::from(read_fd);
        let mut buf = Vec::new();
        let mut chunk = [0u8; 64 * 1024];
        loop {
            match f.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if n > cap.saturating_sub(buf.len()) {
                        eprintln!(
                            "tb520fu-clipd: local clipboard {mime} exceeds cap ({cap} bytes), skipping"
                        );
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(_) => return,
            }
        }
        if !buf.is_empty() {
            let _ = local_tx.send(LocalClipboardEvent {
                mime: mime.to_string(),
                bytes: buf,
            });
        }
    });
}

fn apply_remote(
    state: &mut WlState,
    qh: &QueueHandle<WlState>,
    payload: RemoteClipboard,
) {
    let (Some(mgr), Some(dev)) = (state.mgr.as_ref(), state.dev.as_ref()) else {
        return;
    };
    let src = mgr.create_data_source(qh, ());
    match &payload {
        RemoteClipboard::Text { .. } => {
            src.offer("text/plain;charset=utf-8".into());
            src.offer("text/plain".into());
            src.offer("UTF8_STRING".into());
            src.offer("TEXT".into());
            src.offer("STRING".into());
        }
        RemoteClipboard::Image { mime, .. } => {
            src.offer(mime.clone());
        }
        RemoteClipboard::Files { .. } => {
            src.offer("text/uri-list".into());
            src.offer("x-special/gnome-copied-files".into());
            src.offer("application/x-kde-cutselection".into());
        }
    }
    src.offer(MARKER_MIME.into());
    while state.sources.len() >= 8 {
        let Some(&oldest_id) = state.sources.keys().min() else { break };
        if let Some((old_src, _)) = state.sources.remove(&oldest_id) {
            old_src.destroy();
        }
    }
    let sid = src.id().protocol_id();
    dev.set_selection(Some(&src));
    state.sources.insert(sid, (src, payload));
}

/// Spawn the Wayland `ext-data-control-v1` watcher/setter thread.
pub fn spawn_wayland(
    local_tx: tokio::sync::mpsc::UnboundedSender<LocalClipboardEvent>,
) -> Result<WlHandle, String> {
    let (cmd_tx, cmd_rx) = mpsc::channel::<WlCmd>();
    let wake_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if wake_fd < 0 {
        return Err("eventfd failed".into());
    }
    let handle = WlHandle {
        tx: cmd_tx,
        wake_fd,
    };

    let conn = Connection::connect_to_env().map_err(|e| format!("Wayland connect failed: {e}"))?;
    let mut eq = conn.new_event_queue::<WlState>();
    let qh = eq.handle();
    let _reg = conn.display().get_registry(&qh, ());

    let mut state = WlState {
        mgr: None,
        seat: None,
        dev: None,
        offers: HashMap::new(),
        pending_read: None,
        sources: HashMap::new(),
    };

    eq.roundtrip(&mut state)
        .map_err(|e| format!("Wayland roundtrip failed: {e}"))?;
    let (Some(mgr), Some(seat)) = (state.mgr.as_ref(), state.seat.as_ref()) else {
        return Err("compositor does not expose ext_data_control_manager_v1 or wl_seat".into());
    };
    state.dev = Some(mgr.get_data_device(seat, &qh, ()));
    eq.roundtrip(&mut state)
        .map_err(|e| format!("Wayland data device roundtrip failed: {e}"))?;
    // Ignore initial pre-existing selection at daemon startup so we don't blindly overwrite peer.
    if let Some((old, _, _)) = state.pending_read.take() {
        old.destroy();
    }

    thread::Builder::new()
        .name("tb520fu-clipd-wl".into())
        .spawn(move || {
            let wl_fd = conn.as_fd().as_raw_fd();
            loop {
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        WlCmd::SetRemote(payload) => apply_remote(&mut state, &qh, payload),
                    }
                }
                if let Some((offer, mime, cap)) = state.pending_read.take() {
                    read_offer_async(offer, mime, cap, &conn, local_tx.clone());
                }
                if conn.flush().is_err() {
                    eprintln!("tb520fu-clipd: Wayland flush failed, exiting");
                    std::process::exit(1);
                }
                let guard = loop {
                    if let Some(g) = eq.prepare_read() {
                        break g;
                    }
                    if eq.dispatch_pending(&mut state).is_err() {
                        std::process::exit(1);
                    }
                    if let Some((offer, mime, cap)) = state.pending_read.take() {
                        read_offer_async(offer, mime, cap, &conn, local_tx.clone());
                    }
                };

                let mut pfds = [
                    libc::pollfd {
                        fd: wl_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                if rc < 0 {
                    drop(guard);
                    continue;
                }
                if (pfds[1].revents & libc::POLLIN) != 0 {
                    let mut drain = 0u64;
                    unsafe {
                        let _ = libc::read(wake_fd, &mut drain as *mut u64 as *mut libc::c_void, 8);
                    }
                }
                if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                    if guard.read().is_err() {
                        eprintln!("tb520fu-clipd: Wayland disconnected, exiting");
                        std::process::exit(1);
                    }
                    if eq.dispatch_pending(&mut state).is_err() {
                        std::process::exit(1);
                    }
                } else {
                    drop(guard);
                }
            }
        })
        .map_err(|e| format!("spawn wayland thread: {e}"))?;

    Ok(handle)
}

#[cfg(test)]
mod g32_wl_tests {
    use super::*;
    use crate::proto::FileEntry;
    use std::sync::atomic::{AtomicUsize, Ordering};
    fn run_serve_send(payload: RemoteClipboard, mime: &str) -> Vec<u8> {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let mut rf = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        let wf = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        serve_send(payload, mime, wf);
        let mut out = Vec::new();
        rf.read_to_end(&mut out).unwrap();
        out
    }
    #[test]
    fn offer_mimes_blocks_own_marker_and_prioritizes_uris_then_images() {
        let ours = OfferMimes {
            is_ours: true,
            has_uri_list: true,
            has_png: true,
            has_utf8: true,
            ..OfferMimes::default()
        };
        assert!(ours.pick().is_none());
        let img = OfferMimes {
            has_png: true,
            has_utf8: true,
            ..OfferMimes::default()
        };
        assert_eq!(img.pick(), Some(("image/png", MAX_BLOB_BYTES as usize)));
        let uri = OfferMimes {
            has_gnome_files: true,
            has_png: true,
            ..OfferMimes::default()
        };
        assert_eq!(
            uri.pick(),
            Some(("x-special/gnome-copied-files", MAX_TEXT_BYTES as usize))
        );
    }
    #[test]
    fn serve_send_caches_lazy_files_across_gnome_and_uri_list_pastes() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cl = Arc::clone(&calls);
        let manifest = Arc::new(FileManifest {
            token: "t1".into(),
            roots: vec!["a b.txt".into()],
            entries: vec![FileEntry {
                rel_path: "a b.txt".into(),
                size: 3,
                is_dir: false,
            }],
            total_bytes: 3,
        });
        let cached = Arc::new(Mutex::new(None));
        let mat: MaterializeFn = Arc::new(move |_| {
            calls_cl.fetch_add(1, Ordering::SeqCst);
            Ok(vec![PathBuf::from("/tmp/inbox/a b.txt")])
        });
        let payload = RemoteClipboard::Files {
            manifest,
            cached,
            materialize: mat,
        };
        assert!(run_serve_send(payload.clone(), MARKER_MIME).is_empty());
        assert_eq!(run_serve_send(payload.clone(), "application/x-kde-cutselection"), b"0");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let gnome = String::from_utf8(run_serve_send(payload.clone(), "x-special/gnome-copied-files")).unwrap();
        assert_eq!(gnome, "copy\nfile:///tmp/inbox/a%20b.txt");
        let uris = String::from_utf8(run_serve_send(payload, "text/uri-list")).unwrap();
        assert_eq!(uris, "file:///tmp/inbox/a%20b.txt\r\n");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
