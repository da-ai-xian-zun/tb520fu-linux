[English](desktop.en.md)

# 桌面

桌面由 Niri 合成器和 [`desktop-rust/`](../desktop-rust/) 中的一组 Rust 程序组成，界面按平板触控设计，用 Vulkan 渲染。

## 组件

| 程序 | 作用 |
|---|---|
| `tb520fu-shell` | 桌面外壳：顶栏（含 30 FPS 独立 `wl_shm` 媒体音柱子表面与 `拼`/`EN` 输入法徽章）、控制中心、通知、应用菜单（热刷新）、系统托盘、图文剪贴板历史、手写笔截图标注、录屏、便签、三合一姿态驱动软键盘、实体键盘光标跟随拼音候选栏、休眠前 MPRIS 暂停、壁纸 |
| `tb520fu-lock` | 独立锁屏与 `greetd` 登录界面（全输出 `ext-session-lock-v1` Fail-Closed 隔离，同步 `logind` `LockedHint`） |
| `tb520fu-settings` | 12 页系统设置：网络与飞行模式、蓝牙、显示（含 HDR）、声音、外观与 Niri 窗口定制、控制中心磁贴编排、快捷键与底角手势、通知与专注、电池与电源（含旁路停充阈值）、手写笔和键盘、互联与容器、开机自启与配置快照回滚 |
| `tb520fu-safetyd` | 硬件安全守护进程（root，systemd watchdog + `0600` 套接字鉴权）：电源键、键盘套翻盖 S3 与暗唤醒过滤、手写笔无线充、HBM 温控/占空比与 HDR 背光、旁路供电、静音指示灯、手电筒、重启进 Android |
| `tb520fu-tuned` | 性能与显示调优守护进程（故障隔离）：双预算正交 EAS / RT `uclamp` 调度、`SAC305` 热低通滤波、大小核岛隔离、30/60/120Hz 刷率、自动亮度与 PPD 联动、低开销 JSONL 遥测（[`tools/telemetry-report.py`](../tools/telemetry-report.py)） |
| `tb520fu-clipd` | 并肩互联守护（`rustls` TLS 1.3 双向证书钉扎 / WireGuard 隧道鉴权）：图文与惰性文件 `TransferSession` 传输；`--mesh` 进入并肩 v3 无中心有线优先 P2P 多跳群控（节点发现、多跳路由、`silentPLUG` PipeWire 音频矩阵与声学对齐） |
| `tb520fu-link-panel` | 独立并肩控制台（[`desktop-rust/crates/tb520fu-link`](../desktop-rust/README.md)）：节点拓扑与 2D 排布画布、统一音量合成器、延迟补偿与一键声学对齐；由集群部署脚本单独分发，不在安装脚本的程序列表里 |
| `tb520fu-asr` | 按需启动的本地 `sherpa-onnx` 流式语音识别服务（PipeWire 采集 + `$XDG_RUNTIME_DIR/tb520fu-asr.sock`，供软键盘语音键与外壳实时字幕条调用） |
| `tb520fu-kdeconnect` | 纯 Rust 轻量 KDE Connect 局域网协议原型（支持 UDP 发现、v7/v8 角色反转 TLS、ECDSA P-256 证书指纹钉扎与配对/剪贴板/通知/文件收发） |
| `fcitx5-addon/` | fcitx5 插件，提供输入法候选词联动 |

控制中心里有 Wi‑Fi 和蓝牙的快速连接、音量和亮度调节、常用开关，以及“重启 / 进安卓 / 关机”按钮。

顶栏右侧渲染后台应用的常驻托盘图标（StatusNotifierItem / `org.kde.StatusNotifierWatcher`），点击弹出该应用自己的菜单（DBusMenu），支持子菜单与勾选项；托盘与菜单渲染零 fork、零轮询。特权操作走系统标准 Polkit 认证代理与 `49-tb520fu-settings.rules` 本地活跃会话策略（`seat0` `wheel`/`sudo` 组），不保留自研提权密码框。

## Niri

需要打过本项目补丁的 Niri（见 [从源码构建](building.md#niri)）。补丁加入了多指捏合进入总览、多指滑动切换列和工作区、拖动窗口把手和分栏缝隙等触控操作，以及触控板手势、光标坐标共享和笔点唤起软键盘，详见 [触控与触控板手势](gestures.md)。

另有护眼模式和阅读模式（用显示硬件的色彩矩阵实现），以及内屏 HDR（见 [硬件说明](hardware.md#hdr)）。

Niri 配置在 [`desktop-rust/niri/`](../desktop-rust/niri/)，登录界面的配置在 [`desktop-rust/greetd/`](../desktop-rust/greetd/)。

## 安装

1. 编译桌面组件（见 [从源码构建](building.md#桌面)）。安装脚本会从 `desktop-rust/dist/aarch64/` 取 7 个必需程序：`tb520fu-safetyd`、`tb520fu-tuned`、`tb520fu-daemon`、`tb520fu-osk`、`tb520fu-shell`、`tb520fu-lock`、`tb520fu-settings`，缺一个就会停下。`tb520fu-asr`、`tb520fu-clipd`、`tb520fu-kdeconnect` 是可选程序，放了才装；并肩控制台 `tb520fu-link-panel` 由并肩集群部署脚本单独分发（或在 Arch Linux 下由 `[tb520fu]` 签名仓 `tb520fu-desktop-shell` 一并安装）。
2. 在平板上运行：

   ```bash
   sudo TB520FU_USER=<你的用户名> ./desktop-rust/install-on-tablet.sh --with-deps --with-fcitx-addon
   ```

   - `--with-deps`：同时安装依赖的软件包；
   - `--with-fcitx-addon`：编译安装 fcitx5 插件。

脚本会安装程序、systemd 服务、greetd 登录配置、Niri 配置、udev `uaccess` 最小权限规则和 polkit 规则。壁纸放在 `desktop-rust/assets/wallpaper.jpg` 时会一并安装；仓库里不附带壁纸。

撤销安装：

```bash
sudo ./desktop-rust/install-on-tablet.sh --rollback
```

## 服务

| 服务 | 类型 |
|---|---|
| `tb520fu-safetyd.service`、`tb520fu-tuned.service` | 系统服务（故障隔离双守护） |
| `tb520fu-ufs-watch.service` | 系统服务：被动跟踪休眠唤醒后的 UFS 链路与内核日志（仅写 `/dev/shm` tmpfs） |
| `tb520fu-shell.service`、`tb520fu-idle.service`、`tb520fu-clipd.service` | 用户服务，随图形会话启动（屏幕键盘已三合一内置于 `tb520fu-shell`） |
| `tb520fu-asr.socket`、`tb520fu-asr.service` | 用户按需 Socket 激活服务（首次按下语音键时拉起，空闲自动释放） |

`tb520fu-idle` 负责空闲锁屏，设置保存在 `~/.config/tb520fu/idle.conf`。
