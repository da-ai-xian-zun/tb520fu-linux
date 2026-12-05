[中文](install.md)

# Installation Overview

> There is no automated installer or step-by-step beginner guide yet. This document outlines the parts of the system, where each piece lives, and what must be prepared beforehand, intended for users already comfortable with Android flashing and Linux administration.

## System Components

| Component | Location | Notes |
|---|---|---|
| Boot image | `boot_a` partition | U-Boot menu + Android kernel + Linux kernel; see [Boot Architecture](boot.en.md) |
| Linux root & home | Newly created `linux` partition | btrfs with subvolumes `@daily` (root) and `@home` |
| Kernel modules | `/usr/lib/modules/<release>/` | Must match the kernel packed into `boot_a` |
| Firmware | `/usr/lib/firmware/` | Extracted from your own tablet's Android partitions; see below |
| Hardware configs | Across `/etc` and `/usr` | [`system/`](../system/), [`audio/`](../audio/), [`camera/`](../camera/), etc. |
| Desktop | `/usr/local/bin/` and system units | Niri and [`desktop-rust/`](../desktop-rust/README.en.md); see [Desktop](desktop.en.md) |

Android keeps using its existing partitions untouched (apart from shrinking `userdata`, described below).

## Preparation

- A TB520FU still on an older ABL version (see [Verified Boot](boot.en.md#verified-boot) for why).
- A Linux PC with `adb`, `fastboot`, and the cross-compilation toolchain installed (see [Building from Source](building.en.md)).
- **A complete backup**: the GPT partition table plus per-device partitions including `boot_a`, `init_boot_a`, `vbmeta_a`, `persist`, and `fsg`.
- Per-device addresses: copy [`device.conf.example`](../device.conf.example) to `device.local.conf` and fill in the Bluetooth address and Wi‑Fi MAC read from Android on your unit.

## Partitioning

On main storage (UFS LUN0), `userdata` is the final partition with no unallocated space after it. You need to:

1. Shrink `userdata`: change only its end sector while preserving both its partition type GUID and unique partition GUID;
2. Create a new partition in the freed space—**its GPT partition name must be `linux`** (initramfs looks it up by name);
3. Format the `linux` partition as btrfs and create subvolumes `@daily` and `@home`.

**Shrinking `userdata` wipes all Android user data** and requires reformatting `userdata` (equivalent to a factory reset).

Modifying the GPT requires an environment with raw block access to UFS, such as an existing Linux environment on the tablet or rooted Android; the maintainer used `sgdisk`. Back up the partition table before making changes.

## Root Filesystem

Use Debian 13 (trixie) arm64, which can be bootstrapped on a PC with `debootstrap` and `qemu-user-static`. Key packages:

| Category | Packages |
|---|---|
| Base | NetworkManager, OpenSSH, btrfs-progs, nftables, avahi |
| Graphics | Mesa (Freedreno / Turnip), greetd, Niri (built from source; see [Building from Source](building.en.md#niri)) |
| Audio | PipeWire and WirePlumber (from `trixie-backports`), plus the ALSA UCM files in [`audio/`](../audio/) |
| Bluetooth | BlueZ 5.88 (Debian 13's stock version is too old; build via [`tools/bluez-backport.sh`](../tools/bluez-backport.sh)) |
| Sensors | `iio-sensor-proxy` (built with libssc support), `hexagonrpcd`, `libssc` |
| Input method | fcitx5 with Pinyin |

Install the kernel modules matching your kernel build and copy the overlay files from [`system/`](../system/) into place. [`tools/deploy-daily/`](../tools/deploy-daily/) is the maintainer's own deployment script—you can read it as a checklist of steps, though it assumes the maintainer's local setup and cannot be run verbatim on a fresh unit.

## Firmware

Proprietary device firmware is not distributed in this repository; extract it from your own tablet's Android partitions (`vendor`, `modem`, `bluetooth`, etc.):

| Path under `/usr/lib/firmware/` | Contents |
|---|---|
| `qcom/sm8650/lenovo/tb520fu/` | ADSP and CDSP (`adsp*`, `cdsp*`, and matching `.jsn` files), IPA, GPU zap (`gen70900_zap.mbn`), touchscreen (`novatek_ts_*`), video (`vpu33_*`), audio topology |
| `aw882xx_acf.bin` | Register profile for the six Awinic AW88461 speaker amplifiers |
| `qcom/vpu/vpu33_p4.mbn` | Hardware video decoder firmware |
| `ath12k/WCN7850/hw2.0/` | Wi‑Fi (`amss.bin`, `bdwlan*`) |
| `qca/` | Bluetooth (`hmtbtfw*`, `hmtnv*`) |
| `qcom/gen70900_*.fw`, `qcom/gmu_gen70900.bin` | GPU microcode from upstream [linux-firmware](https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git) |

## Flashing the Boot Image

Once the kernel is built and modules are installed in the rootfs, pack `boot_a` and flash it with fastboot as shown in [Building from Source](building.en.md#boot-image-boot_a), then select `Linux` in the boot menu.

Read [Recovery and Troubleshooting](recovery.en.md) before flashing.
