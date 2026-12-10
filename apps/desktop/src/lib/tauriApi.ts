import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow } from "@tauri-apps/api/window";

export const CORE_EVENT_TOPIC = "screenlink://core-event";
export const HOST_DAEMON_STATE_TOPIC = "screenlink://host-daemon-state";
export const PREFERENCES_CHANGED_TOPIC = "screenlink://preferences-changed";

// --- Protocol & Core DTOs (matching Rust serde JSON shapes 100% verbatim) ---

export type OsKind = "Windows" | "MacOS" | "Linux";
export type VideoCodecKind = "H264";
export type VideoPipelineKind = "Tile" | "HwH264";
export type QualityMode = "Auto" | "CrispText" | "Smooth";
export type ResolutionPreset = "Logical1x" | "Cap1080p" | "Native";
export type TargetFps =
  | "Fps30"
  | "Fps60"
  | "Fps90"
  | "Fps120"
  | "Fps144"
  | "Fps165"
  | "MatchDisplay";
export type CaptureStatus = "Active" | "SecureDesktopPaused" | "Recovering";
export type TransferDirection = "Upload" | "Download";
export type DownloadKind = "SingleFile" | "FolderBatch";

export interface AvcProfileSpec {
  profile_idc: number;
  constraint_flags: number;
  max_level_idc: number;
}

export interface HwVideoModeCap {
  max_width: number;
  max_height: number;
  max_fps: number;
}

export type ShortcutId =
  | "AltTab"
  | "CtrlShiftEsc"
  | "WinD"
  | "WinTab"
  | "CmdTab"
  | "CmdSpace"
  | "CtrlUp"
  | "Super";

export type RejectReason =
  | "UserRejected"
  | "CooldownActive"
  | "TooManyPending"
  | "Timeout"
  | "HostBusy"
  | "HostNotAccepting"
  | "ProtocolMismatch"
  | "SelfConnectionNotAllowed";

export type SessionCloseReason =
  | "UserDisconnected"
  | "ReplacedByNewSession"
  | "TrustRevoked"
  | "ProtocolViolation"
  | "OrphanBridgeTimeout"
  | { InternalError: string };

export type HostApprovalDecision =
  | "Reject"
  | "AllowOnce"
  | "AllowAndTrust"
  | "ReplaceActive"
  | "ReplaceActiveAndTrust";

export type HostConfirmAction = "ConfirmFirstUse" | "RePairAndReplace" | "Reject";

export type ServiceMechanism =
  | "MacOsLaunchAgent"
  | "WindowsRegistryRun"
  | "LinuxSystemdUser"
  | "LinuxXdgAutostart";

export interface ActiveIncomingSessionInfo {
  device_id: string;
  display_name: string;
  os_kind: OsKind;
  remote_ip: string;
  trusted: boolean;
}

export interface HostServiceStatusDto {
  daemon_connected: boolean;
  daemon_pid: number | null;
  autostart_installed: boolean;
  path_mismatch: boolean;
  hostd_binary_found: boolean;
  hostd_binary_path: string | null;
  registered_binary_path: string | null;
  service_mechanism: ServiceMechanism;
  pending_approvals: HostApprovalRequest[];
  active_incoming: ActiveIncomingSessionInfo | null;
  preferences: AppPreferences | null;
}

export interface PortFallbackNotice {
  requested: number;
  actual: number;
}

export interface LocalInfoDto {
  device_id: string;
  short_code: string;
  display_name: string;
  os_kind: OsKind;
  quic_port: number;
  discovery_port: number;
  accepting_connections: boolean;
  host_active: boolean;
  port_fallback: PortFallbackNotice | null;
  last_elevation_notice: string | null;
}

export interface PermissionReport {
  screen_recording_granted: boolean;
  accessibility_granted: boolean;
  wayland_host_blocked: boolean;
  guidance: string | null;
}

export interface DiscoveredPeerInfo {
  device_id_prefix_hex: string;
  device_id_prefix: number[];
  display_name: string;
  os_kind: OsKind;
  addr: string;
  quic_port: number;
  accepting_connections: boolean;
  last_seen_unix_ms: number;
  known_device_id: string | null;
  is_known_host: boolean;
  is_trusted: boolean;
}

export interface TrustedPeerInfo {
  device_id: string;
  short_code: string;
  display_name: string;
  os_kind: OsKind;
  trusted_at_unix: number;
  last_connected_at_unix: number;
  last_ip: string;
}

export interface KnownHostInfo {
  host_device_id: string;
  short_code: string;
  display_name: string;
  last_ip: string;
  quic_port: number;
  first_seen_at_unix: number;
  last_connected_at_unix: number;
}

export interface HostApprovalRequest {
  request_id: number;
  device_id: string;
  short_code: string;
  display_name: string;
  os_kind: OsKind;
  remote_ip: string;
  expires_in_secs: number;
  is_trusted_peer: boolean;
  has_active_session: boolean;
}

export type HostIdentityPromptKind =
  | "FirstUse"
  | {
      KeyMismatch: {
        expected_device_id: string;
        expected_short_code: string;
        last_display_name: string;
      };
    }
  | {
      AmbiguousPin: {
        candidates: KnownHostInfo[];
      };
    }
  | {
      EndpointConflict: {
        by_prefix: KnownHostInfo;
        by_addr: KnownHostInfo;
      };
    };

export interface HostIdentityPrompt {
  session_id: string;
  addr: string;
  actual_device_id: string;
  actual_short_code: string;
  kind: HostIdentityPromptKind;
}

export interface HostInfo {
  device_id: string;
  display_name: string;
  os_kind: OsKind;
}

export interface HostCapabilities {
  supported_shortcuts: ShortcutId[];
  supports_cursor_shape: boolean;
  supports_unicode_text: boolean;
  supported_hw_codecs: VideoCodecKind[];
}

export interface DisplayInfo {
  id: number;
  name: string;
  width_px: number;
  height_px: number;
  logical_width: number;
  logical_height: number;
  scale_factor: number;
  x: number;
  y: number;
  is_primary: boolean;
  refresh_hz: number | null;
}

export interface SessionTelemetry {
  rtt_ms: number;
  fps: number;
  capture_ms: number;
  encode_ms: number;
  decode_ms: number;
  present_ms: number;
  pipeline_latency_ms: number;
  submitted_draw_fps: number;
  dropped_frames: number;
  active_pipeline: VideoPipelineKind;
  applied_fps: number;
}

export interface CursorShapeEvent {
  session_id: string;
  shape_hash_hex: string;
  visible: boolean;
  width: number;
  height: number;
  hotspot_x: number;
  hotspot_y: number;
  rgba: number[];
}

export type ControllerSessionState =
  | "PendingHostIdentityConfirmation"
  | "Connecting"
  | "Active"
  | { Rejected: RejectReason }
  | { Closed: SessionCloseReason };

export interface SessionSnapshot {
  session_id: string;
  state: ControllerSessionState;
  host_info: HostInfo | null;
  capabilities: HostCapabilities | null;
  displays: DisplayInfo[];
  pending_identity_prompt: HostIdentityPrompt | null;
  capture_status: CaptureStatus;
  telemetry: SessionTelemetry;
  clipboard_enabled: boolean;
  quality_mode: QualityMode;
  resolution_preset: ResolutionPreset;
  target_fps: TargetFps;
  cursor: CursorShapeEvent | null;
  trusted: boolean;
  active_pipeline: VideoPipelineKind;
  applied_fps: number;
  pipeline_generation: number;
  active_display_id: number;
}

export interface SessionBridgeInfo {
  session_id: string;
  ws_url: string;
  ws_token: string;
  max_inflight: number;
}

export interface ConnectSessionResult {
  session_id: string;
  window_label: string;
}

export interface DirEntry {
  name: string;
  path: string;
  is_dir: boolean;
  size: number;
  modified_unix: number;
}

export interface RemoteDirListing {
  current_path: string;
  entries: DirEntry[];
}

export interface SkippedEntry {
  relative_path: string;
  reason: string;
}

export type TransferItemState =
  | "Queued"
  | "Active"
  | { Completed: string }
  | { Failed: string }
  | "Cancelled";

export interface TransferProgressEvent {
  session_id: string | null;
  transfer_id: number;
  batch_id: number | null;
  direction: TransferDirection;
  file_name: string;
  bytes_transferred: number;
  total_bytes: number;
  speed_bps: number;
  state: TransferItemState;
}

export interface BatchSummary {
  session_id: string | null;
  batch_id: number;
  request_id: number | null;
  root_path: string;
  completed_files: number;
  failed_files: number;
  cancelled_files: number;
  declared_dirs: number;
  skipped_entries: SkippedEntry[];
}

export interface AppPreferences {
  display_name: string;
  quic_port: number;
  discovery_port: number;
  target_fps: TargetFps;
  default_quality: QualityMode;
  default_resolution: ResolutionPreset;
  clipboard_enabled: boolean;
  map_cmd_to_ctrl: boolean;
  receive_dir: string;
  allowed_roots: string[];
  theme: "system" | "light" | "dark" | string;
  accepting_connections: boolean;
  default_scale_mode: "fit" | "actual" | string;
  hud_pinned: boolean;
}

export type PreferencesPatch = Partial<AppPreferences>;

export type CoreEvent =
  | { HostApprovalRequested: HostApprovalRequest }
  | { HostApprovalExpired: { request_id: number; device_id: string } }
  | { HostApprovalResolved: { request_id: number } }
  | {
      HostSessionConnected: {
        device_id: string;
        display_name: string;
        os_kind: OsKind;
        remote_ip: string;
        trusted: boolean;
      };
    }
  | { HostSessionDisconnected: { device_id: string; reason: SessionCloseReason } }
  | { HostPortFallback: { requested: number; actual: number } }
  | { InputElevationRequired: { message: string } }
  | { PermissionStatusChanged: { report: PermissionReport; host_active: boolean } }
  | { TrustedPeersChanged: TrustedPeerInfo[] }
  | { HostIdentityConfirmationRequired: HostIdentityPrompt }
  | {
      ControllerSessionActivated: {
        session_id: string;
        host_info: HostInfo;
        capabilities: HostCapabilities;
        displays: DisplayInfo[];
        trusted: boolean;
      };
    }
  | { ControllerSessionRejected: { session_id: string; reason: RejectReason } }
  | { ControllerSessionClosed: { session_id: string; reason: SessionCloseReason } }
  | { CaptureStatusChanged: { session_id: string; status: CaptureStatus } }
  | { CursorShapeUpdated: CursorShapeEvent }
  | { TelemetryUpdated: { session_id: string; telemetry: SessionTelemetry } }
  | {
      VideoPipelineChanged: {
        session_id: string;
        generation: number;
        active: VideoPipelineKind;
        codec: VideoCodecKind | null;
        applied_fps: number;
        coded_width: number;
        coded_height: number;
        display_id: number;
        reason: string | null;
      };
    }
  | {
      DirListingReceived: {
        session_id: string;
        request_id: number;
        current_path: string;
        entries: DirEntry[];
        error: string | null;
      };
    }
  | { FileDownloadRejected: { session_id: string; request_id: number; reason: string } }
  | { TransferProgress: TransferProgressEvent }
  | { BatchCompleted: BatchSummary };

export function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

// --- Typed IPC Command Wrappers (matching apps/desktop/src-tauri/src/commands.rs) ---

export const tauriApi = {
  getHostServiceStatus: () => invoke<HostServiceStatusDto>("get_host_service_status"),
  installHostService: () => invoke<HostServiceStatusDto>("install_host_service"),
  uninstallHostService: () => invoke<HostServiceStatusDto>("uninstall_host_service"),
  startHostService: () => invoke<HostServiceStatusDto>("start_host_service"),
  stopHostService: () => invoke<HostServiceStatusDto>("stop_host_service"),
  restartHostService: () => invoke<HostServiceStatusDto>("restart_host_service"),
  getLocalInfo: () => invoke<LocalInfoDto>("get_local_info"),
  getPermissions: () => invoke<PermissionReport>("get_permissions"),
  recheckPermissions: () => invoke<PermissionReport>("recheck_permissions"),
  openPermissionSettings: () => invoke<void>("open_permission_settings"),
  listDiscoveredPeers: () => invoke<DiscoveredPeerInfo[]>("list_discovered_peers"),
  listTrustedPeers: () => invoke<TrustedPeerInfo[]>("list_trusted_peers"),
  revokeTrustedPeer: (deviceId: string) => invoke<boolean>("revoke_trusted_peer", { deviceId }),
  submitHostApproval: (requestId: number, decision: HostApprovalDecision) =>
    invoke<void>("submit_host_approval", { requestId, decision }),
  disconnectActiveHostSession: () => invoke<void>("disconnect_active_host_session"),
  setAcceptingConnections: (accepting: boolean) =>
    invoke<void>("set_accepting_connections", { accepting }),
  getPreferences: () => invoke<AppPreferences>("get_preferences"),
  updatePreferences: (prefs: AppPreferences) => invoke<void>("update_preferences", { prefs }),
  patchPreferences: (patch: PreferencesPatch) =>
    invoke<AppPreferences>("patch_preferences", { patch }),
  patchViewerPreferences: (patch: { defaultScaleMode?: "fit" | "actual"; hudPinned?: boolean }) =>
    invoke<AppPreferences>("patch_viewer_preferences", {
      defaultScaleMode: patch.defaultScaleMode ?? null,
      hudPinned: patch.hudPinned ?? null,
    }),
  connectDiscoveredPeer: (prefixHex: string, addr: string, maxTextureSize: number) =>
    invoke<ConnectSessionResult>("connect_discovered_peer", {
      prefixHex,
      addr,
      maxTextureSize,
    }),
  connectManualPeer: (addr: string, maxTextureSize: number) =>
    invoke<ConnectSessionResult>("connect_manual_peer", { addr, maxTextureSize }),
  confirmHostIdentity: (sessionId: string, action: HostConfirmAction) =>
    invoke<void>("confirm_host_identity", { sessionId, action }),
  getSessionBridgeInfo: (sessionId: string) =>
    invoke<SessionBridgeInfo>("get_session_bridge_info", { sessionId }),
  getSessionSnapshot: (sessionId: string) =>
    invoke<SessionSnapshot>("get_session_snapshot", { sessionId }),
  closeSession: (sessionId: string) => invoke<void>("close_session", { sessionId }),
  switchDisplay: (sessionId: string, displayId: number) =>
    invoke<void>("switch_display", { sessionId, displayId }),
  setQualityMode: (sessionId: string, mode: QualityMode) =>
    invoke<string | null>("set_quality_mode", { sessionId, mode }),
  setResolutionPreset: (sessionId: string, preset: ResolutionPreset) =>
    invoke<string | null>("set_resolution_preset", { sessionId, preset }),
  setTargetFps: (sessionId: string, fps: TargetFps) =>
    invoke<string | null>("set_target_fps", { sessionId, fps }),
  negotiateVideoCodec: (
    sessionId: string,
    preferredCodec: VideoCodecKind | null,
    acceptedProfiles: AvcProfileSpec[],
    supportedModes: HwVideoModeCap[]
  ) =>
    invoke<void>("negotiate_video_codec", {
      sessionId,
      preferredCodec,
      acceptedProfiles,
      supportedModes,
    }),
  setClipboardEnabled: (sessionId: string, enabled: boolean) =>
    invoke<string | null>("set_clipboard_enabled", { sessionId, enabled }),
  sendShortcut: (sessionId: string, shortcut: ShortcutId) =>
    invoke<void>("send_shortcut", { sessionId, shortcut }),
  listRemoteDir: (sessionId: string, path: string | null) =>
    invoke<RemoteDirListing>("list_remote_dir", { sessionId, path }),
  requestFileDownload: (
    sessionId: string,
    remotePath: string,
    localDestDir: string,
    expectedKind: DownloadKind
  ) =>
    invoke<number>("request_file_download", {
      sessionId,
      remotePath,
      localDestDir,
      expectedKind,
    }),
  uploadLocalPaths: (sessionId: string, localPaths: string[], targetDir: string | null) =>
    invoke<number[]>("upload_local_paths", { sessionId, localPaths, targetDir }),
  cancelTransfer: (sessionId: string, transferId: number) =>
    invoke<void>("cancel_transfer", { sessionId, transferId }),
  cancelBatch: (sessionId: string, batchId: number) =>
    invoke<void>("cancel_batch", { sessionId, batchId }),
  pickDirectory: (title: string | null = null) =>
    invoke<string | null>("pick_directory", { title }),
  pickFiles: (title: string | null = null) => invoke<string[]>("pick_files", { title }),
};

export async function onCoreEvent(handler: (event: CoreEvent) => void): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen<CoreEvent>(CORE_EVENT_TOPIC, (ev) => {
    handler(ev.payload);
  });
}

export async function onHostDaemonState(
  handler: (status: HostServiceStatusDto) => void
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen<HostServiceStatusDto>(HOST_DAEMON_STATE_TOPIC, (ev) => {
    handler(ev.payload);
  });
}

export async function onPreferencesChanged(
  handler: (prefs: AppPreferences) => void
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen<AppPreferences>(PREFERENCES_CHANGED_TOPIC, (ev) => {
    handler(ev.payload);
  });
}

export type NativeDragDropEvent =
  | { type: "enter" | "over"; paths?: string[] }
  | { type: "drop"; paths: string[] }
  | { type: "leave" };

export async function onNativeDragDrop(
  handler: (event: NativeDragDropEvent) => void
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  const webview = getCurrentWebview();
  return webview.onDragDropEvent((ev) => {
    const payload = ev.payload;
    if (payload.type === "enter") {
      handler({ type: "enter", paths: payload.paths });
    } else if (payload.type === "over") {
      handler({ type: "over" });
    } else if (payload.type === "drop") {
      handler({ type: "drop", paths: payload.paths });
    } else {
      handler({ type: "leave" });
    }
  });
}

export async function toggleWindowFullscreen(): Promise<boolean> {
  if (!isTauriRuntime()) return false;
  const win = getCurrentWindow();
  const current = await win.isFullscreen();
  await win.setFullscreen(!current);
  return !current;
}

export async function isWindowFullscreen(): Promise<boolean> {
  if (!isTauriRuntime()) return false;
  return getCurrentWindow().isFullscreen();
}

export async function closeCurrentWindow(): Promise<void> {
  if (!isTauriRuntime()) return;
  await getCurrentWindow().close();
}

export async function setCurrentWindowTitle(title: string): Promise<void> {
  if (!isTauriRuntime()) return;
  await getCurrentWindow().setTitle(title);
}

// --- Display Formatting Helpers ---

export function formatOsName(os: OsKind): string {
  switch (os) {
    case "MacOS":
      return "macOS";
    case "Windows":
      return "Windows";
    case "Linux":
      return "Linux";
  }
}

export function formatServiceMechanism(mechanism: ServiceMechanism): string {
  switch (mechanism) {
    case "MacOsLaunchAgent":
      return "macOS LaunchAgent";
    case "WindowsRegistryRun":
      return "Windows 登录自启";
    case "LinuxSystemdUser":
      return "Linux systemd --user";
    case "LinuxXdgAutostart":
      return "Linux XDG 自启";
  }
}

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let idx = 0;
  while (value >= 1024 && idx < units.length - 1) {
    value /= 1024;
    idx++;
  }
  return `${value.toFixed(value >= 100 ? 0 : value >= 10 ? 1 : 2)} ${units[idx]}`;
}

export function formatSpeed(bps: number): string {
  if (!Number.isFinite(bps) || bps <= 0) return "0.0 MB/s";
  const mbps = bps / (1024 * 1024);
  if (mbps >= 1) {
    return `${mbps.toFixed(1)} MB/s`;
  }
  const kbps = bps / 1024;
  return `${kbps.toFixed(0)} KB/s`;
}

export function formatUnixTime(unixSeconds: number): string {
  if (!unixSeconds || unixSeconds <= 0) return "—";
  const d = new Date(unixSeconds * 1000);
  const yyyy = d.getFullYear();
  const mm = String(d.getMonth() + 1).padStart(2, "0");
  const dd = String(d.getDate()).padStart(2, "0");
  const hh = String(d.getHours()).padStart(2, "0");
  const mi = String(d.getMinutes()).padStart(2, "0");
  return `${yyyy}-${mm}-${dd} ${hh}:${mi}`;
}

export function formatRejectReason(reason: RejectReason): string {
  switch (reason) {
    case "UserRejected":
      return "对方已拒绝本次远程控制请求";
    case "CooldownActive":
      return "请求过于频繁，请稍候 10 秒后重试";
    case "TooManyPending":
      return "对方待确认请求过多，请稍后重试";
    case "Timeout":
      return "等待对方授权确认超时（60 秒）";
    case "HostBusy":
      return "对方当前正处于另一活跃远程控制会话中";
    case "HostNotAccepting":
      return "对方已关闭「允许被控」开关";
    case "ProtocolMismatch":
      return "双方 ScreenLink 协议版本不兼容，请升级客户端";
    case "SelfConnectionNotAllowed":
      return "不能连接并控制本机自身";
  }
}

export function formatCloseReason(reason: SessionCloseReason): string {
  if (typeof reason === "object" && "InternalError" in reason) {
    return `会话异常中断：${reason.InternalError}`;
  }
  switch (reason) {
    case "UserDisconnected":
      return "连接已正常断开";
    case "ReplacedByNewSession":
      return "当前会话已被新的远程控制连接替换";
    case "TrustRevoked":
      return "对方已撤销信任授权，会话立即终止";
    case "ProtocolViolation":
      return "协议校验失败，连接已关闭";
    case "OrphanBridgeTimeout":
      return "本机渲染桥接超时，连接已安全关闭";
  }
}

export function formatShortcutLabel(id: ShortcutId): { keys: string; name: string } {
  switch (id) {
    case "AltTab":
      return { keys: "Alt + Tab", name: "切换窗口" };
    case "CtrlShiftEsc":
      return { keys: "Ctrl + Shift + Esc", name: "任务管理器" };
    case "WinD":
      return { keys: "Win + D", name: "显示桌面" };
    case "WinTab":
      return { keys: "Win + Tab", name: "任务视图" };
    case "CmdTab":
      return { keys: "⌘ + Tab", name: "切换应用" };
    case "CmdSpace":
      return { keys: "⌘ + Space", name: "聚焦搜索" };
    case "CtrlUp":
      return { keys: "⌃ + ↑", name: "调度中心" };
    case "Super":
      return { keys: "Super", name: "活动概览" };
  }
}
