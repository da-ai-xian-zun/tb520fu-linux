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

Other files:

- `pipewire-1.6.9-libcamera-0.8.patch`: builds PipeWire 1.6.9's libcamera plugin against libcamera 0.8;
- `51-tb520fu-cameras.conf`: WirePlumber rules giving the three cameras human-readable names;
- `build.sh`: builds and installs the camera stack on the tablet; see [Building from Source](../../docs/building.en.md#cameras).

Tuning files live in [`../tuning/`](../tuning/). Known limitations: no lens shading correction yet; auto white balance uses a gray-world algorithm and shifts on scenes dominated by a single color; autofocus meters only the center region with no tap-to-focus support.
