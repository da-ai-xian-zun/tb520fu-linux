// SPDX-License-Identifier: MIT
//! Adaptive Dual-Tier 64x64 Tile Codec for TB520FU Wired Soft DP-in (`2944x1840 @ 120Hz`):
//! - Tier 0 (`CODEC_QOI_LOSSLESS`): 100% 4:4:4 RGB mathematically lossless QOI for text, IDE, UI,
//!   and static convergence frames.
//! - Tier 1 (`CODEC_YCOCG420_RLE`): Intra-tile planar YCoCg 4:2:0 + delta/RLE fast motion mode
//!   used only when a single tile exceeds `6,144` bytes in lossless QOI AND `> 260` tiles change
//!   in the same frame (fullscreen 3D game / high-noise video).
//! - Golden Lossless Convergence: every Tier-1 tile is marked in `lossy_mask` and automatically
//!   re-sent as Tier-0 4:4:4 lossless QOI as soon as motion pauses.
//!
//! Zero-allocation hot path:
//! - Row-major `u64`/AVX2 dirty scan (`diff_frame_to_shadow`) skips unchanged content fast.
//! - Resident 3-worker encode pool with reusable `WorkerArena` scratch and strided QOI/YCoCg
//!   encode/decode (no per-tile heap allocation, no per-frame `thread::scope`).

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

pub const EXT_WIDTH: usize = 2944;
pub const EXT_HEIGHT: usize = 1840;
pub const TILE_SIZE: usize = 64;
pub const TILES_X: usize = EXT_WIDTH.div_ceil(TILE_SIZE); // 46
pub const TILES_Y: usize = EXT_HEIGHT.div_ceil(TILE_SIZE); // 29
pub const NUM_TILES: usize = TILES_X * TILES_Y; // 1334

pub const CODEC_QOI_LOSSLESS: u8 = 0;
pub const CODEC_YCOCG420_RLE: u8 = 1;

/// Maximum damage rectangles accepted from one capture callback before folding to a full scan.
pub const MAX_DAMAGE_RECTS: usize = 64;
/// Number of `u64` words needed for one bit per tile.
pub const TILE_WORD_COUNT: usize = NUM_TILES.div_ceil(64);
/// Worst-case QOI output for one 64x64 XRGB tile (4 bytes per pixel).
pub const TILE_MAX_ENCODED_BYTES: usize = TILE_SIZE * TILE_SIZE * 4;

const HIGH_MOTION_DIRTY_THRESHOLD: usize = 260;
const LOSSLESS_TILE_BUDGET_BYTES: usize = 6144;
const GOLDEN_CONVERGE_BATCH: usize = 220;
const ROW_MAJOR_THRESHOLD: usize = NUM_TILES / 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DamageRect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

#[derive(Debug, Clone)]
pub struct EncodedTile {
    pub tile_idx: u16,
    pub codec: u8,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TileSpan {
    pub tile_idx: u16,
    pub codec: u8,
    pub offset: u32,
    pub len: u32,
}

/// View over an encoded frame held in the encoder's reusable arenas.
pub struct EncodedBatch<'a> {
    spans: &'a [TileSpan],
    arena: &'a [u8],
}

impl EncodedBatch<'_> {
    #[inline]
    pub fn len(&self) -> usize {
        self.spans.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = (u16, u8, &[u8])> + '_ {
        self.spans.iter().map(move |s| {
            let start = s.offset as usize;
            let end = start.saturating_add(s.len as usize).min(self.arena.len());
            let start = start.min(end);
            (s.tile_idx, s.codec, &self.arena[start..end])
        })
    }
}

#[inline]
pub fn tile_geometry(tile_idx: usize) -> (usize, usize, usize, usize) {
    let tx = tile_idx % TILES_X;
    let ty = tile_idx / TILES_X;
    let x0 = tx * TILE_SIZE;
    let y0 = ty * TILE_SIZE;
    let tw = (EXT_WIDTH - x0).min(TILE_SIZE);
    let th = (EXT_HEIGHT - y0).min(TILE_SIZE);
    (x0, y0, tw, th)
}

#[inline]
fn qoi_hash_rgb(r: u8, g: u8, b: u8) -> usize {
    ((r as usize) * 3 + (g as usize) * 5 + (b as usize) * 7 + 255 * 11) & 63
}

#[inline]
fn qoi_hash_argb(r: u8, g: u8, b: u8, a: u8) -> usize {
    ((r as usize) * 3 + (g as usize) * 5 + (b as usize) * 7 + (a as usize) * 11) & 63
}

/// Encode `0xXXRRGGBB` (`Xrgb8888` / little-endian `BGRx`) pixels with 100% 4:4:4 lossless QOI.
pub fn qoi_encode_xrgb(pixels: &[u32], out: &mut Vec<u8>) {
    out.clear();
    let mut index = [0u32; 64];
    let mut prev: u32 = 0xff00_0000;
    let mut run: usize = 0;
    let last = pixels.len().saturating_sub(1);

    for (i, &raw) in pixels.iter().enumerate() {
        let px = raw | 0xff00_0000;
        if px == prev {
            run += 1;
            if run == 62 || i == last {
                out.push(0xc0 | ((run - 1) as u8));
                run = 0;
            }
        } else {
            if run > 0 {
                out.push(0xc0 | ((run - 1) as u8));
                run = 0;
            }
            let r = ((px >> 16) & 0xff) as u8;
            let g = ((px >> 8) & 0xff) as u8;
            let b = (px & 0xff) as u8;
            let h = qoi_hash_rgb(r, g, b);
            if index[h] == px {
                out.push(h as u8);
            } else {
                index[h] = px;
                let pr = ((prev >> 16) & 0xff) as u8;
                let pg = ((prev >> 8) & 0xff) as u8;
                let pb = (prev & 0xff) as u8;
                let vr = r.wrapping_sub(pr) as i8;
                let vg = g.wrapping_sub(pg) as i8;
                let vb = b.wrapping_sub(pb) as i8;
                let vg_r = vr.wrapping_sub(vg);
                let vg_b = vb.wrapping_sub(vg);

                if (-2..=1).contains(&vr) && (-2..=1).contains(&vg) && (-2..=1).contains(&vb) {
                    let b1 = 0x40
                        | (((vr + 2) as u8) << 4)
                        | (((vg + 2) as u8) << 2)
                        | ((vb + 2) as u8);
                    out.push(b1);
                } else if (-8..=7).contains(&vg_r)
                    && (-32..=31).contains(&vg)
                    && (-8..=7).contains(&vg_b)
                {
                    out.push(0x80 | ((vg + 32) as u8));
                    out.push((((vg_r + 8) as u8) << 4) | ((vg_b + 8) as u8));
                } else {
                    out.push(0xfe);
                    out.push(r);
                    out.push(g);
                    out.push(b);
                }
            }
            prev = px;
        }
    }
}

/// Strided, bounded-scratch QOI encoder: reads directly from the shadow framebuffer and writes
/// into a preallocated slice. Produces bytes identical to `qoi_encode_xrgb` on a packed tile.
pub fn qoi_encode_xrgb_strided(
    shadow: &[u32],
    stride_px: usize,
    x0: usize,
    y0: usize,
    tw: usize,
    th: usize,
    out: &mut [u8],
) -> Option<usize> {
    if tw == 0 || th == 0 || out.len() < TILE_MAX_ENCODED_BYTES {
        return None;
    }
    if (y0 + th - 1).saturating_mul(stride_px).saturating_add(x0 + tw) > shadow.len() {
        return None;
    }
    let npx = tw.checked_mul(th)?;
    let last = npx - 1;
    let mut p = 0usize;
    let mut index = [0u32; 64];
    let mut prev: u32 = 0xff00_0000;
    let mut run: usize = 0;
    let mut i = 0usize;

    // Store bounds are mathematically guaranteed (<= 4 bytes/pixel); still check defensively.
    macro_rules! put {
        ($v:expr) => {{
            if p >= out.len() {
                return None;
            }
            out[p] = $v;
            p += 1;
        }};
    }

    for ry in 0..th {
        let row_off = (y0 + ry) * stride_px + x0;
        for rx in 0..tw {
            let px = shadow[row_off + rx] | 0xff00_0000;
            if px == prev {
                run += 1;
                if run == 62 || i == last {
                    put!(0xc0 | ((run - 1) as u8));
                    run = 0;
                }
            } else {
                if run > 0 {
                    put!(0xc0 | ((run - 1) as u8));
                    run = 0;
                }
                let r = ((px >> 16) & 0xff) as u8;
                let g = ((px >> 8) & 0xff) as u8;
                let b = (px & 0xff) as u8;
                let h = qoi_hash_rgb(r, g, b);
                if index[h] == px {
                    put!(h as u8);
                } else {
                    index[h] = px;
                    let pr = ((prev >> 16) & 0xff) as u8;
                    let pg = ((prev >> 8) & 0xff) as u8;
                    let pb = (prev & 0xff) as u8;
                    let vr = r.wrapping_sub(pr) as i8;
                    let vg = g.wrapping_sub(pg) as i8;
                    let vb = b.wrapping_sub(pb) as i8;
                    let vg_r = vr.wrapping_sub(vg);
                    let vg_b = vb.wrapping_sub(vg);
                    let vr2 = vr.wrapping_add(2) as u8;
                    let vg2 = vg.wrapping_add(2) as u8;
                    let vb2 = vb.wrapping_add(2) as u8;

                    if vr2 <= 3 && vg2 <= 3 && vb2 <= 3 {
                        put!(0x40 | (vr2 << 4) | (vg2 << 2) | vb2);
                    } else {
                        let vg_u = vg.wrapping_add(32) as u8;
                        let vgr_u = vg_r.wrapping_add(8) as u8;
                        let vgb_u = vg_b.wrapping_add(8) as u8;
                        if vg_u <= 63 && vgr_u <= 15 && vgb_u <= 15 {
                            put!(0x80 | vg_u);
                            put!((vgr_u << 4) | vgb_u);
                        } else {
                            put!(0xfe);
                            put!(r);
                            put!(g);
                            put!(b);
                        }
                    }
                }
                prev = px;
            }
            i += 1;
        }
    }
    Some(p)
}

/// Decode 4:4:4 lossless QOI stream back into `0xFFRRGGBB` (`Xrgb8888`) pixels.
pub fn qoi_decode_xrgb(data: &[u8], out: &mut [u32]) -> bool {
    let mut index = [0u32; 64];
    let mut px: u32 = 0xff00_0000;
    let mut p: usize = 0;
    let mut run: usize = 0;

    for dst in out.iter_mut() {
        if run > 0 {
            run -= 1;
        } else {
            if p >= data.len() {
                return false;
            }
            let b1 = data[p];
            p += 1;
            if b1 == 0xfe {
                if p + 3 > data.len() {
                    return false;
                }
                let r = data[p];
                let g = data[p + 1];
                let b = data[p + 2];
                p += 3;
                px = 0xff00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
            } else {
                match b1 & 0xc0 {
                    0x00 => {
                        px = index[(b1 & 0x3f) as usize];
                    }
                    0x40 => {
                        let pr = ((px >> 16) & 0xff) as u8;
                        let pg = ((px >> 8) & 0xff) as u8;
                        let pb = (px & 0xff) as u8;
                        let r = pr.wrapping_add(((b1 >> 4) & 0x03).wrapping_sub(2));
                        let g = pg.wrapping_add(((b1 >> 2) & 0x03).wrapping_sub(2));
                        let b = pb.wrapping_add((b1 & 0x03).wrapping_sub(2));
                        px = 0xff00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
                    }
                    0x80 => {
                        if p >= data.len() {
                            return false;
                        }
                        let b2 = data[p];
                        p += 1;
                        let vg = (b1 & 0x3f).wrapping_sub(32);
                        let pr = ((px >> 16) & 0xff) as u8;
                        let pg = ((px >> 8) & 0xff) as u8;
                        let pb = (px & 0xff) as u8;
                        let r = pr.wrapping_add(vg.wrapping_sub(8).wrapping_add((b2 >> 4) & 0x0f));
                        let g = pg.wrapping_add(vg);
                        let b = pb.wrapping_add(vg.wrapping_sub(8).wrapping_add(b2 & 0x0f));
                        px = 0xff00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
                    }
                    _ => {
                        run = (b1 & 0x3f) as usize;
                    }
                }
            }
            let r = ((px >> 16) & 0xff) as u8;
            let g = ((px >> 8) & 0xff) as u8;
            let b = (px & 0xff) as u8;
            index[qoi_hash_rgb(r, g, b)] = px;
        }
        *dst = px;
    }
    true
}

/// Decode QOI directly into a strided framebuffer tile position (no intermediate tile buffer).
pub fn qoi_decode_xrgb_strided(
    data: &[u8],
    out: &mut [u32],
    out_stride: usize,
    x0: usize,
    y0: usize,
    tw: usize,
    th: usize,
) -> bool {
    if tw == 0 || th == 0 {
        return false;
    }
    if (y0 + th - 1).saturating_mul(out_stride).saturating_add(x0 + tw) > out.len() {
        return false;
    }
    let mut index = [0u32; 64];
    let mut px: u32 = 0xff00_0000;
    let mut p: usize = 0;
    let mut run: usize = 0;

    for ry in 0..th {
        let row_off = (y0 + ry) * out_stride + x0;
        for rx in 0..tw {
            if run > 0 {
                run -= 1;
            } else {
                if p >= data.len() {
                    return false;
                }
                let b1 = data[p];
                p += 1;
                if b1 == 0xfe {
                    if p + 3 > data.len() {
                        return false;
                    }
                    let r = data[p];
                    let g = data[p + 1];
                    let b = data[p + 2];
                    p += 3;
                    px = 0xff00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
                } else {
                    match b1 & 0xc0 {
                        0x00 => {
                            px = index[(b1 & 0x3f) as usize];
                        }
                        0x40 => {
                            let pr = ((px >> 16) & 0xff) as u8;
                            let pg = ((px >> 8) & 0xff) as u8;
                            let pb = (px & 0xff) as u8;
                            let r = pr.wrapping_add(((b1 >> 4) & 0x03).wrapping_sub(2));
                            let g = pg.wrapping_add(((b1 >> 2) & 0x03).wrapping_sub(2));
                            let b = pb.wrapping_add((b1 & 0x03).wrapping_sub(2));
                            px = 0xff00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
                        }
                        0x80 => {
                            if p >= data.len() {
                                return false;
                            }
                            let b2 = data[p];
                            p += 1;
                            let vg = (b1 & 0x3f).wrapping_sub(32);
                            let pr = ((px >> 16) & 0xff) as u8;
                            let pg = ((px >> 8) & 0xff) as u8;
                            let pb = (px & 0xff) as u8;
                            let r =
                                pr.wrapping_add(vg.wrapping_sub(8).wrapping_add((b2 >> 4) & 0x0f));
                            let g = pg.wrapping_add(vg);
                            let b = pb.wrapping_add(vg.wrapping_sub(8).wrapping_add(b2 & 0x0f));
                            px = 0xff00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
                        }
                        _ => {
                            run = (b1 & 0x3f) as usize;
                        }
                    }
                }
                let r = ((px >> 16) & 0xff) as u8;
                let g = ((px >> 8) & 0xff) as u8;
                let b = (px & 0xff) as u8;
                index[qoi_hash_rgb(r, g, b)] = px;
            }
            out[row_off + rx] = px;
        }
    }
    true
}

/// Encode `0xAARRGGBB` (`Argb8888`) cursor sprite with lossless 4-channel QOI.
pub fn qoi_encode_argb(pixels: &[u32], out: &mut Vec<u8>) {
    out.clear();
    let mut index = [0u32; 64];
    let mut prev: u32 = 0xff00_0000;
    let mut run: usize = 0;
    let last = pixels.len().saturating_sub(1);

    for (i, &px) in pixels.iter().enumerate() {
        if px == prev {
            run += 1;
            if run == 62 || i == last {
                out.push(0xc0 | ((run - 1) as u8));
                run = 0;
            }
        } else {
            if run > 0 {
                out.push(0xc0 | ((run - 1) as u8));
                run = 0;
            }
            let a = ((px >> 24) & 0xff) as u8;
            let r = ((px >> 16) & 0xff) as u8;
            let g = ((px >> 8) & 0xff) as u8;
            let b = (px & 0xff) as u8;
            let h = qoi_hash_argb(r, g, b, a);
            if index[h] == px {
                out.push(h as u8);
            } else {
                index[h] = px;
                let pa = ((prev >> 24) & 0xff) as u8;
                if a == pa {
                    out.push(0xfe);
                    out.push(r);
                    out.push(g);
                    out.push(b);
                } else {
                    out.push(0xff);
                    out.push(r);
                    out.push(g);
                    out.push(b);
                    out.push(a);
                }
            }
            prev = px;
        }
    }
}

/// Decode 4-channel lossless QOI cursor sprite back into `0xAARRGGBB` (`Argb8888`).
pub fn qoi_decode_argb(data: &[u8], out: &mut [u32]) -> bool {
    let mut index = [0u32; 64];
    let mut px: u32 = 0xff00_0000;
    let mut p: usize = 0;
    let mut run: usize = 0;

    for dst in out.iter_mut() {
        if run > 0 {
            run -= 1;
        } else {
            if p >= data.len() {
                return false;
            }
            let b1 = data[p];
            p += 1;
            if b1 == 0xfe {
                if p + 3 > data.len() {
                    return false;
                }
                let pa = px & 0xff00_0000;
                px = pa
                    | ((data[p] as u32) << 16)
                    | ((data[p + 1] as u32) << 8)
                    | (data[p + 2] as u32);
                p += 3;
            } else if b1 == 0xff {
                if p + 4 > data.len() {
                    return false;
                }
                px = ((data[p + 3] as u32) << 24)
                    | ((data[p] as u32) << 16)
                    | ((data[p + 1] as u32) << 8)
                    | (data[p + 2] as u32);
                p += 4;
            } else if (b1 & 0xc0) == 0x00 {
                px = index[(b1 & 0x3f) as usize];
            } else {
                run = (b1 & 0x3f) as usize;
            }
            let a = ((px >> 24) & 0xff) as u8;
            let r = ((px >> 16) & 0xff) as u8;
            let g = ((px >> 8) & 0xff) as u8;
            let b = (px & 0xff) as u8;
            index[qoi_hash_argb(r, g, b, a)] = px;
        }
        *dst = px;
    }
    true
}

fn rle_delta_pack(plane: &[u8], out: &mut Vec<u8>) {
    let mut prev = 0u8;
    let mut i = 0;
    while i < plane.len() {
        let v = plane[i];
        if v == prev {
            let mut run = 1usize;
            while i + run < plane.len() && plane[i + run] == prev && run < 63 {
                run += 1;
            }
            out.push(0xc0 | (run as u8));
            i += run;
        } else {
            let d = v.wrapping_sub(prev) as i8;
            if (-32..=31).contains(&d) {
                out.push((d + 32) as u8);
            } else {
                out.push(0x80);
                out.push(v);
            }
            prev = v;
            i += 1;
        }
    }
}

fn rle_delta_pack_bounded(plane: &[u8], out: &mut [u8], pos: &mut usize) -> bool {
    let mut prev = 0u8;
    let mut i = 0;
    let mut p = *pos;
    while i < plane.len() {
        let v = plane[i];
        if v == prev {
            let mut run = 1usize;
            while i + run < plane.len() && plane[i + run] == prev && run < 63 {
                run += 1;
            }
            if p >= out.len() {
                return false;
            }
            out[p] = 0xc0 | (run as u8);
            p += 1;
            i += run;
        } else {
            let d = v.wrapping_sub(prev) as i8;
            if (-32..=31).contains(&d) {
                if p >= out.len() {
                    return false;
                }
                out[p] = (d + 32) as u8;
                p += 1;
            } else {
                if p + 2 > out.len() {
                    return false;
                }
                out[p] = 0x80;
                out[p + 1] = v;
                p += 2;
            }
            prev = v;
            i += 1;
        }
    }
    *pos = p;
    true
}

fn rle_delta_unpack(data: &[u8], cursor: &mut usize, plane: &mut [u8]) -> bool {
    let mut prev = 0u8;
    let mut i = 0;
    let mut p = *cursor;
    while i < plane.len() {
        if p >= data.len() {
            return false;
        }
        let b = data[p];
        p += 1;
        if (b & 0xc0) == 0xc0 {
            let run = (b & 0x3f) as usize;
            if run == 0 || i + run > plane.len() {
                return false;
            }
            for dst in &mut plane[i..i + run] {
                *dst = prev;
            }
            i += run;
        } else if b == 0x80 {
            if p >= data.len() {
                return false;
            }
            prev = data[p];
            p += 1;
            plane[i] = prev;
            i += 1;
        } else if b < 64 {
            let d = (b as i8) - 32;
            prev = prev.wrapping_add(d as u8);
            plane[i] = prev;
            i += 1;
        } else {
            return false;
        }
    }
    *cursor = p;
    true
}

#[inline]
fn ycocg_valid_dims(tw: usize, th: usize) -> bool {
    tw > 0 && th > 0 && tw <= TILE_SIZE && th <= TILE_SIZE && tw.is_multiple_of(2) && th.is_multiple_of(2)
}

/// High-motion intra-tile YCoCg 4:2:0 + Delta/RLE encoder (`tw` and `th` even, <= 64).
pub fn ycocg420_encode_xrgb(pixels: &[u32], tw: usize, th: usize, out: &mut Vec<u8>) {
    out.clear();
    if !ycocg_valid_dims(tw, th) || pixels.len() < tw * th {
        return;
    }
    let mut y_plane = [0u8; TILE_SIZE * TILE_SIZE];
    let mut co_plane = [0u8; (TILE_SIZE / 2) * (TILE_SIZE / 2)];
    let mut cg_plane = [0u8; (TILE_SIZE / 2) * (TILE_SIZE / 2)];
    let cw = tw / 2;
    let ch = th / 2;

    for by in 0..ch {
        let y0 = by * 2;
        for bx in 0..cw {
            let x0 = bx * 2;
            let coords = [
                y0 * tw + x0,
                y0 * tw + x0 + 1,
                (y0 + 1) * tw + x0,
                (y0 + 1) * tw + x0 + 1,
            ];
            let mut co_sum = 0i32;
            let mut cg_sum = 0i32;
            for &idx in &coords {
                let px = pixels[idx];
                let r = ((px >> 16) & 0xff) as i32;
                let g = ((px >> 8) & 0xff) as i32;
                let b = (px & 0xff) as i32;
                let y = (r + (g << 1) + b) >> 2;
                y_plane[idx] = y.clamp(0, 255) as u8;
                co_sum += (r - b) >> 1;
                cg_sum += ((g << 1) - r - b) >> 2;
            }
            co_plane[by * cw + bx] = ((co_sum >> 2) + 128).clamp(0, 255) as u8;
            cg_plane[by * cw + bx] = ((cg_sum >> 2) + 128).clamp(0, 255) as u8;
        }
    }

    rle_delta_pack(&y_plane[..tw * th], out);
    rle_delta_pack(&co_plane[..cw * ch], out);
    rle_delta_pack(&cg_plane[..cw * ch], out);
}

/// Strided bounded-scratch YCoCg encoder for the worker pool.
pub fn ycocg420_encode_xrgb_strided(
    shadow: &[u32],
    stride_px: usize,
    x0: usize,
    y0: usize,
    tw: usize,
    th: usize,
    out: &mut [u8],
) -> Option<usize> {
    if !ycocg_valid_dims(tw, th) {
        return None;
    }
    if (y0 + th - 1).saturating_mul(stride_px).saturating_add(x0 + tw) > shadow.len() {
        return None;
    }
    if out.len() < TILE_MAX_ENCODED_BYTES {
        return None;
    }
    let mut y_plane = [0u8; TILE_SIZE * TILE_SIZE];
    let mut co_plane = [0u8; (TILE_SIZE / 2) * (TILE_SIZE / 2)];
    let mut cg_plane = [0u8; (TILE_SIZE / 2) * (TILE_SIZE / 2)];
    let cw = tw / 2;
    let ch = th / 2;

    for by in 0..ch {
        let ry0 = y0 + by * 2;
        for bx in 0..cw {
            let xb = x0 + bx * 2;
            let p00 = shadow[ry0 * stride_px + xb];
            let p01 = shadow[ry0 * stride_px + xb + 1];
            let p10 = shadow[(ry0 + 1) * stride_px + xb];
            let p11 = shadow[(ry0 + 1) * stride_px + xb + 1];
            let mut co_sum = 0i32;
            let mut cg_sum = 0i32;
            let l00 = by * 2 * tw + bx * 2;
            for (k, px) in [p00, p01, p10, p11].into_iter().enumerate() {
                let r = ((px >> 16) & 0xff) as i32;
                let g = ((px >> 8) & 0xff) as i32;
                let b = (px & 0xff) as i32;
                let y = (r + (g << 1) + b) >> 2;
                let dst_idx = match k {
                    0 => l00,
                    1 => l00 + 1,
                    2 => l00 + tw,
                    _ => l00 + tw + 1,
                };
                y_plane[dst_idx] = y.clamp(0, 255) as u8;
                co_sum += (r - b) >> 1;
                cg_sum += ((g << 1) - r - b) >> 2;
            }
            co_plane[by * cw + bx] = ((co_sum >> 2) + 128).clamp(0, 255) as u8;
            cg_plane[by * cw + bx] = ((cg_sum >> 2) + 128).clamp(0, 255) as u8;
        }
    }

    let mut p = 0usize;
    if !rle_delta_pack_bounded(&y_plane[..tw * th], out, &mut p) {
        return None;
    }
    if !rle_delta_pack_bounded(&co_plane[..cw * ch], out, &mut p) {
        return None;
    }
    if !rle_delta_pack_bounded(&cg_plane[..cw * ch], out, &mut p) {
        return None;
    }
    Some(p)
}

/// Decode YCoCg 4:2:0 + Delta/RLE tile back into `0xFFRRGGBB` (`Xrgb8888`).
pub fn ycocg420_decode_xrgb(data: &[u8], tw: usize, th: usize, out: &mut [u32]) -> bool {
    if !ycocg_valid_dims(tw, th) || out.len() < tw * th {
        return false;
    }
    let cw = tw / 2;
    let ch = th / 2;
    let mut y_plane = [0u8; TILE_SIZE * TILE_SIZE];
    let mut co_plane = [0u8; (TILE_SIZE / 2) * (TILE_SIZE / 2)];
    let mut cg_plane = [0u8; (TILE_SIZE / 2) * (TILE_SIZE / 2)];
    let mut cur = 0usize;
    if !rle_delta_unpack(data, &mut cur, &mut y_plane[..tw * th]) {
        return false;
    }
    if !rle_delta_unpack(data, &mut cur, &mut co_plane[..cw * ch]) {
        return false;
    }
    if !rle_delta_unpack(data, &mut cur, &mut cg_plane[..cw * ch]) {
        return false;
    }

    for by in 0..ch {
        let y0 = by * 2;
        for bx in 0..cw {
            let x0 = bx * 2;
            let co = (co_plane[by * cw + bx] as i32) - 128;
            let cg = (cg_plane[by * cw + bx] as i32) - 128;
            let coords = [
                y0 * tw + x0,
                y0 * tw + x0 + 1,
                (y0 + 1) * tw + x0,
                (y0 + 1) * tw + x0 + 1,
            ];
            for &idx in &coords {
                let yv = y_plane[idx] as i32;
                let t = yv - cg;
                let g = (yv + cg).clamp(0, 255) as u32;
                let r = (t + co).clamp(0, 255) as u32;
                let b = (t - co).clamp(0, 255) as u32;
                out[idx] = 0xff00_0000 | (r << 16) | (g << 8) | b;
            }
        }
    }
    true
}

/// Strided YCoCg decode writing directly into a frame/slot framebuffer.
pub fn ycocg420_decode_xrgb_strided(
    data: &[u8],
    tw: usize,
    th: usize,
    out: &mut [u32],
    out_stride: usize,
    x0: usize,
    y0: usize,
) -> bool {
    if !ycocg_valid_dims(tw, th) {
        return false;
    }
    if (y0 + th - 1).saturating_mul(out_stride).saturating_add(x0 + tw) > out.len() {
        return false;
    }
    let cw = tw / 2;
    let ch = th / 2;
    let mut y_plane = [0u8; TILE_SIZE * TILE_SIZE];
    let mut co_plane = [0u8; (TILE_SIZE / 2) * (TILE_SIZE / 2)];
    let mut cg_plane = [0u8; (TILE_SIZE / 2) * (TILE_SIZE / 2)];
    let mut cur = 0usize;
    if !rle_delta_unpack(data, &mut cur, &mut y_plane[..tw * th]) {
        return false;
    }
    if !rle_delta_unpack(data, &mut cur, &mut co_plane[..cw * ch]) {
        return false;
    }
    if !rle_delta_unpack(data, &mut cur, &mut cg_plane[..cw * ch]) {
        return false;
    }
    for by in 0..ch {
        let ry0 = y0 + by * 2;
        for bx in 0..cw {
            let xb = x0 + bx * 2;
            let co = (co_plane[by * cw + bx] as i32) - 128;
            let cg = (cg_plane[by * cw + bx] as i32) - 128;
            let base = by * 2 * tw + bx * 2;
            let idxs = [base, base + 1, base + tw, base + tw + 1];
            let dsts = [
                ry0 * out_stride + xb,
                ry0 * out_stride + xb + 1,
                (ry0 + 1) * out_stride + xb,
                (ry0 + 1) * out_stride + xb + 1,
            ];
            for k in 0..4 {
                let yv = y_plane[idxs[k]] as i32;
                let t = yv - cg;
                let g = (yv + cg).clamp(0, 255) as u32;
                let r = (t + co).clamp(0, 255) as u32;
                let b = (t - co).clamp(0, 255) as u32;
                out[dsts[k]] = 0xff00_0000 | (r << 16) | (g << 8) | b;
            }
        }
    }
    true
}

#[inline]
pub fn damage_requires_full_scan(damage: &[DamageRect], force_full: bool) -> bool {
    force_full || damage.is_empty() || damage.len() > MAX_DAMAGE_RECTS
}

#[inline]
fn set_bits(bits: &mut [u64], idx: usize) {
    if let Some(w) = bits.get_mut(idx / 64) {
        *w |= 1u64 << (idx % 64);
    }
}

#[inline]
fn get_bits(bits: &[u64], idx: usize) -> bool {
    bits.get(idx / 64).is_some_and(|w| (w & (1u64 << (idx % 64))) != 0)
}

#[inline]
fn canonical_px(ch: &[u8], is_rgba: bool) -> u32 {
    if is_rgba {
        0xff00_0000 | ((ch[0] as u32) << 16) | ((ch[1] as u32) << 8) | (ch[2] as u32)
    } else {
        0xff00_0000 | ((ch[2] as u32) << 16) | ((ch[1] as u32) << 8) | (ch[0] as u32)
    }
}

#[allow(clippy::too_many_arguments)]
fn diff_tile_scalar(
    shadow: &mut [u32],
    src: &[u8],
    stride: usize,
    x0: usize,
    y0: usize,
    tw: usize,
    th: usize,
    is_rgba: bool,
) -> bool {
    let mut changed = false;
    for ry in 0..th {
        let src_row = (y0 + ry) * stride + x0 * 4;
        let dst_row = (y0 + ry) * EXT_WIDTH + x0;
        for rx in 0..tw {
            let ch = &src[src_row + rx * 4..src_row + rx * 4 + 4];
            let px = canonical_px(ch, is_rgba);
            let dst = &mut shadow[dst_row + rx];
            if *dst != px {
                *dst = px;
                changed = true;
            }
        }
    }
    changed
}

fn diff_row_major_portable(
    shadow: &mut [u32],
    src: &[u8],
    stride: usize,
    is_rgba: bool,
    dirty_bits: &mut [u64],
) -> bool {
    let mut any = false;
    const RGB_MASK: u64 = 0x00ff_ffff_00ff_ffff;
    for ty in 0..TILES_Y {
        let y0 = ty * TILE_SIZE;
        let th = (EXT_HEIGHT - y0).min(TILE_SIZE);
        for tx in 0..TILES_X {
            let x0 = tx * TILE_SIZE;
            let tw = (EXT_WIDTH - x0).min(TILE_SIZE);
            let mut tile_dirty = false;
            for ry in 0..th {
                let y = y0 + ry;
                let src_row = y * stride + x0 * 4;
                let dst_row = y * EXT_WIDTH + x0;
                if !is_rgba && tw.is_multiple_of(2) {
                    let mut rx = 0usize;
                    while rx < tw {
                        let s = u64::from_le_bytes([
                            src[src_row + rx * 4],
                            src[src_row + rx * 4 + 1],
                            src[src_row + rx * 4 + 2],
                            src[src_row + rx * 4 + 3],
                            src[src_row + rx * 4 + 4],
                            src[src_row + rx * 4 + 5],
                            src[src_row + rx * 4 + 6],
                            src[src_row + rx * 4 + 7],
                        ]);
                        let d0 = shadow[dst_row + rx];
                        let d1 = shadow[dst_row + rx + 1];
                        let dpair = ((d0 & 0x00ff_ffff) as u64) | (((d1 & 0x00ff_ffff) as u64) << 32);
                        if (s & RGB_MASK) != dpair {
                            tile_dirty = true;
                            let p0 = 0xff00_0000
                                | ((src[src_row + rx * 4 + 2] as u32) << 16)
                                | ((src[src_row + rx * 4 + 1] as u32) << 8)
                                | (src[src_row + rx * 4] as u32);
                            let p1 = 0xff00_0000
                                | ((src[src_row + rx * 4 + 6] as u32) << 16)
                                | ((src[src_row + rx * 4 + 5] as u32) << 8)
                                | (src[src_row + rx * 4 + 4] as u32);
                            shadow[dst_row + rx] = p0;
                            shadow[dst_row + rx + 1] = p1;
                        }
                        rx += 2;
                    }
                } else {
                    // RGBA byte order (rare HiDPI cursor/odd format): scalar convertible fallback.
                    let mut rx = 0usize;
                    while rx < tw {
                        let ch = &src[src_row + rx * 4..src_row + rx * 4 + 4];
                        let px = canonical_px(ch, is_rgba);
                        if shadow[dst_row + rx] != px {
                            shadow[dst_row + rx] = px;
                            tile_dirty = true;
                        }
                        rx += 1;
                    }
                }
            }
            if tile_dirty {
                set_bits(dirty_bits, ty * TILES_X + tx);
                any = true;
            }
        }
    }
    any
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn diff_row_major_avx2(
    shadow: &mut [u32],
    src: &[u8],
    stride: usize,
    dirty_bits: &mut [u64],
) -> bool {
    use std::arch::x86_64::*;
    let mut any = false;
    let rgb_mask = _mm256_set1_epi32(0x00ff_ffffu32 as i32);
    let alpha = _mm256_set1_epi32(0xff00_0000u32 as i32);
    for ty in 0..TILES_Y {
        let y0 = ty * TILE_SIZE;
        let th = (EXT_HEIGHT - y0).min(TILE_SIZE);
        for tx in 0..TILES_X {
            let x0 = tx * TILE_SIZE;
            let tw = (EXT_WIDTH - x0).min(TILE_SIZE);
            let mut tile_dirty = false;
            for ry in 0..th {
                let y = y0 + ry;
                let sp_row = src.as_ptr().add(y * stride + x0 * 4);
                let dp_row = shadow.as_mut_ptr().add(y * EXT_WIDTH + x0);
                let chunks = tw / 8;
                for c in 0..chunks {
                    let sp = sp_row.add(c * 32) as *const __m256i;
                    let dp = dp_row.add(c * 8) as *mut __m256i;
                    let sv = _mm256_loadu_si256(sp);
                    let dv = _mm256_loadu_si256(dp);
                    let eq = _mm256_cmpeq_epi32(
                        _mm256_and_si256(sv, rgb_mask),
                        _mm256_and_si256(dv, rgb_mask),
                    );
                    if _mm256_movemask_epi8(eq) != -1 {
                        tile_dirty = true;
                        _mm256_storeu_si256(dp, _mm256_or_si256(sv, alpha));
                    }
                }
                if !tw.is_multiple_of(8) {
                    for rx in (chunks * 8)..tw {
                        let ch = std::slice::from_raw_parts(
                            src.as_ptr().add(y * stride + x0 * 4 + rx * 4),
                            4,
                        );
                        let px = canonical_px(ch, false);
                        if shadow[y * EXT_WIDTH + x0 + rx] != px {
                            shadow[y * EXT_WIDTH + x0 + rx] = px;
                            tile_dirty = true;
                        }
                    }
                }
            }
            if tile_dirty {
                set_bits(dirty_bits, ty * TILES_X + tx);
                any = true;
            }
        }
    }
    any
}

/// Differential scan directly against the canonical shadow framebuffer (`0xFFRRGGBB` u32).
/// Updates `shadow` in place and accumulates changed tile bits in `dirty_bits`.
/// Returns whether any pixel changed.
#[allow(clippy::too_many_arguments)]
pub fn diff_frame_to_shadow(
    shadow: &mut [u32],
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    is_rgba: bool,
    damage: &[DamageRect],
    force_full: bool,
    dirty_bits: &mut [u64],
) -> bool {
    if width != EXT_WIDTH || height != EXT_HEIGHT || shadow.len() < EXT_WIDTH * EXT_HEIGHT {
        return false;
    }
    if dirty_bits.len() < TILE_WORD_COUNT {
        return false;
    }
    let Some(need) = (height - 1)
        .checked_mul(stride)
        .and_then(|v| v.checked_add(width * 4))
    else {
        return false;
    };
    if stride < width * 4 || src.len() < need {
        return false;
    }

    // Full-frame (first capture or KWin damage collapse): canonicalize all pixels, mark all tiles.
    if damage_requires_full_scan(damage, force_full) {
        for y in 0..height {
            let src_row = y * stride;
            let dst_row = y * EXT_WIDTH;
            for x in 0..width {
                let ch = &src[src_row + x * 4..src_row + x * 4 + 4];
                shadow[dst_row + x] = canonical_px(ch, is_rgba);
            }
        }
        for w in dirty_bits.iter_mut() {
            *w = u64::MAX;
        }
        let rem = NUM_TILES % 64;
        if rem != 0 {
            if let Some(last) = dirty_bits.get_mut(TILE_WORD_COUNT - 1) {
                *last = (1u64 << rem) - 1;
            }
        }
        return true;
    }

    // Candidate tile bitmap derived from KWin damage rects.
    let mut cand = [false; NUM_TILES];
    let mut cand_count = 0usize;
    for r in damage {
        if r.w == 0 || r.h == 0 {
            continue;
        }
        let x0 = r.x.max(0) as usize;
        let y0 = r.y.max(0) as usize;
        let x1 = (x0.saturating_add(r.w as usize)).min(EXT_WIDTH);
        let y1 = (y0.saturating_add(r.h as usize)).min(EXT_HEIGHT);
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        let tx0 = x0 / TILE_SIZE;
        let ty0 = y0 / TILE_SIZE;
        let tx1 = (x1 - 1) / TILE_SIZE;
        let ty1 = (y1 - 1) / TILE_SIZE;
        for ty in ty0..=ty1.min(TILES_Y - 1) {
            for tx in tx0..=tx1.min(TILES_X - 1) {
                let idx = ty * TILES_X + tx;
                if !cand[idx] {
                    cand[idx] = true;
                    cand_count += 1;
                }
            }
        }
    }
    if cand_count == 0 {
        return false;
    }

    // Large candidate set (e.g. KWin 15-rect collapse): row-major SIMD/u64 fast scan.
    if !is_rgba && cand_count >= ROW_MAJOR_THRESHOLD {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 feature detected; slice bounds validated above.
                return unsafe { diff_row_major_avx2(shadow, src, stride, dirty_bits) };
            }
        }
        return diff_row_major_portable(shadow, src, stride, is_rgba, dirty_bits);
    }

    // Sparse damage: scan only candidate tiles so 1% dirty work touches ~14 tiles.
    let mut any = false;
    for (t_idx, &c) in cand.iter().enumerate() {
        if !c {
            continue;
        }
        let (x0, y0, tw, th) = tile_geometry(t_idx);
        if diff_tile_scalar(shadow, src, stride, x0, y0, tw, th, is_rgba) {
            set_bits(dirty_bits, t_idx);
            any = true;
        }
    }
    any
}

// ---------------------------------------------------------------------------
// Resident 3-worker encode pool (caller acts as the 4th worker)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct RawJob {
    generation: u64,
    shadow_ptr: usize,
    shadow_stride: usize,
    work_ptr: usize,
    work_len: usize,
    force_from: usize,
    force_all: bool,
    high_motion: bool,
    spans_ptr: usize,
    arena_ptr: usize,
}

struct PoolInner {
    generation: u64,
    job: Option<RawJob>,
    done: usize,
    stop: bool,
}

struct PoolShared {
    inner: Mutex<PoolInner>,
    job_cv: Condvar,
    done_cv: Condvar,
}

struct EncodePool {
    shared: Arc<PoolShared>,
    handles: Vec<JoinHandle<()>>,
}

impl EncodePool {
    fn new() -> Self {
        let shared = Arc::new(PoolShared {
            inner: Mutex::new(PoolInner {
                generation: 0,
                job: None,
                done: 0,
                stop: false,
            }),
            job_cv: Condvar::new(),
            done_cv: Condvar::new(),
        });
        let mut handles = Vec::with_capacity(3);
        for worker_idx in 0..3usize {
            let sh = shared.clone();
            let h = thread::Builder::new()
                .name(format!("t5dp-enc-{worker_idx}"))
                .spawn(move || worker_loop(sh, worker_idx))
                .expect("spawn t5dp encoder worker");
            handles.push(h);
        }
        Self { shared, handles }
    }

    fn dispatch(&self, job: RawJob) {
        let mut g = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        g.job = Some(job);
        g.done = 0;
        g.generation = job.generation;
        self.shared.job_cv.notify_all();
    }

    fn wait_done(&self, target: usize) {
        let mut g = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while g.done < target {
            g = self
                .shared
                .done_cv
                .wait(g)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for EncodePool {
    fn drop(&mut self) {
        {
            let mut g = self
                .shared
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            g.stop = true;
            self.shared.job_cv.notify_all();
        }
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

fn worker_loop(shared: Arc<PoolShared>, worker_idx: usize) {
    let mut seen = 0u64;
    loop {
        let job = {
            let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            while !g.stop && g.generation == seen {
                g = shared.job_cv.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            if g.stop {
                return;
            }
            seen = g.generation;
            match g.job {
                Some(j) => j,
                None => continue,
            }
        };
        let n = job.work_len;
        let start = worker_idx * n / 4;
        let end = (worker_idx + 1) * n / 4;
        // SAFETY: main thread blocks on `wait_done` before mutating shadow/work/arena, and each
        // worker writes disjoint span indices / arena slots.
        unsafe { encode_range(&job, start, end) };
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.done += 1;
        shared.done_cv.notify_all();
    }
}

unsafe fn encode_range(job: &RawJob, start: usize, end: usize) {
    if start >= end || job.work_len == 0 || start >= job.work_len {
        return;
    }
    let end = end.min(job.work_len);
    let shadow_len = EXT_WIDTH * EXT_HEIGHT;
    let shadow = std::slice::from_raw_parts(job.shadow_ptr as *const u32, shadow_len);
    let work = std::slice::from_raw_parts(job.work_ptr as *const u16, job.work_len);
    let spans = std::slice::from_raw_parts_mut(job.spans_ptr as *mut TileSpan, job.work_len);
    let arena_len = job.work_len.saturating_mul(TILE_MAX_ENCODED_BYTES);
    let arena = std::slice::from_raw_parts_mut(job.arena_ptr as *mut u8, arena_len);

    let mut qoi_buf = [0u8; TILE_MAX_ENCODED_BYTES];
    let mut lossy_buf = [0u8; TILE_MAX_ENCODED_BYTES];

    for (i, work_slot) in work.iter().enumerate().take(end).skip(start) {
        let tile_idx = *work_slot as usize;
        let out_off = i * TILE_MAX_ENCODED_BYTES;
        if tile_idx >= NUM_TILES {
            spans[i] = TileSpan {
                tile_idx: *work_slot,
                codec: CODEC_QOI_LOSSLESS,
                offset: out_off as u32,
                len: 0,
            };
            continue;
        }
        let (x0, y0, tw, th) = tile_geometry(tile_idx);
        let force_lossless = job.force_all || i >= job.force_from;
        let qlen = qoi_encode_xrgb_strided(
            shadow,
            job.shadow_stride,
            x0,
            y0,
            tw,
            th,
            &mut qoi_buf,
        )
        .unwrap_or(0);
        let mut codec = CODEC_QOI_LOSSLESS;
        let mut chosen_len = qlen;
        let mut use_lossy = false;
        if !force_lossless
            && job.high_motion
            && qlen > LOSSLESS_TILE_BUDGET_BYTES
            && tw.is_multiple_of(2)
            && th.is_multiple_of(2)
        {
            if let Some(llen) = ycocg420_encode_xrgb_strided(
                shadow,
                job.shadow_stride,
                x0,
                y0,
                tw,
                th,
                &mut lossy_buf,
            ) {
                if llen > 0 && llen < qlen {
                    codec = CODEC_YCOCG420_RLE;
                    chosen_len = llen;
                    use_lossy = true;
                }
            }
        }
        let src_buf: &[u8] = if use_lossy {
            &lossy_buf[..chosen_len]
        } else {
            &qoi_buf[..chosen_len]
        };
        let dst_end = out_off.saturating_add(chosen_len).min(arena.len());
        if out_off < dst_end {
            arena[out_off..dst_end].copy_from_slice(&src_buf[..dst_end - out_off]);
        }
        spans[i] = TileSpan {
            tile_idx: *work_slot,
            codec,
            offset: out_off as u32,
            len: chosen_len as u32,
        };
    }
}

/// Stateful host-side frame tile encoder with persistent shadow framebuffer & lossless convergence.
pub struct FrameTileEncoder {
    shadow_fb: Vec<u32>,
    lossy_mask: Vec<bool>,
    first_frame_done: bool,
    converge_cursor: usize,
    batch_spans: Vec<TileSpan>,
    batch_len: usize,
    out_arena: Vec<u8>,
    work: Vec<u16>,
    pool: EncodePool,
    generation: u64,
}

impl Default for FrameTileEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameTileEncoder {
    pub fn new() -> Self {
        Self {
            shadow_fb: vec![0u32; EXT_WIDTH * EXT_HEIGHT],
            lossy_mask: vec![false; NUM_TILES],
            first_frame_done: false,
            converge_cursor: 0,
            batch_spans: vec![TileSpan::default(); NUM_TILES],
            batch_len: 0,
            out_arena: vec![0u8; NUM_TILES * TILE_MAX_ENCODED_BYTES],
            work: Vec::with_capacity(NUM_TILES),
            pool: EncodePool::new(),
            generation: 0,
        }
    }

    pub fn has_pending_lossy_tiles(&self) -> bool {
        self.lossy_mask.iter().any(|&b| b)
    }

    /// Copy changed tiles from an externally maintained canonical shadow framebuffer into the
    /// encoder's persistent shadow (only dirty tiles are touched).
    pub fn ingest_tiles(&mut self, shadow_src: &[u32], tiles: &[u16]) {
        if shadow_src.len() < EXT_WIDTH * EXT_HEIGHT {
            return;
        }
        for &t in tiles {
            let idx = t as usize;
            if idx >= NUM_TILES {
                continue;
            }
            let (x0, y0, tw, th) = tile_geometry(idx);
            for ry in 0..th {
                let off = (y0 + ry) * EXT_WIDTH + x0;
                self.shadow_fb[off..off + tw].copy_from_slice(&shadow_src[off..off + tw]);
            }
        }
    }

    fn empty_batch(&mut self) -> EncodedBatch<'_> {
        self.batch_len = 0;
        EncodedBatch {
            spans: &self.batch_spans[..0],
            arena: &self.out_arena[..0],
        }
    }

    fn run_encode(
        &mut self,
        force_all: bool,
        force_from: usize,
        high_motion: bool,
    ) -> EncodedBatch<'_> {
        let n = self.work.len();
        if n == 0 {
            return self.empty_batch();
        }
        self.generation = self.generation.wrapping_add(1);
        let job = RawJob {
            generation: self.generation,
            shadow_ptr: self.shadow_fb.as_ptr() as usize,
            shadow_stride: EXT_WIDTH,
            work_ptr: self.work.as_ptr() as usize,
            work_len: n,
            force_from,
            force_all,
            high_motion,
            spans_ptr: self.batch_spans.as_mut_ptr() as usize,
            arena_ptr: self.out_arena.as_mut_ptr() as usize,
        };
        if n >= 32 {
            self.pool.dispatch(job);
            let start = 3 * n / 4;
            // SAFETY: caller side handles its own disjoint 4th chunk.
            unsafe { encode_range(&job, start, n) };
            self.pool.wait_done(3);
        } else {
            // SAFETY: single-threaded path, no worker reads these buffers concurrently.
            unsafe { encode_range(&job, 0, n) };
        }
        for i in 0..n {
            let tile = self.work[i] as usize;
            if tile < NUM_TILES {
                self.lossy_mask[tile] = self.batch_spans[i].codec == CODEC_YCOCG420_RLE;
            }
        }
        self.batch_len = n;
        EncodedBatch {
            spans: &self.batch_spans[..n],
            arena: &self.out_arena[..n * TILE_MAX_ENCODED_BYTES],
        }
    }

    /// Zero-allocation hot path: encode tiles listed in `dirty` (pixels must already be ingested
    /// into the shadow via `ingest_tiles`). May append golden-convergence tiles.
    pub fn encode_dirty(&mut self, dirty: &[u16]) -> EncodedBatch<'_> {
        self.work.clear();
        let mut dirty_bits = [0u64; TILE_WORD_COUNT];
        for &t in dirty {
            let idx = t as usize;
            if idx < NUM_TILES && !get_bits(&dirty_bits, idx) {
                set_bits(&mut dirty_bits, idx);
                self.work.push(t);
            }
        }
        let natural_len = self.work.len();
        let force_all = !self.first_frame_done;
        if natural_len > 0 {
            self.first_frame_done = true;
        }
        let high_motion = natural_len > HIGH_MOTION_DIRTY_THRESHOLD && !force_all;

        if !high_motion && natural_len < 180 {
            let mut added = 0usize;
            for _ in 0..NUM_TILES {
                let idx = self.converge_cursor % NUM_TILES;
                self.converge_cursor = (self.converge_cursor + 1) % NUM_TILES;
                if self.lossy_mask[idx]
                    && !get_bits(&dirty_bits, idx)
                    && self.work.len() < NUM_TILES
                {
                    self.work.push(idx as u16);
                    added += 1;
                    if added >= GOLDEN_CONVERGE_BATCH {
                        break;
                    }
                }
            }
        }
        self.run_encode(force_all, natural_len, high_motion)
    }

    /// Encode the next Golden Lossless Convergence batch into the reusable arena (zero alloc).
    pub fn encode_convergence(&mut self) -> EncodedBatch<'_> {
        self.work.clear();
        for _ in 0..NUM_TILES {
            let idx = self.converge_cursor % NUM_TILES;
            self.converge_cursor = (self.converge_cursor + 1) % NUM_TILES;
            if self.lossy_mask[idx] && self.work.len() < NUM_TILES {
                self.work.push(idx as u16);
                if self.work.len() >= GOLDEN_CONVERGE_BATCH {
                    break;
                }
            }
        }
        if self.work.is_empty() {
            return self.empty_batch();
        }
        self.first_frame_done = true;
        self.run_encode(true, 0, false)
    }

    /// Encode a newly captured `2944x1840` frame (`src_bytes` with `stride` bytes per row).
    /// `is_rgba = true` swaps R and B into canonical `0xFFRRGGBB` (`Xrgb8888`).
    /// Legacy allocating API kept for tests/backward compatibility; production uses `ingest_tiles`
    /// + `encode_dirty` / `encode_convergence`.
    pub fn encode_frame(
        &mut self,
        src_bytes: &[u8],
        width: usize,
        height: usize,
        stride: usize,
        is_rgba: bool,
        damage: &[DamageRect],
    ) -> Vec<EncodedTile> {
        if width != EXT_WIDTH || height != EXT_HEIGHT {
            return Vec::new();
        }
        let Some(need) = (height - 1)
            .checked_mul(stride)
            .and_then(|v| v.checked_add(width * 4))
        else {
            return Vec::new();
        };
        if stride < width * 4 || src_bytes.len() < need {
            return Vec::new();
        }

        let force_all = !self.first_frame_done;
        let mut dirty_bits = [0u64; TILE_WORD_COUNT];
        let any = diff_frame_to_shadow(
            &mut self.shadow_fb,
            src_bytes,
            width,
            height,
            stride,
            is_rgba,
            damage,
            force_all,
            &mut dirty_bits,
        );
        let mut dirty_list = Vec::new();
        if any {
            for idx in 0..NUM_TILES {
                if get_bits(&dirty_bits, idx) {
                    dirty_list.push(idx as u16);
                }
            }
        }
        // Even when no pixels changed, golden convergence tiles may still need polishing.
        let batch = self.encode_dirty(&dirty_list);
        let mut out = Vec::with_capacity(batch.len());
        for (tile_idx, codec, data) in batch.iter() {
            out.push(EncodedTile {
                tile_idx,
                codec,
                data: data.to_vec(),
            });
        }
        out
    }

    /// Generate a pure Golden Lossless Convergence batch when the screen goes idle after fast motion.
    pub fn encode_convergence_tick(&mut self) -> Vec<EncodedTile> {
        let batch = self.encode_convergence();
        let mut out = Vec::with_capacity(batch.len());
        for (tile_idx, codec, data) in batch.iter() {
            if codec == CODEC_QOI_LOSSLESS {
                out.push(EncodedTile {
                    tile_idx,
                    codec,
                    data: data.to_vec(),
                });
            }
        }
        out
    }
}

/// Decode a single tile directly into a `2944x1840` `Xrgb8888` destination framebuffer (strided).
pub fn decode_tile_into_fb(
    tile: &EncodedTile,
    dst_fb: &mut [u32],
) -> Option<(usize, usize, usize, usize)> {
    let idx = tile.tile_idx as usize;
    if idx >= NUM_TILES || dst_fb.len() < EXT_WIDTH * EXT_HEIGHT {
        return None;
    }
    let (x0, y0, tw, th) = tile_geometry(idx);
    let ok = match tile.codec {
        CODEC_QOI_LOSSLESS => {
            qoi_decode_xrgb_strided(&tile.data, dst_fb, EXT_WIDTH, x0, y0, tw, th)
        }
        CODEC_YCOCG420_RLE => {
            ycocg420_decode_xrgb_strided(&tile.data, tw, th, dst_fb, EXT_WIDTH, x0, y0)
        }
        _ => false,
    };
    if !ok {
        return None;
    }
    Some((x0, y0, tw, th))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qoi_xrgb_and_argb_roundtrip_bit_exact() {
        let mut src = Vec::with_capacity(4096);
        let mut rng = 0x9e37_79b9u32;
        for i in 0..4096 {
            if i % 7 < 3 {
                src.push(0xff1e_1e2e);
            } else {
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                src.push(0xff00_0000 | (rng & 0x00ff_ffff));
            }
        }
        let mut enc = Vec::new();
        qoi_encode_xrgb(&src, &mut enc);
        let mut dec = vec![0u32; 4096];
        assert!(qoi_decode_xrgb(&enc, &mut dec));
        assert_eq!(src, dec);

        // ARGB cursor with transparency
        let mut cur_src = Vec::with_capacity(64 * 64);
        for i in 0..(64 * 64) {
            cur_src.push(if i % 5 == 0 { 0x0000_0000 } else { 0xcc33_88ff });
        }
        let mut cur_enc = Vec::new();
        qoi_encode_argb(&cur_src, &mut cur_enc);
        let mut cur_dec = vec![0u32; 64 * 64];
        assert!(qoi_decode_argb(&cur_enc, &mut cur_dec));
        assert_eq!(cur_src, cur_dec);
    }

    #[test]
    fn ycocg420_high_motion_and_golden_lossless_convergence() {
        let mut raw_bytes = vec![0u8; EXT_WIDTH * EXT_HEIGHT * 4];
        let mut rng = 0x1234_5678u32;
        for chunk in raw_bytes.as_chunks_mut::<4>().0 {
            rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
            chunk[0] = (rng & 0xff) as u8;
            chunk[1] = ((rng >> 8) & 0xff) as u8;
            chunk[2] = ((rng >> 16) & 0xff) as u8;
            chunk[3] = 0xff;
        }

        let mut enc = FrameTileEncoder::new();
        let mut viewer_fb = vec![0u32; EXT_WIDTH * EXT_HEIGHT];

        // Frame 0: initial full frame is always forced 100% lossless
        let f0 = enc.encode_frame(&raw_bytes, EXT_WIDTH, EXT_HEIGHT, EXT_WIDTH * 4, false, &[]);
        assert_eq!(f0.len(), NUM_TILES);
        assert!(f0.iter().all(|t| t.codec == CODEC_QOI_LOSSLESS));
        for t in &f0 {
            assert!(decode_tile_into_fb(t, &mut viewer_fb).is_some());
        }

        // Frame 1: mutate all pixels with high-entropy noise -> triggers Tier-1 fast motion mode
        for b in raw_bytes.iter_mut() {
            *b = b.wrapping_mul(3).wrapping_add(17);
        }
        let full_dmg = [DamageRect {
            x: 0,
            y: 0,
            w: EXT_WIDTH as u32,
            h: EXT_HEIGHT as u32,
        }];
        let f1 = enc.encode_frame(
            &raw_bytes,
            EXT_WIDTH,
            EXT_HEIGHT,
            EXT_WIDTH * 4,
            false,
            &full_dmg,
        );
        assert_eq!(f1.len(), NUM_TILES);
        assert!(f1.iter().any(|t| t.codec == CODEC_YCOCG420_RLE));
        assert!(enc.has_pending_lossy_tiles());
        for t in &f1 {
            assert!(decode_tile_into_fb(t, &mut viewer_fb).is_some());
        }

        // Motion pauses -> convergence ticks polish 100% of screen back to bit-exact 4:4:4 lossless!
        for _ in 0..8 {
            if !enc.has_pending_lossy_tiles() {
                break;
            }
            let polish = enc.encode_convergence_tick();
            for t in &polish {
                assert_eq!(t.codec, CODEC_QOI_LOSSLESS);
                assert!(decode_tile_into_fb(t, &mut viewer_fb).is_some());
            }
        }
        assert!(!enc.has_pending_lossy_tiles());
        assert_eq!(viewer_fb, enc.shadow_fb);
    }

    #[test]
    fn damage_rects_cap_at_64_before_full_scan_fold() {
        let rect = DamageRect {
            x: 0,
            y: 0,
            w: 8,
            h: 8,
        };
        assert!(damage_requires_full_scan(&[], false));
        assert!(damage_requires_full_scan(&vec![rect; 65], false));
        assert!(!damage_requires_full_scan(&vec![rect; 64], false));
        assert!(damage_requires_full_scan(&[rect], true));
    }

    #[test]
    fn diff_frame_scans_only_changed_tiles_and_row_major_fallback() {
        let mut shadow = vec![0u32; EXT_WIDTH * EXT_HEIGHT];
        let mut src = vec![0u8; EXT_WIDTH * EXT_HEIGHT * 4];
        // BGRx: write a non-black pattern into a few pixels.
        let set_px = |src: &mut [u8], x: usize, y: usize, r: u8, g: u8, b: u8| {
            let off = (y * EXT_WIDTH + x) * 4;
            src[off] = b;
            src[off + 1] = g;
            src[off + 2] = r;
            src[off + 3] = 0xff;
        };
        set_px(&mut src, 5, 7, 0x11, 0x22, 0x33);
        let mut bits = [0u64; TILE_WORD_COUNT];
        assert!(diff_frame_to_shadow(
            &mut shadow,
            &src,
            EXT_WIDTH,
            EXT_HEIGHT,
            EXT_WIDTH * 4,
            false,
            &[],
            true,
            &mut bits
        ));
        assert!(bits.iter().all(|&w| w != 0));
        assert_eq!(shadow[7 * EXT_WIDTH + 5], 0xff11_2233);

        // Identical frame, full damage: no tile dirty (row-major path).
        let full = [DamageRect {
            x: 0,
            y: 0,
            w: EXT_WIDTH as u32,
            h: EXT_HEIGHT as u32,
        }];
        bits = [0u64; TILE_WORD_COUNT];
        assert!(!diff_frame_to_shadow(
            &mut shadow,
            &src,
            EXT_WIDTH,
            EXT_HEIGHT,
            EXT_WIDTH * 4,
            false,
            &full,
            false,
            &mut bits
        ));
        assert!(bits.iter().all(|&w| w == 0));

        // Change one pixel in tile (3, 1) => only that tile bit set.
        set_px(&mut src, 3 * TILE_SIZE + 10, TILE_SIZE + 12, 0x44, 0x55, 0x66);
        let dmg = [DamageRect {
            x: (3 * TILE_SIZE) as i32,
            y: TILE_SIZE as i32,
            w: TILE_SIZE as u32,
            h: TILE_SIZE as u32,
        }];
        assert!(diff_frame_to_shadow(
            &mut shadow,
            &src,
            EXT_WIDTH,
            EXT_HEIGHT,
            EXT_WIDTH * 4,
            false,
            &dmg,
            false,
            &mut bits
        ));
        assert!(get_bits(&bits, TILES_X + 3));
        assert_eq!(bits.iter().map(|w| w.count_ones()).sum::<u32>(), 1);
        assert_eq!(
            shadow[(TILE_SIZE + 12) * EXT_WIDTH + 3 * TILE_SIZE + 10],
            0xff44_5566
        );
    }

    #[test]
    fn strided_qoi_matches_packed_encoder_and_roundtrips() {
        let mut shadow = vec![0xff00_0000u32; EXT_WIDTH * EXT_HEIGHT];
        let mut rng = 0xdead_beefu32;
        for (i, px) in shadow.iter_mut().enumerate() {
            if i % TILE_SIZE == 63 {
                continue;
            }
            rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
            *px = 0xff00_0000 | (rng & 0x00ff_ffff);
        }
        let (x0, y0, tw, th) = tile_geometry(TILES_X + 4);
        let mut packed = Vec::with_capacity(TILE_MAX_ENCODED_BYTES);
        let mut tile_px = Vec::with_capacity(tw * th);
        for ry in 0..th {
            let off = (y0 + ry) * EXT_WIDTH + x0;
            tile_px.extend_from_slice(&shadow[off..off + tw]);
        }
        qoi_encode_xrgb(&tile_px, &mut packed);
        let mut scratch = [0u8; TILE_MAX_ENCODED_BYTES];
        let len =
            qoi_encode_xrgb_strided(&shadow, EXT_WIDTH, x0, y0, tw, th, &mut scratch).unwrap();
        assert_eq!(&scratch[..len], &packed[..]);

        let mut dst = vec![0u32; EXT_WIDTH * EXT_HEIGHT];
        assert!(qoi_decode_xrgb_strided(
            &scratch[..len],
            &mut dst,
            EXT_WIDTH,
            x0,
            y0,
            tw,
            th
        ));
        for ry in 0..th {
            let off = (y0 + ry) * EXT_WIDTH + x0;
            assert_eq!(&dst[off..off + tw], &shadow[off..off + tw]);
        }
    }

    #[test]
    fn codec_rejects_overflow_stride_and_bad_ycocg_bounds_without_panic() {
        let mut enc = FrameTileEncoder::new();
        let empty: [u8; 0] = [];
        assert!(enc
            .encode_frame(&empty, EXT_WIDTH, EXT_HEIGHT, usize::MAX / 1000, false, &[])
            .is_empty());
        assert!(enc
            .encode_frame(&empty, EXT_WIDTH, EXT_HEIGHT, EXT_WIDTH * 4 - 4, false, &[])
            .is_empty());
        let mut out = vec![0u128 as u32; 2];
        assert!(!ycocg420_decode_xrgb(&[], 3, 3, &mut out));
        assert!(!ycocg420_decode_xrgb(&[], 66, 64, &mut vec![0u32; 66 * 64]));
        let mut v = Vec::new();
        ycocg420_encode_xrgb(&[], 0, 0, &mut v);
        assert!(v.is_empty());
    }

    #[test]
    fn zero_alloc_dirty_pipeline_matches_legacy_bit_exact() {
        let mut raw = vec![0u8; EXT_WIDTH * EXT_HEIGHT * 4];
        let mut rng = 0x1357_9bdfu32;
        for chunk in raw.as_chunks_mut::<4>().0 {
            rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
            chunk[0] = (rng & 0xff) as u8;
            chunk[1] = ((rng >> 8) & 0xff) as u8;
            chunk[2] = ((rng >> 16) & 0xff) as u8;
            chunk[3] = 0xff;
        }
        let mut legacy = FrameTileEncoder::new();
        let legacy_frame =
            legacy.encode_frame(&raw, EXT_WIDTH, EXT_HEIGHT, EXT_WIDTH * 4, false, &[]);
        assert_eq!(legacy_frame.len(), NUM_TILES);

        let mut enc = FrameTileEncoder::new();
        let mut mb_shadow = vec![0u32; EXT_WIDTH * EXT_HEIGHT];
        let mut dirty_bits = [0u64; TILE_WORD_COUNT];
        assert!(diff_frame_to_shadow(
            &mut mb_shadow,
            &raw,
            EXT_WIDTH,
            EXT_HEIGHT,
            EXT_WIDTH * 4,
            false,
            &[],
            true,
            &mut dirty_bits
        ));
        let mut dirty = Vec::new();
        for i in 0..NUM_TILES {
            if get_bits(&dirty_bits, i) {
                dirty.push(i as u16);
            }
        }
        enc.ingest_tiles(&mb_shadow, &dirty);
        let batch = enc.encode_dirty(&dirty);
        assert_eq!(batch.len(), legacy_frame.len());
        for ((tile_idx, codec, data), legacy_tile) in batch.iter().zip(legacy_frame.iter()) {
            assert_eq!(tile_idx, legacy_tile.tile_idx);
            assert_eq!(codec, legacy_tile.codec);
            assert_eq!(data, &legacy_tile.data[..]);
        }
    }
}
