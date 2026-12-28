[中文](README.md)

# desktop-rust

Rust desktop components for the Lenovo Yoga Pad Pro 12.7 (TB520FU), built for Niri and rendered with Vulkan.

| Directory | Contents |
|---|---|
| `crates/tb520fu-ui` | Shared foundation: Vulkan renderer, Wayland protocols (including `zwp_text_input_v3`), text shaping, icons, Pinyin, clipboard |
| `crates/tb520fu-shell` | Desktop shell: top bar, Control Center, isolated lock screen and standby display, notifications, app launcher, stylus annotation, integrated 3-in-1 on-screen keyboard (with voice key and live-caption bar), and cursor-following Pinyin candidate bar |
| `crates/tb520fu-osk` | Shared on-screen keyboard layout, Pinyin, and streaming ASR client library crate (compiled directly into `tb520fu-shell`) |
| `crates/tb520fu-daemon` | Fault-isolated dual system daemons: `tb520fu-safetyd` (power key, folio lid S3 with background dark-resume filtering, stylus wireless charging, HBM/HDR, bypass charging) and `tb520fu-tuned` (orthogonal dual-budget EAS scheduling, `SAC305` thermal low-pass filtering, refresh rate, auto-brightness, PPD, and JSONL telemetry) |
| `crates/tb520fu-sys` | Unified zero-fork system control and posture library (2-in-1 posture state, declarative config snapshot rollback, `0700/0600` secret vault, structured logging, NetworkManager, BlueZ, PipeWire, Niri config, etc., with no GUI dependencies) |
| `crates/tb520fu-settings` | 12-page System Settings app (pure Vulkan via `tb520fu-ui`) |
| `crates/tb520fu-link` | Side-by-side v3 decentralised, wired-first P2P multi-hop group-control library: dual-stack discovery, `carrier` gating, multi-hop routing, `rustls` TLS 1.3 / ChaCha20-Poly1305 transport, alternating key-parity anti-stuck-key guard, 2D arrangement canvas, `silentPLUG` PipeWire audio matrix, and one-tap acoustic alignment; ships `tb520fu-link-panel` |
| `crates/tb520fu-clipd` | Side-by-side clipboard, lazy file, and screen-layout sync daemon (`rustls` TLS 1.3 mutual certificate pinning / WireGuard tunnel auth; `--mesh` enables side-by-side v3 group control sharing topology and the audio matrix with `tb520fu-link`) |
| `crates/tb520fu-asr` | Local `sherpa-onnx` streaming speech-recognition daemon: PipeWire capture, on-demand `tb520fu-asr.socket` activation, and runtime `dlopen` loading (weights fetched separately via `scripts/fetch-model.sh`) |
| `crates/tb520fu-kdeconnect` | Pure-Rust lightweight KDE Connect LAN daemon (v7/v8 compatible, reversed-role control TLS 1.3, forward payload TLS 1.3, and ECDSA P-256 fingerprint pinning) |
| `crates/tb520fu-sensors` | Pure-userspace sensor policy crate: `tcs3408` ambient CCT Bradford chromatic-adaptation matrix and presence wake policy (compiled into `tb520fu-tuned`) |
| `fcitx5-addon/` | fcitx5 addon forwarding input-method candidates to the on-screen keyboard and candidate bar |
| `niri/`, `greetd/`, `systemd/`, `polkit/` | Niri config, greeter config, systemd units, and Polkit rules |

For build and installation steps, see [Building from Source](../docs/building.en.md#desktop) and [Desktop](../docs/desktop.en.md).

License: All 11 crates in `desktop-rust` and `fcitx5-addon/` are licensed under MIT.
