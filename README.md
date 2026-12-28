[English](README.en.md)

# tb520fu-linux

让联想 Yoga Pad Pro 12.7（TB520FU，骁龙 8 Gen 3）运行主线 Linux，并与原厂 Android 双系统共存。

*Mainline Linux for the Lenovo Yoga Pad Pro 12.7 (TB520FU, Snapdragon 8 Gen 3), dual-booting with stock Android. [English documentation](README.en.md) is available.*

开机时由 U-Boot 菜单选择进入 Linux 或 Android。Linux 一侧支持 Arch Linux（`aarch64`）与 Debian 13，搭配 Niri 桌面，外壳、屏幕键盘和系统设置用 Rust 编写。

如果你不需要本仓的自研 Rust/Vulkan 桌面组件与安卓容器适配，只想运行一套除必要板级驱动与硬件保护外不引入多余自研代码的纯净原装 Debian，可前往副仓 **[tb520fu-debian](https://github.com/da-ai-xian-zun/tb520fu-debian)**。

> 项目处于早期阶段。仓库提供内核补丁、设备树、引导程序、桌面组件和系统配置，暂时还没有安装程序；系统的组成和准备工作见 [安装概览](docs/install.md)。

## 主要功能

- **为平板打造的 Niri 桌面**（[`desktop-rust/`](desktop-rust/)）：用 Rust 编写的一整套桌面组件，搭配 Niri 使用。
  - 顶栏与控制中心：Wi‑Fi、蓝牙、亮度、音量、电源与一键重启进 Android、SNI 系统托盘、30 FPS 独立 `wl_shm` 媒体音柱与原生 `拼`/`EN` 输入法徽章；
  - 独立锁屏与登录器 `tb520fu-lock`（与外壳进程隔离，严格遵守 `ext-session-lock-v1` Fail-Closed 契约）、配合系统标准 Polkit 认证代理、应用菜单热刷新、图文剪贴板历史悬浮窗、5 工具手写笔截图标注、60fps 红胶囊录屏与便签；
  - 合入外壳的三合一屏幕键盘（停靠/分裂/悬浮，拔键盘或手写笔点输入框自动唤起，内置语音听写键与外壳实时字幕条，由按需启动的本地 `sherpa-onnx` 流式识别服务 `tb520fu-asr` 驱动）与实体键盘光标跟随拼音候选栏（`org.kde.impanel2`）；
  - 12 页系统设置 `tb520fu-settings`：网络、蓝牙、显示（含 HDR）、声音、外观与窗口定制、控制中心磁贴编排、快捷键与底角手势、手写笔、电源（含旁路停充阈值）、互联与容器、开机自启（通过统一零 fork 库 `tb520fu-sys` 与外壳共享后端）；
  - 故障隔离双守护进程：`tb520fu-safetyd`（电源键、翻盖 S3 与后台暗唤醒过滤、笔无线充、HBM 温控/占空比与旁路供电，带 systemd watchdog 与 `SO_PEERCRED` 鉴权）+ `tb520fu-tuned`（双预算正交 EAS / RT `uclamp` 调度、`SAC305` 热低通滤波、30/60/120Hz 刷率、自动亮度、PPD、静态中断拓扑分流与低开销 JSONL 遥测，配套离线统计脚本 [`tools/telemetry-report.py`](tools/telemetry-report.py)）；
  - 并肩互联与局域网协同：并肩 v3 无中心有线优先 P2P 多跳群控（[`desktop-rust/crates/tb520fu-link`](desktop-rust/README.md) 提供双栈发现、`carrier` 门控、多跳路由、`rustls` TLS 1.3 双向证书钉扎 / ChaCha20-Poly1305 传输、交番奇偶防卡键、2D 排布画布与 `silentPLUG` PipeWire 音频矩阵，配 `tb520fu-clipd --mesh` 与独立并肩控制台 `tb520fu-link-panel`）、多扬声器亚毫秒锁相齐奏与一键声学对齐（`900–6500 Hz` 扫频 Chirp + GCC-PHAT 直达波对齐）；配合常驻 USB ACM+NCM 网卡与 [`lan-mouse`](https://github.com/feschber/lan-mouse) 实现双向键鼠互通；纯 Rust 轻量 KDE Connect 守护进程 `tb520fu-kdeconnect`（v7/v8 角色反转 TLS 1.3）。
- **在 Waydroid 中运行原厂 ZUI 18.5**（[说明](docs/waydroid-zui.md)，开发中）：用设备自带的 ZUI 系统镜像作为 Waydroid 容器，在 Linux 中运行安卓应用。目前已经能启动并用触控操作，其余功能还在完善。内核侧已收敛为默认关闭的 `static_key` 挂点骨架（日常桌面零侵入），容器脚本稳定后再发布。

## 支持情况

✅ 可用 · 🟡 部分可用 · ❌ 不支持

| 功能 | 状态 | 说明 |
|---|---|---|
| 屏幕 | ✅ | 2944×1840，30/60/120Hz 无缝 VFP 动态切换，DPMS 下电面板供电轨 |
| HDR | 🟡 | 内屏 HDR 可用；暂不支持 144Hz（笔固件仅标定 120Hz） |
| 外接显示器 | ✅ | USB‑C 转 DisplayPort，最高 4K 144Hz；暂不支持 10 位色 |
| 触摸屏 | ✅ | |
| 手写笔 | 🟡 | 压感、吸附充电、电量显示、点输入框唤起软键盘可用；暂不支持振动 |
| 键盘保护套 | ✅ | 键盘、触控板、翻折自动切换平板模式，实体键盘拼音候选栏跟随光标 |
| 音频 | ✅ | 上游 `v7.4` 音频栈 + TDM/S3 补丁，6 颗 AW88461 功放（硬件衰减天花板、probe 单次加载固件）、双内置麦、播流态 S3 休眠与 ADSP 深睡续播 |
| Wi‑Fi / 蓝牙 | ✅ | |
| 休眠 | ✅ | 挂起到内存（S3），播流合盖正常休眠续播；插电合盖仅锁屏熄屏，配被动 UFS 唤醒监测 |
| USB‑C | ✅ | USB 3，自动切换主机/设备模式；设备模式常驻 ACM 串口 + NCM 网卡支持与电脑并肩键鼠/剪贴板共享 |
| 传感器 | ✅ | 四向重力自动旋转（竖屏全列排版）、自动亮度 |
| 相机 | ✅ | 三颗摄像头均可使用，支持 Adreno 750 单遍 2D 镜头阴影校正、贝叶斯白平衡与后置主摄连续/点按自动对焦，WL2868C 相机 PMIC 空闲自动断电 |
| 视频硬件解码 | ✅ | H.264、HEVC、VP9、AV1（VA-API） |
| 充电 | ✅ | USB PD 快充、可调阈值（80%/85%/90%）旁路供电 |
| 指纹 | ❌ | 暂不支持（黑盒 TA 比对通过率低，已停止投入） |

## 开始之前

- **不需要解锁 bootloader，但要看 ABL 版本。** 本项目会替换 `boot_a` 分区，锁定状态下可以用 fastboot 刷写。镜像用公开的 AOSP 测试密钥签名。从 ZUI 17.5.10.362 起（包括 ZUI 18.5），原厂 ABL 不再信任这把密钥，锁定状态下无法启动本项目的镜像。维护者的设备使用的是 17.5.10.096 版本的 ABL。
- **注意回滚索引。** 镜像的回滚索引不能低于设备记录的值，否则无法启动；这个值只增不减。原厂 17.5.10.362 或更新的版本只要正常启动过，就会把它调高（18.5.10.037 为 `1785888000`），这时需要相应修改 [`uboot/build_uboot.sh`](uboot/build_uboot.sh) 中的 `RI`。
- **先完整备份。** 修改分区前，请备份 GPT 分区表以及 `persist`、`fsg`、`boot_a`、`init_boot_a`、`vbmeta_a` 等每台设备独有的分区。联想官方救砖工具的完整刷机会恢复原厂分区表，并清除为 Linux 新建的分区。
- **设备专属的值不在仓库里。** 蓝牙地址和 Wi‑Fi MAC 每台设备都不同。请将 [`device.conf.example`](device.conf.example) 复制为 `device.local.conf`，填入从自己设备的 Android 中读取的值；编译内核和部署系统配置时会用到它。
- **测试范围有限。** 目前只在一台设备上测试过（Android 17 / ZUI 18.5.10.037，天马屏幕）。其他固件版本和京东方屏幕的版本尚未验证。
- **本项目的全部代码由 AI 编写。** 刷机有变砖风险，请自行承担。

## 仓库结构

| 目录 | 内容 |
|---|---|
| [`kernel/`](kernel/) | 设备树、驱动、内核补丁、内核配置和编译脚本 |
| [`uboot/`](uboot/) | U-Boot 开机菜单，以及生成 `boot_a` 镜像的脚本 |
| [`boot-switch/`](boot-switch/) | 从 Linux 直接重启进入 Android |
| [`niri/`](niri/) | Niri 补丁：内屏 HDR、触控和触控板手势、护眼和阅读模式 |
| [`desktop-rust/`](desktop-rust/) | 桌面外壳、屏幕键盘、系统服务和系统设置 |
| [`camera/`](camera/) | libcamera 补丁、PipeWire 插件补丁和三颗摄像头的调校文件 |
| [`video/`](video/) | 视频硬件解码（VA-API）的说明和测试脚本 |
| [`audio/`](audio/) | ALSA UCM 配置 |
| [`system/`](system/) | 系统配置文件 |
| [`tools/`](tools/) | 部署脚本、蓝牙密钥同步、调度/功耗遥测分析、UFS 休眠诊断工具，以及一键离线诊断汇总 [`tools/tb520fu-diag.py`](tools/tb520fu-diag.py)（自动脱敏，只读） |
| [`docs/`](docs/) | 文档：开机原理、安装概览、构建、硬件说明、桌面、手势、出问题怎么办 |

## 上游版本

| 组件 | 版本 |
|---|---|
| Linux | `v7.4`（当前内核标识 `7.4.0-tb12`） |
| Niri | `losnoco/niri` `8d2ecca6`、`losnoco/smithay` `b2d26fe77`（`color-management-features` 分支） |
| libcamera | `08c7982`（0.8.0） |
| 发行版 | Arch Linux（`aarch64`） / Debian 13 |

## 版本号

内核版本与仓库发布分开编号，方便持续追主线：

- **内核（`uname -r`）**：`<上游版本>-tb<N>`，例如 `7.4.0-tb12`。
- **仓库与桌面发布**：测试阶段使用 `v0.x.y`（如 `v0.5.0`，同时作为 `desktop-rust` workspace 版本 `0.5.0`），正式版后再评估是否切换日期版本。每次发布会在说明中注明各组件版本以及是否需要重刷 `boot_a`。

## 致谢

本项目建立在许多人的工作之上：

- Linux 内核及高通 SM8650 平台的维护者
- **GUF296**：拯救者 Y700 三代的 Linux 移植，包括设备树、屏幕、背光、触控和音频
- **joonhoekim**：内嵌设备树、开机画面和屏幕 DSC 的相关工作
- **Pengyu Luo**：`panel-novatek-nt36536` 驱动
- **Jianhua Lu**：`panel-novatek-nt36523` 驱动
- **map220v**：PS5169 USB‑C 重驱动芯片驱动
- **radxa-pkg/qcom-va-driver**：高通 Iris VA-API 驱动及内核补丁
- **Dawid Wróbel**：QSEECOM TEE 驱动、Goodix 指纹驱动和 `qsee-supplicant`
- **Osilvfe、mzak**：libcamera 手动对焦和对焦评分
- **hexagonrpcd、libssc** 以及 iio-sensor-proxy 的 libssc 支持：通过 ADSP 读取传感器
- **YaLTeR**：Niri
- **dividebysandwich、losnoco**：Niri 和 Smithay 的 HDR 支持

内核补丁中还包含 Awinic、Novatek、Goodix 等厂商驱动及其他开发者的代码，作者以各文件头的署名为准。

## 许可证

除另有标注外，本仓库代码和文档采用 [MIT](LICENSE) 许可证。各文件的许可证以文件头的 SPDX 标识为准：

| 部分 | 许可证 |
|---|---|
| 内核补丁和驱动 | GPL-2.0（个别文件为 GPL-2.0-only OR BSD-2-Clause） |
| 设备树 | BSD-3-Clause |
| U-Boot 补丁 | GPL-2.0+ |
| Niri 补丁 | GPL-3.0-or-later |
| libcamera 补丁 | LGPL-2.1-or-later |
| 相机调校文件 | CC0-1.0 |

许可证全文见 [`LICENSES/`](LICENSES/)。
