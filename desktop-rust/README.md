[English](README.en.md)

# desktop-rust

联想 Yoga Pad Pro 12.7（TB520FU）的桌面组件，用 Rust 编写，搭配 Niri 使用，Vulkan 渲染。

| 目录 | 内容 |
|---|---|
| `crates/tb520fu-ui` | 公共底座：Vulkan 渲染、Wayland 协议（含 `zwp_text_input_v3`）、文字排版、图标、拼音、剪贴板 |
| `crates/tb520fu-shell` | 桌面外壳：顶栏、控制中心、独立锁屏与待机显示、通知、应用菜单、手写笔批注、三合一屏幕键盘（含语音键与实时字幕条）及光标跟随拼音候选栏 |
| `crates/tb520fu-osk` | 屏幕键盘共享布局、拼音与语音流式连接库 crate（已集成入 `tb520fu-shell`） |
| `crates/tb520fu-daemon` | 故障隔离双系统守护进程：`tb520fu-safetyd`（电源键、翻盖 S3 与后台暗唤醒过滤、笔无线充、HBM/HDR、旁路供电）与 `tb520fu-tuned`（双预算正交 EAS 调度、`SAC305` 热低通滤波、刷率、自动亮度、PPD 与 JSONL 遥测） |
| `crates/tb520fu-sys` | 统一零 fork 系统控制与姿态真值库（含二合一姿态监测、声明式配置快照回滚、`0700/0600` 凭据库、统一日志、NetworkManager、BlueZ、PipeWire、Niri 配置等，无图形依赖） |
| `crates/tb520fu-settings` | 12 页系统设置应用（基于 `tb520fu-ui` 纯 Vulkan 自绘） |
| `crates/tb520fu-link` | 并肩 v3 无中心有线优先 P2P 多跳群控共享库：双栈发现、`carrier` 门控、多跳路由、`rustls` TLS 1.3 / ChaCha20-Poly1305 传输、交番奇偶防卡键、2D 排布画布、`silentPLUG` PipeWire 音频矩阵与一键声学对齐；附独立并肩控制台程序 `tb520fu-link-panel` |
| `crates/tb520fu-clipd` | 并肩剪贴板、惰性文件与屏幕布局同步守护进程（`rustls` TLS 1.3 双向证书钉扎 / WireGuard 隧道鉴权；`--mesh` 起并肩 v3 群控并与 `tb520fu-link` 共享拓扑与音频矩阵） |
| `crates/tb520fu-asr` | 本地 `sherpa-onnx` 流式语音识别服务：PipeWire 麦克风采集、`tb520fu-asr.socket` 按需唤醒与 `dlopen` 运行时加载（模型权重用 `scripts/fetch-model.sh` 另行下载） |
| `crates/tb520fu-kdeconnect` | 纯 Rust 轻量 KDE Connect 局域网协同服务（v7/v8 兼容、角色反转控制 TLS 1.3、正向载荷 TLS 1.3 与 ECDSA P-256 证书指纹钉扎） |
| `crates/tb520fu-sensors` | 纯用户态传感器策略库：`tcs3408` 环境色温 Bradford 色彩适应矩阵与存在检测策略（编译入 `tb520fu-tuned`） |
| `fcitx5-addon/` | fcitx5 插件，让屏幕键盘与候选栏同步显示输入法候选词 |
| `niri/`、`greetd/`、`systemd/`、`polkit/` | Niri 配置、登录界面、服务单元和权限规则 |

构建和安装见 [从源码构建](../docs/building.md#桌面) 和 [桌面](../docs/desktop.md)。

许可证：整个 `desktop-rust` 工作区全部 11 个组件与 `fcitx5-addon/` 均采用 MIT 许可证。
