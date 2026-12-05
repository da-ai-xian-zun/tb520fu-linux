# 通过 SSH 连接 `tb520fu-mcp` 配置指南（v2）

`tb520fu-mcp` 只走标准输入输出（stdio），不在平板上监听任何网络端口。开发机或本机助手通过 `ssh`（或本地子进程管道）拉起二进制即可安全调用。

## 前置准备

1. 将编译好的 `tb520fu-mcp` 安装到平板 `/usr/local/bin/tb520fu-mcp`。
2. 确保开发机已对平板配置好免交互 SSH 公钥登录（下方 `<tablet-host>` 替换为平板的主机名如 `yoga-tb520fu.local` 或局域网地址占位符）：

   ```bash
   ssh -o BatchMode=yes debian@<tablet-host> /usr/local/bin/tb520fu-mcp --version
   ```

   建议加 `-T` 禁用伪终端分配，避免登录横幅污染 JSON-RPC 标准输出流。

## 在 Claude Code 中配置

默认只读模式：

```bash
claude mcp add tb520fu -- ssh -T -o BatchMode=yes debian@<tablet-host> /usr/local/bin/tb520fu-mcp
```

如需允许助手调节屏幕亮度、音量、性能档、高刷新率与勿扰模式，显式追加 `--allow-write`：

```json
{
  "mcpServers": {
    "tb520fu": {
      "command": "ssh",
      "args": [
        "-T",
        "-o",
        "BatchMode=yes",
        "debian@<tablet-host>",
        "/usr/local/bin/tb520fu-mcp",
        "--allow-write"
      ]
    }
  }
}
```

## 在 Gemini CLI 中配置

编辑 `~/.gemini/settings.json`（或项目下 `.gemini/settings.json`），在 `mcpServers` 中加入：

```json
{
  "mcpServers": {
    "tb520fu": {
      "command": "ssh",
      "args": [
        "-T",
        "-o",
        "BatchMode=yes",
        "debian@<tablet-host>",
        "/usr/local/bin/tb520fu-mcp"
      ],
      "timeout": 15000,
      "trust": false
    }
  }
}
```

## 默认只读工具（8 项，始终启用）

| 工具名 | 说明 | 参数 |
|---|---|---|
| `power_status` | 电量、充电状态、充电上限、旁路供电、性能档、机身/CPU/电池温度与笔充电状态 | 无 |
| `get_power_telemetry` | 零 fork 实时充放电功耗（`qcom-battmgr-bat` `current_now × voltage_now`）及机身/CPU/电池温度与节流快照 | 无 |
| `display_status` | 背光亮度、自动亮度、HBM 高亮档、高刷开关、`DSI-1` 实时刷新率、面板点亮状态与外接屏 | 无 |
| `audio_status` | 扬声器/麦克风音量、静音状态及输入输出设备列表 | 无 |
| `network_status` | Wi-Fi 开关/SSID/信号与蓝牙已连外设及电量 | 无 |
| `get_link_and_container_status` | 零 fork 并肩互联（`usb0` 载波、`lan-mouse`、`tb520fu-clipd`、输出筛选）与 Waydroid ZUI 容器/内核模块状态摘要 | 无 |
| `suspend_log` | 最近 N 次 S3 休眠耗电记录 | `limit`（整数 `1..=100`，默认 `20`） |
| `system_info` | 内核版本、发行版、主机名、运行时长、总内存与可用内存、根分区占用、时区与语言 | 无 |

## 可选低风险写工具白名单（5 项，仅 `--allow-write` 时开放）

未传入 `--allow-write` 时，`tools/list` 不暴露以下工具，任何 `tools/call` 调用均直接返回权限拒绝（`-32001`）。

| 工具名 | 说明 | 参数与强校验范围 |
|---|---|---|
| `set_brightness` | 设置内屏背光亮度百分比 | `percent`：整数 `1..=100`（拒绝浮点/超界） |
| `set_volume` | 设置默认输出音量与可选静音状态 | `percent`：整数 `0..=100`；`muted`：可选布尔值 |
| `set_power_profile` | 切换性能与功耗档位 | `profile`：仅 `"power-saver"` \| `"balanced"` \| `"performance"` |
| `set_high_refresh` | 切换内屏动态 120Hz 高刷新率策略 | `enabled`：布尔值 |
| `set_dnd` | 切换桌面勿扰模式 | `enabled`：布尔值 |

## 安全边界与永久禁止项

1. **零网络端口、零 debugfs 触碰**：`tb520fu-mcp` 仅读写标准输入输出，且绝不访问 `/sys/kernel/debug/dri/1/crtc-0/state`。
2. **高风险操作永久拒绝**：即使显式传入 `--allow-write`，以下类别操作仍被永久列入禁止黑名单并直接拒绝：关机/重启/切回安卓（`power_off`/`shutdown`/`reboot`/`reboot_android`）、修改系统密码、读写 Wi-Fi 凭据、修改充电上限/旁路充电底层寄存器、刷写分区及任意 shell 命令执行。
