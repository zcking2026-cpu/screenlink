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
  type PermissionReport,
  formatServiceMechanism,
} from "../../lib/tauriApi";
import { PreferencesView } from "../PreferencesView";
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
  delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  vi.restoreAllMocks();
});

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
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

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
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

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
});
