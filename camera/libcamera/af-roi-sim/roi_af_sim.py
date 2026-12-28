#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Offline synthetic test for the 0007 movable-AF-window tap-to-focus logic.

The script models the softisp 16x12 focus statistics grid (as patched by
0007), the IPA FocusFoM computation for AfMetering/AfWindows, and the
SimpleAutoFocus contrast scan state machine from 0006/0007.

A synthetic image sequence is generated for lens positions 0..1023 with two
bright patterns:
  * an in-centre distractor whose sharpest focus is at position 180,
  * an off-axis bright spot whose sharpest focus is at position 600.
Blur grows linearly with defocus.  The default AF window (centre half) locks
on the centre pattern; a tap/tap-to-focus AfWindows rectangle around the
off-axis spot restarts the scan and converges to the off-axis peak.

The model is deterministic (no randomness).
"""

from __future__ import annotations

import argparse
import json
import math
import os
import sys

import numpy as np
from PIL import Image, ImageDraw, ImageFilter

HERE = os.path.dirname(os.path.abspath(__file__))

# ---------------------------------------------------------------------------
# Constants matching src/libcamera/pipeline/simple/autofocus.cpp (0006/0007)
# ---------------------------------------------------------------------------
FOCUS_MIN = 0
FOCUS_MAX = 1023
K_COARSE_POINTS = 9
K_SETTLE_FRAMES = 3
K_WARMUP_STATS = 3
K_DISTURB_PERCENT = 15
K_STABLE_PERCENT = 6
K_STABLE_COUNT = 2
K_SETTLED_PERCENT = 6
AF_MODE_AUTO = 1
AF_MODE_CONTINUOUS = 2
AF_MODE_MANUAL = 0
AF_STATE_IDLE = 0
AF_STATE_SCANNING = 1
AF_STATE_FOCUSED = 2
AF_STATE_FAILED = 3

# Softisp stats grid from 0007
FOCUS_GRID_COLS = 16
FOCUS_GRID_ROWS = 12

# Synthetic scene geometry (normalised coordinates)
WIDTH, HEIGHT = 128, 96
PEAK_CENTER = 180
PEAK_OFFAXIS = 600
SPOT_RADIUS = 6
BLUR_SCALE = 0.035


def render_scene(lens_position: int) -> np.ndarray:
    """Render one synthetic frame for a lens position (uint8 grayscale)."""
    canvas = Image.new("L", (WIDTH, HEIGHT), 20)

    # In-centre distractor pattern (small checker/cross) at (0.45, 0.5)
    def blur_for(peak):
        sigma = abs(lens_position - peak) * BLUR_SCALE
        return min(40.0, max(0.0, sigma))

    for (cx_n, cy_n, peak, base) in (
        (0.45, 0.50, PEAK_CENTER, 235),
        (0.82, 0.38, PEAK_OFFAXIS, 255),
    ):
        layer = Image.new("L", (WIDTH, HEIGHT), 0)
        draw = ImageDraw.Draw(layer)
        cx, cy = int(cx_n * WIDTH), int(cy_n * HEIGHT)
        # Ring + bright core gives edges at several orientations.
        for r in range(SPOT_RADIUS, 0, -2):
            draw.ellipse(
                [cx - r, cy - r, cx + r, cy + r],
                fill=255 if (r // 2) % 2 == 0 else 120,
            )
        sigma = blur_for(peak)
        if sigma > 0:
            layer = layer.filter(ImageFilter.GaussianBlur(radius=sigma))
        arr = np.asarray(layer, dtype=np.uint16)
        base_arr = np.asarray(canvas, dtype=np.uint16)
        canvas = Image.fromarray(np.clip(base_arr + arr * base // 255, 0, 255).astype(np.uint8))
    return np.asarray(canvas, dtype=np.uint8)


def stats_grid(gray: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    """Vectorised port of swstats_cpu.cpp focus accumulation (0007).

    Samples the same positions as the BGGR8 stats path (x = 0,4,.. reading
    x+1; y blocks of 2 rows) and buckets horizontal luminance gradients and
    luminance into the 16x12 focus grid.
    """
    h, w = gray.shape
    samples = gray[1::2, 1::4].astype(np.int64)  # rows 1,3,... cols 1,5,...
    ys = np.arange(0, h - 1, 2)
    xs = np.arange(0, w, 4)
    row_idx = np.minimum((ys * FOCUS_GRID_ROWS) // h, FOCUS_GRID_ROWS - 1)
    col_idx = np.minimum((xs * FOCUS_GRID_COLS) // w, FOCUS_GRID_COLS - 1)
    cells = FOCUS_GRID_ROWS * FOCUS_GRID_COLS

    # luminance sum per cell (each sample contributes once).
    cell_ids = row_idx[:, None] * FOCUS_GRID_COLS + col_idx[None, :]
    luma_sum = np.bincount(
        cell_ids.reshape(-1), weights=samples.reshape(-1), minlength=cells
    )

    # Horizontal gradients only when both samples fall in the same focus col.
    same_cell = (col_idx[1:] == col_idx[:-1])[None, :]
    diff = np.abs(np.diff(samples, axis=1)) * same_cell
    grad_cell = (
        row_idx[:, None] * FOCUS_GRID_COLS + col_idx[1:][None, :]
    )
    grad_sum = np.bincount(
        grad_cell.reshape(-1), weights=diff.reshape(-1), minlength=cells
    )

    return grad_sum.reshape(FOCUS_GRID_ROWS, FOCUS_GRID_COLS), luma_sum.reshape(
        FOCUS_GRID_ROWS, FOCUS_GRID_COLS
    )


def roi_cells(image_size, window) -> tuple[int, int, int, int]:
    """Mirror IPASoftIsp::calculateFocusFoM cell selection from softisp.cpp."""
    w, h = image_size
    if window is None:
        x0, x1, y0, y1 = 0.25, 0.75, 0.25, 0.75
    else:
        wx, wy, ww, wh = window
        x0 = min(1.0, max(0.0, wx / w))
        y0 = min(1.0, max(0.0, wy / h))
        x1 = min(1.0, max(0.0, (wx + ww) / w))
        y1 = min(1.0, max(0.0, (wy + wh) / h))
        if x1 <= x0 or y1 <= y0:
            x0, x1, y0, y1 = 0.25, 0.75, 0.25, 0.75
    col0 = min(FOCUS_GRID_COLS - 1, int(x0 * FOCUS_GRID_COLS))
    row0 = min(FOCUS_GRID_ROWS - 1, int(y0 * FOCUS_GRID_ROWS))
    col1 = min(FOCUS_GRID_COLS, max(col0 + 1, math.ceil(x1 * FOCUS_GRID_COLS)))
    row1 = min(FOCUS_GRID_ROWS, max(row0 + 1, math.ceil(y1 * FOCUS_GRID_ROWS)))
    return col0, col1, row0, row1


def focus_fom(grad: np.ndarray, luma: np.ndarray, window) -> int:
    col0, col1, row0, row1 = roi_cells((WIDTH, HEIGHT), window)
    g = int(grad[row0:row1, col0:col1].sum())
    l = int(luma[row0:row1, col0:col1].sum())
    if l == 0:
        return -1
    return min((g * 100000) // l, 2**31 - 1)


# ---------------------------------------------------------------------------
# State machine port (autofocus.cpp 0006 + 0007 ROI handling)
# ---------------------------------------------------------------------------


class SimAutoFocus:
    def __init__(self):
        self.lens = FOCUS_MIN
        self.min = FOCUS_MIN
        self.max = FOCUS_MAX
        self.position = 0
        self.mode = AF_MODE_CONTINUOUS
        self.state = AF_STATE_IDLE
        self.phase = "Idle"
        self.last_frame = 0
        self.move_frame = 0
        self.warmup = 0
        self.targets = []
        self.target = 0
        self.best_position = self.position
        self.best_fom = 0
        self.locked_fom = 0
        self.last_fom = 0
        self.low_count = 0
        self.disturbed = False
        self.focus_window = None
        self.window_active = False
        self.moves = []

    def move_to(self, pos: int):
        pos = max(self.min, min(self.max, pos))
        self.lens = pos
        self.position = pos
        self.move_frame = self.last_frame
        self.moves.append((self.last_frame, pos))

    def start(self):
        self.last_frame = 0
        self.move_frame = 0
        self.low_count = 0
        self.move_to(self.position)
        if self.mode == AF_MODE_CONTINUOUS:
            self.phase = "Warmup"
            self.warmup = 0
            self.state = AF_STATE_SCANNING
        else:
            self.phase = "Idle"
            self.state = AF_STATE_IDLE

    def start_scan(self):
        self.targets = [
            self.min
            + int((self.max - self.min) * i / (K_COARSE_POINTS - 1))
            for i in range(K_COARSE_POINTS)
        ]
        self.target = 0
        self.best_fom = -1
        self.best_position = self.position
        self.low_count = 0
        self.phase = "Coarse"
        self.state = AF_STATE_SCANNING
        self.move_to(self.targets[0])

    def next_target(self):
        self.target += 1
        if self.target < len(self.targets):
            self.move_to(self.targets[self.target])
            return
        if self.phase == "Coarse":
            step = (self.max - self.min) // (K_COARSE_POINTS - 1)
            centre = self.best_position
            self.targets = []
            for offset in (-3, -2, -1, 1, 2, 3):
                p = centre + offset * step // 4
                if self.min <= p <= self.max:
                    self.targets.append(p)
            self.phase = "Fine"
            self.target = 0
            if self.targets:
                self.move_to(self.targets[0])
                return
        self.finish_scan()

    def finish_scan(self):
        self.move_to(self.best_position)
        self.phase = "Verify"

    @staticmethod
    def differs(value, reference, percent):
        return abs(int(value) - reference) * 100 > abs(reference) * percent

    def process(self, frame: int, fom):
        self.last_frame = max(self.last_frame, frame)
        if fom is None or fom < 0 or self.phase == "Idle":
            return
        if frame < self.move_frame + K_SETTLE_FRAMES:
            return
        if self.phase == "Warmup":
            self.warmup += 1
            if self.warmup >= K_WARMUP_STATS:
                self.start_scan()
        elif self.phase in ("Coarse", "Fine"):
            if fom > self.best_fom:
                self.best_fom = fom
                self.best_position = self.position
            self.next_target()
        elif self.phase == "Verify":
            self.locked_fom = fom
            self.low_count = 0
            self.disturbed = False
            self.state = AF_STATE_FOCUSED if self.best_fom > 0 else AF_STATE_FAILED
            self.phase = "Locked" if self.mode == AF_MODE_CONTINUOUS else "Idle"
        elif self.phase == "Locked":
            if not self.disturbed:
                if self.differs(fom, self.locked_fom, K_DISTURB_PERCENT):
                    self.disturbed = True
                    self.low_count = 0
                else:
                    self.locked_fom = (self.locked_fom * 7 + fom) // 8
                self.last_fom = fom
                return
            if self.differs(fom, self.last_fom, K_STABLE_PERCENT):
                self.low_count = 0
            else:
                self.low_count += 1
            self.last_fom = fom
            if self.low_count >= K_STABLE_COUNT:
                self.disturbed = False
                if self.differs(fom, self.locked_fom, K_SETTLED_PERCENT):
                    self.start_scan()
                else:
                    self.locked_fom = fom

    def queue_request(self, controls: dict) -> bool:
        mode = controls.get("AfMode")
        if mode is not None and mode != self.mode:
            self.mode = mode
            if self.mode == AF_MODE_CONTINUOUS:
                self.start_scan()
            else:
                self.phase = "Idle"
                self.state = AF_STATE_IDLE

        trigger = controls.get("AfTrigger")
        if trigger is not None and self.mode == AF_MODE_AUTO:
            if trigger == 0:  # Start
                self.start_scan()
            elif trigger == 1:  # Cancel
                self.phase = "Idle"
                self.state = AF_STATE_IDLE

        roi_changed = False
        metering = controls.get("AfMetering")
        if metering is not None and metering == 0 and self.window_active:
            self.focus_window = None
            self.window_active = False
            roi_changed = True
        windows = controls.get("AfWindows")
        if windows is not None:
            selected = None
            for rect in windows:
                if rect[2] > 0 and rect[3] > 0:
                    selected = rect
                    break
            if selected is not None:
                if not self.window_active or selected != self.focus_window:
                    self.focus_window = selected
                    self.window_active = True
                    roi_changed = True
            elif self.window_active:
                self.focus_window = None
                self.window_active = False
                roi_changed = True
        if roi_changed and self.mode != AF_MODE_MANUAL:
            self.start_scan()
        return roi_changed


class SequenceSim:
    """Pre-renders the 0..1023 focus sequence and its FoM lookup tables."""

    def __init__(self):
        self.frames = []
        self.grids = []
        for z in range(FOCUS_MAX + 1):
            frame = render_scene(z)
            self.frames.append(frame)
            self.grids.append(stats_grid(frame))
        self._fom_cache = {}

    def fom(self, lens_pos: int, window) -> int:
        key = (lens_pos, None if window is None else tuple(window))
        if key not in self._fom_cache:
            grad, luma = self.grids[lens_pos]
            self._fom_cache[key] = focus_fom(grad, luma, window)
        return self._fom_cache[key]

    def curve(self, window) -> np.ndarray:
        return np.array([self.fom(z, window) for z in range(FOCUS_MAX + 1)])

    def peak(self, window) -> int:
        return int(np.argmax(self.curve(window)))


# ---------------------------------------------------------------------------
# Test driver
# ---------------------------------------------------------------------------


def run_simulation(sequence: SequenceSim, verbose: bool = True) -> dict:
    off_axis_window = [
        (int(0.72 * WIDTH), int(0.26 * HEIGHT),
         int(0.20 * WIDTH), int(0.24 * HEIGHT))
    ]
    off_roi = off_axis_window[0]
    center_curve = sequence.curve(None)
    off_curve = sequence.curve(off_roi)
    center_peak = int(np.argmax(center_curve))
    off_peak = int(np.argmax(off_curve))

    def drive(af: SimAutoFocus, sequence: SequenceSim, max_frames=2000):
        frame = af.last_frame
        steps = 0
        while af.phase not in ("Locked", "Idle") or af.state != AF_STATE_FOCUSED:
            frame += 4  # stats cadence: every 4th frame
            fom = sequence.fom(af.lens, af.focus_window if af.window_active else None)
            af.process(frame, fom)
            steps += 1
            if steps > max_frames:
                raise RuntimeError(f"AF state machine did not finish: {af.phase}")
        return frame, steps

    # Phase 1: continuous default acquisition -> centre pattern peak.
    af = SimAutoFocus()
    af.start()
    frame, steps = drive(af, sequence)
    default_locked = {
        "position": af.position,
        "locked_fom": af.locked_fom,
        "peak_fom": int(center_curve.max()),
        "steps": steps,
        "frame": frame,
        "expected_peak_center": center_peak,
        "position_error": abs(af.position - center_peak),
    }

    # Phase 2: tap-to-focus AfWindows around the off-axis bright spot.
    roi_changed = af.queue_request(
        {"AfMetering": 1, "AfWindows": off_axis_window}
    )
    frame, steps = drive(af, sequence)
    tap_locked = {
        "roi_changed_triggered_scan": roi_changed,
        "position": af.position,
        "locked_fom": af.locked_fom,
        "peak_fom": int(off_curve.max()),
        "steps": steps,
        "frame": frame,
        "expected_peak_offaxis": off_peak,
        "position_error": abs(af.position - off_peak),
        "window": list(off_roi),
    }

    # Phase 3: ROI switch back to the centre removes the window and rescans.
    af2 = SimAutoFocus()
    af2.start()
    drive(af2, sequence)
    roi_changed2 = af2.queue_request(
        {"AfMetering": 1, "AfWindows": off_axis_window}
    )
    drive(af2, sequence)
    off_pos = af2.position
    roi_changed3 = af2.queue_request(
        {"AfMetering": 0, "AfWindows": [(0, 0, 0, 0)]}
    )
    frame, steps = drive(af2, sequence)
    reset_locked = {
        "first_roi_change": roi_changed2,
        "reset_roi_change": roi_changed3,
        "off_axis_position": off_pos,
        "back_to_center_position": af2.position,
        "center_peak": center_peak,
        "position_error": abs(af2.position - center_peak),
    }

    # Phase 4: Auto mode + AfTrigger after setting the ROI.
    af3 = SimAutoFocus()
    af3.mode = AF_MODE_MANUAL
    af3.queue_request({"AfMode": AF_MODE_AUTO})
    af3.queue_request({"AfMetering": 1, "AfWindows": off_axis_window})
    # AfWindows alone already starts the scan in Auto mode; now trigger too.
    af3.queue_request({"AfMode": AF_MODE_AUTO, "AfTrigger": 0})
    frame, steps = drive(af3, sequence)
    auto_locked = {
        "position": af3.position,
        "expected_peak_offaxis": off_peak,
        "position_error": abs(af3.position - off_peak),
        "state": af3.state,
    }

    result = {
        "image_size": [WIDTH, HEIGHT],
        "focus_grid": [FOCUS_GRID_ROWS, FOCUS_GRID_COLS],
        "scene": {
            "peak_center": PEAK_CENTER,
            "peak_offaxis": PEAK_OFFAXIS,
            "blur_scale": BLUR_SCALE,
        },
        "fom_curves": {
            "center_roi_argmax": center_peak,
            "center_roi_max": int(center_curve.max()),
            "offaxis_roi_argmax": off_peak,
            "offaxis_roi_max": int(off_curve.max()),
        },
        "default_acquisition": default_locked,
        "tap_to_focus_offaxis": tap_locked,
        "roi_reset_to_center": reset_locked,
        "auto_mode_trigger": auto_locked,
        "checks": {
            "center_roi_peaks_at_centre_pattern": abs(center_peak - PEAK_CENTER) <= 25,
            "offaxis_roi_peaks_at_offaxis_spot": abs(off_peak - PEAK_OFFAXIS) <= 25,
            "roi_peaks_distinct": abs(off_peak - center_peak) > 200,
            "default_scan_converged": abs(af.position - center_peak) <= 32
            if False
            else default_locked["position_error"] <= 32,
            "default_locked_fom_near_peak": default_locked["locked_fom"]
            >= 0.90 * default_locked["peak_fom"],
            "tap_roi_change_detected": tap_locked["roi_changed_triggered_scan"],
            "tap_scan_converged_to_offaxis": tap_locked["position_error"] <= 32,
            "tap_locked_fom_near_peak": tap_locked["locked_fom"]
            >= 0.90 * tap_locked["peak_fom"],
            "roi_reset_rescans": reset_locked["reset_roi_change"],
            "reset_converged_to_center": reset_locked["position_error"] <= 32,
            "auto_trigger_converged_to_offaxis": auto_locked["position_error"] <= 32,
            "auto_state_focused": auto_locked["state"] == AF_STATE_FOCUSED,
        },
    }
    return result


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", default=".")
    ap.add_argument("--no-frames", action="store_true",
                    help="skip saving the raw synthetic frame stack")
    args = ap.parse_args(argv)
    os.makedirs(args.out, exist_ok=True)

    seq = SequenceSim()
    result = run_simulation(seq)
    print(json.dumps(result, indent=2, sort_keys=True))

    with open(os.path.join(args.out, "af-roi-sim.json"), "w", encoding="utf-8") as fh:
        json.dump(result, fh, indent=2, sort_keys=True)
        fh.write("\n")
    if not args.no_frames:
        # Save a compressed .npz sequence (uint8) as evidence of the offline
        # synthetic defocus/off-axis bright spot sequence.
        np.savez_compressed(
            os.path.join(args.out, "af-roi-frames.npz"),
            frames=np.stack(seq.frames[::4], axis=0),
            positions=np.arange(0, FOCUS_MAX + 1, 4),
        )
    failed = [k for k, v in result["checks"].items() if not v]
    print(f"checks: {len(result['checks']) - len(failed)}/{len(result['checks'])} passed")
    if failed:
        print("FAILED:", failed)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
