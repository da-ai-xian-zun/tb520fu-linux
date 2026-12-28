// SPDX-License-Identifier: MIT
//! Native four-page Link console. The daemon remains the sole owner of cluster state.
mod panel_headless;
mod panel_runtime;
mod panel_ui;

use std::sync::Arc;
use std::time::{Duration, Instant};
use tb520fu_link::audio::{AudioMode, MAX_TRIM_MS};
use tb520fu_link::ipc::{ClusterSnapshot, IpcReq, SetPrefsPatch};
use tb520fu_link::topology::{
    normalize_canvas_origin, snap_dragged_node, OutputGeom, ResolvedNodeRect,
};
use tb520fu_sys::config::UnifiedConfig;
use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::wayland::{UiEvent, WaylandApp};

use panel_runtime::{
    valid_target, Amount, AudioEdit, Event, Intent, Job, MemberEdit, Runtime, LATENCIES,
};
use panel_ui::View;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    #[default]
    Layout,
    Audio,
    Feel,
    Network,
}

impl Tab {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "0" | "screens" | "layout" => Self::Layout,
            "1" | "audio" => Self::Audio,
            "2" | "feel" | "files" => Self::Feel,
            "3" | "net" | "network" => Self::Network,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slider {
    Speed,
    Resistance,
    Master,
    Volume(usize),
    Trim(usize),
}

impl Slider {
    fn range(self) -> (i16, i16) {
        match self {
            Self::Speed => (10, 40),
            Self::Resistance => (0, 36),
            Self::Master => (0, 100),
            Self::Volume(_) => (0, 150),
            Self::Trim(_) => (-MAX_TRIM_MS, MAX_TRIM_MS),
        }
    }

    fn value(self, ratio: f32) -> i16 {
        let (min, max) = self.range();
        min + (ratio.clamp(0.0, 1.0) * f32::from(max - min)).round() as i16
    }

    fn intent(self, snap: &ClusterSnapshot, amount: Amount) -> Option<Intent> {
        let node = |i: usize| snap.nodes.get(i).map(|n| n.node_id.clone());
        Some(match (self, amount) {
            (Self::Speed, Amount::Set(v)) => Intent::Speed(v),
            (Self::Resistance, Amount::Set(v)) => Intent::Resistance(v),
            (Self::Master, a) => Intent::Audio(AudioEdit::Master(a)),
            (Self::Volume(i), a) => {
                Intent::Audio(AudioEdit::Member(node(i)?, MemberEdit::Volume(a)))
            }
            (Self::Trim(i), a) => Intent::Audio(AudioEdit::Member(node(i)?, MemberEdit::Trim(a))),
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    Close,
    Refresh,
    Tab(Tab),
    Canvas,
    Screen(usize),
    Zoom(usize),
    Nudge(i32, i32),
    Compact,
    Reset,
    Output,
    EdgeLock,
    Display,
    Mode(usize),
    Route,
    Source,
    Latency(usize),
    Spatial,
    Level,
    Align,
    Clap,
    Member(usize),
    Sink(usize),
    Slide(Slider),
    Step(Slider, i16),
    Glow,
    Gestures,
    Tray,
    Shelf,
    Mirror,
    Inbox,
    Wifi,
    Target,
    Clear,
    Copy,
    Deploy,
}

#[derive(Clone, Copy, Default)]
struct Transform {
    x: f32,
    y: f32,
    scale: f32,
}

struct Drag {
    index: usize,
    origin: (i32, i32),
    transform: Transform,
    moved: bool,
}

struct Panel {
    tab: Tab,
    config: Arc<UnifiedConfig>,
    snap: Arc<ClusterSnapshot>,
    online: bool,
    rects: Vec<ResolvedNodeRect>,
    selected: usize,
    zoom: usize,
    drag: Option<Drag>,
    level: bool,
    target: String,
    cursor: usize,
    focused: bool,
    preedit: Option<String>,
    shift: bool,
    busy: Vec<Job>,
    notice: Option<(&'static str, bool, Instant)>,
}

impl Panel {
    fn new(tab: Tab) -> Self {
        Self {
            tab,
            config: Arc::new(UnifiedConfig::default()),
            snap: Arc::default(),
            online: false,
            rects: vec![],
            selected: 0,
            zoom: 1,
            drag: None,
            level: true,
            target: String::new(),
            cursor: 0,
            focused: false,
            preedit: None,
            shift: false,
            busy: vec![],
            notice: None,
        }
    }

    fn accept(&mut self, snap: Arc<ClusterSnapshot>) {
        self.online = true;
        self.selected = self
            .rects
            .get(self.selected)
            .and_then(|sel| snap.nodes.iter().position(|n| n.node_id == sel.node_id))
            .unwrap_or(0);
        self.rects = snap
            .nodes
            .iter()
            .map(|n| ResolvedNodeRect {
                node_id: n.node_id.clone(),
                display_name: n.display_name.clone(),
                x: n.x,
                y: n.y,
                w: n.w,
                h: n.h,
                origin_shift_x: 0,
                origin_shift_y: 0,
                outputs: if n.outputs.is_empty() {
                    vec![OutputGeom::new("Screen-1", 0, 0, n.w, n.h, 1000)]
                } else {
                    n.outputs.clone()
                },
            })
            .collect();
        self.snap = snap;
    }

    fn notify(&mut self, text: &'static str, ok: bool) {
        self.notice = Some((text, ok, Instant::now() + Duration::from_millis(3200)));
    }

    fn begin_drag(&mut self, i: usize, transform: Transform) {
        if let Some(r) = self.rects.get(i).filter(|_| transform.scale > 0.0) {
            self.selected = i;
            self.drag = Some(Drag {
                index: i,
                origin: (r.x, r.y),
                transform,
                moved: false,
            });
        }
    }

    fn move_drag(&mut self, dx: f32, dy: f32) {
        let Some(d) = &mut self.drag else { return };
        if !d.moved && dx.abs().max(dy.abs()) < 2.0 {
            return;
        }
        d.moved = true;
        let sc = d.transform.scale;
        let x = d.origin.0.saturating_add((dx / sc).round() as i32);
        let y = d.origin.1.saturating_add((dy / sc).round() as i32);
        let r = &self.rects[d.index];
        let (x, y) = snap_dragged_node(&self.rects, &r.node_id, x, y, r.w, r.h);
        self.rects[d.index].x = x;
        self.rects[d.index].y = y;
    }

    fn cancel_drag(&mut self) {
        if let Some(d) = self.drag.take() {
            let r = &mut self.rects[d.index];
            (r.x, r.y) = d.origin;
        }
    }

    fn place(&mut self) -> Intent {
        self.rects = normalize_canvas_origin(std::mem::take(&mut self.rects));
        let placements = self
            .rects
            .iter()
            .map(|r| (r.node_id.clone(), r.x, r.y))
            .collect();
        Intent::Request(IpcReq::SetPlacements { placements })
    }

    fn focus(&mut self, on: bool) {
        self.focused = on;
        self.preedit = None;
    }

    fn insert(&mut self, text: &str) {
        let mut next = self.target.clone();
        next.insert_str(self.cursor, text);
        if valid_target(&next) {
            self.target = next;
            self.cursor += text.len();
        }
        self.preedit = None;
    }

    fn key(&mut self, code: u32, pressed: bool) -> Option<Hit> {
        if matches!(code, 42 | 54) {
            self.shift = pressed;
        }
        if !pressed {
            return None;
        }
        if code == 1 {
            if !self.focused {
                return Some(Hit::Close);
            }
            self.focus(false);
        }
        if !self.focused {
            return None;
        }
        match code {
            28 | 96 => return Some(Hit::Deploy),
            14 if self.cursor > 0 => {
                self.cursor -= 1;
                self.target.remove(self.cursor);
            }
            111 if self.cursor < self.target.len() => {
                self.target.remove(self.cursor);
            }
            105 => self.cursor = self.cursor.saturating_sub(1),
            106 => self.cursor = (self.cursor + 1).min(self.target.len()),
            102 => self.cursor = 0,
            107 => self.cursor = self.target.len(),
            _ => {
                let c = match code {
                    3 if self.shift => '@',
                    2..=11 => b"1234567890"[(code - 2) as usize] as char,
                    12 if self.shift => '_',
                    12 | 74 => '-',
                    16..=25 => b"qwertyuiop"[(code - 16) as usize] as char,
                    30..=38 => b"asdfghjkl"[(code - 30) as usize] as char,
                    39 if self.shift => ':',
                    44..=50 => b"zxcvbnm"[(code - 44) as usize] as char,
                    52 | 83 => '.',
                    _ => return None,
                };
                self.insert(
                    &if self.shift {
                        c.to_ascii_uppercase()
                    } else {
                        c
                    }
                    .to_string(),
                );
            }
        }
        None
    }

    fn activate(&mut self, hit: Hit) -> Option<Intent> {
        let s = &self.snap;
        let node = |i: usize| s.nodes.get(i).map(|n| n.node_id.clone());
        let mut patch = SetPrefsPatch::default();
        match hit {
            Hit::Close => return Some(Intent::Close),
            Hit::Refresh => return Some(Intent::Request(IpcReq::GetSnapshot)),
            Hit::Tab(tab) => {
                self.tab = tab;
                self.focus(false);
                return None;
            }
            Hit::Zoom(z) => {
                self.zoom = z;
                return None;
            }
            Hit::Screen(_) | Hit::Canvas => {
                if !s.local_node_id.is_empty()
                    && s.controlled_by.is_none()
                    && s.active_cursor_node != s.local_node_id
                {
                    return Some(Intent::Request(IpcReq::ClaimLocalCursor));
                }
                return None;
            }
            Hit::Nudge(dx, dy) => {
                let r = self.rects.get_mut(self.selected)?;
                r.x = r.x.saturating_add(dx);
                r.y = r.y.saturating_add(dy);
                return Some(self.place());
            }
            Hit::Compact => return Some(Intent::Request(IpcReq::CompactSnapTopology)),
            Hit::Reset => return Some(Intent::Request(IpcReq::ResetTopology)),
            Hit::Output => {
                let outs = &s.nodes.iter().find(|n| n.is_local)?.outputs;
                let next = outs
                    .iter()
                    .position(|o| o.name == s.output_filter)
                    .map_or(0, |i| i + 1);
                patch.output_filter =
                    Some(outs.get(next).map(|o| o.name.clone()).unwrap_or_default());
            }
            Hit::EdgeLock => patch.edge_locked = Some(!s.edge_locked),
            Hit::Display => {
                if self.busy.contains(&Job::Display) {
                    return None;
                }
                self.busy.push(Job::Display);
                return Some(Intent::Request(IpcReq::SetExtDisplay {
                    enabled: !s.ext_display.active,
                }));
            }
            Hit::Mode(0) => return Some(Intent::Audio(AudioEdit::Off)),
            Hit::Mode(1) | Hit::Route => {
                let next = match &s.audio.mode {
                    AudioMode::SinkRoute { target_node_id, .. } if hit == Hit::Route => {
                        let i = s.nodes.iter().position(|n| &n.node_id == target_node_id);
                        i.map_or(0, |i| (i + 1) % s.nodes.len())
                    }
                    AudioMode::SinkRoute { .. } => return None,
                    _ => 0,
                };
                return Some(Intent::Audio(AudioEdit::Route(node(next)?)));
            }
            Hit::Mode(_) => return Some(Intent::Audio(AudioEdit::Matrix)),
            Hit::Source => {
                let AudioMode::SpeakerMatrix { source_node_id, .. } = &s.audio.mode else {
                    return None;
                };
                let next = s
                    .nodes
                    .iter()
                    .position(|n| &n.node_id == source_node_id)
                    .map_or(0, |i| i + 1);
                return Some(Intent::Audio(AudioEdit::Source(
                    node(next).unwrap_or_else(|| "*".into()),
                )));
            }
            Hit::Latency(i) => return Some(Intent::Audio(AudioEdit::Latency(*LATENCIES.get(i)?))),
            Hit::Spatial => {
                let AudioMode::SpeakerMatrix { spatial_2d, .. } = s.audio.mode else {
                    return None;
                };
                return Some(Intent::Audio(AudioEdit::Spatial(!spatial_2d)));
            }
            Hit::Level => {
                self.level = !self.level;
                return None;
            }
            Hit::Align => {
                if self.busy.contains(&Job::Align) {
                    return None;
                }
                self.busy.push(Job::Align);
                return Some(Intent::Request(IpcReq::AutoAlignAudio {
                    level_volume: self.level,
                }));
            }
            Hit::Clap => return Some(Intent::Request(IpcReq::PlayAudioTestClap)),
            Hit::Member(i) => {
                return Some(Intent::Audio(AudioEdit::Member(
                    node(i)?,
                    MemberEdit::Toggle,
                )))
            }
            Hit::Sink(i) => {
                return Some(Intent::Audio(AudioEdit::Member(node(i)?, MemberEdit::Sink)))
            }
            Hit::Step(slider, delta) => return slider.intent(s, Amount::Step(delta)),
            Hit::Slide(_) => return None,
            Hit::Glow => patch.edge_glow = Some(!s.edge_glow),
            Hit::Gestures => patch.niri_gesture_bridge = Some(!s.niri_gesture_bridge),
            Hit::Tray => patch.show_tray_icon = Some(!s.show_tray_icon),
            Hit::Shelf => patch.drop_shelf_enabled = Some(!s.drop_shelf_enabled),
            Hit::Mirror => patch.waydroid_mirror = Some(!s.waydroid_mirror),
            Hit::Inbox => return Some(Intent::Request(IpcReq::OpenInboxFolder)),
            Hit::Wifi => patch.wifi_override = Some(!s.wifi_override),
            Hit::Target | Hit::Clear => {
                if hit == Hit::Clear {
                    self.target.clear();
                    self.cursor = 0;
                }
                self.focus(true);
                return None;
            }
            Hit::Copy => {
                if self.busy.contains(&Job::Copy) {
                    return None;
                }
                self.busy.push(Job::Copy);
                return Some(Intent::Copy(self.target.clone()));
            }
            Hit::Deploy => {
                if self.busy.contains(&Job::Deploy) {
                    return None;
                }
                if !valid_target(&self.target) {
                    self.notify("地址无效", false);
                    return None;
                }
                self.busy.push(Job::Deploy);
                self.focus(false);
                return Some(Intent::Request(IpcReq::DeployPeerSsh {
                    target: self.target.clone(),
                }));
            }
        }
        Some(Intent::Request(IpcReq::SetPrefs { patch }))
    }
}

fn run(tab: Tab) -> Result<(), String> {
    let mut wl = WaylandApp::connect()?;
    tb520fu_ui::vk_renderer::VkRenderer::global().ok_or("Vulkan unavailable")?;
    let id = wl.create_window("tb520fu-link-panel", "并肩控制台")?;
    let runtime = Runtime::start().map_err(|e| e.to_string())?;
    let mut panel = Panel::new(tab);
    let mut view = View::default();
    let mut canvas = Canvas::new(1, 1, 1.0);
    let mut last = Instant::now();
    let mut dirty = true;
    let mut closing = false;
    let mut next_snapshot = None;
    let mut ime = false;
    loop {
        for event in runtime.events.try_iter() {
            match event {
                Event::Closed => return Ok(()),
                Event::Theme(cfg) => panel.config = cfg,
                Event::Offline => {
                    next_snapshot = Some((Arc::default(), false));
                }
                Event::Result(job, text, success) => {
                    if let Some(job) = job {
                        panel.busy.retain(|j| *j != job);
                    }
                    panel.notify(text, success);
                }
                Event::Snapshot(s) => next_snapshot = Some((s, true)),
            }
            dirty = true;
        }
        for event in wl.poll_events()? {
            if closing
                || matches!(
                    event,
                    UiEvent::Frame { .. } | UiEvent::PointerActivity { .. }
                )
            {
                continue;
            }
            dirty = true;
            if let Some(intent) = view.input(&mut panel, event) {
                if matches!(intent, Intent::Close) {
                    closing = true;
                    wl.destroy_surface(id);
                }
                if matches!(intent, Intent::Request(IpcReq::SetPlacements { .. })) {
                    // Discard a read from before release. The write will reconcile the layout.
                    next_snapshot = None;
                }
                runtime.submit(intent)?;
            }
        }
        let now = Instant::now();
        if panel.notice.is_some_and(|(_, _, until)| until <= now) {
            panel.notice = None;
            dirty = true;
        }
        let mut timeout = panel
            .notice
            .map_or(-1, |(_, _, until)| (until - now).as_millis() as i32 + 1);
        if !closing && dirty && wl.frame_ready(id) {
            if let Some((w, h, scale)) = wl.surface_geometry(id) {
                // Each gesture and all its hit indices belong to a single rendered snapshot.
                if !view.interacting() {
                    if let Some((snapshot, online)) = next_snapshot.take() {
                        panel.accept(snapshot);
                        panel.online = online;
                    }
                }
                view.step((now - last).as_secs_f32().min(0.05));
                last = now;
                canvas.resize(
                    (w as f32 * scale).round() as u32,
                    (h as f32 * scale).round() as u32,
                    scale,
                );
                canvas.set_screen_context(0.0, 0.0, w as f32, h as f32);
                view.draw(&panel, &mut canvas);
                if panel.focused != ime {
                    ime = panel.focused;
                    if ime {
                        wl.text_input_enable(None, false)
                    } else {
                        wl.text_input_disable()
                    }
                }
                if let Some(r) = view.caret.filter(|_| ime) {
                    wl.text_input_set_cursor_rect(r.x as i32, r.y as i32, 1, r.h as i32);
                }
                if wl.present(id, &canvas, false) {
                    dirty = view.animating();
                } else {
                    timeout = 250;
                }
            }
        }
        if !wl.has_queued_events() {
            runtime.wait(wl.raw_fd(), timeout)?;
        }
    }
}

fn main() -> std::process::ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [] => run(Tab::Layout),
        [flag, tab] if flag == "--tab" => run(Tab::parse(tab).unwrap_or_default()),
        [flag, path] if flag == "--render-png" => panel_headless::render(path, "link-panel-layout"),
        [flag, path, scene, name] if flag == "--render-png" && scene == "--scene" => {
            panel_headless::render(path, name)
        }
        _ => Err("tb520fu-link-panel [--tab TAB] [--render-png PATH [--scene NAME]]".into()),
    };
    if let Err(e) = result {
        eprintln!("tb520fu-link-panel: {e}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
