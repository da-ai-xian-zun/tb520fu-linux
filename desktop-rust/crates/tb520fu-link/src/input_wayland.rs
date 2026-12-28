// SPDX-License-Identifier: MIT
//! Unified Pure-Rust Wayland Input Capture, 2D Segment Barriers, Push-Through Resistance,
//! Breathing Edge Glow, Drag-and-Drop Edge Shelf (`Drop Zone`), Progress/Toast OSD,
//! and Niri (`zwlr_virtual_pointer_v1` + `zwp_virtual_keyboard_v1`) / KDE (`EiEmulatorHandle`)
//! Emulation Engine (`input_wayland.rs`).

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use cosmic_text::{Attrs, Buffer as TextBuffer, Family, FontSystem, Metrics, Shaping, SwashCache};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer, wl_keyboard,
    wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1, zwp_keyboard_shortcuts_inhibitor_v1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
};
use wayland_protocols::wp::pointer_gestures::zv1::client::{
    zwp_pointer_gesture_swipe_v1, zwp_pointer_gestures_v1,
};
use wayland_protocols::wp::pointer_warp::v1::client::wp_pointer_warp_v1;
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1, zwp_relative_pointer_v1,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1, zwlr_layer_surface_v1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

use crate::emulate_ei::{spawn_ei_emulator, EiCmd, EiEmulatorHandle};
use crate::stylus::{spawn_stylus_uinput_emitter, StylusUinputHandle};
use crate::input_proto::{
    try_dispatch_niri_mod_shortcut, IdleActivityPoker, InputMsg, JnrKeyParitySender,
    JnrKeyParityWatchdog, NiriSwipeBridge, KEY_DOWN,
    KEY_ESC, KEY_L, KEY_LEFT, KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_RIGHT,
    KEY_RIGHTALT, KEY_RIGHTCTRL, KEY_RIGHTMETA, KEY_RIGHTSHIFT, KEY_SCROLLLOCK, KEY_UP,
};
use crate::mesh::{MeshRuntime, UdpChannel};
use crate::topology::{EdgeSide, OutputGeom, SharedEdgeSegment};

const FALLBACK_XKB_KEYMAP: &str = r#"xkb_keymap {
xkb_keycodes "evdev+aliases(qwerty)" {
    minimum = 8;
    maximum = 255;
    <ESC> = 9; <AE01> = 10; <AE02> = 11; <AE03> = 12; <AE04> = 13; <AE05> = 14;
    <AE06> = 15; <AE07> = 16; <AE08> = 17; <AE09> = 18; <AE10> = 19; <AE11> = 20; <AE12> = 21;
    <BKSP> = 22; <TAB> = 23; <AD01> = 24; <AD02> = 25; <AD03> = 26; <AD04> = 27; <AD05> = 28;
    <AD06> = 29; <AD07> = 30; <AD08> = 31; <AD09> = 32; <AD10> = 33; <AD11> = 34; <AD12> = 35;
    <RTRN> = 36; <LCTL> = 37; <AC01> = 38; <AC02> = 39; <AC03> = 40; <AC04> = 41; <AC05> = 42;
    <AC06> = 43; <AC07> = 44; <AC08> = 45; <AC09> = 46; <AC10> = 47; <AC11> = 48; <TLDE> = 49;
    <LFSH> = 50; <BKSL> = 51; <AB01> = 52; <AB02> = 53; <AB03> = 54; <AB04> = 55; <AB05> = 56;
    <AB06> = 57; <AB07> = 58; <AB08> = 59; <AB09> = 60; <AB10> = 61; <RTSH> = 62; <LALT> = 64;
    <SPCE> = 65; <CAPS> = 66; <UP> = 111; <LEFT> = 113; <RGHT> = 114; <DOWN> = 116;
    <RCTL> = 105; <RALT> = 108; <LWIN> = 133; <RWIN> = 134;
};
xkb_types "complete" {
    type "ONE_LEVEL" { modifiers= none; level_name[Level1]= "Any"; };
    type "TWO_LEVEL" { modifiers= Shift; map[Shift]= Level2; level_name[Level1]= "Base"; level_name[Level2]= "Shift"; };
    type "ALPHABETIC" { modifiers= Shift+Lock; map[Shift]= Level2; map[Lock]= Level2; level_name[Level1]= "Base"; level_name[Level2]= "Caps"; };
};
xkb_compatibility "complete" {
    interpret Shift_L { action= SetMods(modifiers=Shift); };
    interpret Shift_R { action= SetMods(modifiers=Shift); };
    interpret Control_L { action= SetMods(modifiers=Control); };
    interpret Control_R { action= SetMods(modifiers=Control); };
    interpret Alt_L { action= SetMods(modifiers=Mod1); };
    interpret Alt_R { action= SetMods(modifiers=Mod1); };
    interpret Super_L { action= SetMods(modifiers=Mod4); };
    interpret Super_R { action= SetMods(modifiers=Mod4); };
};
xkb_symbols "pc+us" {
    name[group1]="English (US)";
    key <ESC> { [ Escape ] };
    key <AE01> { [ 1, exclam ] }; key <AE02> { [ 2, at ] }; key <AE03> { [ 3, numbersign ] };
    key <AE04> { [ 4, dollar ] }; key <AE05> { [ 5, percent ] }; key <AE06> { [ 6, asciicircum ] };
    key <AE07> { [ 7, ampersand ] }; key <AE08> { [ 8, asterisk ] }; key <AE09> { [ 9, parenleft ] };
    key <AE10> { [ 0, parenright ] }; key <AE11> { [ minus, underscore ] }; key <AE12> { [ equal, plus ] };
    key <BKSP> { [ BackSpace ] }; key <TAB> { [ Tab ] };
    key <AD01> { [ q, Q ] }; key <AD02> { [ w, W ] }; key <AD03> { [ e, E ] }; key <AD04> { [ r, R ] };
    key <AD05> { [ t, T ] }; key <AD06> { [ y, Y ] }; key <AD07> { [ u, U ] }; key <AD08> { [ i, I ] };
    key <AD09> { [ o, O ] }; key <AD10> { [ p, P ] }; key <AD11> { [ bracketleft, braceleft ] };
    key <AD12> { [ bracketright, braceright ] }; key <RTRN> { [ Return ] };
    key <AC01> { [ a, A ] }; key <AC02> { [ s, S ] }; key <AC03> { [ d, D ] }; key <AC04> { [ f, F ] };
    key <AC05> { [ g, G ] }; key <AC06> { [ h, H ] }; key <AC07> { [ j, J ] }; key <AC08> { [ k, K ] };
    key <AC09> { [ l, L ] }; key <AC10> { [ semicolon, colon ] }; key <AC11> { [ apostrophe, quotedbl ] };
    key <TLDE> { [ grave, asciitilde ] }; key <BKSL> { [ backslash, bar ] };
    key <AB01> { [ z, Z ] }; key <AB02> { [ x, X ] }; key <AB03> { [ c, C ] }; key <AB04> { [ v, V ] };
    key <AB05> { [ b, B ] }; key <AB06> { [ n, N ] }; key <AB07> { [ m, M ] }; key <AB08> { [ comma, less ] };
    key <AB09> { [ period, greater ] }; key <AB10> { [ slash, question ] };
    key <SPCE> { [ space ] }; key <UP> { [ Up ] }; key <DOWN> { [ Down ] };
    key <LEFT> { [ Left ] }; key <RGHT> { [ Right ] };
    key <LFSH> { [ Shift_L ] }; key <RTSH> { [ Shift_R ] };
    key <LCTL> { [ Control_L ] }; key <RCTL> { [ Control_R ] };
    key <LALT> { [ Alt_L ] }; key <RALT> { [ Alt_R ] };
    key <LWIN> { [ Super_L ] }; key <RWIN> { [ Super_R ] };
    modifier_map Shift { <LFSH>, <RTSH> };
    modifier_map Control { <LCTL>, <RCTL> };
    modifier_map Mod1 { <LALT>, <RALT> };
    modifier_map Mod4 { <LWIN>, <RWIN> };
};
};
"#;

#[derive(Debug, Clone)]
pub enum InputCmd {
    /// Update active 2D shared edge segments & peer display names for Drop-Zone labels.
    UpdateTopology {
        segments: Vec<SharedEdgeSegment>,
        peer_names: HashMap<String, String>,
    },
    /// Configure push-through resistance (px), edge lock, and pointer speed multiplier (`1.0` = 100%).
    UpdatePrefs {
        edge_locked: bool,
        resistance_px: f32,
        pointer_speed: f32,
        edge_glow: bool,
        drop_shelf_enabled: bool,
        niri_gesture_bridge: bool,
        output_filter: String,
    },
    /// Handle an incoming fastpath UDP input frame from `src_node_id`.
    NetworkInput {
        src_node_id: String,
        msg: InputMsg,
    },
    /// Immediately release capture / emulated keys if `peer_id` unplugged or `None` = release all (e.g. `SIGUSR1`).
    ForceRelease {
        peer_id: Option<String>,
    },
    /// Show a floating OSD toast / file transfer progress bar (`progress_pct: Option<u8>`).
    ShowOsd {
        title: String,
        progress_pct: Option<u8>,
        duration_ms: u32,
    },
    /// Inject reverse touch/pointer/keyboard/stylus input from an active Soft DP-in (`ext_display`) viewer
    /// directly onto the host virtual output without requiring an edge-barrier `incoming` session.
    ExtDisplayInput(InputMsg),
    /// Release any held keys/buttons injected by an `ext_display` session on teardown.
    ExtDisplayRelease,
}

#[derive(Debug, Clone)]
pub enum InputEngineEvent {
    OutputsChanged(Vec<OutputGeom>),
    EdgeLockToggled(bool),
    ActiveControlChanged {
        controlling_peer: Option<String>,
        controlled_by: Option<String>,
    },
    DropShelfPayload {
        target_node_id: String,
        mime: String,
        bytes: Vec<u8>,
    },
}

#[derive(Clone)]
pub struct InputEngineHandle {
    tx: mpsc::Sender<InputCmd>,
    wake_fd: i32,
}

impl InputEngineHandle {
    pub fn send(&self, cmd: InputCmd) {
        if self.tx.send(cmd).is_ok() && self.wake_fd >= 0 {
            let one: u64 = 1;
            unsafe {
                let _ = libc::write(
                    self.wake_fd,
                    &one as *const u64 as *const libc::c_void,
                    8,
                );
            }
        }
    }
}

pub fn spawn_input_engine(
    mesh: Arc<MeshRuntime>,
    ev_tx: tokio::sync::mpsc::UnboundedSender<InputEngineEvent>,
) -> InputEngineHandle {
    let (tx, rx) = mpsc::channel::<InputCmd>();
    let wake_fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    let handle = InputEngineHandle { tx, wake_fd };

    let rt_tokio = tokio::runtime::Handle::current();
    thread::spawn(move || {
        loop {
            match run_wayland_input_loop(mesh.clone(), &rx, wake_fd, &ev_tx, &rt_tokio) {
                Ok(()) => break,
                Err(e) => {
                    eprintln!("tb520fu-link [wayland-input]: session loop ended ({e}), retrying in 2s");
                    thread::sleep(Duration::from_secs(2));
                }
            }
        }
    });

    handle
}

#[derive(Clone, Debug)]
struct TrackedOutput {
    global_name: u32,
    wl_out: wl_output::WlOutput,
    xdg_out: Option<zxdg_output_v1::ZxdgOutputV1>,
    name: String,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: i32,
    ready: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct EdgeKey {
    output_global: u32,
    side: EdgeSide,
}

struct EdgeBarrierWindow {
    _key: EdgeKey,
    output_name: String,
    surface: wl_surface::WlSurface,
    layer_surf: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    width: u32,
    height: u32,
    configured: bool,
    glow_alpha: f32, // 0.0..=1.0
    drop_hover_peer: Option<(String, String)>, // (node_id, display_name)
    shm_buf: Option<(OwnedFd, wl_shm_pool::WlShmPool, wl_buffer::WlBuffer, usize)>,
    last_rendered_visual: Option<(u32, u32, u8, Option<String>)>,
    last_glow_render_at: Option<Instant>,
}

struct OsdWindow {
    surface: wl_surface::WlSurface,
    layer_surf: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    width: u32,
    height: u32,
    configured: bool,
    title: String,
    progress_pct: Option<u8>,
    expires_at: Instant,
    shm_buf: Option<(OwnedFd, wl_shm_pool::WlShmPool, wl_buffer::WlBuffer, usize)>,
}

enum OutgoingPhase {
    Idle,
    /// Pointer touched shared edge segment; accumulating push-through distance before crossing!
    Pushing {
        key: EdgeKey,
        seg: SharedEdgeSegment,
        hit_offset: f64,
        pushed_px: f64,
        started_at: Instant,
        locked_ptr: zwp_locked_pointer_v1::ZwpLockedPointerV1,
    },
    /// Actively controlling `peer_node_id`!
    Active {
        key: EdgeKey,
        peer_node_id: String,
        enter_msg: InputMsg,
        started_at: Instant,
        last_enter_retry: Instant,
        enter_retries_left: u8,
        peer_acked: bool,
        last_peer_heartbeat: Instant,
        unacked_travel_px: f64,
        locked_ptr: zwp_locked_pointer_v1::ZwpLockedPointerV1,
        inhibitor: Option<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1>,
        last_sent: Instant,
    },
}

struct IncomingControl {
    peer_node_id: String,
    return_side: EdgeSide,
    cur_x: f64,
    cur_y: f64,
    inward_px: f64,
    entered_at: Instant,
    armed_return: bool,
    last_pkt: Instant,
    last_real_input: Instant,
    last_ack_sent: Instant,
    local_takeover_ready: bool,
}

#[derive(Default)]
struct DragOfferInfo {
    mimes: Vec<String>,
}

struct WlInputState {
    mesh: Arc<MeshRuntime>,
    rt_tokio: tokio::runtime::Handle,
    ev_tx: tokio::sync::mpsc::UnboundedSender<InputEngineEvent>,

    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    xdg_out_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    ptr_constraints: Option<zwp_pointer_constraints_v1::ZwpPointerConstraintsV1>,
    rel_ptr_mgr: Option<zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1>,
    shortcut_inhibit_mgr:
        Option<zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1>,
    gestures_mgr: Option<zwp_pointer_gestures_v1::ZwpPointerGesturesV1>,
    pointer_warp: Option<wp_pointer_warp_v1::WpPointerWarpV1>,
    data_dev_mgr: Option<wl_data_device_manager::WlDataDeviceManager>,
    data_dev: Option<wl_data_device::WlDataDevice>,

    // Native wlroots/Niri virtual emulation globals:
    vptr_mgr: Option<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1>,
    vkbd_mgr: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
    vptr: Option<zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1>,
    vkbd: Option<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    vkbd_keymap_ready: bool,
    host_keymap_bytes: Option<Vec<u8>>,
    ei_emulator: Option<EiEmulatorHandle>,

    pointer: Option<wl_pointer::WlPointer>,
    rel_pointer: Option<zwp_relative_pointer_v1::ZwpRelativePointerV1>,
    swipe_gesture: Option<zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    last_ptr_serial: u32,

    outputs: Vec<TrackedOutput>,
    segments: Vec<SharedEdgeSegment>,
    peer_names: HashMap<String, String>,
    barriers: HashMap<EdgeKey, EdgeBarrierWindow>,
    osd: Option<OsdWindow>,

    edge_locked: bool,
    resistance_px: f32,
    pointer_speed: f32,
    edge_glow: bool,
    drop_shelf_enabled: bool,
    niri_gesture_bridge: bool,
    output_filter: String,

    outgoing: OutgoingPhase,
    incoming: Option<IncomingControl>,
    udp_seq: u32,

    // Local & remote modifier/key tracking:
    local_pressed_keys: HashSet<u32>,
    emulated_pressed_keys: HashSet<u32>,
    emulated_pressed_btns: HashSet<u32>,
    jnr_parity_tx: JnrKeyParitySender,
    jnr_parity_rx: JnrKeyParityWatchdog,
    pending_scroll_is_finger: bool,
    pending_scroll_disc_v: i32,
    pending_scroll_disc_h: i32,

    // Drag-and-Drop Shelf tracking:
    drag_offers: HashMap<u32, (wl_data_offer::WlDataOffer, DragOfferInfo)>,
    active_drag_offer: Option<u32>,
    active_drag_edge: Option<(EdgeKey, String /* peer_node_id */)>,

    niri_swipe: NiriSwipeBridge,
    idle_poker: IdleActivityPoker,
    /// Lazily-created host-side Wacom-compatible `/dev/uinput` pen tablet fed by `StylusFrame`.
    stylus_uinput: Option<StylusUinputHandle>,
    font_sys: FontSystem,
    swash_cache: SwashCache,
    glow_decay_until: HashMap<EdgeKey, Instant>,
    return_cooldown_until: HashMap<EdgeKey, Instant>,
    last_orphan_nack: HashMap<String, Instant>,
    hovered_barrier: Option<(EdgeKey, f64, f64)>,
}

/// unconditionally drain emulated pressed keys; only emit key-up events when
/// the virtual keyboard keymap is ready to interpret them.
fn drain_emulated_keys_for_release(
    keys: &mut HashSet<u32>,
    keymap_ready: bool,
    mut send_key_up: impl FnMut(u32),
) {
    let held = std::mem::take(keys);
    if keymap_ready {
        for k in held {
            send_key_up(k);
        }
    }
}

impl WlInputState {
    fn new(
        mesh: Arc<MeshRuntime>,
        rt_tokio: tokio::runtime::Handle,
        ev_tx: tokio::sync::mpsc::UnboundedSender<InputEngineEvent>,
    ) -> Self {
        Self {
            mesh,
            rt_tokio,
            ev_tx,
            compositor: None,
            shm: None,
            seat: None,
            layer_shell: None,
            xdg_out_mgr: None,
            ptr_constraints: None,
            rel_ptr_mgr: None,
            shortcut_inhibit_mgr: None,
            gestures_mgr: None,
            pointer_warp: None,
            data_dev_mgr: None,
            data_dev: None,
            vptr_mgr: None,
            vkbd_mgr: None,
            vptr: None,
            vkbd: None,
            vkbd_keymap_ready: false,
            host_keymap_bytes: None,
            ei_emulator: None,
            pointer: None,
            rel_pointer: None,
            swipe_gesture: None,
            keyboard: None,
            last_ptr_serial: 0,
            outputs: Vec::new(),
            segments: Vec::new(),
            peer_names: HashMap::new(),
            barriers: HashMap::new(),
            osd: None,
            edge_locked: false,
            resistance_px: 14.0,
            pointer_speed: 1.0,
            edge_glow: true,
            drop_shelf_enabled: false,
            niri_gesture_bridge: true,
            output_filter: String::new(),
            outgoing: OutgoingPhase::Idle,
            incoming: None,
            udp_seq: 1,
            local_pressed_keys: HashSet::new(),
            emulated_pressed_keys: HashSet::new(),
            emulated_pressed_btns: HashSet::new(),
            jnr_parity_tx: JnrKeyParitySender::default(),
            jnr_parity_rx: JnrKeyParityWatchdog::default(),
            pending_scroll_is_finger: false,
            pending_scroll_disc_v: 0,
            pending_scroll_disc_h: 0,
            drag_offers: HashMap::new(),
            active_drag_offer: None,
            active_drag_edge: None,
            niri_swipe: NiriSwipeBridge::default(),
            idle_poker: IdleActivityPoker::new(),
            stylus_uinput: None,
            font_sys: FontSystem::new(),
            swash_cache: SwashCache::new(),
            glow_decay_until: HashMap::new(),
            return_cooldown_until: HashMap::new(),
            last_orphan_nack: HashMap::new(),
            hovered_barrier: None,
        }
    }

    fn desktop_extent(&self) -> (i32, i32) {
        let max_x = self
            .outputs
            .iter()
            .filter(|o| o.ready)
            .map(|o| o.x + o.w)
            .max()
            .unwrap_or(1600);
        let max_y = self
            .outputs
            .iter()
            .filter(|o| o.ready)
            .map(|o| o.y + o.h)
            .max()
            .unwrap_or(1000);
        (max_x.max(1), max_y.max(1))
    }

    fn emit_outputs_changed(&self) {
        let filt = self.output_filter.trim();
        let all_ready: Vec<OutputGeom> = self
            .outputs
            .iter()
            .filter(|o| o.ready && !o.name.is_empty() && o.w > 0 && o.h > 0)
            .map(|o| OutputGeom::new(o.name.clone(), o.x, o.y, o.w, o.h, (o.scale.max(1) as u32) * 1000))
            .collect();
        let geoms: Vec<OutputGeom> = if filt.is_empty() {
            all_ready
        } else {
            let filtered: Vec<OutputGeom> = all_ready
                .iter()
                .filter(|o| o.name == filt)
                .cloned()
                .collect();
            if filtered.is_empty() { all_ready } else { filtered }
        };
        if !geoms.is_empty() {
            let _ = self.ev_tx.send(InputEngineEvent::OutputsChanged(geoms));
        }
        if let Some(ref ei) = self.ei_emulator {
            let (width, height) = self.desktop_extent();
            ei.send(EiCmd::SyncLogicalExtent { width, height });
        }
    }

    fn ensure_emulators(&mut self, qh: &QueueHandle<Self>) {
        if let Some(ref mgr) = self.vptr_mgr {
            if self.vptr.is_none() {
                self.vptr = Some(mgr.create_virtual_pointer(self.seat.as_ref(), qh, ()));
            }
        }
        if let (Some(ref mgr), Some(ref seat)) = (&self.vkbd_mgr, &self.seat) {
            if self.vkbd.is_none() {
                let vk = mgr.create_virtual_keyboard(seat, qh, ());
                self.vkbd = Some(vk);
                self.upload_vkbd_keymap();
            }
        }
        // If compositor lacks `zwlr_virtual_pointer_manager_v1` (e.g. KDE Plasma 6.8!), start `libei` portal backend:
        if self.vptr_mgr.is_none() && self.ei_emulator.is_none() {
            let ei = spawn_ei_emulator();
            let (width, height) = self.desktop_extent();
            ei.send(EiCmd::SyncLogicalExtent { width, height });
            self.ei_emulator = Some(ei);
        }
    }

    fn upload_vkbd_keymap(&mut self) {
        let Some(ref vk) = self.vkbd else { return };
        let bytes = self
            .host_keymap_bytes
            .clone()
            .unwrap_or_else(|| {
                let mut b = FALLBACK_XKB_KEYMAP.as_bytes().to_vec();
                b.push(0);
                b
            });
        if let Ok(fd) = create_memfd_with_bytes(&bytes) {
            vk.keymap(1, fd.as_fd(), bytes.len() as u32);
            self.vkbd_keymap_ready = true;
        }
    }

    fn send_udp_input(&mut self, dst_node_id: &str, msg: &InputMsg) {
        self.udp_seq = self.udp_seq.wrapping_add(1);
        let seq = self.udp_seq;
        let mut payload = Vec::with_capacity(24);
        msg.encode(&mut payload);
        let mesh = self.mesh.clone();
        let dst = dst_node_id.to_string();
        self.rt_tokio.spawn(async move {
            let _ = mesh.send_udp_to(&dst, UdpChannel::Input, seq, &payload).await;
        });
    }

    /// drop drag hover/offer state bound to a barrier that is being destroyed.
    fn clear_drag_state_for_edge(&mut self, key: EdgeKey) {
        if self
            .active_drag_edge
            .as_ref()
            .is_some_and(|(edge_key, _)| *edge_key == key)
        {
            self.active_drag_edge = None;
            self.destroy_active_drag_offer();
        }
    }

    fn destroy_active_drag_offer(&mut self) {
        if let Some(oid) = self.active_drag_offer.take() {
            if let Some((offer, _)) = self.drag_offers.remove(&oid) {
                offer.destroy();
            }
        }
    }

    /// remove a hot-unplugged output, releasing any locked outgoing capture
    /// and drag/barrier state tied to its global name.
    fn handle_global_remove(&mut self, global_name: u32, qh: &QueueHandle<Self>) {
        let before = self.outputs.len();
        self.outputs.retain(|o| {
            if o.global_name == global_name {
                if let Some(ref x) = o.xdg_out {
                    x.destroy();
                }
                o.wl_out.release();
                false
            } else {
                true
            }
        });
        if self.outputs.len() == before {
            return;
        }
        let outgoing_on_removed = match &self.outgoing {
            OutgoingPhase::Pushing { key, .. } | OutgoingPhase::Active { key, .. } => {
                key.output_global == global_name
            }
            OutgoingPhase::Idle => false,
        };
        if outgoing_on_removed {
            self.release_outgoing(true, qh);
        }
        if self
            .active_drag_edge
            .as_ref()
            .is_some_and(|(key, _)| key.output_global == global_name)
        {
            self.active_drag_edge = None;
            self.destroy_active_drag_offer();
        }
        self.rebuild_barriers(qh);
        self.emit_outputs_changed();
    }

    fn rebuild_barriers(&mut self, qh: &QueueHandle<Self>) {
        let (Some(comp), Some(ls)) = (self.compositor.clone(), self.layer_shell.clone()) else {
            return;
        };

        // Determine which (output_global, side) pairs need an active barrier surface
        let mut needed: HashSet<EdgeKey> = HashSet::new();
        if !self.edge_locked {
            for seg in &self.segments {
                if let Some(out) = self.outputs.iter().find(|o| o.ready && o.name == seg.local_output)
                {
                    needed.insert(EdgeKey {
                        output_global: out.global_name,
                        side: seg.side,
                    });
                }
            }
        }

        // Destroy barriers that are no longer needed (except one currently holding an active lock!)
        let locked_key = match &self.outgoing {
            OutgoingPhase::Idle => None,
            OutgoingPhase::Pushing { key, .. } | OutgoingPhase::Active { key, .. } => Some(*key),
        };
        let stale: Vec<EdgeKey> = self
            .barriers
            .keys()
            .copied()
            .filter(|k| !needed.contains(k) && Some(*k) != locked_key)
            .collect();
        for k in stale {
            self.clear_drag_state_for_edge(k);
            if let Some(bw) = self.barriers.remove(&k) {
                bw.layer_surf.destroy();
                bw.surface.destroy();
            }
        }

        // Create or update needed barriers
        for key in needed {
            let Some(out) = self
                .outputs
                .iter()
                .find(|o| o.global_name == key.output_global)
                .cloned()
            else {
                continue;
            };
            if !self.barriers.contains_key(&key) {
                let surface = comp.create_surface(qh, ());
                let layer_surf = ls.get_layer_surface(
                    &surface,
                    Some(&out.wl_out),
                    zwlr_layer_shell_v1::Layer::Overlay,
                    "tb520fu-link-edge".into(),
                    qh,
                    (),
                );
                let (anchor, req_w, req_h) = edge_layer_geometry(key.side, 6);
                layer_surf.set_anchor(anchor);
                layer_surf.set_size(req_w, req_h);
                layer_surf.set_exclusive_zone(-1);
                layer_surf.set_keyboard_interactivity(
                    zwlr_layer_surface_v1::KeyboardInteractivity::None,
                );
                surface.commit();
                self.barriers.insert(
                    key,
                    EdgeBarrierWindow {
                        _key: key,
                        output_name: out.name.clone(),
                        surface,
                        layer_surf,
                        width: req_w,
                        height: req_h,
                        configured: false,
                        glow_alpha: 0.0,
                        drop_hover_peer: None,
                        shm_buf: None,
                        last_rendered_visual: None,
                        last_glow_render_at: None,
                    },
                );
            } else if let Some(bw) = self.barriers.get_mut(&key) {
                // Segments changed -> invalidate cached visual only if glow or drop card is visible
                if bw.glow_alpha > 0.01 || bw.drop_hover_peer.is_some() {
                    bw.last_rendered_visual = None;
                }
            }
            self.update_barrier_input_region(key);
            self.render_barrier_surface(key, qh);
        }
    }

    fn update_barrier_input_region(&self, key: EdgeKey) {
        let (Some(comp), Some(bw)) = (&self.compositor, self.barriers.get(&key)) else {
            return;
        };
        if !bw.configured {
            return;
        }
        // Create region covering strictly the 1px outer border along active `SharedEdgeSegment`s!
        let Ok(region) = comp.send_constructor(
            wl_compositor::Request::CreateRegion {},
            Arc::new(DummyObjectData),
        ) else {
            return;
        };
        let region: wl_region::WlRegion = region;

        let is_active_capture = matches!(
            &self.outgoing,
            OutgoingPhase::Active { key: k, .. } if *k == key
        );
        let is_pushing_capture = matches!(
            &self.outgoing,
            OutgoingPhase::Pushing { key: k, .. } if *k == key
        );

        let in_cooldown = self
            .return_cooldown_until
            .get(&key)
            .is_some_and(|until| Instant::now() < *until);
        let allow_local_barriers = !self.edge_locked
            && !in_cooldown
            && self
                .incoming
                .as_ref()
                .is_none_or(|inc| inc.local_takeover_ready);

        if bw.drop_hover_peer.is_some() || is_active_capture || is_pushing_capture {
            region.add(0, 0, bw.width.max(1) as i32, bw.height.max(1) as i32);
        } else if allow_local_barriers {
            for seg in &self.segments {
                if seg.local_output == bw.output_name && seg.side == key.side {
                    let len = (seg.local_end - seg.local_start).max(1);
                    // Only arm the outermost 2px of the 6px visual glow band so the cursor must
                    // actually reach the screen edge before triggering, while still covering fractional
                    // HiDPI rounding (e.g. 170% 3840x2160 -> 2258.82x1270.59) without a gap!
                    let w_i = bw.width.max(1) as i32;
                    let h_i = bw.height.max(1) as i32;
                    let hit_w = 2i32.min(w_i);
                    let hit_h = 2i32.min(h_i);
                    match key.side {
                        EdgeSide::Left => region.add(0, seg.local_start, hit_w, len),
                        EdgeSide::Right => {
                            region.add((w_i - hit_w).max(0), seg.local_start, hit_w, len)
                        }
                        EdgeSide::Top => region.add(seg.local_start, 0, len, hit_h),
                        EdgeSide::Bottom => {
                            region.add(seg.local_start, (h_i - hit_h).max(0), len, hit_h)
                        }
                    }
                }
            }
        }
        bw.surface.set_input_region(Some(&region));
        region.destroy();
        bw.surface.commit();
    }

    fn render_barrier_surface(&mut self, key: EdgeKey, qh: &QueueHandle<Self>) {
        let Some(shm) = self.shm.clone() else { return };
        let segs_for_edge: Vec<SharedEdgeSegment> = self
            .segments
            .iter()
            .filter(|s| {
                self.barriers
                    .get(&key)
                    .is_some_and(|b| b.output_name == s.local_output)
                    && s.side == key.side
            })
            .cloned()
            .collect();

        let Some(bw) = self.barriers.get_mut(&key) else {
            return;
        };
        if !bw.configured || bw.width == 0 || bw.height == 0 {
            return;
        }

        let hover_lbl = bw.drop_hover_peer.as_ref().map(|(_, nm)| nm.clone());
        let glow_step: u8 = if hover_lbl.is_some() {
            255
        } else if self.edge_glow && bw.glow_alpha > 0.01 {
            ((bw.glow_alpha.clamp(0.0, 1.0) * 16.0).round() as u8).max(1)
        } else {
            0
        };
        let visual_sig = (bw.width, bw.height, glow_step, hover_lbl);
        if bw.last_rendered_visual.as_ref() == Some(&visual_sig) {
            return;
        }

        let w = bw.width as usize;
        let h = bw.height as usize;
        let byte_len = w * h * 4;
        let mut pixels = vec![0u8; byte_len]; // Transparent ARGB8888 (little-endian BGRA)

        if let Some((_, ref peer_name)) = bw.drop_hover_peer {
            // Render frosted Liquid-Glass Drop-Zone Shelf Card!
            draw_rounded_box_bgra(&mut pixels, w, h, 0, 0, w, h, 14, [42, 32, 22, 232], [255, 190, 70, 235]);
            let label = format!("📤 松手投递至 {peer_name}");
            draw_text_centered_bgra(
                &mut self.font_sys,
                &mut self.swash_cache,
                &mut pixels,
                w,
                h,
                &label,
                14.5,
                [255, 255, 255, 255],
            );
        } else if self.edge_glow && bw.glow_alpha > 0.01 {
            // Render soft breathing cyan-blue accent glow along active `SharedEdgeSegment`s!
            let alpha_peak = (bw.glow_alpha.clamp(0.0, 1.0) * 235.0) as u8;
            for seg in &segs_for_edge {
                let s0 = (seg.local_start.max(0)) as usize;
                let s1 = (seg.local_end.max(0)) as usize;
                match key.side {
                    EdgeSide::Left => {
                        let band = 6usize.min(w);
                        for y in s0..s1.min(h) {
                            for x in 0..band {
                                let falloff = (1.0 - (x as f32 / (band.max(1) as f32))).max(0.0);
                                let a = ((alpha_peak as f32) * falloff * falloff) as u8;
                                put_premul_bgra(&mut pixels, w, x, y, [255, 186, 56, a]);
                            }
                        }
                    }
                    EdgeSide::Right => {
                        let band = 6usize.min(w);
                        let x_start = w.saturating_sub(band);
                        for y in s0..s1.min(h) {
                            for x in x_start..w {
                                let dist = w.saturating_sub(1 + x);
                                let falloff = (1.0 - (dist as f32 / (band.max(1) as f32))).max(0.0);
                                let a = ((alpha_peak as f32) * falloff * falloff) as u8;
                                put_premul_bgra(&mut pixels, w, x, y, [255, 186, 56, a]);
                            }
                        }
                    }
                    EdgeSide::Top => {
                        let band = 6usize.min(h);
                        for y in 0..band {
                            let falloff = (1.0 - (y as f32 / (band.max(1) as f32))).max(0.0);
                            let a = ((alpha_peak as f32) * falloff * falloff) as u8;
                            for x in s0..s1.min(w) {
                                put_premul_bgra(&mut pixels, w, x, y, [255, 186, 56, a]);
                            }
                        }
                    }
                    EdgeSide::Bottom => {
                        let band = 6usize.min(h);
                        let y_start = h.saturating_sub(band);
                        for y in y_start..h {
                            let dist = h.saturating_sub(1 + y);
                            let falloff = (1.0 - (dist as f32 / (band.max(1) as f32))).max(0.0);
                            let a = ((alpha_peak as f32) * falloff * falloff) as u8;
                            for x in s0..s1.min(w) {
                                put_premul_bgra(&mut pixels, w, x, y, [255, 186, 56, a]);
                            }
                        }
                    }
                }
            }
        }

        attach_shm_pixels(
            &shm,
            &bw.surface,
            &mut bw.shm_buf,
            w as u32,
            h as u32,
            &pixels,
            qh,
        );
        bw.last_rendered_visual = Some(visual_sig);
        bw.last_glow_render_at = Some(Instant::now());
    }

    fn show_osd(&mut self, title: String, progress_pct: Option<u8>, duration_ms: u32, qh: &QueueHandle<Self>) {
        let (Some(comp), Some(ls)) = (self.compositor.clone(), self.layer_shell.clone()) else {
            return;
        };
        let expires_at = Instant::now() + Duration::from_millis(duration_ms.max(400) as u64);
        if self.osd.is_none() {
            let surface = comp.create_surface(qh, ());
            let layer_surf = ls.get_layer_surface(
                &surface,
                None,
                zwlr_layer_shell_v1::Layer::Overlay,
                "tb520fu-osd".into(),
                qh,
                (),
            );
            layer_surf.set_anchor(zwlr_layer_surface_v1::Anchor::Top);
            layer_surf.set_margin(44, 0, 0, 0);
            layer_surf.set_size(360, 56);
            layer_surf.set_exclusive_zone(-1);
            layer_surf.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            // Make OSD 100% click-through!
            if let Ok(empty_reg) = comp.send_constructor(
                wl_compositor::Request::CreateRegion {},
                Arc::new(DummyObjectData),
            ) {
                let empty_reg: wl_region::WlRegion = empty_reg;
                surface.set_input_region(Some(&empty_reg));
                empty_reg.destroy();
            }
            surface.commit();
            self.osd = Some(OsdWindow {
                surface,
                layer_surf,
                width: 360,
                height: 56,
                configured: false,
                title,
                progress_pct,
                expires_at,
                shm_buf: None,
            });
        } else if let Some(ref mut osd) = self.osd {
            osd.title = title;
            osd.progress_pct = progress_pct;
            osd.expires_at = expires_at;
        }
        self.render_osd(qh);
    }

    fn render_osd(&mut self, qh: &QueueHandle<Self>) {
        let (Some(shm), Some(ref mut osd)) = (self.shm.clone(), &mut self.osd) else {
            return;
        };
        if !osd.configured || osd.width == 0 || osd.height == 0 {
            return;
        }
        let w = osd.width as usize;
        let h = osd.height as usize;
        let mut pixels = vec![0u8; w * h * 4];
        draw_rounded_box_bgra(
            &mut pixels,
            w,
            h,
            0,
            0,
            w,
            h,
            18,
            [36, 28, 22, 228],
            [255, 195, 95, 180],
        );

        let text_h = if osd.progress_pct.is_some() {
            h.saturating_sub(14)
        } else {
            h
        };
        draw_text_centered_bgra(
            &mut self.font_sys,
            &mut self.swash_cache,
            &mut pixels,
            w,
            text_h,
            &osd.title,
            14.0,
            [255, 255, 255, 255],
        );

        if let Some(pct) = osd.progress_pct {
            let bar_x = 24usize;
            let bar_w = w.saturating_sub(48);
            let bar_y = h.saturating_sub(14);
            draw_rounded_box_bgra(
                &mut pixels,
                w,
                h,
                bar_x,
                bar_y,
                bar_w,
                6,
                3,
                [85, 75, 65, 180],
                [85, 75, 65, 180],
            );
            let fill_w = ((bar_w as u32 * (pct.min(100) as u32)) / 100) as usize;
            if fill_w > 0 {
                draw_rounded_box_bgra(
                    &mut pixels,
                    w,
                    h,
                    bar_x,
                    bar_y,
                    fill_w,
                    6,
                    3,
                    [255, 185, 56, 255],
                    [255, 185, 56, 255],
                );
            }
        }

        attach_shm_pixels(
            &shm,
            &osd.surface,
            &mut osd.shm_buf,
            w as u32,
            h as u32,
            &pixels,
            qh,
        );
    }

    fn set_barrier_capture_mode(&mut self, key: EdgeKey, exclusive_kbd: bool) {
        if let Some(bw) = self.barriers.get_mut(&key) {
            bw.layer_surf.set_keyboard_interactivity(if exclusive_kbd {
                zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive
            } else {
                zwlr_layer_surface_v1::KeyboardInteractivity::None
            });
            if !exclusive_kbd && bw.drop_hover_peer.is_none() {
                let (anchor, req_w, req_h) = edge_layer_geometry(key.side, 6);
                bw.layer_surf.set_anchor(anchor);
                bw.layer_surf.set_size(req_w, req_h);
            }
        }
        // `update_barrier_input_region` updates `wl_surface.set_input_region` and calls `bw.surface.commit()`.
        self.update_barrier_input_region(key);
    }

    fn preempt_incoming_for_local_takeover(&mut self) {
        if let Some(prev_inc) = self.incoming.take() {
            self.release_all_emulated();
            self.send_udp_input(
                &prev_inc.peer_node_id,
                &InputMsg::Leave {
                    return_x: 0,
                    return_y: 0,
                },
            );
            let _ = self.ev_tx.send(InputEngineEvent::ActiveControlChanged {
                controlling_peer: None,
                controlled_by: None,
            });
        }
    }

    fn try_begin_barrier_grab(
        &mut self,
        bw_key: EdgeKey,
        surface_x: f64,
        surface_y: f64,
        qh: &QueueHandle<Self>,
    ) -> bool {
        if self.edge_locked {
            return false;
        }
        if self
            .incoming
            .as_ref()
            .is_some_and(|inc| !inc.local_takeover_ready)
        {
            return false;
        }
        if !matches!(self.outgoing, OutgoingPhase::Idle) {
            return false;
        }
        if self
            .return_cooldown_until
            .get(&bw_key)
            .is_some_and(|until| Instant::now() < *until)
        {
            return false;
        }
        let Some(bw_out_name) = self
            .barriers
            .get(&bw_key)
            .map(|bw| bw.output_name.clone())
        else {
            return false;
        };
        let offset = if bw_key.side.is_vertical_edge() {
            surface_y
        } else {
            surface_x
        };
        let Some(seg) = self
            .segments
            .iter()
            .find(|s| {
                s.local_output == bw_out_name
                    && s.side == bw_key.side
                    && s.contains_offset(offset.round() as i32)
            })
            .cloned()
        else {
            return false;
        };
        let (Some(ref pc), Some(ref ptr)) = (&self.ptr_constraints, &self.pointer) else {
            return false;
        };
        let ptr_clone = ptr.clone();
        let surface_ref = self.barriers[&bw_key].surface.clone();

        // Promote barrier surface to Exclusive keyboard focus BEFORE `lock_pointer`
        // so KDE KWin 6.8 immediately activates `zwp_locked_pointer_v1`!
        if let Some(bw_mut) = self.barriers.get_mut(&bw_key) {
            bw_mut.layer_surf.set_keyboard_interactivity(
                zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
            );
            bw_mut.surface.commit();
        }
        let locked_ptr = pc.lock_pointer(
            &surface_ref,
            &ptr_clone,
            None,
            zwp_pointer_constraints_v1::Lifetime::Persistent,
            qh,
            (),
        );

        if self.resistance_px <= 1.0 {
            self.preempt_incoming_for_local_takeover();
            ptr_clone.set_cursor(self.last_ptr_serial, None, 0, 0);
            let inhibitor = self.shortcut_inhibit_mgr.as_ref().and_then(|mgr| {
                self.seat
                    .as_ref()
                    .map(|s| mgr.inhibit_shortcuts(&surface_ref, s, qh, ()))
            });
            let (px, py) = seg.map_to_peer_desktop(offset.round() as i32);
            let target_id = seg.peer_node_id.clone();
            let enter_msg = InputMsg::Enter {
                target_x: px,
                target_y: py,
                return_side: seg.peer_side,
            };
            let now_ts = Instant::now();
            self.outgoing = OutgoingPhase::Active {
                key: bw_key,
                peer_node_id: target_id.clone(),
                enter_msg: enter_msg.clone(),
                started_at: now_ts,
                last_enter_retry: now_ts,
                enter_retries_left: 3,
                peer_acked: false,
                last_peer_heartbeat: now_ts,
                unacked_travel_px: 0.0,
                locked_ptr,
                inhibitor,
                last_sent: now_ts,
            };
            self.set_barrier_capture_mode(bw_key, true);
            self.send_udp_input(&target_id, &enter_msg);
            let _ = self.ev_tx.send(InputEngineEvent::ActiveControlChanged {
                controlling_peer: Some(target_id),
                controlled_by: None,
            });
        } else {
            if let Some(bw) = self.barriers.get_mut(&bw_key) {
                bw.glow_alpha = 0.25;
            }
            self.outgoing = OutgoingPhase::Pushing {
                key: bw_key,
                seg,
                hit_offset: offset,
                pushed_px: 0.0,
                started_at: Instant::now(),
                locked_ptr,
            };
            self.set_barrier_capture_mode(bw_key, true);
            self.render_barrier_surface(bw_key, qh);
        }
        true
    }

    fn release_outgoing(&mut self, notify_peer: bool, qh: &QueueHandle<Self>) {
        self.jnr_parity_tx.reset();
        let prev = std::mem::replace(&mut self.outgoing, OutgoingPhase::Idle);
        match prev {
            OutgoingPhase::Idle => {}
            OutgoingPhase::Pushing {
                key, locked_ptr, ..
            } => {
                locked_ptr.destroy();
                if let Some(bw) = self.barriers.get_mut(&key) {
                    bw.glow_alpha = 0.0;
                }
                self.set_barrier_capture_mode(key, false);
                self.render_barrier_surface(key, qh);
            }
            OutgoingPhase::Active {
                key,
                peer_node_id,
                locked_ptr,
                inhibitor,
                ..
            } => {
                if notify_peer {
                    self.send_udp_input(
                        &peer_node_id,
                        &InputMsg::Leave {
                            return_x: 0,
                            return_y: 0,
                        },
                    );
                }
                if let Some(inh) = inhibitor {
                    inh.destroy();
                }
                // Temporarily empty `bw.surface`'s input region for 240ms BEFORE/AS `locked_ptr`
                // is destroyed so KWin & Niri immediately emit `wl_pointer::Leave` on `bw.surface`
                // and `wl_pointer::Enter` on the underlying desktop window, restoring the visible
                // system cursor sprite in 0ms instead of leaving `set_cursor(None)` active!
                self.return_cooldown_until
                    .insert(key, Instant::now() + Duration::from_millis(240));
                locked_ptr.destroy();
                if let Some(bw) = self.barriers.get_mut(&key) {
                    bw.glow_alpha = 0.0;
                }
                self.set_barrier_capture_mode(key, false);
                self.render_barrier_surface(key, qh);
                if notify_peer {
                    self.nudge_local_cursor_inward(key.side);
                }
                let _ = self.ev_tx.send(InputEngineEvent::ActiveControlChanged {
                    controlling_peer: None,
                    controlled_by: self.incoming.as_ref().map(|i| i.peer_node_id.clone()),
                });
            }
        }
        self.rebuild_barriers(qh);
    }

    fn release_single_emulated_key(&mut self, keycode: u32) {
        if !self.emulated_pressed_keys.remove(&keycode) {
            return;
        }
        let now_ms = (crate::mesh::unix_ms() & 0xffff_ffff) as u32;
        if let Some(ref vk) = self.vkbd {
            if self.vkbd_keymap_ready {
                vk.key(now_ms, keycode, 0);
                self.sync_vkbd_modifiers();
            }
        } else if let Some(ref ei) = self.ei_emulator {
            ei.send(EiCmd::Input(InputMsg::Key {
                keycode,
                pressed: false,
            }));
        }
    }

    fn release_all_emulated(&mut self) {
        self.jnr_parity_rx.clear();
        if let Some(ref ei) = self.ei_emulator {
            ei.send(EiCmd::ReleaseAll);
        }
        let now_ms = (crate::mesh::unix_ms() & 0xffff_ffff) as u32;
        if let Some(ref vp) = self.vptr {
            for b in self.emulated_pressed_btns.drain() {
                vp.button(now_ms, b, wl_pointer::ButtonState::Released);
            }
            vp.frame();
        } else {
            self.emulated_pressed_btns.clear();
        }
        if let Some(ref vk) = self.vkbd {
            // always drain the pressed-key set, even when the virtual keyboard
            // keymap is not ready yet (otherwise stale modifiers stay held forever).
            let keymap_ready = self.vkbd_keymap_ready;
            drain_emulated_keys_for_release(&mut self.emulated_pressed_keys, keymap_ready, |k| {
                vk.key(now_ms, k, 0);
            });
            if keymap_ready {
                vk.modifiers(0, 0, 0, 0);
            }
        } else {
            self.emulated_pressed_keys.clear();
        }
    }

    fn sync_vkbd_modifiers(&self) {
        let Some(ref vk) = self.vkbd else { return };
        if !self.vkbd_keymap_ready {
            return;
        }
        let mut mods = 0u32;
        if self.emulated_pressed_keys.contains(&KEY_LEFTSHIFT)
            || self.emulated_pressed_keys.contains(&KEY_RIGHTSHIFT)
        {
            mods |= 1;
        }
        if self.emulated_pressed_keys.contains(&KEY_LEFTCTRL)
            || self.emulated_pressed_keys.contains(&KEY_RIGHTCTRL)
        {
            mods |= 4;
        }
        if self.emulated_pressed_keys.contains(&KEY_LEFTALT)
            || self.emulated_pressed_keys.contains(&KEY_RIGHTALT)
        {
            mods |= 8;
        }
        if self.emulated_pressed_keys.contains(&KEY_LEFTMETA)
            || self.emulated_pressed_keys.contains(&KEY_RIGHTMETA)
        {
            mods |= 64;
        }
        vk.modifiers(mods, 0, 0, 0);
    }

    fn nudge_local_cursor_inward(&self, side: EdgeSide) {
        let (dx, dy) = match side {
            EdgeSide::Left => (10.0, 0.0),
            EdgeSide::Right => (-10.0, 0.0),
            EdgeSide::Top => (0.0, 10.0),
            EdgeSide::Bottom => (0.0, -10.0),
        };
        if let Some(ref vp) = self.vptr {
            let now_ms = (crate::mesh::unix_ms() & 0xffff_ffff) as u32;
            vp.motion(now_ms, dx, dy);
            vp.frame();
        } else if let Some(ref ei) = self.ei_emulator {
            ei.send(EiCmd::Input(InputMsg::MotionRel {
                dx_milli: (dx * 1000.0) as i32,
                dy_milli: (dy * 1000.0) as i32,
            }));
        }
    }

    fn warp_local_cursor(&self, target_x: i32, target_y: i32) {
        if let Some(ref vp) = self.vptr {
            let (ext_w, ext_h) = self.desktop_extent();
            let now_ms = (crate::mesh::unix_ms() & 0xffff_ffff) as u32;
            let cx = target_x.clamp(0, ext_w - 1) as u32;
            let cy = target_y.clamp(0, ext_h - 1) as u32;
            vp.motion_absolute(now_ms, cx, cy, ext_w as u32, ext_h as u32);
            vp.frame();
        } else if let Some(ref ei) = self.ei_emulator {
            ei.send(EiCmd::Input(InputMsg::Enter {
                target_x,
                target_y,
                return_side: EdgeSide::Left,
            }));
        }
    }

    fn trigger_arrival_glow(&mut self, peer_id: &str, arrival_side: EdgeSide, qh: &QueueHandle<Self>) {
        let keys: Vec<EdgeKey> = self
            .segments
            .iter()
            .filter(|s| s.peer_node_id == peer_id && s.side == arrival_side)
            .filter_map(|s| {
                self.outputs
                    .iter()
                    .find(|o| o.name == s.local_output)
                    .map(|o| EdgeKey {
                        output_global: o.global_name,
                        side: s.side,
                    })
            })
            .collect();
        let until = Instant::now() + Duration::from_millis(340);
        for k in keys {
            if let Some(bw) = self.barriers.get_mut(&k) {
                bw.glow_alpha = 0.92;
            }
            self.glow_decay_until.insert(k, until);
            self.render_barrier_surface(k, qh);
        }
    }

    fn handle_network_input(&mut self, src_node_id: String, msg: InputMsg, qh: &QueueHandle<Self>) {
        match msg {
            InputMsg::Leave { return_x, return_y } => {
                // Case A: Controlled peer returned control back to our physical mouse
                let matched_key = match &self.outgoing {
                    OutgoingPhase::Active {
                        key, peer_node_id, ..
                    } if peer_node_id == &src_node_id => Some(*key),
                    _ => None,
                };
                if let Some(rkey) = matched_key {
                    self.return_cooldown_until
                        .insert(rkey, Instant::now() + Duration::from_millis(240));
                    self.release_outgoing(false, qh);
                    if return_x > 0 || return_y > 0 {
                        self.warp_local_cursor(return_x, return_y);
                    } else {
                        self.nudge_local_cursor_inward(rkey.side);
                    }
                }
                // Case B: Remote peer that was controlling US released capture (hotkey / local mouse handover)
                if self
                    .incoming
                    .as_ref()
                    .is_some_and(|i| i.peer_node_id == src_node_id)
                {
                    self.release_all_emulated();
                    self.incoming = None;
                    let keys: Vec<EdgeKey> = self.barriers.keys().copied().collect();
                    for k in keys {
                        self.update_barrier_input_region(k);
                    }
                    let _ = self.ev_tx.send(InputEngineEvent::ActiveControlChanged {
                        controlling_peer: None,
                        controlled_by: None,
                    });
                }
                return;
            }
            InputMsg::Redirect {
                next_node_id,
                target_x,
                target_y,
                arrival_side,
            } => {
                // Seamless 3-screen sweep: middle peer hands our physical capture straight to `next_node_id`!
                if let OutgoingPhase::Active {
                    ref mut peer_node_id,
                    ref mut enter_msg,
                    ref mut started_at,
                    ref mut last_enter_retry,
                    ref mut enter_retries_left,
                    ref mut peer_acked,
                    ref mut last_peer_heartbeat,
                    ref mut unacked_travel_px,
                    ref mut last_sent,
                    ..
                } = self.outgoing
                {
                    if *peer_node_id == src_node_id {
                        let next_enter = InputMsg::Enter {
                            target_x,
                            target_y,
                            return_side: arrival_side,
                        };
                        let now_ts = Instant::now();
                        *peer_node_id = next_node_id.clone();
                        *enter_msg = next_enter.clone();
                        *started_at = now_ts;
                        *last_enter_retry = now_ts;
                        *enter_retries_left = 3;
                        *peer_acked = false;
                        *last_peer_heartbeat = now_ts;
                        *unacked_travel_px = 0.0;
                        *last_sent = now_ts;
                        self.send_udp_input(&next_node_id, &next_enter);
                        let _ = self.ev_tx.send(InputEngineEvent::ActiveControlChanged {
                            controlling_peer: Some(next_node_id),
                            controlled_by: None,
                        });
                    }
                }
                return;
            }
            InputMsg::Enter {
                target_x,
                target_y,
                return_side,
            } => {
                // Immediately ACK `Enter` via wire-compatible `Heartbeat` so sender stops retransmitting!
                self.send_udp_input(&src_node_id, &InputMsg::Heartbeat);
                let now_ts = Instant::now();
                // Idempotent duplicate `Enter` handling during initial 600ms retransmit window:
                if let Some(ref mut inc) = self.incoming {
                    if inc.peer_node_id == src_node_id
                        && now_ts.duration_since(inc.entered_at) < Duration::from_millis(600)
                    {
                        inc.last_pkt = now_ts;
                        inc.last_ack_sent = now_ts;
                        return;
                    }
                }
                // Release any local outgoing capture to avoid dual-lock deadlock
                self.release_outgoing(false, qh);
                self.idle_poker.poke(true);
                let (ext_w, ext_h) = self.desktop_extent();
                let cx = target_x.clamp(0, ext_w - 1);
                let cy = target_y.clamp(0, ext_h - 1);
                // replacing an existing remote-control session must release
                // all emulated keys/buttons and notify the old peer (Leave) first.
                if let Some(prev_inc) = self.incoming.take() {
                    self.release_all_emulated();
                    if prev_inc.peer_node_id != src_node_id {
                        self.send_udp_input(
                            &prev_inc.peer_node_id,
                            &InputMsg::Leave {
                                return_x: 0,
                                return_y: 0,
                            },
                        );
                    }
                }
                let now_ts = Instant::now();
                self.incoming = Some(IncomingControl {
                    peer_node_id: src_node_id.clone(),
                    return_side,
                    cur_x: cx as f64,
                    cur_y: cy as f64,
                    inward_px: 0.0,
                    entered_at: now_ts,
                    armed_return: false,
                    last_pkt: now_ts,
                    last_real_input: now_ts,
                    last_ack_sent: now_ts,
                    local_takeover_ready: false,
                });
                // Disable local outgoing barrier hitboxes while we are controlled remotely
                let keys: Vec<EdgeKey> = self.barriers.keys().copied().collect();
                for k in keys {
                    self.update_barrier_input_region(k);
                }
                self.warp_local_cursor(cx, cy);
                self.trigger_arrival_glow(&src_node_id, return_side, qh);
                let _ = self.ev_tx.send(InputEngineEvent::ActiveControlChanged {
                    controlling_peer: None,
                    controlled_by: Some(src_node_id),
                });
                return;
            }
            InputMsg::Heartbeat => {
                let now_ts = Instant::now();
                if let Some(ref mut inc) = self.incoming {
                    if inc.peer_node_id == src_node_id {
                        inc.last_pkt = now_ts;
                    }
                }
                if let OutgoingPhase::Active {
                    ref peer_node_id,
                    ref mut peer_acked,
                    ref mut last_peer_heartbeat,
                    ref mut unacked_travel_px,
                    ..
                } = self.outgoing
                {
                    if peer_node_id == &src_node_id {
                        *peer_acked = true;
                        *last_peer_heartbeat = now_ts;
                        *unacked_travel_px = 0.0;
                    }
                }
                return;
            }
            InputMsg::StylusFrame(frame) => {
                // PC Wacom digitizer / pen-display mode: `StylusFrame` is valid independently of
                // mouse capture sessions (a user can write with the pen without holding the
                // cursor-edge link). The uinput device is created only when the first remote
                // stylus frame actually arrives.
                let direct = std::env::var("TB520FU_LINK_STYLUS_DIRECT")
                    .ok()
                    .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
                let em = self
                    .stylus_uinput
                    .get_or_insert_with(|| spawn_stylus_uinput_emitter(direct));
                let _ = em.send(frame);
                return;
            }
            _ => {}
        }

        // All remaining events (`MotionRel`, `Button`, `Scroll`, `Key`, `Swipe`) require active `incoming` session:
        let is_active_peer = self
            .incoming
            .as_ref()
            .is_some_and(|i| i.peer_node_id == src_node_id);
        if !is_active_peer {
            // Self-healing NACK: if a peer sends orphan `MotionRel`/`Button`/`Key` while we have
            // NO active `incoming` session for it (e.g. after a dropped `Enter` burst, timeout, or
            // daemon restart), reply with `Leave { 0, 0 }` so the sender unlocks its cursor in <5ms!
            if matches!(
                msg,
                InputMsg::MotionRel { .. } | InputMsg::Button { .. } | InputMsg::Key { .. }
            ) {
                let now_ts = Instant::now();
                let send_nack = self
                    .last_orphan_nack
                    .get(&src_node_id)
                    .is_none_or(|t| now_ts.duration_since(*t) >= Duration::from_millis(220));
                if send_nack {
                    self.last_orphan_nack.insert(src_node_id.clone(), now_ts);
                    self.send_udp_input(
                        &src_node_id,
                        &InputMsg::Leave {
                            return_x: 0,
                            return_y: 0,
                        },
                    );
                }
            }
            return;
        }
        self.idle_poker.poke(false);
        let mut disable_takeover_barriers = false;
        if let Some(ref mut inc) = self.incoming {
            let now_ts = Instant::now();
            inc.last_pkt = now_ts;
            inc.last_real_input = now_ts;
            if inc.local_takeover_ready {
                inc.local_takeover_ready = false;
                disable_takeover_barriers = true;
            }
        }
        if disable_takeover_barriers {
            if matches!(self.outgoing, OutgoingPhase::Pushing { .. }) {
                self.release_outgoing(false, qh);
            }
            let keys: Vec<EdgeKey> = self.barriers.keys().copied().collect();
            for k in keys {
                self.update_barrier_input_region(k);
            }
        }

        let now_ms = (crate::mesh::unix_ms() & 0xffff_ffff) as u32;
        match msg {
            InputMsg::MotionRel { dx_milli, dy_milli } => {
                let dx = (dx_milli as f64) / 1000.0;
                let dy = (dy_milli as f64) / 1000.0;

                // Check virtual desktop boundary crossing for return / 3-screen chaining!
                let mut crossing_hit: Option<(SharedEdgeSegment, i32, i32)> = None;
                let (ext_w, ext_h) = self.desktop_extent();
                if let Some(ref mut inc) = self.incoming {
                    let raw_nx = inc.cur_x + dx;
                    let raw_ny = inc.cur_y + dy;

                    let inward_step = match inc.return_side {
                        EdgeSide::Left => dx.max(0.0),
                        EdgeSide::Right => (-dx).max(0.0),
                        EdgeSide::Top => dy.max(0.0),
                        EdgeSide::Bottom => (-dy).max(0.0),
                    };
                    inc.inward_px += inward_step;

                    // Arm return once user moves >= 10px inward (after 120ms) or after 650ms dwell
                    if (inc.inward_px >= 10.0 && inc.entered_at.elapsed() >= Duration::from_millis(120))
                        || inc.entered_at.elapsed() >= Duration::from_millis(650)
                    {
                        inc.armed_return = true;
                    }

                    // KVM 1:1 Drag Lock: never cross screen edge while any mouse button is held down!
                    if inc.armed_return && !self.edge_locked && self.emulated_pressed_btns.is_empty() {
                        for out in self.outputs.iter().filter(|o| o.ready) {
                            let ox0 = out.x as f64;
                            let oy0 = out.y as f64;
                            let ox1 = (out.x + out.w) as f64;
                            let oy1 = (out.y + out.h) as f64;
                            for seg in &self.segments {
                                if seg.local_output != out.name {
                                    continue;
                                }
                                match seg.side {
                                    EdgeSide::Left
                                        if dx < -0.1
                                            && raw_nx <= ox0 + 1.0
                                            && seg.contains_offset((raw_ny - oy0) as i32) =>
                                    {
                                        let (px, py) =
                                            seg.map_to_peer_desktop((raw_ny - oy0) as i32);
                                        crossing_hit = Some((seg.clone(), px, py));
                                        break;
                                    }
                                    EdgeSide::Right
                                        if dx > 0.1
                                            && raw_nx >= ox1 - 1.5
                                            && seg.contains_offset((raw_ny - oy0) as i32) =>
                                    {
                                        let (px, py) =
                                            seg.map_to_peer_desktop((raw_ny - oy0) as i32);
                                        crossing_hit = Some((seg.clone(), px, py));
                                        break;
                                    }
                                    EdgeSide::Top
                                        if dy < -0.1
                                            && raw_ny <= oy0 + 1.0
                                            && seg.contains_offset((raw_nx - ox0) as i32) =>
                                    {
                                        let (px, py) =
                                            seg.map_to_peer_desktop((raw_nx - ox0) as i32);
                                        crossing_hit = Some((seg.clone(), px, py));
                                        break;
                                    }
                                    EdgeSide::Bottom
                                        if dy > 0.1
                                            && raw_ny >= oy1 - 1.5
                                            && seg.contains_offset((raw_nx - ox0) as i32) =>
                                    {
                                        let (px, py) =
                                            seg.map_to_peer_desktop((raw_nx - ox0) as i32);
                                        crossing_hit = Some((seg.clone(), px, py));
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                            if crossing_hit.is_some() {
                                break;
                            }
                        }
                    }

                    inc.cur_x = raw_nx.clamp(0.0, (ext_w - 1) as f64);
                    inc.cur_y = raw_ny.clamp(0.0, (ext_h - 1) as f64);
                }

                if let Some((seg, peer_x, peer_y)) = crossing_hit {
                    self.release_all_emulated();
                    self.incoming = None;
                    let keys: Vec<EdgeKey> = self.barriers.keys().copied().collect();
                    for k in keys {
                        self.update_barrier_input_region(k);
                    }
                    if seg.peer_node_id == src_node_id {
                        self.send_udp_input(
                            &src_node_id,
                            &InputMsg::Leave {
                                return_x: peer_x,
                                return_y: peer_y,
                            },
                        );
                    } else {
                        self.send_udp_input(
                            &src_node_id,
                            &InputMsg::Redirect {
                                next_node_id: seg.peer_node_id,
                                target_x: peer_x,
                                target_y: peer_y,
                                arrival_side: seg.peer_side,
                            },
                        );
                    }
                    let _ = self.ev_tx.send(InputEngineEvent::ActiveControlChanged {
                        controlling_peer: None,
                        controlled_by: None,
                    });
                    return;
                }

                if let Some(ref vp) = self.vptr {
                    vp.motion(now_ms, dx, dy);
                    vp.frame();
                } else if let Some(ref ei) = self.ei_emulator {
                    ei.send(EiCmd::Input(InputMsg::MotionRel { dx_milli, dy_milli }));
                }
            }
            InputMsg::Button { button, pressed } => {
                // Always track held buttons across both `vptr` (Niri) and `ei_emulator` (KDE)
                // so KVM 1:1 drag lock holds seamlessly during cross-screen drags.
                if pressed {
                    self.emulated_pressed_btns.insert(button);
                } else {
                    self.emulated_pressed_btns.remove(&button);
                }
                if let Some(ref vp) = self.vptr {
                    let st = if pressed {
                        wl_pointer::ButtonState::Pressed
                    } else {
                        wl_pointer::ButtonState::Released
                    };
                    vp.button(now_ms, button, st);
                    vp.frame();
                } else if let Some(ref ei) = self.ei_emulator {
                    ei.send(EiCmd::Input(InputMsg::Button { button, pressed }));
                }
            }
            InputMsg::Scroll {
                horiz,
                value_milli,
                discrete120,
                is_finger,
                stop,
            } => {
                if let Some(ref vp) = self.vptr {
                    let axis = if horiz {
                        wl_pointer::Axis::HorizontalScroll
                    } else {
                        wl_pointer::Axis::VerticalScroll
                    };
                    let src = if is_finger {
                        wl_pointer::AxisSource::Finger
                    } else {
                        wl_pointer::AxisSource::Wheel
                    };
                    vp.axis_source(src);
                    if stop {
                        vp.axis_stop(now_ms, axis);
                    } else {
                        let val = (value_milli as f64) / 1000.0;
                        if discrete120 != 0 {
                            let steps = (discrete120 / 120).clamp(-16, 16);
                            if steps != 0 {
                                vp.axis_discrete(now_ms, axis, val, steps);
                            } else {
                                vp.axis(now_ms, axis, val);
                            }
                        } else {
                            vp.axis(now_ms, axis, val);
                        }
                    }
                    vp.frame();
                } else if let Some(ref ei) = self.ei_emulator {
                    ei.send(EiCmd::Input(InputMsg::Scroll {
                        horiz,
                        value_milli,
                        discrete120,
                        is_finger,
                        stop,
                    }));
                }
            }
            InputMsg::Key { keycode, pressed } => {
                let mono_ms = crate::mesh::monotonic_ns() / 1_000_000;
                // On Niri: intercept `Super+<Key>` compositor shortcuts via `$NIRI_SOCKET`!
                if self.vptr.is_some() {
                    let super_held = self.emulated_pressed_keys.contains(&KEY_LEFTMETA)
                        || self.emulated_pressed_keys.contains(&KEY_RIGHTMETA);
                    let shift_held = self.emulated_pressed_keys.contains(&KEY_LEFTSHIFT)
                        || self.emulated_pressed_keys.contains(&KEY_RIGHTSHIFT);
                    if pressed && super_held && try_dispatch_niri_mod_shortcut(keycode, shift_held)
                    {
                        return;
                    }
                }

                self.jnr_parity_rx.on_key_event(keycode, pressed, mono_ms);
                if let Some(ref vk) = self.vkbd {
                    if self.vkbd_keymap_ready {
                        if pressed {
                            self.emulated_pressed_keys.insert(keycode);
                        } else {
                            self.emulated_pressed_keys.remove(&keycode);
                        }
                        vk.key(now_ms, keycode, u32::from(pressed));
                        self.sync_vkbd_modifiers();
                    }
                } else if let Some(ref ei) = self.ei_emulator {
                    if pressed {
                        self.emulated_pressed_keys.insert(keycode);
                    } else {
                        self.emulated_pressed_keys.remove(&keycode);
                    }
                    ei.send(EiCmd::Input(InputMsg::Key { keycode, pressed }));
                }
            }
            InputMsg::KeyParityHold { parity, keycodes } => {
                let mono_ms = crate::mesh::monotonic_ns() / 1_000_000;
                for k in self.jnr_parity_rx.on_parity_hold(parity, &keycodes, mono_ms) {
                    self.release_single_emulated_key(k);
                }
            }
            InputMsg::Swipe {
                fingers,
                phase,
                dx_milli,
                dy_milli,
            } => {
                self.niri_swipe.on_swipe(fingers, phase, dx_milli, dy_milli);
            }
            _ => {}
        }
    }

    fn jump_to_adjacent_direction(&mut self, dir: EdgeSide, qh: &QueueHandle<Self>) {
        if self.edge_locked {
            return;
        }
        let Some(seg) = self.segments.iter().find(|s| s.side == dir).cloned() else {
            return;
        };
        let Some(out) = self
            .outputs
            .iter()
            .find(|o| o.ready && o.name == seg.local_output)
        else {
            return;
        };
        let key = EdgeKey {
            output_global: out.global_name,
            side: dir,
        };
        self.preempt_incoming_for_local_takeover();
        self.release_outgoing(true, qh);
        let (Some(ref pc), Some(ref ptr), Some(bw)) =
            (&self.ptr_constraints, &self.pointer, self.barriers.get(&key))
        else {
            return;
        };
        let surface_ref = bw.surface.clone();
        // Commit Exclusive keyboard focus BEFORE `lock_pointer` so KDE KWin immediately locks!
        if let Some(bw_mut) = self.barriers.get_mut(&key) {
            bw_mut.layer_surf.set_keyboard_interactivity(
                zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
            );
            bw_mut.surface.commit();
        }
        let locked_ptr = pc.lock_pointer(
            &surface_ref,
            ptr,
            None,
            zwp_pointer_constraints_v1::Lifetime::Persistent,
            qh,
            (),
        );
        let inhibitor = self.shortcut_inhibit_mgr.as_ref().and_then(|mgr| {
            self.seat
                .as_ref()
                .map(|seat| mgr.inhibit_shortcuts(&surface_ref, seat, qh, ()))
        });
        let mid = (seg.local_start + seg.local_end) / 2;
        let (px, py) = seg.map_to_peer_desktop(mid);
        let target_id = seg.peer_node_id.clone();
        let enter_msg = InputMsg::Enter {
            target_x: px,
            target_y: py,
            return_side: seg.peer_side,
        };
        let now_ts = Instant::now();
        self.outgoing = OutgoingPhase::Active {
            key,
            peer_node_id: target_id.clone(),
            enter_msg: enter_msg.clone(),
            started_at: now_ts,
            last_enter_retry: now_ts,
            enter_retries_left: 3,
            peer_acked: false,
            last_peer_heartbeat: now_ts,
            unacked_travel_px: 0.0,
            locked_ptr,
            inhibitor,
            last_sent: now_ts,
        };
        self.set_barrier_capture_mode(key, true);
        self.send_udp_input(&target_id, &enter_msg);
        let _ = self.ev_tx.send(InputEngineEvent::ActiveControlChanged {
            controlling_peer: Some(target_id),
            controlled_by: None,
        });
    }
}

fn edge_layer_geometry(side: EdgeSide, thickness: u32) -> (zwlr_layer_surface_v1::Anchor, u32, u32) {
    use zwlr_layer_surface_v1::Anchor;
    match side {
        EdgeSide::Left => (Anchor::Left | Anchor::Top | Anchor::Bottom, thickness, 0),
        EdgeSide::Right => (Anchor::Right | Anchor::Top | Anchor::Bottom, thickness, 0),
        EdgeSide::Top => (Anchor::Top | Anchor::Left | Anchor::Right, 0, thickness),
        EdgeSide::Bottom => (Anchor::Bottom | Anchor::Left | Anchor::Right, 0, thickness),
    }
}

fn create_memfd_with_bytes(bytes: &[u8]) -> std::io::Result<OwnedFd> {
    let cname = CString::new("tb520fu-link-shm").unwrap();
    let fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    file.set_len(bytes.len() as u64)?;
    file.write_all(bytes)?;
    Ok(file.into())
}

fn attach_shm_pixels(
    shm: &wl_shm::WlShm,
    surface: &wl_surface::WlSurface,
    slot: &mut Option<(OwnedFd, wl_shm_pool::WlShmPool, wl_buffer::WlBuffer, usize)>,
    w: u32,
    h: u32,
    pixels: &[u8],
    qh: &QueueHandle<WlInputState>,
) {
    if let Some((_, old_pool, old_buf, _)) = slot.take() {
        old_buf.destroy();
        old_pool.destroy();
    }
    let Ok(fd) = create_memfd_with_bytes(pixels) else {
        return;
    };
    let pool = shm.create_pool(fd.as_fd(), pixels.len() as i32, qh, ());
    let buf = pool.create_buffer(
        0,
        w as i32,
        h as i32,
        (w * 4) as i32,
        wl_shm::Format::Argb8888,
        qh,
        (),
    );
    surface.attach(Some(&buf), 0, 0);
    surface.damage_buffer(0, 0, w as i32, h as i32);
    surface.commit();
    *slot = Some((fd, pool, buf, pixels.len()));
}

fn put_premul_bgra(pixels: &mut [u8], stride_w: usize, x: usize, y: usize, bgra: [u8; 4]) {
    let idx = (y * stride_w + x) * 4;
    if idx + 4 > pixels.len() {
        return;
    }
    let a = bgra[3] as u32;
    if a == 0 {
        return;
    }
    let inv = 255 - a;
    let pb = ((bgra[0] as u32 * a) / 255) as u8;
    let pg = ((bgra[1] as u32 * a) / 255) as u8;
    let pr = ((bgra[2] as u32 * a) / 255) as u8;
    pixels[idx] = pb.saturating_add(((pixels[idx] as u32 * inv) / 255) as u8);
    pixels[idx + 1] = pg.saturating_add(((pixels[idx + 1] as u32 * inv) / 255) as u8);
    pixels[idx + 2] = pr.saturating_add(((pixels[idx + 2] as u32 * inv) / 255) as u8);
    pixels[idx + 3] = (a + ((pixels[idx + 3] as u32 * inv) / 255)).min(255) as u8;
}

#[allow(clippy::too_many_arguments)]
fn draw_rounded_box_bgra(
    pixels: &mut [u8],
    stride_w: usize,
    total_h: usize,
    rx: usize,
    ry: usize,
    rw: usize,
    rh: usize,
    radius: usize,
    fill_bgra: [u8; 4],
    border_bgra: [u8; 4],
) {
    let r = radius.min(rw / 2).min(rh / 2) as f32;
    for dy in 0..rh {
        let py = ry + dy;
        if py >= total_h {
            break;
        }
        for dx in 0..rw {
            let px = rx + dx;
            if px >= stride_w {
                break;
            }
            let fx = dx as f32 + 0.5;
            let fy = dy as f32 + 0.5;
            let cx = fx.clamp(r, (rw as f32 - r).max(r));
            let cy = fy.clamp(r, (rh as f32 - r).max(r));
            let dist = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
            if dist <= r {
                if dist >= r - 1.4 {
                    put_premul_bgra(pixels, stride_w, px, py, border_bgra);
                } else {
                    put_premul_bgra(pixels, stride_w, px, py, fill_bgra);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text_centered_bgra(
    font_sys: &mut FontSystem,
    swash_cache: &mut SwashCache,
    pixels: &mut [u8],
    w: usize,
    h: usize,
    text: &str,
    font_px: f32,
    color_bgra: [u8; 4],
) {
    let mut buf = TextBuffer::new(font_sys, Metrics::new(font_px, font_px * 1.25));
    buf.set_size(font_sys, Some(w as f32), Some(h as f32));
    buf.set_text(
        font_sys,
        text,
        Attrs::new().family(Family::SansSerif),
        Shaping::Advanced,
    );
    buf.shape_until_scroll(font_sys, false);

    for run in buf.layout_runs() {
        let x_shift = ((w as f32 - run.line_w) * 0.5).max(8.0);
        let y_shift = ((h as f32 - font_px * 1.2) * 0.5).max(2.0) + run.line_y;
        for glyph in run.glyphs.iter() {
            let phys = glyph.physical((x_shift, y_shift), 1.0);
            if let Some(img) = swash_cache.get_image(font_sys, phys.cache_key) {
                let gx0 = phys.x + img.placement.left;
                let gy0 = phys.y - img.placement.top;
                let gw = img.placement.width as i32;
                let gh = img.placement.height as i32;
                for iy in 0..gh {
                    let py = gy0 + iy;
                    if py < 0 || py >= h as i32 {
                        continue;
                    }
                    for ix in 0..gw {
                        let px = gx0 + ix;
                        if px < 0 || px >= w as i32 {
                            continue;
                        }
                        let cov = img.data[(iy * gw + ix) as usize];
                        if cov > 0 {
                            let a = ((color_bgra[3] as u32 * cov as u32) / 255) as u8;
                            put_premul_bgra(
                                pixels,
                                w,
                                px as usize,
                                py as usize,
                                [color_bgra[0], color_bgra[1], color_bgra[2], a],
                            );
                        }
                    }
                }
            }
        }
    }
}

struct DummyObjectData;
impl wayland_client::backend::ObjectData for DummyObjectData {
    fn event(
        self: Arc<Self>,
        _backend: &wayland_client::backend::Backend,
        _msg: wayland_client::backend::protocol::Message<wayland_client::backend::ObjectId, OwnedFd>,
    ) -> Option<Arc<dyn wayland_client::backend::ObjectData>> {
        None
    }
    fn destroyed(&self, _object_id: wayland_client::backend::ObjectId) {}
}

fn run_wayland_input_loop(
    mesh: Arc<MeshRuntime>,
    rx: &mpsc::Receiver<InputCmd>,
    wake_fd: i32,
    ev_tx: &tokio::sync::mpsc::UnboundedSender<InputEngineEvent>,
    rt_tokio: &tokio::runtime::Handle,
) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("Wayland connect: {e}"))?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let mut state = WlInputState::new(mesh, rt_tokio.clone(), ev_tx.clone());

    let _reg = conn.display().get_registry(&qh, ());
    queue
        .roundtrip(&mut state)
        .map_err(|e| format!("Wayland roundtrip 1: {e}"))?;
    state.ensure_emulators(&qh);
    queue
        .roundtrip(&mut state)
        .map_err(|e| format!("Wayland roundtrip 2: {e}"))?;
    state.emit_outputs_changed();

    let wl_fd = conn.as_fd().as_raw_fd();

    loop {
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                InputCmd::UpdateTopology {
                    segments,
                    peer_names,
                } => {
                    let segs_changed = state.segments != segments;
                    let names_changed = state.peer_names != peer_names;
                    state.segments = segments;
                    state.peer_names = peer_names;
                    if segs_changed || state.barriers.is_empty() {
                        state.rebuild_barriers(&qh);
                    } else if names_changed && state.active_drag_edge.is_some() {
                        state.rebuild_barriers(&qh);
                    }
                }
                InputCmd::UpdatePrefs {
                    edge_locked,
                    resistance_px,
                    pointer_speed,
                    edge_glow,
                    drop_shelf_enabled,
                    niri_gesture_bridge,
                    output_filter,
                } => {
                    let filter_changed = state.output_filter != output_filter;
                    state.edge_locked = edge_locked;
                    state.resistance_px = resistance_px.clamp(0.0, 64.0);
                    state.pointer_speed = pointer_speed.clamp(0.25, 3.0);
                    state.edge_glow = edge_glow;
                    state.drop_shelf_enabled = drop_shelf_enabled;
                    state.niri_gesture_bridge = niri_gesture_bridge;
                    state.output_filter = output_filter;
                    if !drop_shelf_enabled {
                        if let Some((bw_key, _)) = state.active_drag_edge.take() {
                            collapse_drop_shelf(&mut state, bw_key, &qh);
                        }
                        state.destroy_active_drag_offer();
                    }
                    if edge_locked {
                        state.release_outgoing(true, &qh);
                    }
                    if filter_changed {
                        state.emit_outputs_changed();
                    }
                    state.rebuild_barriers(&qh);
                }
                InputCmd::NetworkInput { src_node_id, msg } => {
                    state.handle_network_input(src_node_id, msg, &qh);
                }
                InputCmd::ForceRelease { peer_id } => {
                    let drop_out = match (&state.outgoing, &peer_id) {
                        (OutgoingPhase::Pushing { .. }, None) => true,
                        (OutgoingPhase::Active { peer_node_id, .. }, Some(pid)) => {
                            peer_node_id == pid
                        }
                        (OutgoingPhase::Active { .. }, None) => true,
                        _ => false,
                    };
                    if drop_out {
                        state.release_outgoing(true, &qh);
                    }
                    let drop_in = match (&state.incoming, &peer_id) {
                        (Some(inc), Some(pid)) => &inc.peer_node_id == pid,
                        (Some(_), None) => true,
                        _ => false,
                    };
                    if drop_in {
                        if peer_id.is_none() {
                            if let Some(ref inc) = state.incoming {
                                let p = inc.peer_node_id.clone();
                                state.send_udp_input(
                                    &p,
                                    &InputMsg::Leave {
                                        return_x: 0,
                                        return_y: 0,
                                    },
                                );
                            }
                        }
                        state.release_all_emulated();
                        state.incoming = None;
                        let keys: Vec<EdgeKey> = state.barriers.keys().copied().collect();
                        for k in keys {
                            state.update_barrier_input_region(k);
                        }
                        let _ = state.ev_tx.send(InputEngineEvent::ActiveControlChanged {
                            controlling_peer: None,
                            controlled_by: None,
                        });
                    }
                }
                InputCmd::ShowOsd {
                    title,
                    progress_pct,
                    duration_ms,
                } => {
                    state.show_osd(title, progress_pct, duration_ms, &qh);
                }
                InputCmd::ExtDisplayInput(msg) => {
                    state.idle_poker.poke(false);
                    match msg {
                        InputMsg::StylusFrame(frame) => {
                            let em = state
                                .stylus_uinput
                                .get_or_insert_with(|| spawn_stylus_uinput_emitter(true));
                            let _ = em.send(frame);
                        }
                        other => {
                            if let Some(ref ei) = state.ei_emulator {
                                ei.send(EiCmd::Input(other));
                            }
                        }
                    }
                }
                InputCmd::ExtDisplayRelease => {
                    if let Some(ref ei) = state.ei_emulator {
                        ei.send(EiCmd::ReleaseAll);
                    }
                }
            }
        }

        // Periodic maintenance: push-through timeout, heartbeat keepalive, two-mouse takeover arming, incoming deadman release
        let now = Instant::now();
        let push_expired = matches!(
            &state.outgoing,
            OutgoingPhase::Pushing { started_at, .. } if now.duration_since(*started_at) > Duration::from_millis(360)
        );
        if push_expired {
            state.release_outgoing(false, &qh);
        }
        let mut retry_enter: Option<(String, InputMsg)> = None;
        let mut dead_outgoing_side: Option<EdgeSide> = None;
        let heartbeat_peer = match &mut state.outgoing {
            OutgoingPhase::Active {
                key,
                peer_node_id,
                enter_msg,
                started_at,
                last_enter_retry,
                enter_retries_left,
                peer_acked,
                last_peer_heartbeat,
                unacked_travel_px,
                last_sent,
                ..
            } => {
                if !*peer_acked {
                    if *enter_retries_left > 0
                        && now.duration_since(*last_enter_retry) >= Duration::from_millis(75)
                    {
                        *enter_retries_left -= 1;
                        *last_enter_retry = now;
                        retry_enter = Some((peer_node_id.clone(), enter_msg.clone()));
                    } else if now.duration_since(*started_at) > Duration::from_millis(950)
                        || (now.duration_since(*started_at) > Duration::from_millis(350)
                            && *unacked_travel_px > 1200.0)
                    {
                        dead_outgoing_side = Some(key.side);
                    }
                } else if now.duration_since(*last_peer_heartbeat) > Duration::from_millis(2600) {
                    dead_outgoing_side = Some(key.side);
                }

                if dead_outgoing_side.is_none()
                    && now.duration_since(*last_sent) >= Duration::from_millis(500)
                {
                    *last_sent = now;
                    Some(peer_node_id.clone())
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some((pid, emsg)) = retry_enter {
            state.send_udp_input(&pid, &emsg);
        }
        if let Some(side) = dead_outgoing_side {
            state.release_outgoing(false, &qh);
            state.nudge_local_cursor_inward(side);
        } else {
            if let Some(pid) = heartbeat_peer {
                state.send_udp_input(&pid, &InputMsg::Heartbeat);
            }
            if let OutgoingPhase::Active {
                ref peer_node_id, ..
            } = state.outgoing
            {
                if !state.local_pressed_keys.is_empty() {
                    let mono_ms = crate::mesh::monotonic_ns() / 1_000_000;
                    let held: Vec<u32> = state.local_pressed_keys.iter().copied().collect();
                    if let Some(pmsg) = state.jnr_parity_tx.poll_emit(mono_ms, &held) {
                        let dst = peer_node_id.clone();
                        state.send_udp_input(&dst, &pmsg);
                    }
                } else {
                    state.jnr_parity_tx.reset();
                }
            }
        }

        // JNR Interlocking Relay Watchdog: deterministically release any emulated key missing parity flips > 32ms
        if !state.emulated_pressed_keys.is_empty() {
            let mono_ms = crate::mesh::monotonic_ns() / 1_000_000;
            for k in state.jnr_parity_rx.expire_stale_keys(mono_ms) {
                state.release_single_emulated_key(k);
            }
        }

        // Send periodic reverse `Heartbeat` liveness ACK back to controlling peer while `incoming` is active:
        let incoming_ack_peer = state.incoming.as_mut().and_then(|inc| {
            if now.duration_since(inc.last_ack_sent) >= Duration::from_millis(500) {
                inc.last_ack_sent = now;
                Some(inc.peer_node_id.clone())
            } else {
                None
            }
        });
        if let Some(pid) = incoming_ack_peer {
            state.send_udp_input(&pid, &InputMsg::Heartbeat);
        }

        // Re-arm barrier input regions whose 240ms post-release cursor-restoration cooldown expired:
        let expired_cooldowns: Vec<EdgeKey> = state
            .return_cooldown_until
            .iter()
            .filter(|(_, t)| now >= **t)
            .map(|(k, _)| *k)
            .collect();
        for k in expired_cooldowns {
            state.return_cooldown_until.remove(&k);
            state.update_barrier_input_region(k);
        }

        // Two-mouse seamless handover: if remote controlling peer hasn't moved/clicked for 420ms,
        // re-enable our local edge barriers so grabbing THIS machine's own physical mouse can cross out cleanly!
        let mut arm_local_takeover = false;
        if let Some(ref mut inc) = state.incoming {
            if !inc.local_takeover_ready
                && now.duration_since(inc.last_real_input) >= Duration::from_millis(420)
            {
                inc.local_takeover_ready = true;
                arm_local_takeover = true;
            }
        }
        if arm_local_takeover {
            let keys: Vec<EdgeKey> = state.barriers.keys().copied().collect();
            for k in keys {
                state.update_barrier_input_region(k);
            }
        }
        if state
            .incoming
            .as_ref()
            .is_some_and(|i| now.duration_since(i.last_pkt) > Duration::from_millis(2500))
        {
            state.release_all_emulated();
            state.incoming = None;
            let keys: Vec<EdgeKey> = state.barriers.keys().copied().collect();
            for k in keys {
                state.update_barrier_input_region(k);
            }
            let _ = state.ev_tx.send(InputEngineEvent::ActiveControlChanged {
                controlling_peer: None,
                controlled_by: None,
            });
        }

        let expired_glows: Vec<EdgeKey> = state
            .glow_decay_until
            .iter()
            .filter(|(_, t)| now >= **t)
            .map(|(k, _)| *k)
            .collect();
        for k in expired_glows {
            state.glow_decay_until.remove(&k);
            if let Some(bw) = state.barriers.get_mut(&k) {
                bw.glow_alpha = 0.0;
            }
            state.render_barrier_surface(k, &qh);
        }

        if state.osd.as_ref().is_some_and(|o| now >= o.expires_at) {
            if let Some(osd) = state.osd.take() {
                osd.layer_surf.destroy();
                osd.surface.destroy();
            }
        }

        let _ = conn.flush();
        queue
            .dispatch_pending(&mut state)
            .map_err(|e| format!("dispatch_pending: {e}"))?;

        if let Some(guard) = queue.prepare_read() {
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
            let has_held_keys = (matches!(state.outgoing, OutgoingPhase::Active { .. })
                && !state.local_pressed_keys.is_empty())
                || !state.emulated_pressed_keys.is_empty();
            let poll_ms = if has_held_keys { 8 } else { 40 };
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, poll_ms) };
            if rc > 0 && (pfds[0].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) != 0 {
                let _ = guard.read();
            } else {
                drop(guard);
            }
            if rc > 0 && (pfds[1].revents & libc::POLLIN) != 0 {
                let mut sink = 0u64;
                unsafe {
                    let _ = libc::read(wake_fd, &mut sink as *mut u64 as *mut libc::c_void, 8);
                }
            }
        }
        queue
            .dispatch_pending(&mut state)
            .map_err(|e| format!("dispatch_pending post-read: {e}"))?;
    }
}

// ===== Wayland Protocol Dispatches =====

impl Dispatch<wl_registry::WlRegistry, ()> for WlInputState {
    fn event(
        state: &mut Self,
        reg: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(reg.bind(name, version.min(6), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "wl_seat" => {
                    if state.seat.is_none() {
                        let seat: wl_seat::WlSeat = reg.bind(name, version.min(8), qh, ());
                        if let Some(ref ddm) = state.data_dev_mgr {
                            state.data_dev = Some(ddm.get_data_device(&seat, qh, ()));
                        }
                        state.seat = Some(seat);
                    }
                }
                "wl_data_device_manager" => {
                    let ddm: wl_data_device_manager::WlDataDeviceManager =
                        reg.bind(name, version.min(3), qh, ());
                    if let Some(ref seat) = state.seat {
                        state.data_dev = Some(ddm.get_data_device(seat, qh, ()));
                    }
                    state.data_dev_mgr = Some(ddm);
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(reg.bind(name, version.min(4), qh, ()));
                }
                "zxdg_output_manager_v1" => {
                    let mgr: zxdg_output_manager_v1::ZxdgOutputManagerV1 =
                        reg.bind(name, version.min(3), qh, ());
                    for out in &mut state.outputs {
                        if out.xdg_out.is_none() {
                            out.xdg_out = Some(mgr.get_xdg_output(&out.wl_out, qh, out.global_name));
                        }
                    }
                    state.xdg_out_mgr = Some(mgr);
                }
                "zwp_pointer_constraints_v1" => {
                    state.ptr_constraints = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "zwp_relative_pointer_manager_v1" => {
                    let mgr: zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1 =
                        reg.bind(name, version.min(1), qh, ());
                    if let Some(ref ptr) = state.pointer {
                        if state.rel_pointer.is_none() {
                            state.rel_pointer = Some(mgr.get_relative_pointer(ptr, qh, ()));
                        }
                    }
                    state.rel_ptr_mgr = Some(mgr);
                }
                "zwp_keyboard_shortcuts_inhibit_manager_v1" => {
                    state.shortcut_inhibit_mgr = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "zwp_pointer_gestures_v1" => {
                    let mgr: zwp_pointer_gestures_v1::ZwpPointerGesturesV1 =
                        reg.bind(name, version.min(3), qh, ());
                    if let Some(ref ptr) = state.pointer {
                        if state.swipe_gesture.is_none() {
                            state.swipe_gesture = Some(mgr.get_swipe_gesture(ptr, qh, ()));
                        }
                    }
                    state.gestures_mgr = Some(mgr);
                }
                "wp_pointer_warp_v1" => {
                    state.pointer_warp = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "zwlr_virtual_pointer_manager_v1" => {
                    state.vptr_mgr = Some(reg.bind(name, version.min(2), qh, ()));
                }
                "zwp_virtual_keyboard_manager_v1" => {
                    state.vkbd_mgr = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "wl_output" => {
                    let wl_out: wl_output::WlOutput = reg.bind(name, version.min(4), qh, name);
                    let xdg_out = state
                        .xdg_out_mgr
                        .as_ref()
                        .map(|m| m.get_xdg_output(&wl_out, qh, name));
                    state.outputs.push(TrackedOutput {
                        global_name: name,
                        wl_out,
                        xdg_out,
                        name: String::new(),
                        x: 0,
                        y: 0,
                        w: 0,
                        h: 0,
                        scale: 1,
                        ready: false,
                    });
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                state.handle_global_remove(name, qh);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for WlInputState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        &global_name: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(out) = state.outputs.iter_mut().find(|o| o.global_name == global_name) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => {
                out.name = name;
            }
            wl_output::Event::Scale { factor } => {
                out.scale = factor.max(1);
            }
            wl_output::Event::Mode { width, height, flags: WEnum::Value(fl), .. } => {
                if fl.contains(wl_output::Mode::Current) && out.w == 0 && out.h == 0 {
                    out.w = width / out.scale.max(1);
                    out.h = height / out.scale.max(1);
                }
            }
            wl_output::Event::Done => {
                out.ready = out.w > 0 && out.h > 0;
                state.rebuild_barriers(qh);
                state.emit_outputs_changed();
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for WlInputState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        &global_name: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(out) = state.outputs.iter_mut().find(|o| o.global_name == global_name) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::Name { name } => {
                out.name = name;
            }
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                out.x = x;
                out.y = y;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                let changed = out.w != width || out.h != height;
                out.w = width;
                out.h = height;
                out.ready = width > 0 && height > 0;
                if changed {
                    state.rebuild_barriers(qh);
                    state.emit_outputs_changed();
                }
            }
            zxdg_output_v1::Event::Done => {
                out.ready = out.w > 0 && out.h > 0;
                state.rebuild_barriers(qh);
                state.emit_outputs_changed();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WlInputState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                let ptr = seat.get_pointer(qh, ());
                if let Some(ref rm) = state.rel_ptr_mgr {
                    state.rel_pointer = Some(rm.get_relative_pointer(&ptr, qh, ()));
                }
                if let Some(ref gm) = state.gestures_mgr {
                    state.swipe_gesture = Some(gm.get_swipe_gesture(&ptr, qh, ()));
                }
                state.pointer = Some(ptr);
            }
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for WlInputState {
    fn event(
        state: &mut Self,
        ls: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            ls.ack_configure(serial);
            if state.osd.as_ref().is_some_and(|o| &o.layer_surf == ls) {
                if let Some(ref mut osd) = state.osd {
                    if width > 0 {
                        osd.width = width;
                    }
                    if height > 0 {
                        osd.height = height;
                    }
                    osd.configured = true;
                }
                state.render_osd(qh);
            } else if let Some(key) = state
                .barriers
                .iter()
                .find(|(_, bw)| &bw.layer_surf == ls)
                .map(|(k, _)| *k)
            {
                if let Some(bw) = state.barriers.get_mut(&key) {
                    if width > 0 {
                        bw.width = width;
                    }
                    if height > 0 {
                        bw.height = height;
                    }
                    bw.configured = true;
                }
                state.update_barrier_input_region(key);
                state.render_barrier_surface(key, qh);
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WlInputState {
    fn event(
        state: &mut Self,
        ptr: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                state.last_ptr_serial = serial;
                let Some(bw_key) = state
                    .barriers
                    .iter()
                    .find(|(_, bw)| bw.surface == surface)
                    .map(|(k, _)| *k)
                else {
                    return;
                };
                state.hovered_barrier = Some((bw_key, surface_x, surface_y));
                let _ = state.try_begin_barrier_grab(bw_key, surface_x, surface_y, qh);
            }
            wl_pointer::Event::Leave { serial, .. } => {
                state.last_ptr_serial = serial;
                state.hovered_barrier = None;
                match state.outgoing {
                    OutgoingPhase::Pushing { .. } => {
                        state.release_outgoing(false, qh);
                    }
                    OutgoingPhase::Active { .. } => {
                        // If the compositor broke pointer focus on the barrier surface, release cleanly!
                        state.release_outgoing(true, qh);
                    }
                    OutgoingPhase::Idle => {}
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                if let Some((hk, ref mut sx, ref mut sy)) = state.hovered_barrier {
                    *sx = surface_x;
                    *sy = surface_y;
                    let _ = hk;
                }
                if matches!(state.outgoing, OutgoingPhase::Active { .. }) {
                    ptr.set_cursor(state.last_ptr_serial, None, 0, 0);
                }
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(bstate),
                ..
            } => {
                if let OutgoingPhase::Pushing { .. } = state.outgoing {
                    // User clicked at the screen edge (e.g. close `[X]` button or scrollbar!) -> cancel push!
                    state.release_outgoing(false, qh);
                    return;
                }
                if let OutgoingPhase::Active {
                    ref peer_node_id, ..
                } = state.outgoing
                {
                    let dst = peer_node_id.clone();
                    let pressed = bstate == wl_pointer::ButtonState::Pressed;
                    state.send_udp_input(&dst, &InputMsg::Button { button, pressed });
                }
            }
            wl_pointer::Event::AxisSource {
                axis_source: WEnum::Value(src),
            } => {
                state.pending_scroll_is_finger = src == wl_pointer::AxisSource::Finger;
            }
            wl_pointer::Event::AxisDiscrete { axis: WEnum::Value(ax), discrete } => {
                if ax == wl_pointer::Axis::HorizontalScroll {
                    state.pending_scroll_disc_h = discrete * 120;
                } else {
                    state.pending_scroll_disc_v = discrete * 120;
                }
            }
            wl_pointer::Event::AxisValue120 { axis: WEnum::Value(ax), value120 } => {
                if ax == wl_pointer::Axis::HorizontalScroll {
                    state.pending_scroll_disc_h = value120;
                } else {
                    state.pending_scroll_disc_v = value120;
                }
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(ax),
                value,
                ..
            } => {
                if matches!(state.outgoing, OutgoingPhase::Pushing { .. }) {
                    // User scrolled mouse wheel on an edge scrollbar -> cancel push immediately!
                    state.release_outgoing(false, qh);
                    return;
                }
                if let OutgoingPhase::Active {
                    ref peer_node_id, ..
                } = state.outgoing
                {
                    let dst = peer_node_id.clone();
                    let horiz = ax == wl_pointer::Axis::HorizontalScroll;
                    let disc = if horiz {
                        std::mem::take(&mut state.pending_scroll_disc_h)
                    } else {
                        std::mem::take(&mut state.pending_scroll_disc_v)
                    };
                    let is_finger = state.pending_scroll_is_finger;
                    state.send_udp_input(
                        &dst,
                        &InputMsg::Scroll {
                            horiz,
                            value_milli: (value * 1000.0).round() as i32,
                            discrete120: disc,
                            is_finger,
                            stop: false,
                        },
                    );
                }
            }
            wl_pointer::Event::AxisStop {
                axis: WEnum::Value(ax),
                ..
            } => {
                if let OutgoingPhase::Active {
                    ref peer_node_id, ..
                } = state.outgoing
                {
                    let dst = peer_node_id.clone();
                    let horiz = ax == wl_pointer::Axis::HorizontalScroll;
                    state.send_udp_input(
                        &dst,
                        &InputMsg::Scroll {
                            horiz,
                            value_milli: 0,
                            discrete120: 0,
                            is_finger: state.pending_scroll_is_finger,
                            stop: true,
                        },
                    );
                }
            }
            wl_pointer::Event::Frame => {
                state.pending_scroll_disc_h = 0;
                state.pending_scroll_disc_v = 0;
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_relative_pointer_v1::ZwpRelativePointerV1, ()> for WlInputState {
    fn event(
        state: &mut Self,
        _: &zwp_relative_pointer_v1::ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = event else {
            return;
        };

        // Re-arm barrier grab immediately if cursor was already resting inside the edge strip (`hovered_barrier`)
        // and user now pushes outward!
        if matches!(state.outgoing, OutgoingPhase::Idle) {
            if let Some((hkey, sx, sy)) = state.hovered_barrier {
                let outward = match hkey.side {
                    EdgeSide::Left => -dx,
                    EdgeSide::Right => dx,
                    EdgeSide::Top => -dy,
                    EdgeSide::Bottom => dy,
                };
                if outward > 0.2 {
                    let _ = state.try_begin_barrier_grab(hkey, sx, sy, qh);
                }
            }
        }

        // Check if we are in Push-Through Edge Resistance phase:
        enum PushOutcome {
            None,
            Cancel,
            UpdateGlow(EdgeKey, f32),
            Cross {
                key: EdgeKey,
                seg: SharedEdgeSegment,
                hit_offset: f64,
            },
        }
        let mut outcome = PushOutcome::None;
        if let OutgoingPhase::Pushing {
            key,
            ref seg,
            ref mut hit_offset,
            ref mut pushed_px,
            ref mut started_at,
            ..
        } = state.outgoing
        {
            let outward = match key.side {
                EdgeSide::Left => -dx,
                EdgeSide::Right => dx,
                EdgeSide::Top => -dy,
                EdgeSide::Bottom => dy,
            };
            if outward > 0.0 {
                *started_at = Instant::now();
            }
            let tangent = if key.side.is_vertical_edge() { dy } else { dx };
            *pushed_px += outward;
            *hit_offset = (*hit_offset + tangent).clamp(seg.local_start as f64, seg.local_end as f64);

            if *pushed_px < -4.0 {
                outcome = PushOutcome::Cancel;
            } else if *pushed_px >= state.resistance_px as f64 {
                outcome = PushOutcome::Cross {
                    key,
                    seg: seg.clone(),
                    hit_offset: *hit_offset,
                };
            } else {
                let ratio = ((*pushed_px as f32) / state.resistance_px.max(1.0)).clamp(0.15, 0.95);
                outcome = PushOutcome::UpdateGlow(key, ratio);
            }
        }

        match outcome {
            PushOutcome::Cancel => {
                state.release_outgoing(false, qh);
                return;
            }
            PushOutcome::UpdateGlow(k, alpha) => {
                let should_draw = if let Some(bw) = state.barriers.get_mut(&k) {
                    bw.glow_alpha = alpha;
                    bw.last_glow_render_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(16))
                } else {
                    false
                };
                if should_draw {
                    state.render_barrier_surface(k, qh);
                }
                return;
            }
            PushOutcome::Cross {
                key,
                seg,
                hit_offset,
            } => {
                let prev = std::mem::replace(&mut state.outgoing, OutgoingPhase::Idle);
                if let OutgoingPhase::Pushing { locked_ptr, .. } = prev {
                    let surface_ref = state.barriers[&key].surface.clone();
                    let inhibitor = state.shortcut_inhibit_mgr.as_ref().and_then(|mgr| {
                        state
                            .seat
                            .as_ref()
                            .map(|s| mgr.inhibit_shortcuts(&surface_ref, s, qh, ()))
                    });
                    if let Some(bw) = state.barriers.get_mut(&key) {
                        bw.glow_alpha = 0.95;
                    }
                    state.glow_decay_until
                        .insert(key, Instant::now() + Duration::from_millis(280));
                    state.render_barrier_surface(key, qh);

                    let (px, py) = seg.map_to_peer_desktop(hit_offset.round() as i32);
                    let target_id = seg.peer_node_id.clone();
                    let enter_msg = InputMsg::Enter {
                        target_x: px,
                        target_y: py,
                        return_side: seg.peer_side,
                    };
                    let now_ts = Instant::now();
                    state.preempt_incoming_for_local_takeover();
                    state.outgoing = OutgoingPhase::Active {
                        key,
                        peer_node_id: target_id.clone(),
                        enter_msg: enter_msg.clone(),
                        started_at: now_ts,
                        last_enter_retry: now_ts,
                        enter_retries_left: 3,
                        peer_acked: false,
                        last_peer_heartbeat: now_ts,
                        unacked_travel_px: 0.0,
                        locked_ptr,
                        inhibitor,
                        last_sent: now_ts,
                    };
                    state.set_barrier_capture_mode(key, true);
                    if let Some(ref ptr) = state.pointer {
                        ptr.set_cursor(state.last_ptr_serial, None, 0, 0);
                    }
                    state.send_udp_input(&target_id, &enter_msg);
                    let _ = state.ev_tx.send(InputEngineEvent::ActiveControlChanged {
                        controlling_peer: Some(target_id),
                        controlled_by: None,
                    });
                }
                return;
            }
            PushOutcome::None => {}
        }

        let mut motion_retry_enter: Option<(String, InputMsg)> = None;
        let mut motion_dead_side: Option<EdgeSide> = None;
        let mut motion_send: Option<(String, InputMsg)> = None;
        if let OutgoingPhase::Active {
            key,
            ref peer_node_id,
            ref enter_msg,
            ref started_at,
            ref mut last_enter_retry,
            ref mut enter_retries_left,
            ref peer_acked,
            ref mut unacked_travel_px,
            ref mut last_sent,
            ..
        } = state.outgoing
        {
            let now_ts = Instant::now();
            *last_sent = now_ts;
            if !*peer_acked {
                *unacked_travel_px += dx.hypot(dy);
                if *enter_retries_left > 0
                    && now_ts.duration_since(*last_enter_retry) >= Duration::from_millis(75)
                {
                    *enter_retries_left -= 1;
                    *last_enter_retry = now_ts;
                    motion_retry_enter = Some((peer_node_id.clone(), enter_msg.clone()));
                } else if now_ts.duration_since(*started_at) > Duration::from_millis(350)
                    && *unacked_travel_px > 1200.0
                {
                    motion_dead_side = Some(key.side);
                }
            }
            let mult = state.pointer_speed as f64;
            let dx_milli = (dx * mult * 1000.0).round() as i32;
            let dy_milli = (dy * mult * 1000.0).round() as i32;
            if motion_dead_side.is_none() && (dx_milli != 0 || dy_milli != 0) {
                motion_send = Some((
                    peer_node_id.clone(),
                    InputMsg::MotionRel { dx_milli, dy_milli },
                ));
            }
        }
        if let Some(side) = motion_dead_side {
            state.release_outgoing(false, qh);
            state.nudge_local_cursor_inward(side);
        } else {
            if let Some((dst, emsg)) = motion_retry_enter {
                state.send_udp_input(&dst, &emsg);
            }
            if let Some((dst, mmsg)) = motion_send {
                state.send_udp_input(&dst, &mmsg);
            }
        }
    }
}

impl Dispatch<zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1, ()> for WlInputState {
    fn event(
        state: &mut Self,
        _: &zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1,
        event: zwp_pointer_gesture_swipe_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if !state.niri_gesture_bridge {
            return;
        }
        let OutgoingPhase::Active {
            ref peer_node_id, ..
        } = state.outgoing
        else {
            return;
        };
        let dst = peer_node_id.clone();
        match event {
            zwp_pointer_gesture_swipe_v1::Event::Begin { fingers, .. } => {
                state.send_udp_input(
                    &dst,
                    &InputMsg::Swipe {
                        fingers: fingers.min(5) as u8,
                        phase: 0,
                        dx_milli: 0,
                        dy_milli: 0,
                    },
                );
            }
            zwp_pointer_gesture_swipe_v1::Event::Update { dx, dy, .. } => {
                state.send_udp_input(
                    &dst,
                    &InputMsg::Swipe {
                        fingers: 3,
                        phase: 1,
                        dx_milli: (dx * 1000.0).round() as i32,
                        dy_milli: (dy * 1000.0).round() as i32,
                    },
                );
            }
            zwp_pointer_gesture_swipe_v1::Event::End { .. } => {
                state.send_udp_input(
                    &dst,
                    &InputMsg::Swipe {
                        fingers: 0,
                        phase: 2,
                        dx_milli: 0,
                        dy_milli: 0,
                    },
                );
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WlInputState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        state.handle_keyboard_event(event, qh);
    }
}

impl WlInputState {
    fn handle_keyboard_event(&mut self, event: wl_keyboard::Event, qh: &QueueHandle<Self>) {
        match event {
            wl_keyboard::Event::Keymap { fd, size, .. } => {
                let mut f = std::fs::File::from(fd);
                let mut buf = vec![0u8; size as usize];
                if f.read_exact(&mut buf).is_ok() {
                    self.host_keymap_bytes = Some(buf);
                    self.upload_vkbd_keymap();
                }
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(kstate),
                ..
            } => {
                let pressed = kstate == wl_keyboard::KeyState::Pressed;
                if pressed {
                    self.local_pressed_keys.insert(key);
                } else {
                    self.local_pressed_keys.remove(&key);
                }

                let ctrl = self.local_pressed_keys.contains(&KEY_LEFTCTRL)
                    || self.local_pressed_keys.contains(&KEY_RIGHTCTRL);
                let alt = self.local_pressed_keys.contains(&KEY_LEFTALT)
                    || self.local_pressed_keys.contains(&KEY_RIGHTALT);
                let shift = self.local_pressed_keys.contains(&KEY_LEFTSHIFT)
                    || self.local_pressed_keys.contains(&KEY_RIGHTSHIFT);

                if pressed {
                    // Emergency return hotkey: Ctrl + Alt + Esc (with or without Shift)
                    if ctrl && alt && key == KEY_ESC {
                        self.release_outgoing(true, qh);
                        self.show_osd("已释放跨屏捕获".into(), None, 1400, qh);
                        return;
                    }
                    // Screen Edge Lock toggle: ScrollLock OR Ctrl + Alt + L
                    if key == KEY_SCROLLLOCK || (ctrl && alt && !shift && key == KEY_L) {
                        self.edge_locked = !self.edge_locked;
                        if self.edge_locked {
                            self.release_outgoing(true, qh);
                        }
                        self.rebuild_barriers(qh);
                        let msg = if self.edge_locked {
                            "🔒 已锁定屏幕边缘 (Ctrl+Alt+L 解锁)"
                        } else {
                            "🔓 已解锁跨屏边缘"
                        };
                        self.show_osd(msg.into(), None, 1600, qh);
                        let _ = self
                            .ev_tx
                            .send(InputEngineEvent::EdgeLockToggled(self.edge_locked));
                        return;
                    }
                    // Directional Screen Jump hotkey: Ctrl + Alt + Arrow
                    if ctrl && alt && !shift {
                        let jump_dir = match key {
                            KEY_LEFT => Some(EdgeSide::Left),
                            KEY_RIGHT => Some(EdgeSide::Right),
                            KEY_UP => Some(EdgeSide::Top),
                            KEY_DOWN => Some(EdgeSide::Bottom),
                            _ => None,
                        };
                        if let Some(dir) = jump_dir {
                            self.jump_to_adjacent_direction(dir, qh);
                            return;
                        }
                    }
                }

                if let OutgoingPhase::Active {
                    ref peer_node_id,
                    ref mut last_sent,
                    ..
                } = self.outgoing
                {
                    *last_sent = Instant::now();
                    let dst = peer_node_id.clone();
                    self.send_udp_input(
                        &dst,
                        &InputMsg::Key {
                            keycode: key,
                            pressed,
                        },
                    );
                }
            }
            wl_keyboard::Event::Leave { .. } => {
                // compositor removed keyboard focus; local key-up events for keys
                // held at that moment may never arrive, so clear all pressed keys now.
                self.local_pressed_keys.clear();
                self.jnr_parity_tx.reset();
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_locked_pointer_v1::ZwpLockedPointerV1, ()> for WlInputState {
    fn event(
        state: &mut Self,
        _: &zwp_locked_pointer_v1::ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_locked_pointer_v1::Event::Locked => {
                if matches!(state.outgoing, OutgoingPhase::Active { .. }) {
                    if let Some(ref ptr) = state.pointer {
                        ptr.set_cursor(state.last_ptr_serial, None, 0, 0);
                    }
                }
            }
            zwp_locked_pointer_v1::Event::Unlocked => {
                if !matches!(state.outgoing, OutgoingPhase::Idle) {
                    state.release_outgoing(true, qh);
                }
            }
            _ => {}
        }
    }
}

// ===== Wayland Drag-and-Drop Edge Shelf (`wl_data_device` + `wl_data_offer`) =====

impl Dispatch<wl_data_device::WlDataDevice, ()> for WlInputState {
    wayland_client::event_created_child!(WlInputState, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);

    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                if state.drag_offers.len() >= 16 {
                    let old_keys: Vec<u32> = state.drag_offers.keys().copied().take(8).collect();
                    for k in old_keys {
                        if Some(k) != state.active_drag_offer {
                            if let Some((old_off, _)) = state.drag_offers.remove(&k) {
                                old_off.destroy();
                            }
                        }
                    }
                }
                let oid = id.id().protocol_id();
                state
                    .drag_offers
                    .insert(oid, (id, DragOfferInfo::default()));
            }
            wl_data_device::Event::Enter {
                serial,
                surface,
                x,
                y,
                id,
            } => {
                if !state.drop_shelf_enabled {
                    return;
                }
                let Some(offer) = id else { return };
                let oid = offer.id().protocol_id();
                state.active_drag_offer = Some(oid);

                let Some(bw_key) = state
                    .barriers
                    .iter()
                    .find(|(_, bw)| bw.surface == surface)
                    .map(|(k, _)| *k)
                else {
                    return;
                };
                let bw_out = state.barriers[&bw_key].output_name.clone();
                let off = if bw_key.side.is_vertical_edge() { y } else { x };
                let seg = state
                    .segments
                    .iter()
                    .find(|s| {
                        s.local_output == bw_out
                            && s.side == bw_key.side
                            && s.contains_offset(off.round() as i32)
                    })
                    .or_else(|| {
                        state
                            .segments
                            .iter()
                            .find(|s| s.local_output == bw_out && s.side == bw_key.side)
                    })
                    .cloned();
                let Some(seg) = seg else { return };

                let peer_name = state
                    .peer_names
                    .get(&seg.peer_node_id)
                    .cloned()
                    .unwrap_or_else(|| seg.peer_node_id.clone());

                // Accept drag MIME & expand barrier into sleek Drop-Zone Shelf Card!
                if let Some((ref off_obj, ref info)) = state.drag_offers.get(&oid) {
                    if let Some(mime) = pick_drop_mime(&info.mimes) {
                        off_obj.accept(serial, Some(mime.to_string()));
                        if off_obj.version() >= 3 {
                            off_obj.set_actions(
                                wl_data_device_manager::DndAction::Copy,
                                wl_data_device_manager::DndAction::Copy,
                            );
                        }
                    }
                }
                state.active_drag_edge = Some((bw_key, seg.peer_node_id.clone()));
                if let Some(bw) = state.barriers.get_mut(&bw_key) {
                    bw.drop_hover_peer = Some((seg.peer_node_id, peer_name));
                    let (_, req_w, req_h) = if bw_key.side.is_vertical_edge() {
                        (zwlr_layer_surface_v1::Anchor::empty(), 236, 76)
                    } else {
                        (zwlr_layer_surface_v1::Anchor::empty(), 248, 68)
                    };
                    bw.layer_surf.set_size(req_w, req_h);
                    bw.surface.commit();
                }
                state.render_barrier_surface(bw_key, qh);
            }
            wl_data_device::Event::Leave => {
                if let Some((bw_key, _)) = state.active_drag_edge.take() {
                    collapse_drop_shelf(state, bw_key, qh);
                }
                if let Some(oid) = state.active_drag_offer.take() {
                    if let Some((old_off, _)) = state.drag_offers.remove(&oid) {
                        old_off.destroy();
                    }
                }
            }
            wl_data_device::Event::Selection { id } => {
                // Normal clipboard selection uses `ext_data_control_v1`; immediately release unused `wl_data_offer`s.
                if let Some(offer) = id {
                    let oid = offer.id().protocol_id();
                    if Some(oid) != state.active_drag_offer {
                        state.drag_offers.remove(&oid);
                        offer.destroy();
                    }
                }
            }
            wl_data_device::Event::Drop => {
                let Some(oid) = state.active_drag_offer.take() else {
                    return;
                };
                let Some((bw_key, target_node_id)) = state.active_drag_edge.take() else {
                    return;
                };
                collapse_drop_shelf(state, bw_key, qh);

                if let Some((offer, info)) = state.drag_offers.remove(&oid) {
                    if let Some(mime) = pick_drop_mime(&info.mimes) {
                        let mut fds = [0i32; 2];
                        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0 {
                            let r_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
                            let w_fd = unsafe { BorrowedFd::borrow_raw(fds[1]) };
                            offer.receive(mime.to_string(), w_fd);
                            unsafe {
                                let _ = libc::close(fds[1]);
                            }
                            let ev_tx = state.ev_tx.clone();
                            let mime_s = mime.to_string();
                            thread::spawn(move || {
                                let mut f = std::fs::File::from(r_fd);
                                let mut bytes = Vec::new();
                                if f.read_to_end(&mut bytes).is_ok() && !bytes.is_empty() {
                                    if offer.version() >= 3 {
                                        offer.finish();
                                    }
                                    offer.destroy();
                                    let _ = ev_tx.send(InputEngineEvent::DropShelfPayload {
                                        target_node_id,
                                        mime: mime_s,
                                        bytes,
                                    });
                                }
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn collapse_drop_shelf(state: &mut WlInputState, bw_key: EdgeKey, qh: &QueueHandle<WlInputState>) {
    if let Some(bw) = state.barriers.get_mut(&bw_key) {
        bw.drop_hover_peer = None;
        let (anchor, req_w, req_h) = edge_layer_geometry(bw_key.side, 6);
        bw.layer_surf.set_anchor(anchor);
        bw.layer_surf.set_size(req_w, req_h);
        bw.surface.commit();
    }
    state.update_barrier_input_region(bw_key);
    state.render_barrier_surface(bw_key, qh);
}

fn pick_drop_mime(mimes: &[String]) -> Option<&'static str> {
    if mimes.iter().any(|m| m == "text/uri-list") {
        Some("text/uri-list")
    } else if mimes.iter().any(|m| m == "image/png") {
        Some("image/png")
    } else if mimes.iter().any(|m| m == "text/plain;charset=utf-8") {
        Some("text/plain;charset=utf-8")
    } else if mimes.iter().any(|m| m == "text/plain") {
        Some("text/plain")
    } else {
        None
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for WlInputState {
    fn event(
        state: &mut Self,
        offer: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            let oid = offer.id().protocol_id();
            if let Some((_, ref mut info)) = state.drag_offers.get_mut(&oid) {
                info.mimes.push(mime_type);
            }
        }
    }
}

// Empty boilerplates for Wayland objects without client-side event payloads we need:
impl Dispatch<wl_compositor::WlCompositor, ()> for WlInputState {
    fn event(_: &mut Self, _: &wl_compositor::WlCompositor, _: wl_compositor::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_surface::WlSurface, ()> for WlInputState {
    fn event(_: &mut Self, _: &wl_surface::WlSurface, _: wl_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_shm::WlShm, ()> for WlInputState {
    fn event(_: &mut Self, _: &wl_shm::WlShm, _: wl_shm::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_shm_pool::WlShmPool, ()> for WlInputState {
    fn event(_: &mut Self, _: &wl_shm_pool::WlShmPool, _: wl_shm_pool::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_buffer::WlBuffer, ()> for WlInputState {
    fn event(_: &mut Self, _: &wl_buffer::WlBuffer, _: wl_buffer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_data_device_manager::WlDataDeviceManager, ()> for WlInputState {
    fn event(_: &mut Self, _: &wl_data_device_manager::WlDataDeviceManager, _: wl_data_device_manager::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for WlInputState {
    fn event(_: &mut Self, _: &zwlr_layer_shell_v1::ZwlrLayerShellV1, _: zwlr_layer_shell_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for WlInputState {
    fn event(_: &mut Self, _: &zxdg_output_manager_v1::ZxdgOutputManagerV1, _: zxdg_output_manager_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwp_pointer_constraints_v1::ZwpPointerConstraintsV1, ()> for WlInputState {
    fn event(_: &mut Self, _: &zwp_pointer_constraints_v1::ZwpPointerConstraintsV1, _: zwp_pointer_constraints_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1, ()> for WlInputState {
    fn event(_: &mut Self, _: &zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1, _: zwp_relative_pointer_manager_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1, ()> for WlInputState {
    fn event(_: &mut Self, _: &zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1, _: zwp_keyboard_shortcuts_inhibit_manager_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1, ()> for WlInputState {
    fn event(_: &mut Self, _: &zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1, _: zwp_keyboard_shortcuts_inhibitor_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwp_pointer_gestures_v1::ZwpPointerGesturesV1, ()> for WlInputState {
    fn event(_: &mut Self, _: &zwp_pointer_gestures_v1::ZwpPointerGesturesV1, _: zwp_pointer_gestures_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wp_pointer_warp_v1::WpPointerWarpV1, ()> for WlInputState {
    fn event(_: &mut Self, _: &wp_pointer_warp_v1::WpPointerWarpV1, _: wp_pointer_warp_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, ()> for WlInputState {
    fn event(_: &mut Self, _: &zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, _: zwlr_virtual_pointer_manager_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1, ()> for WlInputState {
    fn event(_: &mut Self, _: &zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1, _: zwlr_virtual_pointer_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, ()> for WlInputState {
    fn event(_: &mut Self, _: &zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, _: zwp_virtual_keyboard_manager_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1, ()> for WlInputState {
    fn event(_: &mut Self, _: &zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1, _: zwp_virtual_keyboard_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::{DirectPeerConn, MeshEnvelope, MeshEvent, MeshGraphState, MeshRuntime, NodeIdentity};
    use std::os::unix::net::UnixStream;
    use std::sync::RwLock;

    struct TestMesh {
        mesh: Arc<MeshRuntime>,
        _tcp_rx: tokio::sync::mpsc::Receiver<MeshEnvelope>,
        _ev_rx: tokio::sync::broadcast::Receiver<MeshEvent>,
    }

    async fn make_test_mesh() -> TestMesh {
        let udp = tokio::net::UdpSocket::bind("[::]:0").await.unwrap();
        let (tcp_tx, tcp_rx) = tokio::sync::mpsc::channel(8);
        let (events_tx, ev_rx) = tokio::sync::broadcast::channel(8);
        let mesh = Arc::new(MeshRuntime {
            local: NodeIdentity {
                node_id: "local".into(),
                short_id: 1,
                display_name: "local".into(),
            },
            psk_bytes: b"unit-test-psk-012345".to_vec(),
            crypto: Arc::new(crate::transport_tls::ClusterCrypto::new(
                b"unit-test-psk-012345",
                "local",
            )),
            udp_seq64: std::sync::atomic::AtomicU64::new(1),
            udp_sock: Arc::new(udp),
            state: Arc::new(RwLock::new(MeshGraphState::default())),
            tcp_out_tx: tcp_tx,
            events_tx,
        });
        TestMesh {
            mesh,
            _tcp_rx: tcp_rx,
            _ev_rx: ev_rx,
        }
    }

    fn make_state(mesh: Arc<MeshRuntime>) -> (
        WlInputState,
        tokio::sync::mpsc::UnboundedReceiver<InputEngineEvent>,
        Connection,
        QueueHandle<WlInputState>,
    ) {
        let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let state = WlInputState::new(mesh, tokio::runtime::Handle::current(), ev_tx);
        let (client, server) = UnixStream::pair().unwrap();
        // Keep the peer end alive so the client connection never sees EOF.
        std::mem::forget(client);
        let conn = Connection::from_socket(server).unwrap();
        let queue = conn.new_event_queue::<WlInputState>();
        let qh = queue.handle();
        (state, ev_rx, conn, qh)
    }

    fn make_inert_proxies(
        conn: &Connection,
    ) -> (
        wayland_client::backend::WeakBackend,
    ) {
        (conn.backend().downgrade(),)
    }

    #[tokio::test]
    async fn h02_07_enter_overwrite_releases_keys_and_leaves_old_peer() {
        let tm = make_test_mesh().await;
        let udp_port = tm.mesh.udp_sock.local_addr().unwrap().port();
        let (tcp_tx_for_peer, _rx) = tokio::sync::mpsc::channel(4);
        {
            let mut g = tm.mesh.state.write().unwrap();
            g.direct_peers.insert(
                "peer-a".into(),
                DirectPeerConn {
                    peer: NodeIdentity {
                        node_id: "peer-a".into(),
                        short_id: 42,
                        display_name: "A".into(),
                    },
                    tcp_tx: tcp_tx_for_peer,
                    udp_addr: format!("127.0.0.1:{udp_port}").parse().unwrap(),
                    ifname: "enp0s20u1".into(),
                    is_wireless: false,
                    rtt_us: 150,
                    last_seen: Instant::now(),
                },
            );
        }
        let (mut state, _ev_rx, _conn, qh) = make_state(tm.mesh.clone());
        state.incoming = Some(IncomingControl {
            peer_node_id: "peer-a".into(),
            return_side: EdgeSide::Left,
            cur_x: 10.0,
            cur_y: 10.0,
            inward_px: 0.0,
            entered_at: Instant::now(),
            armed_return: false,
            last_pkt: Instant::now(),
            last_real_input: Instant::now(),
            last_ack_sent: Instant::now(),
            local_takeover_ready: true,
        });
        state.emulated_pressed_keys.insert(KEY_LEFTCTRL);
        state.emulated_pressed_keys.insert(KEY_LEFTALT);
        state.emulated_pressed_btns.insert(0x110);

        state.handle_network_input(
            "peer-b".into(),
            InputMsg::Enter {
                target_x: 50,
                target_y: 60,
                return_side: EdgeSide::Right,
            },
            &qh,
        );

        assert_eq!(
            state.incoming.as_ref().map(|i| i.peer_node_id.as_str()),
            Some("peer-b")
        );
        assert!(
            state.emulated_pressed_keys.is_empty(),
            "old emulated keys must be cleared on session overwrite"
        );
        assert!(state.emulated_pressed_btns.is_empty());

        // Old peer must receive a UDP Leave frame.
        let mut buf = [0u8; 2048];
        let recv = tokio::time::timeout(Duration::from_millis(800), tm.mesh.udp_sock.recv_from(&mut buf))
            .await
            .expect("Leave datagram sent to old peer")
            .unwrap();
        let (hdr, payload) =
            crate::mesh::unpack_and_verify_udp_frame(&tm.mesh.crypto, &buf[..recv.0])
                .expect("valid UDP frame");
        assert_eq!(hdr.chan, UdpChannel::Input);
        assert_eq!(hdr.dst_short, 42);
        assert!(matches!(InputMsg::decode(&payload), Some(InputMsg::Leave { .. })));
    }

    #[tokio::test]
    async fn h02_07_keyboard_leave_and_vkbd_not_ready_clear_pressed_keys() {
        let tm = make_test_mesh().await;
        let (mut state, _ev_rx, conn, qh) = make_state(tm.mesh.clone());
        state.local_pressed_keys.insert(KEY_LEFTCTRL);
        state.local_pressed_keys.insert(KEY_LEFTALT);
        state.local_pressed_keys.insert(KEY_L);
        let wb = conn.backend().downgrade();
        state.handle_keyboard_event(
            wl_keyboard::Event::Leave {
                serial: 7,
                surface: wl_surface::WlSurface::inert(wb),
            },
            &qh,
        );
        assert!(state.local_pressed_keys.is_empty(), "wl_keyboard::Leave must clear pressed keys");

        // Direct `release_all_emulated()` path with a vkbd proxy but keymap not ready
        // must still clear the emulated pressed-key set (the old code leaked modifiers).
        let wb = conn.backend().downgrade();
        state.vkbd = Some(zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1::inert(wb.clone()));
        state.vkbd_keymap_ready = false;
        state.emulated_pressed_keys.insert(KEY_LEFTCTRL);
        state.release_all_emulated();
        assert!(state.emulated_pressed_keys.is_empty());
        state.vkbd_keymap_ready = true;
        state.emulated_pressed_keys.insert(KEY_LEFTSHIFT);
        state.emulated_pressed_keys.insert(KEY_LEFTALT);
        state.release_all_emulated();
        assert!(state.emulated_pressed_keys.is_empty());

        // `!vkbd_keymap_ready` path must still drain the emulated pressed-key set.
        let mut keys = HashSet::from([KEY_LEFTCTRL, KEY_LEFTSHIFT]);
        let mut released = Vec::new();
        drain_emulated_keys_for_release(&mut keys, false, |k| released.push(k));
        assert!(keys.is_empty(), "keys drained even when keymap not ready");
        assert!(released.is_empty(), "no key-up emitted without keymap");

        let mut keys = HashSet::from([KEY_LEFTCTRL]);
        let mut released = Vec::new();
        drain_emulated_keys_for_release(&mut keys, true, |k| released.push(k));
        assert!(keys.is_empty());
        assert_eq!(released, vec![KEY_LEFTCTRL]);
    }

    #[tokio::test]
    async fn h02_08_global_remove_and_rebuild_clear_active_lock_and_drag() {
        let tm = make_test_mesh().await;
        let (mut state, _ev_rx, conn, qh) = make_state(tm.mesh.clone());
        let (wb,) = make_inert_proxies(&conn);
        state.compositor = Some(wl_compositor::WlCompositor::inert(wb.clone()));
        state.layer_shell = Some(zwlr_layer_shell_v1::ZwlrLayerShellV1::inert(wb.clone()));
        let key = EdgeKey {
            output_global: 42,
            side: EdgeSide::Right,
        };
        state.outputs.push(TrackedOutput {
            global_name: 42,
            wl_out: wl_output::WlOutput::inert(wb.clone()),
            xdg_out: None,
            name: "DP-1".into(),
            x: 0,
            y: 0,
            w: 100,
            h: 100,
            scale: 1,
            ready: true,
        });
        state.barriers.insert(
            key,
            EdgeBarrierWindow {
                _key: key,
                output_name: "DP-1".into(),
                surface: wl_surface::WlSurface::inert(wb.clone()),
                layer_surf: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1::inert(wb.clone()),
                width: 6,
                height: 100,
                configured: false,
                glow_alpha: 0.0,
                drop_hover_peer: None,
                shm_buf: None,
                last_rendered_visual: None,
                last_glow_render_at: None,
            },
        );
        state.outgoing = OutgoingPhase::Active {
            key,
            peer_node_id: "peer-a".into(),
            enter_msg: InputMsg::Enter {
                target_x: 0,
                target_y: 50,
                return_side: EdgeSide::Left,
            },
            started_at: Instant::now(),
            last_enter_retry: Instant::now(),
            enter_retries_left: 0,
            peer_acked: true,
            last_peer_heartbeat: Instant::now(),
            unacked_travel_px: 0.0,
            locked_ptr: zwp_locked_pointer_v1::ZwpLockedPointerV1::inert(wb.clone()),
            inhibitor: None,
            last_sent: Instant::now(),
        };
        state.active_drag_edge = Some((key, "peer-a".into()));

        // (a) Hot-unplug output while pointer is actively locked to its barrier.
        state.handle_global_remove(42, &qh);
        assert!(state.outputs.is_empty());
        assert!(matches!(state.outgoing, OutgoingPhase::Idle), "outgoing lock released");
        assert!(state.active_drag_edge.is_none(), "drag edge cleared on output removal");
        assert!(state.barriers.is_empty(), "barrier for removed output destroyed");

        // (b) Topology switch (segments removed) destroys stale barrier and drag edge.
        let key2 = EdgeKey {
            output_global: 77,
            side: EdgeSide::Left,
        };
        state.outputs.push(TrackedOutput {
            global_name: 77,
            wl_out: wl_output::WlOutput::inert(wb.clone()),
            xdg_out: None,
            name: "DP-2".into(),
            x: 0,
            y: 0,
            w: 100,
            h: 100,
            scale: 1,
            ready: true,
        });
        state.barriers.insert(
            key2,
            EdgeBarrierWindow {
                _key: key2,
                output_name: "DP-2".into(),
                surface: wl_surface::WlSurface::inert(wb.clone()),
                layer_surf: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1::inert(wb.clone()),
                width: 6,
                height: 100,
                configured: false,
                glow_alpha: 0.0,
                drop_hover_peer: None,
                shm_buf: None,
                last_rendered_visual: None,
                last_glow_render_at: None,
            },
        );
        state.active_drag_edge = Some((key2, "peer-a".into()));
        state.segments.clear();
        state.rebuild_barriers(&qh);
        assert!(state.barriers.is_empty(), "stale barrier destroyed");
        assert!(state.active_drag_edge.is_none(), "drag edge cleared when barrier destroyed");
    }
}
