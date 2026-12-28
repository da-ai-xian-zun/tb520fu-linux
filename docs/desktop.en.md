[中文](desktop.md)

# Desktop

The desktop combines the Niri compositor with a set of Rust programs in [`desktop-rust/`](../desktop-rust/README.en.md), designed around tablet touch interaction and rendered with Vulkan.

## Components

| Program | Role |
|---|---|
| `tb520fu-shell` | Desktop shell: top bar (30 FPS `wl_shm` media EQ subsurface and `拼`/`EN` IME badge), Control Center, notifications, live-reloading app launcher, system tray, clipboard history, stylus screenshot annotator, screen recorder, quick notes, posture-driven 3-in-1 OSK, cursor-following Pinyin bar, pre-suspend MPRIS pause, wallpaper |
| `tb520fu-lock` | Isolated lock screen and `greetd` greeter (`ext-session-lock-v1` Fail-Closed isolation across all outputs, synced with `logind` `LockedHint`) |
| `tb520fu-settings` | 12-page System Settings: network and airplane mode, Bluetooth, display (HDR), sound, appearance & Niri window customization, Control Center tile editor, shortcuts & corner gestures, notifications and focus, battery and power (bypass-charge threshold), stylus and keyboard, side-by-side link & containers, autostart and config snapshot rollback |
| `tb520fu-safetyd` | Hardware safety daemon (runs as root with systemd watchdog and `0600` socket checks): power key, folio lid S3 sleep with dark-resume filtering, magnetic stylus wireless charging, HBM thermal/duty-cycle budget and HDR backlight, bypass power delivery, mute LED, torch, and reboot to Android |
| `tb520fu-tuned` | Performance and display tuning daemon (fault-isolated from `safetyd`): orthogonal dual-budget EAS / RT `uclamp` scheduling, `SAC305` thermal low-pass filtering, big/little island isolation, 30/60/120 Hz refresh policy, auto-brightness and PPD integration, and JSONL telemetry ([`tools/telemetry-report.py`](../tools/telemetry-report.py)) |
| `tb520fu-clipd` | Side-by-side link daemon (`rustls` TLS 1.3 mutual certificate pinning / WireGuard tunnel auth): text/image/lazy-file `TransferSession` sync; `--mesh` enters side-by-side v3 decentralised, wired-first P2P multi-hop group control (discovery, multi-hop routing, `silentPLUG` PipeWire audio matrix, acoustic alignment) |
| `tb520fu-link-panel` | Standalone side-by-side console ([`desktop-rust/crates/tb520fu-link`](../desktop-rust/README.en.md)): node topology and 2D arrangement canvas, unified volume mixer, latency compensation and one-tap acoustic alignment; distributed separately by the cluster deployment scripts and not part of the installer list |
| `tb520fu-asr` | Socket-activated local `sherpa-onnx` streaming speech-recognition daemon (PipeWire capture + `$XDG_RUNTIME_DIR/tb520fu-asr.sock`, feeding the OSK voice key and shell live-caption bar) |
| `tb520fu-kdeconnect` | Pure-Rust lightweight KDE Connect LAN protocol prototype (UDP discovery, v7/v8 reversed-role TLS, ECDSA P-256 certificate pinning, pairing, clipboard, notifications, and file transfer) |
| `fcitx5-addon/` | fcitx5 addon forwarding input-method candidates to the shell |

Control Center provides quick Wi‑Fi and Bluetooth selection, volume and brightness sliders, common toggles, and "Reboot / Reboot to Android / Power off" actions.

The right side of the top bar renders background tray icons (StatusNotifierItem / `org.kde.StatusNotifierWatcher`) and opens each app's own DBusMenu (including submenus and check items) on tap, with zero process forks and zero polling. Privileged actions delegate to the system's standard Polkit authentication agent and `49-tb520fu-settings.rules` (`seat0` `wheel`/`sudo` local session rules) rather than a custom password dialog.

## Niri

Requires Niri built with this project's patches (see [Building from Source](building.en.md#niri)). The patches add multi-finger pinch for the overview, multi-finger swipes across columns and workspaces, touch dragging on window pills and column dividers, touchpad gestures, IME cursor coordinate sharing, and stylus tap-to-open OSK; see [Touch and Touchpad Gestures](gestures.en.md).

They also provide eye-care and reading modes (driven via the display hardware color transformation matrix) and internal panel HDR (see [Hardware Notes](hardware.en.md#hdr)).

Niri configuration files are in [`desktop-rust/niri/`](../desktop-rust/niri/), and greeter configuration is in [`desktop-rust/greetd/`](../desktop-rust/greetd/).

## Installation

1. Build the desktop binaries (see [Building from Source](building.en.md#desktop)). The installer takes 7 required programs from `desktop-rust/dist/aarch64/`: `tb520fu-safetyd`, `tb520fu-tuned`, `tb520fu-daemon`, `tb520fu-osk`, `tb520fu-shell`, `tb520fu-lock`, and `tb520fu-settings`; it stops if any is missing. `tb520fu-asr`, `tb520fu-clipd`, and `tb520fu-kdeconnect` are optional and are installed only when present; the side-by-side console `tb520fu-link-panel` is distributed separately by the cluster deployment scripts (or installed together via `tb520fu-desktop-shell` in the `[tb520fu]` Arch Linux repository).
2. Run on the tablet:

   ```bash
   sudo TB520FU_USER=<your_username> ./desktop-rust/install-on-tablet.sh --with-deps --with-fcitx-addon
   ```

   - `--with-deps`: also install required Debian packages;
   - `--with-fcitx-addon`: build and install the fcitx5 addon.

The script installs the binaries, systemd units, greetd config, Niri config, least-privilege udev `uaccess` rules, and Polkit rules. If `desktop-rust/assets/wallpaper.jpg` is present it is installed too; no wallpaper is shipped in the repository.

To undo the installation:

```bash
sudo ./desktop-rust/install-on-tablet.sh --rollback
```

## Services

| Unit | Scope |
|---|---|
| `tb520fu-safetyd.service`, `tb520fu-tuned.service` | System services (fault-isolated dual daemons) |
| `tb520fu-ufs-watch.service` | System service: passively monitors UFS link health and kernel logs across suspend/resume into `/dev/shm` tmpfs |
| `tb520fu-shell.service`, `tb520fu-idle.service`, `tb520fu-clipd.service` | User services started with the graphical session (the on-screen keyboard is built into `tb520fu-shell`) |
| `tb520fu-asr.socket`, `tb520fu-asr.service` | On-demand socket-activated user service for local streaming speech recognition |

`tb520fu-idle` handles idle screen locking; its configuration is stored in `~/.config/tb520fu/idle.conf`.
