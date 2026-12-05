[中文](recovery.md)

# Recovery and Troubleshooting

Ordered from least to most severe.

## Linux Fails to Boot

Pick `Android` in the boot menu—Android is unaffected.

When initramfs cannot mount the requested root subvolume, it retries once with `@daily` and, if that also fails, drops into a rescue shell:

- Status messages are printed on the tablet screen;
- Plugging the tablet into a PC over USB exposes a serial device (typically `/dev/ttyACM0`, `115200` baud) that you can open with `picocom`, `screen`, or a similar terminal;
- The rescue shell runs as root without a password. If idle for 60 seconds with no USB host attached it reboots automatically; when connected to a PC it stays open indefinitely.

From the rescue shell you can mount the top-level btrfs volume on the `linux` partition, inspect subvolumes, or write `boot-target.once` to pick another subvolume for the next boot (see [Linux Boot Sequence](boot.en.md#linux-boot-sequence)).

## A New Kernel Misbehaves

Flash back your previously working `boot_a` image and make sure its matching `/usr/lib/modules/<release>/` directory is still present on the tablet (see [Update the Kernel and Modules Together](building.en.md#update-the-kernel-and-modules-together)).

Ways to enter fastboot:

- Select `Fastboot` in the U-Boot boot menu;
- Run `systemctl reboot --reboot-argument=bootloader` from Linux;
- Run `adb reboot bootloader` from Android;
- From power-off, hold Power + Volume Up.

```bash
fastboot flash boot_a <previous_image>
fastboot reboot
```

To return completely to stock boot behavior, flash back your backup of the original stock `boot_a`, which removes the boot menu.

## Cannot Even Reach Fastboot

If `boot_a` is corrupted badly enough that ABL fails before fastboot, use Qualcomm EDL (`9008`) mode to write your backed-up `boot_a` back:

1. Unplug USB and hold the power button for 10–15 seconds to force power-off;
2. Hold Volume Up, plug in USB, and release once a `05c6:9008` device appears on the PC;
3. Use [qdl](https://github.com/linux-msm/qdl) together with the firehose programmer (`xbl_s_devprg_ns.melf`) from an official Lenovo full firmware package to write your backed-up `boot_a` image back.

Writing via EDL requires the sector offset of `boot_a`, which you can read from your backed-up GPT partition table.

## About Lenovo's Official Rescue Tool

Running a full flash in Lenovo's official rescue tool will:

- Restore the factory GPT partition table, **erasing the `linux` partition**;
- Flash ABL and other low-level firmware to the version bundled in that rescue package. If the package carries a newer ABL, the tablet will no longer boot this project's signed images with a locked bootloader.

Make sure you understand both consequences and back up any data on the `linux` partition before using it.
