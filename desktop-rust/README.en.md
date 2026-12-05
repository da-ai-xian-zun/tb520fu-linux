[中文](README.md)

# desktop-rust

Rust desktop components for the Lenovo Yoga Pad Pro 12.7 (TB520FU), built for Niri and rendered with Vulkan.

| Directory | Contents |
|---|---|
| `crates/tb520fu-ui` | Shared foundation: Vulkan renderer, Wayland protocols (including `zwp_text_input_v3`), text shaping, icons, Pinyin, clipboard |
| `crates/tb520fu-shell` | Desktop shell: top bar, Control Center, isolated lock screen and standby display, notifications, app launcher, stylus annotation, integrated 3-in-1 on-screen keyboard (with voice key and live-caption bar), and cursor-following Pinyin candidate bar |
| `crates/tb520fu-osk` | Shared on-screen keyboard layout, Pinyin, and streaming ASR client library crate (compiled directly into `tb520fu-shell`) |
| `crates/tb520fu-daemon` | Fault-isolated dual system daemons: `tb520fu-safetyd` (power key, folio lid S3, stylus wireless charging, HBM/HDR, bypass charging) and `tb520fu-tuned` (EAS, refresh rate, auto-brightness, PPD, and JSONL scheduling/power telemetry) |
| `crates/tb520fu-sys` | Unified zero-fork system control library (with `flock` config locking): NetworkManager, BlueZ, PipeWire, PAM, default apps, Niri config, etc., with no GUI dependencies |
| `crates/tb520fu-settings` | System Settings app (Slint) |
| `crates/tb520fu-clipd` | Side-by-side clipboard, lazy file, and screen-layout sync daemon (v2 mutual HMAC-SHA256 challenge-response auth with `--accept-v1` rolling upgrade) |
| `crates/tb520fu-asr` | Local `sherpa-onnx` streaming speech-recognition daemon: PipeWire capture, on-demand `tb520fu-asr.socket` activation, and runtime `dlopen` loading (weights fetched separately via `scripts/fetch-model.sh`) |
| `crates/tb520fu-mcp` | Stdio MCP server: 8 zero-fork read-only system observation tools plus 5 opt-in `--allow-write` reversible desktop controls |
| `crates/tb520fu-kdeconnect` | Pure-Rust lightweight KDE Connect LAN protocol prototype (v7/v8 compatible, reversed-role control TLS, forward payload TLS, and ECDSA P-256 fingerprint pinning) |
| `crates/tb520fu-assistant` | Voice and circle-to-search multimodal assistant orchestrator (pluggable cloud model plus MCP tool calls, key stored in a `0600` file) |
| `fcitx5-addon/` | fcitx5 addon forwarding input-method candidates to the on-screen keyboard and candidate bar |
| `niri/`, `greetd/`, `systemd/`, `polkit/` | Niri config, greeter config, systemd units, and Polkit rules |

For build and installation steps, see [Building from Source](../docs/building.en.md#desktop) and [Desktop](../docs/desktop.en.md).

License: `tb520fu-settings` links against Slint's royalty-free/GPL edition and is licensed under GPL-3.0-only; all other components are MIT.
