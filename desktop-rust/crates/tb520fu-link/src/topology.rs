// SPDX-License-Identifier: MIT
//! 2D Multi-Screen Geometry, Magnetic Drag-and-Snap Arrangement Solver,
//! CRDT Multi-Node Profile Store, Portrait Rotation Anchor Preservation,
//! Missing-Node Gap Auto-Collapse, and 1:1 Cursor Warp Mapping.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Tolerance in logical desktop pixels for two adjacent screen edges to count as touching.
pub const EDGE_TOUCH_TOLERANCE_PX: i32 = 6;
/// Minimum shared overlap length in logical desktop pixels to form an active crossing portal.
pub const MIN_SHARED_SEGMENT_PX: i32 = 24;
/// Magnetic edge snap threshold (logical desktop pixels) while dragging in the 2D canvas.
pub const SNAP_EDGE_THRESHOLD_PX: i32 = 44;
/// Magnetic corner/center alignment threshold along the tangent axis.
pub const SNAP_ALIGN_THRESHOLD_PX: i32 = 28;
/// Safe inset inside the destination screen upon cursor arrival so entry never immediately bounces.
pub const WARP_ARRIVAL_INSET_PX: i32 = 8;

/// Panic-free `i32::clamp` that tolerates degenerate bounds (`lo > hi`) produced by
/// tiny/foreign screen geometries (e.g. a peer output of height 1).
#[inline]
fn safe_clamp(v: i32, lo: i32, hi: i32) -> i32 {
    if lo <= hi {
        v.clamp(lo, hi)
    } else {
        v.clamp(hi, lo)
    }
}

/// Absolute difference of two `i32` computed in `i64` so `i32::MIN - i32::MAX` never overflows.
#[inline]
fn abs_diff_i32(a: i32, b: i32) -> i64 {
    (a as i64 - b as i64).abs()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeSide {
    Left,
    Right,
    Top,
    Bottom,
}

impl EdgeSide {
    pub fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }

    pub fn is_vertical_edge(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "top" => Some(Self::Top),
            "bottom" => Some(Self::Bottom),
            _ => None,
        }
    }
}

/// Logical geometry of a single Wayland output on a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputGeom {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// Scale factor × 1000 (e.g. 1.2 -> 1200, 2.0 -> 2000).
    #[serde(default = "default_scale_milli")]
    pub scale_milli: u32,
}

fn default_scale_milli() -> u32 {
    1000
}

impl OutputGeom {
    pub fn new(name: impl Into<String>, x: i32, y: i32, w: i32, h: i32, scale_milli: u32) -> Self {
        Self {
            name: name.into(),
            x,
            y,
            w: w.max(1),
            h: h.max(1),
            scale_milli: scale_milli.max(250),
        }
    }

    pub fn is_portrait(&self) -> bool {
        self.h > self.w
    }
}

/// Screen metadata advertised by an online cluster node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeScreenInfo {
    pub node_id: String,
    pub display_name: String,
    pub outputs: Vec<OutputGeom>,
}

impl NodeScreenInfo {
    /// Compute normalized outputs shifted so the node's top-left bounding origin is `(0, 0)`,
    /// returning `(bbox_w, bbox_h, normalized_outputs)`.
    pub fn normalized_bounds(&self) -> (i32, i32, Vec<OutputGeom>) {
        if self.outputs.is_empty() {
            let fallback = OutputGeom::new("Virtual-1", 0, 0, 1600, 1000, 1000);
            return (1600, 1000, vec![fallback]);
        }
        let min_x = self.outputs.iter().map(|o| o.x).min().unwrap_or(0);
        let min_y = self.outputs.iter().map(|o| o.y).min().unwrap_or(0);
        let max_x = self
            .outputs
            .iter()
            .map(|o| o.x.saturating_add(o.w.max(1)))
            .max()
            .unwrap_or(min_x.saturating_add(1600));
        let max_y = self
            .outputs
            .iter()
            .map(|o| o.y.saturating_add(o.h.max(1)))
            .max()
            .unwrap_or(min_y.saturating_add(1000));
        let outs = self
            .outputs
            .iter()
            .map(|o| OutputGeom {
                name: o.name.clone(),
                x: o.x.saturating_sub(min_x),
                y: o.y.saturating_sub(min_y),
                w: o.w.max(1),
                h: o.h.max(1),
                scale_milli: o.scale_milli,
            })
            .collect();
        (
            max_x.saturating_sub(min_x).max(1),
            max_y.saturating_sub(min_y).max(1),
            outs,
        )
    }
}

/// Saved placement of one node's desktop bounding box in the global 2D arrangement canvas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodePlacement {
    pub node_id: String,
    pub x: i32,
    pub y: i32,
    /// Last known bounding dimensions when saved, used to preserve the flush touching edge
    /// when a tablet auto-rotates between landscape (`1472×920`) and portrait (`920×1472`).
    #[serde(default)]
    pub last_w: i32,
    #[serde(default)]
    pub last_h: i32,
}

/// Lamport CRDT version stamp for leaderless P2P topology synchronization.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub struct TopologyVersion {
    pub epoch: u64,
    pub author: String,
}

/// Saved arrangement profile for a specific set of online nodes.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ArrangementProfile {
    pub version: TopologyVersion,
    pub placements: Vec<NodePlacement>,
}

/// Leaderless CRDT store of 2D multi-screen arrangements across arbitrary node subsets.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TopologyStore {
    pub profiles: BTreeMap<String, ArrangementProfile>,
}

/// Concrete resolved 2D rectangle of an online node in global canvas coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedNodeRect {
    pub node_id: String,
    pub display_name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub origin_shift_x: i32,
    pub origin_shift_y: i32,
    pub outputs: Vec<OutputGeom>,
}

impl ResolvedNodeRect {
    pub fn right(&self) -> i32 {
        self.x.saturating_add(self.w)
    }

    pub fn bottom(&self) -> i32 {
        self.y.saturating_add(self.h)
    }

    pub fn center_x(&self) -> i32 {
        self.x.saturating_add(self.w / 2)
    }

    pub fn center_y(&self) -> i32 {
        self.y.saturating_add(self.h / 2)
    }
}

/// An active crossing segment along one edge of a local Wayland output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedEdgeSegment {
    pub local_node_id: String,
    pub local_output: String,
    pub side: EdgeSide,
    /// Start offset along the local output's edge (`y` for Left/Right, `x` for Top/Bottom).
    pub local_start: i32,
    /// End offset along the local output's edge (`local_end > local_start`).
    pub local_end: i32,
    pub peer_node_id: String,
    pub peer_output: String,
    pub peer_side: EdgeSide,
    /// Start offset along the peer output's receiving edge.
    pub peer_start: i32,
    /// End offset along the peer output's receiving edge.
    pub peer_end: i32,
    /// Peer output origin `(x, y)` and `(w, h)` inside the peer's local compositor desktop space.
    pub peer_out_x: i32,
    pub peer_out_y: i32,
    pub peer_out_w: i32,
    pub peer_out_h: i32,
}

impl SharedEdgeSegment {
    pub fn len_px(&self) -> i32 {
        self.local_end.saturating_sub(self.local_start).max(0)
    }

    pub fn contains_offset(&self, offset_px: i32) -> bool {
        offset_px >= self.local_start && offset_px <= self.local_end
    }

    /// Map a local output-relative crossing offset (`y` for Left/Right, `x` for Top/Bottom)
    /// to exact `(peer_compositor_x, peer_compositor_y)` coordinates on the target peer.
    pub fn map_to_peer_desktop(&self, local_offset_px: i32) -> (i32, i32) {
        // All arithmetic in `i64` + saturating fallbacks: hostile/degenerate segments
        // (e.g. `peer_out_h == 1` or `i32::MIN` offsets) must never panic.
        let span = (self.local_end as i64 - self.local_start as i64).max(1);
        let clamped = safe_clamp(local_offset_px, self.local_start, self.local_end);
        let peer_span = (self.peer_end as i64 - self.peer_start as i64).max(1);
        // Because both segments derive from the exact same global 2D overlap interval,
        // `peer_span == span` and mapping is strictly 1:1 in global canvas space!
        let delta = (clamped as i64 - self.local_start as i64)
            .saturating_mul(peer_span)
            / span;
        let peer_along = (self.peer_start as i64)
            .saturating_add(delta)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32;

        match self.peer_side {
            EdgeSide::Left => {
                let inset = WARP_ARRIVAL_INSET_PX.min((self.peer_out_w / 2).max(1));
                let x = self.peer_out_x.saturating_add(inset);
                let y = safe_clamp(
                    self.peer_out_y.saturating_add(peer_along),
                    self.peer_out_y.saturating_add(1),
                    self.peer_out_y
                        .saturating_add(self.peer_out_h)
                        .saturating_sub(2),
                );
                (x, y)
            }
            EdgeSide::Right => {
                let inset = WARP_ARRIVAL_INSET_PX.min((self.peer_out_w / 2).max(1));
                let x = self
                    .peer_out_x
                    .saturating_add(self.peer_out_w)
                    .saturating_sub(1)
                    .saturating_sub(inset);
                let y = safe_clamp(
                    self.peer_out_y.saturating_add(peer_along),
                    self.peer_out_y.saturating_add(1),
                    self.peer_out_y
                        .saturating_add(self.peer_out_h)
                        .saturating_sub(2),
                );
                (x, y)
            }
            EdgeSide::Top => {
                let inset = WARP_ARRIVAL_INSET_PX.min((self.peer_out_h / 2).max(1));
                let x = safe_clamp(
                    self.peer_out_x.saturating_add(peer_along),
                    self.peer_out_x.saturating_add(1),
                    self.peer_out_x
                        .saturating_add(self.peer_out_w)
                        .saturating_sub(2),
                );
                let y = self.peer_out_y.saturating_add(inset);
                (x, y)
            }
            EdgeSide::Bottom => {
                let inset = WARP_ARRIVAL_INSET_PX.min((self.peer_out_h / 2).max(1));
                let x = safe_clamp(
                    self.peer_out_x.saturating_add(peer_along),
                    self.peer_out_x.saturating_add(1),
                    self.peer_out_x
                        .saturating_add(self.peer_out_w)
                        .saturating_sub(2),
                );
                let y = self
                    .peer_out_y
                    .saturating_add(self.peer_out_h)
                    .saturating_sub(1)
                    .saturating_sub(inset);
                (x, y)
            }
        }
    }
}

pub fn profile_key(node_ids: &[String]) -> String {
    let mut set: BTreeSet<&str> = BTreeSet::new();
    for id in node_ids {
        if !id.is_empty() {
            set.insert(id.as_str());
        }
    }
    set.into_iter().collect::<Vec<_>>().join("|")
}

impl TopologyStore {
    /// Merge an incoming peer's `TopologyStore` using deterministic Lamport CRDT dominance.
    /// Returns `true` if any profile in `self` was updated.
    pub fn merge_from(&mut self, remote: &TopologyStore) -> bool {
        let mut changed = false;
        for (k, r_prof) in &remote.profiles {
            let should_take = match self.profiles.get(k) {
                None => true,
                Some(l_prof) => r_prof.version > l_prof.version,
            };
            if should_take {
                self.profiles.insert(k.clone(), r_prof.clone());
                changed = true;
            }
        }
        changed
    }

    /// Commit user-edited placements for the currently active nodes, advancing the Lamport epoch.
    pub fn commit_placements(
        &mut self,
        author_node_id: &str,
        rects: &[ResolvedNodeRect],
    ) -> TopologyVersion {
        let ids: Vec<String> = rects.iter().map(|r| r.node_id.clone()).collect();
        let key = profile_key(&ids);
        let max_epoch = self
            .profiles
            .values()
            .map(|p| p.version.epoch)
            .max()
            .unwrap_or(0);
        let ver = TopologyVersion {
            epoch: max_epoch.saturating_add(1),
            author: author_node_id.to_string(),
        };
        let placements = rects
            .iter()
            .map(|r| NodePlacement {
                node_id: r.node_id.clone(),
                x: r.x,
                y: r.y,
                last_w: r.w,
                last_h: r.h,
            })
            .collect();
        self.profiles.insert(
            key,
            ArrangementProfile {
                version: ver.clone(),
                placements,
            },
        );
        ver
    }

    /// Resolve concrete non-overlapping, edge-connected 2D rectangles for the given online nodes.
    pub fn resolve_for_online_nodes(&self, online: &[NodeScreenInfo]) -> Vec<ResolvedNodeRect> {
        if online.is_empty() {
            return Vec::new();
        }
        let mut sorted_nodes = online.to_vec();
        sorted_nodes.sort_by(|a, b| a.node_id.cmp(&b.node_id));

        let ids: Vec<String> = sorted_nodes.iter().map(|n| n.node_id.clone()).collect();
        let key = profile_key(&ids);

        // 1. Exact profile match for this online device set:
        if let Some(prof) = self.profiles.get(&key) {
            let rects = build_rects_from_placements(&sorted_nodes, &prof.placements);
            return preserve_anchors_on_resize(&rects, &prof.placements);
        }

        // 2. Subset of a previously saved larger cluster (e.g. Laptop offline, Desktop <-> Tablet direct!):
        let online_set: BTreeSet<&str> = ids.iter().map(|s| s.as_str()).collect();
        let best_superset = self
            .profiles
            .iter()
            .filter(|(k, _)| {
                let parts: BTreeSet<&str> = k.split('|').collect();
                online_set.is_subset(&parts)
            })
            .max_by(|(_, a), (_, b)| a.version.cmp(&b.version));

        if let Some((_, sup)) = best_superset {
            let raw = build_rects_from_placements(&sorted_nodes, &sup.placements);
            let resized = preserve_anchors_on_resize(&raw, &sup.placements);
            return collapse_disconnected_components(resized);
        }

        // 3. Superset of a previously saved smaller cluster (e.g. a 4th device plugged into a spare port!):
        let best_subset = self
            .profiles
            .iter()
            .filter(|(k, _)| {
                let parts: BTreeSet<&str> = k.split('|').collect();
                !parts.is_empty() && parts.is_subset(&online_set)
            })
            .max_by(|(ka, a), (kb, b)| {
                ka.split('|')
                    .count()
                    .cmp(&kb.split('|').count())
                    .then_with(|| a.version.cmp(&b.version))
            });

        if let Some((_, sub)) = best_subset {
            let known_ids: BTreeSet<&str> =
                sub.placements.iter().map(|p| p.node_id.as_str()).collect();
            let known_nodes: Vec<NodeScreenInfo> = sorted_nodes
                .iter()
                .filter(|n| known_ids.contains(n.node_id.as_str()))
                .cloned()
                .collect();
            let mut rects = preserve_anchors_on_resize(
                &build_rects_from_placements(&known_nodes, &sub.placements),
                &sub.placements,
            );
            for newcomer in sorted_nodes
                .iter()
                .filter(|n| !known_ids.contains(n.node_id.as_str()))
            {
                append_node_flush_right(&mut rects, newcomer);
            }
            return normalize_canvas_origin(rects);
        }

        // 4. Default initial horizontal row layout (ordered cleanly: desktop -> laptop -> tablet -> others):
        let mut ordered = sorted_nodes;
        ordered.sort_by_key(|n| default_role_rank(&n.display_name, &n.node_id));
        let mut rects = Vec::with_capacity(ordered.len());
        for node in &ordered {
            append_node_flush_right(&mut rects, node);
        }
        normalize_canvas_origin(rects)
    }
}

fn default_role_rank(name: &str, id: &str) -> (u8, String) {
    let lower = format!("{name} {id}").to_ascii_lowercase();
    let rank = if lower.contains("desktop") || lower.contains("workstation") || lower.contains("b1") || lower.contains("pc") {
        0
    } else if lower.contains("laptop") || lower.contains("notebook") || lower.contains("thinkpad") || lower.contains("acer") {
        1
    } else if lower.contains("tb520fu") || lower.contains("tablet") || lower.contains("yoga") {
        2
    } else {
        3
    };
    (rank, lower)
}

fn make_node_rect(node: &NodeScreenInfo, x: i32, y: i32) -> ResolvedNodeRect {
    let min_x = node.outputs.iter().map(|o| o.x).min().unwrap_or(0);
    let min_y = node.outputs.iter().map(|o| o.y).min().unwrap_or(0);
    let (w, h, outs) = node.normalized_bounds();
    ResolvedNodeRect {
        node_id: node.node_id.clone(),
        display_name: node.display_name.clone(),
        x,
        y,
        w,
        h,
        origin_shift_x: min_x,
        origin_shift_y: min_y,
        outputs: outs,
    }
}

fn append_node_flush_right(rects: &mut Vec<ResolvedNodeRect>, node: &NodeScreenInfo) {
    let (w, h, _) = node.normalized_bounds();
    if rects.is_empty() {
        rects.push(make_node_rect(node, 0, 0));
        return;
    }
    let anchor = rects
        .iter()
        .max_by_key(|r| r.right())
        .cloned()
        .unwrap();
    let x = anchor.right();
    let y = anchor.center_y().saturating_sub(h / 2);
    let mut candidate = make_node_rect(node, x, y);
    let (sx, sy) = snap_dragged_node(rects, "", candidate.x, candidate.y, w, h);
    candidate.x = sx;
    candidate.y = sy;
    rects.push(candidate);
}

fn build_rects_from_placements(
    nodes: &[NodeScreenInfo],
    placements: &[NodePlacement],
) -> Vec<ResolvedNodeRect> {
    let mut rects = Vec::with_capacity(nodes.len());
    for node in nodes {
        if let Some(p) = placements.iter().find(|p| p.node_id == node.node_id) {
            rects.push(make_node_rect(node, p.x, p.y));
        } else {
            append_node_flush_right(&mut rects, node);
        }
    }
    rects
}

/// When a screen rotates (e.g. TB520FU `1472×920` <-> `920×1472`), keep whichever orthogonal edges
/// were flush against adjacent screens anchored (prioritizing currently online peers over offline
/// saved nodes) so rotation in 2-screen or L-corner 3-screen layouts never breaks edge contact!
fn preserve_anchors_on_resize(
    rects: &[ResolvedNodeRect],
    saved: &[NodePlacement],
) -> Vec<ResolvedNodeRect> {
    let mut out = rects.to_vec();
    for i in 0..out.len() {
        let Some(sp) = saved.iter().find(|p| p.node_id == out[i].node_id) else {
            continue;
        };
        if sp.last_w <= 0 || sp.last_h <= 0 || (sp.last_w == out[i].w && sp.last_h == out[i].h) {
            continue;
        }
        let old_left = sp.x;
        let old_right = sp.x.saturating_add(sp.last_w);
        let old_top = sp.y;
        let old_bottom = sp.y.saturating_add(sp.last_h);
        let old_cx = sp.x.saturating_add(sp.last_w / 2);
        let old_cy = sp.y.saturating_add(sp.last_h / 2);

        // Scan online peers first, then offline saved peers, collecting independent X (Left/Right)
        // and Y (Top/Bottom) touching anchors so corner-docked nodes stay flush on BOTH axes.
        let mut anchor_x: Option<EdgeSide> = None;
        let mut anchor_y: Option<EdgeSide> = None;
        for require_online in [true, false] {
            for other in saved {
                if other.node_id == sp.node_id || other.last_w <= 0 || other.last_h <= 0 {
                    continue;
                }
                let is_online = rects.iter().any(|r| r.node_id == other.node_id);
                if is_online != require_online {
                    continue;
                }
                let o_left = other.x;
                let o_right = other.x.saturating_add(other.last_w);
                let o_top = other.y;
                let o_bottom = other.y.saturating_add(other.last_h);
                let v_overlap = old_bottom.min(o_bottom)
                    >= old_top.max(o_top).saturating_add(MIN_SHARED_SEGMENT_PX);
                let h_overlap = old_right.min(o_right)
                    >= old_left.max(o_left).saturating_add(MIN_SHARED_SEGMENT_PX);

                if anchor_x.is_none()
                    && v_overlap
                    && abs_diff_i32(old_left, o_right) <= EDGE_TOUCH_TOLERANCE_PX as i64
                {
                    anchor_x = Some(EdgeSide::Left);
                } else if anchor_x.is_none()
                    && v_overlap
                    && abs_diff_i32(old_right, o_left) <= EDGE_TOUCH_TOLERANCE_PX as i64
                {
                    anchor_x = Some(EdgeSide::Right);
                }

                if anchor_y.is_none()
                    && h_overlap
                    && abs_diff_i32(old_top, o_bottom) <= EDGE_TOUCH_TOLERANCE_PX as i64
                {
                    anchor_y = Some(EdgeSide::Top);
                } else if anchor_y.is_none()
                    && h_overlap
                    && abs_diff_i32(old_bottom, o_top) <= EDGE_TOUCH_TOLERANCE_PX as i64
                {
                    anchor_y = Some(EdgeSide::Bottom);
                }
            }
        }

        let new_w = out[i].w;
        let new_h = out[i].h;
        match (anchor_x, anchor_y) {
            (Some(ax), Some(ay)) => {
                out[i].x = match ax {
                    EdgeSide::Left => old_left,
                    _ => old_right.saturating_sub(new_w),
                };
                out[i].y = match ay {
                    EdgeSide::Top => old_top,
                    _ => old_bottom.saturating_sub(new_h),
                };
            }
            (Some(EdgeSide::Left), None) => {
                out[i].x = old_left;
                out[i].y = old_cy.saturating_sub(new_h / 2);
            }
            (Some(EdgeSide::Right), None) => {
                out[i].x = old_right.saturating_sub(new_w);
                out[i].y = old_cy.saturating_sub(new_h / 2);
            }
            (None, Some(EdgeSide::Top)) => {
                out[i].x = old_cx.saturating_sub(new_w / 2);
                out[i].y = old_top;
            }
            (None, Some(EdgeSide::Bottom)) => {
                out[i].x = old_cx.saturating_sub(new_w / 2);
                out[i].y = old_bottom.saturating_sub(new_h);
            }
            _ => {}
        }
    }
    normalize_canvas_origin(out)
}

fn rects_touch(a: &ResolvedNodeRect, b: &ResolvedNodeRect) -> bool {
    let v_overlap = a
        .bottom()
        .min(b.bottom())
        .saturating_sub(a.y.max(b.y));
    let h_overlap = a
        .right()
        .min(b.right())
        .saturating_sub(a.x.max(b.x));
    let touch_lr = v_overlap >= MIN_SHARED_SEGMENT_PX
        && (abs_diff_i32(a.right(), b.x) <= EDGE_TOUCH_TOLERANCE_PX as i64
            || abs_diff_i32(b.right(), a.x) <= EDGE_TOUCH_TOLERANCE_PX as i64);
    let touch_tb = h_overlap >= MIN_SHARED_SEGMENT_PX
        && (abs_diff_i32(a.bottom(), b.y) <= EDGE_TOUCH_TOLERANCE_PX as i64
            || abs_diff_i32(b.bottom(), a.y) <= EDGE_TOUCH_TOLERANCE_PX as i64);
    touch_lr || touch_tb
}

/// When an intermediate screen goes offline (e.g. Laptop unplugged, Desktop directly connected to Tablet),
/// slide disconnected screen components together along their relative directional vector so they touch cleanly.
pub fn collapse_disconnected_components(mut rects: Vec<ResolvedNodeRect>) -> Vec<ResolvedNodeRect> {
    if rects.len() <= 1 {
        return normalize_canvas_origin(rects);
    }
    // Sort left-to-right, top-to-bottom so the primary leftmost/topmost node anchors component 0.
    rects.sort_by(|a, b| a.x.cmp(&b.x).then_with(|| a.y.cmp(&b.y)));

    let mut connected: Vec<usize> = vec![0];
    let mut remaining: Vec<usize> = (1..rects.len()).collect();

    while !remaining.is_empty() {
        // First absorb any node that already touches the connected set.
        if let Some(pos) = remaining
            .iter()
            .position(|&idx| connected.iter().any(|&c| rects_touch(&rects[c], &rects[idx])))
        {
            connected.push(remaining.remove(pos));
            continue;
        }

        // Otherwise pick the nearest remaining node to the connected set and snap it flush!
        let mut best_pair = (0usize, 0usize, i128::MAX);
        for (r_pos, &r_idx) in remaining.iter().enumerate() {
            for &c_idx in &connected {
                let dx = rects[r_idx].center_x() as i64 - rects[c_idx].center_x() as i64;
                let dy = rects[r_idx].center_y() as i64 - rects[c_idx].center_y() as i64;
                let d2 = dx as i128 * dx as i128 + dy as i128 * dy as i128;
                if d2 < best_pair.2 {
                    best_pair = (r_pos, c_idx, d2);
                }
            }
        }
        let r_idx = remaining.remove(best_pair.0);
        let anchor = rects[best_pair.1].clone();
        let target = &rects[r_idx];
        let dx = target.center_x() as i64 - anchor.center_x() as i64;
        let dy = target.center_y() as i64 - anchor.center_y() as i64;

        let (mut nx, mut ny) = if dx.abs() >= dy.abs() {
            if dx >= 0 {
                (
                    anchor.right(),
                    safe_clamp(
                        target.y,
                        anchor.y.saturating_sub(target.h).saturating_add(MIN_SHARED_SEGMENT_PX),
                        anchor.bottom().saturating_sub(MIN_SHARED_SEGMENT_PX),
                    ),
                )
            } else {
                (
                    anchor.x.saturating_sub(target.w),
                    safe_clamp(
                        target.y,
                        anchor.y.saturating_sub(target.h).saturating_add(MIN_SHARED_SEGMENT_PX),
                        anchor.bottom().saturating_sub(MIN_SHARED_SEGMENT_PX),
                    ),
                )
            }
        } else if dy >= 0 {
            (
                safe_clamp(
                    target.x,
                    anchor.x.saturating_sub(target.w).saturating_add(MIN_SHARED_SEGMENT_PX),
                    anchor.right().saturating_sub(MIN_SHARED_SEGMENT_PX),
                ),
                anchor.bottom(),
            )
        } else {
            (
                safe_clamp(
                    target.x,
                    anchor.x.saturating_sub(target.w).saturating_add(MIN_SHARED_SEGMENT_PX),
                    anchor.right().saturating_sub(MIN_SHARED_SEGMENT_PX),
                ),
                anchor.y.saturating_sub(target.h),
            )
        };

        let connected_rects: Vec<ResolvedNodeRect> =
            connected.iter().map(|&i| rects[i].clone()).collect();
        let (sx, sy) = snap_dragged_node(&connected_rects, &rects[r_idx].node_id, nx, ny, rects[r_idx].w, rects[r_idx].h);
        nx = sx;
        ny = sy;
        rects[r_idx].x = nx;
        rects[r_idx].y = ny;
        connected.push(r_idx);
    }

    normalize_canvas_origin(rects)
}

pub fn normalize_canvas_origin(mut rects: Vec<ResolvedNodeRect>) -> Vec<ResolvedNodeRect> {
    let min_x = rects.iter().map(|r| r.x).min().unwrap_or(0);
    let min_y = rects.iter().map(|r| r.y).min().unwrap_or(0);
    for r in &mut rects {
        r.x = r.x.saturating_sub(min_x);
        r.y = r.y.saturating_sub(min_y);
    }
    rects
}

/// Interactive Display-Settings magnetic drag-and-snap + overlap repulsion solver.
pub fn snap_dragged_node(
    others: &[ResolvedNodeRect],
    drag_node_id: &str,
    raw_x: i32,
    raw_y: i32,
    w: i32,
    h: i32,
) -> (i32, i32) {
    let peers: Vec<&ResolvedNodeRect> = others
        .iter()
        .filter(|r| r.node_id != drag_node_id)
        .collect();
    if peers.is_empty() {
        return (raw_x, raw_y);
    }

    let mut x = raw_x;
    let mut y = raw_y;

    // 1. Magnetic edge flush snap + tangent corner/center alignment:
    let mut best_dx: Option<i32> = None;
    let mut best_dy: Option<i32> = None;

    for p in &peers {
        let v_near = y.saturating_add(h).min(p.bottom().saturating_add(SNAP_EDGE_THRESHOLD_PX))
            .saturating_sub(y.max(p.y.saturating_sub(SNAP_EDGE_THRESHOLD_PX)))
            >= MIN_SHARED_SEGMENT_PX;
        let h_near = x.saturating_add(w).min(p.right().saturating_add(SNAP_EDGE_THRESHOLD_PX))
            .saturating_sub(x.max(p.x.saturating_sub(SNAP_EDGE_THRESHOLD_PX)))
            >= MIN_SHARED_SEGMENT_PX;

        if v_near {
            for cand_dx in [p.right().saturating_sub(x), p.x.saturating_sub(x.saturating_add(w))] {
                if cand_dx.saturating_abs() <= SNAP_EDGE_THRESHOLD_PX
                    && best_dx.is_none_or(|b| cand_dx.saturating_abs() < b.saturating_abs())
                {
                    best_dx = Some(cand_dx);
                }
            }
            // Tangent Y alignment (top-top, center-center, bottom-bottom)
            for align_dy in [p.y.saturating_sub(y), p.center_y().saturating_sub(y.saturating_add(h / 2)), p.bottom().saturating_sub(y.saturating_add(h))] {
                if align_dy.saturating_abs() <= SNAP_ALIGN_THRESHOLD_PX
                    && best_dy.is_none_or(|b| align_dy.saturating_abs() < b.saturating_abs())
                {
                    best_dy = Some(align_dy);
                }
            }
        }

        if h_near {
            for cand_dy in [p.bottom().saturating_sub(y), p.y.saturating_sub(y.saturating_add(h))] {
                if cand_dy.saturating_abs() <= SNAP_EDGE_THRESHOLD_PX
                    && best_dy.is_none_or(|b| cand_dy.saturating_abs() < b.saturating_abs())
                {
                    best_dy = Some(cand_dy);
                }
            }
            // Tangent X alignment (left-left, center-center, right-right)
            for align_dx in [p.x.saturating_sub(x), p.center_x().saturating_sub(x.saturating_add(w / 2)), p.right().saturating_sub(x.saturating_add(w))] {
                if align_dx.saturating_abs() <= SNAP_ALIGN_THRESHOLD_PX
                    && best_dx.is_none_or(|b| align_dx.saturating_abs() < b.saturating_abs())
                {
                    best_dx = Some(align_dx);
                }
            }
        }
    }

    if let Some(dx) = best_dx {
        x = x.saturating_add(dx);
    }
    if let Some(dy) = best_dy {
        y = y.saturating_add(dy);
    }

    // 2. Hard overlap repulsion so two screens never sit on top of each other:
    for _ in 0..4 {
        let mut pushed = false;
        for p in &peers {
            let ox = x.saturating_add(w).min(p.right()).saturating_sub(x.max(p.x));
            let oy = y.saturating_add(h).min(p.bottom()).saturating_sub(y.max(p.y));
            if ox > 0 && oy > 0 {
                let push_left = x.saturating_add(w).saturating_sub(p.x);
                let push_right = p.right().saturating_sub(x);
                let push_up = y.saturating_add(h).saturating_sub(p.y);
                let push_down = p.bottom().saturating_sub(y);
                let min_push = push_left.min(push_right).min(push_up).min(push_down);
                if min_push == push_right {
                    x = p.right();
                } else if min_push == push_left {
                    x = p.x.saturating_sub(w);
                } else if min_push == push_down {
                    y = p.bottom();
                } else {
                    y = p.y.saturating_sub(h);
                }
                pushed = true;
            }
        }
        if !pushed {
            break;
        }
    }

    (x, y)
}

/// Extract all active shared edge segments for `local_node_id` against all other resolved online nodes.
pub fn compute_shared_edges_for_node(
    rects: &[ResolvedNodeRect],
    local_node_id: &str,
) -> Vec<SharedEdgeSegment> {
    let Some(local_node) = rects.iter().find(|r| r.node_id == local_node_id) else {
        return Vec::new();
    };
    let mut segments = Vec::new();

    for l_out in &local_node.outputs {
        let lx0 = local_node.x.saturating_add(l_out.x);
        let ly0 = local_node.y.saturating_add(l_out.y);
        let lx1 = lx0.saturating_add(l_out.w);
        let ly1 = ly0.saturating_add(l_out.h);

        for peer in rects {
            if peer.node_id == local_node_id {
                continue;
            }
            for p_out in &peer.outputs {
                let px0 = peer.x.saturating_add(p_out.x);
                let py0 = peer.y.saturating_add(p_out.y);
                let px1 = px0.saturating_add(p_out.w);
                let py1 = py0.saturating_add(p_out.h);

                // Peer real compositor coordinates (un-shifted back to peer's Wayland global space)
                let peer_comp_x = p_out.x.saturating_add(peer.origin_shift_x);
                let peer_comp_y = p_out.y.saturating_add(peer.origin_shift_y);

                // Vertical shared boundary (Left / Right)
                let y_start = ly0.max(py0);
                let y_end = ly1.min(py1);
                if y_end.saturating_sub(y_start) >= MIN_SHARED_SEGMENT_PX {
                    // Local Right <-> Peer Left
                    if abs_diff_i32(lx1, px0) <= EDGE_TOUCH_TOLERANCE_PX as i64 {
                        segments.push(SharedEdgeSegment {
                            local_node_id: local_node_id.to_string(),
                            local_output: l_out.name.clone(),
                            side: EdgeSide::Right,
                            local_start: y_start.saturating_sub(ly0),
                            local_end: y_end.saturating_sub(ly0),
                            peer_node_id: peer.node_id.clone(),
                            peer_output: p_out.name.clone(),
                            peer_side: EdgeSide::Left,
                            peer_start: y_start.saturating_sub(py0),
                            peer_end: y_end.saturating_sub(py0),
                            peer_out_x: peer_comp_x,
                            peer_out_y: peer_comp_y,
                            peer_out_w: p_out.w,
                            peer_out_h: p_out.h,
                        });
                    }
                    // Local Left <-> Peer Right
                    if abs_diff_i32(lx0, px1) <= EDGE_TOUCH_TOLERANCE_PX as i64 {
                        segments.push(SharedEdgeSegment {
                            local_node_id: local_node_id.to_string(),
                            local_output: l_out.name.clone(),
                            side: EdgeSide::Left,
                            local_start: y_start.saturating_sub(ly0),
                            local_end: y_end.saturating_sub(ly0),
                            peer_node_id: peer.node_id.clone(),
                            peer_output: p_out.name.clone(),
                            peer_side: EdgeSide::Right,
                            peer_start: y_start.saturating_sub(py0),
                            peer_end: y_end.saturating_sub(py0),
                            peer_out_x: peer_comp_x,
                            peer_out_y: peer_comp_y,
                            peer_out_w: p_out.w,
                            peer_out_h: p_out.h,
                        });
                    }
                }

                // Horizontal shared boundary (Top / Bottom)
                let x_start = lx0.max(px0);
                let x_end = lx1.min(px1);
                if x_end.saturating_sub(x_start) >= MIN_SHARED_SEGMENT_PX {
                    // Local Bottom <-> Peer Top
                    if abs_diff_i32(ly1, py0) <= EDGE_TOUCH_TOLERANCE_PX as i64 {
                        segments.push(SharedEdgeSegment {
                            local_node_id: local_node_id.to_string(),
                            local_output: l_out.name.clone(),
                            side: EdgeSide::Bottom,
                            local_start: x_start.saturating_sub(lx0),
                            local_end: x_end.saturating_sub(lx0),
                            peer_node_id: peer.node_id.clone(),
                            peer_output: p_out.name.clone(),
                            peer_side: EdgeSide::Top,
                            peer_start: x_start.saturating_sub(px0),
                            peer_end: x_end.saturating_sub(px0),
                            peer_out_x: peer_comp_x,
                            peer_out_y: peer_comp_y,
                            peer_out_w: p_out.w,
                            peer_out_h: p_out.h,
                        });
                    }
                    // Local Top <-> Peer Bottom
                    if abs_diff_i32(ly0, py1) <= EDGE_TOUCH_TOLERANCE_PX as i64 {
                        segments.push(SharedEdgeSegment {
                            local_node_id: local_node_id.to_string(),
                            local_output: l_out.name.clone(),
                            side: EdgeSide::Top,
                            local_start: x_start.saturating_sub(lx0),
                            local_end: x_end.saturating_sub(lx0),
                            peer_node_id: peer.node_id.clone(),
                            peer_output: p_out.name.clone(),
                            peer_side: EdgeSide::Bottom,
                            peer_start: x_start.saturating_sub(px0),
                            peer_end: x_end.saturating_sub(px0),
                            peer_out_x: peer_comp_x,
                            peer_out_y: peer_comp_y,
                            peer_out_w: p_out.w,
                            peer_out_h: p_out.h,
                        });
                    }
                }
            }
        }
    }

    segments.sort_by(|a, b| {
        a.local_output
            .cmp(&b.local_output)
            .then_with(|| a.side.as_str().cmp(b.side.as_str()))
            .then_with(|| a.local_start.cmp(&b.local_start))
    });
    segments
}

/// Compute horizontal stereo panning weights `(left_gain, right_gain)` in `0.0..=1.0`
/// for each member node based on their actual 2D screen X positions in the arrangement canvas.
pub fn compute_spatial_stereo_gains(
    rects: &[ResolvedNodeRect],
    member_ids: &[String],
) -> BTreeMap<String, (f32, f32)> {
    let mut gains = BTreeMap::new();
    let active: Vec<&ResolvedNodeRect> = rects
        .iter()
        .filter(|r| member_ids.iter().any(|m| m == &r.node_id))
        .collect();
    if active.len() <= 1 {
        for m in member_ids {
            gains.insert(m.clone(), (1.0, 1.0));
        }
        return gains;
    }
    let min_cx = active.iter().map(|r| r.center_x()).min().unwrap_or(0) as f32;
    let max_cx = active.iter().map(|r| r.center_x()).max().unwrap_or(1) as f32;
    let span = (max_cx - min_cx).max(1.0);
    for r in active {
        if (max_cx - min_cx).abs() < 40.0 {
            // Vertically stacked screens -> balanced stereo
            gains.insert(r.node_id.clone(), (1.0, 1.0));
        } else {
            // pan in [-1.0 (far left) .. +1.0 (far right)]
            let pan = ((r.center_x() as f32 - min_cx) / span) * 2.0 - 1.0;
            let l = (1.0 - 0.65 * pan.max(0.0)).clamp(0.30, 1.0);
            let rg = (1.0 + 0.65 * pan.min(0.0)).clamp(0.30, 1.0);
            gains.insert(r.node_id.clone(), (l, rg));
        }
    }
    gains
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, name: &str, out_name: &str, w: i32, h: i32) -> NodeScreenInfo {
        NodeScreenInfo {
            node_id: id.into(),
            display_name: name.into(),
            outputs: vec![OutputGeom::new(out_name, 0, 0, w, h, 1000)],
        }
    }

    #[test]
    fn three_node_arrangement_collapses_cleanly_when_middle_laptop_leaves() {
        let b1 = node("b1", "workstation", "HDMI-A-1", 2560, 1440);
        let acer = node("laptop", "LAPTOP", "eDP-1", 1600, 1000);
        let tb = node("tb520fu", "yoga-tb520fu", "DSI-1", 1472, 920);

        let mut store = TopologyStore::default();
        let resolved3 = store.resolve_for_online_nodes(&[tb.clone(), acer.clone(), b1.clone()]);
        assert_eq!(resolved3.len(), 3);
        store.commit_placements("laptop", &resolved3);

        // Verify 3-node chain: b1 (left) <-> acer (middle) <-> tb520fu (right)
        let acer_edges = compute_shared_edges_for_node(&resolved3, "laptop");
        assert_eq!(acer_edges.len(), 2);
        assert!(acer_edges.iter().any(|e| e.side == EdgeSide::Left && e.peer_node_id == "b1"));
        assert!(acer_edges.iter().any(|e| e.side == EdgeSide::Right && e.peer_node_id == "tb520fu"));

        // Now unplug Laptop LAPTOP and connect Tablet C2C directly to Desktop B1!
        let resolved2 = store.resolve_for_online_nodes(&[b1.clone(), tb.clone()]);
        assert_eq!(resolved2.len(), 2);
        let b1_edges = compute_shared_edges_for_node(&resolved2, "b1");
        assert_eq!(b1_edges.len(), 1);
        assert_eq!(b1_edges[0].side, EdgeSide::Right);
        assert_eq!(b1_edges[0].peer_node_id, "tb520fu");
    }

    #[test]
    fn tablet_portrait_rotation_preserves_flush_left_edge_and_1_to_1_warp() {
        let acer = node("laptop", "LAPTOP", "eDP-1", 1600, 1000);
        let tb_land = node("tb520fu", "yoga-tb520fu", "DSI-1", 1472, 920);

        let mut store = TopologyStore::default();
        let r_land = store.resolve_for_online_nodes(&[acer.clone(), tb_land]);
        store.commit_placements("tb520fu", &r_land);

        // Tablet auto-rotates to portrait 920×1472
        let tb_port = node("tb520fu", "yoga-tb520fu", "DSI-1", 920, 1472);
        let r_port = store.resolve_for_online_nodes(&[acer, tb_port]);
        let acer_r = r_port.iter().find(|r| r.node_id == "laptop").unwrap();
        let tb_r = r_port.iter().find(|r| r.node_id == "tb520fu").unwrap();
        assert_eq!(tb_r.x, acer_r.right());
        assert_eq!(tb_r.w, 920);
        assert_eq!(tb_r.h, 1472);

        // Verify exact 1:1 geometric warp across mismatched vertical heights (1000 vs 1472)
        let edges = compute_shared_edges_for_node(&r_port, "laptop");
        assert_eq!(edges.len(), 1);
        let seg = &edges[0];
        // Crossing at the exact vertical center of LAPTOP (y = 500) must land at the exact vertical center of portrait TB520FU (y = 736)!
        let (px, py) = seg.map_to_peer_desktop(500);
        assert_eq!(px, WARP_ARRIVAL_INSET_PX);
        assert!((py - 736).abs() <= 2, "expected ~736, got {py}");
    }

    #[test]
    fn split_edge_supports_two_peers_on_same_bottom_edge_with_offset() {
        let rects = vec![
            ResolvedNodeRect {
                node_id: "laptop".into(),
                display_name: "LAPTOP".into(),
                x: 400,
                y: 0,
                w: 1600,
                h: 1000,
                origin_shift_x: 0,
                origin_shift_y: 0,
                outputs: vec![OutputGeom::new("eDP-1", 0, 0, 1600, 1000, 1200)],
            },
            ResolvedNodeRect {
                node_id: "b1".into(),
                display_name: "B1".into(),
                x: 0,
                y: 1000,
                w: 1200,
                h: 900,
                origin_shift_x: 0,
                origin_shift_y: 0,
                outputs: vec![OutputGeom::new("HDMI-A-1", 0, 0, 1200, 900, 1000)],
            },
            ResolvedNodeRect {
                node_id: "tb520fu".into(),
                display_name: "TB520FU".into(),
                x: 1200,
                y: 1000,
                w: 1200,
                h: 900,
                origin_shift_x: 0,
                origin_shift_y: 0,
                outputs: vec![OutputGeom::new("DSI-1", 0, 0, 1200, 900, 2000)],
            },
        ];

        let edges = compute_shared_edges_for_node(&rects, "laptop");
        assert_eq!(edges.len(), 2);
        assert_eq!(edges[0].side, EdgeSide::Bottom);
        assert_eq!((edges[0].local_start, edges[0].local_end), (0, 800));
        assert_eq!(edges[0].peer_node_id, "b1");
        assert_eq!((edges[1].local_start, edges[1].local_end), (800, 1600));
        assert_eq!(edges[1].peer_node_id, "tb520fu");
    }

    #[test]
    fn corner_pocket_tablet_rotation_preserves_online_peer_edge_even_when_desktop_offline() {
        // Mirrors live cluster.json: Desktop (0,0 2259x1271, offline), LAPTOP (2259,705 1600x1000, online),
        // Tablet saved in landscape (787,1271 1472x920 -> right=2259 touching LAPTOP left=2259), now rotated
        // to portrait (920x1472).
        let saved = vec![
            NodePlacement {
                node_id: "desktop".into(),
                x: 0,
                y: 0,
                last_w: 2259,
                last_h: 1271,
            },
            NodePlacement {
                node_id: "laptop".into(),
                x: 2259,
                y: 705,
                last_w: 1600,
                last_h: 1000,
            },
            NodePlacement {
                node_id: "tablet".into(),
                x: 787,
                y: 1271,
                last_w: 1472,
                last_h: 920,
            },
        ];
        let online_nodes = vec![
            NodeScreenInfo {
                node_id: "laptop".into(),
                display_name: "LAPTOP".into(),
                outputs: vec![OutputGeom::new("eDP-1", 0, 0, 1600, 1000, 1600)],
            },
            NodeScreenInfo {
                node_id: "tablet".into(),
                display_name: "yoga-tb520fu".into(),
                outputs: vec![OutputGeom::new("DSI-1", 0, 0, 920, 1472, 2000)],
            },
        ];
        let initial = build_rects_from_placements(&online_nodes, &saved);
        let anchored = preserve_anchors_on_resize(&initial, &saved);
        let edges = compute_shared_edges_for_node(&anchored, "tablet");
        assert!(
            edges.iter().any(|e| e.peer_node_id == "laptop" && e.side == EdgeSide::Right),
            "rotated portrait tablet must stay flush with LAPTOP's Left edge: {anchored:?}"
        );
    }
}
