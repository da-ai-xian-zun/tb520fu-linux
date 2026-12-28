# 内核主题补丁系列（`7.4.0-tb12`）

相对纯上游 Linux `v7.4` 的 **17 个按子系统拆分的主题补丁**（共 165 个文件），替代早期的单体补丁、厂商功放大坨与旧版魔改音频栈，便于向后续主线版本逐子系统 rebase 或随上游合入进度直接丢弃对应补丁。配套配置：`config-7.4.0-tb12`（开启 `CONFIG_ZRAM_WRITEBACK=y`、`CONFIG_ZRAM_BACKEND_LZ4=y`、`CONFIG_ZRAM_BACKEND_ZSTD=y`、`CONFIG_UDMABUF=y`；`7.3.6` 回滚基线 `config-7.3.6-tb11` / `tb10` / `tb9` / `tb8` 一并保留）。

## 应用方式

```bash
git am 00*.patch
```

- 全部是 LF 行尾，可在纯上游 `v7.4` 源码树上直接 `git am 00*.patch`。
- 设备树中的蓝牙地址已使用占位值 `00:00:00:00:00:00`，构建脚本会在编译 DTB 后按本机配置注入真实地址。
- 相对 `v7.3.6` 时期已由上游 `v7.4` 合入并自动剔除的冗余项包括：`ufs-qcom` lane 时钟双关防护、`fsa4480` DP+USB 并发翻转、`ucsi` `!PARTNER_FLAG_ALT_MODE` 守卫、`hci_core.h` 乘法溢出校验，以及 `q6apm-dai` 满环指针、SoundWire 关钟前禁中断、`audioreach` S24_LE/mixer、`drm/msm/a6xx` 挂起复位抢占记录、`f_ncm` UAF、`fastrpc` 无锁 `put_work` 与 `qcom-iris` VPU4x 硬件编码器。

## 主题拆分清单

| 序号 | 补丁 | 文件数 | 内容 |
|---|---|---:|---|
| 01 | `0001-arm64-dts-qcom-add-Lenovo-TB520FU-board-DTS-built-in.patch` | 10 | TB520FU 设备树（上游风格 TDM 音频时钟/时隙、BWMON、四级 EAS、面板 L11B/L13B 供电、共享功放复位 regulator）与内建 FDT/boot_marks |
| 02 | `0002-drm-msm-display-panel-NT36532-DP-DSC-quadpipe-seamle.patch` | 31 | NT36532 2944×1840（30/60/120/144 Hz）面板与可选 VDD/VCI 供电、双 DSI 无缝 VFP 切帧、DP DSC 四管线、DSI PHY S3 修复与 KTZ8866 HBM |
| 03 | `0003-drm-msm-devfreq-opt-in-proportional-simple_ondemand-.patch` | 3 | `simple_ondemand` 显式 `bool proportional` opt-in 与 Adreno GPU 参数化比例调频 / boost 封顶 |
| 04 | `0004-input-add-NT36523-NT36532-touch-pen-Lenovo-Pogo-keyb.patch` | 18 | NT36532 触控与手写笔（含 `drm_panel_follower` 排序）、联想磁吸键盘 SERDEV 与 Goodix GF3626 指纹（`CAP_NET_ADMIN` 门控） |
| 05 | `0005-ASoC-qcom-upstream-AudioReach-TDM-AW88461-SmartPA-an.patch` | 11 | 上游 `v7.4` 音频栈之上仅保留 AudioReach TDM sink/source 支持、主线风格 6 颗 AW88461 功放（probe 单次解析 ACF + `min_atten_reg=128` 硬件衰减天花板）与 S3 停图/放时钟/恢复 |
| 06 | `0006-power-cpufreq-qcom_battmgr-Lenovo-Qi-bypass-extensio.patch` | 2 | `qcom_battmgr` 联想 0x60 旁路/笔充扩展与 `qcom-cpufreq-hw` EPSS X4 Boost |
| 07 | `0007-usb-pcie-ufs-serial-net-TB520FU-Type-C-PS5169-S3-fix.patch` | 15 | PS5169 方向感知、QMP DP-only、DWC3 UTMI、UCSI、UFS/PCIe/GENI S3 修复、UFS 主机使能失败诊断打印与 `virt_wifi` netns 热修 |
| 08 | `0008-media-regulator-add-TB520FU-cameras-GC13A0-GC13A2-SC.patch` | 15 | 前后摄（GC13A0/GC13A2/SC202CS/DW9768，已适配 `v7.4` `v4l2_subdev_client_info` 签名）、CAMSS CSID gen3 与按需断电的 WL2868C 相机 PMIC 驱动 |
| 09 | `0009-media-iris-HFI-gen2-VA-API-decode-support-and-parame.patch` | 11 | Qualcomm Iris HFI gen2 VA-API 解码格式扩展与参数化 4K60 解码时钟余量/下限 |
| 10 | `0010-tee-qcom-qcomtee-16M-CMA-1M-outbound-buffers-and-64-.patch` | 14 | `qcomtee` 16 MiB CMA 清零/上限、1 MiB outbound 缓冲与 64 位 MDT TA 加载器 |
| 11 | `0011-tb520fu-Waydroid-ZUI-BPF-UTS-SELinux-support-and-sta.patch` | 19 | Waydroid ZUI BPF/UTS/SELinux 支持与默认关闭的 `static_key` 零开销冷路径钩子骨架（procfs/mountinfo/statfs/commoncap/selinuxfs/init-sid） |
| 12 | `0012-input-lenovo-keyboard-mic-mute-LED-heartbeat-reverse.patch` | 1 | 键盘 MCU 心跳 `bit3` 麦克风静音灯对账（`mask 0x0d`）、`15 03 02 01 00/01` 反折姿态与直连合盖霍尔联合判定 `SW_TABLET_MODE`、反折时抑制背面误触输入与只读 sysfs |
| 13 | `0013-usb-input-arm64-dts-tb520fu-dwc3-device-SS-pipe-clk-.patch` | 4 | DWC3 `qcom,device-ss-pipe-clk-quirk`（设备模式切回 QMP PIPE 时钟解锁 USB3 10 Gbps）、NT36523 手写笔 `pen_mode/pen_uplink/pen_feature` SPI sysfs 与 Gunyah DT 节点 |
| 14 | `0014-arm64-setup-sync-Gunyah-RM-capids-from-bootloader-FD.patch` | 1 | `CONFIG_ARM64_BUILTIN_FDT` 早期启动从 U-Boot `x0` 传入的 ABL FDT 自动同步每冷启动随机化的 Gunyah RM 16B `reg`（`tx_capid`/`rx_capid`）、中断与节点后缀 |
| 15 | `0015-drm-msm-dpu-tb520fu-ENTER_IDLE-pending-frame-fix-DSP.patch` | 5 | DPU 视频模式 `656e6073024e` `frame_pending` 恢复静态 `ENTER_IDLE`、`MR!251` 外接 DP DSPP 无损回退、`85ed774d54ab` `gamma_lut` 越界校验与容器 `statx` 6.8+ 标志剥离 |
| 16 | `0016-ASoC-drm-msm-thermal-tee-dts-tb520fu-AudioReach-GPU-.patch` | 24 | `q6apm-dai` 停流 GLINK 死锁修复、LPASS/SoundWire/LPI S3 挂起、Adreno 逐环抢占 hangcheck 与恢复原厂 310..834 MHz GPU 电压、TSENS 下限屏蔽、`qseecom_tee` UAF/引用修复与层次化 `pid_ns` 锚定 |
| 17 | `0017-ASoC-qcom-aw88461-fix-32-bit-TDM-media-format-data-o.patch` | 5 | 修复 32-bit TDM 后端 `MFC`/`HW_EP_MF` 16-bit 错包导致的爆破电音与右声道静音、开启 `TDM_SINK` `ctrl_data_out_enable=1`，并在双时隙立体声模式下把 6 颗 `AW88461`（4 高音 + 2 低音）`RXL/RXR` 对齐到时隙 `0/1` 同时保留各自独立 IV 反馈 TX 时隙 `0..5` |
