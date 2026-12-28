// SPDX-License-Identifier: MIT
//! XDG Desktop Portal `org.freedesktop.portal.RemoteDesktop` + runtime `dlopen("libei.so.1")`
//! input emulation backend for KDE Plasma Wayland (`laptop`, `workstation`, Bazzite `handheld`)
//! and GNOME Wayland.
//!
//! - Zero compile-time C library dependency (`libloading` loads `libei.so.1` at runtime only when
//!   `zwlr_virtual_pointer_manager_v1` is unavailable).
//! - Automatically migrates `~/.cache/lan-mouse/remote-desktop.token` to
//!   `~/.cache/tb520fu-link/remote-desktop.token` (`persist_mode = 2`) so KDE Plasma restores
//!   input injection without prompting on every login!
//! - Supports BOTH `ei_device_pointer_motion_absolute` (for 1:1 2D Display-Canvas Cursor Warp!)
//!   and `ei_device_pointer_motion`, `ei_device_button_button`, `ei_device_scroll_delta`,
//!   `ei_device_scroll_discrete`, `ei_device_scroll_stop`, and `ei_device_keyboard_key`.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::os::fd::IntoRawFd;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use libloading::{Library, Symbol};
use zbus::zvariant::{OwnedFd, OwnedObjectPath, OwnedValue, Value};

use crate::input_proto::InputMsg;

const EI_CAP_POINTER: u32 = 1 << 0;
const EI_CAP_POINTER_ABS: u32 = 1 << 1;
const EI_CAP_KEYBOARD: u32 = 1 << 2;
const EI_CAP_SCROLL: u32 = 1 << 4;
const EI_CAP_BUTTON: u32 = 1 << 5;

const EI_EVENT_DISCONNECT: u32 = 2;
const EI_EVENT_SEAT_ADDED: u32 = 3;
const EI_EVENT_DEVICE_ADDED: u32 = 5;
const EI_EVENT_DEVICE_REMOVED: u32 = 6;
const EI_EVENT_DEVICE_PAUSED: u32 = 7;
const EI_EVENT_DEVICE_RESUMED: u32 = 8;

#[repr(C)]
struct EiCtx(u8);
#[repr(C)]
struct EiSeat(u8);
#[repr(C)]
struct EiDevice(u8);
#[repr(C)]
struct EiEvent(u8);
#[repr(C)]
struct EiRegion(u8);

struct LibEiApi {
    _lib: Library,
    ei_new_sender: unsafe extern "C" fn(*mut libc::c_void) -> *mut EiCtx,
    ei_unref: unsafe extern "C" fn(*mut EiCtx) -> *mut EiCtx,
    ei_configure_name: unsafe extern "C" fn(*mut EiCtx, *const libc::c_char),
    ei_setup_backend_fd: unsafe extern "C" fn(*mut EiCtx, libc::c_int) -> libc::c_int,
    ei_get_fd: unsafe extern "C" fn(*mut EiCtx) -> libc::c_int,
    ei_dispatch: unsafe extern "C" fn(*mut EiCtx),
    ei_get_event: unsafe extern "C" fn(*mut EiCtx) -> *mut EiEvent,
    ei_event_unref: unsafe extern "C" fn(*mut EiEvent) -> *mut EiEvent,
    ei_event_get_type: unsafe extern "C" fn(*mut EiEvent) -> u32,
    ei_event_get_seat: unsafe extern "C" fn(*mut EiEvent) -> *mut EiSeat,
    ei_event_get_device: unsafe extern "C" fn(*mut EiEvent) -> *mut EiDevice,
    ei_now: unsafe extern "C" fn(*mut EiCtx) -> u64,
    // Variadic sentinel function in C: `ei_seat_bind_capabilities(seat, cap1, ..., NULL)`
    ei_seat_bind_capabilities: unsafe extern "C" fn(
        *mut EiSeat,
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
    ),
    ei_device_ref: unsafe extern "C" fn(*mut EiDevice) -> *mut EiDevice,
    ei_device_unref: unsafe extern "C" fn(*mut EiDevice) -> *mut EiDevice,
    ei_device_has_capability: unsafe extern "C" fn(*mut EiDevice, u32) -> bool,
    ei_device_start_emulating: unsafe extern "C" fn(*mut EiDevice, u32),
    ei_device_frame: unsafe extern "C" fn(*mut EiDevice, u64),
    ei_device_pointer_motion: unsafe extern "C" fn(*mut EiDevice, f64, f64),
    ei_device_pointer_motion_absolute: unsafe extern "C" fn(*mut EiDevice, f64, f64),
    ei_device_button_button: unsafe extern "C" fn(*mut EiDevice, u32, bool),
    ei_device_scroll_delta: unsafe extern "C" fn(*mut EiDevice, f64, f64),
    ei_device_scroll_discrete: unsafe extern "C" fn(*mut EiDevice, i32, i32),
    ei_device_scroll_stop: unsafe extern "C" fn(*mut EiDevice, bool, bool),
    ei_device_keyboard_key: unsafe extern "C" fn(*mut EiDevice, u32, bool),
    ei_device_get_region: Option<unsafe extern "C" fn(*mut EiDevice, usize) -> *mut EiRegion>,
    ei_region_get_x: Option<unsafe extern "C" fn(*mut EiRegion) -> u32>,
    ei_region_get_y: Option<unsafe extern "C" fn(*mut EiRegion) -> u32>,
    ei_region_get_width: Option<unsafe extern "C" fn(*mut EiRegion) -> u32>,
    ei_region_get_height: Option<unsafe extern "C" fn(*mut EiRegion) -> u32>,
    ei_region_get_physical_scale: Option<unsafe extern "C" fn(*mut EiRegion) -> f64>,
}

impl LibEiApi {
    unsafe fn load() -> Result<Self, String> {
        let lib = Library::new("libei.so.1")
            .or_else(|_| Library::new("libei.so"))
            .map_err(|e| format!("dlopen libei.so.1: {e}"))?;

        macro_rules! sym {
            ($name:ident, $ty:ty) => {{
                let s: Symbol<$ty> = lib
                    .get(concat!(stringify!($name), "\0").as_bytes())
                    .map_err(|e| format!("missing symbol {}: {e}", stringify!($name)))?;
                *s
            }};
        }

        macro_rules! opt_sym {
            ($name:ident, $ty:ty) => {{
                lib.get::<$ty>(concat!(stringify!($name), "\0").as_bytes())
                    .ok()
                    .map(|s| *s)
            }};
        }

        Ok(Self {
            ei_new_sender: sym!(ei_new_sender, unsafe extern "C" fn(*mut libc::c_void) -> *mut EiCtx),
            ei_unref: sym!(ei_unref, unsafe extern "C" fn(*mut EiCtx) -> *mut EiCtx),
            ei_configure_name: sym!(ei_configure_name, unsafe extern "C" fn(*mut EiCtx, *const libc::c_char)),
            ei_setup_backend_fd: sym!(ei_setup_backend_fd, unsafe extern "C" fn(*mut EiCtx, libc::c_int) -> libc::c_int),
            ei_get_fd: sym!(ei_get_fd, unsafe extern "C" fn(*mut EiCtx) -> libc::c_int),
            ei_dispatch: sym!(ei_dispatch, unsafe extern "C" fn(*mut EiCtx)),
            ei_get_event: sym!(ei_get_event, unsafe extern "C" fn(*mut EiCtx) -> *mut EiEvent),
            ei_event_unref: sym!(ei_event_unref, unsafe extern "C" fn(*mut EiEvent) -> *mut EiEvent),
            ei_event_get_type: sym!(ei_event_get_type, unsafe extern "C" fn(*mut EiEvent) -> u32),
            ei_event_get_seat: sym!(ei_event_get_seat, unsafe extern "C" fn(*mut EiEvent) -> *mut EiSeat),
            ei_event_get_device: sym!(ei_event_get_device, unsafe extern "C" fn(*mut EiEvent) -> *mut EiDevice),
            ei_now: sym!(ei_now, unsafe extern "C" fn(*mut EiCtx) -> u64),
            ei_seat_bind_capabilities: sym!(
                ei_seat_bind_capabilities,
                unsafe extern "C" fn(*mut EiSeat, usize, usize, usize, usize, usize, usize)
            ),
            ei_device_ref: sym!(ei_device_ref, unsafe extern "C" fn(*mut EiDevice) -> *mut EiDevice),
            ei_device_unref: sym!(ei_device_unref, unsafe extern "C" fn(*mut EiDevice) -> *mut EiDevice),
            ei_device_has_capability: sym!(ei_device_has_capability, unsafe extern "C" fn(*mut EiDevice, u32) -> bool),
            ei_device_start_emulating: sym!(ei_device_start_emulating, unsafe extern "C" fn(*mut EiDevice, u32)),
            ei_device_frame: sym!(ei_device_frame, unsafe extern "C" fn(*mut EiDevice, u64)),
            ei_device_pointer_motion: sym!(ei_device_pointer_motion, unsafe extern "C" fn(*mut EiDevice, f64, f64)),
            ei_device_pointer_motion_absolute: sym!(ei_device_pointer_motion_absolute, unsafe extern "C" fn(*mut EiDevice, f64, f64)),
            ei_device_button_button: sym!(ei_device_button_button, unsafe extern "C" fn(*mut EiDevice, u32, bool)),
            ei_device_scroll_delta: sym!(ei_device_scroll_delta, unsafe extern "C" fn(*mut EiDevice, f64, f64)),
            ei_device_scroll_discrete: sym!(ei_device_scroll_discrete, unsafe extern "C" fn(*mut EiDevice, i32, i32)),
            ei_device_scroll_stop: sym!(ei_device_scroll_stop, unsafe extern "C" fn(*mut EiDevice, bool, bool)),
            ei_device_keyboard_key: sym!(ei_device_keyboard_key, unsafe extern "C" fn(*mut EiDevice, u32, bool)),
            ei_device_get_region: opt_sym!(
                ei_device_get_region,
                unsafe extern "C" fn(*mut EiDevice, usize) -> *mut EiRegion
            ),
            ei_region_get_x: opt_sym!(ei_region_get_x, unsafe extern "C" fn(*mut EiRegion) -> u32),
            ei_region_get_y: opt_sym!(ei_region_get_y, unsafe extern "C" fn(*mut EiRegion) -> u32),
            ei_region_get_width: opt_sym!(
                ei_region_get_width,
                unsafe extern "C" fn(*mut EiRegion) -> u32
            ),
            ei_region_get_height: opt_sym!(
                ei_region_get_height,
                unsafe extern "C" fn(*mut EiRegion) -> u32
            ),
            ei_region_get_physical_scale: opt_sym!(
                ei_region_get_physical_scale,
                unsafe extern "C" fn(*mut EiRegion) -> f64
            ),
            _lib: lib,
        })
    }
}

#[derive(Debug, Clone)]
pub enum EiCmd {
    Input(InputMsg),
    ReleaseAll,
    /// Live `xdg_output` logical desktop bounding extent `(width, height)` so `map_logical_to_ei_abs`
    /// accurately scales logical coordinates to `ei_region` space on fractional-HiDPI compositors
    /// (`1.6x` / `1.7x` KDE KWin physical EIS regions vs. logical EIS regions).
    SyncLogicalExtent { width: i32, height: i32 },
}

#[derive(Clone)]
pub struct EiEmulatorHandle {
    tx: mpsc::Sender<EiCmd>,
}

impl EiEmulatorHandle {
    pub fn send(&self, cmd: EiCmd) {
        let _ = self.tx.send(cmd);
    }
}

fn cache_token_path() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("tb520fu-link/remote-desktop.token")
}

fn legacy_lan_mouse_token_path() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("lan-mouse/remote-desktop.token")
}

fn load_restore_token() -> Option<String> {
    for path in [cache_token_path(), legacy_lan_mouse_token_path()] {
        if let Ok(raw) = fs::read_to_string(&path) {
            let t = raw.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn save_restore_token(tok: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tok = tok.trim();
    if tok.is_empty() {
        return;
    }
    let dst = cache_token_path();
    if let Some(p) = dst.parent() {
        let _ = fs::create_dir_all(p);
    }
    let tmp = dst.with_extension("tmp");
    if let Ok(mut f) = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
    {
        if f.write_all(tok.as_bytes()).is_ok() {
            let _ = fs::rename(tmp, dst);
        }
    }
}

/// Request a `RemoteDesktop` EIS file descriptor over D-Bus (`org.freedesktop.portal.Desktop`).
async fn open_portal_eis_fd() -> Result<(zbus::Connection, OwnedObjectPath, libc::c_int), String> {
    let conn = zbus::Connection::session()
        .await
        .map_err(|e| format!("D-Bus session: {e}"))?;
    let unique = conn
        .unique_name()
        .ok_or_else(|| "no unique D-Bus name".to_string())?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");

    let proxy = zbus::Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop",
    )
    .await
    .map_err(|e| format!("RemoteDesktop proxy: {e}"))?;

    let pid = std::process::id();
    // 1. CreateSession
    let tok1 = format!("tb520fu_cs_{pid}");
    let req1_path = format!("/org/freedesktop/portal/desktop/request/{unique}/{tok1}");
    let mut opts1: HashMap<&str, Value<'_>> = HashMap::new();
    opts1.insert("handle_token", Value::from(tok1.as_str()));
    opts1.insert(
        "session_handle_token",
        Value::from(format!("tb520fu_sess_{pid}")),
    );
    let res1 = call_portal_request(&conn, &req1_path, async {
        proxy
            .call_method("CreateSession", &(opts1,))
            .await
            .map_err(|e| format!("CreateSession: {e}"))
    })
    .await?;

    let session_str: String = res1
        .get("session_handle")
        .and_then(|v| String::try_from(v.clone()).ok())
        .ok_or_else(|| "missing session_handle in CreateSession response".to_string())?;
    let session_path = OwnedObjectPath::try_from(session_str)
        .map_err(|e| format!("invalid session path: {e}"))?;

    // 2. SelectDevices (`types = 3` [Keyboard | Pointer], `persist_mode = 2`)
    let tok2 = format!("tb520fu_sd_{pid}");
    let req2_path = format!("/org/freedesktop/portal/desktop/request/{unique}/{tok2}");
    let mut opts2: HashMap<&str, Value<'_>> = HashMap::new();
    opts2.insert("handle_token", Value::from(tok2.as_str()));
    opts2.insert("types", Value::U32(3));
    opts2.insert("persist_mode", Value::U32(2));
    let saved_tok = load_restore_token();
    if let Some(ref rt) = saved_tok {
        opts2.insert("restore_token", Value::from(rt.as_str()));
    }
    let _ = call_portal_request(&conn, &req2_path, async {
        proxy
            .call_method("SelectDevices", &(&session_path, opts2))
            .await
            .map_err(|e| format!("SelectDevices: {e}"))
    })
    .await?;

    // 3. Start
    let tok3 = format!("tb520fu_st_{pid}");
    let req3_path = format!("/org/freedesktop/portal/desktop/request/{unique}/{tok3}");
    let mut opts3: HashMap<&str, Value<'_>> = HashMap::new();
    opts3.insert("handle_token", Value::from(tok3.as_str()));
    let res3 = call_portal_request(&conn, &req3_path, async {
        proxy
            .call_method("Start", &(&session_path, "", opts3))
            .await
            .map_err(|e| format!("Start: {e}"))
    })
    .await?;

    if let Some(new_tok) = res3
        .get("restore_token")
        .and_then(|v| String::try_from(v.clone()).ok())
    {
        save_restore_token(&new_tok);
    }

    // 4. ConnectToEIS
    let empty: HashMap<&str, Value<'_>> = HashMap::new();
    let reply = proxy
        .call_method("ConnectToEIS", &(&session_path, empty))
        .await
        .map_err(|e| format!("ConnectToEIS: {e}"))?;
    let owned_fd: OwnedFd = reply
        .body()
        .deserialize()
        .map_err(|e| format!("ConnectToEIS fd: {e}"))?;
    let std_fd: std::os::fd::OwnedFd = owned_fd.into();
    Ok((conn, session_path, std_fd.into_raw_fd()))
}

async fn call_portal_request<F>(
    conn: &zbus::Connection,
    expected_req_path: &str,
    call_fut: F,
) -> Result<HashMap<String, OwnedValue>, String>
where
    F: std::future::Future<Output = Result<zbus::Message, String>>,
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
        tokio::time::timeout(Duration::from_secs(60), next_bus_msg(&mut stream)).await
    {
        let (code, results): (u32, HashMap<String, OwnedValue>) = msg
            .body()
            .deserialize()
            .map_err(|e| format!("Response body: {e}"))?;
        if code != 0 {
            return Err(format!("RemoteDesktop portal denied/cancelled (code={code})"));
        }
        return Ok(results);
    }
    Err("RemoteDesktop portal Response timeout".into())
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

pub fn spawn_ei_emulator() -> EiEmulatorHandle {
    let (tx, rx) = mpsc::channel::<EiCmd>();
    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("ei runtime");
        let mut logical_ext: (i32, i32) = (0, 0);
        loop {
            match unsafe { LibEiApi::load() } {
                Ok(api) => match rt.block_on(open_portal_eis_fd()) {
                    Ok((_dbus_conn, _session_path, eis_fd)) => {
                        run_ei_loop(&api, eis_fd, &rx, &mut logical_ext);
                    }
                    Err(e) => {
                        eprintln!("tb520fu-link [ei]: portal setup deferred: {e}");
                        thread::sleep(Duration::from_secs(5));
                        // Drain stale buffered motions while offline, preserving latest logical extent
                        while let Ok(cmd) = rx.try_recv() {
                            if let EiCmd::SyncLogicalExtent { width, height } = cmd {
                                if width > 0 && height > 0 {
                                    logical_ext = (width, height);
                                }
                            }
                        }
                    }
                },
                Err(e) => {
                    eprintln!("tb520fu-link [ei]: libei unavailable ({e}); sleeping");
                    while rx.recv().is_ok() {}
                    return;
                }
            }
        }
    });
    EiEmulatorHandle { tx }
}

struct EiDevices {
    rel_ptr: *mut EiDevice,
    abs_ptr: *mut EiDevice,
    btn_dev: *mut EiDevice,
    scroll_dev: *mut EiDevice,
    kbd_dev: *mut EiDevice,
    seq: u32,
}

impl Default for EiDevices {
    fn default() -> Self {
        Self {
            rel_ptr: std::ptr::null_mut(),
            abs_ptr: std::ptr::null_mut(),
            btn_dev: std::ptr::null_mut(),
            scroll_dev: std::ptr::null_mut(),
            kbd_dev: std::ptr::null_mut(),
            seq: 1,
        }
    }
}

fn run_ei_loop(
    api: &LibEiApi,
    eis_fd: libc::c_int,
    rx: &mpsc::Receiver<EiCmd>,
    logical_ext: &mut (i32, i32),
) {
    unsafe {
        let ctx = (api.ei_new_sender)(std::ptr::null_mut());
        if ctx.is_null() {
            let _ = libc::close(eis_fd);
            return;
        }
        let cname = CString::new("TB520FU-Link").unwrap();
        (api.ei_configure_name)(ctx, cname.as_ptr());
        if (api.ei_setup_backend_fd)(ctx, eis_fd) != 0 {
            (api.ei_unref)(ctx);
            let _ = libc::close(eis_fd);
            return;
        }
        let poll_fd = (api.ei_get_fd)(ctx);
        let mut devs = EiDevices::default();
        let mut all_devs: Vec<*mut EiDevice> = Vec::new();
        let mut held_keys: HashSet<u32> = HashSet::new();
        let mut held_btns: HashSet<u32> = HashSet::new();
        let mut rem_x = 0.0f64;
        let mut rem_y = 0.0f64;

        loop {
            let mut pfd = libc::pollfd {
                fd: poll_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let _ = libc::poll(&mut pfd, 1, 2);
            if (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                (api.ei_dispatch)(ctx);
            }

            let mut disconnected = false;
            loop {
                let ev = (api.ei_get_event)(ctx);
                if ev.is_null() {
                    break;
                }
                let ety = (api.ei_event_get_type)(ev);
                match ety {
                    EI_EVENT_DISCONNECT => {
                        (api.ei_event_unref)(ev);
                        disconnected = true;
                        break;
                    }
                    EI_EVENT_SEAT_ADDED => {
                        let seat = (api.ei_event_get_seat)(ev);
                        if !seat.is_null() {
                            (api.ei_seat_bind_capabilities)(
                                seat,
                                EI_CAP_POINTER as usize,
                                EI_CAP_POINTER_ABS as usize,
                                EI_CAP_BUTTON as usize,
                                EI_CAP_SCROLL as usize,
                                EI_CAP_KEYBOARD as usize,
                                0usize,
                            );
                        }
                    }
                    EI_EVENT_DEVICE_ADDED => {
                        let d = (api.ei_event_get_device)(ev);
                        if !d.is_null() {
                            let d_ref = (api.ei_device_ref)(d);
                            all_devs.push(d_ref);
                        }
                    }
                    EI_EVENT_DEVICE_RESUMED => {
                        let d = (api.ei_event_get_device)(ev);
                        if !d.is_null() {
                            devs.seq = devs.seq.wrapping_add(1);
                            (api.ei_device_start_emulating)(d, devs.seq);
                            if (api.ei_device_has_capability)(d, EI_CAP_POINTER) {
                                devs.rel_ptr = d;
                            }
                            if (api.ei_device_has_capability)(d, EI_CAP_POINTER_ABS) {
                                devs.abs_ptr = d;
                            }
                            if (api.ei_device_has_capability)(d, EI_CAP_BUTTON) {
                                devs.btn_dev = d;
                            }
                            if (api.ei_device_has_capability)(d, EI_CAP_SCROLL) {
                                devs.scroll_dev = d;
                            }
                            if (api.ei_device_has_capability)(d, EI_CAP_KEYBOARD) {
                                devs.kbd_dev = d;
                            }
                        }
                    }
                    EI_EVENT_DEVICE_PAUSED | EI_EVENT_DEVICE_REMOVED => {
                        let d = (api.ei_event_get_device)(ev);
                        if devs.rel_ptr == d {
                            devs.rel_ptr = std::ptr::null_mut();
                        }
                        if devs.abs_ptr == d {
                            devs.abs_ptr = std::ptr::null_mut();
                        }
                        if devs.btn_dev == d {
                            devs.btn_dev = std::ptr::null_mut();
                        }
                        if devs.scroll_dev == d {
                            devs.scroll_dev = std::ptr::null_mut();
                        }
                        if devs.kbd_dev == d {
                            devs.kbd_dev = std::ptr::null_mut();
                        }
                        if ety == EI_EVENT_DEVICE_REMOVED {
                            if let Some(pos) = all_devs.iter().position(|&x| x == d) {
                                let old = all_devs.remove(pos);
                                (api.ei_device_unref)(old);
                            }
                        }
                    }
                    _ => {}
                }
                (api.ei_event_unref)(ev);
            }
            if disconnected {
                break;
            }

            // `lan-mouse` PR #526 backpressure recovery: drain & coalesce burst relative motion
            // frames before writing to libei, and pump `ei_dispatch` every 16 events so EIS socket
            // buffers never overflow or disconnect under 1000 Hz gaming-mouse polling!
            let mut batch: Vec<EiCmd> = Vec::new();
            while let Ok(cmd) = rx.try_recv() {
                if let (
                    Some(EiCmd::Input(InputMsg::MotionRel {
                        dx_milli: prev_dx,
                        dy_milli: prev_dy,
                    })),
                    EiCmd::Input(InputMsg::MotionRel { dx_milli, dy_milli }),
                ) = (batch.last_mut(), &cmd)
                {
                    *prev_dx = prev_dx.saturating_add(*dx_milli);
                    *prev_dy = prev_dy.saturating_add(*dy_milli);
                    continue;
                }
                batch.push(cmd);
            }

            for (step_idx, cmd) in batch.into_iter().enumerate() {
                if step_idx > 0 && step_idx % 16 == 0 {
                    (api.ei_dispatch)(ctx);
                }
                let now = (api.ei_now)(ctx);
                match cmd {
                    EiCmd::SyncLogicalExtent { width, height } => {
                        if width > 0 && height > 0 {
                            *logical_ext = (width, height);
                        }
                    }
                    EiCmd::ReleaseAll => {
                        release_held_ei(api, &devs, now, &mut held_keys, &mut held_btns);
                    }
                    EiCmd::Input(msg) => match msg {
                        InputMsg::Enter {
                            target_x, target_y, ..
                        } => {
                            rem_x = 0.0;
                            rem_y = 0.0;
                            if !devs.abs_ptr.is_null() {
                                let (ex, ey) = map_logical_to_ei_abs(
                                    api,
                                    devs.abs_ptr,
                                    target_x,
                                    target_y,
                                    *logical_ext,
                                );
                                (api.ei_device_pointer_motion_absolute)(devs.abs_ptr, ex, ey);
                                (api.ei_device_frame)(devs.abs_ptr, now);
                            }
                        }
                        InputMsg::Leave {
                            return_x, return_y, ..
                        } => {
                            release_held_ei(api, &devs, now, &mut held_keys, &mut held_btns);
                            // Sentinel `Leave { return_x: 0, return_y: 0 }` means release capture in place:
                            // NEVER warp the user's cursor to `(0, 0)` top-left corner!
                            if !devs.abs_ptr.is_null() && (return_x > 0 || return_y > 0) {
                                let (ex, ey) = map_logical_to_ei_abs(
                                    api,
                                    devs.abs_ptr,
                                    return_x,
                                    return_y,
                                    *logical_ext,
                                );
                                (api.ei_device_pointer_motion_absolute)(devs.abs_ptr, ex, ey);
                                (api.ei_device_frame)(devs.abs_ptr, now);
                            }
                        }
                        InputMsg::MotionRel { dx_milli, dy_milli } => {
                            if !devs.rel_ptr.is_null() {
                                let dx = (dx_milli as f64) / 1000.0 + rem_x;
                                let dy = (dy_milli as f64) / 1000.0 + rem_y;
                                rem_x = 0.0;
                                rem_y = 0.0;
                                (api.ei_device_pointer_motion)(devs.rel_ptr, dx, dy);
                                (api.ei_device_frame)(devs.rel_ptr, now);
                            }
                        }
                        InputMsg::Button { button, pressed } => {
                            if !devs.btn_dev.is_null() {
                                if pressed {
                                    held_btns.insert(button);
                                } else {
                                    held_btns.remove(&button);
                                }
                                (api.ei_device_button_button)(devs.btn_dev, button, pressed);
                                (api.ei_device_frame)(devs.btn_dev, now);
                            }
                        }
                        InputMsg::Scroll {
                            horiz,
                            value_milli,
                            discrete120,
                            stop,
                            ..
                        } => {
                            if !devs.scroll_dev.is_null() {
                                if stop {
                                    (api.ei_device_scroll_stop)(devs.scroll_dev, horiz, !horiz);
                                } else if discrete120 != 0 {
                                    let (dx, dy) = if horiz {
                                        (discrete120, 0)
                                    } else {
                                        (0, discrete120)
                                    };
                                    (api.ei_device_scroll_discrete)(devs.scroll_dev, dx, dy);
                                } else {
                                    let val = (value_milli as f64) / 1000.0;
                                    let (dx, dy) = if horiz { (val, 0.0) } else { (0.0, val) };
                                    (api.ei_device_scroll_delta)(devs.scroll_dev, dx, dy);
                                }
                                (api.ei_device_frame)(devs.scroll_dev, now);
                            }
                        }
                        InputMsg::Key { keycode, pressed } => {
                            if !devs.kbd_dev.is_null() {
                                if pressed {
                                    held_keys.insert(keycode);
                                } else {
                                    held_keys.remove(&keycode);
                                }
                                (api.ei_device_keyboard_key)(devs.kbd_dev, keycode, pressed);
                                (api.ei_device_frame)(devs.kbd_dev, now);
                            }
                        }
                        _ => {}
                    },
                }
            }
        }

        for d in all_devs {
            (api.ei_device_unref)(d);
        }
        (api.ei_unref)(ctx);
    }
}

unsafe fn release_held_ei(
    api: &LibEiApi,
    devs: &EiDevices,
    now: u64,
    held_keys: &mut HashSet<u32>,
    held_btns: &mut HashSet<u32>,
) {
    if !devs.btn_dev.is_null() && !held_btns.is_empty() {
        for b in held_btns.drain() {
            (api.ei_device_button_button)(devs.btn_dev, b, false);
        }
        (api.ei_device_frame)(devs.btn_dev, now);
    } else {
        held_btns.clear();
    }
    if !devs.kbd_dev.is_null() && !held_keys.is_empty() {
        for k in held_keys.drain() {
            (api.ei_device_keyboard_key)(devs.kbd_dev, k, false);
        }
        (api.ei_device_frame)(devs.kbd_dev, now);
    } else {
        held_keys.clear();
    }
}

#[derive(Debug, Clone, Copy)]
struct EiRegionBox {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    scale: f64,
}

fn transform_logical_with_ei_regions(
    regions: &[EiRegionBox],
    logical_x: i32,
    logical_y: i32,
    logical_ext: (i32, i32),
) -> (f64, f64) {
    if regions.is_empty() {
        return (logical_x.max(0) as f64, logical_y.max(0) as f64);
    }
    let min_x = regions.iter().map(|r| r.x).min().unwrap_or(0);
    let min_y = regions.iter().map(|r| r.y).min().unwrap_or(0);
    let max_x = regions
        .iter()
        .map(|r| r.x.saturating_add(r.w))
        .max()
        .unwrap_or(1)
        .max(min_x + 1);
    let max_y = regions
        .iter()
        .map(|r| r.y.saturating_add(r.h))
        .max()
        .unwrap_or(1)
        .max(min_y + 1);
    let ei_w = (max_x - min_x) as f64;
    let ei_h = (max_y - min_y) as f64;

    let (sx, sy) = if logical_ext.0 > 0 && logical_ext.1 > 0 {
        (
            ei_w / (logical_ext.0 as f64),
            ei_h / (logical_ext.1 as f64),
        )
    } else {
        let sc = regions
            .first()
            .map(|r| if r.scale > 0.1 { r.scale } else { 1.0 })
            .unwrap_or(1.0);
        (sc, sc)
    };

    let raw_x = (min_x as f64) + (logical_x as f64) * sx;
    let raw_y = (min_y as f64) + (logical_y as f64) * sy;

    // Clamp strictly inside the nearest valid `ei_region` so the EIS compositor never drops
    // a boundary pixel due to fractional HiDPI rounding (e.g. `1600 * 1.6 = 2560.0` vs `2559.0`).
    let mut best_pt = (
        raw_x.clamp(min_x as f64, (max_x as f64 - 1.0).max(min_x as f64)),
        raw_y.clamp(min_y as f64, (max_y as f64 - 1.0).max(min_y as f64)),
    );
    let mut best_d2 = f64::INFINITY;
    for r in regions {
        if r.w == 0 || r.h == 0 {
            continue;
        }
        let rx0 = r.x as f64;
        let ry0 = r.y as f64;
        let rx1 = ((r.x.saturating_add(r.w)) as f64 - 1.0).max(rx0);
        let ry1 = ((r.y.saturating_add(r.h)) as f64 - 1.0).max(ry0);
        let cx = raw_x.clamp(rx0, rx1);
        let cy = raw_y.clamp(ry0, ry1);
        let d2 = (cx - raw_x) * (cx - raw_x) + (cy - raw_y) * (cy - raw_y);
        if d2 < best_d2 {
            best_d2 = d2;
            best_pt = (cx, cy);
            if d2 == 0.0 {
                break;
            }
        }
    }
    best_pt
}

unsafe fn map_logical_to_ei_abs(
    api: &LibEiApi,
    dev: *mut EiDevice,
    logical_x: i32,
    logical_y: i32,
    logical_ext: (i32, i32),
) -> (f64, f64) {
    let (Some(get_reg), Some(get_x), Some(get_y), Some(get_w), Some(get_h)) = (
        api.ei_device_get_region,
        api.ei_region_get_x,
        api.ei_region_get_y,
        api.ei_region_get_width,
        api.ei_region_get_height,
    ) else {
        return (logical_x.max(0) as f64, logical_y.max(0) as f64);
    };
    let mut regions = Vec::new();
    for idx in 0..16usize {
        let reg = get_reg(dev, idx);
        if reg.is_null() {
            break;
        }
        let w = get_w(reg);
        let h = get_h(reg);
        if w > 0 && h > 0 {
            let scale = api
                .ei_region_get_physical_scale
                .map(|f| f(reg))
                .unwrap_or(1.0);
            regions.push(EiRegionBox {
                x: get_x(reg),
                y: get_y(reg),
                w,
                h,
                scale,
            });
        }
    }
    transform_logical_with_ei_regions(&regions, logical_x, logical_y, logical_ext)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_logical_coords_across_fractional_hidpi_physical_and_logical_ei_regions() {
        // 1. KDE KWin physical EIS region (`2560x1600` @ `1.6x`, logical desktop `1600x1000`)
        let phys_reg = [EiRegionBox {
            x: 0,
            y: 0,
            w: 2560,
            h: 1600,
            scale: 1.6,
        }];
        let (x, y) = transform_logical_with_ei_regions(&phys_reg, 800, 500, (1600, 1000));
        assert!((x - 1280.0).abs() < 0.5 && (y - 800.0).abs() < 0.5);
        let (rx, ry) = transform_logical_with_ei_regions(&phys_reg, 1592, 999, (1600, 1000));
        assert!(rx > 2540.0 && rx <= 2559.0 && ry <= 1599.0);

        // 2. Logical EIS region (`1600x1000` @ `1.6x`, logical desktop `1600x1000`) -> 1:1 no double-scale!
        let log_reg = [EiRegionBox {
            x: 0,
            y: 0,
            w: 1600,
            h: 1000,
            scale: 1.6,
        }];
        let (lx, ly) = transform_logical_with_ei_regions(&log_reg, 1592, 500, (1600, 1000));
        assert!((lx - 1592.0).abs() < 0.5 && (ly - 500.0).abs() < 0.5);
    }
}
