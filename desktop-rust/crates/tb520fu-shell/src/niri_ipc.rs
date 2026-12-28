// SPDX-License-Identifier: MIT
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;

use crate::sys_state::LaunchMode;

#[derive(Debug, Clone, Default)]
pub struct WorkspaceInfo {
    pub id: u64,
    pub idx: u32,
    pub output: String,
    pub is_active: bool,
    pub is_focused: bool,
}

#[derive(Debug, Clone, Default)]
pub struct WindowInfo {
    pub id: u64,
    pub title: String,
    pub app_id: String,
    pub workspace_id: Option<u64>,
    pub is_focused: bool,
    pub is_floating: bool,
    pub col_index: Option<usize>,
    pub row_index: Option<usize>,
    pub tile_pos: Option<(f64, f64)>,
    pub tile_width: f64,
    pub tile_height: f64,
}

#[derive(Debug, Clone)]
pub struct ScrollColumn {
    pub col_index: usize,
    pub width: f64,
    pub focused: bool,
    pub primary_win_id: u64,
    pub app_id: String,
    pub title: String,
    /// `(win_id, height, is_focused)` ordered top-to-bottom within this column.
    pub stack_windows: Vec<(u64, f64, bool)>,
}

#[derive(Debug, Clone)]
pub struct ExternalOutput {
    pub name: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default)]
pub struct NiriSnapshot {
    pub connected: bool,
    pub workspaces: Vec<WorkspaceInfo>,
    pub windows: Vec<WindowInfo>,
    pub overview: bool,
    pub external_dp: Option<ExternalOutput>,
}

impl NiriSnapshot {
    pub fn focused_window(&self) -> Option<&WindowInfo> {
        self.windows.iter().find(|w| w.is_focused)
    }

    /// Returns `true` when a Waydroid window is currently focused or visible side-by-side (`<= 1`
    /// column away from the focused column) on an active workspace.
    pub fn is_waydroid_visible(&self) -> bool {
        let is_wd = |app_id: &str| {
            let low = app_id.trim().to_ascii_lowercase();
            // `zui.`：ZUI 容器多窗口（tb520fu-zui-wm）的窗口，`zui.<包名>`、`zui.win.<屏号>`。
            // 认不出来时 tuned 把容器按后台压（uclamp.max 10%、赶上小核），应用启动慢、滑动卡。
            low.starts_with("waydroid") || low.contains(".waydroid") || low.starts_with("zui.")
        };
        for w in &self.windows {
            if !is_wd(&w.app_id) {
                continue;
            }
            if w.is_focused {
                return true;
            }
            let Some(ws_id) = w.workspace_id else {
                continue;
            };
            let on_active_ws = self
                .workspaces
                .iter()
                .any(|ws| ws.id == ws_id && (ws.is_active || ws.is_focused));
            if !on_active_ws {
                continue;
            }
            if w.is_floating {
                return true;
            }
            let focused_col = self
                .windows
                .iter()
                .find(|fw| fw.workspace_id == Some(ws_id) && fw.is_focused)
                .and_then(|fw| fw.col_index);
            match (w.col_index, focused_col) {
                (Some(wc), Some(fc)) if wc.abs_diff(fc) <= 1 => return true,
                (Some(wc), None) if wc <= 1 => return true,
                _ => {}
            }
        }
        false
    }

    pub fn primary_output_name(&self) -> &str {
        self.workspaces
            .iter()
            .find(|w| w.is_focused && !w.output.is_empty())
            .or_else(|| self.workspaces.iter().find(|w| w.is_active && !w.output.is_empty()))
            .map(|w| w.output.as_str())
            .unwrap_or("DSI-1")
    }

    pub fn active_workspace_on(&self, preferred_output: &str) -> Option<&WorkspaceInfo> {
        self.workspaces
            .iter()
            .find(|w| w.output == preferred_output && w.is_active)
            .or_else(|| self.workspaces.iter().find(|w| w.is_focused))
            .or_else(|| self.workspaces.iter().find(|w| w.is_active))
    }

    /// Returns `(dots, trailing_idx)` where each dot is `(ws_idx, is_active, is_trailing_empty)`.
    /// Always guarantees a permanent trailing hollow empty workspace `○` at the right end!
    pub fn workspace_dots(&self, preferred_output: &str) -> (Vec<(u32, bool, bool)>, u32) {
        let mut ws_list: Vec<&WorkspaceInfo> = self
            .workspaces
            .iter()
            .filter(|w| w.output.is_empty() || w.output == preferred_output)
            .collect();
        if ws_list.is_empty() {
            ws_list = self.workspaces.iter().collect();
        }
        ws_list.sort_by_key(|w| w.idx);

        if ws_list.is_empty() {
            return (vec![(1, true, false), (2, false, true)], 2);
        }

        let has_win = |ws_id: u64| self.windows.iter().any(|w| w.workspace_id == Some(ws_id));
        let mut dots: Vec<(u32, bool, bool)> = Vec::new();
        for w in &ws_list {
            let empty = !has_win(w.id);
            dots.push((w.idx, w.is_active, empty));
        }

        // Collapse multiple trailing empty non-active workspaces into one trailing `○`,
        // or append a synthetic trailing `○` if the last workspace is occupied or active!
        while dots.len() >= 2 {
            let last = dots[dots.len() - 1];
            let prev = dots[dots.len() - 2];
            if last.2 && !last.1 && prev.2 && !prev.1 {
                dots.pop();
            } else {
                break;
            }
        }

        let need_extra = match dots.last() {
            Some(&(_, is_act, is_empty)) => !is_empty || is_act,
            None => true,
        };
        if need_extra {
            let next_idx = dots.last().map(|d| d.0.saturating_add(1)).unwrap_or(1);
            dots.push((next_idx, false, true));
        }

        // Only the final item is marked as the trailing empty `○` ring
        let last_pos = dots.len() - 1;
        for (i, d) in dots.iter_mut().enumerate() {
            d.2 = i == last_pos && !d.1;
        }
        let trailing_idx = dots[last_pos].0;
        (dots, trailing_idx)
    }

    /// Proportional scrolling columns of `ws_id`, ordered left-to-right, including vertical stacks.
    /// Floating windows and non-scrolling windows (`col_index == None`) are strictly excluded.
    pub fn columns_of(&self, ws_id: u64) -> Vec<ScrollColumn> {
        let mut map: BTreeMap<usize, (ScrollColumn, Vec<(usize, u64, f64, bool)>)> = BTreeMap::new();
        for w in &self.windows {
            if w.workspace_id != Some(ws_id) || w.is_floating {
                continue;
            }
            let Some(col_idx) = w.col_index else {
                continue;
            };
            let row_idx = w.row_index.unwrap_or(1);
            let width = w.tile_width.max(120.0);
            let height = w.tile_height.max(80.0);
            map.entry(col_idx)
                .and_modify(|(c, rows)| {
                    c.width = c.width.max(width);
                    if w.is_focused {
                        c.focused = true;
                        c.primary_win_id = w.id;
                        c.app_id = w.app_id.clone();
                        c.title = w.title.clone();
                    }
                    rows.push((row_idx, w.id, height, w.is_focused));
                })
                .or_insert_with(|| {
                    (
                        ScrollColumn {
                            col_index: col_idx,
                            width,
                            focused: w.is_focused,
                            primary_win_id: w.id,
                            app_id: w.app_id.clone(),
                            title: w.title.clone(),
                            stack_windows: Vec::new(),
                        },
                        vec![(row_idx, w.id, height, w.is_focused)],
                    )
                });
        }
        map.into_values()
            .map(|(mut c, mut rows)| {
                rows.sort_by_key(|r| r.0);
                c.stack_windows = rows.into_iter().map(|(_, id, h, f)| (id, h, f)).collect();
                c
            })
            .collect()
    }
}

pub use tb520fu_sys::niri_cfg::{find_niri_socket as find_socket_path, send_niri_request};

enum NiriAsyncCmd {
    Json(String),
    FlushResize,
    RotateDsi { wire: String, delay_ms: u16 },
}

/// Freeze-hold window (`ms`) passed to Niri's native `DoScreenTransition` before rotating `DSI-1`.
/// Niri snapshots the pre-rotation framebuffer, holds `alpha = 1.0` for `delay_ms` while layer-shell
/// surfaces (`wallpaper`, `bar`), Niri columns, and `tb520fu-zui-wm` foreground Android tasks settle
/// to their post-rotation dimensions, then GPU-crossfades smoothly over 500ms.
pub const DSI_ROTATION_TRANSITION_DELAY_MS: u16 = 560;

#[derive(Default)]
struct CoalescedResize {
    col_width_pct: Option<f64>,
    win_height: Option<(Option<u64>, f64)>,
    queued: bool,
}

static NIRI_CMD_TX: OnceLock<mpsc::Sender<NiriAsyncCmd>> = OnceLock::new();
static COALESCE_RESIZE: OnceLock<Mutex<CoalescedResize>> = OnceLock::new();

pub(crate) const MAX_NIRI_LINE_BYTES: usize = 256 * 1024;

pub(crate) fn read_bounded_niri_line<R: BufRead>(
    reader: &mut R,
    out: &mut String,
    max_bytes: usize,
) -> std::io::Result<usize> {
    out.clear();
    let n = reader.by_ref().take((max_bytes + 1) as u64).read_line(out)?;
    if n > max_bytes && !out.ends_with('\n') {
        out.clear();
        loop {
            let buf = reader.fill_buf()?;
            if buf.is_empty() {
                break;
            }
            if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                reader.consume(pos + 1);
                break;
            }
            let len = buf.len();
            reader.consume(len);
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Niri IPC line exceeded byte cap",
        ));
    }
    Ok(n)
}

#[inline]
fn sanitize_pct(pct: f64, lo: f64, hi: f64, fallback: f64) -> f64 {
    if pct.is_finite() { pct.clamp(lo, hi) } else { fallback }
}

fn try_persistent_niri_with_reply(
    conn: &mut Option<(UnixStream, BufReader<UnixStream>)>,
    json_line: &str,
) -> Option<String> {
    let mut line = json_line.trim().to_string();
    line.push('\n');

    if let Some((ref mut s, ref mut r)) = conn {
        if s.write_all(line.as_bytes()).is_ok() && s.flush().is_ok() {
            let mut reply = String::new();
            if read_bounded_niri_line(r, &mut reply, MAX_NIRI_LINE_BYTES).is_ok_and(|n| n > 0) {
                return Some(reply);
            }
        }
    }
    *conn = None;

    let sock = find_socket_path()?;
    let mut s = UnixStream::connect(sock).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
    let Ok(s_clone) = s.try_clone() else {
        let _ = s.write_all(line.as_bytes());
        return None;
    };
    let mut r = BufReader::new(s_clone);
    if s.write_all(line.as_bytes()).is_ok() && s.flush().is_ok() {
        let mut reply = String::new();
        if read_bounded_niri_line(&mut r, &mut reply, MAX_NIRI_LINE_BYTES).is_ok_and(|n| n > 0) {
            *conn = Some((s, r));
            return Some(reply);
        }
    }
    None
}

fn try_persistent_niri(
    conn: &mut Option<(UnixStream, BufReader<UnixStream>)>,
    json_line: &str,
) {
    let _ = try_persistent_niri_with_reply(conn, json_line);
}

fn query_dsi_current_transform(
    conn: &mut Option<(UnixStream, BufReader<UnixStream>)>,
) -> Option<String> {
    let reply = try_persistent_niri_with_reply(conn, "\"Outputs\"")?;
    let v: Value = serde_json::from_str(&reply).ok()?;
    v.get("Ok")?
        .get("Outputs")?
        .get("DSI-1")?
        .get("logical")?
        .get("transform")?
        .as_str()
        .map(|s| s.to_string())
}

fn niri_cmd_sender() -> &'static mpsc::Sender<NiriAsyncCmd> {
    NIRI_CMD_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<NiriAsyncCmd>();
        let _ = std::thread::Builder::new()
            .name("tb520fu-niri-cmd".into())
            .spawn(move || {
                let mut conn: Option<(UnixStream, BufReader<UnixStream>)> = None;
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        NiriAsyncCmd::Json(req) => {
                            try_persistent_niri(&mut conn, &req);
                        }
                        NiriAsyncCmd::RotateDsi { wire, delay_ms } => {
                            if query_dsi_current_transform(&mut conn).as_deref() == Some(wire.as_str()) {
                                continue;
                            }
                            if let Some(out_js) = build_dsi_transform_json(&wire) {
                                let trans_js = build_screen_transition_json(delay_ms);
                                try_persistent_niri(&mut conn, &trans_js);
                                try_persistent_niri(&mut conn, &out_js);
                            }
                        }
                        NiriAsyncCmd::FlushResize => {
                            let (cw, wh) = if let Some(m) = COALESCE_RESIZE.get() {
                                let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                                g.queued = false;
                                (g.col_width_pct.take(), g.win_height.take())
                            } else {
                                (None, None)
                            };
                            if let Some(p) = cw {
                                try_persistent_niri(
                                    &mut conn,
                                    &format!(
                                        "{{\"Action\":{{\"SetColumnWidth\":{{\"change\":{{\"SetProportion\":{p:.2}}}}}}}}}"
                                    ),
                                );
                            }
                            if let Some((win_id, p)) = wh {
                                let id_json = match win_id {
                                    Some(id) => id.to_string(),
                                    None => "null".into(),
                                };
                                try_persistent_niri(
                                    &mut conn,
                                    &format!(
                                        "{{\"Action\":{{\"SetWindowHeight\":{{\"id\":{id_json},\"change\":{{\"SetProportion\":{p:.2}}}}}}}}}"
                                    ),
                                );
                            }
                        }
                    }
                }
            });
        tx
    })
}

fn enqueue_niri_json(req: String) {
    let _ = niri_cmd_sender().send(NiriAsyncCmd::Json(req));
}

pub fn toggle_overview() {
    crate::sys_state::request_gpu_boost(650);
    enqueue_niri_json("{\"Action\":{\"ToggleOverview\":{}}}".into());
}

pub fn focus_window(id: u64) {
    crate::sys_state::request_gpu_boost(450);
    enqueue_niri_json(format!("{{\"Action\":{{\"FocusWindow\":{{\"id\":{id}}}}}}}"));
}

pub fn close_window(id: u64) {
    crate::sys_state::request_gpu_boost(450);
    enqueue_niri_json(format!("{{\"Action\":{{\"CloseWindow\":{{\"id\":{id}}}}}}}"));
}

pub fn focus_workspace_idx(idx: u8) {
    crate::sys_state::request_gpu_boost(550);
    enqueue_niri_json(format!(
        "{{\"Action\":{{\"FocusWorkspace\":{{\"reference\":{{\"Index\":{idx}}}}}}}}}"
    ));
}

pub fn focus_trailing_empty_workspace(niri: &NiriSnapshot) {
    let (_, trailing_idx) = niri.workspace_dots("DSI-1");
    focus_workspace_idx(trailing_idx.min(250) as u8);
}

/// Set focused column width as percentage (`18.0..=100.0`), coalesced across 240Hz touch frames.
pub fn set_column_width_pct(pct: f64) {
    let p = sanitize_pct(pct, 18.0, 100.0, 50.0);
    let slot = COALESCE_RESIZE.get_or_init(|| Mutex::new(CoalescedResize::default()));
    let should_send = {
        let mut g = slot.lock().unwrap_or_else(|e| e.into_inner());
        g.col_width_pct = Some(p);
        if !g.queued {
            g.queued = true;
            true
        } else {
            false
        }
    };
    if should_send {
        let _ = niri_cmd_sender().send(NiriAsyncCmd::FlushResize);
    }
}

/// Set window height inside a vertical stack as percentage (`18.0..=85.0`), coalesced across 240Hz touch frames.
pub fn set_window_height_pct(win_id: Option<u64>, pct: f64) {
    let p = sanitize_pct(pct, 18.0, 85.0, 50.0);
    let slot = COALESCE_RESIZE.get_or_init(|| Mutex::new(CoalescedResize::default()));
    let should_send = {
        let mut g = slot.lock().unwrap_or_else(|e| e.into_inner());
        g.win_height = Some((win_id, p));
        if !g.queued {
            g.queued = true;
            true
        } else {
            false
        }
    };
    if should_send {
        let _ = niri_cmd_sender().send(NiriAsyncCmd::FlushResize);
    }
}

/// Double-tap gutter reset: restore balanced `50%` column width.
pub fn reset_50_50_scaled(aspect_locked: bool, sw: f64, sh: f64) {
    let pct = tb520fu_sys::config::effective_preset_pct_with_gaps(50, aspect_locked, sw, sh, 0, true);
    set_column_width_pct(pct);
}

pub fn set_window_width_pct(win_id: Option<u64>, pct: f64) {
    crate::sys_state::request_gpu_boost(450);
    let p = sanitize_pct(pct, 18.0, 100.0, 50.0);
    let id_json = win_id.map(|i| i.to_string()).unwrap_or_else(|| "null".into());
    enqueue_niri_json(format!(
        "{{\"Action\":{{\"SetWindowWidth\":{{\"id\":{id_json},\"change\":{{\"SetProportion\":{p:.4}}}}}}}}}"
    ));
}

pub fn set_window_height_pct_id(win_id: Option<u64>, pct: f64) {
    crate::sys_state::request_gpu_boost(450);
    let p = sanitize_pct(pct, 18.0, 95.0, 50.0);
    let id_json = win_id.map(|i| i.to_string()).unwrap_or_else(|| "null".into());
    enqueue_niri_json(format!(
        "{{\"Action\":{{\"SetWindowHeight\":{{\"id\":{id_json},\"change\":{{\"SetProportion\":{p:.4}}}}}}}}}"
    ));
}

pub fn toggle_window_floating_id(win_id: u64) {
    crate::sys_state::request_gpu_boost(500);
    enqueue_niri_json(format!(
        "{{\"Action\":{{\"ToggleWindowFloating\":{{\"id\":{win_id}}}}}}}"
    ));
}

pub fn move_window_to_tiling_id(win_id: u64) {
    crate::sys_state::request_gpu_boost(500);
    enqueue_niri_json(format!(
        "{{\"Action\":{{\"MoveWindowToTiling\":{{\"id\":{win_id}}}}}}}"
    ));
}

pub fn center_window_id(win_id: u64) {
    crate::sys_state::request_gpu_boost(450);
    enqueue_niri_json(format!(
        "{{\"Action\":{{\"CenterWindow\":{{\"id\":{win_id}}}}}}}"
    ));
}

/// Apply an independent Niri column width preset (`20.0..=100.0`) from the Window Top-Pill Menu.
/// Per Niri's scrollable-strip design philosophy, changing a window's width preset only resizes
/// that window's column and never mutates neighbor columns (coupled resizing happens only when
/// explicitly dragging the split seam between two columns).
pub fn apply_split_preset_for_window(snap: &NiriSnapshot, win_id: u64, pct: f64) {
    if let Some(win) = snap.windows.iter().find(|w| w.id == win_id) {
        if win.is_floating {
            move_window_to_tiling_id(win_id);
        }
    }
    set_window_width_pct(Some(win_id), sanitize_pct(pct, 20.0, 100.0, 50.0));
}

#[allow(dead_code)]
pub fn reset_50_50() {
    reset_50_50_scaled(true, 1472.0, 920.0);
}

pub fn spawn_command(argv: &[String]) {
    if argv.is_empty() {
        return;
    }
    crate::sys_state::request_gpu_boost(650);
    if let Ok(cmd_json) = serde_json::to_string(argv) {
        enqueue_niri_json(format!(
            "{{\"Action\":{{\"Spawn\":{{\"command\":{cmd_json}}}}}}}"
        ));
    }
}

pub fn spawn_app_with_mode(argv: Vec<String>, mode: LaunchMode, niri: &NiriSnapshot) {
    if argv.is_empty() {
        return;
    }
    let (_, trailing_idx) = niri.workspace_dots("DSI-1");
    std::thread::spawn(move || match mode {
        LaunchMode::NewCol => {
            spawn_command(&argv);
        }
        LaunchMode::NewWs => {
            focus_workspace_idx(trailing_idx.min(250) as u8);
            std::thread::sleep(Duration::from_millis(60));
            spawn_command(&argv);
        }
    });
}

pub(crate) fn normalize_dsi_transform_wire(transform_variant: &str) -> Option<&'static str> {
    match transform_variant {
        "Normal" | "normal" => Some("Normal"),
        "90" | "_90" => Some("90"),
        "180" | "_180" => Some("180"),
        "270" | "_270" => Some("270"),
        "Flipped" | "flipped" => Some("Flipped"),
        "Flipped90" | "flipped-90" => Some("Flipped90"),
        "Flipped180" | "flipped-180" => Some("Flipped180"),
        "Flipped270" | "flipped-270" => Some("Flipped270"),
        _ => None,
    }
}

pub(crate) fn build_screen_transition_json(delay_ms: u16) -> String {
    format!("{{\"Action\":{{\"DoScreenTransition\":{{\"delay_ms\":{delay_ms}}}}}}}")
}

/// Rotate `DSI-1` using Niri's exact serde wire variant names
/// (`"Normal"`, `"90"`, `"180"`, `"270"`, `"Flipped"`, `"Flipped90"`, `"Flipped180"`, `"Flipped270"`).
pub(crate) fn build_dsi_transform_json(transform_variant: &str) -> Option<String> {
    let wire = normalize_dsi_transform_wire(transform_variant)?;
    let tv = serde_json::to_string(wire).ok()?;
    Some(format!("{{\"Output\":{{\"output\":\"DSI-1\",\"action\":{{\"Transform\":{{\"transform\":{tv}}}}}}}}}"))
}

pub fn set_dsi_transform(transform_variant: &str) {
    if let Some(wire) = normalize_dsi_transform_wire(transform_variant) {
        crate::sys_state::request_gpu_boost(950);
        let _ = niri_cmd_sender().send(NiriAsyncCmd::RotateDsi {
            wire: wire.to_string(),
            delay_ms: DSI_ROTATION_TRANSITION_DELAY_MS,
        });
    }
}

/// Switch `DSI-1` refresh rate to the closest supported `2944x1840` mode (`144Hz`/`120Hz` high vs `60Hz` power-save).
pub fn set_dsi_refresh_hz(desired_hz: f64) {
    let mut best_hz = desired_hz;
    if let Some(reply) = send_niri_request("\"Outputs\"") {
        if let Ok(v) = serde_json::from_str::<Value>(&reply) {
            if let Some(modes) = v
                .get("Ok")
                .and_then(|o| o.get("Outputs"))
                .and_then(|o| o.get("DSI-1"))
                .and_then(|d| d.get("modes"))
                .and_then(|m| m.as_array())
            {
                let mut best_diff = f64::MAX;
                for m in modes {
                    let w = m.get("width").and_then(|x| x.as_u64()).unwrap_or(0);
                    let h = m.get("height").and_then(|x| x.as_u64()).unwrap_or(0);
                    let r_mhz = m.get("refresh_rate").and_then(|x| x.as_u64()).unwrap_or(0);
                    if w == 2944 && h == 1840 && r_mhz > 0 {
                        let hz = (r_mhz as f64) / 1000.0;
                        let diff = (hz - desired_hz).abs();
                        if diff < best_diff {
                            best_diff = diff;
                            best_hz = hz;
                        }
                    }
                }
            }
        }
    }
    let req = format!(
        "{{\"Output\":{{\"output\":\"DSI-1\",\"action\":{{\"Mode\":{{\"mode\":{{\"Specific\":{{\"width\":2944,\"height\":1840,\"refresh\":{best_hz:.3}}}}}}}}}}}}}"
    );
    let _ = send_niri_request(&req);
}

/// Enable or disable an external DisplayPort output (`DP-1`, `DP-2`, etc.).
pub(crate) fn build_output_power_json(output_name: &str, enable: bool) -> Option<String> {
    if output_name.is_empty() || output_name.len() > 64 {
        return None;
    }
    let name_js = serde_json::to_string(output_name).ok()?;
    let act = if enable { "\"On\"" } else { "\"Off\"" };
    Some(format!("{{\"Output\":{{\"output\":{name_js},\"action\":{act}}}}}"))
}

pub fn set_output_power(output_name: &str, enable: bool) {
    if let Some(js) = build_output_power_json(output_name, enable) {
        enqueue_niri_json(js);
    }
}

pub fn power_off_monitors() {
    enqueue_niri_json("{\"Action\":{\"PowerOffMonitors\":{}}}".into());
}

pub fn power_on_monitors() {
    enqueue_niri_json("{\"Action\":{\"PowerOnMonitors\":{}}}".into());
}

/// Select one representative tiled window ID per Niri column so portrait/landscape policy
/// resizes every open column (not only the currently focused column) while skipping floating
/// windows and avoiding duplicate `SetWindowWidth` calls on vertically stacked columns.
pub fn portrait_policy_target_window_ids(snap: &NiriSnapshot) -> Vec<u64> {
    let mut ids: Vec<u64> = Vec::new();
    let mut seen_cols: Vec<(u64, usize, usize)> = Vec::new(); // (ws_id, col_idx, out_idx)
    for w in &snap.windows {
        if w.is_floating {
            continue;
        }
        if let (Some(ws_id), Some(col_idx)) = (w.workspace_id, w.col_index) {
            if let Some(&(_, _, pos)) = seen_cols
                .iter()
                .find(|&&(ws, col, _)| ws == ws_id && col == col_idx)
            {
                if w.is_focused {
                    ids[pos] = w.id;
                }
                continue;
            }
            let pos = ids.len();
            ids.push(w.id);
            seen_cols.push((ws_id, col_idx, pos));
        } else {
            ids.push(w.id);
        }
    }
    ids
}

/// Portrait Policy A: expand all tiled columns to full width in portrait, restore `50%` split on landscape return.
pub fn apply_portrait_policy(
    snap: &NiriSnapshot,
    is_portrait: bool,
    aspect_locked: bool,
    sw: f64,
    sh: f64,
) {
    let base = if is_portrait { 100 } else { 50 };
    let pct =
        tb520fu_sys::config::effective_preset_pct_with_gaps(base, aspect_locked, sw, sh, 2, true);
    let ids = portrait_policy_target_window_ids(snap);
    if ids.is_empty() {
        set_column_width_pct(pct);
    } else {
        for id in ids {
            set_window_width_pct(Some(id), pct);
        }
    }
}

/// Find newly opened tiled windows in portrait mode whose initial width is narrower than
/// the full-width threshold (`< 85%` of logical portrait width).
pub fn portrait_new_window_ids_to_expand(
    prev: &NiriSnapshot,
    next: &NiriSnapshot,
    is_portrait: bool,
    sw: f64,
) -> Vec<u64> {
    if !is_portrait || sw <= 0.0 {
        return Vec::new();
    }
    let threshold = sw * 0.85;
    next.windows
        .iter()
        .filter(|w| {
            !w.is_floating
                && w.tile_width < threshold
                && !prev.windows.iter().any(|old| old.id == w.id)
        })
        .map(|w| w.id)
        .collect()
}

/// Expand newly opened tiled windows to full column width when in portrait orientation.
pub fn expand_new_portrait_windows(
    prev: &NiriSnapshot,
    next: &NiriSnapshot,
    is_portrait: bool,
    aspect_locked: bool,
    sw: f64,
    sh: f64,
) {
    let ids = portrait_new_window_ids_to_expand(prev, next, is_portrait, sw);
    if ids.is_empty() {
        return;
    }
    let pct =
        tb520fu_sys::config::effective_preset_pct_with_gaps(100, aspect_locked, sw, sh, 2, true);
    for id in ids {
        set_window_width_pct(Some(id), pct);
    }
}

pub fn query_external_dp() -> Option<ExternalOutput> {
    let reply = send_niri_request("\"Outputs\"")?;
    let v: Value = serde_json::from_str(&reply).ok()?;
    let outputs = v.get("Ok")?.get("Outputs")?.as_object()?;
    for (name, obj) in outputs {
        if name != "DSI-1" {
            let enabled = obj.get("logical").is_some_and(|l| !l.is_null());
            return Some(ExternalOutput {
                name: name.clone(),
                enabled,
            });
        }
    }
    None
}

fn parse_window(v: &Value) -> Option<WindowInfo> {
    let id = v.get("id")?.as_u64()?;
    let title = v
        .get("title")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let app_id = v
        .get("app_id")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let workspace_id = v.get("workspace_id").and_then(|x| x.as_u64());
    let is_focused = v.get("is_focused").and_then(|x| x.as_bool()).unwrap_or(false);
    let mut is_floating = v
        .get("is_floating")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let (mut col_index, mut row_index, mut tile_pos, mut tile_width, mut tile_height) =
        (None, None, None, 600.0, 960.0);
    if let Some(layout) = v.get("layout") {
        apply_layout(
            layout,
            &mut is_floating,
            &mut col_index,
            &mut row_index,
            &mut tile_pos,
            &mut tile_width,
            &mut tile_height,
        );
    }
    Some(WindowInfo {
        id,
        title,
        app_id,
        workspace_id,
        is_focused,
        is_floating,
        col_index,
        row_index,
        tile_pos,
        tile_width,
        tile_height,
    })
}

fn apply_layout(
    layout: &Value,
    is_floating: &mut bool,
    col_index: &mut Option<usize>,
    row_index: &mut Option<usize>,
    tile_pos: &mut Option<(f64, f64)>,
    tile_width: &mut f64,
    tile_height: &mut f64,
) {
    *col_index = None;
    *row_index = None;
    if let Some(pos) = layout.get("pos_in_scrolling_layout").and_then(|p| p.as_array()) {
        if let Some(c) = pos.first().and_then(|x| x.as_u64()) {
            *col_index = Some(c as usize);
        }
        if let Some(r) = pos.get(1).and_then(|x| x.as_u64()) {
            *row_index = Some(r as usize);
        }
        *is_floating = false;
    } else if layout.get("pos_in_scrolling_layout").is_some_and(|p| p.is_null()) {
        *is_floating = true;
    }
    *tile_pos = layout
        .get("tile_pos_in_workspace_view")
        .and_then(|p| p.as_array())
        .and_then(|arr| Some((arr.first()?.as_f64()?, arr.get(1)?.as_f64()?)));
    if let Some(sz) = layout.get("tile_size").and_then(|s| s.as_array()) {
        if let Some(w) = sz.first().and_then(|x| x.as_f64()) {
            *tile_width = w;
        }
        if let Some(h) = sz.get(1).and_then(|x| x.as_f64()) {
            *tile_height = h;
        }
    }
}

fn handle_event_line(snap: &mut NiriSnapshot, line: &str) -> (bool, bool) {
    let Ok(ev) = serde_json::from_str::<Value>(line) else {
        return (false, false);
    };
    if let Some(ws_arr) = ev
        .get("WorkspacesChanged")
        .and_then(|x| x.get("workspaces"))
        .and_then(|x| x.as_array())
    {
        snap.workspaces = ws_arr
            .iter()
            .filter_map(|w| {
                Some(WorkspaceInfo {
                    id: w.get("id")?.as_u64()?,
                    idx: w.get("idx").and_then(|x| x.as_u64()).unwrap_or(1) as u32,
                    output: w
                        .get("output")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    is_active: w.get("is_active").and_then(|x| x.as_bool()).unwrap_or(false),
                    is_focused: w
                        .get("is_focused")
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false),
                })
            })
            .collect();
        return (true, true);
    }
    if let Some(wa) = ev.get("WorkspaceActivated") {
        if let Some(id) = wa.get("id").and_then(|x| x.as_u64()) {
            let focused = wa.get("focused").and_then(|x| x.as_bool()).unwrap_or(false);
            let target_out = snap
                .workspaces
                .iter()
                .find(|w| w.id == id)
                .map(|w| w.output.clone());
            if let Some(out) = target_out {
                for w in &mut snap.workspaces {
                    if w.output == out {
                        w.is_active = w.id == id;
                    }
                    if focused {
                        w.is_focused = w.id == id;
                    }
                }
                return (true, false);
            }
        }
    }
    if let Some(win_arr) = ev
        .get("WindowsChanged")
        .and_then(|x| x.get("windows"))
        .and_then(|x| x.as_array())
    {
        snap.windows = win_arr.iter().filter_map(parse_window).collect();
        return (true, false);
    }
    if let Some(wobj) = ev.get("WindowOpenedOrChanged").and_then(|x| x.get("window")) {
        if let Some(win) = parse_window(wobj) {
            if win.is_focused {
                for existing in &mut snap.windows {
                    existing.is_focused = false;
                }
            }
            if let Some(slot) = snap.windows.iter_mut().find(|x| x.id == win.id) {
                *slot = win;
            } else {
                snap.windows.push(win);
            }
            return (true, false);
        }
    }
    if let Some(id) = ev
        .get("WindowClosed")
        .and_then(|x| x.get("id"))
        .and_then(|x| x.as_u64())
    {
        snap.windows.retain(|w| w.id != id);
        return (true, false);
    }
    if let Some(fc) = ev.get("WindowFocusChanged") {
        let id_opt = fc.get("id").and_then(|x| x.as_u64());
        for w in &mut snap.windows {
            w.is_focused = Some(w.id) == id_opt;
        }
        return (true, false);
    }
    if let Some(changes) = ev
        .get("WindowLayoutsChanged")
        .and_then(|x| x.get("changes"))
        .and_then(|x| x.as_array())
    {
        for pair in changes {
            if let Some(arr) = pair.as_array() {
                if arr.len() == 2 {
                    if let Some(id) = arr[0].as_u64() {
                        if let Some(w) = snap.windows.iter_mut().find(|w| w.id == id) {
                            apply_layout(
                                &arr[1],
                                &mut w.is_floating,
                                &mut w.col_index,
                                &mut w.row_index,
                                &mut w.tile_pos,
                                &mut w.tile_width,
                                &mut w.tile_height,
                            );
                        }
                    }
                }
            }
        }
        return (true, false);
    }
    if let Some(ov) = ev
        .get("OverviewOpenedOrClosed")
        .and_then(|x| x.get("is_open"))
        .and_then(|x| x.as_bool())
    {
        snap.overview = ov;
        crate::sys_state::request_gpu_boost(650);
        return (true, false);
    }
    if ev.get("ConfigLoaded").is_some() {
        return (true, true);
    }
    (false, false)
}

#[cfg(test)]
mod g25_fix_01_tests {
    use super::*;

    #[test]
    fn bounded_line_drains_oversized_frame_and_escapes_output_json() {
        let mut raw = b"x".repeat(512);
        raw.extend_from_slice(b"\n{\"ConfigLoaded\":{}}\n");
        let mut cur = std::io::Cursor::new(raw);
        let mut out = String::new();
        assert!(read_bounded_niri_line(&mut cur, &mut out, 128).is_err());
        assert!(read_bounded_niri_line(&mut cur, &mut out, 128).is_ok());
        assert_eq!(out.trim(), r#"{"ConfigLoaded":{}}"#);

        let js = build_output_power_json("DP-1\",\"inject\":1", true).expect("json");
        let parsed: Value = serde_json::from_str(&js).expect("valid escaped json");
        assert_eq!(parsed["Output"]["output"], "DP-1\",\"inject\":1");
        assert!(build_dsi_transform_json("Normal").is_some());
        assert!(build_dsi_transform_json("Evil\"}").is_none());
        assert_eq!(sanitize_pct(f64::NAN, 18.0, 100.0, 50.0), 50.0);
    }
}

pub fn spawn_niri_listener(shared: Arc<Mutex<NiriSnapshot>>, wakeup_fd: Option<i32>) {
    std::thread::Builder::new()
        .name("tb520fu-niri-ipc".into())
        .spawn(move || {
            let wake = || {
                if let Some(fd) = wakeup_fd {
                    let one: u64 = 1;
                    unsafe {
                        let _ = libc::write(fd, &one as *const u64 as *const libc::c_void, 8);
                    }
                }
            };

            loop {
                let Some(sock) = find_socket_path() else {
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                };
                let Ok(mut stream) = UnixStream::connect(&sock) else {
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                };
                if stream.write_all(b"\"EventStream\"\n").is_err() {
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }
                let dp = query_external_dp();
                {
                    let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                    st.connected = true;
                    st.external_dp = dp;
                }
                wake();

                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                let mut last_wd_vis: Option<bool> = None;
                while read_bounded_niri_line(&mut reader, &mut line, MAX_NIRI_LINE_BYTES).is_ok_and(|n| n > 0) {
                    let (changed, need_dp, wd_vis) = {
                        let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                        let (ch, nd) = handle_event_line(&mut st, line.trim());
                        let wv = if ch { Some(st.is_waydroid_visible()) } else { None };
                        (ch, nd, wv)
                    };
                    if let Some(vis) = wd_vis {
                        if last_wd_vis != Some(vis) {
                            last_wd_vis = Some(vis);
                            crate::sys_state::set_waydroid_active(vis);
                        }
                    }
                    if need_dp {
                        let dp = query_external_dp();
                        shared.lock().unwrap_or_else(|e| e.into_inner()).external_dp = dp;
                    }
                    if changed {
                        wake();
                    }
                    line.clear();
                }

                shared.lock().unwrap_or_else(|e| e.into_inner()).connected = false;
                if last_wd_vis == Some(true) {
                    crate::sys_state::set_waydroid_active(false);
                }
                wake();
                std::thread::sleep(Duration::from_secs(2));
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waydroid_visibility_matches_focused_floating_and_adjacent_zui_columns() {
        let mut snap = NiriSnapshot {
            connected: true,
            workspaces: vec![
                WorkspaceInfo { id: 10, idx: 1, output: "DSI-1".into(), is_active: true, is_focused: true },
                WorkspaceInfo { id: 20, idx: 2, output: "DSI-1".into(), is_active: false, is_focused: false },
            ],
            windows: vec![
                WindowInfo { id: 1, app_id: "foot".into(), workspace_id: Some(10), is_focused: true, col_index: Some(2), ..Default::default() },
                WindowInfo { id: 2, app_id: "zui.com.tencent.mm".into(), workspace_id: Some(10), col_index: Some(4), ..Default::default() },
            ],
            ..Default::default()
        };
        assert!(!snap.is_waydroid_visible(), "2 columns away must count as off-screen");
        snap.windows[1].col_index = Some(3);
        assert!(snap.is_waydroid_visible(), "adjacent zui.* column must boost Waydroid");
        snap.windows[1].workspace_id = Some(20);
        assert!(!snap.is_waydroid_visible(), "inactive workspace must not boost Waydroid");
        snap.windows[1].workspace_id = Some(10);
        snap.windows[1].col_index = None;
        snap.windows[1].is_floating = true;
        snap.windows[1].app_id = "io.waydroid.Session".into();
        assert!(snap.is_waydroid_visible(), "floating Waydroid on active workspace is visible");
        snap.windows[0].is_focused = false;
        snap.windows[1].is_floating = false;
        snap.windows[1].is_focused = true;
        snap.windows[1].app_id = "Waydroid".into();
        assert!(snap.is_waydroid_visible());
    }

    #[test]
    fn workspace_dots_collapses_trailing_empty_and_appends_ring() {
        let (dots0, trail0) = NiriSnapshot::default().workspace_dots("DSI-1");
        assert_eq!(dots0, vec![(1, true, false), (2, false, true)]);
        assert_eq!(trail0, 2);

        let snap_multi = NiriSnapshot {
            workspaces: vec![
                WorkspaceInfo { id: 1, idx: 1, output: "DSI-1".into(), is_active: true, is_focused: true },
                WorkspaceInfo { id: 2, idx: 2, output: "DSI-1".into(), is_active: false, is_focused: false },
                WorkspaceInfo { id: 3, idx: 3, output: "DSI-1".into(), is_active: false, is_focused: false },
                WorkspaceInfo { id: 9, idx: 1, output: "DP-1".into(), is_active: true, is_focused: false },
            ],
            windows: vec![WindowInfo { id: 100, workspace_id: Some(1), ..Default::default() }],
            ..Default::default()
        };
        assert_eq!(snap_multi.workspace_dots("DSI-1"), (vec![(1, true, false), (2, false, true)], 2));

        let snap_occ = NiriSnapshot {
            workspaces: vec![
                WorkspaceInfo { id: 1, idx: 1, output: "DSI-1".into(), is_active: true, is_focused: true },
                WorkspaceInfo { id: 2, idx: 2, output: "DSI-1".into(), is_active: false, is_focused: false },
            ],
            windows: vec![WindowInfo { id: 101, workspace_id: Some(2), ..Default::default() }],
            ..Default::default()
        };
        assert_eq!(
            snap_occ.workspace_dots("DSI-1"),
            (vec![(1, true, false), (2, false, false), (3, false, true)], 3)
        );
    }

    #[test]
    fn columns_of_stacks_rows_top_to_bottom_and_excludes_floating() {
        let snap = NiriSnapshot {
            windows: vec![
                WindowInfo { id: 10, app_id: "top".into(), title: "Top".into(), workspace_id: Some(5), col_index: Some(1), row_index: Some(2), tile_width: 80.0, tile_height: 40.0, is_focused: true, ..Default::default() },
                WindowInfo { id: 11, app_id: "first".into(), title: "First".into(), workspace_id: Some(5), col_index: Some(1), row_index: Some(1), tile_width: 720.0, tile_height: 440.0, is_focused: false, ..Default::default() },
                WindowInfo { id: 12, app_id: "float".into(), workspace_id: Some(5), is_floating: true, col_index: Some(1), ..Default::default() },
                WindowInfo { id: 13, app_id: "unplaced".into(), workspace_id: Some(5), col_index: None, ..Default::default() },
            ],
            ..Default::default()
        };
        let cols = snap.columns_of(5);
        assert_eq!(cols.len(), 1);
        assert_eq!(cols[0].width, 720.0);
        assert!(cols[0].focused && cols[0].primary_win_id == 10);
        assert_eq!(cols[0].stack_windows, vec![(11, 440.0, false), (10, 80.0, true)]);
    }

    #[test]
    fn primary_output_and_active_workspace_fallback_order() {
        let mut snap = NiriSnapshot::default();
        assert_eq!(snap.primary_output_name(), "DSI-1");
        assert!(snap.active_workspace_on("DSI-1").is_none());
        snap.workspaces = vec![
            WorkspaceInfo { id: 1, idx: 1, output: "DSI-1".into(), is_active: true, is_focused: false },
            WorkspaceInfo { id: 2, idx: 1, output: "DP-1".into(), is_active: true, is_focused: true },
        ];
        assert_eq!(snap.primary_output_name(), "DP-1");
        assert_eq!(snap.active_workspace_on("DSI-1").map(|w| w.id), Some(1));
        assert_eq!(snap.active_workspace_on("HDMI-A-1").map(|w| w.id), Some(2));
    }

    #[test]
    fn handle_event_line_full_lifecycle_and_malformed_json() {
        let mut snap = NiriSnapshot::default();
        assert_eq!(handle_event_line(&mut snap, ""), (false, false));
        assert_eq!(handle_event_line(&mut snap, "{not json"), (false, false));
        assert_eq!(handle_event_line(&mut snap, r#"{"UnknownEvent":{}}"#), (false, false));

        let ws_ev = r#"{"WorkspacesChanged":{"workspaces":[{"id":1,"idx":1,"output":"DSI-1","is_active":true,"is_focused":true},{"id":2,"idx":2,"output":"DSI-1","is_active":false,"is_focused":false},{"id":3,"idx":1,"output":"DP-1","is_active":true,"is_focused":false}]}}"#;
        assert_eq!(handle_event_line(&mut snap, ws_ev), (true, true));
        assert_eq!(handle_event_line(&mut snap, r#"{"WorkspaceActivated":{"id":2,"focused":true}}"#), (true, false));
        assert!(!snap.workspaces[0].is_active && snap.workspaces[1].is_active && snap.workspaces[2].is_active);

        let win_ev = r#"{"WindowsChanged":{"windows":[{"id":41,"title":"Term","app_id":"foot","workspace_id":2,"is_focused":true,"is_floating":false,"layout":{"pos_in_scrolling_layout":[1,1],"tile_pos_in_workspace_view":[12.0,12.0],"tile_size":[700.0,880.0]}}]}}"#;
        assert_eq!(handle_event_line(&mut snap, win_ev), (true, false));
        let open_ev = r#"{"WindowOpenedOrChanged":{"window":{"id":42,"title":"Web","app_id":"firefox","workspace_id":2,"is_focused":true,"layout":{"pos_in_scrolling_layout":[2,1],"tile_size":[740.0,880.0]}}}}"#;
        assert_eq!(handle_event_line(&mut snap, open_ev), (true, false));
        assert!(!snap.windows[0].is_focused && snap.focused_window().map(|w| w.id) == Some(42));

        let lay_ev = r#"{"WindowLayoutsChanged":{"changes":[[42,{"pos_in_scrolling_layout":null,"tile_size":[640.0,480.0]}]]}}"#;
        assert_eq!(handle_event_line(&mut snap, lay_ev), (true, false));
        let w42 = snap.windows.iter().find(|w| w.id == 42).expect("win 42");
        assert!(w42.is_floating && w42.col_index.is_none() && w42.tile_width == 640.0);

        assert_eq!(handle_event_line(&mut snap, r#"{"WindowFocusChanged":{"id":null}}"#), (true, false));
        assert!(snap.focused_window().is_none());
        assert_eq!(handle_event_line(&mut snap, r#"{"OverviewOpenedOrClosed":{"is_open":true}}"#), (true, false));
        assert!(snap.overview);
        assert_eq!(handle_event_line(&mut snap, r#"{"WindowClosed":{"id":41}}"#), (true, false));
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(handle_event_line(&mut snap, r#"{"ConfigLoaded":{"failed":false}}"#), (true, true));
    }

    #[test]
    fn parse_window_handles_missing_id_and_partial_layout_arrays() {
        let missing_id: Value = serde_json::from_str(r#"{"title":"NoId"}"#).expect("json");
        assert!(parse_window(&missing_id).is_none());
        let partial: Value = serde_json::from_str(
            r#"{"id":7,"layout":{"pos_in_scrolling_layout":[3],"tile_pos_in_workspace_view":[10.0]}}"#,
        ).expect("json");
        let w = parse_window(&partial).expect("valid window");
        assert_eq!((w.col_index, w.row_index, w.tile_pos), (Some(3), None, None));
        assert_eq!((w.tile_width, w.tile_height), (600.0, 960.0));
    }

    #[test]
    fn try_persistent_niri_reuses_live_pair_and_clears_on_peer_eof() {
        let (a, mut b) = UnixStream::pair().expect("unix pair");
        let r = BufReader::new(a.try_clone().expect("clone"));
        let mut conn = Some((a, r));
        let peer = std::thread::spawn(move || {
            let mut br = BufReader::new(b.try_clone().expect("clone"));
            let mut req = String::new();
            br.read_line(&mut req).expect("read req");
            assert_eq!(req, "{\"Action\":{\"ToggleOverview\":{}}}\n");
            b.write_all(b"\"Handled\"\n").expect("write reply");
            b.flush().expect("flush");
        });
        try_persistent_niri(&mut conn, r#"{"Action":{"ToggleOverview":{}}}"#);
        assert!(conn.is_some());
        peer.join().expect("peer join");
        try_persistent_niri(&mut conn, r#"{"Action":{"ToggleOverview":{}}}"#);
        assert!(conn.is_none());
    }

    #[test]
    fn coalesced_resize_clamps_bounds_safely() {
        set_column_width_pct(5.0);
        set_window_height_pct(Some(9), 150.0);
        if let Some(m) = COALESCE_RESIZE.get() {
            let g = m.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cw) = g.col_width_pct {
                assert!((18.0..=100.0).contains(&cw));
            }
            if let Some((_, wh)) = g.win_height {
                assert!((18.0..=85.0).contains(&wh));
            }
        }
    }

    #[test]
    fn workspace_dots_high_index_preserves_monotonic_trailing_slot() {
        let snap = NiriSnapshot {
            workspaces: vec![WorkspaceInfo { id: 99, idx: 300, output: "DSI-1".into(), is_active: true, is_focused: true }],
            ..Default::default()
        };
        let (dots, trailing) = snap.workspace_dots("DSI-1");
        assert_eq!((trailing, dots.last().copied()), (301, Some((301, false, true))));
    }

    #[test]
    fn portrait_new_window_expands_only_new_narrow_tiled_windows() {
        let mk = |id: u64, w: f64, floating: bool| WindowInfo {
            id,
            title: format!("w{id}"),
            app_id: "test".into(),
            workspace_id: Some(1),
            is_focused: true,
            is_floating: floating,
            col_index: Some(1),
            row_index: Some(1),
            tile_pos: None,
            tile_width: w,
            tile_height: 1400.0,
        };
        let prev = NiriSnapshot {
            windows: vec![mk(1, 419.0, false)],
            ..Default::default()
        };
        let next = NiriSnapshot {
            windows: vec![
                mk(1, 419.0, false), // existing narrow window: respect user resize
                mk(2, 419.0, false), // new narrow tiled window: expand
                mk(3, 882.0, false), // new already-wide window: skip
                mk(4, 400.0, true),  // new floating window: skip
            ],
            ..Default::default()
        };
        assert_eq!(portrait_new_window_ids_to_expand(&prev, &next, true, 920.0), vec![2]);
        assert!(portrait_new_window_ids_to_expand(&prev, &next, false, 1472.0).is_empty());
    }

    #[test]
    fn portrait_policy_targets_all_tiled_columns_and_skips_floating_and_stack_duplicates() {
        let mk = |id: u64, ws: Option<u64>, col: Option<usize>, focused: bool, floating: bool| WindowInfo {
            id,
            title: format!("w{id}"),
            app_id: "test".into(),
            workspace_id: ws,
            is_focused: focused,
            is_floating: floating,
            col_index: col,
            row_index: Some(1),
            tile_pos: None,
            tile_width: 681.0,
            tile_height: 860.0,
        };
        let snap = NiriSnapshot {
            windows: vec![
                mk(251, Some(1), Some(1), false, false), // unfocused column 1 (e.g. QDReader)
                mk(252, Some(1), Some(2), false, false), // stack top in column 2
                mk(253, Some(1), Some(2), true, false),  // focused stack bottom in column 2 -> preferred rep
                mk(254, Some(1), None, false, true),     // floating window -> skipped
                mk(255, Some(2), Some(1), false, false), // column 1 on workspace 2 -> included
            ],
            ..Default::default()
        };
        assert_eq!(portrait_policy_target_window_ids(&snap), vec![251, 253, 255]);
        assert_eq!(
            build_dsi_transform_json("90").as_deref(),
            Some("{\"Output\":{\"output\":\"DSI-1\",\"action\":{\"Transform\":{\"transform\":\"90\"}}}}")
        );
        assert_eq!(
            build_dsi_transform_json("_270").as_deref(),
            Some("{\"Output\":{\"output\":\"DSI-1\",\"action\":{\"Transform\":{\"transform\":\"270\"}}}}")
        );
        assert_eq!(
            build_dsi_transform_json("normal").as_deref(),
            Some("{\"Output\":{\"output\":\"DSI-1\",\"action\":{\"Transform\":{\"transform\":\"Normal\"}}}}")
        );
        assert_eq!(
            build_screen_transition_json(DSI_ROTATION_TRANSITION_DELAY_MS),
            "{\"Action\":{\"DoScreenTransition\":{\"delay_ms\":560}}}"
        );
        assert!(build_dsi_transform_json("invalid").is_none());
    }
}
