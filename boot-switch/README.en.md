[中文](README.md)

# Rebooting from Linux into Android

See [Boot Architecture](../docs/boot.en.md#rebooting-from-linux-into-android) for how it works: Linux writes a one-shot flag into a PMIC scratch register and reboots; U-Boot reads and clears the flag, skipping the boot menu to launch Android (or enter fastboot) directly.

| File | Purpose |
|---|---|
| `tools/tb520fu-bootflag` | Read or write the one-shot PMIC boot flag |
| `tools/reboot-to-android` | Write the flag and reboot into Android |
| `tools/build-candidate.sh` | Helper script used by the maintainer to pack candidate boot images |

The "Reboot to Android" actions in the desktop power menu and System Settings invoke this mechanism; [`desktop-rust/install-on-tablet.sh`](../desktop-rust/install-on-tablet.sh) installs both utilities into `/usr/local/sbin/`. The U-Boot counterpart is in [`uboot/bootflag.c`](../uboot/bootflag.c).
