# 内核主题补丁系列（`7.3.6-tb8`）

相对纯上游 Linux `v7.3.6` 的 **11 个按子系统拆分的主题补丁**（共 153 个文件、约 `1.09 MiB`），替代原先的单体补丁、厂商功放大坨与旧版魔改音频栈，便于向 Linux 7.4/7.5+ 主线逐子系统 rebase 或按上游合入进度丢弃对应补丁。配套配置：`config-7.3.6-tb8`。

## 应用方式

```bash
git am 00*.patch
```

- 全部是 LF 行尾，可直接 `git am 00*.patch`。
- 设备树中的蓝牙地址已使用占位值 `00:00:00:00:00:00`，构建脚本会在编译 DTB 后按本机配置注入真实地址。
- 本系列已排除 `.config`、`.gitignore`、`initramfs.cpio`、`build/`、`*.orig` 与历史临时脚本，在纯上游 `v7.3.6` 上逐个 `git am` 后，得到的源码树与 `7.3.6-tb8`（`868c69b70`）逐字节一致。

## 主题拆分清单

| 序号 | 补丁 | 文件数 | 内容 |
|---|---|---:|---|
| 01 | `0001-arm64-dts-qcom-add-Lenovo-TB520FU-board-DTS-built-in.patch` | 10 | TB520FU 设备树（上游风格 TDM 音频时钟/时隙、BWMON、四级 EAS、Adreno 750 降压 OPP、面板 L11B/L13B 供电、共享功放复位 regulator）与内建 FDT/boot_marks |
| 02 | `0002-drm-msm-display-panel-NT36532-DP-DSC-quadpipe-seamle.patch` | 31 | NT36532 2944×1840（30/60/120/144 Hz）面板与可选 VDD/VCI 供电、双 DSI 无缝 VFP 切帧、DP DSC 四管线、DSI PHY S3 修复与 KTZ8866 HBM |
| 03 | `0003-drm-msm-devfreq-opt-in-proportional-simple_ondemand-.patch` | 3 | `simple_ondemand` 显式 `bool proportional` opt-in 与 Adreno GPU 参数化比例调频 / boost 封顶 |
| 04 | `0004-input-add-NT36523-NT36532-touch-pen-Lenovo-Pogo-keyb.patch` | 18 | NT36532 触控与手写笔（含 `drm_panel_follower` 排序）、联想磁吸键盘 SERDEV 与 Goodix GF3626 指纹（`CAP_NET_ADMIN` 门控） |
| 05 | `0005-ASoC-qcom-upstream-AudioReach-TDM-AW88461-SmartPA-an.patch` | 11 | 回到上游 `v7.3.6` 音频栈（零改 `apr`/`q6apm`/`wcd939x`），仅保留 AudioReach TDM sink/source 支持、主线风格 6 颗 AW88461 功放（probe 单次解析 ACF + `min_atten_reg=128` 硬件衰减天花板）与干净的 S3 停图/放时钟/恢复 |
| 06 | `0006-power-cpufreq-qcom_battmgr-Lenovo-Qi-bypass-extensio.patch` | 2 | `qcom_battmgr` 联想 0x60 旁路/笔充扩展与 `qcom-cpufreq-hw` EPSS X4 Boost |
| 07 | `0007-usb-pcie-ufs-serial-net-TB520FU-Type-C-PS5169-S3-fix.patch` | 19 | PS5169 方向感知、QMP DP-only、DWC3 UTMI、UCSI、UFS/PCIe/GENI S3 修复、UFS 主机使能失败诊断打印、蓝牙参数校验与 `virt_wifi` netns 热修 |
| 08 | `0008-media-regulator-add-TB520FU-cameras-GC13A0-GC13A2-SC.patch` | 15 | 前后摄（GC13A0/GC13A2/SC202CS/DW9768）、CAMSS CSID gen3 与按需断电的 WL2868C 相机 PMIC 驱动 |
| 09 | `0009-media-iris-HFI-gen2-VA-API-decode-support-and-parame.patch` | 11 | Qualcomm Iris HFI gen2 VA-API 补丁组与参数化 4K60 解码时钟余量/下限 |
| 10 | `0010-tee-qcom-qcomtee-16M-CMA-1M-outbound-buffers-and-64-.patch` | 14 | `qcomtee` 16 MiB CMA 清零/上限、1 MiB outbound 缓冲与 64 位 MDT TA 加载器 |
| 11 | `0011-tb520fu-Waydroid-ZUI-BPF-UTS-SELinux-support-and-sta.patch` | 19 | Waydroid ZUI BPF/UTS/SELinux 支持与默认关闭的 `static_key` 零开销冷路径钩子骨架（procfs/mountinfo/statfs/commoncap/selinuxfs/init-sid） |
