# LocalDesk

[English](README.md) | 简体中文

**为局域网而生，体验如同本机。**

LocalDesk 是一款专注于极致局域网体验的高性能远程桌面。
它采用 Rust 开发，支持 **Linux（Wayland）** 和 **Windows 10/11**，通过 QUIC 传输 H.264 / HEVC 视频。

最新版本 [v1.18.3](CHANGELOG.md#1183---2026-12-31) · [更新日志](CHANGELOG.md) · [文档导航](#文档导航)

## 产品哲学

**延迟优先** · **像素级清晰** · **原生操作手感** · **局域网优先**

> 每一次架构设计、性能优化、功能取舍，都可以回到同一个问题。
>
> **它能否让用户更难察觉自己正在远程操作另一台电脑？**

```text
主机采集（Linux Wayland PipeWire / Windows DXGI）
  └─ 硬件编码（HEVC / H.264，4:4:4 或 4:2:0）─▶ QUIC（TLS 1.3 + 数据报）
       └─▶ 原生查看器（CUDA-GL / SDL）· 桌面应用 · Android · 浏览器 · 自动化命令行
```

- **看清小字。** 默认采用 `4:4:4` 全色度采样，保留文字边缘的色彩细节。
  兼容的 NVIDIA 显卡支持硬件编解码、CUDA-GL 零拷贝显示和 Lanczos2 缩放。
  硬件路径不可用时，自动回退到 SDL 显示或软件编解码。
- **操作跟手。** 查看器使用远端的光标形状，按顺序处理低延迟指针输入。
  顶部工具栏用完自动隐藏，留出完整的桌面空间。
- **发现与唤醒。** mDNS 自动发现局域网主机。首次信任后，客户端把证书的
  SHA-256 指纹保存在 `known_hosts`。还可通过局域网唤醒主机，或用二维码配对 Android 设备。
- **保持连接。** 通信双方通过 QUIC 和 TLS 1.3 端到端加密。主机限制并发握手和配对尝试，
  并根据网络状况调节码率。查看器支持断线自动重连，剪贴板可双向同步文字和图片。
- **无人值守。** Linux 可配置 `systemd --user` 用户服务和 GNOME/GDM 远程解锁。
  Windows 可在交互式登录会话（Session 1）中以高权限启动主机。

## 平台与客户端

| 角色 | 平台与入口 | 主要功能 |
| --- | --- | --- |
| 主机 | Linux Wayland / GNOME · `localdesk host` | 通过门户和 PipeWire 采集，支持多显示器、用户服务和 `localdesk unlock` |
| 主机 | Windows 10/11 · `localdesk.exe host` | DXGI 采集、D3D11 零拷贝 NVENC 编码、多显示器，查看器可选 `--match-resolution` |
| 桌面应用 | Linux 和 Windows · `localdesk-desktop` | 启动查看器、mDNS 发现、主机管理、配对二维码、托盘及跟随系统的深浅主题 |
| 原生查看器 | Linux 和 Windows · `localdesk viewer` | CUDA-GL 或 SDL2 显示、工具栏、性能浮层（OSD）、双向图文剪贴板 |
| Android 客户端 | `arm64-v8a` · `android/` | Jetpack Compose、MediaCodec、UniFFI、16 KiB 对齐的 APK 和 `localdesk://pair` 配对链接 |
| 网页网关 | 支持 WebCodecs 的浏览器 · `localdesk-web` | H.264 `4:2:0` 免转码，本机回环用 HTTP/WS，局域网用 HTTPS/WSS |
| 自动化命令行 | Linux 和 Windows · `localdesk-ctl` | `automation/1` JSONL 接口，默认只读，单次写操作需显式加 `--control` |

## 快速开始

### 1. 启动主机

在要远程控制的电脑上运行以下命令。若系统弹出桌面共享请求，请按提示授权。

```bash
localdesk host --bind 0.0.0.0:9443
```

用 `localdesk monitors` 查看显示器列表，用 `localdesk doctor` 检查运行条件。
保持主机运行，在另一个终端执行 `localdesk host-ctl pairing` 查看配对口令。
请妥善保管口令。

### 2. 连接主机

**桌面应用。** 打开 `localdesk-desktop`，发现局域网主机后即可启动查看器。
在被控电脑上，同一应用可以管理本机服务、显示配对二维码。
创建桌面入口可使用 [install-linux-desktop-entry.sh](scripts/install-linux-desktop-entry.sh)
或 [install-win11-shortcuts.ps1](scripts/install-win11-shortcuts.ps1)。

**Android。** 在 `localdesk-desktop` 中展开配对二维码。用手机扫码后选择 LocalDesk
打开，或在客户端粘贴 `localdesk://pair?...` 链接。
核对自动填入的指纹，必要时补充配对口令，再确认连接。客户端无需相机权限。

**命令行查看器。** 将尖括号中的占位符替换为主机地址和配对口令。
首次配对前，请在被控电脑上核对完整的证书指纹。

```bash
# 发现局域网主机
localdesk hosts discover

# 首次使用时信任（TOFU），将 SHA-256 指纹存入 known_hosts，并保存别名
localdesk viewer --addr <HOST_IP>:9443 --tofu --token <PAIRING_TOKEN> --alias msi

# 用别名重连，可加 --fullscreen、--osd 或 --match-resolution
localdesk viewer msi
```

用 `--token-stdin` 代替 `--token <PAIRING_TOKEN>`，可避免将口令写入命令历史。
如需指定证书指纹，使用 `--fingerprint <SHA256_HEX>`。

### 3. 常用主机与会话命令

```bash
localdesk hosts                  # 列出已保存的主机和指纹摘要
localdesk hosts wake msi         # 先用 localdesk hosts set-mac msi <MAC> 设置网卡地址
localdesk unlock msi             # 通过带外通道解锁 GNOME Wayland 主机
```

### 查看器快捷键

将指针移至窗口顶部边缘即可呼出自动隐藏的工具栏。可切换显示器、全屏、原始大小、
性能浮层和键盘抓取，也可断开连接。拖拽或抓取键盘时不会误触工具栏。

使用前五组快捷键时，请先解除键盘抓取。加 `--no-input` 可进入仅查看模式。
在 Windows 上，抓取键盘后，Win/Super 键及其组合键会转发到远端。

| 操作 | 启用输入 | 仅查看 |
| --- | --- | --- |
| 切换全屏 | `Ctrl+Shift+F` | `F` |
| 切换 1:1 原始大小与适应窗口 | `Ctrl+Shift+1` | `1` |
| 切换性能浮层，断线时也可用 | `Ctrl+Shift+I` | `I` |
| 切换显示器 | `Ctrl+Shift+M` | `M` |
| 请求关键帧（IDR） | `Ctrl+Shift+K` | `K` |
| 切换键盘抓取 | 连接时在 400 ms 内连按两次 `右 Ctrl` | — |
| 退出查看器 | 断线后按 `Esc` | `Esc` |

## 已知限制

- **仅面向局域网。** 暂不支持公网中继、NAT 穿透、音频传输、文件传输或 Linux X11 主机采集。
- **Windows 权限。** 在 Session 1 中以 `-RunLevel Highest`（高完整性级别，High IL）运行，
  可控制已提权的应用。UAC 安全桌面（Winlogon）和 Windows 锁屏需要 `SYSTEM` 服务，目前不支持。
- **HEVC `4:4:4` 解码。** 若客户端解码吃力，可在主机上加 `--chroma 420 --encoder auto`，
  改用 H.264 `4:2:0`。查看器切换到软件解码不会改变主机发送的色度格式。
- **单个活动会话。** 新通过认证的查看器或 `localdesk-ctl` 会接管当前会话，只读观察也一样。
  `localdesk unlock` 通过带外通道解锁，现有查看器可保持连接。

## 文档导航

| 英文文档 | 内容 |
| --- | --- |
| [无人值守主机](docs/unattended-host.md) | 设备配对、登录服务与权限管理 |
| [协议与输入](docs/protocol-and-input.md) | 兼容性、视频管线、输入顺序与断线恢复 |
| [基准测试与遥测](docs/benchmarks-and-telemetry.md) | 构建验证、延迟排查与结果对比 |
| [开发指南](docs/development.md) | 多端构建、检查流程、网页网关与自动化 |
| [更新日志](CHANGELOG.md) | 历次发布与修复记录 |
| [帧间隔调查归档](docs/archive/FRAME_PACING_1_10.md) | 1440p 下的帧间隔与卡顿分析 |
