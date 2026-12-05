[中文](boot.md)

# Boot Architecture

## Overview

```
Qualcomm boot chain ──> ABL ──> boot_a partition
                                ├─ U-Boot (boot menu)
                                ├─ Android kernel (kept intact)
                                └─ Linux kernel (Image.gz, with built-in DTB and initramfs)
```

ABL is protected by Qualcomm Secure Boot, cannot be modified, and offers no boot menu. Because `boot_a` is the earliest stage on this tablet where custom code can run, this project places U-Boot in `boot_a` to display a menu and chainload either Android or Linux.

- Switching OSes writes nothing to flash and does not consume the other A/B slot.
- When Android is chosen, U-Boot hands off the unmodified stock Android kernel along with the DTB and ramdisk prepared by ABL, so Android sees the same boot environment as stock.

## Boot Menu

A 5-second menu appears on boot. Move with the volume keys and confirm with the power key:

| Entry | Action |
|---|---|
| `Linux` | Default entry; boots automatically after 5 seconds of inactivity |
| `Android` | Boot Android |
| `Fastboot` | Reboot into fastboot |
| `Recovery` | Reboot into Android Recovery |
| `Reboot` / `Power off` | Reboot / Power off |

If decompressing the Linux kernel fails, the menu automatically falls back to booting Android.

U-Boot avoids initializing storage, USB, or other peripherals so Android's hardware state stays as close to stock as possible.

### Rebooting from Linux into Android

Both the desktop power menu and System Settings include a "Reboot to Android" action. It writes a one-shot byte into a PMIC scratch register and reboots; U-Boot reads and clears that flag first, then skips the menu and boots straight into Android. Rebooting into fastboot works the same way. See [`boot-switch/`](../boot-switch/README.en.md) for the implementation.

## Verified Boot

`boot_a` must pass ABL's Android Verified Boot (AVB) check to execute:

- **Signing key**: The public key stored in `vbmeta` for verifying `boot` is the public AOSP test key. Images in this project are signed with that key, allowing the bootloader to remain locked.
- **ABL version**: Starting with ZUI 17.5.10.362 (including ZUI 18.5), stock ABL no longer trusts this test key and refuses to boot these images when locked. The maintainer's tablet uses ABL from 17.5.10.096.
- **Rollback index**: The image's rollback index must be at least as high as the value recorded on the device, which can only increase. Booting stock 17.5.10.362 or newer raises the stored value (`1785888000` on 18.5.10.037). The value baked into the image is configured via `RI` in [`uboot/build_uboot.sh`](../uboot/build_uboot.sh).

The image uses the same format as stock `boot_a`: boot image header v4, no ramdisk, 96 MiB partition size. The three payloads sit at fixed offsets (load base `0xa8000000`):

| Offset | Payload |
|---|---|
| `0` | U-Boot |
| `0x800000` | Android kernel |
| `0x3400000` | Linux kernel `Image.gz`, decompressed to `0xae000000` at boot |

This leaves roughly 46 MB at most for Linux's `Image.gz`. The packing script verifies that segments do not overlap and that the decompressed kernel will not overwrite the DTB passed by ABL.

## Linux Boot Sequence

The kernel command line, device tree, and initramfs are all compiled into the Linux kernel image. At boot, initramfs runs the following steps:

1. Locate the GPT partition named `linux` and mount its top-level btrfs volume.
2. Read `boot-target.once` (deleted after reading) or `boot-target` at the top level to decide which subvolume to boot, defaulting to `@daily`.
3. Mount the chosen subvolume and `switch_root` into it. If that fails, retry once with `@daily`.
4. If mounting still fails, drop into a rescue shell accessible on both the display and the USB serial console. With no input for 60 seconds it reboots automatically; when connected to a PC over USB it waits indefinitely.

Subvolumes on the `linux` partition:

| Subvolume | Purpose |
|---|---|
| `@daily` | Root filesystem |
| `@home` | Mounted at `/home` |

To test another subvolume for a single boot, write its name (for example `@test`) to `boot-target.once` at the btrfs top level.

The initramfs source lives in [`kernel/initramfs/`](../kernel/initramfs/).
