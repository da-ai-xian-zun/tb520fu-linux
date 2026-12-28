[中文](waydroid-zui.md)

# Running Stock ZUI in Waydroid

> Work in progress. ZUI 18.5 boots inside the container and responds to touch input, while remaining functionality is still incomplete and not ready for daily use. The container setup scripts are still changing frequently and are not included in this repository yet; they will be published once they stabilize.

## What This Is

[Waydroid](https://waydro.id/) normally runs LineageOS images. This effort replaces them with the tablet's own stock ZUI system images so Android apps running under Linux see an environment as close to factory firmware as possible.

You must extract the system images from your own tablet; this project does not distribute any ZUI files.

## Approach

Stock ZUI was not built to run inside a container, so most adjustments live on the container side:

- Switch to ZUI's `system` and `vendor` images and patch around boot blockers encountered in a container environment;
- Translate Waydroid touch, pointer, and keyboard events into virtual input devices expected by stock ZUI;
- Provide a temporary software KeyMint service so ZUI's keystore stack can finish starting;
- Present a kernel release string inside the container matching stock firmware;
- Rotate the portrait output and `Display 0` to match the host, so portrait apps composite 1:1 onto the Niri column instead of relying on the container's desktop mode.

## Kernel Support

This project's kernel patch series and config already include the kernel features needed by the ZUI container:

- SELinux (enabled in permissive mode; the container cannot flip the host into enforcing);
- `dm-verity`, used by ZUI to activate APEX modules;
- Per-container kernel release string override;
- PID-namespace isolation for BPF objects so the container cannot see host BPF programs or maps.

## Caution

**Always mount `/sys` read-only inside the container (`sys:ro` in LXC).** ZUI's init scripts write directly to hardware sysfs knobs, including host UFS power management settings; leaving `/sys` writable previously prevented storage from resuming after suspend and forced the host root filesystem read-only. Read-only `/sys` is Waydroid's default—do not change it to writable when editing container configs.
