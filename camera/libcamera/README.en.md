[中文](README.md)

# Cameras: libcamera Patches

Based on upstream libcamera `08c7982` (0.8.0), building only the `simple` pipeline handler and software ISP.

| Patch | Description |
|---|---|
| `0001` | Manual focus control in the `simple` pipeline (from Osilvfe in the iceland-mainline project) |
| `0002` | Sensor gain helpers for GC13A0, GC13A2, SC202CS, and SC820CS so the software ISP can run full auto-exposure |
| `0003` | Power the VCM focus actuator only while streaming |
| `0004` | Read default gamma, contrast, and saturation from tuning files in the software ISP |
| `0005` | Compute a focus figure of merit in software ISP statistics |
| `0006` | Contrast-detect autofocus in the `simple` pipeline: continuous AF by default, with single-shot and manual focus also supported |
| `0007` | 16×12 focus grid with `AfMetering`/`AfWindows` tap-to-focus and 2-frame sensor exposure/gain delays |
| `0008` | Single-pass `DebayerEGL` 2D `17×13×4` (R/Gr/Gb/B) GPUISP lens shading correction shader (`APPLY_LSC_2D`) |

Other files:

- `pipewire-1.6.9-libcamera-0.8.patch`: builds PipeWire 1.6.9's libcamera plugin against libcamera 0.8;
- `51-tb520fu-cameras.conf`: WirePlumber rules giving the three cameras human-readable names;
- `build.sh`: builds and installs the camera stack on the tablet; see [Building from Source](../../docs/building.en.md#cameras).

Default tuning files live in [`../tuning-chromatix/`](../tuning-chromatix/) (2D lens shading tables and temperature-calibrated Bayesian AWB; the earlier gray-world baseline is kept in [`../tuning/`](../tuning/)). Set `LIBCAMERA_SOFTISP_LSC2D=0` to fall back to the 17×17 shader path.
