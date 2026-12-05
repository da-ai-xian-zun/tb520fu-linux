#!/bin/bash
# SPDX-License-Identifier: MIT
# Build boot_uboot_linux.img: U-Boot with the current Android kernel 8 MiB in and
# a gzipped mainline Linux after it, packed and signed like the boot_a image
# running on the tablet.
# Nothing here touches the tablet.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ -d "$HERE/uboot-port" ]; then
	PORT="$HERE/uboot-port"
	ROOT="$HERE"
else
	PORT="$HERE"
	ROOT="$(cd "$HERE/.." && pwd)"
fi
SRC="${TB520FU_UBOOT_SRC:-$ROOT/u-boot}"
GKI="${TB520FU_GKI:-$HOME/tb520fu-gki-r13}"   # AOSP GKI checkout: mkbootimg, avbtool
MKBOOTIMG="$GKI/tools/mkbootimg/mkbootimg.py"
AVBTOOL="$GKI/prebuilts/kernel-build-tools/linux-x86/bin/avbtool"
KEY="${TB520FU_AVB_KEY:-}"
if [ -z "$KEY" ]; then
	for conf in "${W:-/nonexistent}/device.local.conf" "$ROOT/device.local.conf"; do
		[ -r "$conf" ] || continue
		KEY="$(sed -n 's/^AVB_KEY=//p' "$conf" | tr -d ' \r')"
		[ -n "$KEY" ] && break
	done
fi
KEY="${KEY:-$GKI/external/avb/test/data/testkey_rsa4096.pem}"
[ -r "$KEY" ] || { echo "ERROR: AVB signing key not found: $KEY (set TB520FU_AVB_KEY or AVB_KEY in device.local.conf)" >&2; exit 1; }
[ -d "$SRC" ] || { echo "ERROR: U-Boot source tree not found: $SRC" >&2; exit 1; }
[ -f "$MKBOOTIMG" ] || { echo "ERROR: mkbootimg.py not found: $MKBOOTIMG" >&2; exit 1; }
[ -x "$AVBTOOL" ] || { echo "ERROR: avbtool not executable: $AVBTOOL" >&2; exit 1; }
BOOT_SIZE=100663296
RI=1762300800
PAYLOAD=$((0x800000))	# must match android_addr in tb520fu.env (0xa8000000 + this)
GZ_OFFSET=$((0x3400000))	# must match linux_gz_addr in tb520fu.env (0xa8000000 + this)
LINUX_ADDR=$((0xae000000))	# must match linux_addr in tb520fu.env
ABL_FDT=$((0xb72d1000))		# observed on the tablet; unpacked Linux must stay below it
LINUX_GZ="${LINUX_GZ:-$ROOT/../tb520fu-kernel-work/tb1-out/Image.gz}"
OUT="${TB520FU_OUT:-$ROOT/out}"
[ -f "$OUT/android.Image" ] || { echo "ERROR: missing $OUT/android.Image (extract stock boot_a kernel Image here first)" >&2; exit 1; }
[ -f "$LINUX_GZ" ] || { echo "ERROR: missing Linux Image.gz: $LINUX_GZ" >&2; exit 1; }

IMG_BASENAME="${IMG_NAME:-boot_uboot_linux.img}"
case "$IMG_BASENAME" in
	""|*/*|.|..)
		echo "ERROR: invalid IMG_NAME: $IMG_BASENAME" >&2
		exit 1
		;;
esac
IMG="$OUT/$IMG_BASENAME"
TMP_IMG="$IMG.tmp.$$"
TMP_COMBINED="$OUT/combined.Image.tmp.$$"
VERIFY_DIR="$OUT/.avb_verify.$$"
cleanup() {
	rm -f "$TMP_IMG" "$TMP_COMBINED"
	rm -rf "$VERIFY_DIR"
}
trap cleanup EXIT

# Changes to upstream files (Kconfig/Makefile entries, board.c hooks, bounded SPMI wait) live
# in one patch against U-Boot v2027.01-rc1 (dfcfc4c9); apply it unless the tree already has
# it, so a fresh checkout builds too.
UPATCH="$PORT/0001-tb520fu-upstream-changes.patch"
if (cd "$SRC" && git apply --check --reverse "$UPATCH") 2>/dev/null; then
	:
elif (cd "$SRC" && git apply --check "$UPATCH"); then
	(cd "$SRC" && git apply "$UPATCH")
else
	echo "ERROR: $UPATCH neither applies to nor is already in $SRC" >&2
	exit 1
fi
cp "$PORT/tb520fu.config" "$PORT/tb520fu.env" "$SRC/board/qualcomm/"
cp "$PORT/androidboot.c" "$PORT/bootflag.c" "$SRC/arch/arm/mach-snapdragon/"
cp "$PORT/sm8650-lenovo-tb520fu-u-boot.dtsi" "$SRC/arch/arm/dts/"
cp "$PORT/sm8650-lenovo-tb520fu.dts" "$SRC/dts/upstream/src/arm64/qcom/"
export CROSS_COMPILE="${CROSS_COMPILE:-aarch64-linux-gnu-}"
MAKE_BIN="${MAKE_BIN:-make}"
"$MAKE_BIN" -C "$SRC" O=.output qcom_defconfig tb520fu.config </dev/null >/dev/null
"$MAKE_BIN" -C "$SRC" O=.output -j"$(nproc)"
UBOOT="$SRC/.output/u-boot.bin"
[ -s "$UBOOT" ] || { echo "ERROR: missing compiled $UBOOT" >&2; exit 1; }
[ "$(stat -c %s "$UBOOT")" -lt "$PAYLOAD" ] || { echo "ERROR: u-boot.bin exceeds PAYLOAD ($PAYLOAD B)" >&2; exit 1; }
grep -q '^CONFIG_TB520FU_BOOTFLAG=y' "$SRC/.output/.config" || { echo "ERROR: CONFIG_TB520FU_BOOTFLAG is not enabled" >&2; exit 1; }

# U-Boot's own header carries its link-time size and a nonsense offset. Give ABL
# the same header values the working stage 0 image had.
ANDROID_FILESZ=$(stat -c %s "$OUT/android.Image")
ANDROID_MEMSZ=$(python3 -I -c '
import struct, sys
h = open(sys.argv[1], "rb").read(64)
if len(h) < 64 or h[56:60] != b"ARM\x64":
    sys.exit("ERROR: android.Image is truncated or missing ARM64 magic")
print(struct.unpack("<Q", h[16:24])[0])
' "$OUT/android.Image")
[ $((PAYLOAD + ANDROID_FILESZ)) -le "$GZ_OFFSET" ] || { echo "ERROR: Android kernel file ($ANDROID_FILESZ B) exceeds GZ_OFFSET slot" >&2; exit 1; }
[ $((PAYLOAD + ANDROID_MEMSZ)) -le "$GZ_OFFSET" ] || { echo "ERROR: Android kernel image_size overlaps Linux payload" >&2; exit 1; }
LINUX_MAX_SIZE=$((0x8800000))	# must match linux_max_size in tb520fu.env
LINUX_MEMSZ=$(python3 -I -c '
import gzip, struct, sys
h = gzip.open(sys.argv[1], "rb").read(64)
if len(h) < 64 or h[56:60] != b"ARM\x64":
    sys.exit("ERROR: Linux Image.gz is truncated or missing ARM64 magic")
print(struct.unpack("<Q", h[16:24])[0])
' "$LINUX_GZ")
[ "$LINUX_MEMSZ" -le "$LINUX_MAX_SIZE" ] || { echo "ERROR: unpacked Linux ($LINUX_MEMSZ B) exceeds tb520fu.env linux_max_size ($LINUX_MAX_SIZE B)" >&2; exit 1; }
[ $((LINUX_ADDR + LINUX_MEMSZ)) -lt "$ABL_FDT" ] || { echo "ERROR: unpacked Linux would overwrite the devicetree from ABL" >&2; exit 1; }
[ $((0xa8000000 + GZ_OFFSET + $(stat -c %s "$LINUX_GZ"))) -le "$LINUX_ADDR" ] || { echo "ERROR: Linux Image.gz overlaps its unpack address" >&2; exit 1; }

cp "$UBOOT" "$TMP_COMBINED"
truncate -s "$PAYLOAD" "$TMP_COMBINED"
cat "$OUT/android.Image" >> "$TMP_COMBINED"
truncate -s "$GZ_OFFSET" "$TMP_COMBINED"
cat "$LINUX_GZ" >> "$TMP_COMBINED"
COMBINED_SZ=$(stat -c %s "$TMP_COMBINED")
[ "$COMBINED_SZ" -le $((BOOT_SIZE - 65536)) ] || { echo "ERROR: combined.Image ($COMBINED_SZ B) exceeds boot_a capacity ($BOOT_SIZE B)" >&2; exit 1; }
python3 -I - "$TMP_COMBINED" "$COMBINED_SZ" <<'PY'
import struct, sys
with open(sys.argv[1], 'r+b') as f:
    h = f.read(64)
    assert len(h) == 64 and h[56:60] == b'ARM\x64', 'not an arm64 Image'
    f.seek(8)
    f.write(struct.pack('<QQQ', 0, int(sys.argv[2]), 0xa))
PY
mv -f "$TMP_COMBINED" "$OUT/combined.Image"

python3 "$MKBOOTIMG" --header_version 4 --kernel "$OUT/combined.Image" \
	--cmdline "max_loop=64 log_buf_len=16M" --output "$TMP_IMG"
"$AVBTOOL" add_hash_footer --image "$TMP_IMG" --partition_name boot \
	--partition_size "$BOOT_SIZE" --key "$KEY" --algorithm SHA256_RSA4096 \
	--rollback_index "$RI" \
	--prop com.android.build.boot.os_version:14 \
	--prop "com.android.build.boot.fingerprint:Lenovo/TB520FU/TB520FU:14/UKQ1.240826.001/ZUI_18.5.10.037_260929_ROW:user/release-keys" \
	--prop com.android.build.boot.security_patch:2026-08-05

# verify_image reads the hash-descriptor partition as <dir>/<partition>.img; verify before publishing $IMG
mkdir -p "$VERIFY_DIR"
ln -sf "../$(basename "$TMP_IMG")" "$VERIFY_DIR/boot.img"
"$AVBTOOL" verify_image --image "$VERIFY_DIR/boot.img" --key "$KEY"
mv -f "$TMP_IMG" "$IMG"
ln -sf "$(basename "$IMG")" "$OUT/boot.img"
echo "size   $(stat -c %s "$IMG") (expected $BOOT_SIZE)"
echo "sha256 $(sha256sum "$IMG" | cut -c1-64)"
