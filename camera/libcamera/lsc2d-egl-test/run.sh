#!/bin/sh
# SPDX-License-Identifier: MIT
# Offline Mesa EGL headless acceptance run for the C3 DebayerEGL 2D-LSC shader.
#
# Prereq (host, Debian 13 amd64): Mesa EGL + GLES2 software rasterizer
#   (libegl-mesa0, libgles2, libgl1-mesa-dri with swrast/llvmpipe; headers in /usr/include/EGL).
# Usage:  LIBGL_ALWAYS_SOFTWARE=1 ./run.sh /tmp/c3-lsc-out
# Env:    SHADER_DIR defaults to $SCRATCH/libcamera/src/libcamera/shaders (modified 0.8 source).
set -e
OUT=${1:-/tmp/c3-lsc-out}
SCRATCH=${SCRATCH:-/tmp/c3-lsc-scratch}
TESTDIR="$SCRATCH/lsc-test"
SHADERS=${SHADER_DIR:-"$SCRATCH/libcamera/src/libcamera/shaders"}
mkdir -p "$OUT/logs" "$OUT/renders" "$TESTDIR"
cp "$(dirname "$0")"/*.py "$TESTDIR"/
cp "$(dirname "$0")/egl_lsc_test.c" "$TESTDIR"/

python3 "$TESTDIR/export_b2_lsc.py" --out "$SCRATCH/lsc-test" --ct 5000 | tee "$OUT/logs/lsc-export.log"
cc -O2 -Wall -Wextra -Wno-missing-field-initializers -DSHADER_DIR="\"$SHADERS\"" \
  -o "$TESTDIR/egl_lsc_test" "$TESTDIR/egl_lsc_test.c" -l:libEGL.so.1 -l:libGLESv2.so.2 -lm

for spec in "gc13a0 5000" "gc13a2 5000" "sc202cs 3750"; do
  set -- $spec; cam=$1; ct=$2
  bin="$SCRATCH/lsc-test/lsc_${cam}_${ct}_17x13x4_uq26.bin"
  LIBGL_ALWAYS_SOFTWARE=1 GALLIUM_DRIVER=llvmpipe EGL_PLATFORM=surfaceless \
    "$TESTDIR/egl_lsc_test" "$bin" "$OUT/lsc-egl-report-${cam}-${ct}.json" \
    "$OUT/renders/lsc_${cam}_${ct}" "$cam" "$ct" \
    > "$OUT/logs/lsc-egl-run-${cam}-${ct}.log" 2>&1
  echo "$cam ct=$ct -> $(grep -E 'RESULT' "$OUT/logs/lsc-egl-run-${cam}-${ct}.log")"
done
cp "$OUT/lsc-egl-report-gc13a0-5000.json" "$OUT/lsc-egl-report.json"
# Optional lavapipe (zink -> Vulkan llvmpipe) cross-check
LIBGL_ALWAYS_SOFTWARE=1 GALLIUM_DRIVER=zink VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json \
  EGL_PLATFORM=surfaceless \
  "$TESTDIR/egl_lsc_test" "$SCRATCH/lsc-test/lsc_gc13a0_5000_17x13x4_uq26.bin" \
  "$OUT/lsc-egl-report-zink-lavapipe.json" "$OUT/renders/lsc_gc13a0_5000_zink" gc13a0 5000 \
  > "$OUT/logs/lsc-egl-run-zink.log" 2>&1 || true
python3 "$TESTDIR/make_png.py"
python3 "$TESTDIR/lsc2d_from_yaml_check.py" | tee "$OUT/logs/lsc2d-from-yaml-check.log"
