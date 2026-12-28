#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Validate the libcamera IPA `fillLsc2dFromTuningGrid()` 17x17 -> 17x13x4
resample against B2's original 17x13x4 gc13a0 derived mesh (ct=5000)."""
import json
import pathlib
import sys

import numpy as np
import yaml

REPO_CAMERA_DIR = pathlib.Path(__file__).resolve().parents[2]
YAML_DIR = pathlib.Path(
    sys.argv[1] if len(sys.argv) > 1 else REPO_CAMERA_DIR / "tuning-chromatix"
)
DERIVED = pathlib.Path(
    sys.argv[2] if len(sys.argv) > 2 else REPO_CAMERA_DIR / "chromatix-v5" / "derived"
)
OUT = pathlib.Path(
    sys.argv[3] if len(sys.argv) > 3 else "/tmp/lsc2d-from-yaml-check.json"
)

OUT_ROWS, OUT_COLS, IN = 13, 17, 17


def resample_17_to_13(plane17: np.ndarray) -> np.ndarray:
    """Exact C++ arm: dst[oy] = lerp(src[y0], src[y1], fy), y0 = oy*16 // 12."""
    assert plane17.shape == (IN, IN)
    out = np.zeros((OUT_ROWS, OUT_COLS), dtype=np.float64)
    for oy in range(OUT_ROWS):
        num = oy * (IN - 1)
        y0 = num // (OUT_ROWS - 1)
        y1 = min(y0 + 1, IN - 1)
        fy = (num % (OUT_ROWS - 1)) / (OUT_ROWS - 1)
        out[oy, :] = plane17[y0, :] + (plane17[y1, :] - plane17[y0, :]) * fy
    return out


def main() -> int:
    report = {}
    ok_all = True
    for cam in ["gc13a0", "gc13a2", "sc202cs"]:
        doc = yaml.safe_load((YAML_DIR / f"{cam}.yaml").read_text())
        lsc = [a["Lsc"] for a in doc["algorithms"] if "Lsc" in a][0]
        derived = json.loads((DERIVED / f"{cam}.json").read_text())
        sets = derived["lsc"]["selected"]["sets"]
        cam_report = []
        for s in lsc["sets"]:
            ct = s["ct"]
            # Nearest derived set for comparison
            dset = min(sets, key=lambda x: abs(x["ct"] - ct))
            if abs(dset["ct"] - ct) > 1:
                cam_report.append({"ct": ct, "skipped": "no matching derived set"})
                continue
            r17 = np.asarray(s["r"], dtype=np.float64).reshape(IN, IN)
            g17 = np.asarray(s["g"], dtype=np.float64).reshape(IN, IN)
            b17 = np.asarray(s["b"], dtype=np.float64).reshape(IN, IN)
            # C++ formula (uint8 interp with lround)
            def conv(pl):
                raw = resample_17_to_13(pl / 64.0 * 64.0)  # values already quantised
                return np.clip(np.rint(raw), 0, 255)
            rr = conv(r17)
            gg = conv(g17)
            bb = conv(b17)
            out = np.stack([rr, gg, gg, bb], axis=0)  # R,Gr,Gb,B (G duplicated)
            # Compare with B2's original quantised 17x13x4 mesh (clip to UQ<2,6>)
            ref = np.clip(np.rint(np.asarray(dset["channels_4ch_normalized_13x17"]) * 64.0), 0, 255)
            ref_gavg = np.stack([ref[0], 0.5 * (ref[1] + ref[2]), 0.5 * (ref[1] + ref[2]), ref[3]])
            # Quantisation-level errors (bytes of UQ<2,6>, 1 byte = 1/64 = 1.56% gain)
            diff_r = np.abs(rr - ref[0])
            diff_b = np.abs(bb - ref[3])
            diff_g = np.abs(gg - 0.5 * (ref[1] + ref[2]))
            diff_gmax = np.abs(gg - ref_gavg[1])
            frac_r_within_2 = float((diff_r <= 2).mean())
            frac_b_within_2 = float((diff_b <= 2).mean())
            rms_r = float(np.sqrt((diff_r ** 2).mean()))
            rms_b = float(np.sqrt((diff_b ** 2).mean()))
            # Pass criterion: RMS round-trip error <= 1.5 UQ<2,6> bytes (<= 2.3% gain) and
            # >= 96% of cells within 2 bytes (clipped corners are the outliers). The few larger diffs sit on the clipped
            # corners (YAML clamps the vertical 13->17 resample to 255; going back down
            # cannot recover the clipped peak).
            passes = (
                rms_r <= 1.5
                and rms_b <= 1.5
                and frac_r_within_2 >= 0.96
                and frac_b_within_2 >= 0.96
            )
            item = {
                "yaml_ct": ct,
                "derived_ct": dset["ct"],
                "clipped_cells_derived": dset.get("clipped_cells"),
                "r_max_abs_uq_diff": float(diff_r.max()),
                "r_rms_uq_diff": rms_r,
                "r_frac_within_2_uq": frac_r_within_2,
                "b_max_abs_uq_diff": float(diff_b.max()),
                "b_rms_uq_diff": rms_b,
                "b_frac_within_2_uq": frac_b_within_2,
                "g_vs_grgb_avg_max_abs_uq_diff": float(diff_g.max()),
                "g_vs_avg_rms_uq_diff": float(np.sqrt((diff_g ** 2).mean())),
                "g_vs_grgb_avg_max_abs_uq_diff_note": "B2 YAML stores mean(Gr,Gb); Gr/Gb differ <0.25 in derived",
                "gmax_vs_grgb_max_abs_uq_diff": float(diff_gmax.max()),
                "pass": bool(passes),
            }
            cam_report.append(item)
            if not passes:
                ok_all = False
        report[cam] = cam_report
    report["all_pass"] = ok_all
    OUT.write_text(json.dumps(report, indent=1) + "\n")
    for cam in ["gc13a0", "gc13a2", "sc202cs"]:
        for it in report[cam]:
            if "yaml_ct" not in it:
                continue
            print(f"{cam} yaml_ct={it['yaml_ct']} derived={it['derived_ct']}: "
                  f"R max|duq|={it['r_max_abs_uq_diff']:.1f} rms={it['r_rms_uq_diff']:.2f} | "
                  f"B max|duq|={it['b_max_abs_uq_diff']:.1f} rms={it['b_rms_uq_diff']:.2f} | "
                  f"frac<=2u {it['r_frac_within_2_uq']:.3f}/{it['b_frac_within_2_uq']:.3f} | "
                  f"G-vs-avg rms={it['g_vs_avg_rms_uq_diff']:.2f} pass={it['pass']}")
    print("all_pass:", ok_all)
    return 0 if ok_all else 1


if __name__ == "__main__":
    sys.exit(main())
