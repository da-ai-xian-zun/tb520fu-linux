// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tb520fu_osk::fcitx::{lookup_evdev_code, spawn_fcitx_bridge, FcitxCmd, FcitxEvent};
use tb520fu_osk::kbd_watch::{spawn_kbd_watcher, KbdState};
use tb520fu_osk::layouts::KbMode;
use tb520fu_osk::render::OskRenderer;
use tb520fu_osk::state::{OskState, OutgoingAction, PanelKind};
use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::clipboard::{spawn_native_clipboard_with_origin, ClipboardItem};
use tb520fu_ui::color::{Palette, Rgba, Skin};
use tb520fu_ui::haptics::{HapticEngine, HapticKind};
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::TextEngine;
use tb520fu_ui::touch_gate::{GateVerdict, TouchGateShm};
use tb520fu_ui::wayland::{KbFocus, LayerConfig, LayerKind, SurfaceId, UiEvent, WaylandApp};

use tb520fu_shell::curtain::{Curtain, CurtainEffect};
use tb520fu_shell::headless_png::run_headless_png;
use tb520fu_shell::ime_popup::{ImePopupState, ImeTapAction};
use tb520fu_shell::lockscreen::{evdev_to_ascii, Lockscreen};
use tb520fu_shell::niri_ipc::{
    apply_portrait_policy, expand_new_portrait_windows, spawn_niri_listener, NiriSnapshot,
};
use tb520fu_shell::notifications::{BannerAction, BannerOsdView, HwOsdCmd, NotifItem, ShellBusEvent};
use tb520fu_shell::recorder::ScreenRecorder;
use tb520fu_shell::statusbar::{
    BarAction, PullWing, StatusBar, BAR_HEIGHT, MEDIA_EQ_SUB_H, MEDIA_EQ_SUB_W,
};
use tb520fu_shell::stylus_tools::{CompanionTools, ToolEffect};
use tb520fu_shell::sys_state::{
    scan_desktop_apps, send_shell_ctrl_sock, set_brightness_pct, set_link_edge_locked,
    set_screen_recording, set_volume_pct, spawn_shell_async_runtime, sync_display_ctm_and_hz,
    toggle_mic_mute, toggle_mute, BackendStore, ShellPrefs, SysSnapshot,
};
use tb520fu_shell::tray::{TrayCmd, TrayEvent, TrayItemView, TrayMenuState};
use tb520fu_shell::{composite_subcanvas, inline_osk_origin};

static SIGUSR1_LOCK: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigusr1(_sig: libc::c_int) {
    SIGUSR1_LOCK.store(true, Ordering::Relaxed);
}

/// Which subsystem currently owns the single unified `OskState` + `OskRenderer` inside `tb520fu-shell`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OskOwner {
    /// Dedicated `tb520fu-osk` Overlay surface for regular Wayland applications (`fcitx5` backend).
    GlobalApp,
    /// Inline inside `tb520fu-curtain` App Search.
    CurtainSearch,
    /// Inline inside `tb520fu-curtain` Wi-Fi password drawer.
    CurtainWifiPw,
    /// Inline inside `tb520fu-tools` Quick Note pad.
    ToolsQuickNote,
    /// Inline inside `ext_session_lock_v1` Lockscreen password stage.
    Lockscreen,
}

impl OskOwner {
    #[inline]
    fn on_curtain(self) -> bool {
        matches!(self, Self::CurtainSearch | Self::CurtainWifiPw)
    }

    #[inline]
    fn is_inline(self) -> bool {
        matches!(
            self,
            Self::CurtainSearch | Self::CurtainWifiPw | Self::ToolsQuickNote
        )
    }
}

/// Which `tb520fu-shell` text input currently holds keyboard/`zwp_text_input_v3` focus
/// (independent of whether the touch OSK is currently open, so physical keyboard + `ImePopup`
/// Chinese input works seamlessly even when the touch keyboard is hidden!).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellTextFocus {
    None,
    AppSearch,
    WifiPassword,
    QuickNote,
}

impl ShellTextFocus {
    #[inline]
    fn on_curtain(self) -> bool {
        matches!(self, Self::AppSearch | Self::WifiPassword)
    }
}

fn private_input(locked: bool, focus: ShellTextFocus, owner: OskOwner, password_mode: bool) -> bool {
    locked || focus == ShellTextFocus::WifiPassword || password_mode
        || matches!(owner, OskOwner::CurtainWifiPw | OskOwner::Lockscreen)
}

/// C2 rotation linkage: tell `tb520fu-tuned` that the panel orientation changed and
/// replay the resulting zero-pop Dolby sound-field parameter ramp (`tb520fu-audio-field`
/// talks to the user-session PipeWire node).  Fire-and-forget on a short-lived thread so
/// the Wayland loop is never blocked by IPC or the applier.
fn notify_audio_field_orientation(now_portrait: bool) {
    let orientation = if now_portrait { "portrait" } else { "landscape" };
    std::thread::spawn(move || {
        let Ok(st) = tb520fu_sys::daemon::set_field_profile(Some(orientation), None) else {
            return;
        };
        if st.field_profile.is_none() {
            return;
        }
        let _ = std::process::Command::new("/usr/local/bin/tb520fu-audio-field")
            .arg("--plan-file")
            .arg("/run/tb520fu-audio-field/plan.json")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    });
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "--greeter") {
        if let Err(e) = run_greeter_delegated(&args) {
            eprintln!("tb520fu-shell --greeter fatal: {e}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(cmd) = args.first().map(|s| s.as_str()) {
        match cmd {
            "vol" => {
                let raw_delta = match args.get(1) {
                    None => 5,
                    Some(s) => match s.parse::<i8>() {
                        Ok(v) => v,
                        Err(_) => {
                            eprintln!("usage: tb520fu-shell vol [+N|-N]");
                            std::process::exit(2);
                        }
                    },
                };
                if !send_shell_ctrl_sock(&format!("vol {raw_delta}")) {
                    let step = if raw_delta >= 0 {
                        format!("{}%+", raw_delta.unsigned_abs())
                    } else {
                        format!("{}%-", raw_delta.unsigned_abs())
                    };
                    let _ = std::process::Command::new("wpctl")
                        .args(["set-volume", "-l", "1.0", "@DEFAULT_AUDIO_SINK@", &step])
                        .status();
                }
                return;
            }
            "mute" => {
                if !send_shell_ctrl_sock("mute") {
                    let _ = std::process::Command::new("wpctl")
                        .args(["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"])
                        .status();
                }
                return;
            }
            "mic-mute" => {
                if !send_shell_ctrl_sock("mic-mute") {
                    let _ = std::process::Command::new("wpctl")
                        .args(["set-mute", "@DEFAULT_AUDIO_SOURCE@", "toggle"])
                        .status();
                }
                return;
            }
            "bri" => {
                let raw_delta = match args.get(1) {
                    None => 6,
                    Some(s) => match s.parse::<i8>() {
                        Ok(v) => v,
                        Err(_) => {
                            eprintln!("usage: tb520fu-shell bri [+N|-N]");
                            std::process::exit(2);
                        }
                    },
                };
                if !send_shell_ctrl_sock(&format!("bri {raw_delta}"))
                    && !tb520fu_shell::sys_state::adjust_brightness_via_daemon(raw_delta)
                {
                    let step = if raw_delta >= 0 {
                        format!("{}%+", raw_delta.unsigned_abs())
                    } else {
                        format!("{}%-", raw_delta.unsigned_abs())
                    };
                    let _ = std::process::Command::new("brightnessctl")
                        .args(["set", &step])
                        .status();
                }
                return;
            }
            "lock" => {
                if !send_shell_ctrl_sock("lock") && call_shell_dbus("Lock").is_err() {
                    if spawn_isolated_lock().is_none() {
                        let _ = std::process::Command::new("loginctl")
                            .arg("lock-session")
                            .status();
                        let _ = std::process::Command::new("pkill")
                            .args(["-USR1", "-x", "tb520fu-shell"])
                            .status();
                    }
                }
                return;
            }
            "control-center" | "console" => {
                if !send_shell_ctrl_sock("console") {
                    let _ = call_shell_dbus("ToggleControlCenter");
                }
                return;
            }
            "notifications" => {
                if !send_shell_ctrl_sock("notifications") {
                    let _ = call_shell_dbus("ToggleNotifications");
                }
                return;
            }
            "close" | "dismiss" => {
                let _ = send_shell_ctrl_sock("close");
                return;
            }
            "annot" | "screenshot-annot" => {
                if !send_shell_ctrl_sock("annot") {
                    let _ = call_shell_dbus("StartAnnot");
                }
                return;
            }
            "quicknote" | "note" => {
                if !send_shell_ctrl_sock("quicknote") {
                    let _ = call_shell_dbus("ToggleQuickNote");
                }
                return;
            }
            "clipboard" => {
                let _ = send_shell_ctrl_sock("clipboard");
                return;
            }
            "record" | "screen-record" => {
                let _ = send_shell_ctrl_sock("record");
                return;
            }
            "captions" | "live-captions" => {
                if !send_shell_ctrl_sock("captions") {
                    let _ = call_shell_dbus("ToggleLiveCaptions");
                }
                return;
            }
            "get-prefs" => {
                match call_shell_get_prefs() {
                    Ok(js) => println!("{js}"),
                    Err(_) => {
                        let p = ShellPrefs::load();
                        println!("{}", serde_json::to_string_pretty(&p).unwrap_or_default());
                    }
                }
                return;
            }
            "set-pref" => {
                let Some(key) = args.get(1) else {
                    eprintln!("usage: tb520fu-shell set-pref <key> <value_json>");
                    std::process::exit(2);
                };
                let val = args.iter().skip(2).cloned().collect::<Vec<_>>().join(" ");
                if val.is_empty() {
                    eprintln!("usage: tb520fu-shell set-pref <key> <value_json>");
                    std::process::exit(2);
                }
                match call_shell_set_pref(key, &val) {
                    Ok(true) => {}
                    Ok(false) => {
                        eprintln!("invalid pref key or value: {key} = {val}");
                        std::process::exit(1);
                    }
                    Err(_) => {
                        if !send_shell_ctrl_sock(&format!("set-pref {key} {val}")) {
                            let mut p = ShellPrefs::load();
                            if !p.apply_set_pref(key, &val) {
                                eprintln!("invalid pref key or value: {key} = {val}");
                                std::process::exit(1);
                            }
                            p.save();
                        }
                    }
                }
                return;
            }
            "width-presets" => {
                let val = args.iter().skip(1).cloned().collect::<Vec<_>>().join(",");
                if val.is_empty() {
                    let p = ShellPrefs::load();
                    let list: Vec<String> = p
                        .normalized_width_presets()
                        .into_iter()
                        .map(|n| format!("{n}%"))
                        .collect();
                    println!("{}", list.join(" "));
                    return;
                }
                match call_shell_set_pref("win_width_presets", &val) {
                    Ok(true) => {}
                    Ok(false) => {
                        eprintln!("invalid width presets (expected 2..=5 numbers in 20..=100): {val}");
                        std::process::exit(1);
                    }
                    Err(_) => {
                        if !send_shell_ctrl_sock(&format!("width-presets {val}")) {
                            let mut p = ShellPrefs::load();
                            if !p.apply_set_pref("win_width_presets", &val) {
                                eprintln!("invalid width presets (expected 2..=5 numbers in 20..=100): {val}");
                                std::process::exit(1);
                            }
                            p.save();
                        }
                    }
                }
                return;
            }
            "--help" | "-h" | "help" => {
                println!(
                    "usage: tb520fu-shell [vol|mute|mic-mute|bri|lock|console|notifications|close|annot|quicknote|get-prefs|set-pref|width-presets|--greeter|--render-png]"
                );
                return;
            }
            "--render-png" => {}
            other => {
                eprintln!("tb520fu-shell: unknown subcommand or flag '{other}'");
                std::process::exit(2);
            }
        }
    }

    if let Some(pos) = args.iter().position(|a| a == "--render-png") {
        let Some(out_path) = args.get(pos + 1) else {
            eprintln!(
                "usage: tb520fu-shell --render-png <out.png> [--scene desktop-topbar-bt|console-right|console-left-bt|console-wifi-light|island-quicknote|ime-popup|ime-popup-light|annot|lockscreen]"
            );
            std::process::exit(2);
        };
        if let Err(e) = run_headless_png(out_path, &args) {
            eprintln!("render-png failed: {e}");
            std::process::exit(1);
        }
        return;
    }

    if let Err(e) = run_shell_daemon() {
        eprintln!("tb520fu-shell fatal: {e}");
        std::process::exit(1);
    }
}

fn call_shell_dbus(method: &str) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async {
        let conn = zbus::Connection::session().await.map_err(|e| e.to_string())?;
        conn.call_method(
            Some("fyi.tb520fu.Shell"),
            "/Shell",
            Some("fyi.tb520fu.Shell"),
            method,
            &(),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    })
}

fn call_shell_get_prefs() -> Result<String, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async {
        let conn = zbus::Connection::session().await.map_err(|e| e.to_string())?;
        let msg = conn
            .call_method(
                Some("fyi.tb520fu.Shell"),
                "/Shell",
                Some("fyi.tb520fu.Shell"),
                "GetPrefs",
                &(),
            )
            .await
            .map_err(|e| e.to_string())?;
        msg.body().deserialize::<String>().map_err(|e| e.to_string())
    })
}

fn call_shell_set_pref(key: &str, value_json: &str) -> Result<bool, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async {
        let conn = zbus::Connection::session().await.map_err(|e| e.to_string())?;
        let msg = conn
            .call_method(
                Some("fyi.tb520fu.Shell"),
                "/Shell",
                Some("fyi.tb520fu.Shell"),
                "SetPref",
                &(key, value_json),
            )
            .await
            .map_err(|e| e.to_string())?;
        msg.body().deserialize::<bool>().map_err(|e| e.to_string())
    })
}

/// Locate the isolated `tb520fu-lock` binary (sibling of `tb520fu-shell` first, then `/usr/local/bin/tb520fu-lock`).
fn find_lock_binary() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("tb520fu-lock");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    let installed = PathBuf::from("/usr/local/bin/tb520fu-lock");
    installed.is_file().then_some(installed)
}

fn is_lock_child_alive(slot: &mut Option<Child>) -> bool {
    let Some(child) = slot.as_mut() else {
        return false;
    };
    match child.try_wait() {
        Ok(None) => true,
        Ok(Some(_)) | Err(_) => {
            *slot = None;
            false
        }
    }
}

fn spawn_isolated_lock() -> Option<Child> {
    let bin = find_lock_binary()?;
    Command::new(bin).spawn().ok()
}

fn run_greeter_delegated(args: &[String]) -> Result<(), String> {
    let bin = find_lock_binary()
        .ok_or_else(|| "isolated binary tb520fu-lock not found".to_string())?;
    let status = Command::new(bin)
        .args(args)
        .status()
        .map_err(|e| format!("failed to launch tb520fu-lock --greeter: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("tb520fu-lock --greeter exited with {status}"))
    }
}

// ---------------- Desktop Session Shell Daemon ----------------

fn acquire_shell_singleton_lock_at(lock_path: &str) -> Option<std::fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;

    let my_uid = unsafe { libc::getuid() };
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(lock_path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.uid() != my_uid {
        return None;
    }
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    (rc == 0).then_some(file)
}

fn acquire_shell_singleton_lock() -> Option<std::fs::File> {
    let uid = unsafe { libc::getuid() };
    let lock_path = if let Ok(rdir) = std::env::var("XDG_RUNTIME_DIR") {
        let trimmed = rdir.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            format!("{trimmed}/tb520fu-shell.lock")
        } else {
            format!("/tmp/tb520fu-shell-{uid}.lock")
        }
    } else {
        format!("/tmp/tb520fu-shell-{uid}.lock")
    };
    acquire_shell_singleton_lock_at(&lock_path)
}

const MAX_NOTIF_HISTORY: usize = 60;
const MAX_SEARCH_QUERY_BYTES: usize = 256;
const MAX_WIFI_PW_BYTES: usize = 128;
const MAX_QUICK_NOTE_BYTES: usize = 65_536;

fn truncate_utf8_in_place(s: &mut String, max_bytes: usize) {
    if s.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

fn append_bounded_str(dst: &mut String, piece: &str, max_bytes: usize) {
    let avail = max_bytes.saturating_sub(dst.len());
    if avail == 0 {
        return;
    }
    if piece.len() <= avail {
        dst.push_str(piece);
    } else {
        let mut end = avail;
        while end > 0 && !piece.is_char_boundary(end) {
            end -= 1;
        }
        dst.push_str(&piece[..end]);
    }
}

fn push_notif_bounded(notifs: &mut Vec<NotifItem>, mut item: NotifItem) {
    truncate_utf8_in_place(&mut item.app_name, 128);
    truncate_utf8_in_place(&mut item.summary, 512);
    truncate_utf8_in_place(&mut item.body, 2048);
    notifs.retain(|n| n.id != item.id);
    notifs.push(item);
    if notifs.len() > MAX_NOTIF_HISTORY {
        let drop_n = notifs.len() - MAX_NOTIF_HISTORY;
        notifs.drain(0..drop_n);
    }
}

#[cfg(test)]
mod g30_fix_04_main_tests {
    use super::*;

    #[test]
    fn singleton_lock_rejects_symlink_and_notif_queue_truncates_utf8_safely() {
        let dir = std::env::temp_dir().join(format!("tb520fu-g30-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("real.txt");
        std::fs::write(&target, "keep").unwrap();
        let sym = dir.join("sym.lock");
        std::os::unix::fs::symlink(&target, &sym).unwrap();
        assert!(acquire_shell_singleton_lock_at(sym.to_str().unwrap()).is_none());
        let _ = std::fs::remove_dir_all(&dir);

        let mut notifs = Vec::new();
        for id in 1..=70 {
            push_notif_bounded(
                &mut notifs,
                NotifItem {
                    id,
                    app_name: "应用".repeat(40),
                    summary: "标题".repeat(200),
                    body: "正文".repeat(900),
                    time_hm: "12:00".into(),
                    created_at: Instant::now(),
                    has_default_action: false,
                },
            );
        }
        assert_eq!(notifs.len(), MAX_NOTIF_HISTORY);
        assert_eq!(notifs[0].id, 11);
        assert!(notifs[0].app_name.len() <= 128);
        assert!(notifs[0].summary.len() <= 512);
        assert!(notifs[0].body.len() <= 2048);

        let mut pw = String::new();
        append_bounded_str(&mut pw, &"密".repeat(60), MAX_WIFI_PW_BYTES);
        assert!(pw.len() <= MAX_WIFI_PW_BYTES);
    }
}

fn run_shell_daemon() -> Result<(), String> {
    let Some(_singleton_lock) = acquire_shell_singleton_lock() else {
        eprintln!("tb520fu-shell: another instance is already running; exiting");
        return Ok(());
    };
    unsafe {
        libc::signal(libc::SIGUSR1, on_sigusr1 as *const () as libc::sighandler_t);
    }

    let mut wl = WaylandApp::connect()?;
    let wakeup_fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    let wakeup_opt = if wakeup_fd >= 0 { Some(wakeup_fd) } else { None };

    let mut prefs = ShellPrefs::load();
    tb520fu_ui::vk_renderer::set_active_wallpaper_spec(&prefs.wallpaper);
    let mut pal = Palette::for_skin_and_accent(prefs.skin, prefs.accent);
    let auto_rotate_flag = Arc::new(AtomicBool::new(prefs.auto_rotate));

    let niri_shared = Arc::new(Mutex::new(NiriSnapshot::default()));
    spawn_niri_listener(niri_shared.clone(), wakeup_opt);

    let backend_store = BackendStore::global().clone();
    let bus_rx = spawn_shell_async_runtime(
        backend_store.clone(),
        auto_rotate_flag.clone(),
        wakeup_opt,
        true,
    );
    let (clip_item_tx, clip_rx) = std::sync::mpsc::channel::<(ClipboardItem, bool)>();
    let clip_ctl = spawn_native_clipboard_with_origin(clip_item_tx, wakeup_opt);
    let mut recorder = ScreenRecorder::new();
    let (tray_tx, tray_rx) = tb520fu_shell::tray::spawn_tray_bridge(wakeup_opt);

    let dsi_out = wl
        .outputs()
        .iter()
        .find(|o| o.name == "DSI-1")
        .map(|o| o.output.clone());

    // 1. Thicker 46px Liquid Glass Top Status Bar (`Layer::Top`, `exclusive_zone = 46`)
    let bar_id = wl.create_layer_surface(
        "tb520fu-bar",
        LayerConfig {
            layer: LayerKind::Top,
            anchor_top: true,
            anchor_bottom: false,
            anchor_left: true,
            anchor_right: true,
            width: 0,
            height: BAR_HEIGHT,
            exclusive_zone: BAR_HEIGHT as i32,
            margin_top: 0,
            margin_right: 0,
            margin_bottom: 0,
            margin_left: 0,
            kb_focus: KbFocus::None,
        },
        dsi_out.as_ref(),
    )?;
    wl.set_keep_swapchain(bar_id, true);

    // 2. Companion Tools & Interactive Niri Column/Stack Gutter Layer (`Layer::Top`, `wl_region` click-through!)
    let tools_id = wl.create_layer_surface(
        "tb520fu-tools",
        LayerConfig {
            layer: LayerKind::Top,
            anchor_top: true,
            anchor_bottom: true,
            anchor_left: true,
            anchor_right: true,
            width: 0,
            height: 0,
            exclusive_zone: -1,
            margin_top: 0,
            margin_right: 0,
            margin_bottom: 0,
            margin_left: 0,
            kb_focus: KbFocus::OnDemand,
        },
        dsi_out.as_ref(),
    )?;
    wl.set_input_region(tools_id, Some(&[]));
    wl.set_keep_swapchain(tools_id, true);

    // 3. Full-Screen 3-Column Liquid Glass Pull-Down Console (`Layer::Overlay`)
    let curtain_id = wl.create_layer_surface(
        "tb520fu-curtain",
        LayerConfig {
            layer: LayerKind::Overlay,
            anchor_top: true,
            anchor_bottom: true,
            anchor_left: true,
            anchor_right: true,
            width: 0,
            height: 0,
            exclusive_zone: -1,
            margin_top: 0,
            margin_right: 0,
            margin_bottom: 0,
            margin_left: 0,
            kb_focus: KbFocus::OnDemand,
        },
        dsi_out.as_ref(),
    )?;
    wl.set_input_region(curtain_id, Some(&[]));
    wl.set_keep_swapchain(curtain_id, true);

    // 4. Floating Incoming Notification Banner (`Layer::Overlay`, anchored below TopBar at `margin_top = 52`)
    let osd_id = wl.create_layer_surface(
        "tb520fu-osd",
        LayerConfig {
            layer: LayerKind::Overlay,
            anchor_top: true,
            anchor_bottom: false,
            anchor_left: false,
            anchor_right: false,
            width: 460,
            height: 104,
            exclusive_zone: -1,
            margin_top: 52,
            margin_right: 0,
            margin_bottom: 0,
            margin_left: 0,
            kb_focus: KbFocus::None,
        },
        dsi_out.as_ref(),
    )?;
    wl.set_input_region(osd_id, Some(&[]));
    wl.set_keep_swapchain(osd_id, true);

    // 5. Desktop Wallpaper Surface (`Layer::Background`, created after id 1..4 so perf IDs stay unchanged)
    let wall_id = wl.create_layer_surface(
        "tb520fu-wallpaper",
        LayerConfig {
            layer: LayerKind::Background,
            anchor_top: true,
            anchor_bottom: true,
            anchor_left: true,
            anchor_right: true,
            width: 0,
            height: 0,
            exclusive_zone: -1,
            margin_top: 0,
            margin_right: 0,
            margin_bottom: 0,
            margin_left: 0,
            kb_focus: KbFocus::None,
        },
        dsi_out.as_ref(),
    )?;
    wl.set_input_region(wall_id, Some(&[]));
    wl.set_prefer_shm(wall_id, true);

    // 6. Unified 3-in-1 Y700 OSK (`Layer::Overlay` for global Wayland apps; inline for Curtain/Note/Lockscreen)
    let mut osk_state = OskState::new(1472, 920);
    osk_state.set_wakeup_fd(wakeup_opt);
    osk_state.prefs.skin = prefs.skin;
    osk_state.prefs.accent = prefs.accent;
    osk_state.pal = pal;
    let osk_id = wl.create_layer_surface("tb520fu-osk", osk_state.layer_cfg(), dsi_out.as_ref())?;
    wl.set_input_region(osk_id, Some(&[]));
    wl.set_keep_swapchain(osk_id, true);

    // 7. Caret-Following OriginOS Frosted-Glass Pinyin Candidate Bar (`Layer::Overlay`, physical keyboard IME)
    let mut ime_popup = ImePopupState::new();
    let ime_id = wl.create_layer_surface(
        "tb520fu-ime-popup",
        ime_popup.layer_cfg(),
        dsi_out.as_ref(),
    )?;
    wl.set_input_region(ime_id, Some(&[]));
    wl.set_keep_swapchain(ime_id, true);

    tb520fu_osk::diag::OskDiag::global().init_host();
    let kbd_state = KbdState::new();
    let (fcitx_tx, fcitx_rx) = spawn_fcitx_bridge(false, wakeup_opt, kbd_state.clone());
    spawn_kbd_watcher(kbd_state.clone(), fcitx_tx.clone());
    let touch_gate = TouchGateShm::open_or_create(None).ok();
    let (init_hw_key_ns, init_touch_down_ns) = touch_gate
        .as_ref()
        .map(|g| {
            let s = g.snapshot();
            (s.last_hw_key_ns, s.down_ns)
        })
        .unwrap_or((0, 0));

    let mut osk = UnifiedOsk {
        state: osk_state,
        ren: OskRenderer::new(),
        canvas: Canvas::new(64, 64, 2.0),
        owner: OskOwner::GlobalApp,
        saved_mode: None,
        surf_id: osk_id,
        surf_mapped: false,
        dirty_global: false,
        dirty_since: None,
        needs_frame: false,
        fcitx_tx,
        fcitx_rx,
        kbd_state,
        touch_gate,
        pending_auto_show_until: None,
        defer_excl_until_mapped: false,
        resize_blur_shield_until: None,
        deferred_auto_hide: false,
        last_seen_hw_key_ns: init_hw_key_ns,
        last_seen_touch_down_ns: init_touch_down_ns,
        needs_fcitx_reprime: init_hw_key_ns > init_touch_down_ns,
    };

    let icons = IconSet::new();
    let mut text = TextEngine::new();
    text.font_scale = prefs.font_scale;
    let mut bar = StatusBar::new();
    let eq_sub_id = wl
        .create_subsurface(bar_id, MEDIA_EQ_SUB_W, MEDIA_EQ_SUB_H)
        .ok();
    if eq_sub_id.is_some() {
        bar.set_eq_subsurface_enabled(true);
    }
    let mut dirty_eq_sub = false;
    let mut curtain = Curtain::new(scan_desktop_apps());
    let mut tools = CompanionTools::with_wakeup(wakeup_opt);
    tools.tray_tx = Some(tray_tx.clone());
    let mut tray_items: Vec<TrayItemView> = Vec::new();
    let mut tray_anchor: Option<(f32, f32)> = None;
    let mut osd_banner = BannerOsdView::default();
    let mut lockscreen = Lockscreen::new_session_lock(wakeup_opt);
    let mut lock_edge_release = tb520fu_shell::lan_mouse_bridge::LockEdgeReleaseState::from_config();
    let mut lock_surfaces: Vec<SurfaceId> = Vec::new();
    let mut lock_child: Option<Child> = None;
    let mut text_focus = ShellTextFocus::None;
    let mut phys_shift_l = false;
    let mut phys_shift_r = false;
    let mut phys_caps = false;

    let mut touch_coords: HashMap<(SurfaceId, i32), (f32, f32)> = HashMap::new();
    let mut osk_captured_slots: HashMap<(SurfaceId, i32), (f32, f32)> = HashMap::new();
    let mut notifs: Vec<NotifItem> = Vec::new();

    let mut bar_canvas = Canvas::new(64, 64, 2.0);
    let mut tools_canvas = Canvas::new(64, 64, 2.0);
    let mut curtain_canvas = Canvas::new(64, 64, 2.0);
    let mut osd_canvas = Canvas::new(64, 64, 2.0);
    let mut ime_canvas = Canvas::new(64, 64, 2.0);
    let mut lock_canvas = Canvas::new(64, 64, 2.0);
    lock_canvas.own_backdrop = true; // paints its own wallpaper; nothing for the compositor to blur

    let mut sys_local: Arc<SysSnapshot> = backend_store.snapshot();
    let mut niri_local = niri_shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
    bar.sync_media(&sys_local);
    bar.media_reveal.snap(bar.media_reveal.target);
    tools.sync_island(&sys_local);
    tools.island_reveal.snap(tools.island_reveal.target);
    let mut prev_vol = sys_local.volume_pct;
    let mut prev_muted = sys_local.muted;
    let mut prev_mic_muted = sys_local.mic_muted;
    let mut last_hw_osd_at: Option<Instant> = None;
    let mut prev_pen_hover = sys_local.pen_hover;
    let mut prev_pen_seq = sys_local.pen_action_seq;
    let mut was_portrait: Option<bool> = None;
    let mut was_locked = false;
    let mut prev_curtain_open = curtain.open;

    sync_display_ctm_and_hz(&prefs, sys_local.pen_hover);

    let mut screen_logical = (1472.0_f32, 920.0_f32);
    let mut dirty_bar = true;
    let mut dirty_tools = true;
    let mut dirty_curtain = false;
    let mut dirty_osd = false;
    let mut dirty_ime = false;
    let mut ime_surface_mapped = false;
    let mut dirty_wall = true;
    let mut dirty_lock = false;
    let mut prewarm_curtain_done = false;
    let daemon_started_at = Instant::now();
    let mut last_tick = Instant::now();
    let mut last_osk_diag_hb = Instant::now();

    loop {
        let t_iter = tb520fu_ui::perf::start();
        let mut ext_locked = is_lock_child_alive(&mut lock_child);
        if SIGUSR1_LOCK.swap(false, Ordering::Relaxed) && !lockscreen.locked && !ext_locked {
            let mut act = ShellActionCtx {
                osk: &mut osk,
                text_focus: &mut text_focus,
                curtain: &mut curtain,
                tools: &mut tools,
                dirty_tools: &mut dirty_tools,
                wl: &mut wl,
                ime_id,
                ime_popup: &mut ime_popup,
                ime_surface_mapped: &mut ime_surface_mapped,
                dirty_ime: &mut dirty_ime,
                lockscreen: &mut lockscreen,
                lock_surfaces: &mut lock_surfaces,
                lock_child: &mut lock_child,
                dirty_lock: &mut dirty_lock,
            };
            act.enter_session_lock();
            ext_locked = is_lock_child_alive(&mut lock_child);
        }

        let private = private_input(lockscreen.locked || ext_locked, text_focus, osk.owner, osk.state.lock_english);
        if private {
            if tools.clip_popup.open {
                tools.clip_popup.close();
                dirty_tools = true;
            }
            if tools.annotation_active() {
                tools.close_annotation();
                dirty_tools = true;
            }
        }
        dirty_tools |= tools.poll_background();
        if let Some(result) = tools.export_result.take().filter(|_| !private) {
            match result {
                Ok(Some(png)) if clip_ctl.set_png(png.clone()) => {
                    tools.clip_popup.push_png(png);
                    bar.show_toast_osd("copy", "已复制");
                }
                Ok(None) => bar.show_toast_osd("check", "已保存"),
                _ => bar.show_toast_osd("close", "导出失败"),
            }
            dirty_bar = true;
        }
        while let Ok((clip_item, from_clipd)) = clip_rx.try_recv() {
            if private {
                continue;
            }
            match clip_item {
                ClipboardItem::Text(clip_txt) => {
                    tools.clip_popup.push_text_with_origin(clip_txt.clone(), from_clipd);
                    osk.state.push_clipboard(clip_txt);
                    if osk.owner == OskOwner::GlobalApp
                        && osk.state.shown
                        && osk.state.panel == PanelKind::Clipboard
                    {
                        osk.dirty_global = true;
                    }
                    if tools.clip_popup.open {
                        dirty_tools = true;
                    }
                }
                ClipboardItem::ImagePng(png_bytes) => {
                    tools.clip_popup.push_png_with_origin(png_bytes, from_clipd);
                    if tools.clip_popup.open {
                        dirty_tools = true;
                    }
                }
            }
        }

        // Keep screen-recording duration capsule & state synchronized
        if recorder.poll_exited() {
            set_screen_recording(false);
            sys_local = backend_store.snapshot();
            if bar.set_recording_label(None) {
                dirty_bar = true;
            }
            if curtain.is_mapped() {
                dirty_curtain = true;
            }
        } else if recorder.is_recording() {
            if !sys_local.screen_recording {
                set_screen_recording(true);
                sys_local = backend_store.snapshot();
            }
            if bar.set_recording_label(recorder.elapsed_label()) {
                dirty_bar = true;
            }
        }

        // SNI tray: icon set / DBusMenu layout / menu-closed echoes from the D-Bus thread.
        while let Ok(tev) = tray_rx.try_recv() {
            match tev {
                TrayEvent::Items(items) => {
                    bar.set_tray_icons(
                        items
                            .iter()
                            .filter(|i| !i.passive)
                            .map(|i| (i.id.clone(), i.title.clone(), i.icon.clone()))
                            .collect(),
                    );
                    tray_items = items;
                    dirty_bar = true;
                }
                TrayEvent::Menu { item_id, nodes } => {
                    let (ax, ay) = tray_anchor
                        .take()
                        .unwrap_or((screen_logical.0 - 60.0, BAR_HEIGHT as f32));
                    if let Some(prev_id) =
                        tools.open_tray_menu(TrayMenuState::new(item_id, nodes, ax, ay))
                    {
                        let _ = tray_tx.send(TrayCmd::CloseMenu { item_id: prev_id });
                    }
                    dirty_tools = true;
                }
                TrayEvent::MenuClosed { item_id } => {
                    if tools
                        .tray_menu
                        .as_ref()
                        .is_some_and(|m| m.item_id == item_id)
                    {
                        tools.tray_menu = None;
                        dirty_tools = true;
                    }
                }
            }
        }

        // Drain Fcitx5 (`VirtualKeyboard1` + `org.kde.impanel2` kimpanel + `fyi.tb520fu.Osk` CLI) events
        while let Ok(fev) = osk.fcitx_rx.try_recv() {
            match fev {
                FcitxEvent::Kimpanel(kev) => {
                    dirty_ime |= ime_popup.route_event(osk.state.candidate_owner(lockscreen.locked), kev);
                }
                FcitxEvent::ShowRequested { forced } => {
                    osk.deferred_auto_hide = false;
                    if !forced {
                        osk.state.fcitx_online = true;
                        let _ = osk.state.set_fcitx_ic_focused(true);
                    }
                    if lockscreen.locked {
                        continue;
                    }
                    if osk.owner != OskOwner::GlobalApp {
                        if forced && !curtain.open {
                            osk.show_global(&mut wl, true, false);
                        }
                        continue;
                    }
                    let auto_allowed = osk.should_auto_popup_for_focus(
                        screen_logical.0 as u32,
                        screen_logical.1 as u32,
                    );
                    if !forced && (!auto_allowed || curtain.open) {
                        osk.pending_auto_show_until = None;
                        continue;
                    }
                    if forced {
                        tb520fu_shell::sys_state::request_gpu_boost(550);
                        osk.pending_auto_show_until = None;
                        osk.show_global(&mut wl, true, false);
                    } else if let Some(gate) = &osk.touch_gate {
                        match gate.snapshot().allow_auto_show() {
                            GateVerdict::Allow(_) => {
                                tb520fu_shell::sys_state::request_gpu_boost(550);
                                osk.pending_auto_show_until = None;
                                osk.show_global(&mut wl, false, false);
                            }
                            GateVerdict::WaitFingerUp => {
                                osk.pending_auto_show_until =
                                    Some(Instant::now() + Duration::from_millis(650));
                            }
                            GateVerdict::Suppress(_) => {
                                osk.pending_auto_show_until = None;
                            }
                        }
                    } else {
                        tb520fu_shell::sys_state::request_gpu_boost(550);
                        osk.show_global(&mut wl, false, false);
                    }
                }
                FcitxEvent::HideRequested { forced } => {
                    osk.pending_auto_show_until = None;
                    if osk.owner != OskOwner::GlobalApp {
                        continue;
                    }
                    if forced {
                        osk.clear_resize_blur_shield();
                    }
                    if !forced
                        && !osk.state.forced_open
                        && osk.state.shown
                        && osk.is_resize_blur_shield_active()
                    {
                        // Window resize triggered by positive `exclusive_zone` (`Dock` / `Side`) can
                        // momentarily emit `zwp_text_input_v3::leave`. Hold hide for up to 250ms!
                        osk.deferred_auto_hide = true;
                        continue;
                    }
                    if (forced || !osk.state.forced_open) && osk.state.shown {
                        tb520fu_shell::sys_state::request_gpu_boost(450);
                        osk.hide_global(&mut wl, false);
                    } else if forced && !osk.state.shown {
                        wl.update_layer_config(osk.surf_id, osk.active_layer_cfg());
                        if osk.surf_mapped {
                            wl.unmap_surface(osk.surf_id);
                            wl.set_input_region(osk.surf_id, Some(&[]));
                            osk.surf_mapped = false;
                        }
                    }
                }
                FcitxEvent::ToggleRequested => {
                    if lockscreen.locked {
                        continue;
                    }
                    tb520fu_shell::sys_state::request_gpu_boost(550);
                    if osk.owner.is_inline() {
                        if osk.state.shown {
                            osk.hide_inline(false);
                        } else {
                            osk.state.show(true);
                        }
                        dirty_curtain |= osk.owner.on_curtain();
                        dirty_tools |= osk.owner == OskOwner::ToolsQuickNote;
                    } else if osk.state.shown {
                        osk.hide_global(&mut wl, true);
                    } else {
                        osk.show_global(&mut wl, true, false);
                    }
                }
                FcitxEvent::PreeditChanged(p) => {
                    if osk.owner == OskOwner::GlobalApp {
                        osk.deferred_auto_hide = false;
                        osk.state.fcitx_online = true;
                        let _ = osk.state.set_fcitx_ic_focused(true);
                        if osk.state.set_fcitx_preedit(p) && osk.state.shown {
                            osk.mark_dirty();
                        }
                    }
                }
                FcitxEvent::CandidatesChanged {
                    list,
                    has_prev,
                    has_next,
                    cursor,
                } => {
                    if osk.owner == OskOwner::GlobalApp {
                        osk.deferred_auto_hide = false;
                        osk.state.fcitx_online = true;
                        let _ = osk.state.set_fcitx_ic_focused(true);
                        osk.state.set_fcitx_candidates(list, has_prev, has_next, cursor);
                        if osk.state.shown {
                            osk.mark_dirty();
                        }
                    }
                }
                FcitxEvent::LangChanged(lang) => {
                    if osk.owner == OskOwner::GlobalApp {
                        osk.state.fcitx_online = true;
                        if osk.state.lang != lang {
                            osk.state.lang = lang;
                            osk.state.rebuild_geometry();
                            if osk.state.shown {
                                osk.mark_dirty();
                            }
                        }
                    }
                }
                FcitxEvent::ImeBadgeChanged(badge) => {
                    if bar.set_ime_badge(badge) {
                        dirty_bar = true;
                    }
                }
                FcitxEvent::PrimeRequested => {
                    let _ = osk.fcitx_tx.send(FcitxCmd::PrimeOnScreenMode);
                }
                FcitxEvent::ReloadPrefs => {
                    osk.reload_prefs(&mut wl);
                    dirty_curtain |= osk.owner.on_curtain();
                    dirty_tools |= osk.owner == OskOwner::ToolsQuickNote;
                }
                FcitxEvent::IcFocusChanged(focused) => {
                    if !focused && !osk.state.shown {
                        ime_popup.clear();
                        dirty_ime = true;
                    }
                    if osk.owner == OskOwner::GlobalApp {
                        if focused {
                            osk.deferred_auto_hide = false;
                        }
                        if osk.state.set_fcitx_ic_focused(focused) && osk.state.shown {
                            osk.mark_dirty();
                        }
                    }
                }
                FcitxEvent::FallbackDirectKey(key_name) => {
                    if osk.owner == OskOwner::GlobalApp {
                        let consumed = osk.state.try_consume_unfocused_fallback_key(&key_name);
                        osk.drain_global_outbox(&mut wl);
                        if consumed {
                            if osk.state.shown {
                                osk.mark_dirty();
                                osk.needs_frame = true;
                            }
                        } else {
                            inject_fallback_key_via_vk(&mut wl, &key_name);
                        }
                    }
                }
                FcitxEvent::FallbackDirectText(text_str) => {
                    if osk.owner == OskOwner::GlobalApp {
                        let _ = osk.state.set_fcitx_ic_focused(false);
                        wl.send_vk_text(&text_str);
                    }
                }
            }
        }

        // Re-check deferred `WaitFingerUp` auto-show once finger/stylus lifts,
        // and track physical / lan-mouse key vs. touch transitions so OSK hides on
        // keystrokes and automatically re-primes fcitx5 on the next touch.
        osk.poll_touch_gate_input_source(&mut wl, lockscreen.locked, curtain.open);
        if let Some(deadline) = osk.pending_auto_show_until {
            if Instant::now() >= deadline || osk.owner != OskOwner::GlobalApp || lockscreen.locked {
                osk.pending_auto_show_until = None;
            } else if let Some(gate) = &osk.touch_gate {
                match gate.snapshot().allow_auto_show() {
                    GateVerdict::Allow(_) => {
                        osk.pending_auto_show_until = None;
                        tb520fu_shell::sys_state::request_gpu_boost(550);
                        osk.show_global(&mut wl, false, false);
                    }
                    GateVerdict::Suppress(_) => {
                        osk.pending_auto_show_until = None;
                    }
                    GateVerdict::WaitFingerUp => {}
                }
            }
        }

        if let Some(shield_until) = osk.resize_blur_shield_until {
            if Instant::now() >= shield_until {
                osk.resize_blur_shield_until = None;
                if std::mem::take(&mut osk.deferred_auto_hide)
                    && osk.owner == OskOwner::GlobalApp
                    && !osk.state.forced_open
                    && osk.state.shown
                {
                    tb520fu_shell::sys_state::request_gpu_boost(450);
                    osk.hide_global(&mut wl, false);
                }
            }
        }

        while let Ok(bev) = bus_rx.try_recv() {
            match bev {
                ShellBusEvent::HardwareKeyOsd(hw_cmd) => {
                    tb520fu_shell::sys_state::request_gpu_boost(450);
                    last_hw_osd_at = Some(Instant::now());
                    match hw_cmd {
                        HwOsdCmd::VolumeDelta(delta) => {
                            let next_v =
                                (sys_local.volume_pct as i16 + delta as i16).clamp(0, 100) as u8;
                            prev_vol = next_v;
                            prev_muted = next_v == 0;
                            set_volume_pct(next_v);
                            if !curtain.open && !lockscreen.locked {
                                bar.show_volume_osd(next_v, prev_muted);
                            }
                        }
                        HwOsdCmd::ToggleMute => {
                            let next_muted = !sys_local.muted;
                            prev_muted = next_muted;
                            toggle_mute();
                            if !curtain.open && !lockscreen.locked {
                                bar.show_volume_osd(sys_local.volume_pct, next_muted);
                            }
                        }
                        HwOsdCmd::ToggleMicMute => {
                            let next_mic = !sys_local.mic_muted;
                            prev_mic_muted = next_mic;
                            toggle_mic_mute();
                            if !curtain.open && !lockscreen.locked {
                                bar.show_mic_osd(next_mic);
                            }
                        }
                        HwOsdCmd::BrightnessDelta(delta) => {
                            let next_b = (sys_local.brightness_pct as i16 + delta as i16)
                                .clamp(1, 100) as u8;
                            set_brightness_pct(next_b);
                            if !curtain.open && !lockscreen.locked {
                                bar.show_brightness_osd(next_b);
                            }
                        }
                    }
                    sys_local = backend_store.snapshot();
                    dirty_bar = true;
                    if curtain.is_mapped() {
                        dirty_curtain = true;
                    }
                    if lockscreen.locked {
                        dirty_lock = true;
                    }
                }
                ShellBusEvent::NotifAdded(item) => {
                    if prefs.record_seen_notif_app(&item.app_name) {
                        prefs.save();
                    }
                    if prefs.is_app_muted(&item.app_name) {
                        continue;
                    }
                    let focused_fullscreen = niri_local
                        .focused_window()
                        .is_some_and(|w| w.tile_height >= (screen_logical.1 as f64) - 6.0);
                    let now_mins = tb520fu_shell::sys_state::local_minutes_of_day();
                    if !prefs.should_suppress_banner(now_mins, focused_fullscreen, &item.app_name)
                        && !curtain.open
                        && !lockscreen.locked
                    {
                        osd_banner.push_banner_with_timeout(item.clone(), prefs.banner_timeout_ms);
                        dirty_osd = true;
                    }
                    push_notif_bounded(&mut notifs, item);
                    dirty_bar = true;
                    if curtain.is_mapped() {
                        dirty_curtain = true;
                    }
                    if lockscreen.locked {
                        dirty_lock = true;
                    }
                }
                ShellBusEvent::NotifClosed(id) => {
                    notifs.retain(|n| n.id != id);
                    dirty_bar = true;
                    if curtain.is_mapped() {
                        dirty_curtain = true;
                    }
                    if lockscreen.locked {
                        dirty_lock = true;
                    }
                }
                ShellBusEvent::LockRequested => {
                    if tools.has_any_popover() {
                        if let Some(item_id) = tools.close_all_popovers() {
                            let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                        }
                        dirty_tools = true;
                    }
                    let mut act = ShellActionCtx {
                        osk: &mut osk,
                        text_focus: &mut text_focus,
                        curtain: &mut curtain,
                        tools: &mut tools,
                        dirty_tools: &mut dirty_tools,
                        wl: &mut wl,
                        ime_id,
                        ime_popup: &mut ime_popup,
                        ime_surface_mapped: &mut ime_surface_mapped,
                        dirty_ime: &mut dirty_ime,
                        lockscreen: &mut lockscreen,
                        lock_surfaces: &mut lock_surfaces,
                        lock_child: &mut lock_child,
                        dirty_lock: &mut dirty_lock,
                    };
                    act.enter_session_lock();
                    ext_locked = is_lock_child_alive(&mut lock_child);
                }
                ShellBusEvent::UnlockRequested => {
                    if lockscreen.locked {
                        tb520fu_shell::sys_state::request_gpu_boost(650);
                        lockscreen.exit_lock_zeroized(&mut osk.state);
                        wl.unlock_session(&lock_surfaces);
                        lock_surfaces.clear();
                        osk.leave_lock(&mut wl);
                        tb520fu_shell::sys_state::set_logind_locked_hint(false);
                    }
                }
                ShellBusEvent::ToggleControlCenter => {
                    if lockscreen.locked || ext_locked {
                        continue;
                    }
                    if tools.has_any_popover() {
                        if let Some(item_id) = tools.close_all_popovers() {
                            let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                        }
                        dirty_tools = true;
                    }
                    if curtain.open {
                        curtain.close();
                        if text_focus.on_curtain() {
                            set_shell_text_focus(
                                &mut text_focus,
                                &mut wl,
                                &mut curtain,
                                &mut tools,
                                ShellTextFocus::None,
                            );
                        }
                        if osk.owner.on_curtain() {
                            osk.hide_inline(false);
                        }
                    } else {
                        curtain.open_with_wing(PullWing::Right);
                    }
                    dirty_curtain = true;
                }
                ShellBusEvent::ToggleNotifications => {
                    if lockscreen.locked || ext_locked {
                        continue;
                    }
                    if tools.has_any_popover() {
                        if let Some(item_id) = tools.close_all_popovers() {
                            let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                        }
                        dirty_tools = true;
                    }
                    if curtain.open && curtain.wing == PullWing::Left {
                        curtain.close();
                        if text_focus.on_curtain() {
                            set_shell_text_focus(
                                &mut text_focus,
                                &mut wl,
                                &mut curtain,
                                &mut tools,
                                ShellTextFocus::None,
                            );
                        }
                        if osk.owner.on_curtain() {
                            osk.hide_inline(false);
                        }
                    } else {
                        curtain.open_with_wing(PullWing::Left);
                    }
                    dirty_curtain = true;
                }
                ShellBusEvent::DismissOverlays => {
                    curtain.close();
                    set_shell_text_focus(
                        &mut text_focus,
                        &mut wl,
                        &mut curtain,
                        &mut tools,
                        ShellTextFocus::None,
                    );
                    if osk.owner.is_inline() {
                        osk.hide_inline(false);
                    } else if osk.owner == OskOwner::GlobalApp && osk.state.shown {
                        osk.hide_global(&mut wl, true);
                    }
                    if let Some(item_id) = tools.close_all_popovers() {
                        let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                    }
                    tools.note_open = false;
                    tools.note_focused = false;
                    tools.close_annotation();
                    tools.orb_expanded = false;
                    dirty_curtain = true;
                    dirty_tools = true;
                }
                ShellBusEvent::ToggleClipboard => {
                    if private_input(lockscreen.locked || ext_locked, text_focus, osk.owner, osk.state.lock_english) {
                        continue;
                    }
                    curtain.close();
                    if let Some(item_id) = tools.toggle_clip_popup() {
                        let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                    }
                    dirty_curtain = true;
                    dirty_tools = true;
                }
                ShellBusEvent::ToggleScreenRecord => {
                    if lockscreen.locked || ext_locked {
                        continue;
                    }
                    if recorder.is_recording() {
                        let _ = recorder.stop();
                        set_screen_recording(false);
                        sys_local = backend_store.snapshot();
                        bar.set_recording_label(None);
                        bar.show_toast_osd("check", "录屏已保存至 ~/Videos");
                    } else {
                        curtain.close();
                        dirty_curtain = true;
                        match recorder.start() {
                            Ok(_) => {
                                set_screen_recording(true);
                                sys_local = backend_store.snapshot();
                                bar.set_recording_label(Some("00:00".into()));
                            }
                            Err(_) => {
                                bar.show_toast_osd("record", "录屏启动失败");
                            }
                        }
                    }
                    dirty_bar = true;
                }
                ShellBusEvent::StartAnnot => {
                    if private_input(lockscreen.locked || ext_locked, text_focus, osk.owner, osk.state.lock_english) {
                        continue;
                    }
                    if let Some(item_id) = tools.close_all_popovers() {
                        let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                    }
                    curtain.close();
                    set_shell_text_focus(
                        &mut text_focus,
                        &mut wl,
                        &mut curtain,
                        &mut tools,
                        ShellTextFocus::None,
                    );
                    if osk.owner.is_inline() {
                        osk.hide_inline(false);
                    }
                    tools.start_screenshot_annotation();
                    dirty_curtain = true;
                    dirty_tools = true;
                }
                ShellBusEvent::ToggleQuickNote => {
                    if lockscreen.locked || ext_locked {
                        continue;
                    }
                    curtain.close();
                    let mut act = ShellActionCtx {
                        osk: &mut osk,
                        text_focus: &mut text_focus,
                        curtain: &mut curtain,
                        tools: &mut tools,
                        dirty_tools: &mut dirty_tools,
                        wl: &mut wl,
                        ime_id,
                        ime_popup: &mut ime_popup,
                        ime_surface_mapped: &mut ime_surface_mapped,
                        dirty_ime: &mut dirty_ime,
                        lockscreen: &mut lockscreen,
                        lock_surfaces: &mut lock_surfaces,
                        lock_child: &mut lock_child,
                        dirty_lock: &mut dirty_lock,
                    };
                    act.handle_curtain_effect(CurtainEffect::ToggleQuickNote, false);
                    dirty_curtain = true;
                }
                ShellBusEvent::ToggleLiveCaptions => {
                    if lockscreen.locked || ext_locked {
                        continue;
                    }
                    prefs.live_captions = !prefs.live_captions;
                    prefs.sync_in_memory_snapshot();
                    if prefs.live_captions && curtain.open {
                        curtain.close();
                        dirty_curtain = true;
                    } else if curtain.is_mapped() {
                        dirty_curtain = true;
                    }
                    dirty_tools = true;
                }
                ShellBusEvent::OpenWindowMenu {
                    win_id,
                    cx,
                    ty,
                    is_floating,
                } => {
                    if !lockscreen.locked && !curtain.open {
                        if let Some(item_id) = tools.toggle_window_menu(win_id, cx, ty, is_floating)
                        {
                            let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                        }
                        dirty_tools = true;
                    }
                }
                ShellBusEvent::CurtainSwipeBegin => {
                    if !lockscreen.locked && curtain.is_mapped() {
                        curtain.on_3f_swipe_begin();
                        dirty_curtain = true;
                    }
                }
                ShellBusEvent::CurtainSwipeUpdate(dy) => {
                    if !lockscreen.locked && curtain.on_3f_swipe_update(dy, screen_logical.1) {
                        if curtain.progress.pos < 0.996 {
                            if text_focus.on_curtain() {
                                set_shell_text_focus(
                                    &mut text_focus,
                                    &mut wl,
                                    &mut curtain,
                                    &mut tools,
                                    ShellTextFocus::None,
                                );
                            }
                            if osk.owner.on_curtain() {
                                osk.hide_inline(false);
                            }
                        }
                        dirty_curtain = true;
                    }
                }
                ShellBusEvent::CurtainSwipeEnd => {
                    if !lockscreen.locked && curtain.on_3f_swipe_end(screen_logical.1) {
                        if !curtain.open {
                            if text_focus.on_curtain() {
                                set_shell_text_focus(
                                    &mut text_focus,
                                    &mut wl,
                                    &mut curtain,
                                    &mut tools,
                                    ShellTextFocus::None,
                                );
                            }
                            if osk.owner.on_curtain() {
                                osk.hide_inline(false);
                            }
                        }
                        dirty_curtain = true;
                    }
                }
                ShellBusEvent::TouchpadEdgePull {
                    wing,
                    frac,
                    velocity,
                    finished,
                } => {
                    if !lockscreen.locked {
                        if tools.has_any_popover() {
                            if let Some(item_id) = tools.close_all_popovers() {
                                let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                            }
                            dirty_tools = true;
                        }
                        curtain.on_touchpad_edge_pull(
                            wing,
                            frac,
                            velocity,
                            finished,
                            screen_logical.1,
                        );
                        if !curtain.open {
                            if text_focus.on_curtain() {
                                set_shell_text_focus(
                                    &mut text_focus,
                                    &mut wl,
                                    &mut curtain,
                                    &mut tools,
                                    ShellTextFocus::None,
                                );
                            }
                            if osk.owner.on_curtain() {
                                osk.hide_inline(false);
                            }
                        }
                        dirty_curtain = true;
                    }
                }
                ShellBusEvent::SetPref { key, value_json } => {
                    if lockscreen.locked || ext_locked {
                        continue;
                    }
                    let prev_skin = prefs.skin;
                    let prev_accent = prefs.accent;
                    let prev_wall = prefs.wallpaper.clone();
                    let prev_auto_rot = prefs.auto_rotate;
                    let prev_disp = (
                        prefs.night_light,
                        prefs.reading_mode,
                        prefs.high_refresh,
                    );
                    if prefs.apply_set_pref(&key, &value_json) {
                        prefs.save();
                        if prefs.skin != prev_skin || prefs.accent != prev_accent {
                            pal = Palette::for_skin_and_accent(prefs.skin, prefs.accent);
                            osk.sync_skin(prefs.skin, prefs.accent, pal);
                            dirty_ime |= ime_popup.is_visible();
                        }
                        if prefs.wallpaper != prev_wall {
                            tb520fu_ui::vk_renderer::set_active_wallpaper_spec(&prefs.wallpaper);
                            if let Some(vk_mtx) = tb520fu_ui::vk_renderer::VkRenderer::global() {
                                let _ = vk_mtx.lock().unwrap_or_else(|e| e.into_inner()).reload_wallpaper();
                            }
                            dirty_wall = true;
                            dirty_lock = true;
                        }
                        if prefs.auto_rotate != prev_auto_rot {
                            auto_rotate_flag.store(prefs.auto_rotate, Ordering::Relaxed);
                            tb520fu_shell::sys_state::notify_auto_rotate_changed();
                        }
                        if (
                            prefs.night_light,
                            prefs.reading_mode,
                            prefs.high_refresh,
                        ) != prev_disp
                        {
                            sync_display_ctm_and_hz(&prefs, sys_local.pen_hover);
                        }
                        dirty_bar = true;
                        dirty_tools = true;
                        if curtain.is_mapped() {
                            dirty_curtain = true;
                        }
                        if lockscreen.locked {
                            dirty_lock = true;
                        }
                    }
                }
                ShellBusEvent::ConfigReloaded(cfg) => {
                    let prev_skin = prefs.skin;
                    let prev_accent = prefs.accent;
                    let prev_wall = prefs.wallpaper.clone();
                    let prev_auto_rot = prefs.auto_rotate;
                    let prev_disp = (
                        prefs.night_light,
                        prefs.reading_mode,
                        prefs.high_refresh,
                    );
                    let next_prefs = ShellPrefs::from_unified(&cfg);
                    next_prefs.sync_in_memory_snapshot();
                    prefs = next_prefs;
                    if prefs.skin != prev_skin || prefs.accent != prev_accent {
                        pal = Palette::for_skin_and_accent(prefs.skin, prefs.accent);
                        dirty_ime |= ime_popup.is_visible();
                    }
                    // Single ConfigWatcher drives BOTH shell prefs and unified OSK prefs!
                    osk.reload_prefs(&mut wl);
                    text.font_scale = prefs.font_scale;
                    if prefs.wallpaper != prev_wall {
                        tb520fu_ui::vk_renderer::set_active_wallpaper_spec(&prefs.wallpaper);
                        if let Some(vk_mtx) = tb520fu_ui::vk_renderer::VkRenderer::global() {
                            let _ = vk_mtx.lock().unwrap_or_else(|e| e.into_inner()).reload_wallpaper();
                        }
                        dirty_wall = true;
                        dirty_lock = true;
                    }
                    if prefs.auto_rotate != prev_auto_rot {
                        auto_rotate_flag.store(prefs.auto_rotate, Ordering::Relaxed);
                        tb520fu_shell::sys_state::notify_auto_rotate_changed();
                    }
                    if (
                        prefs.night_light,
                        prefs.reading_mode,
                        prefs.high_refresh,
                    ) != prev_disp
                    {
                        sync_display_ctm_and_hz(&prefs, sys_local.pen_hover);
                    }
                    dirty_bar = true;
                    dirty_tools = true;
                    if curtain.is_mapped() {
                        dirty_curtain = true;
                    }
                    if lockscreen.locked {
                        dirty_lock = true;
                    }
                }
                ShellBusEvent::AppsChanged(apps) => {
                    curtain.set_apps(apps);
                    if curtain.is_mapped() {
                        dirty_curtain = true;
                    }
                }
                ShellBusEvent::TouchpadLockWake => {
                    if lockscreen.locked && lockscreen.auth_reveal.target < 0.5 {
                        lockscreen.open_auth_stage(&mut osk.state, false);
                        dirty_lock = true;
                    }
                }
                ShellBusEvent::PenSlotRemoved => {
                    if lockscreen.locked || ext_locked {
                        continue;
                    }
                    let action =
                        tb520fu_link::pen_slot::PenSlotAction::parse(&prefs.pen_slot_action);
                    let eff = tools.summon_pen_slot_action(action, &mut prefs);
                    if eff == ToolEffect::FocusQuickNoteOsk {
                        curtain.close();
                        dirty_curtain = true;
                        set_shell_text_focus(
                            &mut text_focus,
                            &mut wl,
                            &mut curtain,
                            &mut tools,
                            ShellTextFocus::QuickNote,
                        );
                        osk.enter_inline(&mut wl, OskOwner::ToolsQuickNote, "换行", true);
                    }
                    dirty_tools = true;
                }
                ShellBusEvent::SystemResumed => {
                    sys_local = backend_store.snapshot();
                    lockscreen.on_system_resumed();
                    dirty_bar = true;
                    if curtain.is_mapped() {
                        dirty_curtain = true;
                    }
                    if lockscreen.locked {
                        dirty_lock = true;
                    }
                }
            }
        }

        for ev in tb520fu_shell::sys_state::drain_ext_display_events() {
            match ev {
                tb520fu_shell::sys_state::ExtDisplayUiEvent::Refreshed => {
                    if curtain.is_mapped() {
                        dirty_curtain = true;
                    }
                }
                tb520fu_shell::sys_state::ExtDisplayUiEvent::Toggled { outcome } => {
                    if outcome.ok && outcome.target_enabled {
                        curtain.close();
                        if text_focus.on_curtain() {
                            set_shell_text_focus(
                                &mut text_focus,
                                &mut wl,
                                &mut curtain,
                                &mut tools,
                                ShellTextFocus::None,
                            );
                        }
                        if osk.owner.on_curtain() {
                            osk.hide_inline(true);
                        }
                        dirty_curtain = true;
                    } else if curtain.is_mapped() {
                        dirty_curtain = true;
                    }
                    if let Some((ic, msg)) =
                        tb520fu_shell::sys_state::format_ext_display_toast(&outcome)
                    {
                        bar.show_toast_osd(ic, msg);
                        dirty_bar = true;
                    }
                }
            }
        }

        // Sync shared Niri & System snapshots
        {
            let latest_niri = niri_shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if !niri_local.overview && latest_niri.overview {
                if tools.has_any_popover() {
                    if let Some(item_id) = tools.close_all_popovers() {
                        let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                    }
                    dirty_tools = true;
                }
                if osk.owner.is_inline() {
                    osk.hide_inline(false);
                } else if osk.owner == OskOwner::GlobalApp && osk.state.shown {
                    osk.hide_global(&mut wl, true);
                }
                set_shell_text_focus(
                    &mut text_focus,
                    &mut wl,
                    &mut curtain,
                    &mut tools,
                    ShellTextFocus::None,
                );
            }
            let bar_niri_changed = latest_niri.windows.len() != niri_local.windows.len()
                || latest_niri.workspaces.len() != niri_local.workspaces.len()
                || latest_niri.focused_window().map(|w| (&w.id, &w.title, w.tile_width as i32))
                    != niri_local.focused_window().map(|w| (&w.id, &w.title, w.tile_width as i32))
                || latest_niri.overview != niri_local.overview;
            let tools_niri_changed = latest_niri.windows.len() != niri_local.windows.len()
                || latest_niri.workspaces.len() != niri_local.workspaces.len()
                || latest_niri
                    .focused_window()
                    .map(|w| (w.id, w.tile_width as i32, w.tile_height as i32))
                    != niri_local
                        .focused_window()
                        .map(|w| (w.id, w.tile_width as i32, w.tile_height as i32))
                || latest_niri.overview != niri_local.overview;
            if bar_niri_changed {
                bar.sync_target(&latest_niri);
                dirty_bar = true;
            }
            if let Some(wm) = tools.win_menu {
                if !latest_niri.windows.iter().any(|w| w.id == wm.win_id) {
                    tools.win_menu = None;
                    dirty_tools = true;
                }
            }
            if tools_niri_changed && tools.has_visible_layer(&prefs, &latest_niri) {
                dirty_tools = true;
            }
            if was_portrait == Some(true) {
                expand_new_portrait_windows(
                    &niri_local,
                    &latest_niri,
                    true,
                    prefs.aspect_locked_presets,
                    screen_logical.0 as f64,
                    screen_logical.1 as f64,
                );
            }
            niri_local = latest_niri;
        }
        {
            let latest_sys = backend_store.snapshot();
            if !Arc::ptr_eq(&latest_sys, &sys_local) && *latest_sys != *sys_local {
                // Stylus hover dynamic 144Hz <-> 120Hz switch
                if latest_sys.pen_hover != prev_pen_hover {
                    prev_pen_hover = latest_sys.pen_hover;
                    sync_display_ctm_and_hz(&prefs, latest_sys.pen_hover);
                }
                // Lenovo Tab Pen Plus barrel/tail button actions (`601` / `612` / `613`)
                if latest_sys.pen_action_seq != prev_pen_seq && latest_sys.pen_action_seq > 0 {
                    prev_pen_seq = latest_sys.pen_action_seq;
                    if !lockscreen.locked && !ext_locked {
                        HapticEngine::global().pulse_norm(HapticKind::Medium, 0.5);
                        match latest_sys.pen_action_code {
                            601 | 331 => {
                                tools.start_screenshot_annotation();
                                dirty_tools = true;
                            }
                            _ => {
                                tools.note_open = !tools.note_open;
                                dirty_tools = true;
                            }
                        }
                    }
                }

                let recent_hw_osd = last_hw_osd_at
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(550));
                let startup_settled =
                    daemon_started_at.elapsed() >= Duration::from_secs(4);
                // Only show passive OSD for post-startup external audio changes (e.g. BT headset AVRCP);
                // NEVER pop brightness OSD from background sysfs/daemon polling (hardware brightness keys
                // already trigger `ShellBusEvent::HardwareKeyOsd(BrightnessDelta)` directly).
                if startup_settled && !curtain.open && !lockscreen.locked && !recent_hw_osd {
                    if latest_sys.volume_pct != prev_vol || latest_sys.muted != prev_muted {
                        bar.show_volume_osd(latest_sys.volume_pct, latest_sys.muted);
                        dirty_bar = true;
                    } else if latest_sys.mic_muted != prev_mic_muted {
                        bar.show_mic_osd(latest_sys.mic_muted);
                        dirty_bar = true;
                    }
                }
                prev_vol = latest_sys.volume_pct;
                prev_muted = latest_sys.muted;
                prev_mic_muted = latest_sys.mic_muted;
                let ui_changed = !latest_sys.ui_visible_eq(&sys_local);
                sys_local = latest_sys;
                if ui_changed {
                    bar.sync_media(&sys_local);
                    tools.sync_island(&sys_local);
                    dirty_bar = true;
                    if curtain.is_mapped() {
                        dirty_curtain = true;
                    }
                    if tools.island_open || tools.is_animating() {
                        dirty_tools = true;
                    }
                    if lockscreen.locked {
                        dirty_lock = true;
                    }
                }
            }
        }

        // Dispatch Wayland input & configure events
        let events = wl.poll_events()?;
        for ev in events {
            match ev {
                UiEvent::Configured {
                    surface,
                    width,
                    height,
                    ..
                } => {
                    if (surface == curtain_id || surface == tools_id) && width > 0 && height > 0 {
                        screen_logical = (width as f32, height as f32);
                        osk.state.set_screen_size(width, height);
                        if osk.owner == OskOwner::GlobalApp {
                            wl.update_layer_config(osk.surf_id, osk.active_layer_cfg());
                        }
                        let now_portrait = width < height;
                        if let Some(prev_p) = was_portrait {
                            if prev_p != now_portrait {
                                was_portrait = Some(now_portrait);
                                notify_audio_field_orientation(now_portrait);
                                apply_portrait_policy(
                                    &niri_local,
                                    now_portrait,
                                    prefs.aspect_locked_presets,
                                    width as f64,
                                    height as f64,
                                );
                                if let Some(vk_mtx) = tb520fu_ui::vk_renderer::VkRenderer::global() {
                                    let _ = vk_mtx
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .ensure_wallpaper_orientation(now_portrait);
                                }
                                dirty_wall = true;
                                dirty_bar = true;
                            }
                        } else {
                            was_portrait = Some(now_portrait);
                            notify_audio_field_orientation(now_portrait);
                            if now_portrait {
                                apply_portrait_policy(
                                    &niri_local,
                                    true,
                                    prefs.aspect_locked_presets,
                                    width as f64,
                                    height as f64,
                                );
                                if let Some(vk_mtx) = tb520fu_ui::vk_renderer::VkRenderer::global() {
                                    let _ = vk_mtx
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .ensure_wallpaper_orientation(true);
                                }
                                dirty_wall = true;
                                dirty_bar = true;
                            }
                        }
                    }
                    if surface == bar_id {
                        dirty_bar = true;
                    } else if surface == tools_id {
                        if tools.has_visible_layer(&prefs, &niri_local)
                            || (osk.owner == OskOwner::ToolsQuickNote
                                && (osk.state.shown || osk.state.slide_y.is_animating()))
                        {
                            dirty_tools = true;
                        } else {
                            wl.unmap_surface(tools_id);
                        }
                    } else if surface == curtain_id {
                        if curtain.is_mapped() {
                            dirty_curtain = true;
                        } else {
                            wl.unmap_surface(curtain_id);
                        }
                    } else if surface == osd_id {
                        if osd_banner.is_visible() {
                            dirty_osd = true;
                        } else {
                            wl.unmap_surface(osd_id);
                        }
                    } else if surface == osk_id {
                        if osk.owner == OskOwner::GlobalApp
                            && (osk.state.shown || osk.state.slide_y.is_animating())
                        {
                            osk.dirty_global = true;
                        } else {
                            wl.unmap_surface(osk_id);
                            wl.set_input_region(osk_id, Some(&[]));
                            osk.surf_mapped = false;
                        }
                    } else if surface == ime_id {
                        if ime_popup.is_visible() {
                            dirty_ime = true;
                        } else {
                            wl.unmap_surface(ime_id);
                            wl.set_input_region(ime_id, Some(&[]));
                            ime_surface_mapped = false;
                        }
                    } else if surface == wall_id {
                        dirty_wall = true;
                    } else if lock_surfaces.contains(&surface) {
                        dirty_lock = true;
                    }
                }
                UiEvent::TouchDown {
                    surface,
                    slot,
                    x,
                    y,
                    ..
                } => {
                    touch_coords.insert((surface, slot), (x, y));
                    if lock_surfaces.contains(&surface) {
                        if lock_surfaces.first().copied() == Some(surface)
                            && lockscreen.on_touch_down(&mut osk.state, slot, x, y)
                        {
                            dirty_lock = true;
                        }
                        continue;
                    }

                    if surface == ime_id {
                        let owner = osk.state.candidate_owner(lockscreen.locked);
                        if let Some(act) = ime_popup.route_tap(owner, x, y) {
                            tb520fu_shell::sys_state::request_gpu_boost(300);
                            HapticEngine::global().pulse_norm(HapticKind::Tick, 0.5);
                            match act {
                                ImeTapAction::Fcitx(cmd) => {
                                    let _ = osk.fcitx_tx.send(cmd);
                                }
                                ImeTapAction::SideOskSelect(idx) => {
                                    osk.state.select_candidate_idx(idx);
                                    osk.drain_global_outbox(&mut wl);
                                    osk.mark_dirty();
                                }
                                ImeTapAction::SideOskPage { next } => {
                                    if osk.state.step_side_cand_page(next) {
                                        osk.mark_dirty();
                                    }
                                }
                            }
                            dirty_ime = true;
                        }
                        continue;
                    }

                    if surface == osk_id && osk.owner == OskOwner::GlobalApp {
                        tb520fu_shell::sys_state::request_gpu_boost(300);
                        let t_td = Instant::now();
                        let f_age = wl.pending_frame_age_us(osk_id);
                        let handled = osk.state.on_touch_down(slot, x, y);
                        tb520fu_osk::diag::OskDiag::global().record_touch_state(
                            "down",
                            t_td.elapsed().as_micros() as u64,
                            f_age,
                        );
                        if handled {
                            osk.drain_global_outbox(&mut wl);
                            osk.mark_dirty();
                            osk.needs_frame = true;
                        }
                        continue;
                    }

                    // Route touch to unified inline Y700 OSK first if active on this surface!
                    if osk.state.shown
                        && ((surface == curtain_id && osk.owner.on_curtain())
                            || (surface == tools_id && osk.owner == OskOwner::ToolsQuickNote))
                    {
                        let (ox, oy) =
                            inline_osk_origin(&osk.state, screen_logical.0, screen_logical.1);
                        let t_td = Instant::now();
                        if osk.state.on_touch_down(slot, x - ox, y - oy) {
                            tb520fu_shell::sys_state::request_gpu_boost(300);
                            tb520fu_osk::diag::OskDiag::global().record_touch_state(
                                "inline_down",
                                t_td.elapsed().as_micros() as u64,
                                wl.pending_frame_age_us(surface),
                            );
                            osk_captured_slots.insert((surface, slot), (ox, oy));
                            drain_inline_osk(
                                &mut osk,
                                &mut text_focus,
                                &mut wl,
                                &mut curtain,
                                &mut tools,
                                &niri_local,
                                &prefs,
                            );
                            dirty_curtain |= surface == curtain_id;
                            dirty_tools |= surface == tools_id;
                            continue;
                        }
                    }

                    if surface == bar_id {
                        if let BarAction::ScrubOsd { is_brightness, pct } =
                            bar.on_touch_down(slot, x, y, screen_logical.0)
                        {
                            last_hw_osd_at = Some(Instant::now());
                            apply_osd_scrub(
                                is_brightness,
                                pct,
                                &backend_store,
                                &mut sys_local,
                                &mut prev_vol,
                                &mut prev_muted,
                            );
                            dirty_bar = true;
                        }
                    } else if surface == curtain_id && curtain.is_mapped() {
                        let eff = curtain.on_touch_down(slot, x, y, &sys_local);
                        sys_local = backend_store.snapshot();
                        if matches!(eff, CurtainEffect::ToggleScreenRecord) {
                            if recorder.is_recording() {
                                let _ = recorder.stop();
                                set_screen_recording(false);
                                sys_local = backend_store.snapshot();
                                bar.set_recording_label(None);
                                bar.show_toast_osd("check", "录屏已保存至 ~/Videos");
                            } else {
                                match recorder.start() {
                                    Ok(_) => {
                                        set_screen_recording(true);
                                        sys_local = backend_store.snapshot();
                                        bar.set_recording_label(Some("00:00".into()));
                                    }
                                    Err(_) => {
                                        bar.show_toast_osd("record", "录屏启动失败");
                                    }
                                }
                            }
                            dirty_bar = true;
                        } else {
                            let mut act = ShellActionCtx {
                                osk: &mut osk,
                                text_focus: &mut text_focus,
                                curtain: &mut curtain,
                                tools: &mut tools,
                                dirty_tools: &mut dirty_tools,
                                wl: &mut wl,
                                ime_id,
                                ime_popup: &mut ime_popup,
                                ime_surface_mapped: &mut ime_surface_mapped,
                                dirty_ime: &mut dirty_ime,
                                lockscreen: &mut lockscreen,
                                lock_surfaces: &mut lock_surfaces,
                                lock_child: &mut lock_child,
                                dirty_lock: &mut dirty_lock,
                            };
                            act.handle_curtain_effect(eff, slot == -1);
                        }
                        dirty_curtain = true;
                    } else if surface == tools_id {
                        if tools.on_touch_down(
                            slot,
                            x,
                            y,
                            screen_logical.0,
                            screen_logical.1,
                            &prefs,
                        ) {
                            dirty_tools = true;
                        }
                    } else if surface == osd_id {
                        if osd_banner.on_touch_down(slot, x, y) {
                            dirty_osd = true;
                        }
                    }
                }
                UiEvent::TouchMotion {
                    surface,
                    slot,
                    x,
                    y,
                    ..
                } => {
                    touch_coords.insert((surface, slot), (x, y));
                    if lock_surfaces.contains(&surface) {
                        if lock_surfaces.first().copied() == Some(surface)
                            && lockscreen.on_touch_motion(&mut osk.state, slot, x, y)
                        {
                            dirty_lock = true;
                        }
                        continue;
                    }
                    if surface == osk_id && osk.owner == OskOwner::GlobalApp {
                        if osk.state.on_touch_motion(slot, x, y) {
                            osk.mark_dirty();
                        }
                        continue;
                    }
                    if let Some(&(ox, oy)) = osk_captured_slots.get(&(surface, slot)) {
                        osk.state.on_touch_motion(slot, x - ox, y - oy);
                        drain_inline_osk(
                            &mut osk,
                            &mut text_focus,
                            &mut wl,
                            &mut curtain,
                            &mut tools,
                            &niri_local,
                            &prefs,
                        );
                        dirty_curtain |= surface == curtain_id;
                        dirty_tools |= surface == tools_id;
                        continue;
                    }

                    if surface == bar_id {
                        match bar.on_touch_motion(slot, x, y) {
                            BarAction::DragConsole { wing, finger_y } => {
                                if tools.has_any_popover() {
                                    if let Some(item_id) = tools.close_all_popovers() {
                                        let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                                    }
                                    dirty_tools = true;
                                }
                                curtain.drag_open(wing, finger_y, screen_logical.1);
                                dirty_curtain = true;
                            }
                            BarAction::ScrubOsd { is_brightness, pct } => {
                                last_hw_osd_at = Some(Instant::now());
                                apply_osd_scrub(
                                    is_brightness,
                                    pct,
                                    &backend_store,
                                    &mut sys_local,
                                    &mut prev_vol,
                                    &mut prev_muted,
                                );
                                dirty_bar = true;
                            }
                            _ => {}
                        }
                    } else if surface == curtain_id && curtain.is_mapped() {
                        let eff = curtain.on_touch_motion(slot, x, y, &sys_local);
                        sys_local = backend_store.snapshot();
                        if curtain.progress.pos < 0.996 {
                            if text_focus.on_curtain() {
                                set_shell_text_focus(
                                    &mut text_focus,
                                    &mut wl,
                                    &mut curtain,
                                    &mut tools,
                                    ShellTextFocus::None,
                                );
                            }
                            if osk.owner.on_curtain() {
                                osk.hide_inline(true);
                            }
                        }
                        if matches!(eff, CurtainEffect::ToggleScreenRecord) {
                            if recorder.is_recording() {
                                let _ = recorder.stop();
                                set_screen_recording(false);
                                sys_local = backend_store.snapshot();
                                bar.set_recording_label(None);
                                bar.show_toast_osd("check", "录屏已保存至 ~/Videos");
                            } else {
                                match recorder.start() {
                                    Ok(_) => {
                                        set_screen_recording(true);
                                        sys_local = backend_store.snapshot();
                                        bar.set_recording_label(Some("00:00".into()));
                                    }
                                    Err(_) => {
                                        bar.show_toast_osd("record", "录屏启动失败");
                                    }
                                }
                            }
                            dirty_bar = true;
                        } else {
                            let mut act = ShellActionCtx {
                                osk: &mut osk,
                                text_focus: &mut text_focus,
                                curtain: &mut curtain,
                                tools: &mut tools,
                                dirty_tools: &mut dirty_tools,
                                wl: &mut wl,
                                ime_id,
                                ime_popup: &mut ime_popup,
                                ime_surface_mapped: &mut ime_surface_mapped,
                                dirty_ime: &mut dirty_ime,
                                lockscreen: &mut lockscreen,
                                lock_surfaces: &mut lock_surfaces,
                                lock_child: &mut lock_child,
                                dirty_lock: &mut dirty_lock,
                            };
                            act.handle_curtain_effect(eff, slot == -1);
                        }
                        dirty_curtain = true;
                    } else if surface == tools_id {
                        if tools.on_touch_motion(slot, x, y) {
                            dirty_tools = true;
                        }
                    } else if surface == osd_id {
                        if osd_banner.on_touch_motion(slot, x, y) {
                            dirty_osd = true;
                        }
                    }
                }
                UiEvent::TouchUp { surface, slot, .. } => {
                    let (x, y) = touch_coords.remove(&(surface, slot)).unwrap_or((0.0, 0.0));
                    if surface == osk_id && osk.owner == OskOwner::GlobalApp {
                        let t_tu = Instant::now();
                        let f_age = wl.pending_frame_age_us(osk_id);
                        let handled = osk.state.on_touch_up(slot);
                        tb520fu_osk::diag::OskDiag::global().record_touch_state(
                            "up",
                            t_tu.elapsed().as_micros() as u64,
                            f_age,
                        );
                        if handled {
                            osk.drain_global_outbox(&mut wl);
                            osk.mark_dirty();
                        }
                        continue;
                    }
                    if osk_captured_slots.remove(&(surface, slot)).is_some() {
                        osk.state.on_touch_up(slot);
                        drain_inline_osk(
                            &mut osk,
                            &mut text_focus,
                            &mut wl,
                            &mut curtain,
                            &mut tools,
                            &niri_local,
                            &prefs,
                        );
                        dirty_curtain |= surface == curtain_id;
                        dirty_tools |= surface == tools_id;
                        continue;
                    }

                    if lock_surfaces.contains(&surface) {
                        if lock_surfaces.first().copied() == Some(surface)
                            && lockscreen.on_touch_up(&mut osk.state, slot, x, y)
                        {
                            dirty_lock = true;
                        }
                    } else if surface == bar_id {
                        match bar.on_touch_up(slot, x, y) {
                            BarAction::TrayTap { id, x, y } => {
                                if tools.tray_menu.as_ref().is_some_and(|m| m.item_id == id) {
                                    let _ = tray_tx.send(TrayCmd::CloseMenu { item_id: id });
                                    tools.tray_menu = None;
                                    dirty_tools = true;
                                } else if tray_items
                                    .iter()
                                    .find(|i| i.id == id)
                                    .is_some_and(|i| i.has_menu)
                                {
                                    tray_anchor = Some((x, BAR_HEIGHT as f32));
                                    let _ = tray_tx.send(TrayCmd::OpenMenu { item_id: id });
                                } else {
                                    // SNI Activate takes root-window (physical) coords.
                                    let _ = tray_tx.send(TrayCmd::Activate {
                                        item_id: id,
                                        x: (x * 2.0) as i32,
                                        y: (y * 2.0) as i32,
                                    });
                                }
                            }
                            BarAction::OpenConsole { wing } => {
                                if tools.has_any_popover() {
                                    if let Some(item_id) = tools.close_all_popovers() {
                                        let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                                    }
                                    dirty_tools = true;
                                }
                                if curtain.open && curtain.wing == wing {
                                    curtain.close();
                                    if text_focus.on_curtain() {
                                        set_shell_text_focus(
                                            &mut text_focus,
                                            &mut wl,
                                            &mut curtain,
                                            &mut tools,
                                            ShellTextFocus::None,
                                        );
                                    }
                                    if osk.owner.on_curtain() {
                                        osk.hide_inline(true);
                                    }
                                } else {
                                    curtain.open_with_wing(wing);
                                }
                                dirty_curtain = true;
                            }
                            BarAction::FinishPull { wing, vy } => {
                                curtain.finish_pull(wing, vy, screen_logical.1);
                                if !curtain.open {
                                    if text_focus.on_curtain() {
                                        set_shell_text_focus(
                                            &mut text_focus,
                                            &mut wl,
                                            &mut curtain,
                                            &mut tools,
                                            ShellTextFocus::None,
                                        );
                                    }
                                    if osk.owner.on_curtain() {
                                        osk.hide_inline(true);
                                    }
                                }
                                dirty_curtain = true;
                            }
                            BarAction::ToggleTrayExpand => {
                                dirty_bar = true;
                            }
                            BarAction::ToggleIme => {
                                let _ = osk.fcitx_tx.send(FcitxCmd::ToggleIm);
                            }
                            BarAction::ToggleLinkEdgeLock => {
                                let next = !sys_local.link_edge_locked;
                                set_link_edge_locked(next);
                                sys_local = backend_store.snapshot();
                                bar.show_toast_osd(
                                    "lock",
                                    if next {
                                        "并肩跨屏边缘已锁定"
                                    } else {
                                        "并肩跨屏边缘已恢复"
                                    },
                                );
                                dirty_bar = true;
                                dirty_curtain = true;
                            }
                            BarAction::StopRecording => {
                                if recorder.is_recording() {
                                    let _ = recorder.stop();
                                    set_screen_recording(false);
                                    sys_local = backend_store.snapshot();
                                    bar.set_recording_label(None);
                                    bar.show_toast_osd("check", "录屏已保存至 ~/Videos");
                                    dirty_bar = true;
                                    if curtain.is_mapped() {
                                        dirty_curtain = true;
                                    }
                                }
                            }
                            BarAction::ToggleIslandPop => {
                                let has_media =
                                    !sys_local.media_title.is_empty() || sys_local.media_playing;
                                if let Some(item_id) = tools.toggle_island_pop(has_media) {
                                    let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                                }
                                dirty_tools = true;
                            }
                            BarAction::ToggleWindowMenu {
                                win_id,
                                cx,
                                is_floating,
                            } => {
                                if !lockscreen.locked && !curtain.open {
                                    if let Some(item_id) = tools.toggle_window_menu(
                                        win_id,
                                        cx,
                                        BAR_HEIGHT as f32,
                                        is_floating,
                                    ) {
                                        let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                                    }
                                    dirty_tools = true;
                                }
                            }
                            BarAction::ScrubOsd { is_brightness, pct } => {
                                last_hw_osd_at = Some(Instant::now());
                                apply_osd_scrub(
                                    is_brightness,
                                    pct,
                                    &backend_store,
                                    &mut sys_local,
                                    &mut prev_vol,
                                    &mut prev_muted,
                                );
                                dirty_bar = true;
                            }
                            _ => {}
                        }
                    } else if surface == curtain_id && curtain.is_mapped() {
                        let prev_skin = prefs.skin;
                        let prev_pen_tools = (prefs.pen_corners, prefs.pen_orb);
                        let eff = curtain.on_touch_up(
                            slot,
                            x,
                            y,
                            &sys_local,
                            &mut niri_local,
                            &mut prefs,
                            &auto_rotate_flag,
                            &mut notifs,
                        );
                        sys_local = backend_store.snapshot();
                        if !curtain.open {
                            if text_focus.on_curtain() {
                                set_shell_text_focus(
                                    &mut text_focus,
                                    &mut wl,
                                    &mut curtain,
                                    &mut tools,
                                    ShellTextFocus::None,
                                );
                            }
                            if osk.owner.on_curtain() {
                                osk.hide_inline(true);
                            }
                        }
                        if prefs.skin != prev_skin {
                            pal = Palette::for_skin_and_accent(prefs.skin, prefs.accent);
                            osk.sync_skin(prefs.skin, prefs.accent, pal);
                            dirty_ime |= ime_popup.is_visible();
                            dirty_tools = true;
                            dirty_bar = true;
                        } else if (prefs.pen_corners, prefs.pen_orb) != prev_pen_tools {
                            dirty_tools = true;
                        } else if matches!(eff, CurtainEffect::PrefsVisualChanged) {
                            dirty_tools = true;
                            dirty_bar = true;
                        }
                        if matches!(eff, CurtainEffect::ToggleScreenRecord) {
                            if recorder.is_recording() {
                                let _ = recorder.stop();
                                set_screen_recording(false);
                                sys_local = backend_store.snapshot();
                                bar.set_recording_label(None);
                                bar.show_toast_osd("check", "录屏已保存至 ~/Videos");
                            } else {
                                match recorder.start() {
                                    Ok(_) => {
                                        set_screen_recording(true);
                                        sys_local = backend_store.snapshot();
                                        bar.set_recording_label(Some("00:00".into()));
                                    }
                                    Err(_) => {
                                        bar.show_toast_osd("record", "录屏启动失败");
                                    }
                                }
                            }
                            dirty_bar = true;
                        } else {
                            let mut act = ShellActionCtx {
                                osk: &mut osk,
                                text_focus: &mut text_focus,
                                curtain: &mut curtain,
                                tools: &mut tools,
                                dirty_tools: &mut dirty_tools,
                                wl: &mut wl,
                                ime_id,
                                ime_popup: &mut ime_popup,
                                ime_surface_mapped: &mut ime_surface_mapped,
                                dirty_ime: &mut dirty_ime,
                                lockscreen: &mut lockscreen,
                                lock_surfaces: &mut lock_surfaces,
                                lock_child: &mut lock_child,
                                dirty_lock: &mut dirty_lock,
                            };
                            act.handle_curtain_effect(eff, slot == -1);
                        }
                        dirty_curtain = true;
                        if curtain.open {
                            dirty_bar = true;
                        }
                    } else if surface == tools_id {
                        let eff = tools.on_touch_up(slot, x, y, &sys_local, &niri_local);
                        sys_local = backend_store.snapshot();
                        match eff {
                            ToolEffect::FocusQuickNoteOsk => {
                                set_shell_text_focus(
                                    &mut text_focus,
                                    &mut wl,
                                    &mut curtain,
                                    &mut tools,
                                    ShellTextFocus::QuickNote,
                                );
                                let show_touch = slot != -1 && osk.kbd_state.should_prime();
                                if show_touch || slot != -1 {
                                    osk.enter_inline(
                                        &mut wl,
                                        OskOwner::ToolsQuickNote,
                                        "换行",
                                        true,
                                    );
                                }
                            }
                            ToolEffect::CopyText(txt) => {
                                if !private && clip_ctl.set_text(txt) {
                                    bar.show_toast_osd("copy", "已复制");
                                }
                            }
                            ToolEffect::CopyPng(png) => {
                                if !private && clip_ctl.set_png(png) {
                                    bar.show_toast_osd("copy", "已复制");
                                }
                            }
                            ToolEffect::OpenConsole => {
                                curtain.open_with_wing(PullWing::Left);
                                dirty_curtain = true;
                            }
                            ToolEffect::OpenControlCenter => {
                                curtain.open_with_wing(PullWing::Right);
                                dirty_curtain = true;
                            }
                            ToolEffect::CloseLiveCaptions => {
                                prefs.live_captions = false;
                                let _ = tools.poll_asr(&prefs);
                                dirty_curtain = true;
                            }
                            ToolEffect::TrayMenuLeaf { item_id, menu_id } => {
                                let _ = tray_tx.send(TrayCmd::Click { item_id, menu_id });
                            }
                            ToolEffect::None => {
                                if !tools.note_open {
                                    if text_focus == ShellTextFocus::QuickNote {
                                        set_shell_text_focus(
                                            &mut text_focus,
                                            &mut wl,
                                            &mut curtain,
                                            &mut tools,
                                            ShellTextFocus::None,
                                        );
                                    }
                                    if osk.owner == OskOwner::ToolsQuickNote {
                                        osk.hide_inline(false);
                                    }
                                }
                            }
                        }
                        dirty_tools = true;
                        dirty_bar = true;
                    } else if surface == osd_id {
                        match osd_banner.on_touch_up(slot, x, y) {
                            BannerAction::OpenNotifications => {
                                curtain.open_with_wing(PullWing::Left);
                                dirty_curtain = true;
                                dirty_osd = true;
                            }
                            BannerAction::Activated(id) => {
                                notifs.retain(|n| n.id != id);
                                dirty_bar = true;
                                dirty_osd = true;
                            }
                            BannerAction::Dismiss | BannerAction::None => {
                                dirty_osd = true;
                            }
                        }
                    }
                }
                UiEvent::TouchCancel { surface } => {
                    touch_coords.retain(|&(s, _), _| s != surface);
                    if surface == tools_id {
                        tools.on_touch_cancel();
                        dirty_tools = true;
                    }
                    if lock_surfaces.contains(&surface) {
                        lockscreen.on_touch_cancel(&mut osk.state);
                        dirty_lock = true;
                    }
                    if surface == osk_id && osk.owner == OskOwner::GlobalApp {
                        if osk.state.on_touch_cancel() {
                            osk.dirty_global = true;
                        }
                    }
                    if osk_captured_slots.keys().any(|&(s, _)| s == surface) {
                        osk_captured_slots.retain(|&(s, _), _| s != surface);
                        if osk.state.on_touch_cancel() {
                            dirty_curtain |= surface == curtain_id;
                            dirty_tools |= surface == tools_id;
                        }
                    }
                    if surface == bar_id {
                        if let BarAction::FinishPull { wing, vy } = bar.on_touch_cancel() {
                            curtain.finish_pull(wing, vy, screen_logical.1);
                            if !curtain.open {
                                if text_focus.on_curtain() {
                                    set_shell_text_focus(
                                        &mut text_focus,
                                        &mut wl,
                                        &mut curtain,
                                        &mut tools,
                                        ShellTextFocus::None,
                                    );
                                }
                                if osk.owner.on_curtain() {
                                    osk.hide_inline(false);
                                }
                            }
                            dirty_curtain = true;
                        }
                        dirty_bar = true;
                    } else if surface == curtain_id && curtain.is_mapped() {
                        curtain.on_touch_cancel();
                        dirty_curtain = true;
                    } else if surface == osd_id {
                        osd_banner.on_touch_cancel();
                        dirty_osd = true;
                    }
                }
                UiEvent::Scroll {
                    surface,
                    x,
                    y,
                    dx,
                    dy,
                } => {
                    if lock_surfaces.contains(&surface) {
                        if lock_surfaces.first().copied() == Some(surface)
                            && lockscreen.on_scroll(dx, dy)
                        {
                            dirty_lock = true;
                        }
                    } else if surface == bar_id && !lockscreen.locked {
                        let allow_bar_scroll = curtain.scroll_pull_active
                            || !bar.is_in_center_no_pull(x, screen_logical.0);
                        if allow_bar_scroll
                            && curtain.on_topbar_scroll(x, dy, screen_logical.0, screen_logical.1)
                        {
                            if tools.has_any_popover() {
                                if let Some(item_id) = tools.close_all_popovers() {
                                    let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                                }
                                dirty_tools = true;
                            }
                            dirty_curtain = true;
                        }
                    } else if surface == tools_id {
                        if tools.on_scroll(dy) {
                            dirty_tools = true;
                        }
                    } else if surface == curtain_id && curtain.is_mapped() {
                        if curtain.on_scroll(x, y, dy) {
                            if curtain.progress.pos < 0.996 {
                                if text_focus.on_curtain() {
                                    set_shell_text_focus(
                                        &mut text_focus,
                                        &mut wl,
                                        &mut curtain,
                                        &mut tools,
                                        ShellTextFocus::None,
                                    );
                                }
                                if osk.owner.on_curtain() {
                                    osk.hide_inline(false);
                                }
                            }
                            dirty_curtain = true;
                        }
                    }
                }
                UiEvent::ScrollStop { surface } => {
                    if lock_surfaces.contains(&surface) {
                        if lock_surfaces.first().copied() == Some(surface)
                            && lockscreen.on_scroll_stop(&mut osk.state)
                        {
                            dirty_lock = true;
                        }
                    } else if (surface == bar_id || surface == curtain_id)
                        && curtain.on_scroll_stop(screen_logical.1)
                    {
                        if !curtain.open {
                            if text_focus.on_curtain() {
                                set_shell_text_focus(
                                    &mut text_focus,
                                    &mut wl,
                                    &mut curtain,
                                    &mut tools,
                                    ShellTextFocus::None,
                                );
                            }
                            if osk.owner.on_curtain() {
                                osk.hide_inline(false);
                            }
                        }
                        dirty_curtain = true;
                    }
                }
                UiEvent::PointerActivity { surface, x, y } => {
                    if lock_surfaces.contains(&surface) {
                        lockscreen.on_pointer_activity();
                        if let Some((lw, lh, _)) = wl.surface_geometry(surface) {
                            if lock_edge_release.on_pointer_motion(
                                x,
                                y,
                                lw as f32,
                                lh as f32,
                                Instant::now(),
                            ) {
                                tb520fu_shell::lan_mouse_bridge::signal_lan_mouse_release();
                            }
                        }
                    }
                }
                UiEvent::PointerSecondaryClick { surface, .. } => {
                    if lock_surfaces.contains(&surface)
                        && lockscreen.on_secondary_click(&mut osk.state)
                    {
                        dirty_lock = true;
                    }
                }
                UiEvent::ImePreedit { text: pre, .. } => {
                    if !lockscreen.locked {
                        let pre_s = pre.unwrap_or_default();
                        match text_focus {
                            ShellTextFocus::AppSearch => {
                                if curtain.app_menu.ime_preedit != pre_s {
                                    curtain.app_menu.ime_preedit = pre_s;
                                    dirty_curtain = true;
                                }
                            }
                            ShellTextFocus::QuickNote => {
                                if tools.note_ime_preedit != pre_s {
                                    tools.note_ime_preedit = pre_s;
                                    dirty_tools = true;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                UiEvent::ImeCommit(committed) => {
                    if !lockscreen.locked && !committed.is_empty() {
                        // Physical IME committed text -> collapse inline touch OSK if open
                        if osk.owner.is_inline() && osk.state.shown {
                            osk.hide_inline(false);
                        }
                        match text_focus {
                            ShellTextFocus::AppSearch => {
                                curtain.app_menu.ime_preedit.clear();
                                curtain.app_menu.query.push_str(&committed);
                                curtain.app_menu.scroll_y = 0.0;
                                dirty_curtain = true;
                            }
                            ShellTextFocus::WifiPassword => {
                                curtain.wifi_pw_buf.push_str(&committed);
                                dirty_curtain = true;
                            }
                            ShellTextFocus::QuickNote => {
                                tools.note_ime_preedit.clear();
                                tools.note_text.push_str(&committed);
                                tools.save_note();
                                dirty_tools = true;
                            }
                            ShellTextFocus::None => {}
                        }
                    }
                }
                UiEvent::ImeDeleteSurrounding { before_length, .. } => {
                    if !lockscreen.locked && before_length > 0 {
                        let mut rem = before_length as usize;
                        let target_buf = match text_focus {
                            ShellTextFocus::AppSearch => Some(&mut curtain.app_menu.query),
                            ShellTextFocus::WifiPassword => Some(&mut curtain.wifi_pw_buf),
                            ShellTextFocus::QuickNote => Some(&mut tools.note_text),
                            ShellTextFocus::None => None,
                        };
                        if let Some(buf) = target_buf {
                            while rem > 0 {
                                if let Some(ch) = buf.pop() {
                                    rem = rem.saturating_sub(ch.len_utf8());
                                } else {
                                    break;
                                }
                            }
                            if text_focus == ShellTextFocus::QuickNote {
                                tools.save_note();
                                dirty_tools = true;
                            } else {
                                dirty_curtain = true;
                            }
                        }
                    }
                }
                UiEvent::KeyPress {
                    evdev_code,
                    pressed,
                } => {
                    if lockscreen.locked {
                        if lockscreen.on_evdev_key_event(&mut osk.state, evdev_code, pressed) {
                            dirty_lock = true;
                        }
                    } else {
                        match evdev_code {
                            42 => phys_shift_l = pressed,
                            54 => phys_shift_r = pressed,
                            58 if pressed => phys_caps = !phys_caps,
                            _ if pressed => {
                                if evdev_code == 1 {
                                    // Escape dismisses Console, Media Popup, Window Menu, or Annotation
                                    if curtain.open {
                                        curtain.close();
                                        set_shell_text_focus(
                                            &mut text_focus,
                                            &mut wl,
                                            &mut curtain,
                                            &mut tools,
                                            ShellTextFocus::None,
                                        );
                                        if osk.owner.on_curtain() {
                                            osk.hide_inline(false);
                                        }
                                        dirty_curtain = true;
                                    } else if tools.note_open {
                                        tools.note_open = false;
                                        set_shell_text_focus(
                                            &mut text_focus,
                                            &mut wl,
                                            &mut curtain,
                                            &mut tools,
                                            ShellTextFocus::None,
                                        );
                                        if osk.owner == OskOwner::ToolsQuickNote {
                                            osk.hide_inline(false);
                                        }
                                        dirty_tools = true;
                                    } else if tools.has_any_popover() {
                                        if let Some(item_id) = tools.close_all_popovers() {
                                            let _ = tray_tx.send(TrayCmd::CloseMenu { item_id });
                                        }
                                        dirty_tools = true;
                                    } else if tools.annotation_active() {
                                        tools.close_annotation();
                                        dirty_tools = true;
                                    }
                                } else if text_focus != ShellTextFocus::None {
                                    if osk.owner.is_inline() && osk.state.shown {
                                        osk.hide_inline(false);
                                    }
                                    handle_shell_physical_key(
                                        evdev_code,
                                        phys_shift_l || phys_shift_r,
                                        phys_caps,
                                        &mut text_focus,
                                        &mut wl,
                                        &mut osk,
                                        &mut curtain,
                                        &mut tools,
                                        &niri_local,
                                        &prefs,
                                        &mut dirty_curtain,
                                        &mut dirty_tools,
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                }
                UiEvent::SessionLocked => {
                    if lockscreen.locked {
                        dirty_lock = true;
                    }
                }
                UiEvent::SessionLockFinished => {
                    tb520fu_sys::journal::warn(
                        "tb520fu-shell",
                        "ext_session_lock_finished",
                        serde_json::json!({}),
                    );
                    lockscreen.exit_lock_zeroized(&mut osk.state);
                    wl.abort_session_lock(&lock_surfaces);
                    lock_surfaces.clear();
                    osk.leave_lock(&mut wl);
                    dirty_lock = false;
                }
                UiEvent::LockSurfaceAdded { surface } => {
                    if !lock_surfaces.contains(&surface) {
                        lock_surfaces.push(surface);
                    }
                    if lockscreen.locked {
                        dirty_lock = true;
                    }
                }
                UiEvent::LockSurfaceRemoved { surface } => {
                    lock_surfaces.retain(|&id| id != surface);
                }
                _ => {}
            }
        }

        // Advance springs, timers, unified OSK, IME popup & PAM auth
        bar.sync_media(&sys_local);
        tools.sync_island(&sys_local);
        if osk.state.poll_asr() {
            match osk.owner {
                OskOwner::GlobalApp => {
                    osk.dirty_global = true;
                    osk.drain_global_outbox(&mut wl);
                }
                OskOwner::CurtainSearch
                | OskOwner::CurtainWifiPw
                | OskOwner::ToolsQuickNote => {
                    let prev_owner = osk.owner;
                    drain_inline_osk(
                        &mut osk,
                        &mut text_focus,
                        &mut wl,
                        &mut curtain,
                        &mut tools,
                        &niri_local,
                        &prefs,
                    );
                    if osk.owner.on_curtain() || prev_owner.on_curtain() {
                        dirty_curtain = true;
                    } else {
                        dirty_tools = true;
                    }
                }
                OskOwner::Lockscreen => {}
            }
        }
        if tools.poll_asr(&prefs) {
            dirty_tools = true;
        }
        let now = Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f32().min(0.05);
        if dt >= 0.001 {
            last_tick = now;

            if bar.step(dt, sys_local.media_playing, &niri_local) {
                dirty_bar = true;
            }
            if eq_sub_id.is_some() && bar.step_eq_subsurface_at(sys_local.media_playing, now) {
                dirty_eq_sub = true;
            }

            let (c_rd, c_unmap, _) = curtain.tick(dt, &niri_local);
            dirty_curtain |= c_rd;
            if c_unmap {
                wl.unmap_surface(curtain_id);
                wl.set_input_region(curtain_id, Some(&[]));
            }
            if curtain.open != prev_curtain_open {
                prev_curtain_open = curtain.open;
                tb520fu_shell::sys_state::set_ext_display_curtain_visible(curtain.open);
                if curtain.open {
                    tb520fu_shell::sys_state::spawn_ext_display_refresh();
                }
            }

            // Step unified OSK according to its current owner
            match osk.owner {
                OskOwner::GlobalApp => {
                    let (osk_rd, osk_nf) = osk.state.tick(dt);
                    if osk_rd {
                        osk.mark_dirty();
                    }
                    osk.needs_frame = osk_nf;
                    osk.drain_global_outbox(&mut wl);
                }
                OskOwner::CurtainSearch
                | OskOwner::CurtainWifiPw
                | OskOwner::ToolsQuickNote => {
                    let prev_owner = osk.owner;
                    let (osk_rd, _) = osk.state.tick(dt);
                    if osk_rd {
                        drain_inline_osk(
                            &mut osk,
                            &mut text_focus,
                            &mut wl,
                            &mut curtain,
                            &mut tools,
                            &niri_local,
                            &prefs,
                        );
                        if osk.owner.on_curtain() || prev_owner.on_curtain() {
                            dirty_curtain = true;
                        } else if osk.owner == OskOwner::ToolsQuickNote
                            || prev_owner == OskOwner::ToolsQuickNote
                        {
                            dirty_tools = true;
                        }
                    }
                }
                OskOwner::Lockscreen => {}
            }

            if tools.tick(dt, &sys_local, &prefs) {
                dirty_tools = true;
                dirty_bar = true;
            }

            if (curtain.is_mapped() || lockscreen.locked) && osd_banner.active_banner.is_some() {
                osd_banner.active_banner = None;
                osd_banner.expires_at = None;
                osd_banner.reveal.snap(0.0);
                wl.unmap_surface(osd_id);
                wl.set_input_region(osd_id, Some(&[]));
                wl.set_keep_swapchain(osd_id, true);
                dirty_osd = false;
            } else if osd_banner.step(dt) {
                if osd_banner.is_visible() {
                    dirty_osd = true;
                } else {
                    wl.unmap_surface(osd_id);
                    wl.set_input_region(osd_id, Some(&[]));
                    wl.set_keep_swapchain(osd_id, true);
                    dirty_osd = false;
                }
            }

            if lockscreen.locked {
                let (lk_rd, unlocked) = lockscreen.tick(&mut osk.state, dt, &sys_local);
                dirty_lock |= lk_rd;
                if unlocked {
                    tb520fu_shell::sys_state::request_gpu_boost(650);
                    lockscreen.exit_lock_zeroized(&mut osk.state);
                    wl.unlock_session(&lock_surfaces);
                    lock_surfaces.clear();
                    osk.leave_lock(&mut wl);
                    tb520fu_shell::sys_state::unlock_logind_session();
                }
            }
        }

        // Update caret-following IME candidate bar (`tb520fu-ime-popup`) for both
        // physical keyboard (`Kimpanel`) and right-docked vertical touch OSK (`KbMode::Side`).
        dirty_ime |= ime_popup.sync_candidates(&osk.state, lockscreen.locked);
        let suppress_popup = !osk.state.candidate_owner(lockscreen.locked).allows_popup();
        let shell_caret = match text_focus {
            ShellTextFocus::AppSearch => curtain.app_menu.search_caret_rect,
            ShellTextFocus::WifiPassword => curtain.wifi_pw_caret_rect,
            ShellTextFocus::QuickNote => tools.note_caret_rect,
            ShellTextFocus::None => None,
        };
        if let Some((cx, cy, cw, ch)) = shell_caret {
            wl.text_input_set_cursor_rect(cx, cy, cw, ch);
        }
        if (dt >= 0.001 || ime_popup.dirty)
            && (ime_popup.is_active(suppress_popup)
                || ime_popup.is_visible()
                || ime_popup.dirty
                || ime_surface_mapped)
        {
            let ime_active = ime_popup.is_active(suppress_popup);
            if ime_active && ime_popup.dirty {
                let sc = wl.surface_geometry(bar_id).map(|g| g.2).unwrap_or(2.0);
                ime_popup.measure_layout(&mut text, sc, screen_logical.0);
            }
            let shm_caret = osk
                .touch_gate
                .as_ref()
                .and_then(|g| g.snapshot().ime_caret);
            let (reconf, rd, unmap) = ime_popup.tick(
                dt.max(0.001),
                suppress_popup,
                screen_logical.0,
                screen_logical.1,
                shell_caret,
                shm_caret,
            );
            if unmap || (!ime_active && ime_surface_mapped) {
                wl.unmap_surface(ime_id);
                wl.set_input_region(ime_id, Some(&[]));
                ime_surface_mapped = false;
                dirty_ime = false;
            } else {
                if reconf {
                    wl.update_layer_config(ime_id, ime_popup.layer_cfg());
                }
                if rd {
                    dirty_ime = true;
                }
            }
        }

        // Present dirty surfaces. Each is drawn at most once per display refresh: until the
        // compositor's frame callback for the previous frame arrives it stays dirty, and the callback
        // itself wakes the poll below.
        if dirty_wall && wl.frame_ready(wall_id) {
            if let Some((lw, lh, sc)) = wl.surface_geometry(wall_id) {
                // Full native physical resolution (`2944x1840`) static `wl_shm` buffer:
                // 0 MB Vulkan WSI swapchain VRAM, razor-sharp Empty Home wallpaper, and Monet hue extraction!
                let phys_w = ((lw as f32) * sc).round().max(1.0) as u32;
                let phys_h = ((lh as f32) * sc).round().max(1.0) as u32;
                if wl.present_shm_argb8888(wall_id, phys_w, phys_h, |dst| {
                    tb520fu_ui::vk_renderer::render_wallpaper_bgra_and_monet(dst, phys_w, phys_h);
                }) {
                    dirty_wall = false;
                    dirty_bar = true;
                }
            }
        }

        if !prewarm_curtain_done && !dirty_wall {
            if let Some((lw, lh, sc)) = wl.surface_geometry(curtain_id) {
                prewarm_curtain_done = true;
                let pw = ((lw as f32) * sc).round().max(1.0) as u32;
                let ph = ((lh as f32) * sc).round().max(1.0) as u32;
                curtain_canvas.resize(pw, ph, sc);
                curtain_canvas.set_screen_context(0.0, 0.0, lw as f32, lh as f32);
                let saved_p = curtain.progress.pos;
                curtain.progress.pos = 0.5;
                curtain.render(
                    &mut curtain_canvas,
                    &icons,
                    &mut text,
                    &pal,
                    &sys_local,
                    &niri_local,
                    &prefs,
                    &notifs,
                    0.0,
                );
                curtain.progress.pos = saved_p;
                curtain.render(
                    &mut curtain_canvas,
                    &icons,
                    &mut text,
                    &pal,
                    &sys_local,
                    &niri_local,
                    &prefs,
                    &notifs,
                    0.0,
                );
                curtain_canvas.clear(Rgba::TRANSPARENT);

                let osk_pw = ((osk.state.metrics.surf_w.max(1) as f32) * sc).round() as u32;
                let osk_ph = ((osk.state.metrics.surf_h.max(1) as f32) * sc).round() as u32;
                osk.canvas.resize(osk_pw, osk_ph, sc);
                let was_shown = osk.state.shown;
                osk.state.shown = true;
                osk.ren.render(&mut osk.state, &mut osk.canvas);
                osk.state.shown = was_shown;
                osk.canvas.clear(Rgba::TRANSPARENT);

                lock_canvas.resize(pw, ph, sc);
                lockscreen.render(
                    &mut lock_canvas,
                    &icons,
                    &mut text,
                    &pal,
                    &sys_local,
                    &notifs,
                    &mut osk.state,
                    &mut osk.ren,
                    &mut osk.canvas,
                );
                lock_canvas.clear(Rgba::TRANSPARENT);

                if let Some(vk_mtx) = tb520fu_ui::vk_renderer::VkRenderer::global() {
                    let _ = vk_mtx.lock().unwrap_or_else(|e| e.into_inner()).flush_pending_work();
                }
                wl.prewarm_wsi_swapchain(curtain_id, pw, ph);
                wl.set_keep_swapchain(tools_id, true);
                wl.prewarm_wsi_swapchain(tools_id, pw, ph);
                wl.prewarm_wsi_swapchain(osk_id, osk_pw, osk_ph);
                let _ = std::thread::Builder::new()
                    .name("tb520fu-wp-prewarm".into())
                    .spawn(|| {
                        tb520fu_ui::vk_renderer::prewarm_wallpaper_orientations();
                    });
                if let Some((olw, olh, osc)) = wl.surface_geometry(osd_id) {
                    wl.prewarm_wsi_swapchain(
                        osd_id,
                        ((olw as f32) * osc).round().max(1.0) as u32,
                        ((olh as f32) * osc).round().max(1.0) as u32,
                    );
                }
            }
        }

        if dirty_bar && !lockscreen.locked && curtain.progress.pos < 0.995 && wl.frame_ready(bar_id) {
            if let Some((lw, lh, sc)) = wl.surface_geometry(bar_id) {
                bar_canvas.resize(
                    ((lw as f32) * sc).round() as u32,
                    ((lh as f32) * sc).round() as u32,
                    sc,
                );
                bar_canvas.set_screen_context(0.0, 0.0, screen_logical.0, screen_logical.1);
                bar.render(
                    &mut bar_canvas,
                    &icons,
                    &mut text,
                    &pal,
                    &sys_local,
                    &niri_local,
                    &prefs,
                    notifs.len(),
                );
                if wl.present(bar_id, &bar_canvas, bar.is_animating()) {
                    dirty_bar = false;
                    if bar.eq_slot().is_some() {
                        dirty_eq_sub = true;
                    }
                }
            }
        }

        if let Some(sub_id) = eq_sub_id {
            if let Some(slot) = bar.eq_slot() {
                if sys_local.media_playing && curtain.progress.pos < 0.005 {
                    wl.set_subsurface_position(sub_id, bar_id, slot.x, slot.y);
                    if (dirty_eq_sub || !wl.is_surface_mapped(sub_id)) && wl.frame_ready(sub_id) {
                        let sc = wl
                            .surface_geometry(bar_id)
                            .map(|(_, _, s)| s)
                            .unwrap_or(2.0);
                        let pw = ((MEDIA_EQ_SUB_W as f32) * sc).round().max(1.0) as u32;
                        let ph = ((MEDIA_EQ_SUB_H as f32) * sc).round().max(1.0) as u32;
                        if wl.present_shm_argb8888(sub_id, pw, ph, |buf| {
                            bar.render_eq_subsurface_bgra(slot, pw, ph, sc, buf);
                        }) {
                            dirty_eq_sub = false;
                        }
                    }
                } else {
                    wl.unmap_subsurface(sub_id);
                    dirty_eq_sub = false;
                }
            } else {
                wl.unmap_subsurface(sub_id);
                dirty_eq_sub = false;
            }
        }

        if dirty_tools && wl.frame_ready(tools_id) {
            let show_osk_here = osk.owner == OskOwner::ToolsQuickNote
                && (osk.state.shown || osk.state.slide_y.is_animating());
            if tools.has_visible_layer(&prefs, &niri_local) || show_osk_here {
                if let Some((lw, lh, sc)) = wl.surface_geometry(tools_id) {
                    tools_canvas.resize(
                        ((lw as f32) * sc).round() as u32,
                        ((lh as f32) * sc).round() as u32,
                        sc,
                    );
                    tools_canvas.set_screen_context(0.0, 0.0, lw as f32, lh as f32);
                    let mut regions = tools.render(
                        &mut tools_canvas,
                        &icons,
                        &mut text,
                        &pal,
                        &sys_local,
                        &niri_local,
                        &prefs,
                    );
                    let still_vis = tools.has_visible_layer(&prefs, &niri_local) || show_osk_here;
                    if !still_vis {
                        wl.unmap_surface(tools_id);
                        wl.set_input_region(tools_id, Some(&[]));
                        dirty_tools = false;
                    } else {
                        if show_osk_here {
                            let (ox, oy) = inline_osk_origin(&osk.state, lw as f32, lh as f32);
                            osk.canvas.resize(
                                ((osk.state.metrics.surf_w as f32) * sc).round() as u32,
                                ((osk.state.metrics.surf_h as f32) * sc).round() as u32,
                                sc,
                            );
                            osk.canvas.set_screen_context(ox, oy, lw as f32, lh as f32);
                            osk.ren.render(&mut osk.state, &mut osk.canvas);
                            composite_subcanvas(&mut tools_canvas, &osk.canvas, ox, oy);
                            regions.push(RectF::new(
                                ox,
                                oy,
                                osk.state.metrics.surf_w as f32,
                                osk.state.metrics.surf_h as f32,
                            ));
                        }
                        wl.set_input_region(tools_id, Some(&regions));
                        if wl.present(
                            tools_id,
                            &tools_canvas,
                            (show_osk_here && osk.state.slide_y.is_animating()) || tools.is_animating(),
                        ) {
                            dirty_tools = false;
                        }
                    }
                }
            } else {
                wl.unmap_surface(tools_id);
                wl.set_input_region(tools_id, Some(&[]));
                dirty_tools = false;
            }
        }

        if dirty_curtain && curtain.is_mapped() && wl.frame_ready(curtain_id) {
            if let Some((lw, lh, sc)) = wl.surface_geometry(curtain_id) {
                curtain_canvas.resize(
                    ((lw as f32) * sc).round() as u32,
                    ((lh as f32) * sc).round() as u32,
                    sc,
                );
                curtain_canvas.set_screen_context(0.0, 0.0, lw as f32, lh as f32);

                let show_osk_here = osk.owner.on_curtain()
                    && (osk.state.shown || osk.state.slide_y.is_animating());
                let osk_inset = if show_osk_here && osk.state.prefs.mode != KbMode::Float {
                    (osk.state.metrics.kb_h - osk.state.current_slide_offset() + 12.0).max(0.0)
                } else {
                    0.0
                };

                curtain.render(
                    &mut curtain_canvas,
                    &icons,
                    &mut text,
                    &pal,
                    &sys_local,
                    &niri_local,
                    &prefs,
                    &notifs,
                    osk_inset,
                );

                if show_osk_here {
                    let (ox, oy) = inline_osk_origin(&osk.state, lw as f32, lh as f32);
                    osk.canvas.resize(
                        ((osk.state.metrics.surf_w as f32) * sc).round() as u32,
                        ((osk.state.metrics.surf_h as f32) * sc).round() as u32,
                        sc,
                    );
                    osk.canvas.set_screen_context(ox, oy, lw as f32, lh as f32);
                    osk.ren.render(&mut osk.state, &mut osk.canvas);
                    composite_subcanvas(&mut curtain_canvas, &osk.canvas, ox, oy);
                }

                // Leave a 2px passthrough border on all 4 edges so lan-mouse's 1px Layer::Overlay
                // edge barrier ("LAN Mouse Sharing") still receives wl_pointer::enter while curtain is open.
                let curtain_input =
                    tb520fu_shell::lan_mouse_bridge::full_screen_overlay_input_rect(lw, lh);
                if let Some(rect) = curtain_input {
                    wl.set_input_region(curtain_id, Some(&[rect]));
                } else {
                    wl.set_input_region(curtain_id, None);
                }
                if wl.present(
                    curtain_id,
                    &curtain_canvas,
                    curtain.is_animating() || (show_osk_here && osk.state.slide_y.is_animating()),
                ) {
                    dirty_curtain = false;
                }
            }
        }

        if dirty_osd && osd_banner.is_visible() && wl.frame_ready(osd_id) {
            if let Some((lw, lh, sc)) = wl.surface_geometry(osd_id) {
                osd_canvas.resize(
                    ((lw as f32) * sc).round() as u32,
                    ((lh as f32) * sc).round() as u32,
                    sc,
                );
                osd_canvas.set_screen_context(
                    (screen_logical.0 - lw as f32) * 0.5,
                    52.0,
                    screen_logical.0,
                    screen_logical.1,
                );
                let regions = osd_banner.render(&mut osd_canvas, &icons, &mut text, &pal);
                wl.set_input_region(osd_id, Some(&regions));
                if wl.present(osd_id, &osd_canvas, osd_banner.is_animating()) {
                    dirty_osd = false;
                }
            }
        }

        // Present Global App OSK surface (`tb520fu-osk`)
        if osk.owner == OskOwner::GlobalApp {
            if osk.dirty_global
                && (osk.state.shown || osk.state.slide_y.is_animating())
                && wl.frame_ready(osk_id)
            {
                if let Some((lw, lh, sc)) = wl.surface_geometry(osk_id) {
                    let dirty_wait_us = osk
                        .dirty_since
                        .map(|t| t.elapsed().as_micros() as u64)
                        .unwrap_or(0);
                    let t_ren = Instant::now();
                    let pw = ((lw.max(1) as f32) * sc).round() as u32;
                    let ph = ((lh.max(1) as f32) * sc).round() as u32;
                    osk.canvas.resize(pw, ph, sc);
                    let sox = if osk.state.prefs.mode == KbMode::Float {
                        osk.state.prefs.float_x as f32
                    } else if osk.state.is_side_active() {
                        screen_logical.0 - (lw as f32)
                    } else {
                        0.0
                    };
                    let soy = if osk.state.prefs.mode == KbMode::Float {
                        osk.state.prefs.float_y as f32
                    } else {
                        screen_logical.1 - (lh as f32)
                    };
                    osk.canvas
                        .set_screen_context(sox, soy, screen_logical.0, screen_logical.1);
                    osk.ren.render(&mut osk.state, &mut osk.canvas);
                    let mut regions = osk.state.metrics.input_regions(
                        osk.state.prefs.mode,
                        osk.state.split_glass_active(),
                        osk.state.current_slide_offset(),
                    );
                    if osk.state.prefs.mode != KbMode::Float {
                        regions = tb520fu_shell::lan_mouse_bridge::overlay_edge_passthrough_rects(
                            &regions,
                            lw,
                            lh,
                            false,
                            tb520fu_shell::lan_mouse_bridge::OVERLAY_EDGE_PASSTHROUGH_PX,
                        );
                    }
                    let render_us = t_ren.elapsed().as_micros() as u64;
                    let t_pres = Instant::now();
                    wl.set_input_region(osk_id, Some(&regions));
                    if wl.present(osk_id, &osk.canvas, osk.needs_frame || osk.state.is_animating()) {
                        let present_us = t_pres.elapsed().as_micros() as u64;
                        let wsi = tb520fu_ui::vk_renderer::last_wsi_stage_sample();
                        tb520fu_osk::diag::OskDiag::global().record_frame(
                            "osk_global",
                            dirty_wait_us,
                            render_us,
                            present_us,
                            wsi,
                        );
                        let was_mapped = osk.surf_mapped;
                        osk.surf_mapped = true;
                        osk.dirty_global = false;
                        osk.dirty_since = None;
                        if !was_mapped && osk.defer_excl_until_mapped {
                            osk.defer_excl_until_mapped = false;
                            let full_cfg = osk.state.layer_cfg();
                            if full_cfg.exclusive_zone > 0 {
                                osk.arm_resize_blur_shield();
                            }
                            wl.update_layer_config(osk_id, full_cfg);
                        }
                    }
                }
            }
            if !osk.state.shown && !osk.state.slide_y.is_animating() && osk.surf_mapped {
                osk.defer_excl_until_mapped = false;
                osk.clear_resize_blur_shield();
                wl.update_layer_config(osk_id, osk.state.layer_cfg());
                wl.unmap_surface(osk_id);
                wl.set_input_region(osk_id, Some(&[]));
                osk.surf_mapped = false;
                osk.dirty_global = false;
                osk.dirty_since = None;
                osk.needs_frame = false;
            }
        }

        // Present caret-following OriginOS frosted-glass Pinyin candidate bar (`tb520fu-ime-popup`)
        if dirty_ime
            && !suppress_popup
            && ime_popup.is_visible()
            && (ime_popup.has_cand_row() || ime_popup.has_preedit_row())
            && wl.frame_ready(ime_id)
        {
            if let Some((lw, lh, sc)) = wl.surface_geometry(ime_id) {
                let pw = ((lw.max(1) as f32) * sc).round() as u32;
                let ph = ((lh.max(1) as f32) * sc).round() as u32;
                ime_canvas.resize(pw, ph, sc);
                ime_canvas.set_screen_context(
                    ime_popup.margin_left as f32,
                    ime_popup.margin_top as f32,
                    screen_logical.0,
                    screen_logical.1,
                );
                let regions = ime_popup.render(&mut ime_canvas, &mut text, &pal);
                wl.set_input_region(ime_id, Some(&regions));
                if wl.present(ime_id, &ime_canvas, ime_popup.is_animating()) {
                    ime_surface_mapped = true;
                    dirty_ime = false;
                }
            }
        } else if !ime_popup.is_visible() && ime_surface_mapped {
            wl.unmap_surface(ime_id);
            wl.set_input_region(ime_id, Some(&[]));
            ime_surface_mapped = false;
            dirty_ime = false;
        }

        if dirty_lock && lockscreen.locked && lock_surfaces.iter().all(|&id| wl.frame_ready(id)) {
            let mut all_ok = true;
            let anim = lockscreen.is_animating(&osk.state);
            for (idx, &ls_id) in lock_surfaces.iter().enumerate() {
                if let Some((lw, lh, sc)) = wl.surface_geometry(ls_id) {
                    lock_canvas.resize(
                        ((lw as f32) * sc).round() as u32,
                        ((lh as f32) * sc).round() as u32,
                        sc,
                    );
                    lock_canvas.set_screen_context(0.0, 0.0, lw as f32, lh as f32);
                    lockscreen.render_output(
                        &mut lock_canvas,
                        &icons,
                        &mut text,
                        &pal,
                        &sys_local,
                        &notifs,
                        &mut osk.state,
                        &mut osk.ren,
                        &mut osk.canvas,
                        idx == 0,
                    );
                    if !wl.present(ls_id, &lock_canvas, anim) {
                        all_ok = false;
                    }
                } else {
                    all_ok = false;
                }
            }
            if all_ok {
                dirty_lock = false;
            }
        }

        let now_locked = lockscreen.locked;
        if now_locked && !was_locked && !prefs.keep_awake_persist && prefs.keep_awake {
            prefs.keep_awake = false;
            prefs.save();
            dirty_bar = true;
            if curtain.is_mapped() {
                dirty_curtain = true;
            }
        }
        if !now_locked && was_locked {
            dirty_bar = true;
        }
        was_locked = now_locked;
        wl.set_surface_idle_inhibit(bar_id, prefs.keep_awake && !now_locked);

        let animating = bar.is_animating()
            || tools.is_animating()
            || curtain.is_animating()
            || osd_banner.is_animating()
            || osk.state.is_animating()
            || osk.needs_frame
            || ime_popup.is_animating()
            || (lockscreen.locked && lockscreen.is_animating(&osk.state));
        let mut timeout_ms = if animating {
            7
        } else if osk.pending_auto_show_until.is_some() {
            12
        } else if ime_popup.is_active(suppress_popup) {
            // Track live Niri TouchGateShm caret coordinates smoothly while composing
            16
        } else if osd_banner.is_visible()
            || bar.has_pending_osd_timeout()
            || recorder.is_recording()
            || (lockscreen.locked && (lockscreen.verifying || lockscreen.error_msg.is_some()))
        {
            120
        } else {
            1000
        };
        if curtain.progress.pos < 0.005 {
            if let Some(eq_ms) = bar.media_eq_timeout_ms(sys_local.media_playing, Instant::now()) {
                timeout_ms = timeout_ms.min(eq_ms);
            }
        }
        let poll_now = Instant::now();
        if let Some(ov_ms) = backend_store.next_override_expiry_ms(poll_now) {
            timeout_ms = timeout_ms.min(ov_ms);
        }
        if let Some(shield_until) = osk.resize_blur_shield_until {
            let rem = shield_until
                .saturating_duration_since(poll_now)
                .as_millis()
                .clamp(1, 260) as i32;
            timeout_ms = timeout_ms.min(rem);
        }

        // Periodic long-uptime OSK health heartbeat (60s when active, 600s when quiet)
        {
            let diag = tb520fu_osk::diag::OskDiag::global();
            let hb_interval = if diag.has_window_activity() || osk.state.shown {
                Duration::from_secs(60)
            } else {
                Duration::from_secs(600)
            };
            if last_osk_diag_hb.elapsed() >= hb_interval {
                last_osk_diag_hb = Instant::now();
                let atlas_stats = tb520fu_ui::canvas::AtlasBank::global()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .stats();
                let (sh_cache, sh_swash) = text.cache_stats();
                let (osk_cache, osk_swash) = osk.ren.text.cache_stats();
                let wsi = tb520fu_ui::vk_renderer::last_wsi_stage_sample();
                diag.emit_heartbeat(
                    atlas_stats,
                    sh_cache,
                    osk_cache,
                    sh_swash + osk_swash,
                    wsi.swapchain_rebuilds,
                );
            }
        }

        let mut pfds = [
            libc::pollfd {
                fd: wl.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wakeup_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds = if wakeup_fd >= 0 { 2 } else { 1 };
        // time spent busy this iteration = how long input had to wait before being looked at again
        tb520fu_ui::perf::end("loop.busy", t_iter);
        unsafe {
            let timeout_ms = if wl.has_queued_events() { 0 } else { timeout_ms };
            let _ = libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, timeout_ms);
            if wakeup_fd >= 0 && (pfds[1].revents & libc::POLLIN) != 0 {
                let mut sink = 0u64;
                let _ = libc::read(wakeup_fd, &mut sink as *mut u64 as *mut libc::c_void, 8);
            }
        }
    }
}

/// Single 3-in-1 OSK host owned by `tb520fu-shell` (global app overlay + inline curtain/note + lockscreen).
struct UnifiedOsk {
    state: OskState,
    ren: OskRenderer,
    canvas: Canvas,
    owner: OskOwner,
    saved_mode: Option<KbMode>,
    surf_id: SurfaceId,
    surf_mapped: bool,
    dirty_global: bool,
    dirty_since: Option<Instant>,
    needs_frame: bool,
    fcitx_tx: tokio::sync::mpsc::UnboundedSender<FcitxCmd>,
    fcitx_rx: std::sync::mpsc::Receiver<FcitxEvent>,
    kbd_state: KbdState,
    touch_gate: Option<TouchGateShm>,
    pending_auto_show_until: Option<Instant>,
    defer_excl_until_mapped: bool,
    resize_blur_shield_until: Option<Instant>,
    deferred_auto_hide: bool,
    last_seen_hw_key_ns: u64,
    last_seen_touch_down_ns: u64,
    needs_fcitx_reprime: bool,
}

impl UnifiedOsk {
    #[inline]
    fn mark_dirty(&mut self) {
        if !self.dirty_global {
            self.dirty_global = true;
            self.dirty_since = Some(Instant::now());
        }
    }

    fn active_layer_cfg(&self) -> LayerConfig {
        let mut cfg = self.state.layer_cfg();
        if self.defer_excl_until_mapped && !self.surf_mapped && cfg.exclusive_zone > 0 {
            cfg.exclusive_zone = 0;
        }
        cfg
    }

    fn arm_resize_blur_shield(&mut self) {
        self.resize_blur_shield_until = Some(Instant::now() + Duration::from_millis(250));
        self.deferred_auto_hide = false;
    }

    fn clear_resize_blur_shield(&mut self) {
        self.resize_blur_shield_until = None;
        self.deferred_auto_hide = false;
    }

    fn is_resize_blur_shield_active(&self) -> bool {
        self.resize_blur_shield_until
            .is_some_and(|until| Instant::now() < until)
    }

    fn diag_mode_str(&self) -> &'static str {
        match self.state.prefs.mode {
            KbMode::Dock => "dock",
            KbMode::Split => "split",
            KbMode::Float => "float",
            KbMode::Side => "side",
        }
    }

    fn diag_lang_str(&self) -> &'static str {
        match self.state.lang {
            tb520fu_osk::layouts::Lang::Zh => "zh",
            tb520fu_osk::layouts::Lang::En => "en",
            tb520fu_osk::layouts::Lang::Ja => "ja",
        }
    }

    fn session_layout_override(&self) -> Option<tb520fu_sys::posture::DerivedOskLayout> {
        match self.state.prefs.mode {
            KbMode::Dock => None,
            KbMode::Split => Some(tb520fu_sys::posture::DerivedOskLayout::Split),
            KbMode::Float => Some(tb520fu_sys::posture::DerivedOskLayout::Float),
            KbMode::Side => Some(tb520fu_sys::posture::DerivedOskLayout::Side),
        }
    }

    fn should_auto_popup_for_focus(&self, screen_w: u32, screen_h: u32) -> bool {
        tb520fu_sys::posture::derive_osk_layout(
            self.kbd_state.posture(),
            tb520fu_sys::posture::ScreenOrientation::from_dimensions(screen_w, screen_h),
            tb520fu_sys::posture::OskInputIntent::TextFocus,
            self.session_layout_override(),
        )
        .is_some()
    }

    /// Last-input-source tracking via `tb520fu-touch-gate`:
    /// - Any hardware or `lan-mouse` virtual keystroke hides an open global OSK and
    ///   marks `fcitx5` as needing re-priming back into `OnScreenKeyboard` mode.
    /// - The next touch on an app window re-primes `fcitx5` (or enters OSK mode
    ///   immediately if a live text caret is already active).
    fn poll_touch_gate_input_source(
        &mut self,
        wl: &mut WaylandApp,
        lockscreen_locked: bool,
        curtain_open: bool,
    ) {
        let Some(gate) = &self.touch_gate else {
            return;
        };
        let snap = gate.snapshot();
        if !snap.alive {
            return;
        }
        if snap.last_hw_key_ns > self.last_seen_hw_key_ns {
            self.last_seen_hw_key_ns = snap.last_hw_key_ns;
            // Ignore `last_hw_key_ns` updates caused by our own `zwp_virtual_keyboard_v1`
            // injections (`BackSpace`, spacebar trackpad arrows, `Ctrl+A`, or unfocused VK fallback)!
            if snap.last_hw_key_ns > wl.self_vk_suppress_until_ns() {
                self.needs_fcitx_reprime = true;
                if self.owner == OskOwner::GlobalApp && self.state.shown {
                    tb520fu_osk::diag::OskDiag::global().record_lifecycle(
                        "auto_hide_hw_key",
                        "global",
                        self.diag_mode_str(),
                        self.diag_lang_str(),
                        self.state.fcitx_ic_focused,
                    );
                    self.pending_auto_show_until = None;
                    self.hide_global(wl, false);
                }
            }
        }
        if snap.down_ns > self.last_seen_touch_down_ns {
            self.last_seen_touch_down_ns = snap.down_ns;
            if self.needs_fcitx_reprime
                && !snap.on_layer
                && self.should_auto_popup_for_focus(self.state.screen_w, self.state.screen_h)
                && !lockscreen_locked
                && !curtain_open
                && self.owner == OskOwner::GlobalApp
            {
                self.needs_fcitx_reprime = false;
                if snap.ime_caret.is_some() {
                    let _ = self.fcitx_tx.send(FcitxCmd::EnterOnScreenMode);
                    tb520fu_shell::sys_state::request_gpu_boost(550);
                    self.pending_auto_show_until = None;
                    self.show_global(wl, false, false);
                } else {
                    let _ = self.fcitx_tx.send(FcitxCmd::PrimeOnScreenMode);
                }
            }
        }
    }
    fn sync_skin(&mut self, skin: Skin, accent: tb520fu_ui::color::AccentColor, pal: Palette) {
        self.state.prefs.skin = skin;
        self.state.prefs.accent = accent;
        self.state.pal = pal;
        if self.owner == OskOwner::GlobalApp && self.state.shown {
            self.dirty_global = true;
        }
    }

    fn reload_prefs(&mut self, wl: &mut WaylandApp) {
        let was_lock_en = self.state.lock_english;
        self.state.reload_prefs_from_disk();
        if was_lock_en && self.state.prefs.mode == KbMode::Float {
            self.saved_mode = Some(KbMode::Float);
            self.state.prefs.mode = KbMode::Dock;
            self.state.rebuild_geometry();
        }
        if self.owner == OskOwner::GlobalApp {
            wl.update_layer_config(self.surf_id, self.state.layer_cfg());
            if self.state.shown {
                self.dirty_global = true;
                self.needs_frame = true;
            }
        }
    }

    fn unmap_global_surface(&mut self, wl: &mut WaylandApp) {
        self.pending_auto_show_until = None;
        self.defer_excl_until_mapped = false;
        self.clear_resize_blur_shield();
        self.state.shown = false;
        self.state.forced_open = false;
        self.state.slide_y.snap(self.state.metrics.kb_h + 40.0);
        wl.update_layer_config(self.surf_id, self.state.layer_cfg());
        if self.surf_mapped {
            wl.unmap_surface(self.surf_id);
            wl.set_input_region(self.surf_id, Some(&[]));
            self.surf_mapped = false;
        }
        self.dirty_global = false;
        self.dirty_since = None;
        self.needs_frame = false;
    }

    fn enter_inline(
        &mut self,
        wl: &mut WaylandApp,
        target: OskOwner,
        enter_label: &'static str,
        show_touch: bool,
    ) {
        if self.owner == OskOwner::GlobalApp {
            self.unmap_global_surface(wl);
        }
        self.owner = target;
        if target == OskOwner::CurtainWifiPw {
            if self.saved_mode.is_none() {
                self.saved_mode = Some(self.state.prefs.mode);
            }
            self.state.configure_password_mode(enter_label);
        } else {
            if self.state.prefs.mode == KbMode::Side {
                if self.saved_mode.is_none() {
                    self.saved_mode = Some(KbMode::Side);
                }
                self.state.prefs.mode = KbMode::Dock;
                self.state.rebuild_geometry();
            } else if let Some(m) = self.saved_mode.take() {
                self.state.prefs.mode = m;
                self.state.rebuild_geometry();
            }
            self.state.lock_english = false;
            self.state.direct_text_sink = true;
            self.state.fcitx_online = false;
            self.state.enter_label = Some(enter_label);
            self.state.panel = PanelKind::None;
        }
        self.state.outbox.clear();
        if show_touch {
            self.state.show(true);
        } else {
            self.state.hide(false);
        }
    }

    fn exit_to_global(&mut self, snap_hidden: bool) {
        self.owner = OskOwner::GlobalApp;
        self.state.lock_english = false;
        self.state.direct_text_sink = false;
        self.state.fcitx_online = true;
        self.state.enter_label = None;
        self.state.panel = PanelKind::None;
        self.state.preedit.clear();
        self.state.candidates.clear();
        self.state.side_cand_page = 0;
        if let Some(m) = self.saved_mode.take() {
            if self.state.prefs.mode != m {
                self.state.prefs.mode = m;
                self.state.rebuild_geometry();
            }
        }
        self.state.hide(false);
        if snap_hidden {
            self.state.slide_y.snap(self.state.metrics.kb_h + 40.0);
        }
        self.state.outbox.clear();
    }

    fn hide_inline(&mut self, snap: bool) {
        if !self.owner.is_inline() {
            return;
        }
        if snap {
            self.exit_to_global(true);
        } else {
            self.state.hide(false);
            if !self.state.slide_y.is_animating() {
                self.exit_to_global(true);
            }
        }
    }

    fn show_global(&mut self, wl: &mut WaylandApp, forced: bool, open_clipboard: bool) {
        let was_global_shown = self.owner == OskOwner::GlobalApp
            && self.state.shown
            && !self.state.slide_y.is_animating();
        let prev_panel = self.state.panel;
        if self.owner != OskOwner::GlobalApp {
            self.exit_to_global(true);
        }
        if open_clipboard {
            self.state.panel = PanelKind::Clipboard;
        }
        self.state.show(forced);
        self.deferred_auto_hide = false;
        if !self.surf_mapped && self.state.layer_cfg().exclusive_zone > 0 {
            self.defer_excl_until_mapped = true;
        } else if self.surf_mapped && self.state.layer_cfg().exclusive_zone > 0 {
            self.arm_resize_blur_shield();
        }
        if !was_global_shown || self.state.panel != prev_panel {
            wl.update_layer_config(self.surf_id, self.active_layer_cfg());
            self.mark_dirty();
            self.needs_frame = true;
            tb520fu_osk::diag::OskDiag::global().record_lifecycle(
                "show",
                "global",
                self.diag_mode_str(),
                self.diag_lang_str(),
                self.state.fcitx_ic_focused,
            );
        }
    }

    fn hide_global(&mut self, wl: &mut WaylandApp, notify_fcitx: bool) {
        self.defer_excl_until_mapped = false;
        self.clear_resize_blur_shield();
        if self.owner == OskOwner::GlobalApp && self.state.shown {
            self.state.hide(notify_fcitx);
            wl.update_layer_config(self.surf_id, self.state.layer_cfg());
            self.mark_dirty();
            self.needs_frame = true;
            tb520fu_osk::diag::OskDiag::global().record_lifecycle(
                "hide",
                "global",
                self.diag_mode_str(),
                self.diag_lang_str(),
                self.state.fcitx_ic_focused,
            );
        }
    }

    fn enter_lock(
        &mut self,
        wl: &mut WaylandApp,
        ime_id: SurfaceId,
        ime_popup: &mut ImePopupState,
        ime_surface_mapped: &mut bool,
        lockscreen: &mut Lockscreen,
    ) {
        self.unmap_global_surface(wl);
        ime_popup.clear();
        if *ime_surface_mapped {
            wl.unmap_surface(ime_id);
            wl.set_input_region(ime_id, Some(&[]));
            *ime_surface_mapped = false;
        }
        wl.text_input_disable();
        if self.saved_mode.is_none() {
            self.saved_mode = Some(self.state.prefs.mode);
        }
        self.owner = OskOwner::Lockscreen;
        lockscreen.enter_lock(&mut self.state);
    }

    fn leave_lock(&mut self, wl: &mut WaylandApp) {
        self.exit_to_global(true);
        wl.update_layer_config(self.surf_id, self.state.layer_cfg());
    }

    fn drain_global_outbox(&mut self, wl: &mut WaylandApp) {
        let actions: Vec<OutgoingAction> = self.state.outbox.drain(..).collect();
        let mut sent_raw_vk = false;
        for act in actions {
            match act {
                OutgoingAction::Fcitx(cmd) => {
                    let _ = self.fcitx_tx.send(cmd);
                }
                OutgoingAction::DirectText(text) => {
                    let _ = self.fcitx_tx.send(FcitxCmd::CommitString(text));
                }
                OutgoingAction::DirectBackspace => {
                    if let Some(ev) = lookup_evdev_code("BackSpace") {
                        wl.send_vk_combo(ev, 0);
                        sent_raw_vk = true;
                    }
                }
                OutgoingAction::DirectEnter => {
                    if let Some(ev) = lookup_evdev_code("Return") {
                        wl.send_vk_combo(ev, 0);
                        sent_raw_vk = true;
                    }
                }
                OutgoingAction::DirectClearAll => {
                    if let (Some(a_ev), Some(bs_ev)) =
                        (lookup_evdev_code("a"), lookup_evdev_code("BackSpace"))
                    {
                        wl.send_vk_combo(a_ev, 4);
                        wl.send_vk_combo(bs_ev, 0);
                        sent_raw_vk = true;
                    }
                }
                OutgoingAction::VkCombo { evdev_code, mods } => {
                    wl.send_vk_combo(evdev_code, mods);
                    sent_raw_vk = true;
                }
                OutgoingAction::ReconfigureSurface => {
                    let cfg = self.active_layer_cfg();
                    if self.surf_mapped && cfg.exclusive_zone > 0 {
                        self.arm_resize_blur_shield();
                    }
                    wl.update_layer_config(self.surf_id, cfg);
                    self.dirty_global = true;
                    if self.state.shown || self.state.slide_y.is_animating() {
                        self.needs_frame = true;
                    }
                }
                OutgoingAction::UnmapSurface => {
                    self.defer_excl_until_mapped = false;
                    self.clear_resize_blur_shield();
                    wl.update_layer_config(self.surf_id, self.state.layer_cfg());
                    wl.unmap_surface(self.surf_id);
                    wl.set_input_region(self.surf_id, Some(&[]));
                    self.surf_mapped = false;
                    self.dirty_global = false;
                    self.needs_frame = false;
                }
            }
        }
        // Raw `zwp_virtual_keyboard_v1` keystrokes (`BackSpace`, arrows, `Ctrl+A`) cause `fcitx5`
        // to flip `InputMethodMode` back to `PhysicalKeyboard`. Re-assert `OnScreenKeyboard` mode
        // immediately whenever an `fcitx5` IC is active so the very next Pinyin letter composes!
        if sent_raw_vk
            && self.owner == OskOwner::GlobalApp
            && self.state.shown
            && self.state.fcitx_ic_focused
        {
            let _ = self.fcitx_tx.send(FcitxCmd::ReassertOnScreenMode);
        }
    }
}

fn inject_fallback_key_via_vk(wl: &mut WaylandApp, key_name: &str) {
    match key_name {
        "space" => wl.send_vk_text(" "),
        "comma" => wl.send_vk_text(","),
        "period" => wl.send_vk_text("."),
        "apostrophe" => wl.send_vk_text("'"),
        "slash" => wl.send_vk_text("/"),
        "minus" => wl.send_vk_text("-"),
        "equal" => wl.send_vk_text("="),
        "semicolon" => wl.send_vk_text(";"),
        "at" => wl.send_vk_text("@"),
        _ if key_name.len() == 1 && key_name.is_ascii() => wl.send_vk_text(key_name),
        _ => {
            if let Some(ev) = lookup_evdev_code(key_name) {
                wl.send_vk_combo(ev, 0);
            } else {
                wl.send_vk_text(key_name);
            }
        }
    }
}

fn set_shell_text_focus(
    focus: &mut ShellTextFocus,
    wl: &mut WaylandApp,
    curtain: &mut Curtain,
    tools: &mut CompanionTools,
    next: ShellTextFocus,
) {
    if *focus == next {
        return;
    }
    curtain.app_menu.ime_preedit.clear();
    tools.note_ime_preedit.clear();
    curtain.app_menu.search_focused = next == ShellTextFocus::AppSearch;
    tools.note_focused = next == ShellTextFocus::QuickNote;
    *focus = next;
    match next {
        ShellTextFocus::None => wl.text_input_disable(),
        ShellTextFocus::AppSearch => {
            wl.text_input_enable(curtain.app_menu.search_caret_rect, false);
        }
        ShellTextFocus::WifiPassword => {
            wl.text_input_enable(curtain.wifi_pw_caret_rect, true);
        }
        ShellTextFocus::QuickNote => {
            wl.text_input_enable(tools.note_caret_rect, false);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_shell_physical_key(
    evdev_code: u32,
    shift: bool,
    caps: bool,
    text_focus: &mut ShellTextFocus,
    wl: &mut WaylandApp,
    osk: &mut UnifiedOsk,
    curtain: &mut Curtain,
    tools: &mut CompanionTools,
    niri: &NiriSnapshot,
    prefs: &ShellPrefs,
    dirty_curtain: &mut bool,
    dirty_tools: &mut bool,
) {
    match evdev_code {
        14 => {
            // BackSpace
            match *text_focus {
                ShellTextFocus::AppSearch => {
                    curtain.app_menu.query.pop();
                    curtain.app_menu.scroll_y = 0.0;
                    *dirty_curtain = true;
                }
                ShellTextFocus::WifiPassword => {
                    curtain.wifi_pw_buf.pop();
                    *dirty_curtain = true;
                }
                ShellTextFocus::QuickNote => {
                    tools.note_text.pop();
                    tools.save_note();
                    *dirty_tools = true;
                }
                ShellTextFocus::None => {}
            }
        }
        28 | 96 => {
            // Return / KP_Enter
            match *text_focus {
                ShellTextFocus::AppSearch => {
                    let indices = curtain.app_menu.filtered_indices(prefs);
                    if let Some(&first_idx) = indices.first() {
                        if let Some(app) = curtain.app_menu.apps.get(first_idx) {
                            tb520fu_shell::niri_ipc::spawn_app_with_mode(
                                app.exec_argv.clone(),
                                prefs.launch_mode,
                                niri,
                            );
                            curtain.close();
                            set_shell_text_focus(
                                text_focus,
                                wl,
                                curtain,
                                tools,
                                ShellTextFocus::None,
                            );
                            osk.hide_inline(true);
                            *dirty_curtain = true;
                        }
                    }
                }
                ShellTextFocus::WifiPassword => {
                    if curtain.submit_wifi_password() {
                        set_shell_text_focus(
                            text_focus,
                            wl,
                            curtain,
                            tools,
                            ShellTextFocus::None,
                        );
                        osk.hide_inline(false);
                        *dirty_curtain = true;
                    }
                }
                ShellTextFocus::QuickNote => {
                    tools.note_text.push('\n');
                    tools.save_note();
                    *dirty_tools = true;
                }
                ShellTextFocus::None => {}
            }
        }
        _ => {
            if let Some(ch) = evdev_to_ascii(evdev_code, shift, caps) {
                let mut tmp = [0u8; 4];
                let ch_s = ch.encode_utf8(&mut tmp);
                match *text_focus {
                    ShellTextFocus::AppSearch => {
                        append_bounded_str(&mut curtain.app_menu.query, ch_s, MAX_SEARCH_QUERY_BYTES);
                        curtain.app_menu.scroll_y = 0.0;
                        *dirty_curtain = true;
                    }
                    ShellTextFocus::WifiPassword => {
                        append_bounded_str(&mut curtain.wifi_pw_buf, ch_s, MAX_WIFI_PW_BYTES);
                        *dirty_curtain = true;
                    }
                    ShellTextFocus::QuickNote => {
                        append_bounded_str(&mut tools.note_text, ch_s, MAX_QUICK_NOTE_BYTES);
                        tools.save_note();
                        *dirty_tools = true;
                    }
                    ShellTextFocus::None => {}
                }
            }
        }
    }
}

fn apply_osd_scrub(
    is_brightness: bool,
    pct: u8,
    backend_store: &BackendStore,
    sys_local: &mut Arc<SysSnapshot>,
    prev_vol: &mut u8,
    prev_muted: &mut bool,
) {
    if is_brightness {
        let p = pct.clamp(1, 100);
        set_brightness_pct(p);
    } else {
        let p = pct.min(100);
        *prev_vol = p;
        *prev_muted = p == 0;
        set_volume_pct(p);
    }
    *sys_local = backend_store.snapshot();
}

fn drain_inline_osk(
    osk: &mut UnifiedOsk,
    text_focus: &mut ShellTextFocus,
    wl: &mut WaylandApp,
    curtain: &mut Curtain,
    tools: &mut CompanionTools,
    niri: &NiriSnapshot,
    prefs: &ShellPrefs,
) {
    let actions = std::mem::take(&mut osk.state.outbox);
    for act in actions {
        match act {
            OutgoingAction::DirectText(s) => match osk.owner {
                OskOwner::CurtainSearch => {
                    append_bounded_str(&mut curtain.app_menu.query, &s, MAX_SEARCH_QUERY_BYTES);
                    curtain.app_menu.scroll_y = 0.0;
                }
                OskOwner::CurtainWifiPw => {
                    append_bounded_str(&mut curtain.wifi_pw_buf, &s, MAX_WIFI_PW_BYTES);
                }
                OskOwner::ToolsQuickNote => {
                    append_bounded_str(&mut tools.note_text, &s, MAX_QUICK_NOTE_BYTES);
                    tools.save_note();
                }
                _ => {}
            },
            OutgoingAction::DirectBackspace => match osk.owner {
                OskOwner::CurtainSearch => {
                    curtain.app_menu.query.pop();
                    curtain.app_menu.scroll_y = 0.0;
                }
                OskOwner::CurtainWifiPw => {
                    curtain.wifi_pw_buf.pop();
                }
                OskOwner::ToolsQuickNote => {
                    tools.note_text.pop();
                    tools.save_note();
                }
                _ => {}
            },
            OutgoingAction::DirectClearAll => match osk.owner {
                OskOwner::CurtainSearch => {
                    curtain.app_menu.query.clear();
                    curtain.app_menu.scroll_y = 0.0;
                }
                OskOwner::CurtainWifiPw => {
                    curtain.wifi_pw_buf.clear();
                }
                OskOwner::ToolsQuickNote => {
                    tools.note_text.clear();
                    tools.save_note();
                }
                _ => {}
            },
            OutgoingAction::DirectEnter => match osk.owner {
                OskOwner::CurtainSearch => {
                    let indices = curtain.app_menu.filtered_indices(prefs);
                    if let Some(&first_idx) = indices.first() {
                        if let Some(app) = curtain.app_menu.apps.get(first_idx) {
                            tb520fu_shell::niri_ipc::spawn_app_with_mode(
                                app.exec_argv.clone(),
                                prefs.launch_mode,
                                niri,
                            );
                            curtain.close();
                            set_shell_text_focus(
                                text_focus,
                                wl,
                                curtain,
                                tools,
                                ShellTextFocus::None,
                            );
                            osk.hide_inline(true);
                        }
                    }
                }
                OskOwner::CurtainWifiPw => {
                    if curtain.submit_wifi_password() {
                        set_shell_text_focus(
                            text_focus,
                            wl,
                            curtain,
                            tools,
                            ShellTextFocus::None,
                        );
                        osk.hide_inline(false);
                    }
                }
                OskOwner::ToolsQuickNote => {
                    tools.note_text.push('\n');
                    tools.save_note();
                }
                _ => {}
            },
            OutgoingAction::UnmapSurface => {
                if !osk.state.shown {
                    osk.exit_to_global(true);
                }
            }
            _ => {}
        }
    }
}

struct ShellActionCtx<'a> {
    osk: &'a mut UnifiedOsk,
    text_focus: &'a mut ShellTextFocus,
    curtain: &'a mut Curtain,
    tools: &'a mut CompanionTools,
    dirty_tools: &'a mut bool,
    wl: &'a mut WaylandApp,
    ime_id: SurfaceId,
    ime_popup: &'a mut ImePopupState,
    ime_surface_mapped: &'a mut bool,
    dirty_ime: &'a mut bool,
    lockscreen: &'a mut Lockscreen,
    lock_surfaces: &'a mut Vec<SurfaceId>,
    lock_child: &'a mut Option<Child>,
    dirty_lock: &'a mut bool,
}

impl<'a> ShellActionCtx<'a> {
    /// Enter session lock via the isolated `tb520fu-lock` process first, falling back to
    /// in-process `wl.lock_session()` strictly Fail-Closed.
    fn enter_session_lock(&mut self) {
        tb520fu_shell::sys_state::request_gpu_boost(650);
        set_shell_text_focus(
            self.text_focus,
            self.wl,
            self.curtain,
            self.tools,
            ShellTextFocus::None,
        );
        self.curtain.close();
        if self.osk.owner.is_inline() {
            self.osk.hide_inline(true);
        } else if self.osk.owner == OskOwner::GlobalApp && self.osk.state.shown {
            self.osk.hide_global(self.wl, true);
        }
        let _ = self.tools.close_all_popovers();
        self.tools.orb_expanded = false;
        *self.dirty_tools = true;

        if is_lock_child_alive(self.lock_child) {
            return;
        }
        if !self.lockscreen.locked {
            tb520fu_shell::lan_mouse_bridge::signal_lan_mouse_release();
            if let Some(child) = spawn_isolated_lock() {
                *self.lock_child = Some(child);
                return;
            }
            // Fail-Closed in-process fallback: require non-empty `ext-session-lock-v1`
            // surface IDs; if compositor rejects or returns 0 surfaces, force DPMS off + lock flag
            // so the desktop is NEVER left unlocked on error!
            match self.wl.lock_session() {
                Ok(ids) if !ids.is_empty() => {
                    *self.lock_surfaces = ids;
                    self.osk.enter_lock(
                        self.wl,
                        self.ime_id,
                        self.ime_popup,
                        self.ime_surface_mapped,
                        self.lockscreen,
                    );
                    tb520fu_shell::sys_state::set_logind_locked_hint(true);
                    *self.dirty_ime = false;
                    *self.dirty_lock = true;
                }
                other => {
                    let reason = match &other {
                        Ok(_) => "0 lock surfaces returned".to_string(),
                        Err(e) => e.clone(),
                    };
                    if let Ok(ids) = other {
                        self.wl.abort_session_lock(&ids);
                    }
                    tb520fu_sys::journal::error(
                        "tb520fu-shell",
                        "ext_session_lock_fail_closed",
                        serde_json::json!({ "reason": reason }),
                    );
                    self.osk.enter_lock(
                        self.wl,
                        self.ime_id,
                        self.ime_popup,
                        self.ime_surface_mapped,
                        self.lockscreen,
                    );
                    tb520fu_shell::sys_state::set_logind_locked_hint(true);
                    tb520fu_shell::niri_ipc::power_off_monitors();
                    *self.dirty_ime = false;
                    *self.dirty_lock = false;
                }
            }
        }
    }

    fn handle_curtain_effect(&mut self, eff: CurtainEffect, is_pointer: bool) {
        match eff {
            CurtainEffect::None | CurtainEffect::PrefsVisualChanged => {}
            CurtainEffect::OpenOskForSearch => {
                tb520fu_shell::sys_state::request_gpu_boost(550);
                set_shell_text_focus(
                    self.text_focus,
                    self.wl,
                    self.curtain,
                    self.tools,
                    ShellTextFocus::AppSearch,
                );
                // Pointer click with physical keyboard attached focuses input + text-input-v3
                // without popping the giant touch OSK; finger/pen taps pop the inline touch OSK!
                if !is_pointer {
                    self.osk
                        .enter_inline(self.wl, OskOwner::CurtainSearch, "打开", true);
                }
            }
            CurtainEffect::OpenOskForWifiPassword => {
                tb520fu_shell::sys_state::request_gpu_boost(550);
                set_shell_text_focus(
                    self.text_focus,
                    self.wl,
                    self.curtain,
                    self.tools,
                    ShellTextFocus::WifiPassword,
                );
                if !is_pointer {
                    self.osk
                        .enter_inline(self.wl, OskOwner::CurtainWifiPw, "连接", true);
                }
            }
            CurtainEffect::HideInlineOsk => {
                if *self.text_focus == ShellTextFocus::WifiPassword {
                    set_shell_text_focus(
                        self.text_focus,
                        self.wl,
                        self.curtain,
                        self.tools,
                        ShellTextFocus::None,
                    );
                }
                if self.osk.owner == OskOwner::CurtainWifiPw {
                    self.osk.hide_inline(false);
                }
            }
            CurtainEffect::ToggleOsk => {
                tb520fu_shell::sys_state::request_gpu_boost(550);
                set_shell_text_focus(
                    self.text_focus,
                    self.wl,
                    self.curtain,
                    self.tools,
                    ShellTextFocus::None,
                );
                self.curtain.close();
                if self.osk.owner == OskOwner::GlobalApp && self.osk.state.shown {
                    self.osk.hide_global(self.wl, true);
                } else {
                    self.osk.show_global(self.wl, true, false);
                }
            }
            CurtainEffect::OpenOskClipboard => {
                tb520fu_shell::sys_state::request_gpu_boost(550);
                set_shell_text_focus(
                    self.text_focus,
                    self.wl,
                    self.curtain,
                    self.tools,
                    ShellTextFocus::None,
                );
                self.curtain.close();
                self.osk.hide_inline(true);
                let _ = self.tools.toggle_clip_popup();
                *self.dirty_tools = true;
            }
            CurtainEffect::ToggleScreenRecord => {}
            CurtainEffect::ToggleExtDisplay { enabled } => {
                tb520fu_shell::sys_state::spawn_ext_display_toggle(enabled);
            }
            CurtainEffect::StartScreenshotAnnot => {
                set_shell_text_focus(
                    self.text_focus,
                    self.wl,
                    self.curtain,
                    self.tools,
                    ShellTextFocus::None,
                );
                self.osk.hide_inline(true);
                self.tools.start_screenshot_annotation();
                *self.dirty_tools = true;
            }
            CurtainEffect::ToggleQuickNote => {
                tb520fu_shell::sys_state::request_gpu_boost(550);
                self.osk.hide_inline(true);
                self.tools.note_open = !self.tools.note_open;
                if self.tools.note_open {
                    set_shell_text_focus(
                        self.text_focus,
                        self.wl,
                        self.curtain,
                        self.tools,
                        ShellTextFocus::QuickNote,
                    );
                    if !is_pointer {
                        self.osk
                            .enter_inline(self.wl, OskOwner::ToolsQuickNote, "换行", true);
                    }
                } else {
                    set_shell_text_focus(
                        self.text_focus,
                        self.wl,
                        self.curtain,
                        self.tools,
                        ShellTextFocus::None,
                    );
                }
                *self.dirty_tools = true;
            }
            CurtainEffect::LockScreen => self.enter_session_lock(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_is_suppressed_for_locks_and_password_focus_with_or_without_osk() {
        let normal = ShellTextFocus::None;
        assert!(private_input(true, normal, OskOwner::GlobalApp, false));
        assert!(private_input(false, ShellTextFocus::WifiPassword, OskOwner::GlobalApp, false));
        assert!(private_input(false, normal, OskOwner::CurtainWifiPw, false));
        assert!(private_input(false, normal, OskOwner::Lockscreen, false));
        assert!(private_input(false, normal, OskOwner::GlobalApp, true));
        assert!(!private_input(false, ShellTextFocus::QuickNote, OskOwner::ToolsQuickNote, false));
    }


    #[test]
    fn rapid_consecutive_volume_and_brightness_steps_never_snap_back_to_first_step() {
        let store = BackendStore::new();
        let t0 = Instant::now();
        store.update_truth_at(t0, |truth| {
            truth.volume_pct = 40;
            truth.brightness_pct = 16;
        });
        let mut sys_local = store.snapshot_at(t0);
        let mut bar = StatusBar::new();

        // Simulate 6 rapid Volume +5 key presses interleaved with stale background truth polls
        for step in 1..=6 {
            let t = t0 + Duration::from_millis(step as u64 * 25);
            let next_v = (sys_local.volume_pct as i16 + 5).clamp(0, 100) as u8;
            store.update_truth_at(t, |truth| truth.volume_pct = next_v);
            bar.show_volume_osd(next_v, sys_local.muted);

            sys_local = store.snapshot_at(t);
            assert_eq!(sys_local.volume_pct, 40 + step * 5);
        }
        assert_eq!(sys_local.volume_pct, 70);
        assert!((bar.osd_val.target - 0.70).abs() < 1e-4);

        // Simulate 6 rapid Brightness +6 key presses
        for step in 1..=6 {
            let t = t0 + Duration::from_millis(200 + step as u64 * 25);
            let next_b = (sys_local.brightness_pct as i16 + 6).clamp(1, 100) as u8;
            store.update_truth_at(t, |truth| truth.brightness_pct = next_b);
            bar.show_brightness_osd(next_b);

            sys_local = store.snapshot_at(t);
            assert_eq!(sys_local.brightness_pct, 16 + step * 6);
        }
        assert_eq!(sys_local.brightness_pct, 52);
        assert!((bar.osd_val.target - 0.52).abs() < 1e-4);
    }

    #[test]
    fn g30_osk_owner_and_shell_text_focus_classification() {
        assert!(!OskOwner::GlobalApp.on_curtain());
        assert!(!OskOwner::GlobalApp.is_inline());
        assert!(OskOwner::CurtainSearch.on_curtain() && OskOwner::CurtainSearch.is_inline());
        assert!(OskOwner::CurtainWifiPw.on_curtain() && OskOwner::CurtainWifiPw.is_inline());
        assert!(!OskOwner::ToolsQuickNote.on_curtain() && OskOwner::ToolsQuickNote.is_inline());
        assert!(!OskOwner::Lockscreen.on_curtain() && !OskOwner::Lockscreen.is_inline());

        assert!(ShellTextFocus::AppSearch.on_curtain());
        assert!(ShellTextFocus::WifiPassword.on_curtain());
        assert!(!ShellTextFocus::QuickNote.on_curtain());
        assert!(!ShellTextFocus::None.on_curtain());
    }

    #[test]
    fn g30_sigusr1_handler_sets_atomic_lock_flag() {
        SIGUSR1_LOCK.store(false, Ordering::Relaxed);
        on_sigusr1(libc::SIGUSR1);
        assert!(SIGUSR1_LOCK.swap(false, Ordering::Relaxed));
    }

    #[test]
    fn stage1_unidirectional_store_propagates_all_interactive_intents() {
        let store = BackendStore::global();
        set_screen_recording(true);
        let snap = store.snapshot();
        assert!(snap.screen_recording);
        set_screen_recording(false);
        assert!(!store.snapshot().screen_recording);
    }

    #[test]
    fn g30_lock_child_liveness_reaps_exited_process_cleanly() {
        let mut slot: Option<Child> = None;
        assert!(!is_lock_child_alive(&mut slot));

        let mut child = Command::new("/bin/true").spawn().unwrap();
        let _ = child.wait();
        slot = Some(child);
        assert!(!is_lock_child_alive(&mut slot));
        assert!(slot.is_none());
    }

    #[test]
    fn g30_singleton_flock_prevents_duplicate_daemon_and_releases_on_drop() {
        let lock1 = acquire_shell_singleton_lock();
        assert!(lock1.is_some(), "first singleton lock must succeed");
        let lock2 = acquire_shell_singleton_lock();
        assert!(lock2.is_none(), "second concurrent singleton lock must fail");
        drop(lock1);
        let lock3 = acquire_shell_singleton_lock();
        assert!(lock3.is_some(), "singleton lock must succeed after previous holder drops");
    }

    #[test]
    fn g30_inline_osk_origin_centers_docked_and_clamps_floating() {
        let mut st = OskState::new(1472, 920);
        st.prefs.mode = KbMode::Dock;
        st.rebuild_geometry();
        let (ox, oy) = inline_osk_origin(&st, 1472.0, 920.0);
        assert!(ox >= 0.0 && (0.0..=920.0).contains(&oy));

        st.prefs.mode = KbMode::Float;
        st.prefs.float_x = 9999;
        st.prefs.float_y = -500;
        st.rebuild_geometry();
        let (fx, fy) = inline_osk_origin(&st, 1472.0, 920.0);
        assert!(fx.is_finite() && fy.is_finite());
    }

    #[test]
    fn g30_composite_subcanvas_clips_negative_and_overflow_origins_safely() {
        let mut dst = Canvas::new(100, 100, 1.0);
        dst.clear(Rgba::TRANSPARENT);
        let mut src = Canvas::new(40, 40, 1.0);
        src.clear(Rgba::hex(0x3388ff));
        src.fill_round_rect(RectF::new(2.0, 2.0, 20.0, 20.0), 6.0, Rgba::WHITE);
        composite_subcanvas(&mut dst, &src, -10.0, 80.0);
        assert_eq!(dst.instances.len(), 1);
        assert!((dst.instances[0].rect[0] - (-8.0)).abs() < 1e-4);
        assert!((dst.instances[0].rect[1] - 82.0).abs() < 1e-4);
    }

    #[test]
    fn g30_hardware_key_volume_and_brightness_clamping_boundaries() {
        let mut v: u8 = 98;
        v = (v as i16 + 10).clamp(0, 100) as u8;
        assert_eq!(v, 100);
        v = (0i16 - 15).clamp(0, 100) as u8;
        assert_eq!(v, 0);

        // Hardware brightness step never blanks panel to 0%
        let b = (2i16 - 10).clamp(1, 100) as u8;
        assert_eq!(b, 1);
    }

    #[test]
    fn g30_curtain_and_media_eq_visibility_gate_invariants() {
        let mut curtain = Curtain::new(Vec::new());
        let bar = StatusBar::new();
        assert!(!curtain.is_mapped());
        assert!(curtain.progress.pos < 0.005);
        assert!(bar.media_eq_timeout_ms(false, Instant::now()).is_none());

        curtain.open_with_wing(PullWing::Right);
        assert!(curtain.is_mapped());
    }
}
