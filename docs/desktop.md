[English](desktop.en.md)

# 桌面

桌面由 Niri 合成器和 [`desktop-rust/`](../desktop-rust/) 中的一组 Rust 程序组成，界面按平板触控设计，用 Vulkan 渲染。

## 组件

| 程序 | 作用 |
|---|---|
| `tb520fu-shell` | 桌面外壳：顶栏（含 30 FPS 独立 `wl_shm` 媒体音柱子表面与原生 `拼`/`EN` 输入法徽章）、控制中心、通知、应用菜单（监听安装目录，新装应用免重启出现）、系统托盘（后台常驻图标及其菜单）、原生 Polkit 提权密码框、图文剪贴板历史悬浮窗、5 工具手写笔截图标注、60fps 红胶囊录屏、便签、合入的三合一屏幕键盘（停靠/分裂/悬浮，拔键盘或笔点输入框自动弹出）、实体键盘光标跟随拼音候选栏（`org.kde.impanel2`）、休眠前零 fork MPRIS 暂停、壁纸 |
| `tb520fu-lock` | 独立锁屏与 `greetd` 登录界面（全输出 `ext-session-lock-v1`，与外壳进程隔离，同步 `logind` `LockedHint`） |
| `tb520fu-settings` | 12 页系统设置：网络与飞行模式、蓝牙、显示（含 HDR）、声音、外观与 Niri 窗口定制、控制中心磁贴编排、快捷键与底角手势、通知与专注、电池与电源（含旁路停充阈值）、手写笔和键盘、互联与容器、开机自启与系统管理 |
| `tb520fu-safetyd` | 硬件安全守护进程（root，带 systemd watchdog 与 `SO_PEERCRED` 鉴权）：电源键、键盘保护套翻盖 S3、手写笔吸附无线充、HBM 温控/占空比与 HDR 背光、旁路供电、静音指示灯、手电筒、重启进 Android |
| `tb520fu-tuned` | 性能与显示调优守护进程（与安全守护故障隔离）：EAS / RT `uclamp` 调度、大小核岛隔离、30/60/120Hz 刷率策略、自动亮度与 PPD 联动、低开销 JSONL 调度/功耗遥测（可用 [`tools/telemetry-report.py`](../tools/telemetry-report.py) 离线汇总） |
| `tb520fu-clipd` | 并肩互联跨设备图文/惰性文件剪贴板与屏幕相对位置同步守护（v2 双向 HMAC-SHA256 挑战应答鉴权，支持 `--accept-v1` 滚动升级） |
| `tb520fu-asr` | 按需启动的本地 `sherpa-onnx` 流式语音识别服务（PipeWire 采集 + `$XDG_RUNTIME_DIR/tb520fu-asr.sock`，供软键盘语音键与外壳实时字幕条调用） |
| `tb520fu-mcp` | 本地 stdio MCP 服务：默认只读暴露 8 项零 fork 系统与桌面观测工具，显式加 `--allow-write` 时额外开放 5 项低风险可逆控制（音量、亮度、护眼、专注模式、Niri 动作） |
| `tb520fu-kdeconnect` | 纯 Rust 轻量 KDE Connect 局域网协议原型（支持 UDP 发现、v7/v8 角色反转 TLS、ECDSA P-256 证书指纹钉扎与配对/剪贴板/通知/文件收发） |
| `tb520fu-assistant` | 语音与圈屏多模态助手编排器：把本机语音识别、截图和 MCP 工具串成一次对话，云端模型可插拔（OpenAI 兼容接口或 Gemini），密钥从 `0600` 文件读取、拒绝命令行传参 |
| `fcitx5-addon/` | fcitx5 插件，提供输入法候选词联动 |

控制中心里有 Wi‑Fi 和蓝牙的快速连接、音量和亮度调节、常用开关，以及“重启 / 进安卓 / 关机”按钮。

顶栏右侧渲染后台应用的常驻托盘图标（StatusNotifierItem / `org.kde.StatusNotifierWatcher`），点击弹出该应用自己的菜单（DBusMenu），支持子菜单与勾选项；托盘与菜单渲染零 fork、零轮询。图形程序请求管理员权限时，外壳作为原生 Polkit 认证代理弹出密码框（触屏可唤起内联软键盘）；密码只经 stdin 交给 polkit 官方的 setuid 校验 helper，不落盘、不记日志。

## Niri

需要打过本项目补丁的 Niri（见 [从源码构建](building.md#niri)）。补丁加入了多指捏合进入总览、多指滑动切换列和工作区、拖动窗口把手和分栏缝隙等触控操作，以及触控板手势、光标坐标共享和笔点唤起软键盘，详见 [触控与触控板手势](gestures.md)。

另有护眼模式和阅读模式（用显示硬件的色彩矩阵实现），以及内屏 HDR（见 [硬件说明](hardware.md#hdr)）。

Niri 配置在 [`desktop-rust/niri/`](../desktop-rust/niri/)，登录界面的配置在 [`desktop-rust/greetd/`](../desktop-rust/greetd/)。

## 安装

1. 编译桌面组件（见 [从源码构建](building.md#桌面)）。安装脚本会从 `desktop-rust/dist/aarch64/` 取 7 个必需程序：`tb520fu-safetyd`、`tb520fu-tuned`、`tb520fu-daemon`、`tb520fu-osk`、`tb520fu-shell`、`tb520fu-lock`、`tb520fu-settings`，缺一个就会停下。`tb520fu-asr`、`tb520fu-clipd`、`tb520fu-mcp`、`tb520fu-kdeconnect`、`tb520fu-assistant` 是可选程序，放了才装。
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
