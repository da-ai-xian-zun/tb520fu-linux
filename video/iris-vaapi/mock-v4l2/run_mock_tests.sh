#!/bin/bash
# SPDX-License-Identifier: MIT
# Build and run the mock V4L2 M2M encoder tests against a qcom_drv_video.so
# build directory. Usage: run_mock_tests.sh <driver-build-dir> [output-dir] [--asan]
set -euo pipefail

if [ $# -lt 1 ]; then
    echo "usage: $0 <driver-build-dir> [output-dir] [--asan]" >&2
    exit 2
fi
DRIVER_DIR=$(readlink -f "$1")
shift
OUT=""
ASAN=0
for a in "$@"; do
    if [ "$a" = "--asan" ]; then ASAN=1; else OUT=$a; fi
done
if [ ! -f "$DRIVER_DIR/qcom_drv_video.so" ]; then
    echo "missing $DRIVER_DIR/qcom_drv_video.so" >&2
    exit 2
fi
[ -n "$OUT" ] || OUT=$(mktemp -d)
mkdir -p "$OUT"
HERE=$(cd "$(dirname "$0")" && pwd)
COMMON_CFLAGS="-std=gnu11 -O2 -I/usr/include/libdrm"
SAN_FLAGS=""
ASAN_PRELOAD=""
if [ "$ASAN" = 1 ]; then
    COMMON_CFLAGS="-std=gnu11 -O1 -g -fsanitize=address,undefined -fno-omit-frame-pointer -I/usr/include/libdrm"
    SAN_FLAGS="-fsanitize=address,undefined -fno-omit-frame-pointer -g -O1"
    LIBASAN=$(gcc -print-file-name=libasan.so)
    ASAN_PRELOAD="$LIBASAN:"
    export ASAN_OPTIONS="detect_leaks=1:abort_on_error=1"
    export UBSAN_OPTIONS="print_stacktrace=1:halt_on_error=1"
fi

cd "$HERE"
gcc $COMMON_CFLAGS -fPIC -shared -o "$OUT/mock_v4l2_encoder.so" mock_v4l2_encoder.c -lpthread -ldrm
gcc -std=gnu11 $SAN_FLAGS -O2 -o "$OUT/mock_v4l2_selftest" mock_v4l2_selftest.c
g++ -std=c++17 $SAN_FLAGS -O2 -o "$OUT/vaapi_mock_test" vaapi_mock_test.cpp -lva -lva-drm

echo "== mock state-machine self-test"
LD_PRELOAD="${ASAN_PRELOAD}$OUT/mock_v4l2_encoder.so" "$OUT/mock_v4l2_selftest"

echo "== VA-API EncSlice lifecycle test against $DRIVER_DIR/qcom_drv_video.so"
env IRIS_VAAPI_DEVICE=/dev/video0 IRIS_VAAPI_ENCODER_DEVICE=/dev/video8 \
    LIBVA_DRIVER_NAME=qcom LIBVA_DRIVERS_PATH="$DRIVER_DIR" \
    LD_PRELOAD="${ASAN_PRELOAD}$OUT/mock_v4l2_encoder.so" \
    "$OUT/vaapi_mock_test"
echo "PASS: mock V4L2 encoder tests"
