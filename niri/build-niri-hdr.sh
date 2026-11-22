#!/bin/sh
# SPDX-License-Identifier: MIT
# Build and install TB520FU niri with HDR (2026-11-18 onwards; replaces build-niri.sh).
#
# Base: losnoco/niri + losnoco/smithay `color-management-features` (dividebysandwich's HDR work:
# wp_color_management_v1, PQ blend space, HDR10 signalling), pinned below. On top, hdr/000*.patch:
#   0001  panel EDR — HDR on the SDR-only DSI panel via backlight headroom (tb520fu-daemon `edr`),
#         plus a fix for the 10-bit probe leaving the CRTC disabled (black screen after login)
#   0002–0005  the TB520FU patches formerly applied to v26.04 (0001–0004 in this directory):
#         multi-finger pinch/swipe + TouchGateShm, hardware CTM night light / reading mode and
#         clean Overview, touch window pill/seam/edge manipulation + touchpad gestures
#         (ported to this smithay: TouchGrab methods lost their `seq` argument)
#   0006  scale-to-fit (`window-rule { scale-to-fit true }`, default on for `app_id == "Waydroid"`):
#         proportionally scales fixed-buffer Wayland clients (such as 2944x1840 native ZUI Waydroid)
#         inside tiled/floating geometry with 1:1 pointer/touch/stylus coordinate mapping.
#   0007  smart-pill-avoidance: async GLES PBO top-strip header scan (`y < 40px` damage-gated)
#         for horizontal button/tab avoidance (center-first + critically-damped spring slide,
#         terminal/video exemption), upward-shifted touch vs pointer hit-boxes, and dark/light
#         adaptive pill contrast.
#   0008  (+ smithay-0001) IME caret rect SHM + stylus pen-tap OSK gate: exposes active
#         text-input cursor rect from Smithay, packs output-relative logical caret rect into
#         TouchGateShm's reserved 16 bytes for 120 Hz caret-following Pinyin candidate bar,
#         and feeds stylus TabletToolTip taps into TouchGate so pen taps auto-open the OSK.
# Needs Rust >= 1.87 (Debian 13 ships 1.85; trixie-backports has 1.96). Full build ~7 min on SM8650.
# Config: output "DSI-1" { hdr { panel-peak-luminance 650 } } (900 with tb520fu-daemon's HBM headroom).
set -e
NIRI_REV=8d2ecca685b768783b724ab5a3cd533b4d06be40
SMITHAY_REV=b2d26fe77c99c0919d66d1b030bde2064cb02fcb

apt-get install -y git clang pkg-config libudev-dev libgbm-dev libxkbcommon-dev libegl-dev \
  libwayland-dev libinput-dev libdbus-1-dev libsystemd-dev libseat-dev libpango1.0-dev libdisplay-info-dev \
  libpipewire-0.3-dev/trixie-backports libspa-0.2-dev/trixie-backports
apt-get install -y -t trixie-backports rustc cargo
HERE=$(dirname "$(realpath "$0")")
if [ -d "$HERE/hdr" ]; then
  PATCH_DIR="$HERE/hdr"
else
  PATCH_DIR="$HERE/patches"
fi
BUILD_DIR="${BUILD_DIR:-/root/build/niri-hdr}"
mkdir -p "$BUILD_DIR"
if [ "${TB520FU_CARGO_MIRROR:-}" = "ustc" ] && [ ! -e "${CARGO_HOME:-$HOME/.cargo}/config.toml" ]; then
  mkdir -p "${CARGO_HOME:-$HOME/.cargo}"
  cat > "${CARGO_HOME:-$HOME/.cargo}/config.toml" <<'C'
[source.crates-io]
replace-with = "ustc"
[source.ustc]
registry = "sparse+https://mirrors.ustc.edu.cn/crates.io-index/"
[net]
git-fetch-with-cli = true
C
fi
cd "$BUILD_DIR"; rm -rf niri smithay
git clone --branch color-management-features https://github.com/losnoco/smithay.git smithay
git -C smithay checkout --detach "$SMITHAY_REV"
for p in "$PATCH_DIR"/smithay-*.patch; do [ -e "$p" ] && git -C smithay apply "$p"; done
git clone --branch color-management-features https://github.com/losnoco/niri.git niri
cd niri
git checkout --detach "$NIRI_REV"
for p in "$PATCH_DIR"/0*.patch; do [ -e "$p" ] && git apply "$p"; done
# Cargo.toml already has [patch] smithay = { path = "../smithay" }.
cargo build --release --locked
R=resources
[ -e /usr/local/bin/niri ] && cp -a /usr/local/bin/niri /usr/local/bin/niri.prev
install -Dm755 target/release/niri /usr/local/bin/niri.new && strip /usr/local/bin/niri.new
mv -f /usr/local/bin/niri.new /usr/local/bin/niri    # rename: the running binary stays intact
install -Dm755 $R/niri-session /usr/local/bin/niri-session
install -Dm644 $R/niri.desktop /usr/share/wayland-sessions/niri.desktop
install -Dm644 $R/niri.service /usr/local/lib/systemd/user/niri.service
install -Dm644 $R/niri-shutdown.target /usr/local/lib/systemd/user/niri-shutdown.target
install -Dm644 $R/niri-portals.conf /usr/local/share/xdg-desktop-portal/niri-portals.conf
