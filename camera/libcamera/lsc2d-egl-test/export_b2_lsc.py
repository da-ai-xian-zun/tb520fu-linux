#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Export B2 Chromatix V5 derived 17(cols)x13(rows)x4(R,Gr,Gb,B) LSC mesh to the
UQ<2,6> byte layout consumed by the libcamera DebayerEGL `APPLY_LSC_2D` shader."""
import argparse
import json
import pathlib
import sys

import numpy as np

B2_DERIVED = pathlib.Path(__file__).resolve().parents[2] / "chromatix-v5" / "derived"
CAMERAS = ["gc13a0", "gc13a2", "sc202cs"]
CHANNELS = ["R", "Gr", "Gb", "B"]


def export(camera: str, target_ct: int, outdir: pathlib.Path) -> dict:
    derived = json.loads((B2_DERIVED / f"{camera}.json").read_text())
    sets = derived["lsc"]["selected"]["sets"]
    chosen = min(sets, key=lambda s: abs(s["ct"] - target_ct))
    mesh = np.asarray(chosen["channels_4ch_normalized_13x17"], dtype=np.float64)
    assert mesh.shape == (4, 13, 17), mesh.shape
    # B2 lists channel order 0->R, 1->Gr, 2->Gb, 3->B; rows=13, cols=17.
    q = np.clip(np.rint(mesh * 64.0), 0, 255).astype(np.uint8)
    # Texture layout: width=17 (columns), height=13 (rows), RGBA bytes row-major:
    # index = (row * 17 + col) * 4 + channel.
    rgba = np.transpose(q, (1, 2, 0)).reshape(13, 17, 4)
    raw = rgba.tobytes()
    assert len(raw) == 17 * 13 * 4 == 884
    bin_name = f"lsc_{camera}_{chosen['ct']}_17x13x4_uq26.bin"
    (outdir / bin_name).write_bytes(raw)
    meta = {
        "camera": camera,
        "target_ct": target_ct,
        "selected_ct": chosen["ct"],
        "cct_range": chosen["cct_range"],
        "clipped_cells": chosen["clipped_cells"],
        "channels": CHANNELS,
        "layout": "width=17 cols, height=13 rows, RGBA8 row-major, UQ<2,6> (1.0==64)",
        "width": 17,
        "height": 13,
        "row_bytes": 68,
        "size_bytes": len(raw),
        "bin": bin_name,
        "center_q": [int(q[c][6][8]) for c in range(4)],
        "corner_tl_q": [int(q[c][0][0]) for c in range(4)],
        "unclamped_cells": int((mesh * 64.0 > 255).sum()),
        "clamped_cells": int((mesh * 64.0 > 255).sum()),
        "max_gain": float(mesh.max()),
        "source": str(B2_DERIVED / f"{camera}.json"),
    }
    (outdir / f"lsc_{camera}_{chosen['ct']}_meta.json").write_text(json.dumps(meta, indent=1) + "\n")
    return meta


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default="/tmp/c3-lsc-test")
    ap.add_argument("--ct", type=int, default=5000, help="target colour temperature (B2 D50)")
    args = ap.parse_args()
    outdir = pathlib.Path(args.out)
    outdir.mkdir(parents=True, exist_ok=True)
    metas = {cam: export(cam, args.ct, outdir) for cam in CAMERAS}
    (outdir / "lsc-export-meta.json").write_text(json.dumps(metas, indent=1) + "\n")
    for cam, m in metas.items():
        print(f"{cam}: ct->{m['selected_ct']} bin={m['bin']} center_q={m['center_q']} "
              f"corner_tl_q={m['corner_tl_q']} unclamped_over_uq26={m['clamped_cells']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
