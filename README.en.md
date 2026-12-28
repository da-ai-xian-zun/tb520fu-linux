[简体中文](README.md)

# tb520fu-linux

Mainline Linux for the Lenovo Yoga Pad Pro 12.7 (TB520FU, Snapdragon 8 Gen 3), dual-booting alongside stock Android.

At boot, a U-Boot menu selects between Linux and Android. The Linux side supports Arch Linux (`aarch64`) and Debian 13 with the Niri compositor; the desktop shell, on-screen keyboard, and system settings are written in Rust.

If you prefer a clean, vanilla upstream Debian setup containing only essential hardware patches and board safety configs (without the custom Rust/Vulkan desktop suite or Android container support), see the companion repository **[tb520fu-debian](https://github.com/da-ai-xian-zun/tb520fu-debian)**.

> This project is at an early stage. The repository provides kernel patches, device trees, bootloader changes, desktop components, and system configuration, with no automated installer yet. See [Installation Overview](docs/install.en.md) for how the system is put together and what to prepare beforehand.

## Key Features

- **Tablet-focused Niri desktop** ([`desktop-rust/`](desktop-rust/README.en.md)): A suite of Rust desktop components built to work with Niri.
  - Top bar and Control Center: Wi‑Fi, Bluetooth, brightness, volume, power controls, one-tap reboot into Android, SNI system tray, 30 FPS zero-Vulkan `wl_shm` media EQ subsurface, and native `拼`/`EN` IME badge;
  - Isolated lock screen and greeter `tb520fu-lock` (enforcing the `ext-session-lock-v1` Fail-Closed contract), paired with the system's standard Polkit authentication agent, live-reloading app launcher, image/text clipboard history overlay, 5-tool stylus screenshot annotator, 60fps recording capsule, and quick notes;
  - 3-in-1 on-screen keyboard integrated into the shell (docked, split, and floating modes; pops up automatically when the keyboard cover is detached or a text field is tapped with the stylus, with a voice-dictation key and live-caption bar backed by the socket-activated local `sherpa-onnx` streaming ASR daemon `tb520fu-asr`) plus a cursor-following Pinyin candidate bar for physical keyboards (`org.kde.impanel2`);
  - 12-page System Settings `tb520fu-settings`: network, Bluetooth, display (including HDR), sound, appearance & Niri window customization, control center tile editor, shortcuts & corner gestures, stylus, power (configurable bypass-charge threshold), side-by-side link & containers, and autostart manager (sharing the zero-fork `tb520fu-sys` backend with the shell);
  - Fault-isolated dual daemons: `tb520fu-safetyd` (power key, folio lid S3 sleep with background dark-resume filtering, stylus wireless charging, HBM thermal/duty-cycle budget and bypass power delivery, guarded by systemd watchdog and `SO_PEERCRED` checks) + `tb520fu-tuned` (orthogonal dual-budget EAS / RT `uclamp` scheduling, `SAC305` thermal low-pass filtering, 30/60/120 Hz refresh policy, auto-brightness, PPD, static interrupt-topology routing, and low-overhead JSONL telemetry paired with [`tools/telemetry-report.py`](tools/telemetry-report.py));
  - Side-by-side link and LAN peering: side-by-side v3 decentralised, wired-first P2P multi-hop group control ([`desktop-rust/crates/tb520fu-link`](desktop-rust/README.en.md) provides dual-stack discovery, `carrier` gating, multi-hop routing, `rustls` TLS 1.3 mutual certificate pinning / ChaCha20-Poly1305 transport, alternating key-parity anti-stuck-key guard, a 2D arrangement canvas and `silentPLUG` PipeWire audio matrix, driven by `tb520fu-clipd --mesh` and `tb520fu-link-panel`), sub-millisecond phase-locked multi-speaker playback with one-tap acoustic alignment (`900–6500 Hz` chirp sweep plus GCC-PHAT direct-path alignment); bidirectional keyboard/mouse sharing over persistent USB ACM+NCM networking with [`lan-mouse`](https://github.com/feschber/lan-mouse); and the pure-Rust lightweight KDE Connect daemon `tb520fu-kdeconnect` (v7/v8 reversed-role TLS 1.3).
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
| Audio | ✅ | Upstream `v7.4` audio stack + minimal TDM/S3 patches; six AW88461 amplifiers (hardware attenuation ceiling, single ACF load at probe), dual built-in mics, active-playback S3 suspend with ADSP deep sleep and seamless resume |
| Wi‑Fi / Bluetooth | ✅ | |
| Suspend | ✅ | Suspend-to-RAM (S3) with clean active-audio resume; plugged-in lid close locks without forced S3, paired with passive UFS resume monitoring |
| USB‑C | ✅ | USB 3 with automatic host/device role switching; persistent ACM serial + NCM networking in device mode for side-by-side keyboard/mouse/clipboard sharing |
| Sensors | ✅ | Four-way gravity auto-rotation (with full-column portrait layout) and ambient-light auto-brightness |
| Cameras | ✅ | All three cameras work with Adreno 750 single-pass 2D lens shading correction, Bayesian AWB, continuous + tap-to-focus AF on the rear main camera, and idle power-down on the WL2868C camera PMIC |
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
| Linux | `v7.4` (current kernel release string `7.4.0-tb12`) |
| Niri | `losnoco/niri` `8d2ecca6`, `losnoco/smithay` `b2d26fe77` (`color-management-features` branch) |
| libcamera | `08c7982` (0.8.0) |
| Distribution | Arch Linux (`aarch64`) / Debian 13 |

## Versioning

Kernel builds and repository releases are versioned separately so mainline rebases stay clean:

- **Kernel (`uname -r`)**: `<upstream>-tb<N>`, e.g. `7.4.0-tb12`.
- **Repository and desktop releases**: Semantic `v0.x.y` during testing (e.g. `v0.5.0`, matching the `desktop-rust` workspace version `0.5.0`); date-based versioning may be considered once things stabilize. Release notes list component versions and state whether `boot_a` needs to be reflashed.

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
| Niri patches | GPL-3.0-or-later |
| libcamera patches | LGPL-2.1-or-later |
| Camera tuning files | CC0-1.0 |

Full license texts are in [`LICENSES/`](LICENSES/).
