import { type ReactElement, act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "../../App";
import {
  type AppPreferences,
  CORE_EVENT_TOPIC,
  type CoreEvent,
  HOST_DAEMON_STATE_TOPIC,
  type HostServiceStatusDto,
  type LocalInfoDto,
  PREFERENCES_CHANGED_TOPIC,
  type PermissionReport,
  type PreferencesPatch,
  type SessionSnapshot,
  formatServiceMechanism,
} from "../../lib/tauriApi";
import { PreferencesView } from "../PreferencesView";
import { RemoteSessionWindow } from "../RemoteSessionWindow";
import { Sidebar } from "../Sidebar";

const mockInvoke = vi.fn();
const mockListeners = new Map<string, Set<(event: { payload: unknown }) => void>>();

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (topic: string, handler: (event: { payload: unknown }) => void) => {
    let set = mockListeners.get(topic);
    if (!set) {
      set = new Set();
      mockListeners.set(topic, set);
    }
    set.add(handler);
    return () => {
      set?.delete(handler);
    };
  }),
}));

vi.mock("@tauri-apps/api/webview", () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: vi.fn(async () => () => {}),
  }),
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    setTitle: vi.fn(async () => {}),
    close: vi.fn(async () => {}),
    isFullscreen: vi.fn(async () => false),
    setFullscreen: vi.fn(async () => {}),
  }),
}));

function emitMockEvent(topic: string, payload: unknown): void {
  for (const handler of mockListeners.get(topic) ?? []) {
    handler({ payload });
  }
}

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

interface MountedTree {
  container: HTMLDivElement;
  unmount: () => void;
}

const mountedTrees: MountedTree[] = [];

function mount(element: ReactElement): MountedTree {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  act(() => {
    root.render(element);
  });
  const tree: MountedTree = {
    container,
    unmount: () => {
      act(() => {
        root.unmount();
      });
      container.remove();
    },
  };
  mountedTrees.push(tree);
  return tree;
}

afterEach(() => {
  while (mountedTrees.length > 0) {
    mountedTrees.pop()?.unmount();
  }
  mockInvoke.mockReset();
  mockListeners.clear();
  document.documentElement.removeAttribute("data-theme");
  delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

async function flushAsync(): Promise<void> {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

function findButtonByText(container: HTMLElement, text: string): HTMLButtonElement | null {
  const buttons = Array.from(container.querySelectorAll("button"));
  return (
    buttons.find((btn) => (btn.textContent ?? "").replace(/\s+/g, " ").trim().includes(text)) ??
    null
  );
}

async function clickElement(el: HTMLElement): Promise<void> {
  await act(async () => {
    el.click();
  });
}

async function setInputValue(input: HTMLInputElement, value: string): Promise<void> {
  await act(async () => {
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
    setter?.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

function stubViewerGlobals(): void {
  class FakeResizeObserver {
    observe(): void {}
    unobserve(): void {}
    disconnect(): void {}
  }
  class FakeWebSocket {
    static readonly OPEN = 1;
    static readonly CLOSED = 3;
    readyState = FakeWebSocket.OPEN;
    binaryType = "arraybuffer";
    onopen: (() => void) | null = null;
    onmessage: ((ev: MessageEvent) => void) | null = null;
    onerror: (() => void) | null = null;
    onclose: (() => void) | null = null;
    send(): void {}
    close(): void {
      this.readyState = FakeWebSocket.CLOSED;
    }
  }
  vi.stubGlobal("ResizeObserver", FakeResizeObserver);
  vi.stubGlobal("WebSocket", FakeWebSocket);
}

function makeActiveSessionSnapshot(sessionId: string): SessionSnapshot {
  return {
    session_id: sessionId,
    state: "Active",
    host_info: {
      device_id: "h".repeat(64),
      display_name: "Remote Studio",
      os_kind: "MacOS",
    },
    capabilities: {
      supported_shortcuts: [],
      supports_cursor_shape: true,
      supports_unicode_text: true,
      supported_hw_codecs: [],
    },
    displays: [
      {
        id: 1,
        name: "Primary",
        width_px: 1920,
        height_px: 1080,
        logical_width: 1920,
        logical_height: 1080,
        scale_factor: 1,
        x: 0,
        y: 0,
        is_primary: true,
        refresh_hz: 60,
      },
    ],
    pending_identity_prompt: null,
    capture_status: "Active",
    telemetry: {
      rtt_ms: 4,
      fps: 60,
      capture_ms: 2,
      encode_ms: 2,
      decode_ms: 1,
      present_ms: 1,
      pipeline_latency_ms: 10,
      submitted_draw_fps: 60,
      dropped_frames: 0,
      active_pipeline: "Tile",
      applied_fps: 60,
    },
    clipboard_enabled: true,
    quality_mode: "Auto",
    resolution_preset: "Logical1x",
    target_fps: "Fps60",
    cursor: null,
    trusted: true,
    active_pipeline: "Tile",
    applied_fps: 60,
    pipeline_generation: 1,
    active_display_id: 1,
  };
}

const okPermissions: PermissionReport = {
  screen_recording_granted: true,
  accessibility_granted: true,
  wayland_host_blocked: false,
  guidance: null,
};

const baseLocalInfo: LocalInfoDto = {
  device_id: "a".repeat(64),
  short_code: "ABCD-EFGH-JKLM",
  display_name: "Studio Mac",
  os_kind: "MacOS",
  quic_port: 27890,
  discovery_port: 27891,
  accepting_connections: true,
  host_active: true,
  port_fallback: null,
  last_elevation_notice: null,
};

const basePrefs: AppPreferences = {
  display_name: "Studio Mac",
  quic_port: 27890,
  discovery_port: 27891,
  target_fps: "Fps60",
  default_quality: "Auto",
  default_resolution: "Logical1x",
  clipboard_enabled: true,
  map_cmd_to_ctrl: true,
  receive_dir: "/Users/test/Downloads",
  allowed_roots: ["/Users/test/Desktop"],
  theme: "system",
  accepting_connections: true,
  default_scale_mode: "fit",
  hud_pinned: false,
};

const noopAsync = vi.fn(async () => {});

describe("HostDaemon UI — Sidebar & PreferencesView", () => {
  it("sidebar_shows_daemon_stopped_state_with_one_click_start_button", async () => {
    const onStartHostService = vi.fn(async () => {});
    const hostService: HostServiceStatusDto = {
      daemon_connected: false,
      daemon_pid: null,
      autostart_installed: false,
      path_mismatch: false,
      hostd_binary_found: true,
      hostd_binary_path: "/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd",
      registered_binary_path: null,
      service_mechanism: "MacOsLaunchAgent",
      pending_approvals: [],
      active_incoming: null,
      preferences: null,
    };

    const { container } = mount(
      <Sidebar
        activeTab="devices"
        onSelectTab={vi.fn()}
        localInfo={{
          ...baseLocalInfo,
          quic_port: 0,
          host_active: false,
          accepting_connections: false,
        }}
        permissions={okPermissions}
        hostService={hostService}
        activeIncoming={null}
        activeTransferCount={0}
        trustedCount={1}
        discoveredCount={2}
        onToggleAccepting={noopAsync}
        onDisconnectIncoming={noopAsync}
        onStartHostService={onStartHostService}
      />
    );

    expect(container.textContent).toContain("后台监听未运行");
    expect(container.textContent).toContain("监听服务未运行");

    const allowSwitch = container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="允许被控"]'
    );
    expect(allowSwitch).not.toBeNull();
    expect(allowSwitch!.disabled).toBe(true);
    expect(allowSwitch!.title).toContain("请先启动后台监听服务");

    const startBtn = findButtonByText(container, "启动监听服务");
    expect(startBtn).not.toBeNull();
    expect(startBtn!.disabled).toBe(false);

    await clickElement(startBtn!);
    expect(onStartHostService).toHaveBeenCalledTimes(1);
  });

  it("sidebar_shows_resident_running_badge_when_daemon_connected", () => {
    const hostService: HostServiceStatusDto = {
      daemon_connected: true,
      daemon_pid: 9001,
      autostart_installed: true,
      path_mismatch: false,
      hostd_binary_found: true,
      hostd_binary_path: "/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd",
      registered_binary_path: "/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd",
      service_mechanism: "MacOsLaunchAgent",
      pending_approvals: [],
      active_incoming: null,
      preferences: basePrefs,
    };

    const { container } = mount(
      <Sidebar
        activeTab="devices"
        onSelectTab={vi.fn()}
        localInfo={{
          ...baseLocalInfo,
          host_active: true,
          accepting_connections: true,
          quic_port: 27890,
        }}
        permissions={okPermissions}
        hostService={hostService}
        activeIncoming={null}
        activeTransferCount={0}
        trustedCount={0}
        discoveredCount={0}
        onToggleAccepting={noopAsync}
        onDisconnectIncoming={noopAsync}
        onStartHostService={noopAsync}
      />
    );

    expect(container.textContent).toContain("后台常驻 · UDP :27890");
    expect(container.textContent).toContain("mTLS 加密就绪");
    expect(findButtonByText(container, "启动监听服务")).toBeNull();

    const allowSwitch = container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="允许被控"]'
    );
    expect(allowSwitch).not.toBeNull();
    expect(allowSwitch!.disabled).toBe(false);
    expect(allowSwitch!.getAttribute("aria-checked")).toBe("true");
  });

  it("preferences_view_renders_host_daemon_section_and_path_mismatch_notice", async () => {
    const onInstallHostService = vi.fn(async () => {});
    const onUninstallHostService = vi.fn(async () => {});
    const onStartHostService = vi.fn(async () => {});
    const onStopHostService = vi.fn(async () => {});
    const onRestartHostService = vi.fn(async () => {});

    const hostService: HostServiceStatusDto = {
      daemon_connected: true,
      daemon_pid: 4242,
      autostart_installed: true,
      path_mismatch: true,
      hostd_binary_found: true,
      hostd_binary_path: "/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd",
      registered_binary_path: "/Old/screenlink-hostd",
      service_mechanism: "MacOsLaunchAgent",
      pending_approvals: [],
      active_incoming: null,
      preferences: basePrefs,
    };

    const { container } = mount(
      <PreferencesView
        prefs={basePrefs}
        localInfo={baseLocalInfo}
        permissions={okPermissions}
        hostService={hostService}
        onUpdatePreferences={noopAsync}
        onToggleAccepting={noopAsync}
        onInstallHostService={onInstallHostService}
        onUninstallHostService={onUninstallHostService}
        onStartHostService={onStartHostService}
        onStopHostService={onStopHostService}
        onRestartHostService={onRestartHostService}
      />
    );

    const text = container.textContent ?? "";
    expect(text).toContain("常驻监听服务");
    expect(text).toContain("4242");
    expect(text).toContain("macOS LaunchAgent");
    expect(text).toContain("/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd");
    expect(text).toContain("/Old/screenlink-hostd");
    expect(text).toContain(
      "关闭主窗口仅退出控制端界面，后台监听服务将继续在登录会话中常驻运行。"
    );
    expect(text).toContain("修改 QUIC 端口后点击上方「重启服务」即可生效。");

    const autostartSwitch = container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="登录时自动启动监听服务"]'
    );
    expect(autostartSwitch).not.toBeNull();
    expect(autostartSwitch!.getAttribute("aria-checked")).toBe("true");
    expect(autostartSwitch!.disabled).toBe(false);

    const stopBtn = findButtonByText(container, "停止服务");
    expect(stopBtn).not.toBeNull();
    await clickElement(stopBtn!);
    expect(onStopHostService).toHaveBeenCalledTimes(1);

    const restartBtn = findButtonByText(container, "重启服务");
    expect(restartBtn).not.toBeNull();
    await clickElement(restartBtn!);
    expect(onRestartHostService).toHaveBeenCalledTimes(1);

    const reregisterBtn = findButtonByText(container, "重新注册自启路径");
    expect(reregisterBtn).not.toBeNull();
    await clickElement(reregisterBtn!);
    expect(onInstallHostService).toHaveBeenCalledTimes(1);
  });

  it("preferences_view_autostart_toggle_calls_install_or_uninstall", async () => {
    const onInstallHostService = vi.fn(async () => {});
    const onUninstallHostService = vi.fn(async () => {});
    const onStartHostService = vi.fn(async () => {});

    const stoppedStatus: HostServiceStatusDto = {
      daemon_connected: false,
      daemon_pid: null,
      autostart_installed: false,
      path_mismatch: false,
      hostd_binary_found: true,
      hostd_binary_path: "C:\\Program Files\\ScreenLink\\screenlink-hostd.exe",
      registered_binary_path: null,
      service_mechanism: "WindowsRegistryRun",
      pending_approvals: [],
      active_incoming: null,
      preferences: null,
    };

    const first = mount(
      <PreferencesView
        prefs={basePrefs}
        localInfo={{ ...baseLocalInfo, host_active: false, accepting_connections: false }}
        permissions={okPermissions}
        hostService={stoppedStatus}
        onUpdatePreferences={noopAsync}
        onToggleAccepting={noopAsync}
        onInstallHostService={onInstallHostService}
        onUninstallHostService={onUninstallHostService}
        onStartHostService={onStartHostService}
        onStopHostService={noopAsync}
        onRestartHostService={noopAsync}
      />
    );

    const installSwitch = first.container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="登录时自动启动监听服务"]'
    );
    expect(installSwitch).not.toBeNull();
    expect(installSwitch!.getAttribute("aria-checked")).toBe("false");
    await clickElement(installSwitch!);
    expect(onInstallHostService).toHaveBeenCalledTimes(1);
    expect(onUninstallHostService).not.toHaveBeenCalled();

    const startBtn = findButtonByText(first.container, "启动服务");
    expect(startBtn).not.toBeNull();
    await clickElement(startBtn!);
    expect(onStartHostService).toHaveBeenCalledTimes(1);

    first.unmount();

    const installedStatus: HostServiceStatusDto = {
      ...stoppedStatus,
      autostart_installed: true,
    };

    const second = mount(
      <PreferencesView
        prefs={basePrefs}
        localInfo={{ ...baseLocalInfo, host_active: false, accepting_connections: false }}
        permissions={okPermissions}
        hostService={installedStatus}
        onUpdatePreferences={noopAsync}
        onToggleAccepting={noopAsync}
        onInstallHostService={onInstallHostService}
        onUninstallHostService={onUninstallHostService}
        onStartHostService={onStartHostService}
        onStopHostService={noopAsync}
        onRestartHostService={noopAsync}
      />
    );

    const uninstallSwitch = second.container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="登录时自动启动监听服务"]'
    );
    expect(uninstallSwitch).not.toBeNull();
    expect(uninstallSwitch!.getAttribute("aria-checked")).toBe("true");
    await clickElement(uninstallSwitch!);
    expect(onUninstallHostService).toHaveBeenCalledTimes(1);
  });

  it("formatServiceMechanism_maps_all_platform_mechanisms_and_handles_missing_binary", () => {
    expect(formatServiceMechanism("MacOsLaunchAgent")).toBe("macOS LaunchAgent");
    expect(formatServiceMechanism("WindowsRegistryRun")).toBe("Windows 登录自启");
    expect(formatServiceMechanism("LinuxSystemdUser")).toBe("Linux systemd --user");
    expect(formatServiceMechanism("LinuxXdgAutostart")).toBe("Linux XDG 自启");

    const missingBinaryStatus: HostServiceStatusDto = {
      daemon_connected: false,
      daemon_pid: null,
      autostart_installed: false,
      path_mismatch: false,
      hostd_binary_found: false,
      hostd_binary_path: null,
      registered_binary_path: null,
      service_mechanism: "LinuxSystemdUser",
      pending_approvals: [],
      active_incoming: null,
      preferences: null,
    };

    const sidebarTree = mount(
      <Sidebar
        activeTab="devices"
        onSelectTab={vi.fn()}
        localInfo={{ ...baseLocalInfo, host_active: false, quic_port: 0 }}
        permissions={okPermissions}
        hostService={missingBinaryStatus}
        activeIncoming={null}
        activeTransferCount={0}
        trustedCount={0}
        discoveredCount={0}
        onToggleAccepting={noopAsync}
        onDisconnectIncoming={noopAsync}
        onStartHostService={noopAsync}
      />
    );
    expect(sidebarTree.container.textContent).toContain("后台监听未运行");
    expect(findButtonByText(sidebarTree.container, "启动监听服务")).toBeNull();

    const prefsTree = mount(
      <PreferencesView
        prefs={basePrefs}
        localInfo={{ ...baseLocalInfo, host_active: false }}
        permissions={okPermissions}
        hostService={missingBinaryStatus}
        onUpdatePreferences={noopAsync}
        onToggleAccepting={noopAsync}
        onInstallHostService={noopAsync}
        onUninstallHostService={noopAsync}
        onStartHostService={noopAsync}
        onStopHostService={noopAsync}
        onRestartHostService={noopAsync}
      />
    );
    const startBtn = findButtonByText(prefsTree.container, "启动服务");
    expect(startBtn).not.toBeNull();
    expect(startBtn!.disabled).toBe(true);

    const autostartSwitch = prefsTree.container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="登录时自动启动监听服务"]'
    );
    expect(autostartSwitch).not.toBeNull();
    expect(autostartSwitch!.disabled).toBe(true);
  });

  it("app_hydrates_pending_approvals_on_cold_start_and_handles_resolved_and_daemon_state", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);

    const initialHostStatus: HostServiceStatusDto = {
      daemon_connected: true,
      daemon_pid: 7777,
      autostart_installed: true,
      path_mismatch: false,
      hostd_binary_found: true,
      hostd_binary_path: "/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd",
      registered_binary_path: "/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd",
      service_mechanism: "MacOsLaunchAgent",
      pending_approvals: [
        {
          request_id: 42,
          device_id: "b".repeat(64),
          short_code: "WXYZ-1234-5678",
          display_name: "Office Laptop",
          os_kind: "Windows",
          remote_ip: "192.168.1.50",
          expires_in_secs: 55,
          is_trusted_peer: false,
          has_active_session: false,
        },
      ],
      active_incoming: {
        device_id: "c".repeat(64),
        display_name: "Existing Controller",
        os_kind: "Linux",
        remote_ip: "192.168.1.20",
        trusted: true,
      },
      preferences: basePrefs,
    };

    mockInvoke.mockImplementation(async (cmd: string) => {
      switch (cmd) {
        case "get_host_service_status":
          return initialHostStatus;
        case "get_local_info":
          return baseLocalInfo;
        case "get_permissions":
          return okPermissions;
        case "list_discovered_peers":
          return [];
        case "list_trusted_peers":
          return [];
        case "get_preferences":
          return basePrefs;
        default:
          throw new Error(`unexpected command: ${cmd}`);
      }
    });

    const { container } = mount(<App />);
    await flushAsync();

    // Cold-start snapshot hydrates both pending approval modal and active incoming badge
    expect(container.querySelector('[role="dialog"][aria-label="远程控制授权请求"]')).not.toBeNull();
    expect(container.textContent).toContain("Office Laptop");
    expect(container.textContent).toContain("Existing Controller");

    // HostApprovalResolved dismisses the approval dialog immediately
    await act(async () => {
      const resolvedEvent: CoreEvent = { HostApprovalResolved: { request_id: 42 } };
      emitMockEvent(CORE_EVENT_TOPIC, resolvedEvent);
    });
    expect(container.querySelector('[role="dialog"][aria-label="远程控制授权请求"]')).toBeNull();

    // Daemon disconnect via screenlink://host-daemon-state clears active incoming & shows stopped state
    await act(async () => {
      emitMockEvent(HOST_DAEMON_STATE_TOPIC, {
        ...initialHostStatus,
        daemon_connected: false,
        daemon_pid: null,
        pending_approvals: [],
        active_incoming: null,
        preferences: null,
      } satisfies HostServiceStatusDto);
      await Promise.resolve();
    });

    expect(container.textContent).toContain("后台监听未运行");
    expect(container.textContent).not.toContain("Existing Controller");
    expect(findButtonByText(container, "启动监听服务")).not.toBeNull();
  });

  it("preferences_view_missing_binary_shows_warning_with_path_and_allows_stop_and_uninstall", async () => {
    const onInstallHostService = vi.fn(async () => {});
    const onUninstallHostService = vi.fn(async () => {});
    const onStartHostService = vi.fn(async () => {});
    const onStopHostService = vi.fn(async () => {});
    const onRestartHostService = vi.fn(async () => {});

    const missingBinaryRunningInstalled: HostServiceStatusDto = {
      daemon_connected: true,
      daemon_pid: 5150,
      autostart_installed: true,
      path_mismatch: true,
      hostd_binary_found: false,
      hostd_binary_path: "/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd",
      registered_binary_path: "/Old/screenlink-hostd",
      service_mechanism: "MacOsLaunchAgent",
      pending_approvals: [],
      active_incoming: null,
      preferences: basePrefs,
    };

    const runningTree = mount(
      <PreferencesView
        prefs={basePrefs}
        localInfo={baseLocalInfo}
        permissions={okPermissions}
        hostService={missingBinaryRunningInstalled}
        onUpdatePreferences={noopAsync}
        onToggleAccepting={noopAsync}
        onInstallHostService={onInstallHostService}
        onUninstallHostService={onUninstallHostService}
        onStartHostService={onStartHostService}
        onStopHostService={onStopHostService}
        onRestartHostService={onRestartHostService}
      />
    );

    const text = runningTree.container.textContent ?? "";
    expect(text).toContain("/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd");
    expect(text).toContain("未检测到同目录 screenlink-hostd 可执行文件");

    const restartBtn = findButtonByText(runningTree.container, "重启服务");
    expect(restartBtn).not.toBeNull();
    expect(restartBtn!.disabled).toBe(true);

    const reregisterBtn = findButtonByText(runningTree.container, "重新注册自启路径");
    expect(reregisterBtn).not.toBeNull();
    expect(reregisterBtn!.disabled).toBe(true);

    const stopBtn = findButtonByText(runningTree.container, "停止服务");
    expect(stopBtn).not.toBeNull();
    expect(stopBtn!.disabled).toBe(false);
    await clickElement(stopBtn!);
    expect(onStopHostService).toHaveBeenCalledTimes(1);

    const autostartSwitch = runningTree.container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="登录时自动启动监听服务"]'
    );
    expect(autostartSwitch).not.toBeNull();
    expect(autostartSwitch!.getAttribute("aria-checked")).toBe("true");
    expect(autostartSwitch!.disabled).toBe(false);
    await clickElement(autostartSwitch!);
    expect(onUninstallHostService).toHaveBeenCalledTimes(1);
    expect(onInstallHostService).not.toHaveBeenCalled();

    runningTree.unmount();

    const missingBinaryStoppedUninstalled: HostServiceStatusDto = {
      ...missingBinaryRunningInstalled,
      daemon_connected: false,
      daemon_pid: null,
      autostart_installed: false,
      path_mismatch: false,
      registered_binary_path: null,
      preferences: null,
    };

    const stoppedTree = mount(
      <PreferencesView
        prefs={basePrefs}
        localInfo={{ ...baseLocalInfo, host_active: false }}
        permissions={okPermissions}
        hostService={missingBinaryStoppedUninstalled}
        onUpdatePreferences={noopAsync}
        onToggleAccepting={noopAsync}
        onInstallHostService={onInstallHostService}
        onUninstallHostService={onUninstallHostService}
        onStartHostService={onStartHostService}
        onStopHostService={onStopHostService}
        onRestartHostService={onRestartHostService}
      />
    );

    expect(stoppedTree.container.textContent).toContain(
      "未检测到同目录 screenlink-hostd 可执行文件"
    );
    const startBtn = findButtonByText(stoppedTree.container, "启动服务");
    expect(startBtn).not.toBeNull();
    expect(startBtn!.disabled).toBe(true);

    const enableSwitch = stoppedTree.container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="登录时自动启动监听服务"]'
    );
    expect(enableSwitch).not.toBeNull();
    expect(enableSwitch!.disabled).toBe(true);
  });

  it("app_displays_host_service_error_across_tabs_without_duplicates_and_clears_on_external_recovery", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);

    const stoppedStatus: HostServiceStatusDto = {
      daemon_connected: false,
      daemon_pid: null,
      autostart_installed: false,
      path_mismatch: false,
      hostd_binary_found: true,
      hostd_binary_path: "/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd",
      registered_binary_path: null,
      service_mechanism: "MacOsLaunchAgent",
      pending_approvals: [],
      active_incoming: null,
      preferences: null,
    };

    mockInvoke.mockImplementation(async (cmd: string) => {
      switch (cmd) {
        case "get_host_service_status":
          return stoppedStatus;
        case "get_local_info":
          return { ...baseLocalInfo, quic_port: 0, host_active: false, accepting_connections: false };
        case "get_permissions":
          return okPermissions;
        case "list_discovered_peers":
          return [];
        case "list_trusted_peers":
          return [];
        case "get_preferences":
          return basePrefs;
        case "start_host_service":
          throw new Error("spawn EACCES");
        default:
          throw new Error(`unexpected command: ${cmd}`);
      }
    });

    const { container } = mount(<App />);
    await flushAsync();

    // Switch to "已信任设备" tab before triggering Sidebar start action.
    const trustedTabBtn = findButtonByText(container, "已信任设备");
    expect(trustedTabBtn).not.toBeNull();
    await clickElement(trustedTabBtn!);

    const startBtn = findButtonByText(container, "启动监听服务");
    expect(startBtn).not.toBeNull();
    await clickElement(startBtn!);
    await act(async () => {
      await Promise.resolve();
    });

    // Error banner must be visible on "已信任设备" tab.
    const expectedMsg = "启动监听服务失败：Error: spawn EACCES";
    const trustedAlerts = container.querySelectorAll('[role="alert"]');
    expect(trustedAlerts.length).toBe(1);
    expect(trustedAlerts[0].textContent).toContain(expectedMsg);

    // Also visible on "传输记录" tab.
    const transfersTabBtn = findButtonByText(container, "传输记录");
    expect(transfersTabBtn).not.toBeNull();
    await clickElement(transfersTabBtn!);
    expect(container.querySelectorAll('[role="alert"]').length).toBe(1);
    expect(container.textContent).toContain(expectedMsg);

    // On "局域网设备" tab, only a single banner should appear (no duplicate in DeviceListView).
    const devicesTabBtn = findButtonByText(container, "局域网设备");
    expect(devicesTabBtn).not.toBeNull();
    await clickElement(devicesTabBtn!);
    expect((container.textContent ?? "").split(expectedMsg).length - 1).toBe(1);

    // On "偏好设置" tab, PreferencesView shows the error inline without a duplicate <main> alert.
    const prefsTabBtn = findButtonByText(container, "偏好设置");
    expect(prefsTabBtn).not.toBeNull();
    await clickElement(prefsTabBtn!);
    expect(container.querySelectorAll('[role="alert"]').length).toBe(0);
    expect((container.textContent ?? "").split(expectedMsg).length - 1).toBe(1);

    // Switch back to "已信任设备" and dismiss via the banner button.
    await clickElement(findButtonByText(container, "已信任设备")!);
    const dismissBtn = findButtonByText(container, "知道了");
    expect(dismissBtn).not.toBeNull();
    await clickElement(dismissBtn!);
    expect(container.querySelectorAll('[role="alert"]').length).toBe(0);

    // Trigger failure once more, then simulate external recovery (daemon_connected -> true).
    await clickElement(findButtonByText(container, "启动监听服务")!);
    await act(async () => {
      await Promise.resolve();
    });
    expect(container.querySelectorAll('[role="alert"]').length).toBe(1);

    await act(async () => {
      emitMockEvent(HOST_DAEMON_STATE_TOPIC, {
        ...stoppedStatus,
        daemon_connected: true,
        daemon_pid: 8888,
      } satisfies HostServiceStatusDto);
      await Promise.resolve();
      await Promise.resolve();
    });

    // External recovery clears hostServiceError across all tabs (including PreferencesView).
    expect(container.querySelectorAll('[role="alert"]').length).toBe(0);
    expect(container.textContent).not.toContain(expectedMsg);

    await clickElement(findButtonByText(container, "偏好设置")!);
    expect(container.textContent).not.toContain(expectedMsg);
  });

  it("app_syncs_preferences_from_host_daemon_state_for_two_client_edits_without_clobbering", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);

    const initialPrefs: AppPreferences = {
      ...basePrefs,
      quic_port: 27890,
      allowed_roots: ["/a"],
      theme: "light",
      map_cmd_to_ctrl: true,
    };

    const initialStatus: HostServiceStatusDto = {
      daemon_connected: true,
      daemon_pid: 4321,
      autostart_installed: true,
      path_mismatch: false,
      hostd_binary_found: true,
      hostd_binary_path: "/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd",
      registered_binary_path: "/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd",
      service_mechanism: "MacOsLaunchAgent",
      pending_approvals: [],
      active_incoming: null,
      preferences: initialPrefs,
    };

    let serverPrefs: AppPreferences = initialPrefs;
    const savedUpdates: AppPreferences[] = [];
    const sentPatches: PreferencesPatch[] = [];
    mockInvoke.mockImplementation(
      async (cmd: string, args?: { prefs?: AppPreferences; patch?: PreferencesPatch }) => {
        switch (cmd) {
          case "get_host_service_status":
            return initialStatus;
          case "get_local_info":
            return baseLocalInfo;
          case "get_permissions":
            return okPermissions;
          case "list_discovered_peers":
            return [];
          case "list_trusted_peers":
            return [];
          case "get_preferences":
            return serverPrefs;
          case "patch_preferences":
            if (args?.patch) {
              sentPatches.push(args.patch);
              serverPrefs = { ...serverPrefs, ...args.patch };
              savedUpdates.push(serverPrefs);
            }
            return serverPrefs;
          case "update_preferences":
            if (args?.prefs) {
              serverPrefs = args.prefs;
              savedUpdates.push(args.prefs);
            }
            return undefined;
          default:
            throw new Error(`unexpected command: ${cmd}`);
        }
      }
    );

    const { container } = mount(<App />);
    await flushAsync();
    expect(document.documentElement.getAttribute("data-theme")).toBe("light");

    // Client A updates preferences while Client B stays daemon_connected: true.
    const remoteUpdatedPrefs: AppPreferences = {
      ...initialPrefs,
      quic_port: 29000,
      allowed_roots: ["/a", "/b"],
      theme: "dark",
    };
    serverPrefs = remoteUpdatedPrefs;
    await act(async () => {
      emitMockEvent(HOST_DAEMON_STATE_TOPIC, {
        ...initialStatus,
        preferences: remoteUpdatedPrefs,
      } satisfies HostServiceStatusDto);
    });
    await flushAsync();
    expect(document.documentElement.getAttribute("data-theme")).toBe("dark");

    // Navigate to "偏好设置" and toggle unrelated Cmd <-> Ctrl switch.
    const prefsTabBtn = findButtonByText(container, "偏好设置");
    expect(prefsTabBtn).not.toBeNull();
    await clickElement(prefsTabBtn!);
    expect(container.textContent).toContain("/b");

    const cmdCtrlSwitch = container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Cmd ↔ Ctrl 跨系统映射"]'
    );
    expect(cmdCtrlSwitch).not.toBeNull();
    await clickElement(cmdCtrlSwitch!);
    await flushAsync();

    expect(sentPatches).toEqual([{ map_cmd_to_ctrl: false }]);
    expect(savedUpdates).toHaveLength(1);
    expect(savedUpdates[0]).toMatchObject({
      quic_port: 29000,
      allowed_roots: ["/a", "/b"],
      theme: "dark",
      map_cmd_to_ctrl: false,
    });

    // A subsequent remote update while already on "偏好设置" refreshes PreferencesView draft too.
    const secondRemotePrefs: AppPreferences = {
      ...savedUpdates[0],
      quic_port: 30123,
      allowed_roots: ["/a", "/b", "/c"],
    };
    serverPrefs = secondRemotePrefs;
    await act(async () => {
      emitMockEvent(HOST_DAEMON_STATE_TOPIC, {
        ...initialStatus,
        preferences: secondRemotePrefs,
      } satisfies HostServiceStatusDto);
    });
    await flushAsync();
    expect(container.textContent).toContain("/c");

    const cmdCtrlSwitchAfter = container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Cmd ↔ Ctrl 跨系统映射"]'
    );
    expect(cmdCtrlSwitchAfter).not.toBeNull();
    await clickElement(cmdCtrlSwitchAfter!);
    await flushAsync();

    expect(sentPatches).toEqual([{ map_cmd_to_ctrl: false }, { map_cmd_to_ctrl: true }]);
    expect(savedUpdates).toHaveLength(2);
    expect(savedUpdates[1]).toMatchObject({
      quic_port: 30123,
      allowed_roots: ["/a", "/b", "/c"],
      theme: "dark",
      map_cmd_to_ctrl: true,
    });
  });

  it("app_discards_stale_bootstrap_approval_when_daemon_state_or_delta_races_in_flight", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);

    const makeDeferred = <T,>() => {
      let resolve!: (value: T) => void;
      const promise = new Promise<T>((res) => {
        resolve = res;
      });
      return { promise, resolve };
    };

    const baseConnectedStatus: HostServiceStatusDto = {
      daemon_connected: true,
      daemon_pid: 9001,
      autostart_installed: true,
      path_mismatch: false,
      hostd_binary_found: true,
      hostd_binary_path: "/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd",
      registered_binary_path: "/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd",
      service_mechanism: "MacOsLaunchAgent",
      pending_approvals: [],
      active_incoming: null,
      preferences: basePrefs,
    };

    // --- Case 1: HostApprovalResolved + newer HostDaemonState arrive while bootstrap is in flight ---
    const deferredStatus1 = makeDeferred<HostServiceStatusDto>();
    const deferredPrefs1 = makeDeferred<AppPreferences>();
    let listenersReadyAtStatusCall = false;

    mockInvoke.mockImplementation(async (cmd: string) => {
      switch (cmd) {
        case "get_host_service_status":
          listenersReadyAtStatusCall =
            (mockListeners.get(CORE_EVENT_TOPIC)?.size ?? 0) > 0 &&
            (mockListeners.get(HOST_DAEMON_STATE_TOPIC)?.size ?? 0) > 0;
          return deferredStatus1.promise;
        case "get_local_info":
          return baseLocalInfo;
        case "get_permissions":
          return okPermissions;
        case "list_discovered_peers":
          return [];
        case "list_trusted_peers":
          return [];
        case "get_preferences":
          return deferredPrefs1.promise;
        default:
          throw new Error(`unexpected command: ${cmd}`);
      }
    });

    const firstTree = mount(<App />);
    await flushAsync();
    expect(listenersReadyAtStatusCall).toBe(true);

    const newerPrefs: AppPreferences = {
      ...basePrefs,
      quic_port: 29555,
      theme: "dark",
    };

    await act(async () => {
      emitMockEvent(CORE_EVENT_TOPIC, {
        HostApprovalResolved: { request_id: 77 },
      } satisfies CoreEvent);
      emitMockEvent(HOST_DAEMON_STATE_TOPIC, {
        ...baseConnectedStatus,
        pending_approvals: [],
        preferences: newerPrefs,
      } satisfies HostServiceStatusDto);
    });
    await flushAsync();

    // Resolve stale bootstrap responses AFTER the live events already arrived.
    await act(async () => {
      deferredStatus1.resolve({
        ...baseConnectedStatus,
        pending_approvals: [
          {
            request_id: 77,
            device_id: "d".repeat(64),
            short_code: "STALE-0077",
            display_name: "Stale Controller 77",
            os_kind: "Windows",
            remote_ip: "192.168.1.77",
            expires_in_secs: 50,
            is_trusted_peer: false,
            has_active_session: false,
          },
        ],
      });
      deferredPrefs1.resolve({ ...basePrefs, quic_port: 27890, theme: "light" });
    });
    await flushAsync();

    // Stale ApprovalSheet must NOT reopen, and late bootstrap getPreferences must NOT clobber newer prefs.
    expect(
      firstTree.container.querySelector('[role="dialog"][aria-label="远程控制授权请求"]')
    ).toBeNull();
    expect(firstTree.container.textContent).not.toContain("Stale Controller 77");
    expect(document.documentElement.getAttribute("data-theme")).toBe("dark");
    firstTree.unmount();

    // --- Case 2: Delta-only race (HostApprovalResolved WITHOUT HostDaemonState) while bootstrap is in flight ---
    mockInvoke.mockReset();
    mockListeners.clear();
    const deferredStatus2 = makeDeferred<HostServiceStatusDto>();

    mockInvoke.mockImplementation(async (cmd: string) => {
      switch (cmd) {
        case "get_host_service_status":
          return deferredStatus2.promise;
        case "get_local_info":
          return baseLocalInfo;
        case "get_permissions":
          return okPermissions;
        case "list_discovered_peers":
          return [];
        case "list_trusted_peers":
          return [];
        case "get_preferences":
          return basePrefs;
        default:
          throw new Error(`unexpected command: ${cmd}`);
      }
    });

    const secondTree = mount(<App />);
    await flushAsync();
    expect(mockListeners.get(CORE_EVENT_TOPIC)?.size).toBe(1);
    expect(mockListeners.get(HOST_DAEMON_STATE_TOPIC)?.size).toBe(1);

    await act(async () => {
      emitMockEvent(CORE_EVENT_TOPIC, {
        HostApprovalResolved: { request_id: 88 },
      } satisfies CoreEvent);
    });

    await act(async () => {
      deferredStatus2.resolve({
        ...baseConnectedStatus,
        pending_approvals: [
          {
            request_id: 88,
            device_id: "e".repeat(64),
            short_code: "STALE-0088",
            display_name: "Stale Controller 88",
            os_kind: "Linux",
            remote_ip: "192.168.1.88",
            expires_in_secs: 45,
            is_trusted_peer: false,
            has_active_session: false,
          },
        ],
      });
    });
    await flushAsync();

    expect(
      secondTree.container.querySelector('[role="dialog"][aria-label="远程控制授权请求"]')
    ).toBeNull();
    expect(secondTree.container.textContent).not.toContain("Stale Controller 88");
  });

  it("preferences_view_deferred_directory_pickers_preserve_concurrent_remote_root_removal", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);

    const initialPrefs: AppPreferences = {
      ...basePrefs,
      allowed_roots: ["/shared/keep", "/shared/removed-by-peer"],
      receive_dir: "/shared/keep/rx",
      quic_port: 27890,
    };
    const peerRemovedPrefs: AppPreferences = {
      ...initialPrefs,
      allowed_roots: ["/shared/keep"],
      quic_port: 29444,
    };
    const connectedStatus: HostServiceStatusDto = {
      daemon_connected: true,
      daemon_pid: 6161,
      autostart_installed: true,
      path_mismatch: false,
      hostd_binary_found: true,
      hostd_binary_path: "/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd",
      registered_binary_path: "/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd",
      service_mechanism: "MacOsLaunchAgent",
      pending_approvals: [],
      active_incoming: null,
      preferences: initialPrefs,
    };

    const makeDeferredLocal = <T,>() => {
      let resolve!: (value: T) => void;
      const promise = new Promise<T>((res) => {
        resolve = res;
      });
      return { promise, resolve };
    };
    const deferredReceivePick = makeDeferredLocal<string | null>();
    const deferredAddRootPick = makeDeferredLocal<string | null>();
    let serverPrefs: AppPreferences = initialPrefs;
    const savedPrefsPayloads: AppPreferences[] = [];
    const sentPatches: PreferencesPatch[] = [];

    mockInvoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      switch (cmd) {
        case "get_host_service_status":
          return connectedStatus;
        case "get_local_info":
          return baseLocalInfo;
        case "get_permissions":
          return okPermissions;
        case "list_discovered_peers":
          return [];
        case "list_trusted_peers":
          return [];
        case "get_preferences":
          return serverPrefs;
        case "pick_directory":
          if (args?.title === "选择默认文件接收目录") {
            return deferredReceivePick.promise;
          }
          return deferredAddRootPick.promise;
        case "patch_preferences": {
          const patch = args?.patch as PreferencesPatch;
          sentPatches.push(patch);
          serverPrefs = { ...serverPrefs, ...patch };
          savedPrefsPayloads.push(serverPrefs);
          return serverPrefs;
        }
        case "update_preferences":
          serverPrefs = args?.prefs as AppPreferences;
          savedPrefsPayloads.push(serverPrefs);
          return undefined;
        default:
          throw new Error(`unexpected command: ${cmd}`);
      }
    });

    const { container } = mount(<App />);
    await flushAsync();

    // Open Preferences tab
    const prefsNavBtn = Array.from(container.querySelectorAll("button")).find((btn) =>
      btn.textContent?.includes("偏好设置")
    );
    expect(prefsNavBtn).toBeDefined();
    await act(async () => {
      prefsNavBtn?.click();
    });
    await flushAsync();

    // Start the receive-dir picker (stays pending while another client removes a sharing root)
    const changeReceiveBtn = Array.from(container.querySelectorAll("button")).find((btn) =>
      btn.textContent?.includes("更改目录")
    );
    expect(changeReceiveBtn).toBeDefined();
    await act(async () => {
      changeReceiveBtn?.click();
    });

    // Another client removes "/shared/removed-by-peer" and changes quic_port while picker is open
    serverPrefs = peerRemovedPrefs;
    await act(async () => {
      emitMockEvent(HOST_DAEMON_STATE_TOPIC, {
        ...connectedStatus,
        preferences: peerRemovedPrefs,
      } satisfies HostServiceStatusDto);
    });
    await flushAsync();

    // Now resolve receive-dir picker — outgoing patch MUST only carry receive_dir and keep "/shared/removed-by-peer" removed!
    await act(async () => {
      deferredReceivePick.resolve("/shared/new-rx");
    });
    await flushAsync();

    expect(sentPatches).toEqual([{ receive_dir: "/shared/new-rx" }]);
    expect(savedPrefsPayloads).toHaveLength(1);
    expect(savedPrefsPayloads[0].receive_dir).toBe("/shared/new-rx");
    expect(savedPrefsPayloads[0].allowed_roots).toEqual(["/shared/keep"]);
    expect(savedPrefsPayloads[0].quic_port).toBe(29444);

    // Also verify deferred "添加目录" picker merges onto the latest snapshot after another remote removal
    const addRootBtn = Array.from(container.querySelectorAll("button")).find((btn) =>
      btn.textContent?.includes("添加目录")
    );
    expect(addRootBtn).toBeDefined();
    await act(async () => {
      addRootBtn?.click();
    });

    const afterSecondPeerEdit: AppPreferences = {
      ...savedPrefsPayloads[0],
      allowed_roots: ["/shared/only-latest"],
    };
    serverPrefs = afterSecondPeerEdit;
    await act(async () => {
      emitMockEvent(HOST_DAEMON_STATE_TOPIC, {
        ...connectedStatus,
        preferences: afterSecondPeerEdit,
      } satisfies HostServiceStatusDto);
    });
    await flushAsync();

    await act(async () => {
      deferredAddRootPick.resolve("/shared/added");
    });
    await flushAsync();

    expect(sentPatches).toEqual([
      { receive_dir: "/shared/new-rx" },
      { allowed_roots: ["/shared/only-latest", "/shared/added"] },
    ]);
    expect(savedPrefsPayloads).toHaveLength(2);
    expect(savedPrefsPayloads[1].allowed_roots).toEqual(["/shared/only-latest", "/shared/added"]);
    expect(savedPrefsPayloads[1].receive_dir).toBe("/shared/new-rx");
    expect(savedPrefsPayloads[1].quic_port).toBe(29444);
  });

  it("preferences_view_blocks_overlapping_sharing_root_removals_while_save_is_pending", async () => {
    const initialPrefs: AppPreferences = {
      ...basePrefs,
      allowed_roots: ["/root/one", "/root/two", "/root/three"],
    };
    const submitted: AppPreferences[] = [];
    let resolveFirstSave!: () => void;
    const firstSavePromise = new Promise<void>((res) => {
      resolveFirstSave = res;
    });

    const onUpdatePreferences = vi.fn(async (next: AppPreferences) => {
      submitted.push(next);
      if (submitted.length === 1) {
        await firstSavePromise;
      }
    });

    const { container } = mount(
      <PreferencesView
        prefs={initialPrefs}
        localInfo={baseLocalInfo}
        permissions={okPermissions}
        hostService={{
          daemon_connected: true,
          daemon_pid: 5151,
          autostart_installed: false,
          path_mismatch: false,
          hostd_binary_found: true,
          hostd_binary_path: "/usr/local/bin/screenlink-hostd",
          registered_binary_path: null,
          service_mechanism: "LinuxSystemdUser",
          pending_approvals: [],
          active_incoming: null,
          preferences: initialPrefs,
        }}
        onUpdatePreferences={onUpdatePreferences}
        onToggleAccepting={vi.fn(async () => {})}
        onInstallHostService={vi.fn(async () => {})}
        onUninstallHostService={vi.fn(async () => {})}
        onStartHostService={vi.fn(async () => {})}
        onStopHostService={vi.fn(async () => {})}
        onRestartHostService={vi.fn(async () => {})}
      />
    );

    const removeButtons = () =>
      Array.from(container.querySelectorAll<HTMLButtonElement>('button[title="移除此共享目录"]'));
    expect(removeButtons()).toHaveLength(3);

    // Click remove on "/root/one" — save stays pending
    await act(async () => {
      removeButtons()[0].click();
    });
    expect(submitted).toHaveLength(1);
    expect(submitted[0].allowed_roots).toEqual(["/root/two", "/root/three"]);

    // While first save is pending, remaining remove buttons are disabled and cannot restore "/root/one"
    const remainingRemoveButtons = removeButtons();
    expect(remainingRemoveButtons).toHaveLength(2);
    for (const btn of remainingRemoveButtons) {
      expect(btn.disabled).toBe(true);
    }
    await act(async () => {
      remainingRemoveButtons[0].click();
    });
    expect(submitted).toHaveLength(1);

    // Complete first save, then remove "/root/two" — must build on the resulting allowlist without restoring "/root/one"
    await act(async () => {
      resolveFirstSave();
    });
    await flushAsync();

    await act(async () => {
      removeButtons()[0].click();
    });
    await flushAsync();

    expect(submitted).toHaveLength(2);
    expect(submitted[1].allowed_roots).toEqual(["/root/three"]);
  });

  it("app_syncs_preferences_view_when_remote_hud_emits_preferences_changed", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};

    mockInvoke.mockImplementation(async (cmd: string) => {
      switch (cmd) {
        case "get_local_info":
          return baseLocalInfo;
        case "get_permissions":
          return okPermissions;
        case "get_host_service_status":
          return {
            daemon_connected: false,
            daemon_pid: null,
            autostart_installed: false,
            path_mismatch: false,
            hostd_binary_found: true,
            hostd_binary_path: "/usr/local/bin/screenlink-hostd",
            registered_binary_path: null,
            service_mechanism: "WindowsRegistryRun",
            pending_approvals: [],
            active_incoming: null,
            preferences: null,
          } satisfies HostServiceStatusDto;
        case "list_discovered_peers":
          return [];
        case "list_trusted_peers":
          return [];
        case "get_preferences":
          return basePrefs;
        default:
          return undefined;
      }
    });

    const { container } = mount(<App />);
    await flushAsync();

    // Open Preferences tab
    const prefsTab = findButtonByText(container, "偏好设置");
    expect(prefsTab).not.toBeNull();
    await clickElement(prefsTab!);
    await flushAsync();

    // Simulate RemoteSessionWindow persisting HUD changes while daemon is offline
    const hudUpdatedPrefs: AppPreferences = {
      ...basePrefs,
      target_fps: "Fps120",
      default_quality: "Smooth",
      default_resolution: "Native",
      default_scale_mode: "actual",
      hud_pinned: true,
      theme: "dark",
    };
    await act(async () => {
      emitMockEvent(PREFERENCES_CHANGED_TOPIC, hudUpdatedPrefs);
    });
    await flushAsync();

    const fps120Btn = findButtonByText(container, "120");
    const smoothBtn = findButtonByText(container, "流畅 (低延迟)");
    const nativeBtn = findButtonByText(container, "原生");
    expect(fps120Btn?.getAttribute("data-active")).toBe("true");
    expect(smoothBtn?.getAttribute("data-active")).toBe("true");
    expect(nativeBtn?.getAttribute("data-active")).toBe("true");
    expect(document.documentElement.getAttribute("data-theme")).toBe("dark");
  });

  it("f001_preferences_view_patches_only_identity_and_ports_and_preserves_dirty_inputs", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);

    let serverPrefs: AppPreferences = {
      ...basePrefs,
      display_name: "Studio Mac",
      quic_port: 27890,
      discovery_port: 27891,
      target_fps: "Fps60",
      hud_pinned: false,
    };
    const sentPatches: PreferencesPatch[] = [];

    mockInvoke.mockImplementation(async (cmd: string, args?: { patch?: PreferencesPatch }) => {
      switch (cmd) {
        case "get_local_info":
          return baseLocalInfo;
        case "get_permissions":
          return okPermissions;
        case "get_host_service_status":
          return {
            daemon_connected: false,
            daemon_pid: null,
            autostart_installed: false,
            path_mismatch: false,
            hostd_binary_found: true,
            hostd_binary_path: "/usr/local/bin/screenlink-hostd",
            registered_binary_path: null,
            service_mechanism: "WindowsRegistryRun",
            pending_approvals: [],
            active_incoming: null,
            preferences: null,
          } satisfies HostServiceStatusDto;
        case "list_discovered_peers":
          return [];
        case "list_trusted_peers":
          return [];
        case "get_preferences":
          return serverPrefs;
        case "patch_preferences": {
          const patch = args?.patch ?? {};
          sentPatches.push(patch);
          serverPrefs = { ...serverPrefs, ...patch };
          return serverPrefs;
        }
        default:
          throw new Error(`unexpected command: ${cmd}`);
      }
    });

    const { container } = mount(<App />);
    await flushAsync();

    const prefsTab = findButtonByText(container, "偏好设置");
    expect(prefsTab).not.toBeNull();
    await clickElement(prefsTab!);
    await flushAsync();

    const inputs = Array.from(container.querySelectorAll<HTMLInputElement>("input"));
    const displayNameInput = inputs[0];
    const quicPortInput = inputs[1];
    expect(displayNameInput).toBeDefined();
    expect(quicPortInput).toBeDefined();
    expect(displayNameInput.value).toBe("Studio Mac");
    expect(quicPortInput.value).toBe("27890");

    // User starts editing display_name and quic_port (unsaved dirty inputs).
    await setInputValue(displayNameInput, "Unsaved Studio");
    await setInputValue(quicPortInput, "29111");
    expect(displayNameInput.value).toBe("Unsaved Studio");
    expect(quicPortInput.value).toBe("29111");

    // Meanwhile a remote HUD updates target_fps and hud_pinned via PREFERENCES_CHANGED_TOPIC.
    serverPrefs = {
      ...serverPrefs,
      target_fps: "Fps120",
      hud_pinned: true,
    };
    await act(async () => {
      emitMockEvent(PREFERENCES_CHANGED_TOPIC, serverPrefs);
    });
    await flushAsync();

    // Unrelated preference change syncs immediately while dirty name & port inputs are preserved!
    expect(findButtonByText(container, "120")?.getAttribute("data-active")).toBe("true");
    expect(displayNameInput.value).toBe("Unsaved Studio");
    expect(quicPortInput.value).toBe("29111");

    // Clicking "应用更改" must send ONLY { display_name, quic_port, discovery_port } via patch_preferences.
    const applyBtn = findButtonByText(container, "应用更改");
    expect(applyBtn).not.toBeNull();
    await clickElement(applyBtn!);
    await flushAsync();

    expect(sentPatches).toHaveLength(1);
    expect(sentPatches[0]).toEqual({
      display_name: "Unsaved Studio",
      quic_port: 29111,
      discovery_port: 27891,
    });
    expect(Object.keys(sentPatches[0]).sort()).toEqual([
      "discovery_port",
      "display_name",
      "quic_port",
    ]);
    expect(serverPrefs.hud_pinned).toBe(true);
    expect(serverPrefs.target_fps).toBe("Fps120");

    // After successful save, dirty flags are cleared so subsequent external updates flow into inputs.
    serverPrefs = {
      ...serverPrefs,
      display_name: "External Sync Name",
      quic_port: 29222,
    };
    await act(async () => {
      emitMockEvent(PREFERENCES_CHANGED_TOPIC, serverPrefs);
    });
    await flushAsync();

    expect(displayNameInput.value).toBe("External Sync Name");
    expect(quicPortInput.value).toBe("29222");
  });

  it("f003_remote_session_window_guards_stale_startup_prefs_and_syncs_open_viewers", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);
    stubViewerGlobals();

    let resolveDeferredStartupPrefs!: (value: AppPreferences) => void;
    const deferredStartupPrefs = new Promise<AppPreferences>((resolve) => {
      resolveDeferredStartupPrefs = resolve;
    });
    let getPrefsCalls = 0;

    mockInvoke.mockImplementation(async (cmd: string, args?: { sessionId?: string }) => {
      switch (cmd) {
        case "get_session_bridge_info":
          return {
            session_id: args?.sessionId ?? "s-1",
            ws_url: "ws://127.0.0.1:45123",
            ws_token: "test-token",
            max_inflight: 4,
          };
        case "get_session_snapshot":
          return makeActiveSessionSnapshot(args?.sessionId ?? "s-1");
        case "get_local_info":
          return baseLocalInfo;
        case "get_preferences":
          getPrefsCalls += 1;
          if (getPrefsCalls === 1) {
            return deferredStartupPrefs;
          }
          return {
            ...basePrefs,
            default_scale_mode: "fit",
            hud_pinned: false,
          } satisfies AppPreferences;
        default:
          return undefined;
      }
    });

    // Mount Viewer 1 whose startup get_preferences stays pending.
    const viewer1 = mount(<RemoteSessionWindow sessionId="s-viewer-1" />);
    await flushAsync();
    expect(mockListeners.get(PREFERENCES_CHANGED_TOPIC)?.size).toBe(1);

    // Emit live PREFERENCES_CHANGED_TOPIC while Viewer 1's startup fetch is still in flight.
    await act(async () => {
      emitMockEvent(PREFERENCES_CHANGED_TOPIC, {
        ...basePrefs,
        default_scale_mode: "actual",
        hud_pinned: true,
      } satisfies AppPreferences);
    });
    await flushAsync();

    // Now resolve the older startup get_preferences returning stale fit / hud_pinned: false.
    await act(async () => {
      resolveDeferredStartupPrefs({
        ...basePrefs,
        default_scale_mode: "fit",
        hud_pinned: false,
      });
    });
    await flushAsync();

    // Viewer 1 MUST keep 1:1 (actual) and pinned HUD, ignoring the stale startup response.
    expect(findButtonByText(viewer1.container, "1:1")).not.toBeNull();
    expect(findButtonByText(viewer1.container, "适应")).toBeNull();
    expect(viewer1.container.querySelector('button[title="取消固定工具栏"]')).not.toBeNull();

    // Mount a second open viewer starting with fit / unpinned, then verify live sync on PREFERENCES_CHANGED_TOPIC.
    const viewer2 = mount(<RemoteSessionWindow sessionId="s-viewer-2" />);
    await flushAsync();
    expect(findButtonByText(viewer2.container, "适应")).not.toBeNull();
    expect(viewer2.container.querySelector('button[title="固定顶部工具栏"]')).not.toBeNull();

    await act(async () => {
      emitMockEvent(PREFERENCES_CHANGED_TOPIC, {
        ...basePrefs,
        default_scale_mode: "ACTUAL",
        hud_pinned: true,
      } satisfies AppPreferences);
    });
    await flushAsync();

    expect(findButtonByText(viewer2.container, "1:1")).not.toBeNull();
    expect(viewer2.container.querySelector('button[title="取消固定工具栏"]')).not.toBeNull();
    expect(findButtonByText(viewer1.container, "1:1")).not.toBeNull();
    expect(viewer1.container.querySelector('button[title="取消固定工具栏"]')).not.toBeNull();
  });

  it("f006_remote_session_window_surfaces_persistence_warnings_and_guards_viewer_pref_rollback", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);
    stubViewerGlobals();

    const pendingPatchRejects: Array<(reason: unknown) => void> = [];

    mockInvoke.mockImplementation(async (cmd: string, args?: { sessionId?: string }) => {
      switch (cmd) {
        case "get_session_bridge_info":
          return {
            session_id: args?.sessionId ?? "s-f006",
            ws_url: "ws://127.0.0.1:45123",
            ws_token: "test-token",
            max_inflight: 4,
          };
        case "get_session_snapshot":
          return makeActiveSessionSnapshot(args?.sessionId ?? "s-f006");
        case "get_local_info":
          return baseLocalInfo;
        case "get_preferences":
          return {
            ...basePrefs,
            default_scale_mode: "fit",
            hud_pinned: false,
          } satisfies AppPreferences;
        case "set_quality_mode":
          return "disk read-only";
        case "set_clipboard_enabled":
          return "hostd restarting";
        case "patch_viewer_preferences":
          return new Promise<AppPreferences>((_resolve, reject) => {
            pendingPatchRejects.push(reject);
          });
        default:
          return undefined;
      }
    });

    const { container } = mount(<RemoteSessionWindow sessionId="s-f006" />);
    await flushAsync();

    // 1. set_quality_mode returning a warning string surfaces a persistence warning toast.
    const qualityTrigger = container.querySelector<HTMLButtonElement>(
      'button[title="画质、分辨率与帧率"]'
    );
    expect(qualityTrigger).not.toBeNull();
    await clickElement(qualityTrigger!);
    const smoothBtn = findButtonByText(container, "流畅 (低延迟)");
    expect(smoothBtn).not.toBeNull();
    await clickElement(smoothBtn!);
    await flushAsync();
    expect(container.textContent).toContain("已应用于当前会话，但保存默认设置失败：disk read-only");

    // 2. set_clipboard_enabled returning a warning string shows persistence warning instead of pure success.
    const clipboardBtn = container.querySelector<HTMLButtonElement>(
      'button[title="双向剪贴板同步：已开启"]'
    );
    expect(clipboardBtn).not.toBeNull();
    await clickElement(clipboardBtn!);
    await flushAsync();
    expect(container.textContent).toContain(
      "已应用于当前会话，但保存默认设置失败：hostd restarting"
    );
    expect(container.textContent).not.toContain("双向剪贴板同步已暂停");

    // 3. patch_viewer_preferences failure rolls back scaleMode and displays an error toast.
    const fitBtn = findButtonByText(container, "适应");
    expect(fitBtn).not.toBeNull();
    await clickElement(fitBtn!);
    expect(findButtonByText(container, "1:1")).not.toBeNull();
    expect(pendingPatchRejects).toHaveLength(1);

    await act(async () => {
      pendingPatchRejects[0](new Error("ipc offline"));
    });
    await flushAsync();

    expect(container.textContent).toContain("保存视图偏好失败：Error: ipc offline");
    expect(findButtonByText(container, "适应")).not.toBeNull();
    expect(findButtonByText(container, "1:1")).toBeNull();

    // 4. If a newer PREFERENCES_CHANGED_TOPIC arrives before patch_viewer_preferences rejects,
    //    error toast is shown WITHOUT rolling back over the newer event!
    const fitBtn2 = findButtonByText(container, "适应");
    expect(fitBtn2).not.toBeNull();
    await clickElement(fitBtn2!);
    expect(pendingPatchRejects).toHaveLength(2);

    await act(async () => {
      emitMockEvent(PREFERENCES_CHANGED_TOPIC, {
        ...basePrefs,
        default_scale_mode: "actual",
        hud_pinned: true,
      } satisfies AppPreferences);
    });
    await flushAsync();

    await act(async () => {
      pendingPatchRejects[1](new Error("stale failure"));
    });
    await flushAsync();

    expect(container.textContent).toContain("保存视图偏好失败：Error: stale failure");
    expect(findButtonByText(container, "1:1")).not.toBeNull();
    expect(findButtonByText(container, "适应")).toBeNull();
    expect(container.querySelector('button[title="取消固定工具栏"]')).not.toBeNull();
  });

  it("f006_remote_session_window_rolls_back_consecutive_failed_toggles_to_confirmed_state", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);
    stubViewerGlobals();

    const pendingPatches: Array<{
      resolve: (value: AppPreferences) => void;
      reject: (reason: unknown) => void;
    }> = [];

    mockInvoke.mockImplementation(async (cmd: string, args?: { sessionId?: string }) => {
      switch (cmd) {
        case "get_session_bridge_info":
          return {
            session_id: args?.sessionId ?? "s-f006-r3",
            ws_url: "ws://127.0.0.1:45123",
            ws_token: "test-token",
            max_inflight: 4,
          };
        case "get_session_snapshot":
          return makeActiveSessionSnapshot(args?.sessionId ?? "s-f006-r3");
        case "get_local_info":
          return baseLocalInfo;
        case "get_preferences":
          return {
            ...basePrefs,
            default_scale_mode: "fit",
            hud_pinned: false,
          } satisfies AppPreferences;
        case "patch_viewer_preferences":
          return new Promise<AppPreferences>((resolve, reject) => {
            pendingPatches.push({ resolve, reject });
          });
        default:
          return undefined;
      }
    });

    const { container } = mount(<RemoteSessionWindow sessionId="s-f006-r3" />);
    await flushAsync();

    // 1. Scale mode: fit -> actual (pending), then actual -> fit (pending), BOTH reject -> settles to confirmed "fit".
    const fitBtn = findButtonByText(container, "适应");
    expect(fitBtn).not.toBeNull();
    await clickElement(fitBtn!);
    const actualBtn = findButtonByText(container, "1:1");
    expect(actualBtn).not.toBeNull();
    await clickElement(actualBtn!);
    expect(findButtonByText(container, "适应")).not.toBeNull();
    expect(pendingPatches).toHaveLength(2);

    await act(async () => {
      pendingPatches[0].reject(new Error("first scale patch failed"));
      pendingPatches[1].reject(new Error("second scale patch failed"));
    });
    await flushAsync();

    expect(findButtonByText(container, "适应")).not.toBeNull();
    expect(findButtonByText(container, "1:1")).toBeNull();

    // 2. Pin toggle: false -> true (pending), then true -> false (pending), BOTH reject -> settles to confirmed unpinned (false).
    const pinBtn = container.querySelector<HTMLButtonElement>('button[title="固定顶部工具栏"]');
    expect(pinBtn).not.toBeNull();
    await clickElement(pinBtn!);
    const unpinBtn = container.querySelector<HTMLButtonElement>('button[title="取消固定工具栏"]');
    expect(unpinBtn).not.toBeNull();
    await clickElement(unpinBtn!);
    expect(container.querySelector('button[title="固定顶部工具栏"]')).not.toBeNull();
    expect(pendingPatches).toHaveLength(4);

    await act(async () => {
      pendingPatches[2].reject(new Error("first pin patch failed"));
      pendingPatches[3].reject(new Error("second pin patch failed"));
    });
    await flushAsync();

    expect(container.querySelector('button[title="固定顶部工具栏"]')).not.toBeNull();
    expect(container.querySelector('button[title="取消固定工具栏"]')).toBeNull();

    // 3. Partial commit: fit -> actual (succeeds), actual -> fit (rejects) -> settles to committed "actual" (1:1).
    await clickElement(findButtonByText(container, "适应")!);
    await clickElement(findButtonByText(container, "1:1")!);
    expect(pendingPatches).toHaveLength(6);

    await act(async () => {
      pendingPatches[4].resolve({
        ...basePrefs,
        default_scale_mode: "actual",
        hud_pinned: false,
      });
    });
    await flushAsync();

    await act(async () => {
      pendingPatches[5].reject(new Error("second scale patch failed after first commit"));
    });
    await flushAsync();

    expect(findButtonByText(container, "1:1")).not.toBeNull();
    expect(findButtonByText(container, "适应")).toBeNull();
  });

  it("f008_preferences_view_reconciles_newer_prefs_arriving_during_patch_refresh", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);

    const initialPrefs: AppPreferences = {
      ...basePrefs,
      display_name: "Initial-Host",
      target_fps: "Fps60",
    };

    let deferNextLocalInfo = false;
    let refreshLocalInfoCalled = false;
    let resolveDeferredLocalInfo!: (value: LocalInfoDto) => void;
    const deferredLocalInfo = new Promise<LocalInfoDto>((resolve) => {
      resolveDeferredLocalInfo = resolve;
    });

    mockInvoke.mockImplementation(async (cmd: string, args?: { patch?: PreferencesPatch }) => {
      switch (cmd) {
        case "get_local_info":
          if (deferNextLocalInfo) {
            deferNextLocalInfo = false;
            refreshLocalInfoCalled = true;
            return deferredLocalInfo;
          }
          return { ...baseLocalInfo, display_name: "Initial-Host" };
        case "get_permissions":
          return okPermissions;
        case "get_host_service_status":
          return {
            daemon_connected: false,
            daemon_pid: null,
            autostart_installed: false,
            path_mismatch: false,
            hostd_binary_found: true,
            hostd_binary_path: "/usr/local/bin/screenlink-hostd",
            registered_binary_path: null,
            service_mechanism: "WindowsRegistryRun",
            pending_approvals: [],
            active_incoming: null,
            preferences: null,
          } satisfies HostServiceStatusDto;
        case "list_discovered_peers":
          return [];
        case "list_trusted_peers":
          return [];
        case "get_preferences":
          return initialPrefs;
        case "patch_preferences":
          return {
            ...initialPrefs,
            ...(args?.patch ?? {}),
            target_fps: "Fps60",
          } satisfies AppPreferences;
        default:
          throw new Error(`unexpected command: ${cmd}`);
      }
    });

    const { container } = mount(<App />);
    await flushAsync();

    const prefsTab = findButtonByText(container, "偏好设置");
    expect(prefsTab).not.toBeNull();
    await clickElement(prefsTab!);
    await flushAsync();

    const displayNameInput = container.querySelector<HTMLInputElement>("input");
    expect(displayNameInput).not.toBeNull();
    expect(displayNameInput!.value).toBe("Initial-Host");
    expect(findButtonByText(container, "60")?.getAttribute("data-active")).toBe("true");

    // Edit display_name and apply while refreshLocalAndPerms -> get_local_info stays pending.
    await setInputValue(displayNameInput!, "Renamed-Host");
    deferNextLocalInfo = true;

    const applyBtn = findButtonByText(container, "应用更改");
    expect(applyBtn).not.toBeNull();
    await clickElement(applyBtn!);
    await flushAsync();

    expect(refreshLocalInfoCalled).toBe(true);

    // A newer PREFERENCES_CHANGED_TOPIC arrives (e.g. HUD switched target_fps to Fps120) before refresh resolves.
    await act(async () => {
      emitMockEvent(PREFERENCES_CHANGED_TOPIC, {
        ...initialPrefs,
        display_name: "Renamed-Host",
        target_fps: "Fps120",
      } satisfies AppPreferences);
    });
    await flushAsync();

    expect(findButtonByText(container, "120")?.getAttribute("data-active")).toBe("true");

    // While the First-Host save is still awaiting local-info refresh, the user begins typing a
    // newer display_name ("Second-Host") and a newer QUIC port ("28900").
    const inputs = container.querySelectorAll<HTMLInputElement>("input");
    const portInput = inputs[1];
    expect(portInput).toBeDefined();
    await setInputValue(displayNameInput!, "Second-Host");
    await setInputValue(portInput!, "28900");
    await flushAsync();

    // Now resolve the delayed get_local_info so persistPatch finishes with the older saved snapshot (Fps60, Renamed-Host).
    await act(async () => {
      resolveDeferredLocalInfo({ ...baseLocalInfo, display_name: "Renamed-Host" });
    });
    await flushAsync();

    // Preferences form MUST keep target_fps=120 AND preserve the user's in-flight edits ("Second-Host" / "28900")!
    expect(findButtonByText(container, "120")?.getAttribute("data-active")).toBe("true");
    expect(findButtonByText(container, "60")?.getAttribute("data-active")).toBe("false");
    expect(displayNameInput!.value).toBe("Second-Host");
    expect(portInput!.value).toBe("28900");
  });
});
