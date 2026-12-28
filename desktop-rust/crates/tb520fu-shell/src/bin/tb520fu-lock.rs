// SPDX-License-Identifier: MIT
//! Standalone isolated Wayland `ext-session-lock-v1` lockscreen & `greetd` greeter (`tb520fu-lock`).
//!
//! Security invariants:
//! - Fail-Closed `ext-session-lock-v1`: refuses to exit unlocked if `lock_session()`
//!   fails or returns 0 lock surfaces.
//! - Multi-output safe: only `surfaces[0]` (`DSI-1`) updates `osk` dimensions, routes
//!   interactive touch hitboxes, and renders Auth + OSK; secondary external DP outputs render
//!   `render_output(..., false)` without clobbering `hits` or `osk`.
//! - Zeroizes `pw_buf` on `SessionLockFinished`, `UnlockRequested`, and all exit paths.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use tb520fu_osk::render::OskRenderer;
use tb520fu_osk::state::OskState;
use tb520fu_shell::lan_mouse_bridge::{
    signal_lan_mouse_release, LanMouseEdges, LockEdgeReleaseState,
};
use tb520fu_shell::lockscreen::Lockscreen;
use tb520fu_shell::niri_ipc::send_niri_request;
use tb520fu_shell::notifications::ShellBusEvent;
use tb520fu_shell::pam_greetd::discover_default_login_user;
use tb520fu_shell::sys_state::{
    set_logind_locked_hint_sync, spawn_shell_async_runtime, BackendStore, ShellPrefs, SysSnapshot,
};
use tb520fu_ui::canvas::Canvas;
use tb520fu_ui::color::{Palette, Skin};
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::TextEngine;
use tb520fu_ui::wayland::{KbFocus, LayerConfig, LayerKind, SurfaceId, UiEvent, WaylandApp};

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
    let mut username_arg: Option<String> = None;
    let mut session_cmd = vec!["/usr/local/bin/tb520fu-user-session".to_string()];

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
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
    let backend_store = BackendStore::global().clone();
    let bus_rx = spawn_shell_async_runtime(backend_store.clone(), auto_rotate_flag, wakeup_opt, false);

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
    lockscreen.enter_lock(&mut osk);

    let mut canvas = Canvas::new(64, 64, 2.0);
    canvas.own_backdrop = true;
    let mut touch_coords: HashMap<i32, (f32, f32)> = HashMap::new();
    let mut lock_edge_release = if greeter_mode {
        LockEdgeReleaseState::new(LanMouseEdges::default())
    } else {
        LockEdgeReleaseState::from_config()
    };
    let mut sys_local: Arc<SysSnapshot> = backend_store.snapshot();
    let mut dirty = true;
    let mut was_portrait: Option<bool> = None;
    let mut last_tick = Instant::now();

    let result: Result<(), String> = loop {
        while let Ok(bev) = bus_rx.try_recv() {
            match bev {
                ShellBusEvent::UnlockRequested if !greeter_mode => {
                    lockscreen.exit_lock_zeroized(&mut osk);
                    if using_session_lock {
                        wl.unlock_session(&surfaces);
                    }
                    set_logind_locked_hint_sync(false);
                    return Ok(());
                }
                ShellBusEvent::SystemResumed => {
                    lockscreen.on_system_resumed();
                    dirty = true;
                }
                ShellBusEvent::TouchpadLockWake => {
                    if lockscreen.auth_reveal.target < 0.5 {
                        lockscreen.open_auth_stage(&mut osk, false);
                        dirty = true;
                    }
                }
                _ => {}
            }
        }

        {
            let latest = backend_store.snapshot();
            if !Arc::ptr_eq(&latest, &sys_local) && *latest != *sys_local {
                sys_local = latest;
                dirty = true;
            }
        }

        let events = match wl.poll_events() {
            Ok(ev) => ev,
            Err(e) => break Err(e),
        };
        let primary_sid = surfaces.first().copied();
        for ev in events {
            match ev {
                UiEvent::Configured {
                    surface,
                    width,
                    height,
                    ..
                } if surfaces.contains(&surface) => {
                    // Only primary surface (`DSI-1`) controls OSK screen geometry
                    if Some(surface) == primary_sid && width > 0 && height > 0 {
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
                } if Some(surface) == primary_sid => {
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
                    if Some(surface) == primary_sid {
                        touch_coords.insert(slot, (x, y));
                        if lockscreen.on_touch_motion(&mut osk, slot, x, y) {
                            dirty = true;
                        }
                    }
                }
                UiEvent::TouchUp { surface, slot, .. } if Some(surface) == primary_sid => {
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
                } if Some(surface) == primary_sid => {
                    if lockscreen.on_scroll(dx, dy) {
                        dirty = true;
                    }
                }
                UiEvent::ScrollStop { surface } if Some(surface) == primary_sid => {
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
                    lockscreen.exit_lock_zeroized(&mut osk);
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
            let (rd, unlocked) = lockscreen.tick(&mut osk, dt, &sys_local);
            dirty |= rd;
            if unlocked {
                lockscreen.exit_lock_zeroized(&mut osk);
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
            for (idx, &sid) in surfaces.iter().enumerate() {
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
                    lockscreen.render_output(
                        &mut canvas,
                        &icons,
                        &mut text,
                        &pal,
                        &sys_local,
                        &[],
                        &mut osk,
                        &mut osk_ren,
                        &mut osk_sub_canvas,
                        idx == 0,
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
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout_ms) };
        if rc > 0 && wakeup_fd >= 0 && (pfds[1].revents & libc::POLLIN) != 0 {
            let mut tmp: u64 = 0;
            unsafe {
                let _ = libc::read(wakeup_fd, &mut tmp as *mut u64 as *mut libc::c_void, 8);
            }
        }
    };

    lockscreen.clear_password_zeroize();
    if wakeup_fd >= 0 {
        unsafe {
            libc::close(wakeup_fd);
        }
    }
    result
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let greeter_mode = args.iter().any(|a| a == "--greeter");
    if let Err(e) = run_lock_loop(greeter_mode, &args) {
        tb520fu_sys::journal::error(
            "tb520fu-lock",
            "lock_loop_exited_with_error",
            serde_json::json!({ "greeter": greeter_mode, "error": e }),
        );
        std::process::exit(1);
    }
}
