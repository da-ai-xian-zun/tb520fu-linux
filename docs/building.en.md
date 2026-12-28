[中文](building.md)

# Building from Source

The build scripts in this repository were written for the maintainer's own setup and set paths and variables near the top of each script. Adjust them to match your environment before running. This page explains how each component is built and what to watch out for.

## Prerequisites

Cross-compile the kernel and U-Boot on an x86_64 Linux host (Debian 13 recommended):

```bash
sudo apt install gcc-aarch64-linux-gnu make bc xxd flex bison libssl-dev python3 device-tree-compiler git fastboot rustc rust-src bindgen clang libclang-dev
```

Packing the boot image also requires AOSP's `mkbootimg`, `avbtool`, and the AOSP test key `testkey_rsa4096.pem` (found under `external/avb/test/data/` in an AOSP tree).

Niri and the camera stack are built natively inside Debian on the tablet.

## Kernel

The kernel is based on upstream Linux `v7.4` (with mainline Rust Binder `CONFIG_ANDROID_BINDER_IPC_RUST=y` enabled):

| Directory | Contents |
|---|---|
| [`kernel/patches/`](../kernel/patches/) | 17 subsystem topic patches (`0001`–`0017`; see [`kernel/patches/README.md`](../kernel/patches/README.md)) |
| [`kernel/configs/`](../kernel/configs/) | Kernel config, currently `config-7.4.0-tb12` |
| [`kernel/initramfs/`](../kernel/initramfs/) | Built-in initramfs source |
| [`kernel/scripts/`](../kernel/scripts/) | `set-bdaddr.sh` for patching the Bluetooth address into the DTB |
| [`kernel/dts/`](../kernel/dts/), [`kernel/drivers/`](../kernel/drivers/) | Standalone copies of the device tree and key drivers for convenient reading (already included in the patches) |

Prepare the source tree:

```bash
tar -xf linux-7.4.tar.xz && cd linux-7.4
git init -q && git add -A && git commit -q -m "Linux 7.4"
git am <repo>/kernel/patches/*.patch
cp <repo>/kernel/configs/config-7.4.0-tb12 .config
```

`CONFIG_INITRAMFS_SOURCE` in the kernel config points to `initramfs.cpio` at the root of the kernel tree; generate it from [`kernel/initramfs/`](../kernel/initramfs/) first.

### Build Steps

```bash
export ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu-
make LOCALVERSION= olddefconfig
make LOCALVERSION= qcom/sm8650-lenovo-tb520fu.dtb
<repo>/kernel/scripts/set-bdaddr.sh arch/arm64/boot/dts/qcom/sm8650-lenovo-tb520fu.dtb
make LOCALVERSION= Image.gz modules
make LOCALVERSION= INSTALL_MOD_PATH=<out_dir> INSTALL_MOD_STRIP=1 modules_install
```

Important notes:

- **Pass `ARCH` and `CROSS_COMPILE` on every `make` invocation.** Omitting them lets `make` re-evaluate options against the host compiler, leaving the kernel and modules mismatched.
- **Build the DTB explicitly beforehand.** The DTB is linked into the kernel, and the `Image` target does not rebuild it automatically.
- **The Bluetooth address is patched at build time.** The DTB source contains an all-zero placeholder; `set-bdaddr.sh` writes `BT_ADDR` from `device.local.conf` into the compiled DTB (see [`device.conf.example`](../device.conf.example) at the repository root) and exits with an error if none is configured.
- **Delete `usr/initramfs_data.cpio*` after changing initramfs**, otherwise the kernel build will not re-embed it. Building initramfs requires statically linked arm64 `busybox` and `dmsetup` binaries; see that directory for details.
- **Pass an empty `LOCALVERSION=`** so Git does not append a trailing `+` to the kernel release string.

### Update the Kernel and Modules Together

`MODVERSIONS` is disabled. Flashing a new kernel without installing its matching modules can load ABI-incompatible old modules and crash immediately. Recommended workflow:

- Give each distinct build its own `CONFIG_LOCALVERSION` (for example `-tb1`, `-tb2`) so modules install into separate `/usr/lib/modules/<release>/` directories;
- Copy the new modules onto the tablet *before* flashing the new boot image, and keep older module directories around for easy rollback.

## Boot Image (`boot_a`)

[`uboot/build_uboot.sh`](../uboot/build_uboot.sh) builds U-Boot, combines the three payloads into a single binary, and packs and signs `boot_a`:

1. **U-Boot**: Upstream U-Boot `v2027.01-rc1` with the patches in [`uboot/`](../uboot/), plus the board config, boot menu script (`tb520fu.env`), and device tree.
2. **Android kernel**: Extracted from your own tablet's current `boot_a` (for example using `unpack_bootimg.py` from `mkbootimg`) and saved as `out/android.Image`. It must match the vendor modules on your device, so always extract it from your own unit.
3. **Linux kernel**: `Image.gz` from the previous section, passed via `LINUX_GZ`.

Packing details:

- `mkbootimg` generates a header v4 image with no ramdisk;
- `avbtool add_hash_footer` signs it with the AOSP test key for a `100663296`-byte partition;
- Set the rollback index `RI` and OS version properties at the top of the script to match your tablet (see [Verified Boot](boot.en.md#verified-boot)).

Flash via fastboot:

```bash
fastboot flash boot_a out/boot_uboot_linux.img
fastboot reboot
```

Always keep a backup of your previous working `boot_a` so you can flash it back if anything goes wrong (see [Recovery and Troubleshooting](recovery.en.md)).

## Niri

[`niri/build-niri-hdr.sh`](../niri/build-niri-hdr.sh) runs as root on the tablet: it installs dependencies, checks out pinned commits of `losnoco/niri` and `losnoco/smithay`, applies [`niri/patches/`](../niri/patches/), and builds and installs Niri. Rust 1.87 or newer is required; Debian 13's default package is older, so the script installs Rust from `trixie-backports`.

Patch summary (details in [`niri/README.md`](../niri/README.md)):

| Patch | Description |
|---|---|
| `0001` | Internal panel HDR: uses backlight headroom to present HDR highlights on an SDR panel |
| `0002`–`0005` | Multi-finger touch gestures, eye-care and reading modes (hardware CTM), touch window dragging, touchpad gestures |
| `0006` | `scale-to-fit`: proportional scaling for fixed-resolution clients (such as Waydroid) with 1:1 pointer, touch, and stylus coordinates |
| `0007` | Smart window top-bar pill avoidance and adaptive light/dark contrast |
| `0008` + `smithay-0001` | IME cursor rectangle sharing (for the 120 Hz cursor-following Pinyin candidate bar) and stylus tap-to-open OSK |

Internal panel HDR also has to be enabled in the Niri config; see [Hardware Notes](hardware.en.md#hdr).

## Cameras

[`camera/libcamera/build.sh`](../camera/libcamera/build.sh) runs as the desktop user on the tablet: it checks out a pinned upstream libcamera commit, applies patches, and installs into `/opt/libcamera-tb520fu`. It then rebuilds PipeWire's libcamera SPA plugin against the installed PipeWire version and points the user systemd unit at the new plugin without overwriting system packages. Hold the PipeWire package before running `apt upgrade` (or re-run this script afterward) so the SPA plugin ABI stays matched. Tuning files default to [`camera/tuning-chromatix/`](../camera/tuning-chromatix/) (with the older non-LSC baseline kept in [`camera/tuning/`](../camera/tuning/)).

## Video Hardware Decoding

Requires the VA-API driver from [radxa-pkg/qcom-va-driver](https://github.com/radxa-pkg/qcom-va-driver) together with kernel patch `0009` (Iris HFI gen2 VA-API support). See [`video/iris-vaapi/`](../video/iris-vaapi/README.en.md) for setup instructions.

## Desktop

[`desktop-rust/`](../desktop-rust/README.en.md) is a Cargo workspace. Build it either natively on the tablet or by cross-compiling on a PC:

```bash
cargo build --release --target aarch64-unknown-linux-gnu
```

Cross-builds link through `scripts/aarch64-linker.sh`; if arm64 system libraries are needed, place the sysroot at `.arm64-sysroot` in the repository root (or point `TB520FU_ARM64_SYSROOT_LIB` at its library directory). See [Desktop](desktop.en.md) for installation.

`tb520fu-asr` loads `libsherpa-onnx-c-api.so` at runtime via `dlopen`, so building the workspace and running offline unit tests require no speech SDK at compile time. To enable on-device speech dictation on the tablet, run [`desktop-rust/crates/tb520fu-asr/scripts/fetch-model.sh`](../desktop-rust/crates/tb520fu-asr/scripts/fetch-model.sh) to download the model weights separately (no model binaries are stored in this repository).

The same workspace also builds the side-by-side console `tb520fu-link-panel` (see [`desktop-rust/crates/tb520fu-link`](../desktop-rust/README.en.md)), which pairs with `tb520fu-clipd --mesh`; the installer does not install it, take it from the build output when needed.
