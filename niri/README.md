# TB520FU Niri 补丁集

## 当前在役版本（HDR 分支）

构建脚本：[`build-niri-hdr.sh`](build-niri-hdr.sh)

- **基线**：`losnoco/niri` (`color-management-features` @ `8d2ecca6`) + `losnoco/smithay` (`color-management-features` @ `b2d26fe7`)
- **上游迁移策略**：待 `YaLTeR/niri` 上游正式合入 `wp_color_management_v1` / HDR 管线后再整体 rebase 下列 9 个独立补丁。

### 补丁清单（按应用顺序）

| 补丁 | 目标仓 | 职责 |
|---|---|---|
| `smithay-0001-expose-text-input-rect.patch` | `smithay` | 暴露 `zwp_text_input_v3` 光标矩形给合成器 |
| `0001-tb520fu-panel-EDR-backlight-headroom-HDR-for-SDR-onl.patch` | `niri` | SDR-only DSI 面板 EDR 背光 headroom（对接 `tb520fu-tuned` `edr` 命令）与 10-bit probe 修复 |
| `0002-tb520fu-touchscreen-pinch-overview.patch` | `niri` | 触屏多指捏合进出 Overview |
| `0003-tb520fu-touch-swipe-and-oskgate.patch` | `niri` | 三/四/五指手势与 `TouchGateShm` 软键盘防误弹 |
| `0004-tb520fu-glass-ctm-clean-overview.patch` | `niri` | 硬件 CTM 护眼色温 / 阅读模式与无边框 Overview |
| `0005-tb520fu-touch-window-and-touchpad.patch` | `niri` | 顶中磨砂窗口胶囊条、分栏缝/浮动窗触控拖拽与触控板三指手势 |
| `0006-tb520fu-scale-to-fit.patch` | `niri` | `window-rule { scale-to-fit true }`（Waydroid 2944×1840 等比缩放） |
| `0007-tb520fu-smart-pill-avoidance.patch` | `niri` | 异步 GLES PBO 顶栏扫描智能胶囊避让 |
| `0008-tb520fu-ime-caret-and-pen-tap.patch` | `niri` | `TouchGateShm` 扩展：活跃焦点输入框屏幕绝对光标矩形 + 手写笔点按自动唤起软键盘 |
