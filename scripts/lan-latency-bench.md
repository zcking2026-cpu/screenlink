# ScreenLink 局域网端到端延迟与并发文件传输实机验收手册

本手册定义了 **ScreenLink（屏幕互联）** 在真实局域网环境下（千兆有线 Ethernet 与 Wi-Fi 6）的标准化 1080p@60fps 端到端交互延迟及双向大文件并发负载验收流程，对应设计文档 §7.2.3 节验收门槛。

---

## 1. 测试拓扑与环境前提

| 项目 | 最低 / 标准要求 |
| :--- | :--- |
| **被控端（Host）** | Windows 10/11（DXGI Desktop Duplication）、macOS 14+（已授予屏幕录制 + 辅助功能）或 Linux X11，分辨率设为 `1920×1080`（或高分屏开启「自适应 / 逻辑 1×」） |
| **控制端（Controller）** | 另一台同局域网物理机，启用 WebGL2 硬件加速 |
| **网络拓扑 A（有线基准）** | 两台设备直连同一千兆以太网交换机 / 路由器（1000 Mbps 全双工，无 VPN / 代理） |
| **网络拓扑 B（无线基准）** | 两台设备接入同一 5 GHz Wi-Fi 6（802.11ax）AP，信号强度 ≥ -60 dBm |
| **应用配置** | 画质模式：`自动（Auto）`；采集分辨率：`逻辑 1×` 或 `1080p`；目标帧率：`60 fps`；剪贴板同步：`开启` |
| **构建方式** | Release 构建：`pnpm --dir apps/desktop build` + `cargo build --locked --release -p screenlink-desktop --features custom-protocol`（各平台 Release 打包详见 `README.md`） |

---

## 2. 端到端遥测口径（WebGL2 `WS_ACK` 闭环与实时 UI 代理估算）

ScreenLink 在每一帧与采样输入路径中采集以下五个分阶段耗时，通过 Tauri 前端事件通道 `screenlink://core-event` 持续推送 `TelemetryUpdated { session_id, telemetry }` 事件，并在远程窗口顶部悬浮 HUD 延迟胶囊悬停面板实时展示（注：`TelemetryUpdated` 样本经 Tauri 事件流分发至前端 WebView，而非写入 Rust 进程 stdout 日志）：

1. **`capture_ms`**：被控端屏幕采集耗时（DXGI / CoreGraphics / x11rb 抓帧到原始 RGBA 覆盖槽）。
2. **`encode_ms`**：被控端 64×64 脏块差分 + `Lz4Rgba`/`Jpeg` 编码耗时。
3. **`rtt_ms`**：QUIC Control Stream 高优先级 `Ping`/`Pong` 网络往返时间。
4. **`decode_ms`**：控制端 Rust 原生解码并写入 `ClientFramebuffer` 耗时。
5. **`present_ms`**：本机 `127.0.0.1` 鉴权二进制 WebSocket 在 `ws_tx.send(...)` **发送完成后（post-WS-send）** 开始计时，至前端 WebGL2 完成 `gl.texSubImage2D` + `gl.drawArrays` 并回传 9 字节 `WS_ACK` 的闭环耗时（由 `apps/desktop/src-tauri/src/ws_bridge.rs` 计时，**不含**本机 `127.0.0.1` TCP 环回发送耗时）。

> [!NOTE]
> **实时 UI 代理估算（Live UI Proxy Estimates）说明**：
> `TelemetryUpdated.rtt_ms` 与 `TelemetryUpdated.pipeline_latency_ms` 属于**实时 UI 代理估算值**，用于 HUD 实时趋势监控与稳态诊断，不等同于真实物理输入端到端往返或真实单向画面帧龄：
> - `TelemetryUpdated.rtt_ms` 反映的是 QUIC Control Stream 周期性 `Ping`/`Pong` 探针往返，而非每次 `MouseMove`/`KeyEvent` 的独立回显耗时。
> - `TelemetryUpdated.pipeline_latency_ms` 为各分阶段叠加估算（`rtt_ms + capture_ms + encode_ms + decode_ms + present_ms`），且其中的 `present_ms` 从 post-WS-send 起算（不含本机 TCP 环回发送时间）。
> - 单向画面帧龄的分阶段估算拆解为 `capture_ms + encode_ms + rtt_ms/2 + decode_ms + present_ms`；物理真实帧龄与并发输入往返请按第 3、4 节实测口径测量。

总软件管线延迟公式（UI 代理估算）：

$$\text{pipeline\_latency\_ms} = \frac{\text{rtt\_ms}}{2} + \text{capture\_ms} + \text{encode\_ms} + \frac{\text{rtt\_ms}}{2} + \text{decode\_ms} + \text{present\_ms}$$

---

## 3. 验收门槛（Pass / Fail Criteria）

| 测试场景 | 指标项 | 千兆有线 / Wi-Fi 6 验收门槛 |
| :--- | :--- | :--- |
| **场景 A：无文件传输稳态（1080p60 办公桌面）** | `pipeline_latency_ms` **P50** | **≤ 15 ms** |
| **场景 A：无文件传输稳态（1080p60 办公桌面）** | `pipeline_latency_ms` **P95** | **≤ 25 ms** |
| **场景 B：双向持续大文件传输并发** | 交互输入往返（Loaded Input Round-Trip，Control / Pointer）**P95** | **≤ 20 ms** |
| **场景 B：双向持续大文件传输并发** | 远程画面帧龄（Loaded Frame Age，采集 → WebGL `WS_ACK`）**P95** | **≤ 40 ms** |
| **场景 C：静止文本无损回精（Auto 模式）** | 停止滚动后 4:4:4 像素级锐利收敛 | **≤ 350 ms 内无彩边、零模糊，稳态零流量** |

---

## 4. 标准化执行步骤

### 步骤 1：启动双端并开启调试日志
- **被控端（Host）**：
  ```powershell
  $env:RUST_LOG = "info,sl_core=debug"
  .\target\release\screenlink-desktop.exe
  ```
- **控制端（Controller）**：
  ```powershell
  $env:RUST_LOG = "info,sl_core=debug,screenlink_desktop_lib=debug"
  .\target\release\screenlink-desktop.exe 2>&1 | Tee-Object -FilePath .\bench-controller.log
  ```
- 在控制端发现列表中点击被控端连接（首次需核对 `XXXX-XXXX-XXXX` 短码并在被控端点击「信任并允许」），确认独立远程窗口左上角 HUD 显示 `60 fps` 且当前处于 `自动` / `60 fps`。

### 步骤 2：场景 A — 1080p60 稳态办公交互基准（60 秒）
1. 在被控端打开 IDE（如 VS Code）或代码编辑器 + 浏览器文档页。
2. 持续 60 秒执行常规办公交互：
   - 匀速移动鼠标并点击不同菜单/标签页（每 2 秒一次点击）；
   - 使用中文输入法（CJK IME）连续输入中英文混合文本；
   - 滚轮平滑滚动长代码文件，随后静止 2 秒观察文字 4:4:4 无损回精。
3. 悬停顶部 HUD 延迟胶囊核对各分阶段毫秒数；在开发调试模式或 WebView DevTools 控制台中订阅 Tauri 事件流 `screenlink://core-event`，过滤 `TelemetryUpdated` 载荷（持续采集至少 300 条样本），统计 `telemetry.pipeline_latency_ms` 的 P50 与 P95：
   ```javascript
   // 在远程控制窗口 DevTools Console 中采样 300 条 TelemetryUpdated 事件计算 P50 / P95
   const samples = [];
   const unlisten = await window.__TAURI_INTERNALS__.invoke("plugin:event|listen", {
     event: "screenlink://core-event",
     target: { kind: "Any" },
     handler: window.__TAURI_INTERNALS__.transformCallback((e) => {
       const t = e.payload?.TelemetryUpdated?.telemetry;
       if (t) samples.push(t);
     }),
   });
   // 采样结束后按 samples.map(s => s.pipeline_latency_ms).sort((a, b) => a - b) 计算 P50 / P95
   ```

### 步骤 3：场景 B — 双向持续大文件并发负载基准（60 秒）
1. 在两端各自准备一个 **1 GB 随机二进制测试文件**（避免零字节压缩失真）：
   ```powershell
   # Windows PowerShell 生成 1 GiB 随机测试文件
   $bytes = New-Object byte[] (4MB)
   $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
   $fs = [System.IO.File]::OpenWrite("$env:TEMP\screenlink-bench-1g.bin")
   for ($i = 0; $i -lt 256; $i++) { $rng.GetBytes($bytes); $fs.Write($bytes, 0, $bytes.Length) }
   $fs.Close()
   ```
2. **同时发起双向传输**：
   - 将本地 1 GB 文件直接**拖入远程控制窗口**触发上传（Controller → Host）；
   - 打开右侧「文件传输 → 远端文件」抽屉，点击被控端 1 GB 文件**下载**（Host → Controller）。
3. 在双向文件流并发运行期间（持续 60 秒），按以下可复现端点与实测方法同时记录两项场景 B 验收指标（`TelemetryUpdated.rtt_ms` 与 `TelemetryUpdated.pipeline_latency_ms` 仅作实时 UI 代理估算参考）：
   - **并发交互输入往返（Loaded Input Round-Trip ≤ 20 ms P95）**：
     - **实机测量端点与步骤**：在控制端连续发送 `MouseMove` / `KeyEvent`（例如匀速画圈移动光标并在被控端高对比度文本/画布窗口中敲击按键），测量从控制端派发 `MouseMove`/`KeyEvent` 的挂钟时间点，到收到对应 `Pong` / 被控端回显时间戳或被控端视觉状态变化回传到控制端之间的 **wall-clock 时间差**（连续采集 ≥ 30 组样本取 P95）；同时记录 `TelemetryUpdated.rtt_ms` 作为 Control Stream 并发延迟代理参考。
     - **自动化环回基准（CI / 本地回归）**：`crates/sl-core/tests/e2e_session_tests.rs` 中的 **Test 6d**（`video_latest_slot_stale_generation_slow_keyframe_and_50mbps_loaded_latency`）在 50 Mbps 双向限速并发文件夹下载与文件上传负载下，直接验证并发控制通道 RTT（`control_p95_ms < 15.0 ms`）与视频帧龄（`frame_age_p95_ms < 50.0 ms`），可用 `cargo test -p sl-core --test e2e_session_tests video_latest_slot_stale_generation_slow_keyframe_and_50mbps_loaded_latency` 复现。
   - **并发远程画面帧龄（Loaded Frame Age ≤ 40 ms P95）**：
     - **实机测量端点与步骤**：测量从**被控端帧采集时间戳（Host frame capture timestamp）**到**控制端 WebGL2 完成 `gl.drawArrays` 并回传 `WS_ACK`** 的端到端帧龄（连续采集 ≥ 30 组样本取 P95）：
       1. **PTP / NTP 时钟同步法**：在两台物理局域网机器上先执行 PTP（或同局域网本地 NTP 服务器）时钟同步，将双端时钟偏差校准后，对比被控端日志中的帧采集时间戳与控制端 `gl.drawArrays` 后 `WS_ACK` 完成时间；或
       2. **毫秒时钟叠层 + 高速摄影法**：在被控端桌面全屏或窗口置顶显示毫秒级数字时钟叠层（on-screen millisecond clock overlay），将控制端与被控端显示器并排摆放，使用高速相机 / 240fps+ 慢动作录像同框拍摄，读取控制端渲染完成画面与被控端实时画面上的毫秒差值，作为端到端物理帧龄实测值。
     - **UI 分阶段估算对照**：同时通过 `TelemetryUpdated` 记录单向帧龄分阶段代理估算 `capture_ms + encode_ms + rtt_ms/2 + decode_ms + present_ms`（注意 `ws_bridge.rs` 中 `present_ms` 从 post-WS-send 起算，不含本机 `127.0.0.1` TCP 环回发送耗时）。
4. 等待传输完成，核对两端接收文件 SHA-256 与源文件一致，且无 `.slpart` 残留。

### 步骤 4：场景 C — 关键恢复与安全边界抽检
- **WebGL / Fit vs 1:1**：在 HUD 切换「适应」与「1:1」模式，确认点击菜单边缘与滚动条精准对齐；点击黑边 Letterbox 区域无异常偏移。
- **UAC 安全桌面恢复（Windows Host）**：在被控端触发一次 UAC 弹窗，确认控制端弹出柔和毛玻璃提示胶囊「远端正在显示 UAC 安全桌面，操作完成后自动恢复」；关闭 UAC 后 1 秒内自动恢复关键帧，无需重连。
- **撤销信任即刻踢断**：在被控端「已信任设备」点击「撤销信任」，确认控制端窗口立即收到 `TrustRevoked` 并安全断开，且无卡键。

---

## 5. 实测记录模板（发布签收留档）

> 发布前请在真实双机局域网环境中填写下表并归档：

| 测试日期 | 网络环境 | 主机 / 控制端 OS | 场景 A 稳态 P50 (≤15ms) | 场景 A 稳态 P95 (≤25ms) | 场景 B 并发输入 P95 (≤20ms) | 场景 B 并发帧龄 P95 (≤40ms) | 结论 |
| :--- | :--- | :--- | :---: | :---: | :---: | :---: | :---: |
| YYYY-MM-DD | 千兆有线 | Win11 ↔ macOS | _待实测_ | _待实测_ | _待实测_ | _待实测_ | ⬜ PASS / FAIL |
| YYYY-MM-DD | Wi-Fi 6 | Win11 ↔ Linux X11 | _待实测_ | _待实测_ | _待实测_ | _待实测_ | ⬜ PASS / FAIL |
