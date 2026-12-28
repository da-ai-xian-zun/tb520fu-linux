[English](README.en.md)

# 相机：libcamera 补丁

基于上游 libcamera `08c7982`（0.8.0），只编译 `simple` 管线和软件 ISP。

| 补丁 | 内容 |
|---|---|
| `0001` | `simple` 管线的手动对焦控制（来自 iceland-mainline 项目的 Osilvfe） |
| `0002` | GC13A0、GC13A2、SC202CS、SC820CS 传感器的增益换算，让软件 ISP 能使用完整的自动曝光算法 |
| `0003` | 对焦马达只在出图时通电 |
| `0004` | 软件 ISP 从调校文件读取默认的伽马、对比度和饱和度 |
| `0005` | 软件 ISP 统计中计算对焦评分 |
| `0006` | `simple` 管线的对比度自动对焦：默认连续对焦，也支持单次对焦和手动对焦 |
| `0007` | 16×12 聚焦网格与 `AfMetering`/`AfWindows` 点按对焦，并登记三摄 2 帧传感器生效延迟 |
| `0008` | `DebayerEGL` 单遍 GPUISP 2D `17×13×4`（R/Gr/Gb/B）镜头阴影校正着色器（`APPLY_LSC_2D`） |

其他文件：

- `pipewire-1.6.9-libcamera-0.8.patch`：让 PipeWire 1.6.9 的 libcamera 插件能用 0.8 编译；
- `51-tb520fu-cameras.conf`：WirePlumber 配置，给三颗摄像头起易懂的名字；
- `build.sh`：在平板上编译安装整套相机组件，见 [从源码构建](../../docs/building.md#相机)。

默认调校文件在 [`../tuning-chromatix/`](../tuning-chromatix/)（含 2D 镜头阴影校正表与按色温标定的贝叶斯白平衡；早期灰度世界基线保留在 [`../tuning/`](../tuning/)）。设 `LIBCAMERA_SOFTISP_LSC2D=0` 可切回 17×17 着色器路径。
