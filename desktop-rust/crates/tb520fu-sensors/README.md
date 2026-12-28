# tb520fu-sensors (B5)

Pure userspace, hardware-free sensor policy crate for TB520FU:

* `ctm` — tcs3408 RGBC CCT → Planckian xy → Bradford chromatic adaptation →
  3×3 linear-RGB CRTC `CTM` (row-major, Niri `0003` convention + DRM `s31.32`
  fixed-point packing). Includes clamp, hysteresis, exponential smoothing and
  slew-rate limiting.
* `wake_unlock` — ads610x dToF `presence` (65614) / `wake_presence` (65619)
  presence-wake state machine (debounce, cooldown, face timeout, failure
  lockout) that hands off to a local face backend.
* `face` — `SCRFD + ArcFace` INT8 backend contract, L2-normalized embeddings,
  cosine/margin verification with zero-vector / NaN / dimension guards.
  `OnnxScrfdArcFaceBackend` honestly reports `Unavailable` when the INT8 ONNX
  models or runtime are absent and never fabricates inference results.
* `config` — disabled-by-default `SensorSettings` (TOML/JSON ready) plus an
  explicit `SecurityLevel::Weak` warning for the settings page.

## Security level (must be surfaced in settings UI)

The presence wake + local face path is **weak** and strictly weaker than 3D
structured-light / IR depth face unlock:

* photo/video spoofable RGB-only biometric, no liveness certification;
* off by default (`enabled = false`); requires a settings switch to enable;
* `config::SECURITY_WARNING_ZH` / `SECURITY_WARNING_EN` are ready-made warning
  strings; `PresenceWakeConfig::settings_row()` provides label + default + warning.

## Offline tests

```sh
cd desktop-rust
cargo test -p tb520fu-sensors --offline
```

30 unit tests + 2 integration tests (`tests/face_regression.rs` over
`tests/fixtures/face_regression.json`, all vectors **synthetic**).

## Settings integration snippet

`SensorSettings::default_toml()` is a drop-in `[sensors.*]` block for
`~/.config/tb520fu/config.toml` (both switches default off). The settings crate
can deserialize `SensorSettings` with `toml::from_str` and render
`presence_wake.settings_row()` as a switch with the weak-security warning.

## Missing assets / on-tablet work

No ONNX runtime (`ort`/ONNX Runtime aarch64) or INT8 model files are shipped
yet. Expected paths (override via `models_dir`):

* `/var/lib/tb520fu/face-models/scrfd_320_int8.onnx`
* `/var/lib/tb520fu/face-models/arcface_w600k_r50_int8.onnx`

See `waydroid/sensors/libssc-ext/packaging/doc/README.md` in the main repository for the QRTR sensor daemon packaging and live SM8650 stream status (`gyroscope`, `ambient_light`, `rgbc`, `proximity`, `presence`).
