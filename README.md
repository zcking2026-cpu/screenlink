# ScreenLink（屏幕互联）

**ScreenLink** 是一款面向局域网的跨平台低延迟远程桌面控制工具，支持 **macOS / Windows / Linux**，采用 **Rust + QUIC (mTLS) + Tauri v2 + React 19 + WebCodecs / WebGL2** 架构与苹果极简风桌面界面。

支持独立远程控制窗口、一次性主机信任授权（后续免重复审批）、硬件 H.264 低延迟高帧率串流与锐利文字瓦片双管线、实时可调帧率/分辨率、双向剪贴板共享以及并发双向文件与文件夹互传。

---

## 核心特性

- **双进程常驻架构（常驻被控守护进程 + 按需桌面控制端）**
  - **`screenlink-hostd`**（纯 Rust 零 WebView）：在当前用户登录会话中轻量常驻，负责 QUIC 被控监听、屏幕采集编码、键鼠注入、文件/剪贴板托管与局域网广播。
  - **`screenlink-desktop`**（Tauri v2 + React 19）：按需打开的主控端与本地管理界面，通过鉴权本机 IPC（`sl-host-ipc`）实时同步并管理 `screenlink-hostd`。
  - **独立生命周期**：关闭 `screenlink-desktop` 窗口仅退出控制端界面，**不会**中断后台 `screenlink-hostd` 监听；打开桌面端也**不会**静默重启用户手动停止的服务。
  - **授权弹窗自动唤醒**：当有新的未信任设备请求连接且控制端未打开时，`screenlink-hostd` 会自动拉起 `screenlink-desktop --approval-prompt` 供核对审批；纯被控机器也可直接使用 `screenlink-hostd approve` 命令行审批。
- **跨平台低延迟远程控制（macOS / Windows / Linux）**
  - 独立远程桌面窗口控制，自动屏蔽本机自连。
  - **硬件 H.264 零重排低延迟管线**：
    - **Windows 被控端**：DXGI Desktop Duplication + D3D11 VideoProcessor (BGRA→NV12) + Media Foundation 硬件 H.264 编码。
    - **macOS 被控端**：ScreenCaptureKit (`SCStream` NV12) + Apple Silicon VideoToolbox 硬件 H.264 编码，内置 ITU-T H.264 Annex E 零重排 VUI 补齐（`max_num_reorder_frames = 0`），彻底消除 Windows Chromium D3D11 解码器 DPB 缓冲卡顿。
    - **控制端渲染**：WebCodecs `VideoDecoder` 硬件解码 + 2D Canvas 零拷贝直绘（带 WebGL2 原子回退），原生高分屏（如 2.5K / Retina `2940×1912`）稳定高帧率低延迟。
  - **文字锐利（Tile）双管线自动切换**：支持 64×64 脏块差分 + LZ4/JPEG 编码，提供像素级清晰文字模式，并在硬件编解码不可用或用户选择「文字锐利」时无缝切换。
  - **实时可调帧率与分辨率**：支持 `30 / 60 / 90 / 120 / 144 / 165 fps` 与「自动匹配屏幕刷新率」，支持「逻辑 1× / 1080p / 原生」分辨率预设与「适应窗口 / 1:1」缩放视图。
- **局域网发现与零口令 mTLS 信任体系**
  - UDP 局域网广播自动发现设备（带 TTL 过期与多网卡广播支持），也支持按 IP/端口直连。
  - 基于 Ed25519 自签证书的 **QUIC mTLS** 双向认证与 TOFU 指纹短码核对（`XXXX-XXXX-XXXX`）。
  - 首次连接由被控端弹窗决定 **「允许本次」**、**「信任并允许」** 或 **「拒绝」**；信任后下次免授权直连，支持随时一键撤销信任并立即踢断在线会话。
- **双向剪贴板共享**
  - 文本与图片双向实时同步，基于内容哈希去重与防回声环路抑制，可在会话中随时开关。
- **高性能双向文件与文件夹互传**
  - 支持拖拽文件至远程窗口上传、浏览远端目录下载文件及整文件夹递归传输。
  - 基于 QUIC 独立双向流 + 接收端并发槽位授权（共享链路限速与交互优先退让，大文件传输不卡鼠标与画面）、SHA-256 完整性校验与原子发布（无残留临时文件）。
- **键鼠与多屏/高 DPI 精确映射**
  - 支持多显示器切换、高 DPI / 负坐标显示器映射、中英文 IME 文本输入、快捷键直通，以及 Windows UAC 安全桌面自动检测与无重连恢复。

---

## 项目架构

```text
.
├── apps/
│   ├── desktop/                  # Tauri v2 + React 19 + TypeScript + Tailwind CSS v4 桌面控制端与管理 UI
│   │   ├── src/                  # 极简风 UI、常驻服务管理、WebCodecs 硬件解码与 2D/WebGL2 渲染器、键鼠捕获
│   │   └── src-tauri/            # 纯 Controller 运行时、sl-host-ipc 管理客户端、本机鉴权 WS 帧桥接 (SLVF / SLHV)
│   └── hostd/                    # 纯 Rust 独立常驻被控守护进程与 CLI (`screenlink-hostd`，零 WebView 依赖)
├── crates/
│   ├── sl-protocol/              # 线协议定义（Control / Video / HwVideo / Clipboard / File / Bridge）
│   ├── sl-identity/              # Ed25519 设备身份（含跨进程文件锁）、自签证书、SPKI 指纹与信任存储
│   ├── sl-transport/             # Quinn QUIC mTLS 传输层、多流派发、局域网发现（支持被动监听）与优先级限速器
│   ├── sl-capture/               # 跨平台抓屏与硬件 H.264 编码（DXGI/MF、SCStream/VT、X11、VUI 规范化）
│   ├── sl-codec/                 # 64×64 脏块差分 Tile 编解码（LZ4 / JPEG）与客户端帧缓冲
│   ├── sl-input/                 # 跨平台键鼠注入、坐标映射、顺序器与按住键状态追踪
│   ├── sl-clipboard/             # 双向剪贴板同步引擎与防回声状态机
│   ├── sl-transfer/              # 双向文件/文件夹并发传输引擎、路径安全沙箱与原子落盘
│   ├── sl-core/                  # 拆分的 HostDaemonRuntime 与 ControllerRuntime 状态机、ABR 码率与管线调度核心
│   └── sl-host-ipc/              # 鉴权本机控制 IPC（Unix Socket / Windows 鉴权回环）与跨平台登录自启 ServiceManager
├── docs/superpowers/             # 架构设计规范与分阶段实现计划
├── scripts/
│   ├── bundle-macos-app.sh       # 将 screenlink-hostd 嵌入 ScreenLink.app 并可选统一签名（com.screenlink.desktop）
│   ├── package-macos-hostd.sh    # 打包独立无界面 ScreenLinkHost.app（LSUIElement=true，com.screenlink.hostd）
│   └── lan-latency-bench.md      # 局域网端到端延迟与并发传输实机验收手册
└── .github/workflows/ci.yml      # Windows / macOS / Linux 三平台 CI
```

---

## 环境要求

- **Rust**：Stable 工具链（含 `cargo`、`clippy`）
- **Node.js**：22+ / 24+ 与 **pnpm**（`pnpm 10+`，仅构建 `screenlink-desktop` 时需要；单独构建 `screenlink-hostd` 无需 Node.js）
- **平台依赖**：
  - **Windows**：Windows 10/11、MSVC Build Tools、WebView2 Runtime（系统自带）
  - **macOS**：macOS 12.3+（推荐 macOS 14+ Apple Silicon）、Xcode Command Line Tools
  - **Linux**：X11 会话（被控端抓屏与输入暂不支持 Wayland）：
    - 仅构建独立被控守护进程 `screenlink-hostd`（无 GTK / WebKit2GTK 依赖）：
      ```bash
      sudo apt-get update && sudo apt-get install -y libx11-dev libxtst-dev libxfixes-dev
      ```
    - 构建完整桌面端 `screenlink-desktop`（含 Tauri WebView）：
      ```bash
      sudo apt-get update && sudo apt-get install -y \
        libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
        librsvg2-dev libx11-dev libxtst-dev libxfixes-dev
      ```

---

## 快速开始

### 1. 安装前端依赖

```bash
pnpm --dir apps/desktop install --frozen-lockfile
```

### 2. 开发模式运行

双进程开发时可先在一个终端运行常驻被控守护进程，再启动桌面控制端：

```bash
# 终端 1：启动被控守护进程（也可先构建后直接从桌面端 UI 点击「启动监听服务」）
cargo run --locked -p screenlink-hostd -- run

# 终端 2：启动 Tauri 桌面控制端
pnpm --dir apps/desktop tauri dev
```

### 3. 构建独立 Release 应用

#### Windows

构建 `screenlink-hostd` 与带内嵌前端资源的 `screenlink-desktop`（Release 必须启用 `custom-protocol` 特性，两个可执行文件需位于同一目录）：

```powershell
pnpm --dir apps/desktop build
cargo build --locked --release -p screenlink-hostd
cargo build --locked --release -p screenlink-desktop --features custom-protocol
```

产物位于 `target/release/screenlink-hostd.exe` 与 `target/release/screenlink-desktop.exe`。

#### macOS

**方式 A：完整桌面端 + 内嵌常驻被控服务（`ScreenLink.app`）**

```bash
pnpm --dir apps/desktop build
cargo build --locked --release -p screenlink-hostd
pnpm --dir apps/desktop tauri build --bundles app
./scripts/bundle-macos-app.sh
```

如需对打包后的 `ScreenLink.app` 进行签名，可通过环境变量传入签名标识（例如开发者证书名或 `-` 临时签名）：

```bash
SIGN_IDENTITY="Developer ID Application: Your Name (TEAMID)" \
  ./scripts/bundle-macos-app.sh target/release/bundle/macos/ScreenLink.app
```

`bundle-macos-app.sh` 会将 `screenlink-hostd` 复制到 `ScreenLink.app/Contents/MacOS/screenlink-hostd`，并使用统一的 `--identifier com.screenlink.desktop` 对二者签名，使 **屏幕与系统音频录制（Screen Recording）** 与 **辅助功能（Accessibility）** TCC 权限在升级或重启后保持稳定。

**方式 B：纯被控端轻量包（`ScreenLinkHost.app`，无 GUI）**

```bash
cargo build --locked --release -p screenlink-hostd
./scripts/package-macos-hostd.sh
```

产物位于 `target/release/bundle/macos/ScreenLinkHost.app`（`LSUIElement=true`，`CFBundleIdentifier=com.screenlink.hostd`，同样支持通过 `SIGN_IDENTITY` 签名）。在系统设置中补授「屏幕与系统音频录制」与「辅助功能」权限后，可执行 `screenlink-hostd recheck-permissions [--json]` 在线复检并立即热启动被控监听，无需重启守护进程。

#### Linux

**完整桌面端 + 被控守护进程：**

```bash
pnpm --dir apps/desktop build
cargo build --locked --release -p screenlink-hostd
cargo build --locked --release -p screenlink-desktop --features custom-protocol
```

**纯被控端（仅需 X11 开发库，无需 Node.js / GTK / WebKit2GTK）：**

```bash
cargo build --locked --release -p screenlink-hostd
```

### 4. `screenlink-hostd` 常驻服务与 CLI 管理

可在桌面端 **偏好设置 → 常驻监听服务（Host Daemon）** 中一键启停及开关登录自启，也可在终端直接使用 `screenlink-hostd` CLI（所有查询子命令均支持 `--json` 与 `--config-dir <dir>`）：

```bash
# 注册登录自启并立即启动（macOS LaunchAgent / Windows HKCU Run / Linux systemd --user 或 XDG）
screenlink-hostd service install

# 查看自启状态 / 启停 / 重启 / 卸载自启
screenlink-hostd service status
screenlink-hostd service start
screenlink-hostd service stop
screenlink-hostd service restart
screenlink-hostd service uninstall

# 查看守护进程运行状态、端口、权限与活跃会话
screenlink-hostd status --json

# 授予系统权限后在线复检并热启动被控监听（无需重启守护进程）
screenlink-hostd recheck-permissions [--json]

# 开关「允许被控」状态或直接停止守护进程
screenlink-hostd set-accepting on
screenlink-hostd set-accepting off
screenlink-hostd stop

# 查看或撤销已信任设备（守护进程离线时也可操作）
screenlink-hostd trust list
screenlink-hostd trust revoke <device_id>

# 纯被控终端查看或审批待确认的连接请求
screenlink-hostd approve list
screenlink-hostd approve allow <request_id> --trust
screenlink-hostd approve reject <request_id>
```

> 独立后台运行且未附着 `screenlink-desktop` 时，待审批通知与可直接执行的审批命令（含自定义 `--config-dir` 参数）会追加写入 `<config_dir>/hostd-approvals.log`（Unix 权限 `0600`），并在具备桌面会话的 macOS / Linux 环境中触发系统通知提示。

---

## 测试与质量验证

```bash
# Rust 全工作区单元与集成测试（含 QUIC mTLS、双管线切换、并发文件传输 E2E）
cargo test --workspace --locked

# Rust Clippy 零警告检查
cargo clippy --workspace --all-targets --locked -- -D warnings

# 前端类型检查与 Vitest 单元测试
pnpm --dir apps/desktop typecheck
pnpm --dir apps/desktop test
```

更多局域网实机延迟与双向大文件并发压测步骤，请参考 [scripts/lan-latency-bench.md](scripts/lan-latency-bench.md)。

---

## 协议与安全

- 远程控制、剪贴板与文件传输会话严格运行于 **QUIC + TLS 1.3 mTLS** 之上；局域网发现仅发送未认证的 UDP 在线提示（设备身份在 QUIC 握手阶段完成校验）；撤销信任会立即关闭当前活跃会话并移除自动授权（后续连接需重新获得被控端批准）。
- 默认端口：QUIC 服务监听 **UDP `27890`**，局域网发现使用 **UDP `27891`**（组播 `239.255.42.99:27891` + 活跃网卡 IPv4 广播）；若默认 QUIC 端口被占用并触发自动回退，实际生效端口会显示在被控端侧边栏中，也可在偏好设置（Preferences）中手动配置。
- 文件传输严格执行接收端目录主权校验与相对路径防穿越保护，未授权的远端路径写入会被直接拒绝。

---

## License

本项目采用 [MIT License](LICENSE) 开源。
