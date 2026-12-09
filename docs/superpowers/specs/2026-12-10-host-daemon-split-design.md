# ScreenLink 控制端与常驻监听端拆分架构设计（方案 A）

- **日期**：2026-12-10
- **状态**：待评审与确认
- **选定方案**：方案 A — 独立纯 Rust 常驻监听守护进程 `screenlink-hostd` + 本机鉴权控制 IPC + 按需启停控制/管理端 `screenlink-desktop`

---

## 1. 背景、目标与非目标

### 1.1 背景
当前 ScreenLink 将被控端（`HostService`）与控制端（`ControllerSession`）聚合在单个 Tauri 桌面进程 `screenlink-desktop` 的 `CoreRuntime` 中，关闭应用窗口会直接执行 `CoreRuntime::shutdown()`，中断正在进行的被控会话并停止局域网监听。

为满足「服务常驻系统、控制窗口随开随关、支持纯被控部署」的日常使用需求，将程序拆分为两个职责清晰的独立 OS 进程与可执行文件。

### 1.2 核心目标
1. **彻底进程与二进制拆分**：
   - **`screenlink-hostd`**：纯 Rust 后台常驻监听守护进程，**零 Tauri / 零 WebView / 零 GTK / 零 WebKit2GTK 依赖**，支持单独分发和运行于仅需被控的机器。
   - **`screenlink-desktop`**：按需启动的苹果极简风远程控制端与本机监听服务管理端；关闭窗口仅退出 GUI 与本机发起的外连控制会话，**绝不中断**后台 `screenlink-hostd` 及正在进行的被控会话。
2. **登录态常驻与开机自启**：
   - 支持三平台用户登录会话（Interactive / Graphical User Session）常驻：macOS `LaunchAgent`（Aqua）、Windows 当前用户登录自启（`HKCU\...\Run`）、Linux `systemd --user`（无 systemd 时回退 XDG Autostart）。
3. **本机无感管理与首次授权体验**：
   - 控制端打开时自动连接本机 `screenlink-hostd`，实时展示设备码、监听端口、权限状态、在线被控状态、已信任设备列表与偏好设置，并可直接启停监听服务与开关开机自启。
   - 已信任设备连接时在后台静默放行，不打扰用户；未信任设备首次连接且 GUI 未运行时，`screenlink-hostd` 自动唤起本机审批界面（纯监听环境无 GUI 时提供 CLI 审批指令与非阻塞提示）。
4. **平滑兼容升级**：
   - 复用现有配置目录与 `identity.key` / `trusted_peers.json` / `known_hosts.json` / `preferences.json`，已配对信任的设备升级后**无需重新配对**，且继续严格禁止本机自连。

### 1.3 明确非目标
- **不实现 Windows Session-0 / macOS LaunchDaemon / Linux 系统级 Pre-Login 服务**：登录前锁屏界面与 UAC 提权服务安装不在本次范围（登录态常驻下 DXGI / Media Foundation / ScreenCaptureKit / X11 均直接可用，无需特权会话桥接）。
- **不改变既有 QUIC mTLS 线协议**：`sl-protocol`、`sl-transport`（QUIC 握手与数据面）、`sl-capture`、`sl-codec`、`sl-input`、`sl-clipboard`、`sl-transfer` 的远端通信协议保持 100% 向前/向后兼容。

---

## 2. 总体架构与工作区划分

```mermaid
flowchart LR
    subgraph Remote["局域网远端设备"]
        RC["远端控制端 (QUIC mTLS)"]
        RH["远端被控端 (QUIC mTLS)"]
    end

    subgraph LocalHost["本机用户登录会话"]
        subgraph Daemon["screenlink-hostd (常驻纯 Rust 进程)"]
            HDR["HostDaemonRuntime<br/>HostService (UDP 27890)<br/>LanDiscoveryService (主动 UDP 27891)"]
            IPCS["HostIpcServer<br/>Unix UDS 0600 / Win 127.0.0.1:0<br/>+ 256-bit Token 鉴权"]
            WAKE["Approval Wake-up<br/>唤起 GUI 或 CLI 提示"]
            HDR <--> IPCS
            HDR --> WAKE
        end

        subgraph Desktop["screenlink-desktop (按需 Tauri GUI 进程)"]
            CR["ControllerRuntime<br/>ControllerSession (UDP Ephemeral)<br/>被动发现回退 (UDP 27891)"]
            WSB["WsBridgeServer<br/>127.0.0.1 二进制帧桥接"]
            IPCC["HostIpcClient<br/>自动重连 + 全量状态同步"]
            UI["React 19 UI<br/>Sidebar / Devices / Trusted<br/>Preferences / ApprovalSheet / SessionWindow"]
            CR <--> WSB
            WSB <--> UI
            IPCC <--> UI
        end

        subgraph Store["共享用户配置目录 (com.screenlink.desktop)"]
            ID["identity.key / identity.crt<br/>(.identity.lock 并发保护)"]
            TP["trusted_peers.json"]
            KH["known_hosts.json"]
            PR["preferences.json"]
            META["hostd-ipc.json (0600)<br/>hostd.lock"]
        end

        IPCS <==>|本机鉴权 IPC| IPCC
        WAKE -.->|gui_subscribers == 0| Desktop
        HDR --- ID
        HDR --- TP
        HDR --- PR
        IPCS --- META
        CR --- ID
        CR --- KH
        IPCC --- META
    end

    RC <==>|QUIC mTLS| HDR
    CR <==>|QUIC mTLS| RH
```

### 工作区 Crate 与可执行文件布局

| 路径 | Crate / Binary | 职责 | 依赖约束 |
| :--- | :--- | :--- | :--- |
| `crates/sl-identity` | `sl-identity` | 加固 `DeviceIdentity::load_or_generate` 并发首次创建锁（`.identity.lock`） | 仅 `std::fs::File::lock()`，零新增第三方依赖 |
| `crates/sl-transport` | `sl-transport` | 为 `LanDiscoveryService` 新增纯被动监听模式 `start_passive` | 保持既有 `start(beacon, port)` 兼容 |
| `crates/sl-core` | `sl-core` | 拆分 `HostDaemonRuntime` 与 `ControllerRuntime`；保留 `CoreRuntime` 外观兼容旧测试；为 `HostService` 增加只读状态快照查询 | 零 IPC / 零 Tauri 依赖 |
| `crates/sl-host-ipc`（新增） | `sl-host-ipc` | 本机控制 IPC 协议、Server/Client、Token 鉴权、路径解析、跨平台用户态服务管理 `ServiceManager` | 纯 Rust（`tokio` / `serde` / `sl-core` / `sl-protocol`），**零 Tauri/GUI 依赖** |
| `apps/hostd`（新增） | `screenlink-hostd` | 独立常驻监听守护进程与管理 CLI | 依赖 `sl-core`、`sl-host-ipc`、`sl-protocol`；**零 Tauri/WebView/GTK 依赖** |
| `apps/desktop/src-tauri` | `screenlink-desktop` | 纯控制端 + 本机 `hostd` 管理客户端；移除进程内 `HostService` | 依赖 `sl-core`、`sl-host-ipc`、`sl-protocol`、`tauri` |
| `apps/desktop/src` | React 19 前端 | 监听服务状态感知、一键启停、开机自启设置、审批队列水合 | 与现有苹果极简风组件体系保持一致 |

---

## 3. `sl-core` 运行时拆分设计

### 3.1 `HostService` 状态内省增强（`crates/sl-core/src/host.rs`）
当前 `AdmissionActor` 仅通过事件流推送审批请求和会话连接状态；拆分为双进程后，后打开的 GUI 必须能**拉取全量实时快照**，避免漏掉先到事件。

为 `AdmissionActor` 与 `HostService` 新增两个只读查询命令：
- `HostService::pending_approval_requests(&self) -> Vec<HostApprovalRequest>`
  - 根据 `deadline.saturating_duration_since(clock.now())` **动态重新计算剩余 `expires_in_secs`**，确保后打开的审批弹窗倒计时准确，不显示过期的 60 秒初始值。
- `HostService::active_incoming_session(&self) -> Option<ActiveIncomingSessionInfo>`
  - 返回当前正在控制本机的远端信息（`device_id`、`display_name`、`os_kind`、`remote_ip`、`trusted`）。

同时新增事件：
- `CoreEvent::HostApprovalResolved { request_id: u64 }`：当某请求通过任意客户端（GUI 或 CLI）完成批准/拒绝后发出，确保多窗口/多客户端立即同步关闭同一审批弹窗。

### 3.2 `HostDaemonRuntime`（`crates/sl-core/src/host_runtime.rs`）
封装纯监听端全部状态与生命周期：
- **持有组件**：`config_dir`、`DeviceIdentity`、`HostService`（可选，受权限门控）、`LanDiscoveryService`（主动广播 + 收集局域网对端）、`AppPreferences`、`PermissionReport`、缓存的 `PortFallbackNotice` 与 `last_elevation_notice`、`HostRuntimeHooks`（支持无头 E2E 注入）。
- **端口监听与回退**：复用现有 `start_host_with_port_fallback` 逻辑（默认 UDP `27890`，冲突时回退随机端口并发出 `HostPortFallback`）。
- **核心方法**：
  - `snapshot(&self) -> HostDaemonSnapshot`：原子汇总 `LocalDeviceInfo`、`PermissionReport`、`AppPreferences`、`port_fallback`、`last_elevation_notice`、`active_incoming`、`pending_approvals`、`trusted_peers`。
  - `list_raw_discovered_peers(&self) -> Vec<RawDiscoveredPeer>`：返回带 `addr`、`beacon`、`last_seen_unix_ms` 的局域网发现列表（已过滤本机 `device_id_prefix`）。
  - `recheck_permissions()`、`open_permission_settings()`、`list_trusted_peers()`、`revoke_trusted_peer()`、`submit_host_approval()`、`disconnect_active_host_session()`、`set_accepting_connections()`、`update_preferences()`、`shutdown()`。
- **权限门控安全边界**：当 `HostService` 因 macOS 权限未授予或 Linux Wayland 暂未启动时，`HostDaemonRuntime` 进程仍保持存活并响应本机 IPC，用户授权后在 GUI 或 CLI 触发 `recheck_permissions()` 即可原地热启动 `HostService` 并广播更新后的 `DiscoveryBeacon`。

### 3.3 `ControllerRuntime`（`crates/sl-core/src/controller_runtime.rs`）
封装纯控制端全部状态与生命周期：
- **持有组件**：`config_dir`、`DeviceIdentity`、`controller_transport: QuicTransport`（绑定随机 UDP `0`）、`KnownHostStore`（`known_hosts.json`）、`sessions: HashMap<String, Arc<ControllerSession>>`、本地 `AppPreferences` 缓存、按需启停的被动 `LanDiscoveryService`（`Option<LanDiscoveryService>`）。
- **严格禁止本机自连**：
  - `enrich_discovered_peers(raw_peers, trusted_ids)` 显式过滤 `peer.beacon.device_id_prefix == self.identity.device_id.prefix8()`，无论数据来自本机 `hostd` 还是被动 UDP 发现，本机都不会出现在可连接列表中。
  - 手动输入本机 IP/端口连接时，`ControllerSession` 在 QUIC mTLS 握手校验阶段继续拦截并返回 `CoreError::SelfConnectionNotAllowed`。
- **被动局域网发现回退**：
  - 提供 `set_passive_discovery_enabled(enabled: bool)`：
    - 当 `HostIpcClient` 已连上本机 `screenlink-hostd` 时关闭被动发现，直接通过 IPC 获取 `hostd` 维护的发现列表，彻底避免同机双 Socket 绑定 UDP `27891` 的平台差异（尤其 Windows `SO_REUSEADDR` 多播/单播分发不均问题）。
    - 当本机 `screenlink-hostd` 未安装或已停止时自动开启 `LanDiscoveryService::start_passive(local_prefix, prefs.discovery_port)`，纯控制端仍可完整发现并控制局域网内其他主机，且**绝不向外广播虚假 Host 信标**。

### 3.4 向后兼容
现有 `CoreRuntime`（[runtime.rs](file:///d:/Project/屏幕互联/crates/sl-core/src/runtime.rs)）继续保留，内部复用共享构建辅助函数，确保 `crates/sl-core/tests/` 现有全部 E2E 测试零破坏；新增专门针对 `HostDaemonRuntime` 与 `ControllerRuntime` 协作的集成测试。

---

## 4. 共享配置目录、身份并发保护与文件所有权

### 4.1 配置目录一致性（`sl_host_ipc::paths`）
`screenlink-hostd` 与 `screenlink-desktop` 必须解析到**完全一致**的配置目录（兼容现有 Tauri `app.path().app_config_dir()`）：
- 若设置了非空环境变量 `SCREENLINK_CONFIG_DIR`：直接使用该目录（测试与自定义部署隔离）。
- 否则按平台默认：
  - **Windows**：`%APPDATA%\com.screenlink.desktop`
  - **macOS**：`$HOME/Library/Application Support/com.screenlink.desktop`
  - **Linux**：`${XDG_CONFIG_HOME:-$HOME/.config}/com.screenlink.desktop`

### 4.2 首次启动身份并发锁（`crates/sl-identity/src/cert.rs`）
双进程首次同时启动时，若无锁保护，`DeviceIdentity::load_or_generate` 可能产生竞态或覆盖。加固方案：
1. 在 `dir` 下打开/创建 `.identity.lock`（Unix 权限 `0600`），调用 Rust 标准库 `File::lock()` 获取操作系统级独占锁（Windows `LockFileEx` / Unix `flock`）。
2. 持锁后再次检查 `(identity.crt, identity.key)` 是否已存在；若另一进程刚完成生成则直接读取校验，否则原子写入 `identity.key`（`0600`）与 `identity.crt`。
3. 释放文件句柄即自动解锁，无残留锁语义问题。

### 4.3 文件单写者所有权矩阵

| 文件 | 主写者 | 读路径 | 并发与安全策略 |
| :--- | :--- | :--- | :--- |
| `identity.key` / `identity.crt` | 首次启动持锁进程（写一次） | `hostd`、`desktop` | `.identity.lock` 独占锁 + `0600` 权限 + 原子落盘 |
| `trusted_peers.json` | 在线时仅 `hostd`；`hostd` 停止时 `desktop` 可离线管理 | `desktop` 在线走 IPC，离线读盘 | 在线时 `desktop` 禁止直接改盘，杜绝 TOCTOU |
| `known_hosts.json` | 仅 `desktop` | 仅 `desktop` | 原子临时文件 + 重命名 |
| `preferences.json` | 在线时仅 `hostd`；`hostd` 停止时 `desktop` 直接写入 | 双方 | 在线时 `desktop` 经 IPC `UpdatePreferences` 交由 `hostd` 原子落盘并热生效 |
| `hostd.lock` | 仅 `hostd` | — | `File::try_lock()` 防止多实例冲突 |
| `hostd-ipc.json` | 仅 `hostd` | `desktop`、`screenlink-hostd` CLI | Unix `0600` / Windows 用户私有 `%APPDATA%` + 原子落盘 |

---

## 5. 本机控制 IPC 协议与安全设计（`crates/sl-host-ipc`）

### 5.1 传输层与端点发现
- **Unix（macOS / Linux）**：Unix Domain Socket（`tokio::net::UnixListener` / `UnixStream`）
  - 优先路径：`<runtime_dir>/hostd.sock`，父目录权限 `0700`，Socket 文件权限 `0600`。
  - **路径长度保护**：macOS `sun_path` 上限为 104 字节；若 `<config_dir>/run/hostd.sock` 超过 92 字节（如测试临时目录），自动回退到 `/tmp/sl-<uid>-<sha256(config_dir)[..12]>/hostd.sock`，并校验目录属主 `uid == geteuid()` 且模式 `0700`（防止符号链接或抢占攻击）。
  - 绑定前仅在已持有 `hostd.lock` 独占锁后清理遗留死 `hostd.sock`。
- **Windows**：本机回环 TCP `127.0.0.1:0`（操作系统分配随机空闲端口，零端口冲突）。
  - 与 Unix 共用完全一致的异步字节流协议处理器，并结合每实例 256-bit 随机 Bearer Token 强制鉴权。
- **元数据文件 `<config_dir>/hostd-ipc.json`**（在监听绑定成功后原子写入，优雅退出时删除）：
  ```json
  {
    "protocol_version": 1,
    "pid": 42108,
    "started_at_unix_ms": 1796836000000,
    "endpoint": { "Unix": "/Users/.../run/hostd.sock" },
    "auth_token": "<64-hex-chars (256-bit CSPRNG)>",
    "device_id": "<64-hex-chars>",
    "binary_version": "0.1.0"
  }
  ```

### 5.2 帧格式与鉴权握手
- **帧格式**：`u32` 大端长度前缀（最大 `2 MiB`，防内存放大攻击）+ UTF-8 JSON 负载。
- **首帧强鉴权（5 秒超时）**：
  - 客户端发送 `IpcClientFrame::Auth { protocol_version: 1, auth_token, client_kind: DesktopGui | Cli, subscribe_events: bool }`。
  - 服务端校验协议版本，并对 `auth_token` 执行**常量时间比较（constant-time byte comparison）**；失败返回 `AuthErr` 并立即断开连接。
  - 鉴权成功后服务端返回 `IpcServerFrame::AuthOk { daemon_pid, binary_version, snapshot: HostDaemonSnapshot }`；若 `subscribe_events == true`，注册进入事件广播表。

### 5.3 RPC 命令集与事件推送
同一持久连接通过 `req_id: u64` 复用请求/响应与服务端事件推送：

- **RPC 请求（`IpcRequest`）**：
  - `GetSnapshot` → `HostDaemonSnapshot`
  - `ListDiscoveredPeers` → `Vec<RawDiscoveredPeer>`
  - `ListTrustedPeers` → `Vec<TrustedPeerInfo>`
  - `RevokeTrustedPeer { device_id }` → `bool`
  - `SubmitApproval { request_id, decision }` → `()`
  - `DisconnectActiveSession` → `()`
  - `SetAcceptingConnections { accepting }` → `()`
  - `RecheckPermissions` → `PermissionReport`
  - `OpenPermissionSettings` → `()`
  - `GetPreferences` → `AppPreferences`
  - `UpdatePreferences { prefs }` → `()`
  - `ShutdownDaemon` → `()`（触发优雅退出，`exit(0)`）
- **服务端事件（`HostIpcEvent`）**：
  - 转发全部 Host 侧 `CoreEvent`（`HostApprovalRequested`、`HostApprovalExpired`、`HostApprovalResolved`、`HostSessionConnected`、`HostSessionDisconnected`、`HostPortFallback`、`InputElevationRequired`、`PermissionStatusChanged`、`TrustedPeersChanged`、Host 侧 `TransferProgress` / `BatchCompleted`）。
  - 新增 `HostStateChanged(HostDaemonSnapshot)`：任意客户端（CLI 或另一窗口）修改 `accepting_connections`、`preferences` 或权限热启动后即时广播，确保 GUI 状态始终一致。
- **防阻塞背压与重同步**：
  - 每个订阅连接维护独立有界发送队列（容量 `256`），丢弃高频进度通知优先于丢弃关键生命周期事件；若队列仍饱和导致落后，发送 `IpcServerFrame::ResyncRequired(HostDaemonSnapshot)`，慢客户端**绝不阻塞** `HostService` 主循环。

---

## 6. 首次未信任连接审批唤起机制

当远端**已信任设备**连接时，`HostService` 直接在后台放行并开始串流，**完全不启动 GUI**。

当远端**未信任设备**（或需替换当前活跃会话）触发 `CoreEvent::HostApprovalRequested(req)`（有效期 60 秒）时，`screenlink-hostd` 按以下三级策略处理：

1. **有已连接的 `DesktopGui` 订阅者（`gui_subscriber_count > 0`）**：
   - 通过 IPC 推送 `HostApprovalRequested(req)`；`screenlink-desktop` 收到后将主窗口取消最小化并置前，弹出 `ApprovalSheet`。
2. **无 `DesktopGui` 订阅者（GUI 已关闭），且检测到同机伴随 `screenlink-desktop` 可执行文件**：
   - 执行带 **3 秒冷却防抖** 的异步非阻塞唤起（避免短时间多请求重复拉起多个窗口）：
     - 查找顺序：`SCREENLINK_DESKTOP_BIN` 环境变量 → 同级目录伴随路径：
       - **macOS**：若 `screenlink-hostd` 位于 `*.app/Contents/MacOS/screenlink-hostd`，使用 `/usr/bin/open -a <enclosing.app> --args --approval-prompt`（通过 LaunchServices 正确激活 Aqua 前台窗口）；否则直接启动同级 `screenlink-desktop --approval-prompt`。
       - **Windows**：启动同级 `screenlink-desktop.exe --approval-prompt`。
       - **Linux**：在图形会话（存在 `DISPLAY` 或 `WAYLAND_DISPLAY`）下启动同级 `screenlink-desktop --approval-prompt`。
   - `screenlink-desktop --approval-prompt` 启动并完成 IPC 握手后，立即从 `AuthOk.snapshot.pending_approvals` 水合待审批队列，直接展示 `ApprovalSheet` 并聚焦窗口（无竞态漏事件）。
   - 用户点击「允许本次 / 信任并允许 / 拒绝」后，GUI 保持打开方便查看当前被控状态，用户随时关闭窗口即可退回纯后台常驻模式。
3. **纯监听模式（未安装 `screenlink-desktop` 或无图形会话）**：
   - `screenlink-hostd` 输出高可见度结构化日志，附带可直接执行的 CLI 审批命令：
     - `screenlink-hostd approve allow <request_id> --trust`
     - `screenlink-hostd approve allow <request_id>`
     - `screenlink-hostd approve reject <request_id>`
   - 在具备桌面通知能力时发出最佳努力（best-effort、非阻塞、失败忽略）系统提示。

---

## 7. `screenlink-hostd` 守护进程与 CLI 设计

`apps/hostd`（binary 名 `screenlink-hostd`）采用纯 Rust 实现，零桌面框架依赖：

### 7.1 子命令设计
| 命令 | 行为 |
| :--- | :--- |
| `screenlink-hostd` / `screenlink-hostd run [--config-dir <dir>] [--smoke-check]` | 前台/服务模式运行监听守护进程；持 `hostd.lock` 单实例锁；`--smoke-check` 启动完成并验证 IPC 后打印 `SCREENLINK_HOSTD_SMOKE_OK` 并退出 0 |
| `screenlink-hostd status [--json]` | 连接本机 IPC，输出 PID、设备短码、监听端口、允许被控状态、权限状态、在线会话、待审批数量与开机自启状态 |
| `screenlink-hostd service install \| uninstall \| start \| stop \| restart \| status` | 管理本机用户登录态常驻服务 |
| `screenlink-hostd trust list` / `screenlink-hostd trust revoke <device_id>` | 查看与撤销已信任设备（在线走 IPC，即时踢断会话；离线回退读写磁盘） |
| `screenlink-hostd approve list` / `approve allow <id> [--trust] [--replace]` / `approve reject <id>` | 命令行查看并审批待处理连接请求 |
| `screenlink-hostd set-accepting <on\|off>` | 开启或暂停本机被控监听 |
| `screenlink-hostd stop` | 通过本机 IPC 请求正在运行的守护进程优雅退出 |

### 7.2 优雅退出与 Windows 静默常驻处理
- **优雅退出**：监听 `SIGINT` / `SIGTERM`（Unix）与 IPC `ShutdownDaemon`，按序停止 IPC 接收 → 关闭活跃 QUIC 被控会话（`UserDisconnected`）→ 停止发现广播 → 删除 `hostd-ipc.json` 与 Unix Socket → 释放 `hostd.lock` → `exit(0)`。
- **Windows 无黑框常驻策略**：
  - Release 构建在 Windows 上启用 `#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]`，确保通过 `HKCU\...\Run` 登录后开机自启或被 GUI 拉起时**完全无黑色控制台窗口闪烁**。
  - 在非 `run` 的 CLI 子命令入口，若标准输出未重定向则调用 Win32 `AttachConsole(ATTACH_PARENT_PROCESS)` 将输出回显至父终端；若 stdout 被管道/脚本重定向（如 `screenlink-hostd status --json | ConvertFrom-Json`），直接使用继承的标准句柄写入并正常等待退出码。

---

## 8. 跨平台用户登录态服务管理（`sl_host_ipc::service`）

CLI 与 Desktop GUI 共享同一套 `ServiceManager` 实现，避免配置漂移：

### 8.1 macOS：Aqua `LaunchAgent` 与 TCC 权限实测结论
在真实 Apple Silicon macOS 环境（macOS 27.2.1）上的实测结果决定了 macOS 的打包与服务布局：

| 启动方式 | `CFBundleIdentifier` | Screen Recording | Accessibility | 结论 |
| :--- | :--- | :---: | :---: | :--- |
| 脱离 `.app` 包的裸 Mach-O（即使签名同证书 + `--identifier com.screenlink.desktop` + `AssociatedBundleIdentifiers`） | `(null)` | `0`（失败） | `0`（失败） | **不可用** |
| 作为同级二进制打包在 `ScreenLink.app/Contents/MacOS/screenlink-hostd` 内，并签名为 `com.screenlink.desktop` | `com.screenlink.desktop` | **`1`（通过）** | **`1`（通过）** | **采用（零重复授权、`codesign --verify --deep --strict` 通过、无 Dock 图标、无 LaunchServices 重名冲突）** |
| 独立纯监听部署封装为 `ScreenLinkHost.app`（`LSUIElement=true`，`CFBundleIdentifier=com.screenlink.hostd`） | `com.screenlink.hostd` | 授权一次即通过 | 授权一次即通过 | **用于纯被控 Mac 分发** |

**`LaunchAgent` 配置**：
- 路径：`~/Library/LaunchAgents/com.screenlink.hostd.plist`
- 关键项：
  - `Label`: `com.screenlink.hostd`
  - `ProgramArguments`: `["<abs_path_to_screenlink-hostd>", "run"]`
  - `RunAtLoad`: `true`
  - `KeepAlive`: `{ "SuccessfulExit": false }`（异常崩溃自动拉起；通过 `ShutdownDaemon` 正常退出 0 时**不重启**，因此「停止服务」不会误拆开机自启！）
  - `LimitLoadToSessionType`: `Aqua`（确保运行在登录图形会话中，可访问 WindowServer / ScreenCaptureKit / CGEvent）
  - `ProcessType`: `Interactive`（防止 macOS App Nap 与定时器合并压低 60–120 fps 帧率）
  - 日志：`~/Library/Logs/ScreenLink/hostd.log`
- 生命周期：
  - `install`：原子写入 plist → `launchctl bootout gui/<uid>/com.screenlink.hostd`（忽略未加载错误）→ `launchctl bootstrap gui/<uid> <plist>` → `launchctl kickstart -k gui/<uid>/com.screenlink.hostd`。
  - `uninstall`：`launchctl bootout` + 删除 plist。
  - `start`：若 plist 已安装则 `bootstrap`/`kickstart`，否则直接后台拉起 `screenlink-hostd run`。
  - `stop`：优先通过 IPC `ShutdownDaemon` 优雅退出（`exit(0)`，不触发 `KeepAlive` 重启）。

### 8.2 Windows：当前用户登录项（`HKCU\...\Run`）
- 注册表键：`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
- 值名称：`ScreenLinkHost`
- 值数据：`"<abs_path>\screenlink-hostd.exe" run`
- 特性：
  - 无需 UAC 管理员权限，用户登录后自动在交互桌面会话启动，DXGI / Media Foundation / `SendInput` 完全可用；可在任务管理器「启动应用」中直观查看。
  - `install`：写入注册表项并立即启动守护进程；`uninstall`：删除注册表项并停止守护进程。
  - `start`：使用 `CREATE_NO_WINDOW | DETACHED_PROCESS` 拉起 `screenlink-hostd.exe run` 并等待 IPC 就绪（超时 3 秒）。
  - `stop`：优先走 IPC `ShutdownDaemon` 并等待退出（超时 3 秒）。

### 8.3 Linux：`systemd --user`（带 XDG Autostart 回退）
- Unit 路径：`~/.config/systemd/user/screenlink-hostd.service`
- 关键配置：
  - `After=graphical-session.target`
  - `ExecStart="<abs_path>" run`
  - `Restart=on-failure`、`RestartSec=2`
  - `PassEnvironment=DISPLAY XAUTHORITY XDG_SESSION_TYPE WAYLAND_DISPLAY XDG_RUNTIME_DIR`
  - `WantedBy=graphical-session.target default.target`
- `install` / `uninstall` / `start` / `stop` / `restart` 优先调用 `systemctl --user`；若目标环境无活跃 `systemd --user` 会话，自动回退写入 `~/.config/autostart/screenlink-hostd.desktop` 并在前台进程外直接拉起/经 IPC 停止。

---

## 9. `screenlink-desktop` 重构与 UI 交互设计

### 9.1 Tauri 后端重构（`apps/desktop/src-tauri`）
- `AppState` 由 `Arc<CoreRuntime>` 重构为：
  - `controller: Arc<ControllerRuntime>`
  - `host_client: Arc<HostIpcClient>`（后台保活任务每 2 秒探测/重连，维护 `HostConnectionState::Connected(HostDaemonSnapshot) | Disconnected`，并驱动 `controller.set_passive_discovery_enabled(...)` 自动切换）
  - `ws_bridge: Arc<WsBridgeServer>`（完全保留现有高帧率二进制帧通道）
- **启动探测与不越权原则**：
  - `screenlink-desktop` 启动时仅尝试连接已运行的 `screenlink-hostd`，**绝不擅自重启用户已手动停止的守护进程**；若守护进程未运行，则保持纯控制端模式（自动启用被动发现回退），由用户在侧边栏或偏好设置中按需一键启动或开启开机自启。
- **窗口关闭与退出语义**：
  - `RunEvent::Exit` 仅执行 `ws_bridge.shutdown()`、`controller.shutdown()` 与关闭 IPC 客户端连接，**不向 `hostd` 发送关闭指令**。
- **路径漂移感知**：`ServiceManager::status()` 会比对当前已注册的自启路径与伴随 `screenlink-hostd` 路径是否一致，若应用被移动目录则提示一键重新注册。
- **新增 Tauri 命令**（全部走薄代理，不破坏现有命令签名）：
  - `get_host_service_status() -> HostServiceStatusDto`（返回 `daemon_connected`、`daemon_pid`、`autostart_installed`、`hostd_binary_found`、`hostd_binary_path`、`service_mechanism`、`pending_approvals`、`active_incoming`）
  - `install_host_service()` / `uninstall_host_service()` / `start_host_service()` / `stop_host_service()` / `restart_host_service()`
  - 既有 `get_local_info` / `get_permissions` / `recheck_permissions` / `list_trusted_peers` / `revoke_trusted_peer` / `submit_host_approval` / `disconnect_active_host_session` / `set_accepting_connections` / `get_preferences` / `update_preferences` 透明路由至 `host_client`（当 `hostd` 离线时，`get_local_info` 返回本机设备码 + `host_active = false`，`list_discovered_peers` 返回被动发现列表，控制他人不受影响）。

### 9.2 前端界面更新（苹果极简风格）
1. **侧边栏本机状态卡片（[Sidebar.tsx](file:///d:/Project/屏幕互联/apps/desktop/src/components/Sidebar.tsx)）**：
   - 新增 **「后台监听未运行」** 状态展示（灰点 + 精简「启动监听服务」按钮，点击一键拉起 `screenlink-hostd` 并自动同步状态）。
   - 服务运行中展示 **「后台常驻 · UDP :27890」**，明确传达“关闭窗口后监听继续运行”。
2. **偏好设置新增分组「常驻监听服务」（[PreferencesView.tsx](file:///d:/Project/屏幕互联/apps/desktop/src/components/PreferencesView.tsx)）**：
   - 显示守护进程状态（`运行中 (PID ...)` / `未运行`）、可执行文件路径与连接状态。
   - **「登录时自动启动监听服务」** 开关（绑定 `install_host_service` / `uninstall_host_service`）。
   - **「启动 / 停止 / 重启服务」** 按钮（修改 QUIC 端口后可直接点击「重启服务」即时生效，无需手动重开软件）。
   - 底部轻提示：「关闭主窗口仅退出控制界面，后台监听服务将继续在登录会话中常驻运行。」
3. **启动水合（[App.tsx](file:///d:/Project/屏幕互联/apps/desktop/src/App.tsx)）**：
   - 启动及收到 `HostDaemonConnected` 事件时，一次性水合 `localInfo`、`permissions`、`prefs`、`trustedPeers`、`activeIncoming` 与 `approvalQueue`（彻底消除 `--approval-prompt` 冷启动竞态）。

---

## 10. 构建、打包签名与 CI

1. **Windows**：
   - `pnpm --dir apps/desktop build`
   - `cargo build --locked --release -p screenlink-hostd` → `target/release/screenlink-hostd.exe`
   - `cargo build --locked --release -p screenlink-desktop --features custom-protocol` → `target/release/screenlink-desktop.exe`
   - 两个 `.exe` 同目录部署即可自动互相发现；仅需被控的 Windows 机器只需单独拷贝 `screenlink-hostd.exe`。
2. **macOS**：
   - `pnpm --dir apps/desktop build`
   - `cargo build --locked --release -p screenlink-hostd`
   - `pnpm --dir apps/desktop tauri build --bundles app`
   - 将 `target/release/screenlink-hostd` 放入 `ScreenLink.app/Contents/MacOS/screenlink-hostd`，按序签名：
     1. `codesign --force --sign <CERT_SHA1> --identifier com.screenlink.desktop ScreenLink.app/Contents/MacOS/screenlink-hostd`
     2. `codesign --force --sign <CERT_SHA1> --identifier com.screenlink.desktop ScreenLink.app`
     3. `codesign --verify --deep --strict ScreenLink.app`
   - 提供 `scripts/package-macos-hostd.sh`：为纯被控 macOS 机器生成最小 `ScreenLinkHost.app`（`LSUIElement=true`，`CFBundleIdentifier=com.screenlink.hostd`），满足 macOS TCC 必须绑定 `.app` 包的硬约束。
3. **Linux**：
   - 纯被控端：`cargo build --locked --release -p screenlink-hostd`（仅需 `libx11-dev`、`libxtst-dev`、`libxfixes-dev`，无需安装 WebKitGTK / GTK）。
   - 控制端：`cargo build --locked --release -p screenlink-desktop --features custom-protocol`。
4. **CI（`.github/workflows/ci.yml`）**：
   - 全工作区 `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` 自动覆盖 `sl-host-ipc` 与 `screenlink-hostd`；构建步骤同时构建 `screenlink-hostd` 与 `screenlink-desktop`。

---

## 11. 测试与验收标准

### 11.1 自动化测试
- **`sl-identity`**：多线程/多进程并发首次调用 `DeviceIdentity::load_or_generate` 得到完全一致的 `DeviceId` 且无文件损坏。
- **`sl-transport`**：`LanDiscoveryService::start_passive` 仅接收远端信标、绝不发出自身信标，且正确过滤本机 `device_id_prefix`。
- **`sl-core`**：
  - `HostDaemonRuntime` 与 `ControllerRuntime` 双实例端到端连接、审批、信任免授权、撤销信任立即踢断、本机自连拒绝。
  - `pending_approval_requests` 动态倒计时与 `HostApprovalResolved` 广播。
- **`sl-host-ipc`**：
  - 错误 Token / 错误协议版本被立即拒绝；合法 Token 握手返回完整快照。
  - 事件实时推送、慢客户端背压不阻塞服务端并触发 `ResyncRequired`。
  - 守护进程重启后客户端自动重连并完整水合状态；单实例 `hostd.lock` 阻止重复启动。
  - 跨平台服务文件生成器单测（macOS plist XML、Windows Run 命令转义、Linux systemd unit 内容）。
- **前端 Vitest**：`Sidebar` 监听未运行/运行中状态、`PreferencesView` 服务开关与启停按钮、`App` 审批队列水合测试。

### 11.2 实机跨平台验收（Windows + macOS）
1. **常驻生存验证**：打开 `screenlink-desktop` 开启后台监听并安装登录自启 → 完全关闭 `screenlink-desktop` 窗口 → 验证 `screenlink-hostd` 进程仍在运行 → 另一台设备直接发起控制，已信任设备零弹窗直连、60+ fps 硬件 H.264 流畅可控。
2. **首次连接唤起审批**：撤销信任并关闭被控端 `screenlink-desktop` → 远端首次连接 → 被控端 `screenlink-hostd` 自动唤起 `screenlink-desktop --approval-prompt` 并弹出 `ApprovalSheet` → 点击「信任并允许」后立即建立远程画面。
3. **macOS TCC 实机验证**：在 macOS 上通过 `LaunchAgent` 拉起 `/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd`，验证无需重复授予屏幕录制/辅助功能权限即可完成 SCStream + VideoToolbox 硬件抓屏与键鼠注入。
4. **纯控制端离线回退**：手动停止本机 `screenlink-hostd` → 打开 `screenlink-desktop` → 验证仍能通过被动发现看到局域网其他主机并正常控制。
