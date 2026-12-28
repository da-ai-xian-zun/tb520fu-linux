# SPDX-License-Identifier: MIT
"""Offline ROI autofocus convergence tests on synthetic defocus sequences."""

import os
import sys

import pytest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import roi_af_sim as sim


@pytest.fixture(scope="module")
def sequence():
    return sim.SequenceSim()


def test_focus_grid_and_roi_cell_selection():
    # 16x12 grid; default ROI is the centre half (rows 3..8, cols 4..11).
    col0, col1, row0, row1 = sim.roi_cells((160, 120), None)
    assert (col0, col1) == (4, 12)
    assert (row0, row1) == (3, 9)
    # A window in the top-right quadrant maps to the corresponding cells.
    col0, col1, row0, row1 = sim.roi_cells((160, 120), (120, 10, 32, 30))
    assert col0 >= 10 and row0 >= 1 and col1 <= 16 and row1 <= 12
    # Zero/out-of-range window falls back to the centre half.
    col0, col1, row0, row1 = sim.roi_cells((160, 120), (0, 0, 0, 0))
    assert (col0, col1, row0, row1) == (4, 12, 3, 9)


def test_roi_peak_separation(sequence):
    center_curve = sequence.curve(None)
    off_curve = sequence.curve(
        (int(0.72 * sim.WIDTH), int(0.26 * sim.HEIGHT),
         int(0.20 * sim.WIDTH), int(0.24 * sim.HEIGHT))
    )
    center_peak = int(center_curve.argmax())
    off_peak = int(off_curve.argmax())
    # The default window sees the centre pattern (nominal 180);
    # the movable AfWindows ROI sees the off-axis spot (nominal 600).
    assert abs(center_peak - sim.PEAK_CENTER) <= 25
    assert abs(off_peak - sim.PEAK_OFFAXIS) <= 25
    assert abs(off_peak - center_peak) > 200
    # Each curve is single-peaked enough for the coarse scan.
    assert center_curve.min() > 0 and off_curve.min() > 0
    assert center_peak != off_peak


def test_state_machine_convergence_and_tap_focus(sequence):
    result = sim.run_simulation(sequence)
    for name, ok in result["checks"].items():
        assert ok, f"failed check {name}"
    # Recorded convergence details.
    assert result["default_acquisition"]["position_error"] <= 32
    assert result["tap_to_focus_offaxis"]["position_error"] <= 32
    assert result["tap_to_focus_offaxis"]["roi_changed_triggered_scan"]
    assert result["tap_to_focus_offaxis"]["locked_fom"] >= 0.9 * result[
        "tap_to_focus_offaxis"
    ]["peak_fom"]
    assert result["auto_mode_trigger"]["state"] == sim.AF_STATE_FOCUSED
    assert result["roi_reset_to_center"]["reset_roi_change"]


def test_python_constants_match_cpp_patch():
    patch_dir = os.path.dirname(HERE)
    patch7 = os.path.join(
        patch_dir,
        "0007-pipeline-simple-Add-AF-window-tap-to-focus-and-sensor-delays.patch",
    )
    patch6 = os.path.join(patch_dir, "0006-pipeline-simple-Add-contrast-detect-autofocus.patch")
    if not os.path.exists(patch7):
        pytest.skip("0007 patch not generated yet")
    text7 = open(patch7, encoding="utf-8").read()
    text6 = open(patch6, encoding="utf-8").read() if os.path.exists(patch6) else ""
    # 0006 defines the scan constants; 0007 adds the focus grid and ROI logic.
    for token in (
        "kCoarsePoints = 9",
        "kSettleFrames = 3",
        "kWarmupStats = 3",
        "kDisturbPercent = 15",
        "kStablePercent = 6",
        "kStableCount = 2",
        "kSettledPercent = 6",
    ):
        assert token in text6 or token in text7, token
    for token in (
        "kFocusGridCols = 16",
        "kFocusGridRows = 12",
        "AfMeteringWindows",
        "AfWindows",
    ):
        assert token in text7, token
    # Sensor delay entries present for all three sensors.
    for sensor in ("gc13a0", "gc13a2", "sc202cs"):
        assert f'"{sensor}"' in text7
