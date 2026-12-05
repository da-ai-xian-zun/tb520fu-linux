[English](README.en.md)

# desktop-rust

联想 Yoga Pad Pro 12.7（TB520FU）的桌面组件，用 Rust 编写，搭配 Niri 使用，Vulkan 渲染。

| 目录 | 内容 |
|---|---|
| `crates/tb520fu-ui` | 公共底座：Vulkan 渲染、Wayland 协议（含 `zwp_text_input_v3`）、文字排版、图标、拼音、剪贴板 |
| `crates/tb520fu-shell` | 桌面外壳：顶栏、控制中心、独立锁屏与待机显示、通知、应用菜单、手写笔批注、三合一屏幕键盘（含语音键与实时字幕条）及光标跟随拼音候选栏 |
| `crates/tb520fu-osk` | 屏幕键盘共享布局、拼音与语音流式连接库 crate（已集成入 `tb520fu-shell`） |
| `crates/tb520fu-daemon` | 故障隔离双系统守护进程：`tb520fu-safetyd`（电源键、翻盖 S3、笔无线充、HBM/HDR、旁路供电）与 `tb520fu-tuned`（EAS、刷率、自动亮度、PPD 与 JSONL 调度/功耗遥测） |
| `crates/tb520fu-sys` | 统一零 fork 系统控制库（含 `flock` 配置锁）：NetworkManager、BlueZ、PipeWire、PAM、默认应用、Niri 配置等，无图形依赖 |
| `crates/tb520fu-settings` | 系统设置应用（Slint） |
| `crates/tb520fu-clipd` | 并肩互联剪贴板、惰性文件与屏幕布局同步守护进程（v2 双向 HMAC-SHA256 挑战应答鉴权，支持 `--accept-v1` 滚动升级） |
| `crates/tb520fu-asr` | 本地 `sherpa-onnx` 流式语音识别服务：PipeWire 麦克风采集、`tb520fu-asr.socket` 按需唤醒与 `dlopen` 运行时加载（模型权重用 `scripts/fetch-model.sh` 另行下载） |
| `crates/tb520fu-mcp` | stdio MCP 服务：8 项零 fork 只读系统观测工具与 `--allow-write` 5 项低风险可逆写操作白名单 |
| `crates/tb520fu-kdeconnect` | 纯 Rust 轻量 KDE Connect 局域网协议原型（v7/v8 兼容、角色反转控制 TLS、正向载荷 TLS 与 ECDSA P-256 证书指纹钉扎） |
| `crates/tb520fu-assistant` | 语音与圈屏多模态助手编排器（可插拔云端模型 + MCP 工具调用，密钥走 `0600` 文件） |
| `fcitx5-addon/` | fcitx5 插件，让屏幕键盘与候选栏同步显示输入法候选词 |
| `niri/`、`greetd/`、`systemd/`、`polkit/` | Niri 配置、登录界面、服务单元和权限规则 |

构建和安装见 [从源码构建](../docs/building.md#桌面) 和 [桌面](../docs/desktop.md)。

许可证：`tb520fu-settings` 链接 Slint 社区版，为 GPL-3.0-only；其余为 MIT。
