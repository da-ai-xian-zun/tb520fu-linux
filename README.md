[简体中文](README.zh.md)

# tb520fu-linux

Mainline Linux for the Lenovo Yoga Pad Pro 12.7 (TB520FU, Snapdragon 8 Gen 3), dual-booting alongside stock Android.

At boot, a U-Boot menu selects between Linux and Android. The Linux side runs Debian 13 with the Niri compositor; the desktop shell, on-screen keyboard, and system settings are written in Rust.

> This project is at an early stage. The repository provides kernel patches, device trees, bootloader changes, desktop components, and system configuration, with no automated installer yet. See [Installation Overview](docs/install.en.md) for how the system is put together and what to prepare beforehand.

## Key Features

- **Tablet-focused Niri desktop** ([`desktop-rust/`](desktop-rust/README.en.md)): A suite of Rust desktop components built to work with Niri.
  - Top bar and Control Center: Wi‑Fi, Bluetooth, brightness, volume, power controls, one-tap reboot into Android, SNI system tray, 30 FPS zero-Vulkan `wl_shm` media EQ subsurface, and native `拼`/`EN` IME badge;
  - Isolated lock screen and greeter `tb520fu-lock`, native Polkit authentication dialog, live-reloading app launcher, image/text clipboard history overlay, 5-tool stylus screenshot annotator, 60fps recording capsule, and quick notes;
  - 3-in-1 on-screen keyboard integrated into the shell (docked, split, and floating modes; pops up automatically when the keyboard cover is detached or a text field is tapped with the stylus, with a voice-dictation key and live-caption bar backed by the socket-activated local `sherpa-onnx` streaming ASR daemon `tb520fu-asr`) plus a cursor-following Pinyin candidate bar for physical keyboards (`org.kde.impanel2`);
  - 12-page System Settings `tb520fu-settings`: network, Bluetooth, display (including HDR), sound, appearance & Niri window customization, control center tile editor, shortcuts & corner gestures, stylus, power (configurable bypass-charge threshold), side-by-side link & containers, and autostart manager (sharing the zero-fork `tb520fu-sys` backend with the shell);
  - Fault-isolated dual daemons: `tb520fu-safetyd` (power key, folio lid S3 sleep, stylus wireless charging, HBM thermal/duty-cycle budget and bypass power delivery, guarded by systemd watchdog and `SO_PEERCRED` checks) + `tb520fu-tuned` (EAS / RT `uclamp` scheduling, 30/60/120 Hz refresh policy, auto-brightness, PPD, and low-overhead JSONL scheduling/power telemetry paired with the offline [`tools/telemetry-report.py`](tools/telemetry-report.py) analyzer);
  - Cross-device connectivity and local tool server: side-by-side clipboard & screen-layout sync daemon `tb520fu-clipd` v2 (mutual HMAC-SHA256 challenge-response auth over persistent USB ACM+NCM networking with [`lan-mouse`](https://github.com/feschber/lan-mouse); this repository does not ship the patches it applies to that upstream), pure-Rust lightweight KDE Connect LAN prototype `tb520fu-kdeconnect` (v7/v8 compatible with reversed-role TLS), and stdio MCP server `tb520fu-mcp` (8 zero-fork read-only observation tools plus 5 opt-in `--allow-write` reversible desktop controls);
  plus `tb520fu-assistant`, a voice and circle-to-search multimodal orchestrator that chains local speech recognition, screenshots, and MCP tools into one conversation, with a pluggable cloud model (OpenAI-compatible or Gemini) and a key read from a `0600` file, never from the command line.
- **Stock ZUI 18.5 inside Waydroid** ([details](docs/waydroid-zui.en.md), work in progress): Runs Android apps on Linux using the tablet's own stock ZUI system images inside a Waydroid container. It currently boots and accepts touch input, while remaining features are still incomplete. The kernel side has been narrowed down to default-off `static_key` hook stubs (zero overhead on regular desktop runs); container scripts will be published once they stabilize.

## Hardware Status

✅ Working · 🟡 Partial · ❌ Not working

| Feature | Status | Notes |
|---|---|---|
| Internal display | ✅ | 2944×1840, seamless 30/60/120 Hz VFP switching, panel power rails cut on DPMS off |
| HDR | 🟡 | Internal panel HDR works; 144 Hz is not supported (stylus firmware is calibrated only for 120 Hz) |
| External display | ✅ | USB‑C to DisplayPort up to 4K 144 Hz; 10-bit color is not supported yet |
| Touchscreen | ✅ | |
| Stylus | 🟡 | Pressure, magnetic charging, battery readout, and tap-to-open OSK on text inputs work; haptics are not supported yet |
| Keyboard folio | ✅ | Keys, touchpad, automatic tablet-mode switch when folded back, cursor-following Pinyin bar |
| Audio | ✅ | Upstream `v7.3.6` audio stack + minimal TDM/S3 patches; six AW88461 amplifiers (hardware attenuation ceiling, single ACF load at probe), dual built-in mics, active-playback S3 suspend with ADSP deep sleep and seamless resume |
| Wi‑Fi / Bluetooth | ✅ | |
| Suspend | ✅ | Suspend-to-RAM (S3) with clean active-audio resume; plugged-in lid close locks without forced S3, paired with passive UFS resume monitoring |
| USB‑C | ✅ | USB 3 with automatic host/device role switching; persistent ACM serial + NCM networking in device mode for side-by-side keyboard/mouse/clipboard sharing |
| Sensors | ✅ | Auto-rotation and ambient-light auto-brightness |
| Cameras | 🟡 | All three cameras work, rear main camera supports autofocus, WL2868C camera PMIC powers down when idle; image tuning is still in progress |
| Video hardware decode | ✅ | H.264, HEVC, VP9, AV1 (VA-API) |
| Charging | ✅ | USB PD fast charging, configurable (80%/85%/90%) bypass power delivery |
| Fingerprint | ❌ | Not supported (black-box TA match rate too low; discontinued) |

## Before You Start

- **Bootloader unlock is not required, but ABL version matters.** This project replaces `boot_a`, which can be flashed via fastboot on a locked bootloader because the image is signed with the public AOSP test key. Starting with ZUI 17.5.10.362 (including ZUI 18.5), the stock ABL no longer trusts that key and will refuse to boot this project's image while locked. The maintainer's unit runs ABL from 17.5.10.096.
- **Mind the rollback index.** The image's rollback index cannot be lower than the value stored on the device, and the stored value only ever increases. Booting stock 17.5.10.362 or newer even once raises that counter (`1785888000` on 18.5.10.037), in which case `RI` in [`uboot/build_uboot.sh`](uboot/build_uboot.sh) must be updated to match.
- **Make a full backup first.** Before changing partitions, back up the GPT table along with per-device partitions such as `persist`, `fsg`, `boot_a`, `init_boot_a`, and `vbmeta_a`. A full flash with Lenovo's official rescue tool restores the factory partition layout and **wipes any partition created for Linux**.
- **Per-device addresses are not in this repository.** Every unit has its own Bluetooth address and Wi‑Fi MAC. Copy [`device.conf.example`](device.conf.example) to `device.local.conf` and fill in the addresses read from your own Android system; kernel builds and deployment scripts read from that file.
- **Limited test coverage.** Everything here has only been tested on a single unit (Android 17 / ZUI 18.5.10.037, Tianma panel). Other firmware revisions and BOE-panel units are untested.
- **All code in this project was written by AI.** Flashing carries a risk of bricking your device; proceed at your own risk.

## Repository Layout

| Directory | Contents |
|---|---|
| [`kernel/`](kernel/) | Device tree, standalone driver copies, kernel patches, kernel config, and build helper scripts |
| [`uboot/`](uboot/) | U-Boot boot menu and scripts to pack `boot_a` |
| [`boot-switch/`](boot-switch/README.en.md) | One-shot reboot directly from Linux into Android |
| [`niri/`](niri/) | Niri patches: internal panel HDR, touch and touchpad gestures, eye-care and reading modes |
| [`desktop-rust/`](desktop-rust/README.en.md) | Desktop shell, on-screen keyboard, system daemons, and settings app |
| [`camera/`](camera/) | libcamera patches, PipeWire plugin patch, and tuning files for the three cameras |
| [`video/`](video/) | Hardware video decoding (VA-API) notes and test scripts |
| [`audio/`](audio/) | ALSA UCM configuration |
| [`system/`](system/) | System overlay configuration files |
| [`tools/`](tools/) | Deployment scripts, Bluetooth key sync, scheduling/power telemetry analyzer, UFS suspend diagnostic scripts, and the one-shot offline diagnostic collector [`tools/tb520fu-diag.py`](tools/tb520fu-diag.py) (read-only, redacts on the fly) |
| [`docs/`](docs/README.en.md) | Documentation: boot flow, installation overview, building, hardware notes, desktop, gestures, recovery |

## Upstream Versions

| Component | Version |
|---|---|
| Linux | `v7.3.6` (current kernel release string `7.3.6-tb8`) |
| Niri | `losnoco/niri` `8d2ecca6`, `losnoco/smithay` `b2d26fe77` (`color-management-features` branch) |
| libcamera | `08c7982` (0.8.0) |
| Distribution | Debian 13 |

## Versioning

Kernel builds and repository releases are versioned separately so mainline rebases stay clean:

- **Kernel (`uname -r`)**: `<upstream>-tb<N>`, e.g. `7.3.6-tb8`; resets to `7.4.0-tb1` when moving to the next upstream kernel release (`7.4.0`).
- **Repository and desktop releases**: Semantic `v0.x.y` during testing (e.g. `v0.4.0`, matching the `desktop-rust` workspace version `0.4.0`); date-based versioning may be considered once things stabilize. Release notes list component versions and state whether `boot_a` needs to be reflashed.

## Acknowledgements

This project builds on the work of many contributors:

- Linux kernel and Qualcomm SM8650 platform maintainers
- **GUF296**: Linux bring-up for the Lenovo Legion Tab Gen 3 (Y700 Gen 3), including device tree, display, backlight, touch, and audio
- **joonhoekim**: Built-in FDT, boot splash, and display DSC work
- **Pengyu Luo**: `panel-novatek-nt36536` driver
- **Jianhua Lu**: `panel-novatek-nt36523` driver
- **map220v**: PS5169 USB‑C redriver driver
- **radxa-pkg/qcom-va-driver**: Qualcomm Iris VA-API driver and kernel patches
- **Dawid Wróbel**: QSEECOM TEE driver, Goodix fingerprint driver, and `qsee-supplicant`
- **Osilvfe, mzak**: libcamera manual focus and focus figure-of-merit patches
- **hexagonrpcd, libssc**, and libssc support in `iio-sensor-proxy`: ADSP sensor hub support
- **YaLTeR**: Niri
- **dividebysandwich, losnoco**: HDR support in Niri and Smithay

The kernel patch series also incorporates vendor drivers from Awinic, Novatek, Goodix, and other authors; refer to the copyright headers in individual files for attribution.

## License

Unless noted otherwise, code and documentation in this repository are under the [MIT](LICENSE) license. Individual files carry SPDX headers indicating their exact license:

| Component | License |
|---|---|
| Kernel patches and drivers | GPL-2.0 (some files GPL-2.0-only OR BSD-2-Clause) |
| Device trees | BSD-3-Clause |
| U-Boot patches | GPL-2.0+ |
| Niri patches, `tb520fu-settings` app | GPL-3.0-only |
| libcamera patches | LGPL-2.1-or-later |
| Camera tuning files | CC0-1.0 |

Full license texts are in [`LICENSES/`](LICENSES/).
