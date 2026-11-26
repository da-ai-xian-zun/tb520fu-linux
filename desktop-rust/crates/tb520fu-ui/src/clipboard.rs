// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1, zwlr_data_control_manager_v1, zwlr_data_control_offer_v1,
    zwlr_data_control_source_v1,
};

const MAX_TEXT_BYTES: usize = 65_536;
const MAX_IMAGE_BYTES: usize = 12 * 1024 * 1024;
const PIPE_READ_TIMEOUT: Duration = Duration::from_millis(800);
const PIPE_WRITE_TIMEOUT: Duration = Duration::from_millis(800);

/// Incoming clipboard payload observed via `zwlr-data-control-v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardItem {
    Text(String),
    ImagePng(Vec<u8>),
}

pub enum ClipboardCmd {
    SetText(String),
    SetTextAck(String, mpsc::SyncSender<bool>),
    SetPng(Vec<u8>),
    SetPngAck(Vec<u8>, mpsc::SyncSender<bool>),
}

#[derive(Clone)]
pub struct ClipboardCtl {
    tx: mpsc::Sender<ClipboardCmd>,
    cmd_wake_fd: i32,
}

impl ClipboardCtl {
    fn wake(&self) {
        if self.cmd_wake_fd >= 0 {
            let one: u64 = 1;
            unsafe {
                let _ = libc::write(
                    self.cmd_wake_fd,
                    &one as *const u64 as *const libc::c_void,
                    8,
                );
            }
        }
    }

    pub fn set_text(&self, text: String) -> bool {
        let ok = self.tx.send(ClipboardCmd::SetText(text)).is_ok();
        if ok {
            self.wake();
        }
        ok
    }

    /// Set clipboard selection via `zwlr-data-control-v1` and wait up to `8 ms` for flush ack.
    pub fn set_text_ack(&self, text: String) -> bool {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if self.tx.send(ClipboardCmd::SetTextAck(text, ack_tx)).is_err() {
            return false;
        }
        self.wake();
        ack_rx
            .recv_timeout(Duration::from_millis(8))
            .unwrap_or(false)
    }

    /// Publish an `image/png` selection via `zwlr-data-control-v1` (zero external `wl-copy` fork).
    pub fn set_png(&self, png_bytes: Vec<u8>) -> bool {
        if png_bytes.is_empty() || png_bytes.len() > MAX_IMAGE_BYTES {
            return false;
        }
        let ok = self.tx.send(ClipboardCmd::SetPng(png_bytes)).is_ok();
        if ok {
            self.wake();
        }
        ok
    }

    /// Publish an `image/png` selection and wait briefly for compositor flush confirmation.
    pub fn set_png_ack(&self, png_bytes: Vec<u8>) -> bool {
        if png_bytes.is_empty() || png_bytes.len() > MAX_IMAGE_BYTES {
            return false;
        }
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if self.tx.send(ClipboardCmd::SetPngAck(png_bytes, ack_tx)).is_err() {
            return false;
        }
        self.wake();
        ack_rx
            .recv_timeout(Duration::from_millis(24))
            .unwrap_or(false)
    }
}

#[derive(Default)]
struct OfferEntry {
    has_utf8: bool,
    has_plain: bool,
    has_png: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingMime {
    Utf8,
    Plain,
    Png,
}

impl PendingMime {
    fn as_str(self) -> &'static str {
        match self {
            Self::Utf8 => "text/plain;charset=utf-8",
            Self::Plain => "text/plain",
            Self::Png => "image/png",
        }
    }
}

struct ClipWlState {
    mgr: Option<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1>,
    seat: Option<wl_seat::WlSeat>,
    dev: Option<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1>,
    active_source: Option<zwlr_data_control_source_v1::ZwlrDataControlSourceV1>,
    active_bytes: Vec<u8>,
    offers: HashMap<u32, (zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, OfferEntry)>,
    pending_read: Option<(zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, PendingMime)>,
    send_tx: mpsc::SyncSender<(OwnedFd, Vec<u8>)>,
    accept_images: bool,
}

fn content_hash(tag: u8, bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    tag.hash(&mut h);
    bytes.len().hash(&mut h);
    bytes.hash(&mut h);
    h.finish()
}

/// Write `bytes` to a Wayland clipboard pipe `fd` in non-blocking mode with a bounded deadline
/// so an unresponsive peer can never hang the clipboard sender thread or exhaust OS threads.
fn write_pipe_bounded(fd: OwnedFd, bytes: &[u8], timeout: Duration) {
    let raw_fd = fd.as_raw_fd();
    unsafe {
        let fl = libc::fcntl(raw_fd, libc::F_GETFL);
        if fl >= 0 {
            let _ = libc::fcntl(raw_fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
    }
    let deadline = Instant::now() + timeout;
    let mut off = 0usize;
    while off < bytes.len() {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let n = unsafe {
            libc::write(
                raw_fd,
                bytes[off..].as_ptr() as *const libc::c_void,
                bytes.len() - off,
            )
        };
        if n > 0 {
            off += n as usize;
            continue;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == std::io::ErrorKind::WouldBlock {
            let rem_ms = deadline.saturating_duration_since(now).as_millis().min(500) as i32;
            let mut pfd = libc::pollfd {
                fd: raw_fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            let prc = unsafe { libc::poll(&mut pfd, 1, rem_ms.max(1)) };
            if prc <= 0 || (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                break;
            }
            continue;
        }
        break;
    }
    drop(fd);
}

/// Read up to `max_bytes` from a Wayland clipboard receive pipe `fd` with a non-blocking deadline.
fn read_pipe_bounded(fd: OwnedFd, max_bytes: usize, timeout: Duration) -> Option<Vec<u8>> {
    let raw_fd = fd.as_raw_fd();
    unsafe {
        let fl = libc::fcntl(raw_fd, libc::F_GETFL);
        if fl >= 0 {
            let _ = libc::fcntl(raw_fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
    }
    let deadline = Instant::now() + timeout;
    let mut out = Vec::with_capacity(max_bytes.min(4096));
    let mut chunk = [0u8; 8192];
    loop {
        if out.len() >= max_bytes {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let to_read = (max_bytes - out.len()).min(chunk.len());
        let n = unsafe {
            libc::read(
                raw_fd,
                chunk.as_mut_ptr() as *mut libc::c_void,
                to_read,
            )
        };
        if n > 0 {
            out.extend_from_slice(&chunk[..n as usize]);
            continue;
        }
        if n == 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == std::io::ErrorKind::WouldBlock {
            let rem_ms = deadline.saturating_duration_since(now).as_millis().min(500) as i32;
            let mut pfd = libc::pollfd {
                fd: raw_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let prc = unsafe { libc::poll(&mut pfd, 1, rem_ms.max(1)) };
            if prc <= 0 {
                return None;
            }
            if (pfd.revents & libc::POLLIN) != 0 {
                continue;
            }
            if (pfd.revents & libc::POLLHUP) != 0 {
                break;
            }
            return None;
        }
        return None;
    }
    drop(fd);
    Some(out)
}

impl Dispatch<wl_registry::WlRegistry, ()> for ClipWlState {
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
                "zwlr_data_control_manager_v1" => {
                    state.mgr = Some(registry.bind(name, version.min(2), qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(7), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for ClipWlState {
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

impl Dispatch<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1, ()> for ClipWlState {
    fn event(
        _: &mut Self,
        _: &zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
        _: zwlr_data_control_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, ()> for ClipWlState {
    fn event(
        state: &mut Self,
        _: &zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { id } => {
                let oid = id.id().protocol_id();
                state.offers.insert(oid, (id, OfferEntry::default()));
            }
            zwlr_data_control_device_v1::Event::Selection { id } => {
                let Some(offer) = id else { return };
                let oid = offer.id().protocol_id();
                if let Some((obj, info)) = state.offers.remove(&oid) {
                    // Prefer image/png when offered and image capture is enabled (screenshots / copied images
                    // rarely also offer text, and if both exist e.g. browser image copy, PNG preserves the image).
                    let mime = if state.accept_images && info.has_png {
                        Some(PendingMime::Png)
                    } else if info.has_utf8 {
                        Some(PendingMime::Utf8)
                    } else if info.has_plain {
                        Some(PendingMime::Plain)
                    } else {
                        None
                    };
                    if let Some(m) = mime {
                        state.pending_read = Some((obj, m));
                    } else {
                        obj.destroy();
                    }
                }
                for (_, (stale, _)) in state.offers.drain() {
                    stale.destroy();
                }
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(ClipWlState, zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()> for ClipWlState {
    fn event(
        state: &mut Self,
        proxy: &zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event {
            if let Some((_, entry)) = state.offers.get_mut(&proxy.id().protocol_id()) {
                if mime_type == "text/plain;charset=utf-8" || mime_type == "UTF8_STRING" {
                    entry.has_utf8 = true;
                } else if mime_type == "text/plain" || mime_type == "STRING" {
                    entry.has_plain = true;
                } else if mime_type == "image/png" {
                    entry.has_png = true;
                }
            }
        }
    }
}

impl Dispatch<zwlr_data_control_source_v1::ZwlrDataControlSourceV1, ()> for ClipWlState {
    fn event(
        state: &mut Self,
        proxy: &zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { fd, .. } => {
                let bytes = state.active_bytes.clone();
                let _ = state.send_tx.try_send((fd, bytes));
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                proxy.destroy();
                if state
                    .active_source
                    .as_ref()
                    .is_some_and(|s| s.id() == proxy.id())
                {
                    state.active_source = None;
                }
            }
            _ => {}
        }
    }
}

/// Spawn a text-only native `zwlr_data_control_manager_v1` client (used by standalone OSK).
pub fn spawn_native_clipboard(
    on_text: mpsc::Sender<String>,
    wakeup_fd: Option<i32>,
) -> ClipboardCtl {
    let (item_tx, item_rx) = mpsc::channel::<ClipboardItem>();
    let ctl = spawn_clipboard_impl(item_tx, wakeup_fd, false);
    let _ = std::thread::Builder::new()
        .name("tb520fu-clip-txt-fwd".into())
        .spawn(move || {
            while let Ok(item) = item_rx.recv() {
                if let ClipboardItem::Text(t) = item {
                    if on_text.send(t).is_err() {
                        break;
                    }
                }
            }
        });
    ctl
}

/// Spawn a rich (text + `image/png`) zero-polling native `zwlr_data_control_manager_v1` client.
pub fn spawn_native_clipboard_rich(
    on_item: mpsc::Sender<ClipboardItem>,
    wakeup_fd: Option<i32>,
) -> ClipboardCtl {
    spawn_clipboard_impl(on_item, wakeup_fd, true)
}

fn spawn_clipboard_impl(
    on_item: mpsc::Sender<ClipboardItem>,
    wakeup_fd: Option<i32>,
    accept_images: bool,
) -> ClipboardCtl {
    let (cmd_tx, cmd_rx) = mpsc::channel::<ClipboardCmd>();
    let cmd_wake_fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    let _ = std::thread::Builder::new()
        .name("tb520fu-data-control".into())
        .spawn(move || {
            let Ok(conn) = Connection::connect_to_env() else {
                return;
            };
            let mut queue = conn.new_event_queue();
            let qh = queue.handle();
            let (send_tx, send_rx) = mpsc::sync_channel::<(OwnedFd, Vec<u8>)>(16);
            let _ = std::thread::Builder::new()
                .name("tb520fu-clip-tx".into())
                .spawn(move || {
                    while let Ok((fd, bytes)) = send_rx.recv() {
                        write_pipe_bounded(fd, &bytes, PIPE_WRITE_TIMEOUT);
                    }
                });
            let mut state = ClipWlState {
                mgr: None,
                seat: None,
                dev: None,
                active_source: None,
                active_bytes: Vec::new(),
                offers: HashMap::new(),
                pending_read: None,
                send_tx,
                accept_images,
            };
            let _reg = conn.display().get_registry(&qh, ());
            if queue.roundtrip(&mut state).is_err() {
                return;
            }
            let (Some(mgr), Some(seat)) = (&state.mgr, &state.seat) else {
                return;
            };
            state.dev = Some(mgr.get_data_device(seat, &qh, ()));
            let _ = queue.roundtrip(&mut state);

            let mut last_hash: u64 = 0;
            loop {
                // 1. Drain outgoing SetText / SetPng requests
                while let Ok(cmd) = cmd_rx.try_recv() {
                    let (is_png, bytes, ack_opt) = match cmd {
                        ClipboardCmd::SetText(t) => (false, t.into_bytes(), None),
                        ClipboardCmd::SetTextAck(t, ack) => (false, t.into_bytes(), Some(ack)),
                        ClipboardCmd::SetPng(b) => (true, b, None),
                        ClipboardCmd::SetPngAck(b, ack) => (true, b, Some(ack)),
                    };
                    if bytes.is_empty() {
                        if let Some(ack) = ack_opt {
                            let _ = ack.send(false);
                        }
                        continue;
                    }
                    let mut ok = false;
                    if let (Some(mgr), Some(dev)) = (&state.mgr, &state.dev) {
                        if let Some(old) = state.active_source.take() {
                            old.destroy();
                        }
                        let src = mgr.create_data_source(&qh, ());
                        if is_png {
                            src.offer("image/png".into());
                            last_hash = content_hash(2, &bytes);
                        } else {
                            src.offer("text/plain;charset=utf-8".into());
                            src.offer("text/plain".into());
                            src.offer("UTF8_STRING".into());
                            last_hash = content_hash(1, &bytes);
                        }
                        dev.set_selection(Some(&src));
                        state.active_bytes = bytes;
                        state.active_source = Some(src);
                        ok = conn.flush().is_ok();
                    }
                    if let Some(ack) = ack_opt {
                        let _ = ack.send(ok);
                    }
                }

                // 2. Drain incoming selection offers cleanly via non-blocking bounded pipe
                if let Some((offer, mime)) = state.pending_read.take() {
                    let mut fds = [0i32; 2];
                    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0 {
                        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
                        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
                        offer.receive(mime.as_str().to_string(), write_fd.as_fd());
                        let _ = conn.flush();
                        drop(write_fd);
                        offer.destroy();

                        let limit = match mime {
                            PendingMime::Png => MAX_IMAGE_BYTES,
                            PendingMime::Utf8 | PendingMime::Plain => MAX_TEXT_BYTES,
                        };
                        if let Some(buf) = read_pipe_bounded(read_fd, limit, PIPE_READ_TIMEOUT) {
                            let item_opt = match mime {
                                PendingMime::Png => {
                                    // Verify PNG magic header (`\x89PNG\r\n\x1a\n`) before accepting
                                    if buf.len() > 16
                                        && buf.starts_with(b"\x89PNG\r\n\x1a\n")
                                        && buf.len() < MAX_IMAGE_BYTES
                                    {
                                        let h = content_hash(2, &buf);
                                        if h != last_hash {
                                            last_hash = h;
                                            Some(ClipboardItem::ImagePng(buf))
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    }
                                }
                                PendingMime::Utf8 | PendingMime::Plain => {
                                    if let Ok(s) = String::from_utf8(buf) {
                                        let trimmed = s.trim().to_string();
                                        if !trimmed.is_empty() {
                                            let h = content_hash(1, trimmed.as_bytes());
                                            if h != last_hash {
                                                last_hash = h;
                                                Some(ClipboardItem::Text(trimmed))
                                            } else {
                                                None
                                            }
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    }
                                }
                            };
                            if let Some(item) = item_opt {
                                let _ = on_item.send(item);
                                if let Some(wfd) = wakeup_fd {
                                    let one: u64 = 1;
                                    unsafe {
                                        let _ = libc::write(
                                            wfd,
                                            &one as *const u64 as *const libc::c_void,
                                            8,
                                        );
                                    }
                                }
                            }
                        }
                    } else {
                        offer.destroy();
                    }
                }

                // 3. Deep-sleep Wayland + command eventfd (`0` idle wakeups!)
                let _ = conn.flush();
                if let Some(guard) = queue.prepare_read() {
                    let mut pfds = [
                        libc::pollfd {
                            fd: guard.connection_fd().as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: cmd_wake_fd,
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    let nfds = if cmd_wake_fd >= 0 { 2 } else { 1 };
                    let timeout = if cmd_wake_fd >= 0 { -1 } else { 250 };
                    let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, timeout) };
                    if cmd_wake_fd >= 0 && (pfds[1].revents & libc::POLLIN) != 0 {
                        let mut sink = 0u64;
                        unsafe {
                            let _ = libc::read(
                                cmd_wake_fd,
                                &mut sink as *mut u64 as *mut libc::c_void,
                                8,
                            );
                        }
                    }
                    if rc > 0
                        && (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
                    {
                        let _ = guard.read();
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if queue.dispatch_pending(&mut state).is_err() {
                    break;
                }
            }
        });
    ClipboardCtl {
        tx: cmd_tx,
        cmd_wake_fd,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_pipe_read_writes_and_respects_timeout() {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let rfd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let wfd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        write_pipe_bounded(wfd, b"hello-clipboard", Duration::from_millis(200));
        let got = read_pipe_bounded(rfd, 1024, Duration::from_millis(200)).expect("read bytes");
        assert_eq!(got, b"hello-clipboard");

        // Unresponsive writer must time out cleanly instead of blocking forever
        let mut fds2 = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(fds2.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let rfd2 = unsafe { OwnedFd::from_raw_fd(fds2[0]) };
        let _wfd2_held = unsafe { OwnedFd::from_raw_fd(fds2[1]) };
        let t0 = Instant::now();
        assert!(read_pipe_bounded(rfd2, 1024, Duration::from_millis(40)).is_none());
        assert!(t0.elapsed() < Duration::from_millis(250));
    }
}
