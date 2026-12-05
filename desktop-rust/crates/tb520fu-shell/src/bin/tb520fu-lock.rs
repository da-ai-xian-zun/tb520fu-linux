// SPDX-License-Identifier: MIT
//! Standalone isolated session lockscreen & `greetd` graphical PAM greeter for TB520FU.
//!
//! Intentionally omits SNI tray / DBusMenu parsing, Polkit agent, app-menu `inotify` watcher,
//! notification daemon, and `tb520fu-shell.sock` so a crash in the desktop shell can never
//! tear down the active `ext-session-lock-v1` lockscreen or deadlock the screen black.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tb520fu_osk::render::OskRenderer;
use tb520fu_osk::state::OskState;
use tb520fu_shell::lan_mouse_bridge::{
    signal_lan_mouse_release, LanMouseEdges, LockEdgeReleaseState,
};
use tb520fu_shell::lockscreen::{LockPhase, Lockscreen};
use tb520fu_shell::niri_ipc::send_niri_request;
use tb520fu_shell::notifications::ShellBusEvent;
use tb520fu_shell::pam_greetd::discover_default_login_user;
use tb520fu_shell::sys_state::{
    set_logind_locked_hint_sync, spawn_shell_async_runtime, ShellPrefs, SysSnapshot,
};
use tb520fu_ui::canvas::Canvas;
use tb520fu_ui::color::{Palette, Skin};
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::TextEngine;
use tb520fu_ui::wayland::{KbFocus, LayerConfig, LayerKind, SurfaceId, UiEvent, WaylandApp};

static SIGUSR2_STANDBY: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigusr2(_sig: libc::c_int) {
    SIGUSR2_STANDBY.store(true, Ordering::Relaxed);
}

fn acquire_lock_singleton() -> Option<std::fs::File> {
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
    let path = format!("{dir}/tb520fu-lock.lock");
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .ok()?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Some(file)
    } else {
        None
    }
}

fn run_lock_loop(greeter_mode: bool, args: &[String]) -> Result<(), String> {
    let mut standby_start = false;
    let mut username_arg: Option<String> = None;
    let mut session_cmd = vec!["/usr/local/bin/tb520fu-user-session".to_string()];

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--standby" => standby_start = true,
            "--user" if i + 1 < args.len() => {
                let u = args[i + 1].trim();
                if !u.is_empty() && u != "auto" {
                    username_arg = Some(u.to_string());
                }
                i += 1;
            }
            "--cmd" if i + 1 < args.len() => {
                session_cmd = args[i + 1]
                    .split_whitespace()
                    .map(|s| s.to_string())
                    .collect();
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }

    let _singleton_guard = if !greeter_mode {
        match acquire_lock_singleton() {
            Some(f) => Some(f),
            None => return Ok(()),
        }
    } else {
        None
    };

    unsafe {
        libc::signal(libc::SIGUSR2, on_sigusr2 as *const () as libc::sighandler_t);
    }

    let prefs = if greeter_mode {
        ShellPrefs::default()
    } else {
        ShellPrefs::load()
    };
    if !prefs.wallpaper.is_empty() {
        tb520fu_ui::vk_renderer::set_active_wallpaper_spec(&prefs.wallpaper);
    }

    let mut wl = WaylandApp::connect()?;
    let wakeup_fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    let wakeup_opt = if wakeup_fd >= 0 { Some(wakeup_fd) } else { None };

    let auto_rotate_flag = Arc::new(AtomicBool::new(prefs.auto_rotate));
    let sys_shared = Arc::new(Mutex::new(SysSnapshot::default()));
    // `session_daemon = false`: zero session D-Bus, zero tray/DBusMenu, zero Polkit, zero socket.
    let bus_rx = spawn_shell_async_runtime(sys_shared.clone(), auto_rotate_flag, wakeup_opt, false);

    // Acquire `ext-session-lock-v1` across ALL connected outputs (both session lock and greeter).
    // For greeter mode only, fall back to overlay layer surfaces on every output if session-lock fails.
    let mut using_session_lock = false;
    let mut surfaces: Vec<SurfaceId> = match wl.lock_session() {
        Ok(ids) if !ids.is_empty() => {
            using_session_lock = true;
            ids
        }
        Ok(_) | Err(_) if greeter_mode => {
            let outs: Vec<_> = wl.outputs().iter().map(|o| o.output.clone()).collect();
            let mut ids = Vec::new();
            let cfg = LayerConfig {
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
                kb_focus: KbFocus::Exclusive,
            };
            if outs.is_empty() {
                ids.push(wl.create_layer_surface("tb520fu-greeter", cfg, None)?);
            } else {
                for out in &outs {
                    if let Ok(id) = wl.create_layer_surface("tb520fu-greeter", cfg, Some(out)) {
                        ids.push(id);
                    }
                }
            }
            if ids.is_empty() {
                return Err("failed to create any greeter surface".into());
            }
            ids
        }
        Err(e) => return Err(format!("ext-session-lock-v1 lock_session failed: {e}")),
        Ok(_) => return Err("ext-session-lock-v1 returned 0 lock surfaces".into()),
    };

    if !greeter_mode && !using_session_lock {
        set_logind_locked_hint_sync(true);
    }

    let pal = if greeter_mode {
        Palette::for_skin(Skin::GlassDark)
    } else {
        Palette::for_skin_and_accent(prefs.skin, prefs.accent)
    };
    let icons = IconSet::new();
    let mut text = TextEngine::new();
    let mut osk = OskState::new(1472, 920);
    let mut osk_ren = OskRenderer::new();
    let mut osk_sub_canvas = Canvas::new(64, 64, 2.0);
    let mut lockscreen = if greeter_mode {
        let user = username_arg.unwrap_or_else(discover_default_login_user);
        Lockscreen::new_greeter(user, session_cmd, wakeup_opt)
    } else {
        Lockscreen::new_session_lock(wakeup_opt)
    };
    lockscreen.enter_lock(&mut osk, standby_start);

    let mut canvas = Canvas::new(64, 64, 2.0);
    canvas.own_backdrop = true;
    let mut touch_coords: HashMap<i32, (f32, f32)> = HashMap::new();
    let mut lock_edge_release = if greeter_mode {
        LockEdgeReleaseState::new(LanMouseEdges::default())
    } else {
        LockEdgeReleaseState::from_config()
    };
    let mut sys_local = sys_shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut dirty = true;
    let mut was_portrait: Option<bool> = None;
    let mut last_tick = Instant::now();

    let result: Result<(), String> = loop {
        if SIGUSR2_STANDBY.swap(false, Ordering::Relaxed) && !greeter_mode {
            lockscreen.switch_to_standby(&mut osk);
            dirty = true;
        }

        while let Ok(bev) = bus_rx.try_recv() {
            match bev {
                ShellBusEvent::UnlockRequested if !greeter_mode => {
                    if using_session_lock {
                        wl.unlock_session(&surfaces);
                    }
                    set_logind_locked_hint_sync(false);
                    return Ok(());
                }
                ShellBusEvent::StartStandby if !greeter_mode => {
                    lockscreen.switch_to_standby(&mut osk);
                    dirty = true;
                }
                ShellBusEvent::SystemResumed => {
                    lockscreen.on_system_resumed();
                    dirty = true;
                }
                ShellBusEvent::TouchpadLockWake => {
                    if lockscreen.phase == LockPhase::StandbyCompanion
                        || lockscreen.auth_reveal.target < 0.5
                    {
                        lockscreen.open_auth_stage(&mut osk, false);
                        dirty = true;
                    }
                }
                _ => {}
            }
        }

        {
            let latest = sys_shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if latest != sys_local {
                sys_local = latest;
                dirty = true;
            }
        }

        let events = match wl.poll_events() {
            Ok(ev) => ev,
            Err(e) => break Err(e),
        };
        for ev in events {
            match ev {
                UiEvent::Configured {
                    surface,
                    width,
                    height,
                    ..
                } if surfaces.contains(&surface) => {
                    if width > 0 && height > 0 {
                        osk.set_screen_size(width, height);
                        let now_portrait = width < height;
                        if was_portrait != Some(now_portrait) {
                            was_portrait = Some(now_portrait);
                            if let Some(vk_mtx) = tb520fu_ui::vk_renderer::VkRenderer::global() {
                                let _ = vk_mtx
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .ensure_wallpaper_orientation(now_portrait);
                            }
                        }
                    }
                    dirty = true;
                }
                UiEvent::TouchDown {
                    surface,
                    slot,
                    x,
                    y,
                    ..
                } if surfaces.contains(&surface) => {
                    touch_coords.insert(slot, (x, y));
                    if lockscreen.on_touch_down(&mut osk, slot, x, y) {
                        dirty = true;
                    }
                }
                UiEvent::TouchMotion {
                    surface,
                    slot,
                    x,
                    y,
                    ..
                } if surfaces.contains(&surface) => {
                    touch_coords.insert(slot, (x, y));
                    if !greeter_mode && slot == -1 {
                        if let Some((lw, lh, _)) = wl.surface_geometry(surface) {
                            if lock_edge_release.on_pointer_motion(
                                x,
                                y,
                                lw as f32,
                                lh as f32,
                                Instant::now(),
                            ) {
                                signal_lan_mouse_release();
                            }
                        }
                    }
                    if lockscreen.on_touch_motion(&mut osk, slot, x, y) {
                        dirty = true;
                    }
                }
                UiEvent::TouchUp { surface, slot, .. } if surfaces.contains(&surface) => {
                    let (x, y) = touch_coords.remove(&slot).unwrap_or((0.0, 0.0));
                    if lockscreen.on_touch_up(&mut osk, slot, x, y) {
                        dirty = true;
                    }
                }
                UiEvent::TouchCancel { surface } if surfaces.contains(&surface) => {
                    touch_coords.clear();
                    lockscreen.on_touch_cancel(&mut osk);
                    dirty = true;
                }
                UiEvent::Scroll {
                    surface, dx, dy, ..
                } if surfaces.contains(&surface) => {
                    if lockscreen.on_scroll(dx, dy) {
                        dirty = true;
                    }
                }
                UiEvent::ScrollStop { surface } if surfaces.contains(&surface) => {
                    if lockscreen.on_scroll_stop(&mut osk) {
                        dirty = true;
                    }
                }
                UiEvent::PointerActivity { surface, x, y } if surfaces.contains(&surface) => {
                    lockscreen.on_pointer_activity();
                    if !greeter_mode {
                        if let Some((lw, lh, _)) = wl.surface_geometry(surface) {
                            if lock_edge_release.on_pointer_motion(
                                x,
                                y,
                                lw as f32,
                                lh as f32,
                                Instant::now(),
                            ) {
                                signal_lan_mouse_release();
                            }
                        }
                    }
                }
                UiEvent::PointerSecondaryClick { surface, .. } if surfaces.contains(&surface) => {
                    if lockscreen.on_secondary_click(&mut osk) {
                        dirty = true;
                    }
                }
                UiEvent::KeyPress {
                    evdev_code,
                    pressed,
                } => {
                    if lockscreen.on_evdev_key_event(&mut osk, evdev_code, pressed) {
                        dirty = true;
                    }
                }
                UiEvent::SessionLocked => {
                    if !greeter_mode {
                        set_logind_locked_hint_sync(true);
                        signal_lan_mouse_release();
                        lock_edge_release.mark_released(Instant::now());
                    }
                }
                UiEvent::SessionLockFinished => {
                    if using_session_lock {
                        wl.abort_session_lock(&surfaces);
                    }
                    if !greeter_mode {
                        set_logind_locked_hint_sync(false);
                    }
                    return Err("compositor finished/rejected ext-session-lock-v1".into());
                }
                UiEvent::LockSurfaceAdded { surface } => {
                    if !surfaces.contains(&surface) {
                        surfaces.push(surface);
                    }
                    dirty = true;
                }
                UiEvent::LockSurfaceRemoved { surface } => {
                    surfaces.retain(|&s| s != surface);
                    dirty = true;
                }
                _ => {}
            }
        }

        let now = Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f32().min(0.05);
        if dt >= 0.001 {
            last_tick = now;
            let standby_allowed = greeter_mode || prefs.standby_companion;
            let (rd, unlocked) = lockscreen.tick(&mut osk, dt, &sys_local, standby_allowed);
            dirty |= rd;
            if unlocked {
                if using_session_lock {
                    wl.unlock_session(&surfaces);
                }
                if greeter_mode {
                    let _ =
                        send_niri_request("{\"Action\":{\"Quit\":{\"skip_confirmation\":true}}}");
                } else {
                    set_logind_locked_hint_sync(false);
                }
                break Ok(());
            }
        }

        if dirty {
            let mut all_presented = true;
            for &sid in &surfaces {
                if !wl.frame_ready(sid) {
                    all_presented = false;
                    continue;
                }
                if let Some((lw, lh, sc)) = wl.surface_geometry(sid) {
                    canvas.resize(
                        ((lw as f32) * sc).round() as u32,
                        ((lh as f32) * sc).round() as u32,
                        sc,
                    );
                    canvas.set_screen_context(0.0, 0.0, lw as f32, lh as f32);
                    lockscreen.render(
                        &mut canvas,
                        &icons,
                        &mut text,
                        &pal,
                        &sys_local,
                        &[],
                        &mut osk,
                        &mut osk_ren,
                        &mut osk_sub_canvas,
                    );
                    if !wl.present(sid, &canvas, lockscreen.is_animating(&osk)) {
                        all_presented = false;
                    }
                }
            }
            if all_presented {
                dirty = false;
            }
        }

        let timeout_ms = if lockscreen.is_animating(&osk) {
            7
        } else if lockscreen.verifying || lockscreen.error_msg.is_some() {
            100
        } else {
            1000
        };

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
        unsafe {
            let poll_ms = if wl.has_queued_events() { 0 } else { timeout_ms };
            let _ = libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, poll_ms);
            if wakeup_fd >= 0 && (pfds[1].revents & libc::POLLIN) != 0 {
                let mut sink = 0u64;
                let _ = libc::read(wakeup_fd, &mut sink as *mut u64 as *mut libc::c_void, 8);
            }
        }
    };

    if greeter_mode && result.is_err() {
        let _ = send_niri_request("{\"Action\":{\"Quit\":{\"skip_confirmation\":true}}}");
    }
    let _ = Duration::from_millis(0);
    result
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let greeter_mode = args.iter().any(|a| a == "--greeter");
    if let Err(e) = run_lock_loop(greeter_mode, &args) {
        eprintln!("tb520fu-lock: {e}");
        std::process::exit(1);
    }
}
