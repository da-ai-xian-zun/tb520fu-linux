// SPDX-License-Identifier: MIT
//! `tb520fu-osk`: Thin CLI shim & headless `--render-png` tool.
//!
//! The live Y700 OSK surface + `fcitx5` VirtualKeyboard/Kimpanel bridge now run inside
//! `tb520fu-shell` (3-in-1 consolidated OSK sharing one Vulkan device, font atlas, and clipboard).
//! This binary preserves 100% compatibility for `tb520fu-osk show|hide|toggle|prime|reload_prefs`
//! (used by Niri `Mod+K` and `tb520fu-settings`) and offline `--render-png` verification.

use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::color::{Palette, Skin};

use tb520fu_osk::layouts::KbMode;
use tb520fu_osk::render::OskRenderer;
use tb520fu_osk::state::{OskState, PanelKind};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // 1. Remote D-Bus CLI control (`tb520fu-osk show|hide|toggle|prime|reload_prefs`)
    if let Some(first) = args.first().map(|s| s.as_str()) {
        if matches!(first, "show" | "hide" | "toggle" | "prime" | "reload_prefs") {
            if let Err(e) = call_osk_dbus(first) {
                eprintln!("tb520fu-osk {first} failed: {e}");
                std::process::exit(1);
            }
            return;
        }
        if matches!(first, "diag" | "--diag") {
            let tail_n = args
                .iter()
                .position(|a| a == "--tail")
                .and_then(|i| args.get(i + 1))
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(25);
            let path = tb520fu_osk::diag::default_diag_log_path();
            match tb520fu_osk::diag::format_diag_report(&path, tail_n) {
                Ok(report) => {
                    print!("{report}");
                    return;
                }
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
    }

    // 2. Headless Vulkan visual verification (`tb520fu-osk --render-png <path> ...`)
    if let Some(pos) = args.iter().position(|a| a == "--render-png") {
        let Some(out_path) = args.get(pos + 1) else {
            eprintln!("usage: tb520fu-osk --render-png <out.png> [--mode dock|split|float] [--panel ...] [--skin ...] [--composing]");
            std::process::exit(2);
        };
        tb520fu_ui::canvas::set_own_backdrop_default(true);
        if let Err(e) = run_headless_png(out_path, &args) {
            eprintln!("render-png failed: {e}");
            std::process::exit(1);
        }
        return;
    }

    eprintln!(
        "tb520fu-osk is now hosted inside tb520fu-shell (3-in-1 OSK + Kimpanel IME).\n\
         Usage:\n  \
         tb520fu-osk show | hide | toggle | prime | reload_prefs\n  \
         tb520fu-osk diag [--tail N]\n  \
         tb520fu-osk --render-png <out.png> [--mode dock|split|float] [--panel ...] [--composing]"
    );
    std::process::exit(2);
}

fn call_osk_dbus(method: &str) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async {
        let conn = zbus::Connection::session().await.map_err(|e| e.to_string())?;
        conn.call_method(
            Some("fyi.tb520fu.Osk"),
            "/Osk",
            Some("fyi.tb520fu.Osk"),
            method,
            &(),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    })
}

fn run_headless_png(out_path: &str, args: &[String]) -> Result<(), String> {
    let screen_w = 1472u32;
    let screen_h = 920u32;
    let scale = 2.0_f32;

    let mut state = OskState::new(screen_w, screen_h);
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--mode" if idx + 1 < args.len() => {
                state.prefs.mode = match args[idx + 1].as_str() {
                    "split" => KbMode::Split,
                    "float" => KbMode::Float,
                    "side" => KbMode::Side,
                    _ => KbMode::Dock,
                };
                idx += 1;
            }
            "--skin" if idx + 1 < args.len() => {
                state.prefs.skin = Skin::from_name(&args[idx + 1]);
                state.pal = Palette::for_skin(state.prefs.skin);
                idx += 1;
            }
            "--panel" if idx + 1 < args.len() => {
                state.panel = match args[idx + 1].as_str() {
                    "toolbox" => PanelKind::Toolbox,
                    "feedback" => PanelKind::Feedback,
                    "edit" => PanelKind::TextEdit,
                    "sym" => PanelKind::Symbols,
                    "emoji" => PanelKind::Emoji,
                    "clip" => PanelKind::Clipboard,
                    "cands" => PanelKind::Candidates,
                    "layout" => PanelKind::LayoutPicker,
                    _ => PanelKind::None,
                };
                idx += 1;
            }
            "--num" => {
                state.layout = tb520fu_osk::layouts::KbLayout::Num;
            }
            "--composing" => {
                state.preedit = "ni'hao'shi'jie".into();
                state.candidates = vec![
                    "你好世界".into(),
                    "你好".into(),
                    "你号".into(),
                    "拟好".into(),
                    "逆行".into(),
                    "霓虹".into(),
                    "泥泞".into(),
                    "柠檬".into(),
                ];
            }
            _ => {}
        }
        idx += 1;
    }
    state.push_clipboard("https://github.com/YaLTeR/niri".into());
    state.push_clipboard("Lenovo Yoga Pad Pro 12.7 (TB520FU)".into());
    state.prefs.pinned.push("ssh debian@tablet.local".into());
    state.rebuild_geometry();
    state.shown = true;
    state.slide_y.snap(0.0);

    let phys_w = ((state.metrics.surf_w as f32) * scale).round() as u32;
    let phys_h = ((state.metrics.surf_h as f32) * scale).round() as u32;
    let surf_ox = if state.prefs.mode == KbMode::Float {
        state.prefs.float_x as f32
    } else {
        0.0
    };
    let surf_oy = if state.prefs.mode == KbMode::Float {
        state.prefs.float_y as f32
    } else {
        (screen_h as f32) - (state.metrics.surf_h as f32)
    };

    let mut canvas = Canvas::new(phys_w, phys_h, scale);
    canvas.set_screen_context(surf_ox, surf_oy, screen_w as f32, screen_h as f32);
    canvas.draw_wallpaper_background(
        RectF::new(
            0.0,
            0.0,
            state.metrics.surf_w as f32,
            state.metrics.surf_h as f32,
        ),
        1.0,
    );
    let mut renderer = OskRenderer::new();
    renderer.render_overlay(&mut state, &mut canvas);
    canvas.save_png(out_path)
}
