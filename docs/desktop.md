# 桌面

桌面由 Niri 合成器和 [`desktop-rust/`](../desktop-rust/) 中的一组 Rust 程序组成，界面按平板触控设计，用 Vulkan 渲染。

## 组件

| 程序 | 作用 |
|---|---|
| `tb520fu-shell` | 桌面外壳：顶栏、控制中心、锁屏和待机显示（同时作为登录界面）、通知、应用菜单、手写笔批注和便签、合入的三合一屏幕键盘（停靠/分裂/悬浮，拔键盘或笔点输入框自动弹出）、实体键盘光标跟随拼音候选栏（`org.kde.impanel2`）、休眠前零 fork MPRIS 暂停、壁纸 |
| `tb520fu-settings` | 系统设置：网络与飞行模式、蓝牙、显示（含 HDR、主题色、壁纸）、声音、通知与专注、电池与电源、手写笔和键盘、默认应用、密码、重启进 Android |
| `tb520fu-safetyd` | 硬件安全守护进程（root，带 systemd watchdog 与 `SO_PEERCRED` 鉴权）：电源键、键盘保护套翻盖 S3、手写笔吸附无线充、HBM 温控/占空比与 HDR 背光、旁路供电、静音指示灯、手电筒、重启进 Android |
| `tb520fu-tuned` | 性能与显示调优守护进程（与安全守护故障隔离）：EAS 调度、30/60/120Hz 刷率策略、自动亮度与 PPD 联动、休眠耗电记录 |
| `fcitx5-addon/` | fcitx5 插件，提供输入法候选词联动 |

控制中心里有 Wi‑Fi 和蓝牙的快速连接、音量和亮度调节、常用开关，以及“重启 / 进安卓 / 关机”按钮。

## Niri

需要打过本项目补丁的 Niri（见 [从源码构建](building.md#niri)）。补丁加入了多指捏合进入总览、多指滑动切换列和工作区、拖动窗口把手和分栏缝隙等触控操作，以及触控板手势、光标坐标共享和笔点唤起软键盘，详见 [触控与触控板手势](gestures.md)。

另有护眼模式和阅读模式（用显示硬件的色彩矩阵实现），以及内屏 HDR（见 [硬件说明](hardware.md#hdr)）。

Niri 配置在 [`desktop-rust/niri/`](../desktop-rust/niri/)，登录界面的配置在 [`desktop-rust/greetd/`](../desktop-rust/greetd/)。

## 安装

1. 编译桌面组件（见 [从源码构建](building.md#桌面)），把 `tb520fu-safetyd`、`tb520fu-tuned`、`tb520fu-shell`、`tb520fu-settings` 放到 `desktop-rust/dist/aarch64/`。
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
| `tb520fu-shell.service`、`tb520fu-idle.service` | 用户服务，随 Niri 会话启动（屏幕键盘已三合一内置于 `tb520fu-shell`） |

`tb520fu-idle` 负责空闲锁屏，设置保存在 `~/.config/tb520fu/idle.conf`。
