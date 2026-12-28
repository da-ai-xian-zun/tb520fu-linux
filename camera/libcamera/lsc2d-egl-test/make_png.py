#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Convert harness raw RGB dumps to PNG + side-by-side before/after comparison."""
import json
import pathlib
import sys

from PIL import Image, ImageDraw

OUT = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else "/tmp/c3-lsc-out")
RENDERS = OUT / "renders"
W, H = 640, 480


def load_rgb(path: pathlib.Path) -> Image.Image:
    data = path.read_bytes()
    assert len(data) == W * H * 3, (path, len(data))
    return Image.frombytes("RGB", (W, H), data)


def main() -> int:
    summary = {}
    for cam, ct in [("gc13a0", 5000), ("gc13a2", 5000), ("sc202cs", 3750)]:
        before = load_rgb(RENDERS / f"lsc_{cam}_{ct}_before.rgb")
        after = load_rgb(RENDERS / f"lsc_{cam}_{ct}_after.rgb")
        before.save(RENDERS / f"lsc_{cam}_{ct}_before.png")
        after.save(RENDERS / f"lsc_{cam}_{ct}_after.png")
        cmp_img = Image.new("RGB", (W * 2 + 8, H + 28), (16, 16, 20))
        cmp_img.paste(before, (0, 28))
        cmp_img.paste(after, (W + 8, 28))
        draw = ImageDraw.Draw(cmp_img)
        report = json.loads((OUT / f"lsc-egl-report-{cam}-{ct}.json").read_text())
        mb = report["metrics_before_lsc"]
        ma = report["metrics_after_lsc_2d"]
        draw.text((8, 8), f"{cam} ct={ct}K  BEFORE LSC: corner/centre luma={mb['corner_center_luma_ratio']:.3f}  corner green idx={mb['corner_green_index_mean']:.4f}", fill=(255, 190, 190))
        draw.text((W + 16, 8), f"AFTER 2D LSC (APPLY_LSC_2D): corner/centre luma={ma['corner_center_luma_ratio']:.3f}  corner green idx={ma['corner_green_index_mean']:.4f}", fill=(190, 255, 190))
        cmp_path = RENDERS / f"lsc_{cam}_{ct}_compare.png"
        cmp_img.save(cmp_path)
        summary[cam] = {
            "before_png": str(RENDERS / f"lsc_{cam}_{ct}_before.png"),
            "after_png": str(RENDERS / f"lsc_{cam}_{ct}_after.png"),
            "compare_png": str(cmp_path),
        }
        print(cam, "->", cmp_path)
    (RENDERS / "png-summary.json").write_text(json.dumps(summary, indent=1) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
