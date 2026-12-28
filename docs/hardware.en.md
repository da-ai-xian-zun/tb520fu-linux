[中文](hardware.md)

# Hardware Notes

How each hardware block works under Linux and its current limitations. For a quick summary table, see [Hardware Status](../README.en.md#hardware-status).

## Display

- 2944×1840 panel with seamless `30 / 60 / 120 Hz` VFP refresh switching (no black-frame flicker or touch reset), driven by mainline `drm/msm` (dual-DSI with DSC); panel `L11B`/`L13B` rails power down automatically on DPMS off. Integer `scale 2.0` is recommended in Niri.
- Adreno 750 GPU running Mesa Freedreno (OpenGL) and Turnip (Vulkan), with parameterized proportional DVFS.
- 144 Hz is not supported: the touchscreen's stylus mode is calibrated only for 120 Hz and reports no pen coordinates at 90 Hz or 144 Hz.
- High Brightness Mode (HBM): write `0`, `1`, or `2` to `/sys/class/backlight/ktz8866-backlight/hbm`. It resets to `0` automatically on timeout, screen blanking, or suspend.
- Four-way gravity auto-rotation: `tb520fu-shell` follows the `iio-sensor-proxy` orientation and rotates the Niri output to `0`/`90`/`180`/`270`, laying out every non-floating tiled column at 100% width in portrait and restoring 50% in landscape.
- **Do not read** `/sys/kernel/debug/dri/1/crtc-0/state`—reading it touches protected registers.

## HDR

The internal panel itself is an SDR panel. Niri's HDR patch uses backlight headroom to render HDR highlights: when HDR content is visible on screen, it raises the hardware backlight and scales down SDR regions proportionally so standard content stays at the same perceived brightness. Enable it in Niri's config:

```kdl
output "DSI-1" {
    hdr {
        panel-peak-luminance 900
    }
}
```

`900` requires `tb520fu-safetyd` to drive backlight HBM; use `650` if you are not running `tb520fu-safetyd`. There is also an HDR toggle on the Display page in System Settings.

Recommended `mpv` configuration for HDR and 4K playback:

```ini
vo=gpu-next
profile=fast
gpu-context=waylandvk
target-colorspace-hint=yes
hwdec=vaapi
```

## External Display

- Outputs DisplayPort over USB‑C with DSC support, up to 4K 144 Hz.
- 10-bit color output and DisplayPort audio are not supported yet.
- Touch and stylus input always map to the internal display.

## Audio

- The kernel audio stack stays on upstream `v7.4` with only minimal topical patches (AudioReach TDM sink/source support and clean S3 stream-graph suspend/resume). Six Awinic AW88461 speaker amplifiers (mainline-style `aw88461` driver reusing mainline `aw88395_lib` with single ACF parse at I2C probe) and two built-in microphones work via ALSA UCM profiles ([`audio/`](../audio/)), allowing ADSP deep sleep and seamless audio resume across S3 suspend during active playback.
- The kernel driver enforces a default hardware attenuation ceiling (`min_atten_reg=128`, roughly `-12 dB`), paired with PipeWire speaker protection in [`system/`](../system/) (software gain capped at 0 dB plus a 200 Hz high-pass filter).
- Bluetooth LE Audio headsets and USB audio interfaces are supported.
- With several devices in side-by-side mode, the audio matrix in [`desktop-rust/crates/tb520fu-link`](../desktop-rust/README.en.md) can group their speakers: sub-millisecond phase-locked playback, a unified Windows-style volume mixer with per-device latency compensation, and one-tap acoustic alignment through a `900–6500 Hz` chirp sweep (two consecutive runs repeat within `< 0.15 ms`).

## Touchscreen, Stylus, and Keyboard

- Multi-touch works out of the box; paired with the Niri patches it supports pinch-to-overview and multi-finger column/workspace swipes—see [Touch and Touchpad Gestures](gestures.en.md).
- Stylus hover, pressure sensitivity, and tapping text inputs to bring up the on-screen keyboard work; attaching the stylus magnetically to the tablet charges it wirelessly (starts below 85%, stops at 90%) under `tb520fu-safetyd`. Stylus haptics are not supported yet, and side buttons are unmapped.
- Keyboard folio: keys, Caps Lock LED, and touchpad work; folding the cover behind the tablet switches to tablet mode and disables the touchpad. The split-screen, star, and app keys report `KEY_PROG1`–`KEY_PROG3` and are unbound by default.

### Syncing Stylus Bluetooth Pairing Keys

Android and Linux share the same Bluetooth MAC address, so a single stylus pairing can work across both OSes. Re-pairing the stylus in either OS invalidates the link key stored in the other, causing repeated disconnect loops. Sync the key from Android into Linux:

1. Pull `/data/misc/bluedroid/bt_config.conf` from Android (requires root);
2. Run `sudo python3 tools/bt-sync-android-keys.py bt_config.conf` on Linux.

## Suspend and Power

- Suspend-to-RAM (S3) works. The power key, keyboard folio lid, and RTC alarms wake the tablet and turn the display back on automatically.
- Closing the keyboard folio suspends to S3 on battery, while closing the lid on external power locks and blanks the panel without forcing S3 ([`system/overlay/etc/systemd/logind.conf.d/10-tb520fu-lid.conf`](../system/overlay/etc/systemd/logind.conf.d/10-tb520fu-lid.conf), avoiding repeated suspend loops against periodic container wake alarms). Five minutes of inactivity locks the screen by default without auto-suspending.
- `tb520fu-ufs-watch.service` ([`tools/ufs-watch.sh`](../tools/ufs-watch.sh)) passively logs UFS link counters and kernel messages into `/dev/shm` tmpfs across every resume and can stream them over `usb0` TCP port `19999` with zero disk I/O; [`tools/ufs-resume-stress.sh`](../tools/ufs-resume-stress.sh) provides automated RTC wake stress testing.
- CPU scales up to 3.3 GHz (Cortex-X4 prime core), retaining factory thermal limits.
- Charging negotiation runs in device firmware, so USB PD fast charging behaves the same as on Android. The "Battery & Power" page in System Settings offers bypass power delivery: charging stops at 90% while external power feeds the system directly, and resumes once battery level drops to 85%.

## Wi‑Fi and Bluetooth

- Wi‑Fi and Bluetooth are provided by the WCN7850 combo chip.
- Both factory MAC addresses must be configured per unit: the Bluetooth address is patched into the DTB at kernel build time, and the Wi‑Fi MAC is applied via a systemd `.link` file (see [`device.conf.example`](../device.conf.example)). Left unconfigured, Wi‑Fi falls back to a random MAC on every boot.
- Use BlueZ 5.88 or newer; older versions have issues with LE Audio and stylus BLE connections.

## USB‑C

- Automatic host/device role switching: acts as a USB 3 host for flash drives, wireless dongles, and USB DACs, and switches to device mode when plugged into a PC.
- Device mode negotiates up to `SuperSpeed Plus` (`10 Gbps`) over a full-featured USB 3.x cable and exposes both a serial console (ACM) and a high-speed point-to-point USB network interface (NCM, `usb0`) used for side-by-side input/clipboard/file sharing and zero-disk log export.

## Sensors

Accelerometer (four-way gravity auto-rotation) and ambient light sensor (auto-brightness) work via the ADSP sensor hub, requiring `hexagonrpcd`, `libssc`, and an `iio-sensor-proxy` build with libssc support. Gyroscope, proximity, and other sensors are not wired up yet.

## Cameras

- Three cameras: rear main (GC13A0, with autofocus), rear macro (SC202CS), and front (GC13A2).
- Driven via upstream libcamera's `simple` pipeline and GPU-accelerated software ISP, exposed to apps through PipeWire.
- Image quality is still being tuned: lens shading correction is not implemented yet, causing color casts near edges and vignette in the corners.

## Video Hardware Decoding

H.264, HEVC, VP9, and AV1 hardware decoding work via VA-API. Firefox uses hardware decode out of the box; see [HDR](#hdr) above for `mpv` settings.

## Hardware Not Present

This device has no NFC and no chassis vibration motor.
