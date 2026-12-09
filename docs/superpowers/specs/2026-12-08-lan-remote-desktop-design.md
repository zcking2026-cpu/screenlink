# ScreenLink（屏幕互联）— 跨平台局域网低延迟远程控制设计文档

- **日期**：2026-12-08
- **状态**：已批准（Approved — 2026-12-08）
- **目标平台**：macOS（Apple Silicon / Intel）、Windows 10/11（x64）、Linux（x64，X11 完整支持 + Wayland 检测与降级引导）

---

## 1. 背景与目标（Intent & Why）

用户在局域网内拥有多台不同操作系统的电脑（macOS / Windows / Linux），希望有一款**开箱即用、启动轻量、界面简洁如苹果原生软件**的桌面客户端，在局域网内打开**独立窗口**即可低延迟操作另一台主机，并在日常工作流中无缝完成**键鼠远控、双向剪贴板共享、双向文件互传**。同时，针对局域网常用设备，需要支持**由被控端主机一次性确认并加入信任，后续连接无需重复授权**。

### 1.1 核心目标（Goals）
1. **统一对等客户端（Peer-to-Peer）**：macOS / Windows / Linux 安装同一个轻量 Tauri v2 桌面应用，任意一台机器既可作为控制端（Controller），也可作为被控端（Host），无需额外部署中继服务器。
2. **局域网低延迟高性能远控**：
   - 独立系统窗口承载远端桌面，局域网端到端交互延迟目标 **10~20 ms**。
   - 办公/代码文字达到 **4:4:4 无损清晰度**，静态桌面接近 **0 带宽 / 极低 CPU 占用**，动态画面自动切换高速 JPEG 维持流畅帧率（默认 60 fps，可切换 30/60 fps）。
3. **密码学级别的「信任接受、后续免授权」**：
   - 陌生设备首次连接时，被控端弹出确认框（拒绝 / 仅本次允许 / 允许并永久信任）。
   - 信任关系绑定到对方设备的**长期 Ed25519 密钥指纹（而非易变的局域网 IP）**；加入信任后，下次直连自动放行且无需再次弹窗授权；支持随时在「已信任设备」中一键撤销并立即踢出活跃会话。
4. **双向剪贴板共享与双向高速文件互传**：
   - 自动双向同步剪贴板（纯文本与图片），内置内容哈希防回环抑制。
   - 文件互传支持**直接拖拽文件进远程窗口发送**及**内置侧边抽屉浏览/上传/下载**，走独立流通道，大文件满速传输绝不阻塞画面与鼠标输入。
5. **苹果简洁风界面（Apple HIG Aesthetic）**：
   - 遵循 macOS Sequoia 视觉语言：克制的留白、毛玻璃侧边栏、细腻分割线、系统字体与等宽数字、自适应浅色/深色主题、无冗余装饰。

### 1.2 明确非目标（Non-Goals — V1 范围外）
- **公网穿透 / 中继服务器 / 云账号体系**：V1 专注局域网（同子网及跨网段 IP 直连），不做中心化云账号、STUN/TURN/中继转发。
- **远端系统音频回传与游戏手柄透传**：V1 聚焦办公/开发/运维场景，不做低延迟音频采集回放及 Gamepad 输入。
- **无人值守系统级锁屏/登录界面控制（Windows Session 0 服务 / macOS LaunchDaemon）**：V1 作为用户登录后的常规桌面应用运行（支持用户已登录会话的完整远控，锁屏/UAC 权限界面切换时优雅降级并恢复采集）。
- **多人同时并发控制同一台主机**：V1 默认单活跃控制会话（新请求到达时明确提示已有活跃会话或仅允许单控，避免多路鼠标抢占冲突）。

### 1.3 反目标（Anti-Goals — 即使“能跑”也算失败的情况）
- **帧队列积压导致延迟越来越高**：任何网络波动或前端渲染慢一拍都不能导致画面延迟越积越长（必须严格背压丢旧/合并脏区）。
- **文字发虚发彩边**：办公场景强行 4:2:0 有损压缩导致 IDE/终端字体模糊。
- **传大文件卡死鼠标或画面**：文件流与控制/视频流共享同一条 TCP 队头阻塞通道。
- **剪贴板死循环风暴**：A 复制 → 同步给 B → B 写剪贴板触发监听 → 回写给 A 导致 CPU/网络飙升。
- **脆弱的外部 C 编解码依赖**：要求用户手工安装 FFmpeg / OpenH264 / OpenSSL 动态库才能运行或编译。

---

## 2. 技术路线对比与选型记录（Approaches）

在正式设计前，我们对比了三条跨平台路线，并完成了独立跨模型架构盲评：

| 方案 | 技术栈概要 | 核心权衡 |
| :--- | :--- | :--- |
| **方案 A** | 纯原生 Rust（`egui`/`wgpu` + `quinn` QUIC/mTLS + 自适应脏块混合编码） | 延迟最低（零 WebView 边界）、零浏览器快捷键拦截；但 UI 表现力偏工程工具风格，难以还原细腻的苹果毛玻璃与现代交互动效。 |
| **方案 B（已选定）** | **Tauri v2 混合架构（React + TypeScript + Tailwind CSS + WebGL2 前端 / Rust QUIC/mTLS 与脏块编码核心）** | **底层 100% 保留高性能 Rust 引擎**，界面层完美呈现**苹果简洁风**现代 UI 与流畅的文件抽屉/弹窗交互；通过**本机 `127.0.0.1` 鉴权二进制 WebSocket + WebGL2 `texSubImage2D` 局部刷新**把 Rust→WebView 桥接开销压到亚毫秒级，端到端延迟保持在 10~20 ms；仅极少数 OS 保留热键（如 `Alt+Tab`）需通过工具栏快捷菜单发送。 |
| **方案 C** | Go + Wails + Pion WebRTC（`cgo` + `robotgo` + `openh264`/`libvpx`） | WebRTC 自带抖动缓冲增加局域网基础延迟，4:2:0 视频编码影响文字锐利度，且三端 `cgo`/C 编解码库交叉编译与分发维护成本高。 |

**最终决定**：用户明确选择 **方案 B（Tauri v2）** 并指定 **苹果简洁风** 视觉风格。架构设计重点针对独立评审指出的 Tauri 边界风险——**Rust→WebView 内存拷贝与背压边界、本机回环 WebSocket 鉴权安全边界、高分屏鼠标映射与重连关键帧恢复、macOS/Linux 权限引导**——给出确定性契约。

---

## 3. 决策归属说明（User Decisions vs. Agent Calls）

- **用户明确决定的部分**：
  1. 跨平台桌面客户端（macOS / Windows / Linux），局域网远程桌面独立窗口控制，低延迟高性能。
  2. 被控端主机确认接受并信任后，下次连接免授权直连。
  3. 必备能力：远程桌面控制、双向文件互传、双向剪贴板共享。
  4. 框架采用 **Tauri v2**，界面采用 **苹果简洁风**。
- **架构师补充的默认工程方案（供你审阅确认，均可按需调整）**：
  1. **项目标识**：应用名 `ScreenLink`（屏幕互联），默认 QUIC 监听端口 `27890/udp`、局域网发现端口 `27891/udp`（均可在偏好设置修改）。
  2. **信任凭据与安全模型**：使用 Ed25519 自签名 X.509 证书 + QUIC mTLS（TLS 1.3 双向认证），信任绑定全量 256-bit 公钥 SHA-256 指纹，首次授权界面展示 12 位短码 `XXXX-XXXX-XXXX` 供肉眼核对；控制端同时采用 TOFU（Trust On First Use）记录对方主机指纹，防局域网同 IP 冒充。
  3. **多窗口、快捷键与中文输入策略**：每个远控会话打开一个独立 Tauri 窗口；窗口聚焦时采用**物理键码 + 本地中文 IME 混合输入**（快捷键与非组合键走物理键码透传，本地中文/CJK 输入法上屏文本走 Unicode `TextInput` 注入），并在顶部悬浮毛玻璃工具栏按**被控端声明的平台能力**动态展示 OS 保留组合键菜单（如 Windows 的 `Alt+Tab` / `Ctrl+Shift+Esc` / `Win+D` / `Win+Tab`，macOS 的 `Cmd+Tab` / `Cmd+Space`，Linux 的 `Alt+Tab` / `Super`）以及多显示器切换。
  4. **单活跃控制会话策略**：同一台主机同时只允许 1 个活跃远程控制会话（可避免两人抢鼠键）；若已有活跃会话时收到新请求，被控端可选择「替换当前连接」或「拒绝」。
  5. **高分屏采集分辨率上限与远端光标**：默认按**逻辑 1×（长边上限 2560 px，并受控制端 WebGL2 `MAX_TEXTURE_SIZE` 约束）**采集流化，工具栏可切换「逻辑 1×（推荐）」「1080p 省流」「原始物理像素」；通过独立光标形态同步通道（哈希缓存）在本地零延迟渲染远端光标样式（箭头/文本 I-beam/缩放手型等）。
  6. **文件共享边界与目录传输**：远端文件浏览、下载与指定目录上传严格限制在被控端配置的**共享根目录白名单 `allowed_roots`**（默认仅 `$HOME`，可在偏好设置添加自定义目录或 Windows 其他盘符）；默认接收目录为 `~/Downloads/ScreenLink`；支持**单文件、多文件及递归文件夹**双向互传，写入均走独占暂存 + SHA-256 校验 + 原子无覆盖发布。
  7. **Linux 平台 V1 边界**：Linux **控制端**同时支持 X11 与 Wayland；Linux **被控端** V1 原生支持 X11（采用纯 Rust `x11rb` 避免 `libpipewire`/`libclang` C 编译依赖），在 Wayland 会话下自动降级为仅控制模式并给出清晰引导。

---

## 4. 系统总体架构

### 4.1 进程与模块分层

```text
+-------------------------------------------------------------------------+
|                   Tauri v2 Desktop App (ScreenLink)                     |
|                                                                         |
|  +---------------------------+     +---------------------------------+  |
|  | Main Window (React + TW)  |     | Standalone Session Window(s)    |  |
|  | - LAN Discovery List      |     | - WebGL2 Dirty-Tile Canvas      |  |
|  | - Quick IP Connect        |     | - Floating Apple Glass HUD      |  |
|  | - Trusted Devices Mgmt    |     | - Native File Drag-and-Drop     |  |
|  | - Incoming Trust Sheet    |     | - Slide-over File Transfer UI   |  |
|  | - Preferences & Logs      |     |                                 |  |
|  +-------------+-------------+     +--------+---------------+--------+  |
|                | Tauri IPC (JSON)           | Tauri IPC     | Localhost |
|                | (Control/State/Events)     | (Session/FS)  | Binary WS |
|                v                            v               | (127.0.0.1|
|  +----------------------------------------------------------+--------+  |
|  |                 Rust Core (`sl-core` + `src-tauri`)               |  |
|  |                                                                   |  |
|  |  +------------------+  +------------------+  +-----------------+  |  |
|  |  | sl-identity      |  | sl-capture       |  | sl-codec        |  |  |
|  |  | Ed25519 / X.509  |  | DXGI/CG/x11rb    |  | 64x64 DirtyTile |  |  |
|  |  | TrustedPeerStore |  | Cursor & Display |  | LZ4-444 + JPEG  |  |  |
|  |  +------------------+  +------------------+  +-----------------+  |  |
|  |  +------------------+  +------------------+  +-----------------+  |  |
|  |  | sl-input         |  | sl-clipboard     |  | sl-transfer     |  |  |
|  |  | enigo / HiDPI    |  | arboard + Hash   |  | Chunked QUIC    |  |  |
|  |  | PhysicalKey Map  |  | Loop Suppression |  | SHA-256 + Dir   |  |  |
|  |  +------------------+  +------------------+  +-----------------+  |  |
|  |                             |                                     |  |
|  |                    +--------+--------+                            |  |
|  |                    |  sl-transport   |                            |  |
|  |                    |  quinn QUIC v1  |                            |  |
|  |                    |  rustls mTLS    |                            |  |
|  |                    |  UDP Discovery  |                            |  |
|  |                    +--------+--------+                            |  |
|  +-----------------------------|-------------------------------------+  |
+--------------------------------|----------------------------------------+
                                 | LAN (UDP QUIC :27890 + Discovery :27891)
                                 v
                       Remote Peer (ScreenLink)
```

### 4.2 零外部 C 编解码依赖原则（Clean Cross-Platform Build）
全部核心加密、网络与图像编解码采用**纯 Rust / 无外部动态库**实现，确保 Windows（MSVC）、macOS（Apple Silicon/Intel）、Linux（GNU）三端均可通过标准 `cargo` + `pnpm` 直接构建：
- **TLS/加密**：`rustls`（显式启用 `ring` 后端，避免 Windows 下 `aws-lc-rs` 对 NASM/CMake 的额外要求）、`quinn`、`rcgen`、`sha2`、`rand`。
- **图像与压缩**：`lz4_flex`（纯 Rust 高速 LZ4）、`jpeg-encoder`（纯 Rust JPEG 编码）、`zune-jpeg`（纯 Rust SIMD JPEG 解码）、`rayon`（多核并行脏块比对与编解码）。
- **协议序列化**：`postcard`（紧凑无拷贝风格二进制编码，配合 4 字节大端长度前缀帧）+ `serde_json`（持久化配置文件与 Tauri 控制 IPC）。
- **系统集成（零第三方 C 编解码依赖）**：
  - 屏幕与光标采集（`sl-capture` 自有 Trait 分平台实现，不引入 Linux 强耦合 `libpipewire`/`libclang` 的通用封装）：Windows 采用官方 `windows` crate 原生 **DXGI Desktop Duplication**（常规非 DXGI 桌面回退 GDI `BitBlt`）+ `GetCursorInfo`/`GetIconInfo`；macOS 采用系统框架 **CoreGraphics** + `NSCursor`；Linux 采用纯 Rust **`x11rb`**（MIT-SHM / `GetImage` + `XFixes` 光标）。
  - 键鼠注入与剪贴板：`enigo`（按 OS 原生后端，Linux 仅启用 X11/XTest 特性）、`arboard`（系统剪贴板）、`tokio-tungstenite`（本机回环二进制 WebSocket）。

---

## 5. 核心子系统详细契约

### 5.1 身份认证、局域网发现与「信任即免授权」协议

#### 5.1.1 设备持久化身份（`sl-identity`）
- 首次启动时在系统配置目录（`dirs::config_dir()/ScreenLink/`）生成：
  - `identity.key`（Ed25519 PKCS#8 私钥 DER，Unix 权限强制 `0600`）与 `identity.crt`（自签名 X.509 v3 证书，有效期 20 年，内含设备自签名公钥）。
  - `device_id`: 证书 SubjectPublicKeyInfo (SPKI) DER 字节的 **SHA-256 小写 64 位十六进制字符串**。
  - `fingerprint_short`: 取 `device_id` 前 12 位大写格式化为 `XXXX-XXXX-XXXX`（用于首次配对时界面显示核对）。
- **信任与已知主机存储**（均采用**同目录临时文件 + `sync_all` + 原子重命名**写入，防崩溃损坏）：
  - `trusted_peers.json`（被控端使用）：Map `device_id -> { display_name, os_kind, trusted_at, last_connected_at, last_ip }`。
  - `known_hosts.json`（控制端使用）：Map `host_device_id -> { display_name, last_ip, quic_port, first_seen_at, last_connected_at }`，并维护最近 `ip:port -> host_device_id` 索引。

#### 5.1.2 局域网自动发现（`sl-transport::discovery`）
- 每台客户端在启动并开启「允许被控」时，每 2 秒向多播组 `239.255.42.99:27891` 及当前活跃网卡的 IPv4 子网广播地址发送小型 UDP 发现包（<= 256 字节，带协议版本与 Magic 头）：
  `DiscoveryBeacon { protocol_version: 1, device_id_prefix: [u8; 8], display_name, os_kind, quic_port, accepting_connections: bool }`。
- 设备表 TTL 为 **7 秒**（超时未收到心跳即自动下线）。
- **安全边界**：UDP 发现包仅用于展示在线列表和 IP/端口提示，**绝对不参与信任或身份判定**；真实身份只在建立 QUIC mTLS 连接后由 TLS 1.3 证书链密码学验证得出。
- 同时始终保留 **手动输入 `IP[:端口]` 直连**，兼容禁用组播/广播的访客 Wi-Fi 或跨 VLAN 路由局域网。

#### 5.1.3 双向身份验证、单会话串行准入与「信任即免授权」状态机
1. **传输层双向认证（mTLS）**：
   - `quinn` 服务端与客户端均强制要求对方出示证书（`ClientCertVerifier` / `ServerCertVerifier` 校验 TLS 1.3 证书签名自洽及握手签名有效——密码学证明对方持有对应私钥，同时允许自签名证书进入应用层身份校验）。
   - 连接建立瞬间，双方各自从 `conn.peer_identity()` 提取经密码学验证的全量 256-bit `peer_device_id = SHA256(spki)`。
2. **控制端统一主机身份校验（覆盖发现列表与手动 IP 全部连接路径）**：
   - `ControllerSession` 在激活任何会话通道（Video / Input / Clipboard / File）之前，必须对 mTLS 认证得到的全量 `host_device_id` 执行统一校验：
     - **目标为已知主机（无论来自局域网发现卡片点击，还是手动输入曾连过的 `IP:Port`）**：严格比对认证后的全量 256-bit `host_device_id` 是否与 `known_hosts.json` 中记录的期望指纹完全一致。一致则自动通过；若发生**指纹不匹配**（如发现列表中同名/同前缀或曾连 IP 换了密钥），立即挂起会话并弹出醒目安全警告，展示旧/新短指纹，必须由用户显式确认「重新配对并更新已知主机」后才能继续，否则立刻关闭 QUIC 连接。
     - **目标为首次连接的全新主机**：连接前/握手后在控制端展示对端短指纹 `XXXX-XXXX-XXXX` 供用户与被控端弹窗核对，显式确认首次连接后将其全量 `host_device_id` 持久化写入 `known_hosts.json`。
3. **被控端 `HostService` 消息级门控与单会话串行准入状态机**：
   - 控制端在 Stream #0 发送 `AuthHello { protocol_version, display_name, os_kind, max_texture_size, requested_capabilities }`。
   - **严格 `PendingApproval` 沙盒与消息级门控**：在连接进入 `SessionActive` 之前，Host 在领域分发前执行统一准入状态门控：
     - **流级隔离**：拒绝接受该连接打开的任意 Video / Clipboard / File 流；
     - **数据报隔离**：静默丢弃该连接发来的全部 Pointer Datagrams；
     - **共享 Control Stream（Stream #0）白名单门控**：在 `PendingApproval` 状态下仅放行 `{ AuthHello, Ping/Pong, SessionClose }` 三类握手/保活消息；收到任何输入事件、`ListDir`、`RequestFileDownload`、`DisplaySwitch` 等业务消息均视为协议违规，立即关闭 QUIC 连接。
   - **单一串行准入转换器（Serialized Admission Actor / Mutex）**：所有会话准入与终止路径——包括**已信任自动放行、用户提交「仅本次允许」、用户提交「允许并永久信任」、替换现有活跃会话、以及「撤销信任」**——全部通过 `HostService` 唯一的串行准入状态机执行，绝不绕过单活跃会话不变量：
     - **分支 A（已在 `trusted_peers.json` 中命中 `peer_device_id`）**：进入准入状态机；若当前无活跃会话，直接激活并回复 `AuthDecision::Accepted { trusted: true, host_info, capabilities, displays }`，同时向被控端推送轻量非阻塞通知（「`<设备名>` 已通过信任列表自动连接」，附「断开」按钮）；若已有活跃会话，则弹窗询问被控端「替换当前连接」或「拒绝」。
     - **分支 B（陌生设备）**：进入防骚扰限流检查（同一 `peer_device_id` 被拒后 10 秒冷却；全局最多 5 个待审批请求；单次 60 秒超时自动拒绝），主窗口前置并弹出苹果风格授权弹窗（展示请求方名称、系统图标、来源 IP、短指纹 `XXXX-XXXX-XXXX`）。
       - **UI 仅提交审批意图，绝不提前落盘信任**：UI 仅向 `HostService` 串行准入状态机提交 `{ request_id, decision: Reject | AllowOnce | AllowAndTrust | ReplaceActive }`。
       - 在串行准入状态机内部按严格原子顺序执行：① 校验 `request_id` 依然有效、未超时、且对应 `peer_device_id` 未被并发撤销；② 若为 `Reject`，回复 `AuthDecision::Rejected { reason }` 并关闭连接；③ 若为 `AllowOnce` 或 `AllowAndTrust`，先检查当前是否存在活跃会话（若等待期间已有其他设备连入且本次决策未含显式替换授权，则拒绝或要求用户确认替换）；④ 校验通过后，仅当决策为 `AllowAndTrust` 时在状态机内原子持久化写入 `trusted_peers.json`；⑤ 若需替换旧会话，先同步完成旧会话完整清理，再授予活跃槽位并发送 `AuthDecision::Accepted`。
     - **替换现有活跃会话的严格顺序**：在向新会话发出 `AuthDecision::Accepted` 之前，准入状态机必须**同步完成旧会话的完整清理**（① 本地执行 `ReleaseAllKeys` 释放旧会话所有按键；② 停止旧会话屏幕采集与编码任务；③ 发送 `SessionCloseReason::ReplacedByNewSession` 并关闭旧 QUIC 连接），清理完毕后才激活新会话。
4. **撤销信任（即时生效且协调待激活请求）**：
   - 在「已信任设备」列表点击「撤销」后，串行准入状态机原子删除 `trusted_peers.json` 对应条目，同时使该 `device_id` 的所有待激活审批失效，并立刻向其活跃 QUIC 连接发送 `SessionCloseReason::TrustRevoked`、执行 `ReleaseAllKeys` 后强制断开连接。

---

### 5.2 QUIC 多路复用信道与连接级流量调度（`sl-transport`）

单条 QUIC 连接内部不仅按语义拆分为 5 类通道，且由 `sl-transport` 统一负责**连接级优先级与带宽调度**，防止大文件传输挤占共享拥塞窗口导致交互或画面抖动：

| 通道类型 | QUIC 映射 | Quinn 流优先级 | 方向 | 职责与 QoS / 调度策略 |
| :--- | :--- | :---: | :--- | :--- |
| **Control Stream** | 1 条持久化双向可靠流 | **+10（最高）** | 双向 | `AuthHello/Decision`、显示器切换、`VideoAck`、关键帧请求、`CursorShapeUpdate`、`ReleaseAllKeys`、键盘物理键码、Unicode `TextInput`、带坐标的鼠标按键/滚轮、心跳 RTT、`ListDir` / `RequestFileDownload` RPC。 |
| **Pointer Datagrams** | QUIC 不可靠数据报（RFC 9221） | 最高（优先发送） | Controller → Host | 高频鼠标移动事件（最高 120 Hz 合并），携带与按键共享的单调 `input_seq: u32`，零重传卡顿。 |
| **Clipboard Stream** | 1 条专用双向可靠流 | **+5** | 双向 | 剪贴板文本/图片同步（上限：文本 4 MB、图片 16 MB）。 |
| **Video Stream** | 按 `generation` 生命周期管理的单向可靠流 | **+3** | Host → Controller | 顺序帧增量流（受限于最多 2 帧在途 `VideoAck` 信用与超时流替换，见 5.3 节）。 |
| **File Transfer Streams** | 动态开启的独立双向可靠流（最多 3 路并发） | **-10（最低）** | 双向 | 256 KB 分块流式传文件 + SHA-256；由 `sl-transport` 统一施加**聚合令牌桶限速调度（Aggregate File Pacer）**——在检测到活跃视频发送、交互输入突增或 QUIC RTT 相对基线抬升（如 `> base_rtt + 15ms`）时，动态削减全部文件流总发送速率，为 Control / Pointer / Video 预留明确带宽余量。 |

---

### 5.3 低延迟屏幕采集、自适应脏块混合编码与 WebGL2 渲染契约

#### 5.3.1 两级有界背压与「代际流替换」不变量（零花屏 + 零 QUIC 积压）
为确保无论采集端、QUIC 网络链路还是前端 WebView 出现波动都不会堆积旧帧，设计严格的两级有界机制：
1. **采集 → 编码（容量为 1 的覆盖槽）**：采集线程按目标帧率（30/60 fps）抓帧并直接覆盖最新原始帧槽位，绝不排队。编码线程始终以最新抓帧与 `ref_frame`（上一帧已发出的参考帧）做 64×64 块级 `u64` 差分：**仅当脏块数为 0 且当前没有待执行的 `lossy_text_mask` 无损回精任务时才跳过发送**（满足回精条件时绕过零脏块跳过逻辑，见 5.3.2 节）。
2. **编码 → QUIC 链路（代际 `VideoAck` 信用 + 区分普通帧/关键帧的停滞流替换）**：
   - 每个 `VideoFramePacket` 携带单调 `generation: u32` 与 `frame_seq: u64`。
   - 控制端在解码并应用到 `ClientFramebuffer` 后，通过高优先级 Control Stream 回传 `VideoAck { generation, frame_seq }`。Host 侧严格限制**在途未确认视频帧最多 2 帧（`MAX_QUIC_VIDEO_INFLIGHT = 2`）**；信用耗尽时编码线程暂停编码（最新原始帧持续覆盖槽位，自然合并后续变化）。
   - **停滞检测与代际流替换（防止大关键帧被短超时反复重置）**：
     - 普通增量帧停滞阈值暂定 **`150 ms`**：无论停滞发生在 QUIC 写入阻塞，还是写入已完成但**最老一帧未确认增量等待 `VideoAck` 超过 `150 ms`**（例如对端停止确认导致 2 帧信用耗尽），均独立触发代际流替换恢复。
     - **替换关键帧（`is_keyframe == true`）采用进度感知/尺寸自适应恢复期限**：只要 QUIC 流发送窗口仍在持续推进写出字节，就不因单帧传输耗时超过 150 ms 而中断；仅当关键帧发送无字节进展持续超过 **`500 ms`** 或整帧等待 `VideoAck` 超过尺寸自适应上限（`max(1000 ms, frame_bytes / 128 KB/s)`）时才视为真正停滞并再次重建流。由此保证在 50 Mbps 等限速链路下，超过 150 ms 的大关键帧依然能稳定送达并恢复画面。
     - 一旦触发以下任一条件——① 切换显示器；② 分辨率改变；③ 收到控制端 `RequestKeyframe`；④ 触发上述普通帧或关键帧停滞判定——Host 立即 **`reset()` 废弃旧的单向 QUIC Video Stream**，将 `generation` 自增 `+1`，清空 `ref_frame` 与旧代状态，打开一条全新的单向 QUIC Video Stream 发送**完整关键帧（`is_keyframe = true`）**。
   - 控制端维护 `active_generation`，自动丢弃并忽略一切 `generation < active_generation` 的过期帧与残余数据；Host 同样忽略所有过期 `generation` 的 `VideoAck`。由此保证切换显示器或短暂丢包后，新画面永不被旧流的积压字节堵住。

#### 5.3.2 自适应 64×64 混合编码与「静止文本无损回精（Lossless Refinement）」
用户可在工具栏选择三种预设模式（默认 **自动均衡**）：
- **自动均衡（默认）**：
  - 对每个 64×64 脏块做轻量采样（隔行采样 64 个像素统计唯一颜色数与相邻色差），标记其是否为**文本/扁平 UI 块（`is_text_tile`）**：
    - 当整帧脏块占比 `<= 45%` 且 `is_text_tile == true`：直接使用 **`TileEncoding::Lz4Rgba`**（纯 4:4:4 无损 RGBA + `lz4_flex`）。
    - 当整帧脏块占比 `> 45%`（含初次全屏关键帧、全屏滚动、拖窗）或属于高色数摄影/视频块：使用 **`TileEncoding::Jpeg`**（动态质量：脏占比 45%~75% 时 Q=82，>75% 时 Q=72）保证高帧率低带宽；同时对其中**判定为 `is_text_tile == true` 的坐标位记入当前代际的 `lossy_text_mask`**。
  - **静止后自动无损回精（绕过零脏块跳过、显式收敛预算）**：
    - 静止判定条件：连续满足脏块占比 `< 10%` 达到 **`120 ms` 真实经过时间且至少经过 2 个采集周期**（30 fps 与 60 fps 均行为确定）。
    - 一旦满足静止条件且 `lossy_text_mask` 非空，**编码循环显式绕过「0 脏块跳过发送」逻辑**，在有可用 `VideoAck` 信用时，每个周期从当前最新屏幕像素中取出最多 **`64` 个** 仍处于 `lossy_text_mask` 的文本块，打包为 `TileEncoding::Lz4Rgba`（4:4:4 无损）回精帧发送并清除对应标记位，直至 `lossy_text_mask` 归零。
    - 确定性收敛预期：总回精批次数为 `ceil(pending_lossy_text_tiles / 64)`，在可用 `VideoAck` 信用门控下于静止后依次完成（例如 1080p 下约 510 块满屏文本 ≈ 8 个批次，在 60fps 下约 130~200ms、30fps 下约 260~350ms 全部收敛为 100% 4:4:4 无损像素）。
    - 一旦某块随后再次发生像素变化或代际重置，其旧的 `lossy_text_mask` 状态立即按新像素重新评估。
- **文字清晰优先**：全部脏块优先走 `Lz4Rgba` 4:4:4 无损编码（仅单帧压缩后 > 2 MB 时临时降级 JPEG 并记录 `lossy_text_mask` 供静止后回精）。
- **高流畅优先**：除纯色块外均走 `Jpeg (Q=78)` 追求最高帧率与最低 CPU。

#### 5.3.3 高分屏分辨率策略、远端光标同步与捕获异常恢复
1. **HiDPI / 4K–5K 分辨率封顶策略**：
   - 控制端在 `AuthHello` 中上报本机 WebGL2 `max_texture_size`（至少 2048，现代 GPU 通常 8192/16384）。
   - 被控端支持三档采集分辨率预设（可在工具栏实时切换并触发 `generation + 1`）：
     - **逻辑 1×（默认推荐）**：对 Retina / 150%–200% DPI 高分屏按逻辑分辨率采集（或高质量双线性缩放），长边默认封顶 **2560 px** 且绝不超过 `controller_max_texture_size`——既避免 5K 物理帧下本机 WS 原始 RGBA 达到 3.5 GB/s 饱和，又保持桌面文字清晰锐利。
     - **1080p 省流**：长边封顶 1920 px，适合弱 Wi-Fi。
     - **原始物理像素**：按原生分辨率采集（仍受 `controller_max_texture_size` 安全封顶），并通过 `rayon` 并行执行 64×64 脏块差分与编解码。
2. **独立远端光标形态通道（零鼠标拖影 + 静态零视频带宽）**：
   - 屏幕抓帧默认**不**把硬件光标合成进桌面视频帧（避免每次晃动鼠标触发视频脏块编码）。
   - Host 侧以轻量轮询/事件提取当前系统光标的可见性、热点 `(hotspot_x, hotspot_y)` 与 RGBA 位图哈希（Windows `GetCursorInfo`/`GetIconInfo`、macOS `NSCursor`、Linux `x11rb` `XFixes`；若平台受限则优雅回退为控制端默认本地光标）。
   - 仅在 `shape_hash` 发生变化时，通过 Control Stream 发送 `ControlMessage::CursorShapeUpdate { shape_hash, visible, width, height, hotspot_x, hotspot_y, rgba_lz4 }`（控制端按 `shape_hash` LRU 缓存 32 个光标图像），前端直接应用为远程画布的 CSS 自定义光标，实现零渲染延迟且完整呈现 I-beam 文本光标、窗口拉伸箭头与手型光标。
3. **捕获异常与 Windows 安全桌面恢复**：
   - 严格遵循 V1 用户态非目标：当 Windows 弹出 UAC 提权框或进入 Winlogon 锁屏安全桌面时，用户态 DXGI 会返回 `ACCESS_LOST`（且用户态 GDI `BitBlt` 同样无法读取安全桌面）。此时采集器发送 `ControlMessage::CaptureStatusChanged(CaptureStatus::SecureDesktopPaused)`，控制端在画布上方呈现柔和的苹果风状态胶囊（「远端正处于系统安全桌面或锁屏，待恢复后自动续传」），后台以 150ms→500ms 退避探测恢复；一旦返回用户桌面，立即重建采集器并触发 `generation + 1` 新流关键帧，全程不断开 QUIC 会话。
   - GDI `BitBlt` 回退专用于**常规用户态非 DXGI 环境**（如部分虚拟机、无硬件加速驱动或 RDP 虚拟显示）。

#### 5.3.4 Rust → WebView 本机回环二进制通道、WebGL2 渲染与重连契约
为解决 Tauri WebView 的媒体桥接吞吐、拷贝次数、安全边界与页面重载恢复问题，制定如下契约：
1. **本机监听与单会话鉴权**：
   - Rust 在应用启动时于 `127.0.0.1:0`（仅本机回环随机端口）启动 `tokio-tungstenite` WebSocket 服务。
   - 每打开一个独立远程会话窗口 `session-<id>`，Rust 生成 **256-bit 加密随机一次性 `ws_token`**，绑定 `(session_id, ws_token)`，通过受 Tauri ACL 保护的 `invoke("get_session_bridge_info", { sessionId })` 仅向该会话窗口返回。
   - WebSocket Upgrade 握手必须同时满足：① 校验 `Origin` 属于合法 Tauri 应用源（`tauri://localhost`、`http://tauri.localhost`、`https://tauri.localhost` 或 dev 模式 `http://localhost:1420`）；② 携带的 `ws_token` 精确匹配且未被消耗（**单次有效，建连即作废**）。
2. **Rust 侧解码 + 镜像帧缓冲（ClientFramebuffer）**：
   - 控制端 Rust 核心收到 QUIC 视频帧后，在 Rust 原生多线程中解码 `Lz4Rgba`/`Jpeg` 并写入内存中的 `ClientFramebuffer`（同步更新 `dirty_mask`），随后立即回传 QUIC `VideoAck`。
   - Rust 与前端采用 **WebView 信用背压（`MAX_WS_INFLIGHT = 2`）**：每次推送二进制帧 `SLVF`（24 字节头 + 累计脏块 `[x, y, w, h, raw_rgba]`）消耗 1 信用；前端 WebGL2 在 `requestAnimationFrame` 内逐块 `gl.texSubImage2D` 更新纹理并绘制后，回传 9 字节二进制 `WS_ACK(frame_seq)` 归还信用。信用为 0 时 Rust 持续将后续帧合并进 `dirty_mask`，等下次 `WS_ACK` 到达一次性推送最新脏块。
3. **WebSocket 断开 / WebView 重载与窗口关闭策略**：
   - **WebView 重载或本机 WS 意外断开（但远端 QUIC 会话仍存活）**：独立窗口重新调用 `invoke("get_session_bridge_info", { sessionId })` 时，Rust 验证调用窗口标签与 `session_id` 归属一致后，**强制关闭该会话原有的旧 WS 连接**、签发全新的单次有效 `ws_token`、重置 `ws_inflight_credits = MAX_WS_INFLIGHT`，并在新 WS 建连瞬间将当前 `ClientFramebuffer` 标记全脏推送完整帧快照（保证静态桌面立即恢复画面）；若 10 秒内无窗口重连，则视作前端崩溃并主动清理关闭 QUIC 会话。
   - **用户关闭远程窗口（`CloseRequested`）**：立刻向远端发送 `ReleaseAllKeys` 与 `SessionCloseReason::UserDisconnected`，清理本机 WS 通道与 QUIC 连接。
4. **同通道超低延迟输入回传**：
   - 前端将鼠标移动、按键、滚轮、键盘事件封装为 10~24 字节紧凑二进制帧，直接通过该已鉴权本机 WebSocket 写回 Rust（绕开 Tauri JSON IPC），由 Rust 按 5.2 / 5.4 节规则即时分发至 QUIC。

---

### 5.4 键鼠输入、跨通道位置一致性与高分屏映射（`sl-input`）

1. **精准坐标映射（兼容 Retina / Windows DPI 缩放 / 多显示器）**：
   - 前端 Canvas 监听 Pointer 事件，严格按**实际视频渲染区域（剔除黑边 Letterbox，适配 Fit 与 1:1 缩放）**计算归一化坐标 `(nx, ny) ∈ [0.0, 1.0]`。
   - Host 收到 `(display_id, nx, ny)` 后按操作系统原生坐标系转换：
     - **Windows**：查询当前虚拟桌面总包围盒 `(vx, vy, vw, vh)`，将目标显示器的物理像素坐标映射为 `SendInput` 绝对坐标 `[0..65535]`（`MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`）。
     - **macOS**：按 `DisplayInfo` 全局逻辑点坐标 `(display.x + nx * logical_width, display.y + ny * logical_height)` 注入 `CGEvent`。
     - **Linux (X11)**：按 X11 根窗口全局像素坐标 `(display.x + nx * width_px, display.y + ny * height_px)` 注入 XTest。
2. **跨通道点击/滚轮位置一致性契约（防止数据报乱序导致点偏）**：
   - 控制端为所有指针动作（移动数据报、可靠鼠标按键、可靠滚轮）维护**同一把单调递增序号 `input_seq: u32`**。
   - 走可靠 Control Stream 的 **`MouseButtonEvent` 与 `MouseScrollEvent` 必须显式携带 `(display_id, nx, ny, input_seq)`**。
   - Host 维护当前最新已接收指针位置 `(last_mouse_seq, last_display_id, last_nx, last_ny)`：
     - 收到不可靠 `PointerMove` 数据报：若 `seq <= last_mouse_seq` 直接丢弃；否则更新最新位置并移动系统指针。
     - 收到可靠 `MouseButtonEvent` / `MouseScrollEvent`：首先将系统指针移动到事件携带的 `(display_id, nx, ny)` 处并注入按键/滚轮；若 `event.input_seq >= last_mouse_seq`，则推进 `last_mouse_seq = event.input_seq` 并记录该位置（自动丢弃随后迟到的旧移动数据报）；若此时已经提前收到了更新的移动数据报（`last_mouse_seq > event.input_seq`），则在注入完该次点击/滚轮后立即将指针恢复至已记录的更新位置 `(last_display_id, last_nx, last_ny)`，既保证点击落在精准目标像素，又不丢失用户随后的指针移动。
3. **物理键码 + 本地中文 IME 混合输入、能力门控快捷键与防卡键**：
   - **混合输入模型（完美支持中文/CJK 输入法与开发快捷键）**：远程画布绑定一个零尺寸不可见聚焦 `<textarea>`：
     - **非组合态按键与快捷键**（`!e.isComposing && e.key !== 'Process'`）：前端读取 `KeyboardEvent.code` 映射为 `sl-protocol::PhysicalKeyCode`（`u16`），并对常规快捷键调用 `preventDefault()` 拦截透传（如 `Ctrl/Cmd+W/R/T/S/C/V/A/Z`、`Tab`、`F1~F12`）。
     - **本地中文/CJK 输入法组合态**（`compositionstart` → `compositionend`）：组合期间抑制裸 `keydown` 发送，候选词上屏时通过 Control Stream 发送 **`ControlMessage::TextInput { text: String }`**（清空隐藏输入框），Host 侧调用操作系统原生 Unicode 注入接口（Windows `SendInput` `KEYEVENTF_UNICODE`、macOS `CGEventKeyboardSetUnicodeString`、Linux `enigo::text()` / X11 Unicode keysym）直接上屏中文字符，无需反复切换远端输入法；同时用户若切回英文态，亦可直接使用远端自身输入法。
   - 独立远程窗口失焦（`blur`）、切出全屏或断开时，前端与 Host 双保险自动执行 **`ReleaseAllKeys`**（释放按下的全部键追踪集合）。
   - **主机能力门控快捷键菜单（`HostCapabilities.supported_shortcuts`）**：工具栏「快捷键」菜单严格由被控端在握手时声明的能力动态渲染，**不向用户提供底层系统无法注入的无效组合键**：
     - **Windows（用户态 `SendInput`）**：提供 `Alt+Tab`、`Ctrl+Shift+Esc`（任务管理器）、`Win+D`、`Win+Tab`（明确**不包含**用户态无法注入的 `Ctrl+Alt+Del` 与会导致会话永久锁死的 `Win+L`）。
     - **macOS**：提供 `Cmd+Tab`、`Cmd+Space`、`Ctrl+Up`（调度中心）。
     - **Linux (X11)**：提供 `Alt+Tab`、`Super`。
   - **跨系统修饰键友好映射（设置可选）**：如 macOS 控制 Windows/Linux 时支持 `Cmd ↔ Ctrl` 智能切换。

---

### 5.5 双向剪贴板共享（`sl-clipboard`）

- 控制端与被控端在活跃会话且剪贴板同步开启时，各自运行 250ms 轻量轮询器（通过 `arboard` 读取文本或图像并计算 SHA-256 摘要，并尽量结合平台剪贴板序列号——如 Windows `GetClipboardSequenceNumber`、macOS `NSPasteboard.changeCount`——加速变化判定）。
- **一次性消费防回环状态机（支持合法 `X → Y → X` 重复复制）**：
  - 本地独立维护两个状态：
    1. `last_observed_hash: Option<[u8; 32]>`（本机最近一次轮询观察到的剪贴板摘要，以及可选 `last_observed_seq`）。
    2. `pending_remote_suppression: Option<PendingRemoteWrite { sha256: [u8; 32], post_write_seq: Option<u64> }>`（仅针对**单次成功的远端写入**生成的一次性抑制令牌）。
  - 收到远端 `ClipboardPacket { kind: Text | ImageRgba, sha256, payload }` 并成功写入本机剪贴板后，读取写入后的平台序列号（若支持）并设置 `pending_remote_suppression = Some(...)`。
  - 下次轮询读取当前本机内容 `(cur_hash, cur_seq)`：
    - 若与 `pending_remote_suppression` 匹配（`cur_hash == pending.sha256` 且序列号未前进到更新的本地写入）：更新 `last_observed_hash = Some(cur_hash)`，**并立即消费清空 `pending_remote_suppression = None`**（不回发）。
    - 若读取到了任何不同内容（例如用户复制了 `Y`）：立即清除过期抑制令牌 `pending_remote_suppression = None`，更新 `last_observed_hash = Some(Y)` 并同步发送 `Y` 给对端。
    - 此后用户再次手动复制 `X` 时，因 `pending_remote_suppression` 早已被消费清空且 `X != last_observed_hash(Y)`，`X` 将被正常同步给对端。
- 单条内容超出上限（文本 > 4 MB 或未压缩图像 > 16 MB）时跳过自动同步并记录温和提示。

---

### 5.6 双向高速文件与文件夹互传（`sl-transfer`）

1. **共享根目录白名单与句柄绑定授权模型（防 TOCTOU 竞态与特殊文件滥用）**：
   - 被控端维护显式共享根目录白名单 `allowed_roots`（默认包含系统用户主目录 `$HOME` / `USERPROFILE` 以及默认接收目录 `~/Downloads/ScreenLink`；用户可在「偏好设置 → 共享目录」中显式增删其他目录或 Windows 盘符如 `D:\Projects`）。
   - **打开即校验（防路径检查与打开分离的 TOCTOU 漏洞）**：
     - 对 `ListDir`、`RequestFileDownload` 以及递归文件夹遍历中的**每一个源条目**，`sl-transfer` 必须通过已授权根句柄按组件逐段安全打开（Unix 使用 `openat` + `O_NOFOLLOW | O_NONBLOCK` 拒绝符号链接跟随；Windows 打开句柄后立即调用 `GetFinalPathNameByHandleW` 与重解析点标志校验其真实路径归属 `allowed_roots` 且非越界重解析点）。
     - 在开始流式读取前，必须对**已打开的文件描述符/句柄本身**调用 `file.metadata()` 校验其为普通文件（`is_file() == true`），严格拒绝符号链接、命名管道（FIFO）、套接字、字符/块设备等非普通文件类型。任何 `..` 路径穿越（如 `../../etc/passwd`）或越界符号链接一律拒绝。
2. **单文件、多文件与递归文件夹传输协议（含接收方落盘主权与批次完结契约）**：
   - **上传发起（Controller → Host）**：
     - 拖拽本地文件或文件夹进远程窗口：通过 Tauri v2 原生 `onDragDropEvent` 直接取得真实本地路径（零 WebView 内存拷贝），目标目录默认指向 Host 的接收目录（`~/Downloads/ScreenLink`）。
     - 在「远端文件浏览器」抽屉点击「上传到当前目录」：目标目录指向当前浏览且经 Host `allowed_roots` 校验通过的远端目录。
   - **远端浏览与下载（Browse-to-Download 闭环 + 接收方落盘主权）**：
     1. 控制端发送 `ControlMessage::ListDir { request_id, path: Option<String> }`（`None` 返回已配置 `allowed_roots` 快捷入口），Host 返回 `DirListing { request_id, current_path, entries: Vec<DirEntry> }`。
     2. 用户点选远端文件或文件夹下载时，控制端先在本地记录**接收方自主拥有的待决请求条目 `pending_downloads[request_id] = { local_dest_dir, expected_kind: SingleFile | FolderBatch, bound_id: Option<u64> }`**，再向 Host 发送会话级 **`ControlMessage::RequestFileDownload { request_id, remote_path }`**。
     3. Host 按第 1 条的句柄级授权规则打开并校验 `remote_path`；不合法立即回复 `FileDownloadRejected { request_id, reason }`；合法则发起关联同一 `request_id` 的单文件 `FileOffer` 或递归文件夹批次传输。
     4. **接收方落盘主权与单次绑定边界**：控制端收到下载方向 `FileOffer` 或 `BatchStart` 时，**仅根据本地 `pending_downloads[request_id]` 决定落盘根目录，完全忽略对端传入的任何 `target_dir` 字段**；每个 `request_id` 按 `expected_kind` **严格单次绑定**到一个单文件 `transfer_id` 或一个文件夹 `batch_id`（文件夹批次仅接受绑定 `batch_id` 的子成员），并在拒绝、取消、完成或会话终止时立即注销该 `request_id` 授权。V1 **默认拒绝任何未经控制端主动请求的 Host→Controller 推送**（`request_id` 缺失或未匹配一律回复 `FileRejected::UnsolicitedPushNotAllowed`）。
   - **结构化安全相对路径与递归文件夹批次完结协议**：
     - `FileOffer { transfer_id, request_id: Option<u64>, batch_id: Option<u64>, target_dir: Option<String>, relative_segments: Vec<String>, total_size, direction }` 使用严格分段相对路径数组（如 `["report.pdf"]` 或 `["project", "src", "main.rs"]`），接收端强制校验每个分段非空、非 `.` / `..`、不含路径分隔符或 Windows 盘符/保留字符。
     - **递归文件夹批次生命周期（Control Stream，支持流式发现嵌套空目录）**：
       1. 发送端启动遍历时先发送 **`BatchStart { batch_id, request_id, root_folder_name, target_dir: Option<String> }`**（下载方向控制端忽略 `target_dir` 并绑定 `pending_downloads[request_id]`）。接收端在已钉住的授权目标目录内创建冲突安全的顶层根目录（如 `project` 或 `project (1)`）。
       2. 遍历过程中：每发现一个需要保留的子目录（含嵌套空目录）可流式发送 **`BatchDir { batch_id, relative_segments }`**；每发现一个通过句柄校验的普通文件则发送关联该 `batch_id` 的 `FileOffer` 并在独立文件流中传输；遇越界符号链接或不可读/不支持文件类型则跳过并记录 `SkippedEntry { relative_path, reason }`。
       3. 遍历结束后，发送端发送终态消息 **`BatchComplete { batch_id, total_offered_files: u64, total_declared_dirs: u64, skipped_entries: Vec<SkippedEntry> }`**。
       4. 接收端**仅在同时收到 `BatchComplete`、已处理全部 `total_declared_dirs` 个目录声明且全部 `total_offered_files` 个文件均进入终态（`Completed | Failed | Cancelled`，支持 0 文件纯空目录树）后**，才将整个文件夹批次标记为完结并注销对应 `request_id`。
3. **接收侧目录钉住（Confinement）、并发无覆盖安全发布与完整性保障**：
   - 发送端按 **256 KB 分块** 流式读取并计算流式 SHA-256，受 `sl-transport` 连接级文件限速调度器控制；末尾发送 `FileFinish { sha256 }`。
   - **接收侧目录边界钉住（防接收端组件被本地符号链接重定向）**：接收端先解析并校验授权目标根目录（上传对应 Host 的 `allowed_roots` 目标目录；下载对应 Controller 的 `pending_downloads[request_id].local_dest_dir`），通过该已验证目录边界逐段安全创建子目录（拒绝穿越既有符号链接组件），并在该边界内以 `OpenOptions::new().write(true).create_new(true)` 创建传输专属的唯一暂存文件 `.screenlink-<transfer_id>.slpart`。
   - **原子无覆盖发布（Atomic No-Replace Publish）**：SHA-256 校验通过后，将目标文件按序号候选列表 `["name.ext", "name (1).ext", ..., "name (999).ext"]` 执行平台原生**原子不覆盖发布**循环：
     - **Unix（macOS / Linux）**：调用 `std::fs::hard_link(&staging, &candidate)`（内核原子保证目标已存在时返回 `AlreadyExists` 绝不覆盖），成功后再 `remove_file(&staging)`。
     - **Windows**：调用 Win32 `MoveFileExW`（**严禁设置 `MOVEFILE_REPLACE_EXISTING`**，内核原子保证目标已存在时返回 `ERROR_ALREADY_EXISTS` / `ERROR_FILE_EXISTS`）。
     - 若返回已存在则递增尝试下一个序号（上限 1000 次）；若目标文件系统不支持原子无覆盖操作或超过重试上限，则明确报告发布失败，绝不静默覆写已有用户文件。
   - 任意取消、校验失败或断线立即删除对应的 `.screenlink-<transfer_id>.slpart` 临时文件。
   - 并发队列：同时最多运行 3 个文件流，多余文件/文件夹子项自动排队并在 UI 中按单文件或批次聚合展示进度。

---

### 5.7 跨平台权限与兼容性引导（macOS / Windows / Linux）

| 平台 | 所需系统权限 / 运行前提 | 应用内检测与引导策略 |
| :--- | :--- | :--- |
| **macOS** | 被控端需授予 **屏幕录制（Screen Recording）** 与 **辅助功能（Accessibility）** 权限（控制端仅观看则无需权限）。 | 启动及进入被控状态时自动检测两项 TCC 状态；若缺失，主界面顶部展示苹果风柔和提示条，提供一键跳转「系统设置 → 隐私与安全性」按钮，并实时检测授权生效状态。 |
| **Windows** | Win10/11 内置 WebView2；首次监听局域网 UDP 端口可能触发 Windows Defender 防火墙弹窗。 | 启动检测端口绑定状态，如被占用自动回退并提示；若遇到管理员权限窗口（UAC）无法注入输入，在状态栏清晰提示“目标窗口需管理员权限”。 |
| **Linux** | 依赖系统 `webkit2gtk`；控制端支持 X11 与 Wayland；被控端 V1 原生支持 X11（纯 Rust `x11rb` + `enigo` X11/XTest，无 `libpipewire`/`libclang` 构建依赖）。 | 启动检测 `XDG_SESSION_TYPE`；若检测到 Wayland 会话，自动保持控制端完全可用并将「允许被控」置为不可用状态，主界面顶部呈现清晰指引（建议切换至 X11 会话以作为被控端），绝不静默失败。 |

---

## 6. 苹果简洁风 UI 设计规范（Apple Minimalist Design System）

### 6.1 视觉语言与色彩 Token
- **主题模式**：默认跟随系统（`System`），支持设置页切换 `浅色 (Light)` / `深色 (Dark)`。
- **核心色彩**：
  - 浅色模式：窗口底色 `#F5F5F7`，卡片面 `#FFFFFF`，毛玻璃侧栏 `rgba(242, 242, 247, 0.80)`（`backdrop-filter: blur(20px)`），细边框 `rgba(0, 0, 0, 0.06)`，主文字 `#1D1D1F`，次文字 `#6E6E73`，强调蓝 `#007AFF`。
  - 深色模式：窗口底色 `#1C1C1E`，卡片面 `#2C2C2E`，毛玻璃侧栏 `rgba(28, 28, 30, 0.82)`，细边框 `rgba(255, 255, 255, 0.08)`，主文字 `#F5F5F7`，次文字 `#98989D`，强调蓝 `#0A84FF`。
  - 语义状态色：在线/已信任 `#34C759`，等待授权 `#FF9500`，警告/断开/撤销 `#FF3B30`。
- **字体与排版**：
  - `-apple-system, BlinkMacSystemFont, "SF Pro Text", "SF Pro Display", "PingFang SC", "Microsoft YaHei UI", sans-serif`
  - 所有 IP、端口、指纹短码、延迟（`8 ms`）、帧率（`60 fps`）、传输速率（`118.5 MB/s`）统一使用 `font-variant-numeric: tabular-nums` 防止数值跳动抖动。
- **圆角与动效**：主卡片 `14px`、按钮与输入框 `10px`、状态胶囊 `9999px`；过渡动画统一 `180ms cubic-bezier(0.2, 0.8, 0.2, 1)`，干净克制。

### 6.2 三个核心界面布局
1. **主控制窗口（`960×640`，最小 `780×520`）**：
   - **左侧毛玻璃导航栏（220px）**：顶部本机信息卡（本机名、局域网 IP:端口、允许被控开关、本机指纹码复制）；导航项：**局域网设备**、**已信任设备**、**传输记录**、**偏好设置**；底部简洁状态指示（权限健康徽章）。
   - **右侧主内容区**：
     - 顶部胶囊形快速直连栏（输入 `IP` 或 `IP:端口` 回车即连）。
     - 「局域网设备」视图：按系统图标（macOS / Windows / Linux 极简矢量图标）排布的卡片列表，清晰展示主机名、IP、信任胶囊（`已信任` 绿标或 `需授权` 灰标）及蓝色「连接」主按钮。
     - 「已信任设备」视图：展示设备名、系统、指纹短码、授权时间、最近连接时间与「撤销信任」红色文字按钮。
2. **被控端信任授权弹窗**：
   - 苹果原生模态 Sheet 风格：居中圆角卡片，上方柔和设备图标，清晰列出请求者主机名、系统、来源 IP 与大号等宽核对指纹 `XXXX-XXXX-XXXX`（带 60 秒倒计时微弱进度环），底部横向排布三个明确按钮：**拒绝** / **仅本次允许** / **允许并永久信任（主蓝色）**。
3. **独立远程控制窗口（`1280×800`，支持最大化与原生全屏）**：
   - **画布区**：纯黑背景居中承载 WebGL2 远程画面，支持「适应窗口（Fit）」与「原始比例（1:1）」切换。
   - **顶部悬浮毛玻璃胶囊工具栏（HUD）**：静止 2.5 秒自动上收隐去（支持图钉锁定常驻），悬停顶部边缘平滑滑出：
     - 远端主机名 + 绿点状态
     - 实时遥测胶囊：`11 ms · 60 fps`
     - 多显示器选择器（仅多屏时可展开）
     - 画质切换（自动 / 清晰 / 流畅）
     - 剪贴板同步开关
     - 快捷组合键弹出菜单（按 `HostCapabilities` 动态展示可用组合键，如 Windows `Alt+Tab` / `Ctrl+Shift+Esc` / `Win+D`，macOS `Cmd+Tab` / `Cmd+Space`）
     - 文件传输抽屉切换按钮（有传输任务时显示微型环形进度）
     - 全屏按钮 + 红色断开按钮
   - **右侧毛玻璃滑出抽屉（340px）**：包含「传输队列」与「远端文件浏览器」两个苹果分段控件（Segmented Control）标签页，方便上传/下载/查看进度。

---

## 7. 仓库目录结构与测试验证策略

### 7.1 Workspace 目录规划与严格单向依赖图（DAG）
```text
d:\Project\屏幕互联\
├── Cargo.toml                         # Rust Workspace（管理核心 crates 与 tauri 壳）
├── crates/
│   ├── sl-protocol/                   # 零平台依赖的纯协议 DTO 层：所有跨网络/跨模块共享类型均归属此处
│   │                                  # （DisplayInfo, PhysicalKeyCode, HostCapabilities, VideoFramePacket,
│   │                                  #  TileEncoding, InputEvent, ClipboardPacket, FileOffer, DirEntry, ControlMessage）
│   ├── sl-identity/                   # Ed25519/X.509 身份、SPKI 指纹、TrustedPeerStore / KnownHostStore（依赖 sl-protocol）
│   ├── sl-transport/                  # quinn QUIC + rustls(ring) mTLS、UDP 发现、流优先级与聚合文件限速调度（依赖 sl-protocol, sl-identity）
│   ├── sl-capture/                    # ScreenCapturer + CursorCapturer Trait（Win DXGI+GDI / macOS CG / Linux x11rb + Mock）
│   ├── sl-codec/                      # 64x64 脏块引擎（LZ4-444 + JPEG + lossy_text_mask 回精）、ClientFramebuffer（依赖 sl-protocol）
│   ├── sl-input/                      # InputInjector Trait（enigo 后端 + Mock；内部完成 sl-protocol::PhysicalKeyCode/坐标 → OS 事件转换）
│   ├── sl-clipboard/                  # arboard 监听/写入 + 一次性防回环状态机（依赖 sl-protocol）
│   ├── sl-transfer/                   # 256KB 分块流式传输、SHA-256、独占暂存 + 原子不覆盖发布、目录 RPC（依赖 sl-protocol, sl-transport）
│   └── sl-core/                       # HostService（单会话串行准入）+ ControllerSession（全路径主机身份校验）顶层编排
├── apps/
│   └── desktop/                       # Tauri v2 前端与桌面外壳（仅依赖 sl-core + sl-protocol）
│       ├── package.json               # React 19 + TypeScript + Vite + Tailwind CSS v4 + lucide-react
│       ├── src/                       # 苹果简洁风组件、WebGL2 渲染器、多窗口路由
│       └── src-tauri/                 # Tauri commands/events、多窗口管理、127.0.0.1 鉴权二进制 WS 桥
├── .github/workflows/ci.yml           # Windows / macOS / Linux 三端编译与测试矩阵
└── docs/superpowers/specs/            # 设计文档
```

**强制依赖方向规则**：
- `sl-protocol` 为最底层叶子 crate，**严禁**依赖任何平台/采集/输入/网络/GUI crate。
- 平台适配 crate（`sl-capture`、`sl-input`、`sl-clipboard`、`sl-codec`、`sl-identity`）仅单向依赖 `sl-protocol`，并在各自边界内完成原生类型与 `sl-protocol` DTO 之间的转换。
- `sl-transport` 依赖 `sl-protocol` 与 `sl-identity`；`sl-transfer` 依赖 `sl-protocol` 与 `sl-transport`；`sl-core` 聚合上述全部领域 crate；`apps/desktop/src-tauri` 仅通过 `sl-core` 与 `sl-protocol` 驱动系统，杜绝环状依赖。

### 7.2 分层自动化测试与延迟验收策略
1. **纯逻辑与协议单元测试（`cargo test`）**：
   - `sl-protocol`：所有消息类型的编码/解码往返测试、畸形帧/超长帧拒绝测试。
   - `sl-identity`：证书生成与 SPKI 指纹一致性、原子写入与撤销、持久化重加载测试。
   - `sl-codec`：静态画面 0 脏块测试；**默认自动模式下全屏有损关键帧后保持画面静止，验证在 30fps 与 60fps 下均绕过零脏块跳过逻辑并分批完成 `lossy_text_mask` 无损 4:4:4 像素级还原**；分辨率切换 `generation` 关键帧恢复测试；背压下 `ClientFramebuffer` 多帧脏区合并测试。
   - `sl-clipboard`：**`X → Y → X` 序列测试**（验证接收远端 `X` 不回发、本地复制 `Y` 正常发送、随后再次本地复制 `X` 仍正常发送）、超大载荷拒收测试。
   - `sl-input`：不同缩放比例（100%/150%/200%）与负坐标副屏的 HiDPI 坐标映射测试；**移动数据报乱序/丢失场景下可靠点击事件精准落点且保留更新移动位置**的单元测试；失焦 `ReleaseAllKeys` 单元测试；Unicode `TextInput` 注入边界测试；平台 `HostCapabilities` 快捷键过滤测试。
   - `sl-transfer`：单文件与递归文件夹（含空子目录、`BatchStart`/`BatchComplete` 终态聚合与跳过越界符号链接摘要）分块传输 + SHA-256 校验通过、校验失败清理 `.slpart`、**并发提交同名文件及发布竞态下原子无覆盖自动递增序号测试**、**已打开句柄校验拒绝越界符号链接与非普通文件、控制端拒绝未请求的 Host 推送且忽略对端 `target_dir`**、白名单外路径穿越（`../../etc/passwd`）拦截测试。
2. **端到端本机回环集成测试（`sl-core` Integration Tests）**：
   - 在本机启动独立 `sl-core` 节点（Mock 屏幕采集器 + Mock 键鼠注入器），通过真实 `quinn` QUIC mTLS 回环连接，完整验证：
     - **双向身份校验**：发现列表路径与手动 IP 路径下的首次确认、已知指纹放行、**同地址/发现项密钥变更阻断并要求重新配对**测试。
     - **单会话串行准入、消息级沙盒门控与并发竞态**：**负面测试：`PendingApproval` 状态下在已打开的 Stream #0 发送可靠键鼠输入或 `ListDir` RPC 以及 Pointer Datagrams 均被立即阻断/断开**；审批等待期间已信任设备抢先接入时的串行裁决与旧会话完整清理；验证 `AllowAndTrust` 在准入失效/撤销竞态下不会提前落盘信任；「仅本次允许」重连仍需审批；「允许并永久信任」重连免弹窗直连；撤销信任瞬间失效待审批项并踢断活跃会话。
     - **视频代际流替换、限速大关键帧恢复与拥塞调度**：模拟接收端/链路停滞触发流重置后废弃旧流、开启新 `generation` 关键帧并丢弃旧代残余帧；**在限速链路上验证单帧耗时超过 150 ms 的替换关键帧仍能凭进度感知期限完整送达并恢复 `ClientFramebuffer`**；在**人为限速链路（如 50 Mbps 模拟瓶颈）+ 双向持续大文件传输并发**下，断言控制流按键/点击与视频帧送达延迟仍保持在界限内（P95 控制事件 < 15 ms，视频帧龄 < 50 ms）。
     - **Browse-to-Download 与文件夹批次闭环**：通过 `ListDir` 获取远端条目 → `RequestFileDownload`（绑定控制端 `pending_downloads[request_id]` 本地目录）→ 触发 Host `BatchStart`/`FileOffer(request_id)`/`BatchComplete` → 校验空目录保留与下载文件 SHA-256 一致。
   - 本机 `127.0.0.1` 二进制 WebSocket 桥安全与重连测试：错误 `ws_token` 拒绝、重复使用已消费 token 拒绝、非法 `Origin` 拒绝、合法 `SLVF` + `WS_ACK` 信用循环、以及**模拟 WebView 断连重载后换发新 token、踢断旧 WS 并立刻推送完整帧快照恢复画面**。
3. **端到端交互延迟度量与实机验收标准**：
   - **遥测埋点**：每帧与每条采样输入记录分阶段时间戳：`capture_ms`（采集耗时）、`encode_ms`（编码耗时）、`quic_rtt_ms`（网络往返）、`decode_ms`（Rust 解码耗时）、`present_ms`（本机 WS 发送至 WebGL2 `requestAnimationFrame` `WS_ACK` 耗时），并在 HUD 悬停提示框实时展示。
   - **实机验收基准（千兆有线 / Wi-Fi 6 局域网，1080p@60fps 办公桌面基准）**：
     - 测量端点：控制端输入事件发出 → 被控端收到并触发画面变化 → 控制端 WebGL2 完成绘制并回传 `WS_ACK`（总软件管线延迟 `pipeline_latency_ms = rtt/2 + capture + encode + rtt/2 + decode + present`）。
     - 无文件传输稳态下目标：**P50 ≤ 15 ms，P95 ≤ 25 ms**；双向持续大文件传输并发下目标：**P95 交互输入往返 ≤ 20 ms，画面帧龄 P95 ≤ 40 ms**。
4. **前端与三端构建验证**：
   - `pnpm typecheck`（`tsc --noEmit`）+ `pnpm build` + Vitest 单元测试（坐标映射、快捷键拦截、`SLVF` 二进制解析器）。
   - Windows 本机实编运行 Tauri v2 桌面端验证；配置 GitHub Actions 三端 CI（`windows-latest`、`macos-latest`、`ubuntu-latest`）确保条件编译零报错。

---

## 8. 留给实现阶段决定的细节（Left to the Builder）
- 具体 crate 精确小版本号（锁定 Cargo.lock 以确保当前 Rust 1.99 / MSVC 环境零冲突编译）。
- 64×64 脏块颜色方差阈值的微调常量（在基准测试中校准 CPU 耗时与压缩率平衡点）。
- React 组件内部状态管理细节（Zustand 或 React Context/Store）与 Tailwind v4 具体工具类组织方式。
- 系统托盘（Tray）图标右键快捷菜单的细节文案与图标 SVG 绘制。
