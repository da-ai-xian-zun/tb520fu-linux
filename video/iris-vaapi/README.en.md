[中文](README.md)

# Video Hardware Decoding (VA-API)

Lets browsers, `mpv`, and GStreamer use the `qcom-iris` hardware video decoder through standard VA-API for H.264, HEVC (including 10-bit), VP9, and AV1 (including 10-bit).

Two parts are required:

1. **VA-API driver**: [radxa-pkg/qcom-va-driver](https://github.com/radxa-pkg/qcom-va-driver), built and installed on the tablet:

   ```bash
   meson setup build -Dbuildtype=release -Dcdsp_vpp=disabled --prefix=/usr --libdir=lib/aarch64-linux-gnu
   ninja -C build && sudo meson install -C build --no-rebuild
   ```

   Requires `libva-dev libdrm-dev libgbm-dev libegl-dev libgles-dev meson`. `libva` loads it automatically based on the DRM driver name without extra environment variables.

2. **Kernel patch**: `0009` (`0009-media-iris-HFI-gen2-VA-API-decode-support-and-parame.patch`) in [`kernel/patches/`](../../kernel/patches/), adding AV1 decode-order output and parameterized 4K60 decoder clock headroom and floor.

Firefox uses hardware decoding with its default settings. Do not mix this with kernel patches from other Iris VA-API trees—their handling of AV1 hidden frames is mutually incompatible.

## Test Scripts

- `vtest.sh <driver_dir> <driver_name> <clips_dir> [clip...]`: frame-by-frame comparison between VA-API hardware decode and software decode;
- `ffsample.sh [seconds]`: samples per-process CPU usage and decoder IRQ counts while Firefox is playing video.
