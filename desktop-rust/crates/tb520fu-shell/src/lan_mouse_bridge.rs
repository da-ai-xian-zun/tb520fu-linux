// SPDX-License-Identifier: MIT
//! Bridge helpers so `Layer::Overlay` shell surfaces (`tb520fu-curtain`, `tb520fu-osk`)
//! and `ext-session-lock-v1` lockscreens never trap a shared `lan-mouse` cursor on the tablet.
//!
//! 1. Overlay surfaces leave a 2px passthrough margin along screen edges so `lan-mouse`'s
//!    1px `Layer::Overlay` barrier ("LAN Mouse Sharing") still receives `wl_pointer::enter`.
//! 2. During `ext-session-lock-v1`, Wayland compositors mask all layer-shell surfaces by spec.
//!    The lockscreen therefore monitors pointer motion against configured `lan-mouse` edges
//!    and sends `SIGUSR1` to the current user's `lan-mouse` daemon to emit `ProtoEvent::Leave`.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use tb520fu_ui::canvas::RectF;

/// Logical-pixel passthrough margin left on screen edges for `lan-mouse`'s 1px overlay barrier.
pub const OVERLAY_EDGE_PASSTHROUGH_PX: f32 = 2.0;

const EDGE_TRIGGER_PX: f32 = 1.5;
const EDGE_ARM_INSET_PX: f32 = 6.0;
const RELEASE_COOLDOWN: Duration = Duration::from_millis(500);

/// Compute the `input_region` rectangle for a full-screen `Layer::Overlay` surface (e.g. curtain),
/// leaving `OVERLAY_EDGE_PASSTHROUGH_PX` click-through along all 4 screen edges.
pub fn full_screen_overlay_input_rect(lw: u32, lh: u32) -> Option<RectF> {
    let w = lw as f32;
    let h = lh as f32;
    let inset = OVERLAY_EDGE_PASSTHROUGH_PX;
    if w > inset * 2.0 + 1.0 && h > inset * 2.0 + 1.0 {
        Some(RectF::new(inset, inset, w - inset * 2.0, h - inset * 2.0))
    } else {
        None
    }
}

/// Trim any `input_region` rectangles that touch the outer left/right/bottom screen edges of a
/// bottom-anchored `Layer::Overlay` surface (e.g. docked/split `tb520fu-osk`) so a 1px
/// `lan-mouse` barrier on any side remains reachable.
pub fn overlay_edge_passthrough_rects(
    rects: &[RectF],
    surf_w: u32,
    surf_h: u32,
    trim_top: bool,
    inset: f32,
) -> Vec<RectF> {
    let sw = surf_w as f32;
    let sh = surf_h as f32;
    if inset <= 0.0 || sw <= inset * 2.0 + 1.0 || sh <= inset * 2.0 + 1.0 {
        return rects.to_vec();
    }
    let min_x = inset;
    let max_x = sw - inset;
    let min_y = if trim_top { inset } else { 0.0 };
    let max_y = sh - inset;
    let mut out = Vec::with_capacity(rects.len());
    for r in rects {
        let x0 = r.x.max(min_x);
        let y0 = r.y.max(min_y);
        let x1 = (r.x + r.w).min(max_x);
        let y1 = (r.y + r.h).min(max_y);
        if x1 > x0 + 0.5 && y1 > y0 + 0.5 {
            out.push(RectF::new(x0, y0, x1 - x0, y1 - y0));
        }
    }
    out
}

/// Configured `lan-mouse` return edges parsed from `~/.config/lan-mouse/config.toml`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LanMouseEdges {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

impl LanMouseEdges {
    pub fn is_empty(&self) -> bool {
        !(self.left || self.right || self.top || self.bottom)
    }
}

/// Parse `position = "left" | "right" | "top" | "bottom"` entries from `lan-mouse`'s `config.toml`.
pub fn parse_lan_mouse_edges(toml_txt: &str) -> LanMouseEdges {
    let mut edges = LanMouseEdges::default();
    for raw in toml_txt.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        let Some(rest) = line.strip_prefix("position") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(val) = rest.strip_prefix('=') else {
            continue;
        };
        let val = val.trim().trim_matches('"').trim_matches('\'').trim();
        match val.to_ascii_lowercase().as_str() {
            "left" => edges.left = true,
            "right" => edges.right = true,
            "top" => edges.top = true,
            "bottom" => edges.bottom = true,
            _ => {}
        }
    }
    edges
}

/// Load configured `lan-mouse` edges from `$XDG_CONFIG_HOME/lan-mouse/config.toml` or `~/.config/lan-mouse/config.toml`.
pub fn load_lan_mouse_edges() -> LanMouseEdges {
    let path = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })
        .map(|base| base.join("lan-mouse/config.toml"));

    let Some(path) = path else {
        return LanMouseEdges::default();
    };
    if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
        return LanMouseEdges::default();
    }
    match fs::read_to_string(&path) {
        Ok(txt) => parse_lan_mouse_edges(&txt),
        Err(_) => LanMouseEdges::default(),
    }
}

/// Edge-hit detector used while `ext-session-lock-v1` hides `lan-mouse`'s layer-shell barriers.
#[derive(Debug, Clone)]
pub struct LockEdgeReleaseState {
    edges: LanMouseEdges,
    prev_pos: Option<(f32, f32)>,
    armed: bool,
    last_release: Option<Instant>,
}

impl LockEdgeReleaseState {
    pub fn new(edges: LanMouseEdges) -> Self {
        Self {
            edges,
            prev_pos: None,
            armed: false,
            last_release: None,
        }
    }

    pub fn from_config() -> Self {
        Self::new(load_lan_mouse_edges())
    }

    pub fn reload_from_config(&mut self) {
        self.edges = load_lan_mouse_edges();
        self.prev_pos = None;
        self.armed = false;
    }

    pub fn mark_released(&mut self, now: Instant) {
        self.armed = false;
        self.last_release = Some(now);
    }

    /// Feed a pointer position in logical surface coordinates. Returns `true` when the cursor
    /// hits a configured `lan-mouse` edge and should release incoming remote control.
    pub fn on_pointer_motion(
        &mut self,
        x: f32,
        y: f32,
        surf_w: f32,
        surf_h: f32,
        now: Instant,
    ) -> bool {
        if self.edges.is_empty()
            || !x.is_finite()
            || !y.is_finite()
            || !surf_w.is_finite()
            || !surf_h.is_finite()
            || surf_w <= EDGE_ARM_INSET_PX * 2.0
            || surf_h <= EDGE_ARM_INSET_PX * 2.0
        {
            return false;
        }

        let prev = self.prev_pos;
        self.prev_pos = Some((x, y));

        let away_from_configured_edges = (!self.edges.left || x > EDGE_ARM_INSET_PX)
            && (!self.edges.right || x < surf_w - EDGE_ARM_INSET_PX)
            && (!self.edges.top || y > EDGE_ARM_INSET_PX)
            && (!self.edges.bottom || y < surf_h - EDGE_ARM_INSET_PX);
        if away_from_configured_edges {
            self.armed = true;
            return false;
        }

        let hit_left = self.edges.left && x <= EDGE_TRIGGER_PX;
        let hit_right = self.edges.right && x >= surf_w - EDGE_TRIGGER_PX - 0.5;
        let hit_top = self.edges.top && y <= EDGE_TRIGGER_PX;
        let hit_bottom = self.edges.bottom && y >= surf_h - EDGE_TRIGGER_PX - 0.5;
        if !(hit_left || hit_right || hit_top || hit_bottom) {
            return false;
        }

        let moving_toward_edge = prev.is_some_and(|(px, py)| {
            (hit_left && x < px)
                || (hit_right && x > px)
                || (hit_top && y < py)
                || (hit_bottom && y > py)
        });

        if !(self.armed || moving_toward_edge) {
            return false;
        }

        if self
            .last_release
            .is_some_and(|t| now.saturating_duration_since(t) < RELEASE_COOLDOWN)
        {
            return false;
        }

        self.armed = false;
        self.last_release = Some(now);
        true
    }
}

/// Send `SIGUSR1` to any `lan-mouse` daemon running under the current effective UID,
/// asking it to emit `ProtoEvent::Leave` to active incoming peers.
pub fn signal_lan_mouse_release() -> usize {
    use std::os::unix::fs::MetadataExt;
    let my_uid = unsafe { libc::geteuid() };
    let Ok(rd) = fs::read_dir("/proc") else {
        return 0;
    };
    let mut signaled = 0usize;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = pid_str.parse::<libc::pid_t>() else {
            continue;
        };
        if pid <= 1 {
            continue;
        }
        let proc_dir = entry.path();
        let Ok(meta) = fs::metadata(&proc_dir) else {
            continue;
        };
        if meta.uid() != my_uid {
            continue;
        }
        let Ok(comm) = fs::read_to_string(proc_dir.join("comm")) else {
            continue;
        };
        if comm.trim() == "lan-mouse" {
            let rc = unsafe { libc::kill(pid, libc::SIGUSR1) };
            if rc == 0 {
                signaled += 1;
            }
        }
    }
    signaled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_edges_handles_comments_quotes_and_multiple_clients() {
        let cfg = r#"
port = 4242

[[clients]]
ips = ["10.52.0.2"]
position = "left" # laptop on left
position_offset = 10

[[clients]]
position = 'Bottom'
# position = "right"
"#;
        let edges = parse_lan_mouse_edges(cfg);
        assert_eq!(
            edges,
            LanMouseEdges {
                left: true,
                right: false,
                top: false,
                bottom: true,
            }
        );
    }

    #[test]
    fn full_screen_curtain_leaves_2px_border_for_lan_mouse() {
        let r = full_screen_overlay_input_rect(1472, 920).unwrap();
        assert_eq!(r.x, 2.0);
        assert_eq!(r.y, 2.0);
        assert_eq!(r.w, 1468.0);
        assert_eq!(r.h, 916.0);
        assert!(full_screen_overlay_input_rect(4, 4).is_none());
    }

    #[test]
    fn osk_overlay_trim_preserves_top_and_opens_left_right_bottom() {
        let rects = vec![RectF::new(0.0, 0.0, 1472.0, 320.0)];
        let trimmed = overlay_edge_passthrough_rects(&rects, 1472, 320, false, 2.0);
        assert_eq!(trimmed.len(), 1);
        assert_eq!(trimmed[0].x, 2.0);
        assert_eq!(trimmed[0].y, 0.0);
        assert_eq!(trimmed[0].w, 1468.0);
        assert_eq!(trimmed[0].h, 318.0);
    }

    #[test]
    fn lock_edge_release_triggers_from_interior_and_respects_cooldown() {
        let mut st = LockEdgeReleaseState::new(LanMouseEdges {
            left: true,
            ..Default::default()
        });
        let t0 = Instant::now();
        // Entering at x=0 and moving right should NOT bounce back immediately
        assert!(!st.on_pointer_motion(0.0, 400.0, 1472.0, 920.0, t0));
        assert!(!st.on_pointer_motion(1.0, 400.0, 1472.0, 920.0, t0 + Duration::from_millis(10)));
        // Entering interior arms the detector
        assert!(!st.on_pointer_motion(80.0, 400.0, 1472.0, 920.0, t0 + Duration::from_millis(20)));
        // Hitting left edge triggers release
        assert!(st.on_pointer_motion(0.0, 400.0, 1472.0, 920.0, t0 + Duration::from_millis(30)));
        // Immediate repeat within cooldown is suppressed
        assert!(!st.on_pointer_motion(40.0, 400.0, 1472.0, 920.0, t0 + Duration::from_millis(100)));
        assert!(!st.on_pointer_motion(0.0, 400.0, 1472.0, 920.0, t0 + Duration::from_millis(200)));
        // After cooldown + re-arming, triggers again
        assert!(!st.on_pointer_motion(40.0, 400.0, 1472.0, 920.0, t0 + Duration::from_millis(600)));
        assert!(st.on_pointer_motion(0.5, 400.0, 1472.0, 920.0, t0 + Duration::from_millis(650)));
    }

    #[test]
    fn lock_edge_release_triggers_on_small_reverse_push_and_ignores_unconfigured_edges() {
        let mut st = LockEdgeReleaseState::new(LanMouseEdges {
            right: true,
            ..Default::default()
        });
        let t0 = Instant::now();
        // Left edge is not configured -> never triggers
        assert!(!st.on_pointer_motion(100.0, 400.0, 1472.0, 920.0, t0));
        assert!(!st.on_pointer_motion(0.0, 400.0, 1472.0, 920.0, t0 + Duration::from_millis(20)));
        // Right edge IS configured -> triggers
        assert!(st.on_pointer_motion(1471.0, 400.0, 1472.0, 920.0, t0 + Duration::from_millis(40)));
    }
}
