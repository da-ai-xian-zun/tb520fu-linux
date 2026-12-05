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
use tb520fu_ui::clipboard::{spawn_native_clipboard_rich, ClipboardItem};
use tb520fu_ui::color::{Palette, Rgba, Skin};
use tb520fu_ui::haptics::{HapticEngine, HapticKind};
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::TextEngine;
use tb520fu_ui::touch_gate::{GateVerdict, TouchGateShm};
use tb520fu_ui::wayland::{KbFocus, LayerConfig, LayerKind, SurfaceId, UiEvent, WaylandApp};

use tb520fu_shell::curtain::{Curtain, CurtainEffect};
use tb520fu_shell::headless_png::run_headless_png;
use tb520fu_shell::ime_popup::ImePopupState;
use tb520fu_shell::lockscreen::{evdev_to_ascii, Lockscreen};
use tb520fu_shell::niri_ipc::{apply_portrait_policy, spawn_niri_listener, NiriSnapshot};
use tb520fu_shell::notifications::{BannerAction, BannerOsdView, HwOsdCmd, NotifItem, ShellBusEvent};
use tb520fu_shell::polkit_agent::{PolkitCmd, PolkitDialog, PolkitEvent};
use tb520fu_shell::recorder::ScreenRecorder;
use tb520fu_shell::statusbar::{
    BarAction, PullWing, StatusBar, BAR_HEIGHT, MEDIA_EQ_SUB_H, MEDIA_EQ_SUB_W,
};
use tb520fu_shell::stylus_tools::{CompanionTools, ToolEffect};
use tb520fu_shell::sys_state::{
    scan_desktop_apps, send_shell_ctrl_sock, set_brightness_pct, set_volume_pct,
    spawn_shell_async_runtime, sync_display_ctm_and_hz, toggle_mic_mute, toggle_mute, ShellPrefs,
    SysSnapshot,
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
    /// Inline inside `tb520fu-tools` polkit password dialog.
    ToolsPolkit,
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
            Self::CurtainSearch | Self::CurtainWifiPw | Self::ToolsQuickNote | Self::ToolsPolkit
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
    Polkit,
}

impl ShellTextFocus {
    #[inline]
    fn on_curtain(self) -> bool {
        matches!(self, Self::AppSearch | Self::WifiPassword)
    }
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
                    if spawn_isolated_lock(false).is_none() {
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
            "standby" => {
                if !send_shell_ctrl_sock("standby") && call_shell_dbus("StartStandby").is_err() {
                    let _ = spawn_isolated_lock(true);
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
                    "usage: tb520fu-shell [vol|mute|mic-mute|bri|lock|standby|console|notifications|close|annot|quicknote|get-prefs|set-pref|width-presets|--greeter|--render-png]"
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
                "usage: tb520fu-shell --render-png <out.png> [--scene desktop-topbar-bt|console-right|console-left-bt|console-wifi-light|island-quicknote|ime-popup|ime-popup-light|annot|lockscreen|standby]"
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

fn spawn_isolated_lock(standby: bool) -> Option<Child> {
    let bin = find_lock_binary()?;
    let mut cmd = Command::new(bin);
    if standby {
        cmd.arg("--standby");
    }
    cmd.spawn().ok()
}

fn signal_isolated_lock_standby(slot: &mut Option<Child>) -> bool {
    if !is_lock_child_alive(slot) {
        return false;
    }
    if let Some(child) = slot.as_ref() {
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGUSR2);
        }
        return true;
    }
    false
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
const MAX_POLKIT_PW_BYTES: usize = 256;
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

    let sys_shared = Arc::new(Mutex::new(SysSnapshot::default()));
    let bus_rx =
        spawn_shell_async_runtime(sys_shared.clone(), auto_rotate_flag.clone(), wakeup_opt, true);
    let (clip_item_tx, clip_rx) = std::sync::mpsc::channel::<ClipboardItem>();
    let clip_ctl = spawn_native_clipboard_rich(clip_item_tx, wakeup_opt);
    let mut recorder = ScreenRecorder::new();
    let (tray_tx, tray_rx) = tb520fu_shell::tray::spawn_tray_bridge(wakeup_opt);
    let (polkit_tx, polkit_rx) = tb520fu_shell::polkit_agent::spawn_polkit_agent(wakeup_opt);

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

    let kbd_state = KbdState::new();
    let (fcitx_tx, fcitx_rx) = spawn_fcitx_bridge(false, wakeup_opt, kbd_state.clone());
    spawn_kbd_watcher(kbd_state.clone(), fcitx_tx.clone());
    let touch_gate = TouchGateShm::open_or_create(None).ok();

    let mut osk = UnifiedOsk {
        state: osk_state,
        ren: OskRenderer::new(),
        canvas: Canvas::new(64, 64, 2.0),
        owner: OskOwner::GlobalApp,
        saved_mode: None,
        surf_id: osk_id,
        surf_mapped: false,
        dirty_global: false,
        needs_frame: false,
        fcitx_tx,
        fcitx_rx,
        kbd_state,
        touch_gate,
        pending_auto_show_until: None,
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
    let mut tools = CompanionTools::new();
    tools.set_wakeup_fd(wakeup_opt);
    tools.tray_tx = Some(tray_tx.clone());
    tools.polkit_tx = Some(polkit_tx.clone());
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

    let mut sys_local = sys_shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut niri_local = niri_shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
    bar.sync_media(&sys_local);
    bar.media_reveal.snap(bar.media_reveal.target);
    tools.sync_island(&sys_local);
    tools.island_reveal.snap(tools.island_reveal.target);
    let mut prev_vol = sys_local.volume_pct;
    let mut prev_muted = sys_local.muted;
    let mut prev_mic_muted = sys_local.mic_muted;
    let mut prev_bright = sys_local.brightness_pct;
    let mut last_hw_osd_at: Option<Instant> = None;
    let mut prev_pen_hover = sys_local.pen_hover;
    let mut prev_pen_seq = sys_local.pen_action_seq;
    let mut was_portrait: Option<bool> = None;
    let mut was_locked = false;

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
            act.enter_session_lock(false);
            ext_locked = is_lock_child_alive(&mut lock_child);
        }

        while let Ok(clip_item) = clip_rx.try_recv() {
            match clip_item {
                ClipboardItem::Text(clip_txt) => {
                    tools.clip_popup.push_text(clip_txt.clone());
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
                    tools.clip_popup.push_png(png_bytes);
                    if tools.clip_popup.open {
                        dirty_tools = true;
                    }
                }
            }
        }

        // Keep screen-recording duration capsule & state synchronized
        if recorder.poll_exited() {
            sys_local.screen_recording = false;
            if bar.set_recording_label(None) {
                dirty_bar = true;
            }
            if curtain.is_mapped() {
                dirty_curtain = true;
            }
        } else if recorder.is_recording() {
            sys_local.screen_recording = true;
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
                    tools.tray_menu = Some(TrayMenuState::new(item_id, nodes, ax, ay));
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

        // Polkit agent: modal password dialog lifecycle from the system-bus thread.
        while let Ok(pev) = polkit_rx.try_recv() {
            match pev {
                PolkitEvent::Begin(req) => {
                    if lockscreen.locked || ext_locked {
                        let _ = polkit_tx.send(PolkitCmd::Cancel { cookie: req.cookie });
                        continue;
                    }
                    tools.polkit = Some(PolkitDialog::new(req));
                    set_shell_text_focus(
                        &mut text_focus,
                        &mut wl,
                        &mut curtain,
                        &mut tools,
                        ShellTextFocus::Polkit,
                    );
                    if osk.kbd_state.should_prime() {
                        osk.enter_inline(&mut wl, OskOwner::ToolsPolkit, "认证", true);
                    }
                    dirty_tools = true;
                }
                PolkitEvent::Failure { cookie } => {
                    if let Some(pd) = &mut tools.polkit {
                        if pd.cookie == cookie {
                            pd.buf.clear();
                            pd.verifying = false;
                            pd.error = Some("密码错误，请重试".into());
                            dirty_tools = true;
                        }
                    }
                }
                PolkitEvent::Done { cookie } => {
                    if tools.polkit.as_ref().is_some_and(|p| p.cookie == cookie) {
                        tools.polkit = None;
                        if text_focus == ShellTextFocus::Polkit {
                            set_shell_text_focus(
                                &mut text_focus,
                                &mut wl,
                                &mut curtain,
                                &mut tools,
                                ShellTextFocus::None,
                            );
                        }
                        if osk.owner == OskOwner::ToolsPolkit {
                            osk.hide_inline(false);
                        }
                        dirty_tools = true;
                    }
                }
            }
        }

        // Drain Fcitx5 (`VirtualKeyboard1` + `org.kde.impanel2` kimpanel + `fyi.tb520fu.Osk` CLI) events
        while let Ok(fev) = osk.fcitx_rx.try_recv() {
            match fev {
                FcitxEvent::Kimpanel(kev) => {
                    if !lockscreen.locked && ime_popup.apply_event(kev) {
                        dirty_ime = true;
                    }
                }
                FcitxEvent::ShowRequested { forced } => {
                    if lockscreen.locked {
                        continue;
                    }
                    if osk.owner != OskOwner::GlobalApp {
                        if forced && !curtain.open {
                            osk.show_global(&mut wl, true, false);
                        }
                        continue;
                    }
                    if !forced && (!osk.state.prefs.auto_popup || curtain.open) {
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
                    if (forced || !osk.state.forced_open) && osk.state.shown {
                        tb520fu_shell::sys_state::request_gpu_boost(450);
                        osk.hide_global(&mut wl, false);
                    } else if forced && !osk.state.shown {
                        wl.update_layer_config(osk.surf_id, osk.state.layer_cfg());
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
                        osk.state.fcitx_online = true;
                        if osk.state.preedit != p {
                            osk.state.preedit = p;
                            if osk.state.preedit.is_empty()
                                && osk.state.candidates.is_empty()
                                && osk.state.panel == PanelKind::Candidates
                            {
                                osk.state.panel = PanelKind::None;
                            }
                            if osk.state.shown {
                                osk.dirty_global = true;
                            }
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
                        osk.state.fcitx_online = true;
                        osk.state.candidates = list;
                        osk.state.has_prev = has_prev;
                        osk.state.has_next = has_next;
                        osk.state.cand_cursor = cursor;
                        osk.state.cand_scroll_x = 0.0;
                        if osk.state.candidates.is_empty()
                            && osk.state.panel == PanelKind::Candidates
                        {
                            osk.state.panel = PanelKind::None;
                        }
                        if osk.state.shown {
                            osk.dirty_global = true;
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
                                osk.dirty_global = true;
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
            }
        }

        // Re-check deferred `WaitFingerUp` auto-show once finger/stylus lifts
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

        while let Ok(bev) = bus_rx.try_recv() {
            match bev {
                ShellBusEvent::HardwareKeyOsd(hw_cmd) => {
                    tb520fu_shell::sys_state::request_gpu_boost(450);
                    last_hw_osd_at = Some(Instant::now());
                    match hw_cmd {
                        HwOsdCmd::VolumeDelta(delta) => {
                            let next_v =
                                (sys_local.volume_pct as i16 + delta as i16).clamp(0, 100) as u8;
                            if delta > 0 && sys_local.muted {
                                sys_local.muted = false;
                                prev_muted = false;
                                toggle_mute();
                            }
                            sys_local.volume_pct = next_v;
                            prev_vol = next_v;
                            set_volume_pct(next_v);
                            if !curtain.open && !lockscreen.locked {
                                bar.show_volume_osd(next_v, sys_local.muted);
                            }
                        }
                        HwOsdCmd::ToggleMute => {
                            sys_local.muted = !sys_local.muted;
                            prev_muted = sys_local.muted;
                            toggle_mute();
                            if !curtain.open && !lockscreen.locked {
                                bar.show_volume_osd(sys_local.volume_pct, sys_local.muted);
                            }
                        }
                        HwOsdCmd::ToggleMicMute => {
                            sys_local.mic_muted = !sys_local.mic_muted;
                            prev_mic_muted = sys_local.mic_muted;
                            toggle_mic_mute();
                            if !curtain.open && !lockscreen.locked {
                                bar.show_mic_osd(sys_local.mic_muted);
                            }
                        }
                        HwOsdCmd::BrightnessDelta(delta) => {
                            let next_b = (sys_local.brightness_pct as i16 + delta as i16)
                                .clamp(1, 100) as u8;
                            sys_local.brightness_pct = next_b;
                            prev_bright = next_b;
                            set_brightness_pct(next_b);
                            if !curtain.open && !lockscreen.locked {
                                bar.show_brightness_osd(next_b);
                            }
                        }
                    }
                    sync_optimistic_sys(&sys_shared, &sys_local);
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
                    sync_optimistic_sys(&sys_shared, &sys_local);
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
                    sync_optimistic_sys(&sys_shared, &sys_local);
                    dirty_bar = true;
                    if curtain.is_mapped() {
                        dirty_curtain = true;
                    }
                    if lockscreen.locked {
                        dirty_lock = true;
                    }
                }
                ShellBusEvent::LockRequested => {
                    if let Some(tm) = tools.tray_menu.take() {
                        let _ = tray_tx.send(TrayCmd::CloseMenu { item_id: tm.item_id });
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
                    act.enter_session_lock(false);
                    ext_locked = is_lock_child_alive(&mut lock_child);
                }
                ShellBusEvent::StartStandby => {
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
                    act.enter_session_lock(true);
                    ext_locked = is_lock_child_alive(&mut lock_child);
                }
                ShellBusEvent::UnlockRequested => {
                    if lockscreen.locked {
                        tb520fu_shell::sys_state::request_gpu_boost(650);
                        wl.unlock_session(&lock_surfaces);
                        lock_surfaces.clear();
                        lockscreen.locked = false;
                        osk.leave_lock(&mut wl);
                        tb520fu_shell::sys_state::set_logind_locked_hint(false);
                    }
                }
                ShellBusEvent::ToggleControlCenter => {
                    if lockscreen.locked || ext_locked {
                        continue;
                    }
                    if let Some(tm) = tools.tray_menu.take() {
                        let _ = tray_tx.send(TrayCmd::CloseMenu { item_id: tm.item_id });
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
                    tools.win_menu = None;
                    tools.island_open = false;
                    tools.note_open = false;
                    tools.note_focused = false;
                    tools.annot_open = false;
                    tools.clip_popup.close();
                    tools.orb_expanded = false;
                    dirty_curtain = true;
                    dirty_tools = true;
                }
                ShellBusEvent::ToggleClipboard => {
                    if lockscreen.locked || ext_locked {
                        continue;
                    }
                    curtain.close();
                    if let Some(tm) = tools.tray_menu.take() {
                        let _ = tray_tx.send(TrayCmd::CloseMenu { item_id: tm.item_id });
                    }
                    tools.island_open = false;
                    tools.win_menu = None;
                    tools.clip_popup.toggle();
                    dirty_curtain = true;
                    dirty_tools = true;
                }
                ShellBusEvent::ToggleScreenRecord => {
                    if lockscreen.locked || ext_locked {
                        continue;
                    }
                    if recorder.is_recording() {
                        let _ = recorder.stop();
                        sys_local.screen_recording = false;
                        bar.set_recording_label(None);
                        bar.show_toast_osd("check", "录屏已保存至 ~/Videos");
                    } else {
                        curtain.close();
                        dirty_curtain = true;
                        match recorder.start() {
                            Ok(_) => {
                                sys_local.screen_recording = true;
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
                    if lockscreen.locked || ext_locked {
                        continue;
                    }
                    if let Some(tm) = tools.tray_menu.take() {
                        let _ = tray_tx.send(TrayCmd::CloseMenu { item_id: tm.item_id });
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
                ShellBusEvent::OpenWindowMenu {
                    win_id,
                    cx,
                    ty,
                    is_floating,
                } => {
                    if !lockscreen.locked && !curtain.open {
                        tools.island_open = false;
                        tools.open_window_menu(win_id, cx, ty, is_floating);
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
                        if tools.island_open || tools.win_menu.is_some() {
                            tools.island_open = false;
                            tools.win_menu = None;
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
                            if prefs.auto_rotate {
                                tb520fu_shell::niri_ipc::set_dsi_transform("normal");
                            }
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
                        if prefs.auto_rotate {
                            tb520fu_shell::niri_ipc::set_dsi_transform("normal");
                        }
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
                    if lockscreen.locked
                        && (lockscreen.phase == tb520fu_shell::lockscreen::LockPhase::StandbyCompanion
                            || lockscreen.auth_reveal.target < 0.5)
                    {
                        lockscreen.open_auth_stage(&mut osk.state, false);
                        dirty_lock = true;
                    }
                }
                ShellBusEvent::SystemResumed => {
                    sys_local = sys_shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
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

        // Sync shared Niri & System snapshots
        {
            let latest_niri = niri_shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if !niri_local.overview && latest_niri.overview {
                if let Some(tm) = tools.tray_menu.take() {
                    let _ = tray_tx.send(TrayCmd::CloseMenu { item_id: tm.item_id });
                    dirty_tools = true;
                }
                if tools.island_open || tools.win_menu.is_some() {
                    tools.island_open = false;
                    tools.win_menu = None;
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
            niri_local = latest_niri;
        }
        {
            let mut latest_sys = sys_shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if tb520fu_shell::sys_state::is_vol_drag_recent() {
                latest_sys.volume_pct = sys_local.volume_pct;
                latest_sys.muted = sys_local.muted;
                latest_sys.mic_muted = sys_local.mic_muted;
            }
            if tb520fu_shell::sys_state::is_bri_drag_recent() {
                latest_sys.brightness_pct = sys_local.brightness_pct;
                latest_sys.autobright = sys_local.autobright;
            }
            if latest_sys != sys_local {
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
                prev_bright = latest_sys.brightness_pct;
                let _ = prev_bright;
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
                            wl.update_layer_config(osk.surf_id, osk.state.layer_cfg());
                        }
                        let now_portrait = width < height;
                        if let Some(prev_p) = was_portrait {
                            if prev_p != now_portrait {
                                was_portrait = Some(now_portrait);
                                apply_portrait_policy(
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
                            if now_portrait {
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
                        if lockscreen.on_touch_down(&mut osk.state, slot, x, y) {
                            dirty_lock = true;
                        }
                        continue;
                    }

                    if surface == ime_id {
                        if let Some(cmd) = ime_popup.on_tap(x, y) {
                            HapticEngine::global().pulse_norm(HapticKind::Tick, 0.5);
                            let _ = osk.fcitx_tx.send(cmd);
                            dirty_ime = true;
                        }
                        continue;
                    }

                    if surface == osk_id && osk.owner == OskOwner::GlobalApp {
                        if osk.state.on_touch_down(slot, x, y) {
                            osk.dirty_global = true;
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
                        if osk.state.on_touch_down(slot, x - ox, y - oy) {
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
                                &mut sys_local,
                                &sys_shared,
                                &mut prev_vol,
                                &mut prev_muted,
                                &mut prev_bright,
                            );
                            dirty_bar = true;
                        }
                    } else if surface == curtain_id && curtain.is_mapped() {
                        let eff = curtain.on_touch_down(slot, x, y, &mut sys_local);
                        sync_optimistic_sys(&sys_shared, &sys_local);
                        if matches!(eff, CurtainEffect::ToggleScreenRecord) {
                            if recorder.is_recording() {
                                let _ = recorder.stop();
                                sys_local.screen_recording = false;
                                bar.set_recording_label(None);
                                bar.show_toast_osd("check", "录屏已保存至 ~/Videos");
                            } else {
                                match recorder.start() {
                                    Ok(_) => {
                                        sys_local.screen_recording = true;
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
                        if lockscreen.on_touch_motion(&mut osk.state, slot, x, y) {
                            dirty_lock = true;
                        }
                        continue;
                    }
                    if surface == osk_id && osk.owner == OskOwner::GlobalApp {
                        if osk.state.on_touch_motion(slot, x, y) {
                            osk.dirty_global = true;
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
                                if tools.island_open {
                                    tools.island_open = false;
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
                                    &mut sys_local,
                                    &sys_shared,
                                    &mut prev_vol,
                                    &mut prev_muted,
                                    &mut prev_bright,
                                );
                                dirty_bar = true;
                            }
                            _ => {}
                        }
                    } else if surface == curtain_id && curtain.is_mapped() {
                        let eff = curtain.on_touch_motion(slot, x, y, &mut sys_local);
                        sync_optimistic_sys(&sys_shared, &sys_local);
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
                                sys_local.screen_recording = false;
                                bar.set_recording_label(None);
                                bar.show_toast_osd("check", "录屏已保存至 ~/Videos");
                            } else {
                                match recorder.start() {
                                    Ok(_) => {
                                        sys_local.screen_recording = true;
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
                        if osk.state.on_touch_up(slot) {
                            osk.dirty_global = true;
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
                        if lockscreen.on_touch_up(&mut osk.state, slot, x, y) {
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
                                if tools.island_open {
                                    tools.island_open = false;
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
                            BarAction::StopRecording => {
                                if recorder.is_recording() {
                                    let _ = recorder.stop();
                                    sys_local.screen_recording = false;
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
                                tools.island_open = if has_media { !tools.island_open } else { false };
                                dirty_tools = true;
                            }
                            BarAction::ScrubOsd { is_brightness, pct } => {
                                last_hw_osd_at = Some(Instant::now());
                                apply_osd_scrub(
                                    is_brightness,
                                    pct,
                                    &mut sys_local,
                                    &sys_shared,
                                    &mut prev_vol,
                                    &mut prev_muted,
                                    &mut prev_bright,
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
                            &mut sys_local,
                            &mut niri_local,
                            &mut prefs,
                            &auto_rotate_flag,
                            &mut notifs,
                        );
                        sync_optimistic_sys(&sys_shared, &sys_local);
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
                                sys_local.screen_recording = false;
                                bar.set_recording_label(None);
                                bar.show_toast_osd("check", "录屏已保存至 ~/Videos");
                            } else {
                                match recorder.start() {
                                    Ok(_) => {
                                        sys_local.screen_recording = true;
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
                        match tools.on_touch_up(slot, x, y, &mut sys_local, &niri_local) {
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
                            ToolEffect::SavedToast(msg) => {
                                bar.show_toast_osd("check", msg);
                            }
                            ToolEffect::CopyText(txt) => {
                                clip_ctl.set_text(txt);
                                bar.show_toast_osd("copy", "已复制到剪贴板");
                            }
                            ToolEffect::CopyPng(png) => {
                                clip_ctl.set_png(png);
                                bar.show_toast_osd("copy", "图片已复制到剪贴板");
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
                            ToolEffect::PolkitFocusOsk => {
                                tb520fu_shell::sys_state::request_gpu_boost(550);
                                set_shell_text_focus(
                                    &mut text_focus,
                                    &mut wl,
                                    &mut curtain,
                                    &mut tools,
                                    ShellTextFocus::Polkit,
                                );
                                osk.enter_inline(&mut wl, OskOwner::ToolsPolkit, "认证", true);
                            }
                            ToolEffect::PolkitCancel => {
                                if let Some(pd) = tools.polkit.take() {
                                    let _ = polkit_tx.send(PolkitCmd::Cancel { cookie: pd.cookie.clone() });
                                }
                                if text_focus == ShellTextFocus::Polkit {
                                    set_shell_text_focus(
                                        &mut text_focus,
                                        &mut wl,
                                        &mut curtain,
                                        &mut tools,
                                        ShellTextFocus::None,
                                    );
                                }
                                if osk.owner == OskOwner::ToolsPolkit {
                                    osk.hide_inline(false);
                                }
                            }
                            ToolEffect::PolkitSubmit => {
                                if let Some(pd) = &mut tools.polkit {
                                    eprintln!(
                                        "tb520fu-polkit: UI submit len={} verifying={}",
                                        pd.buf.len(),
                                        pd.verifying
                                    );
                                    if !pd.buf.is_empty() && !pd.verifying {
                                        let pw = std::mem::take(&mut pd.buf);
                                        pd.verifying = true;
                                        pd.error = None;
                                        let _ = polkit_tx.send(PolkitCmd::Submit {
                                            cookie: pd.cookie.clone(),
                                            password: pw,
                                        });
                                    }
                                }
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
                                sync_optimistic_sys(&sys_shared, &sys_local);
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
                        if lockscreen.on_scroll(dx, dy) {
                            dirty_lock = true;
                        }
                    } else if surface == bar_id && !lockscreen.locked {
                        let allow_bar_scroll = curtain.scroll_pull_active
                            || !bar.is_in_center_no_pull(x, screen_logical.0);
                        if allow_bar_scroll
                            && curtain.on_topbar_scroll(x, dy, screen_logical.0, screen_logical.1)
                        {
                            if tools.island_open || tools.win_menu.is_some() {
                                tools.island_open = false;
                                tools.win_menu = None;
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
                        if lockscreen.on_scroll_stop(&mut osk.state) {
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
                            ShellTextFocus::Polkit => {
                                if let Some(pd) = &mut tools.polkit {
                                    pd.buf.push_str(&committed);
                                    pd.error = None;
                                    dirty_tools = true;
                                }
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
                            ShellTextFocus::Polkit => tools.polkit.as_mut().map(|p| &mut p.buf),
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
                                    } else if tools.island_open {
                                        tools.island_open = false;
                                        dirty_tools = true;
                                    } else if tools.win_menu.is_some() {
                                        tools.win_menu = None;
                                        dirty_tools = true;
                                    } else if tools.clip_popup.open {
                                        tools.clip_popup.close();
                                        dirty_tools = true;
                                    } else if tools.annot_open {
                                        tools.annot_open = false;
                                        tools.annot_items.clear();
                                        tools.annot_bg = None;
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
                    eprintln!(
                        "tb520fu-shell: compositor sent ext_session_lock_v1.finished; cleaning lock state"
                    );
                    wl.abort_session_lock(&lock_surfaces);
                    lock_surfaces.clear();
                    lockscreen.locked = false;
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
                | OskOwner::ToolsQuickNote
                | OskOwner::ToolsPolkit => {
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

            // Step unified OSK according to its current owner
            match osk.owner {
                OskOwner::GlobalApp => {
                    let (osk_rd, osk_nf) = osk.state.tick(dt);
                    osk.dirty_global |= osk_rd;
                    osk.needs_frame = osk_nf;
                    osk.drain_global_outbox(&mut wl);
                }
                OskOwner::CurtainSearch
                | OskOwner::CurtainWifiPw
                | OskOwner::ToolsQuickNote
                | OskOwner::ToolsPolkit => {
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
                let (lk_rd, unlocked) =
                    lockscreen.tick(&mut osk.state, dt, &sys_local, prefs.standby_companion);
                dirty_lock |= lk_rd;
                if unlocked {
                    tb520fu_shell::sys_state::request_gpu_boost(650);
                    wl.unlock_session(&lock_surfaces);
                    lock_surfaces.clear();
                    lockscreen.locked = false;
                    osk.leave_lock(&mut wl);
                    tb520fu_shell::sys_state::unlock_logind_session();
                }
            }

            // Update caret-following physical-keyboard IME candidate bar (`tb520fu-ime-popup`)
            let touch_osk_vis = osk.state.shown || lockscreen.locked;
            let shell_caret = match text_focus {
                ShellTextFocus::AppSearch => curtain.app_menu.search_caret_rect,
                ShellTextFocus::WifiPassword => curtain.wifi_pw_caret_rect,
                ShellTextFocus::Polkit => tools.polkit.as_ref().and_then(|p| p.caret_rect()),
                ShellTextFocus::QuickNote => tools.note_caret_rect,
                ShellTextFocus::None => None,
            };
            if let Some((cx, cy, cw, ch)) = shell_caret {
                wl.text_input_set_cursor_rect(cx, cy, cw, ch);
            }
            if ime_popup.is_active(touch_osk_vis)
                || ime_popup.is_visible()
                || ime_popup.dirty
                || ime_surface_mapped
            {
                let ime_active = ime_popup.is_active(touch_osk_vis);
                if ime_active && ime_popup.dirty {
                    let sc = wl.surface_geometry(bar_id).map(|g| g.2).unwrap_or(2.0);
                    ime_popup.measure_layout(&mut text, sc, screen_logical.0);
                }
                let shm_caret = osk
                    .touch_gate
                    .as_ref()
                    .and_then(|g| g.snapshot().ime_caret);
                let (reconf, rd, unmap) = ime_popup.tick(
                    dt,
                    touch_osk_vis,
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
                if let Some((olw, olh, osc)) = wl.surface_geometry(osd_id) {
                    wl.prewarm_wsi_swapchain(
                        osd_id,
                        ((olw as f32) * osc).round().max(1.0) as u32,
                        ((olh as f32) * osc).round().max(1.0) as u32,
                    );
                }
            }
        }

        if dirty_bar && curtain.progress.pos < 0.995 && wl.frame_ready(bar_id) {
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
            let show_osk_here = (osk.owner == OskOwner::ToolsQuickNote
                || osk.owner == OskOwner::ToolsPolkit)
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
                    if let Some(png) = tools.copied_annot_png.take() {
                        clip_ctl.set_png(png.clone());
                        tools.clip_popup.push_png(png);
                    }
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
                    let pw = ((lw.max(1) as f32) * sc).round() as u32;
                    let ph = ((lh.max(1) as f32) * sc).round() as u32;
                    osk.canvas.resize(pw, ph, sc);
                    let sox = if osk.state.prefs.mode == KbMode::Float {
                        osk.state.prefs.float_x as f32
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
                    wl.set_input_region(osk_id, Some(&regions));
                    if wl.present(osk_id, &osk.canvas, osk.needs_frame || osk.state.is_animating()) {
                        osk.surf_mapped = true;
                        osk.dirty_global = false;
                    }
                }
            }
            if !osk.state.shown && !osk.state.slide_y.is_animating() && osk.surf_mapped {
                wl.update_layer_config(osk_id, osk.state.layer_cfg());
                wl.unmap_surface(osk_id);
                wl.set_input_region(osk_id, Some(&[]));
                osk.surf_mapped = false;
                osk.dirty_global = false;
                osk.needs_frame = false;
            }
        }

        // Present caret-following OriginOS frosted-glass Pinyin candidate bar (`tb520fu-ime-popup`)
        if dirty_ime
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
            for &ls_id in &lock_surfaces {
                if let Some((lw, lh, sc)) = wl.surface_geometry(ls_id) {
                    lock_canvas.resize(
                        ((lw as f32) * sc).round() as u32,
                        ((lh as f32) * sc).round() as u32,
                        sc,
                    );
                    lock_canvas.set_screen_context(0.0, 0.0, lw as f32, lh as f32);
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
        was_locked = now_locked;
        wl.set_surface_idle_inhibit(bar_id, prefs.keep_awake && !now_locked);

        let touch_osk_vis = osk.state.shown || lockscreen.locked;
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
        } else if ime_popup.is_active(touch_osk_vis) {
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
    needs_frame: bool,
    fcitx_tx: tokio::sync::mpsc::UnboundedSender<FcitxCmd>,
    fcitx_rx: std::sync::mpsc::Receiver<FcitxEvent>,
    kbd_state: KbdState,
    touch_gate: Option<TouchGateShm>,
    pending_auto_show_until: Option<Instant>,
}

impl UnifiedOsk {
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
            if let Some(m) = self.saved_mode.take() {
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
        if self.owner != OskOwner::GlobalApp {
            self.exit_to_global(true);
        }
        if open_clipboard {
            self.state.panel = PanelKind::Clipboard;
        }
        self.state.show(forced);
        wl.update_layer_config(self.surf_id, self.state.layer_cfg());
        self.dirty_global = true;
        self.needs_frame = true;
    }

    fn hide_global(&mut self, wl: &mut WaylandApp, notify_fcitx: bool) {
        if self.owner == OskOwner::GlobalApp && self.state.shown {
            self.state.hide(notify_fcitx);
            wl.update_layer_config(self.surf_id, self.state.layer_cfg());
            self.dirty_global = true;
            self.needs_frame = true;
        }
    }

    fn enter_lock(
        &mut self,
        wl: &mut WaylandApp,
        ime_id: SurfaceId,
        ime_popup: &mut ImePopupState,
        ime_surface_mapped: &mut bool,
        lockscreen: &mut Lockscreen,
        immediate_standby: bool,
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
        lockscreen.enter_lock(&mut self.state, immediate_standby);
    }

    fn leave_lock(&mut self, wl: &mut WaylandApp) {
        self.exit_to_global(true);
        wl.update_layer_config(self.surf_id, self.state.layer_cfg());
    }

    fn drain_global_outbox(&mut self, wl: &mut WaylandApp) {
        let actions: Vec<OutgoingAction> = self.state.outbox.drain(..).collect();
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
                    }
                }
                OutgoingAction::DirectEnter => {
                    if let Some(ev) = lookup_evdev_code("Return") {
                        wl.send_vk_combo(ev, 0);
                    }
                }
                OutgoingAction::DirectClearAll => {
                    if let (Some(a_ev), Some(bs_ev)) =
                        (lookup_evdev_code("a"), lookup_evdev_code("BackSpace"))
                    {
                        wl.send_vk_combo(a_ev, 4);
                        wl.send_vk_combo(bs_ev, 0);
                    }
                }
                OutgoingAction::VkCombo { evdev_code, mods } => {
                    wl.send_vk_combo(evdev_code, mods);
                }
                OutgoingAction::ReconfigureSurface => {
                    wl.update_layer_config(self.surf_id, self.state.layer_cfg());
                    self.dirty_global = true;
                    if self.state.shown || self.state.slide_y.is_animating() {
                        self.needs_frame = true;
                    }
                }
                OutgoingAction::UnmapSurface => {
                    wl.update_layer_config(self.surf_id, self.state.layer_cfg());
                    wl.unmap_surface(self.surf_id);
                    wl.set_input_region(self.surf_id, Some(&[]));
                    self.surf_mapped = false;
                    self.dirty_global = false;
                    self.needs_frame = false;
                }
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
        ShellTextFocus::Polkit => {
            wl.text_input_enable(tools.polkit.as_ref().and_then(|p| p.caret_rect()), true);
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
                ShellTextFocus::Polkit => {
                    if let Some(pd) = &mut tools.polkit {
                        pd.buf.pop();
                        pd.error = None;
                    }
                    *dirty_tools = true;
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
                ShellTextFocus::Polkit => {
                    if let Some(pd) = &mut tools.polkit {
                        if !pd.buf.is_empty() && !pd.verifying {
                            let pw = std::mem::take(&mut pd.buf);
                            pd.verifying = true;
                            pd.error = None;
                            if let Some(tx) = &tools.polkit_tx {
                                let _ = tx.send(PolkitCmd::Submit {
                                    cookie: pd.cookie.clone(),
                                    password: pw,
                                });
                            }
                            *dirty_tools = true;
                        }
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
                    ShellTextFocus::Polkit => {
                        if let Some(pd) = &mut tools.polkit {
                            append_bounded_str(&mut pd.buf, ch_s, MAX_POLKIT_PW_BYTES);
                            pd.error = None;
                        }
                        *dirty_tools = true;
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

fn sync_optimistic_sys(shared: &Arc<Mutex<SysSnapshot>>, local: &SysSnapshot) {
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    g.volume_pct = local.volume_pct;
    g.muted = local.muted;
    g.mic_muted = local.mic_muted;
    g.brightness_pct = local.brightness_pct;
    g.autobright = local.autobright;
    g.torch = local.torch;
    g.charge_limit = local.charge_limit;
    g.bat_charging = local.bat_charging;
    g.wifi_on = local.wifi_on;
    g.bt_on = local.bt_on;
}

fn apply_osd_scrub(
    is_brightness: bool,
    pct: u8,
    sys_local: &mut SysSnapshot,
    sys_shared: &Arc<Mutex<SysSnapshot>>,
    prev_vol: &mut u8,
    prev_muted: &mut bool,
    prev_bright: &mut u8,
) {
    if is_brightness {
        let p = pct.clamp(1, 100);
        sys_local.brightness_pct = p;
        *prev_bright = p;
        set_brightness_pct(p);
    } else {
        let p = pct.min(100);
        if p > 0 && sys_local.muted {
            sys_local.muted = false;
            *prev_muted = false;
            toggle_mute();
        }
        sys_local.volume_pct = p;
        *prev_vol = p;
        set_volume_pct(p);
    }
    sync_optimistic_sys(sys_shared, sys_local);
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
                OskOwner::ToolsPolkit => {
                    if let Some(pd) = &mut tools.polkit {
                        append_bounded_str(&mut pd.buf, &s, MAX_POLKIT_PW_BYTES);
                        pd.error = None;
                    }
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
                OskOwner::ToolsPolkit => {
                    if let Some(pd) = &mut tools.polkit {
                        pd.buf.pop();
                        pd.error = None;
                    }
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
                OskOwner::ToolsPolkit => {
                    if let Some(pd) = &mut tools.polkit {
                        pd.buf.clear();
                        pd.error = None;
                    }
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
                OskOwner::ToolsPolkit => {
                    if let Some(pd) = &mut tools.polkit {
                        if !pd.buf.is_empty() && !pd.verifying {
                            let pw = std::mem::take(&mut pd.buf);
                            pd.verifying = true;
                            pd.error = None;
                            if let Some(tx) = &tools.polkit_tx {
                                let _ = tx.send(PolkitCmd::Submit {
                                    cookie: pd.cookie.clone(),
                                    password: pw,
                                });
                            }
                        }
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
    /// Enter session lock (or Standby Companion) via the isolated `tb520fu-lock` process first,
    /// falling back to in-process `wl.lock_session()` only if `tb520fu-lock` is not installed.
    fn enter_session_lock(&mut self, standby: bool) {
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
        self.tools.win_menu = None;
        self.tools.island_open = false;
        self.tools.orb_expanded = false;
        *self.dirty_tools = true;

        if is_lock_child_alive(self.lock_child) {
            if standby {
                let _ = signal_isolated_lock_standby(self.lock_child);
            }
            return;
        }
        if !self.lockscreen.locked {
            // Release any active incoming lan-mouse remote cursor before ext-session-lock-v1 masks
            // layer-shell edge barriers, so the laptop cursor is never trapped upon locking.
            tb520fu_shell::lan_mouse_bridge::signal_lan_mouse_release();
            if let Some(child) = spawn_isolated_lock(standby) {
                *self.lock_child = Some(child);
                return;
            }
            // Fallback when `tb520fu-lock` is unavailable on disk.
            if let Ok(ids) = self.wl.lock_session() {
                *self.lock_surfaces = ids;
                self.osk.enter_lock(
                    self.wl,
                    self.ime_id,
                    self.ime_popup,
                    self.ime_surface_mapped,
                    self.lockscreen,
                    standby,
                );
                tb520fu_shell::sys_state::set_logind_locked_hint(true);
                *self.dirty_ime = false;
                *self.dirty_lock = true;
            }
        } else if standby {
            self.lockscreen.switch_to_standby(&mut self.osk.state);
            *self.dirty_lock = true;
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
                self.tools.island_open = false;
                self.tools.win_menu = None;
                self.tools.clip_popup.toggle();
                *self.dirty_tools = true;
            }
            CurtainEffect::ToggleScreenRecord => {}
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
            CurtainEffect::LockScreen => self.enter_session_lock(false),
            CurtainEffect::StartStandby => self.enter_session_lock(true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rapid_consecutive_volume_and_brightness_steps_never_snap_back_to_first_step() {
        let mut init = SysSnapshot::default();
        init.volume_pct = 40;
        init.brightness_pct = 16;
        let sys_shared = Arc::new(Mutex::new(init.clone()));
        let mut sys_local = init;
        let mut bar = StatusBar::new();

        // Simulate 6 rapid Volume +5 key presses interleaved with main-loop sys_shared sync
        for step in 1..=6 {
            let next_v = (sys_local.volume_pct as i16 + 5).clamp(0, 100) as u8;
            sys_local.volume_pct = next_v;
            sync_optimistic_sys(&sys_shared, &sys_local);
            bar.show_volume_osd(next_v, sys_local.muted);

            let latest_sys = sys_shared.lock().unwrap().clone();
            if latest_sys != sys_local {
                sys_local = latest_sys;
            }
            assert_eq!(sys_local.volume_pct, 40 + step * 5);
        }
        assert_eq!(sys_local.volume_pct, 70);
        assert!((bar.osd_val.target - 0.70).abs() < 1e-4);

        // Simulate 6 rapid Brightness +6 key presses interleaved with main-loop sys_shared sync
        for step in 1..=6 {
            let next_b = (sys_local.brightness_pct as i16 + 6).clamp(1, 100) as u8;
            sys_local.brightness_pct = next_b;
            sync_optimistic_sys(&sys_shared, &sys_local);
            bar.show_brightness_osd(next_b);

            let latest_sys = sys_shared.lock().unwrap().clone();
            if latest_sys != sys_local {
                sys_local = latest_sys;
            }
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
        assert!(!OskOwner::ToolsPolkit.on_curtain() && OskOwner::ToolsPolkit.is_inline());
        assert!(!OskOwner::Lockscreen.on_curtain() && !OskOwner::Lockscreen.is_inline());

        assert!(ShellTextFocus::AppSearch.on_curtain());
        assert!(ShellTextFocus::WifiPassword.on_curtain());
        assert!(!ShellTextFocus::QuickNote.on_curtain());
        assert!(!ShellTextFocus::Polkit.on_curtain());
        assert!(!ShellTextFocus::None.on_curtain());
    }

    #[test]
    fn g30_sigusr1_handler_sets_atomic_lock_flag() {
        SIGUSR1_LOCK.store(false, Ordering::Relaxed);
        on_sigusr1(libc::SIGUSR1);
        assert!(SIGUSR1_LOCK.swap(false, Ordering::Relaxed));
    }

    #[test]
    fn g30_sync_optimistic_sys_propagates_all_interactive_controls() {
        let shared = Arc::new(Mutex::new(SysSnapshot::default()));
        let local = SysSnapshot {
            volume_pct: 77,
            muted: true,
            mic_muted: true,
            brightness_pct: 34,
            autobright: false,
            torch: true,
            charge_limit: 90,
            bat_charging: false,
            wifi_on: false,
            bt_on: false,
            ..SysSnapshot::default()
        };
        sync_optimistic_sys(&shared, &local);
        let snap = shared.lock().unwrap().clone();
        assert_eq!(snap.volume_pct, 77);
        assert!(snap.muted && snap.mic_muted && snap.torch);
        assert_eq!(snap.brightness_pct, 34);
        assert!(!snap.autobright && !snap.wifi_on && !snap.bt_on);
        assert_eq!(snap.charge_limit, 90);
    }

    #[test]
    fn g30_lock_child_liveness_reaps_exited_process_cleanly() {
        let mut slot: Option<Child> = None;
        assert!(!is_lock_child_alive(&mut slot));
        assert!(!signal_isolated_lock_standby(&mut slot));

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
