import { useState } from "react";
import type {
  HostServiceStatusDto,
  LocalInfoDto,
  OsKind,
  PermissionReport,
} from "../lib/tauriApi";
import {
  ArrowUpDownIcon,
  CheckIcon,
  CopyIcon,
  OsIcon,
  PowerIcon,
  SettingsIcon,
  ShieldCheckIcon,
  WifiIcon,
} from "./Icons";

export type MainTab = "devices" | "trusted" | "transfers" | "preferences";

export interface ActiveIncomingHostSession {
  deviceId: string;
  displayName: string;
  osKind: OsKind;
  remoteIp: string;
  trusted: boolean;
}

interface SidebarProps {
  activeTab: MainTab;
  onSelectTab: (tab: MainTab) => void;
  localInfo: LocalInfoDto | null;
  permissions: PermissionReport | null;
  hostService: HostServiceStatusDto | null;
  hostServiceBusy?: boolean;
  activeIncoming: ActiveIncomingHostSession | null;
  activeTransferCount: number;
  trustedCount: number;
  discoveredCount: number;
  onToggleAccepting: (next: boolean) => Promise<void>;
  onDisconnectIncoming: () => Promise<void>;
  onStartHostService?: () => Promise<void>;
}

export function Sidebar({
  activeTab,
  onSelectTab,
  localInfo,
  permissions,
  hostService,
  hostServiceBusy = false,
  activeIncoming,
  activeTransferCount,
  trustedCount,
  discoveredCount,
  onToggleAccepting,
  onDisconnectIncoming,
  onStartHostService,
}: SidebarProps) {
  const [copiedCode, setCopiedCode] = useState(false);
  const [toggling, setToggling] = useState(false);

  const daemonStopped = hostService !== null && !hostService.daemon_connected;
  const daemonConnected = Boolean(hostService?.daemon_connected);
  const waylandBlocked = Boolean(permissions?.wayland_host_blocked);
  const macPermsMissing =
    !daemonStopped &&
    permissions !== null &&
    (!permissions.screen_recording_granted || !permissions.accessibility_granted);
  const hostDisabled = daemonStopped || waylandBlocked || !localInfo?.host_active;

  const handleCopyCode = async () => {
    if (!localInfo) return;
    try {
      await navigator.clipboard.writeText(localInfo.short_code);
      setCopiedCode(true);
      window.setTimeout(() => setCopiedCode(false), 1600);
    } catch {
      // Clipboard write unavailable in non-secure contexts
    }
  };

  const handleSwitch = async () => {
    if (!localInfo || hostDisabled || toggling) return;
    setToggling(true);
    try {
      await onToggleAccepting(!localInfo.accepting_connections);
    } finally {
      setToggling(false);
    }
  };

  const navItems: Array<{
    id: MainTab;
    label: string;
    icon: React.ReactNode;
    badge?: number;
  }> = [
    {
      id: "devices",
      label: "局域网设备",
      icon: <WifiIcon size={16} />,
      badge: discoveredCount > 0 ? discoveredCount : undefined,
    },
    {
      id: "trusted",
      label: "已信任设备",
      icon: <ShieldCheckIcon size={16} />,
      badge: trustedCount > 0 ? trustedCount : undefined,
    },
    {
      id: "transfers",
      label: "传输记录",
      icon: <ArrowUpDownIcon size={16} />,
      badge: activeTransferCount > 0 ? activeTransferCount : undefined,
    },
    {
      id: "preferences",
      label: "偏好设置",
      icon: <SettingsIcon size={16} />,
    },
  ];

  return (
    <aside className="sl-sidebar flex h-full w-[228px] shrink-0 flex-col px-3.5 py-4">
      {/* Brand Header */}
      <div className="mb-3.5 flex items-center gap-2.5 px-1.5">
        <div
          className="flex h-7 w-7 items-center justify-center rounded-[8px] text-white"
          style={{
            background: "linear-gradient(145deg, var(--sl-accent), #30a0ff)",
            boxShadow: "0 2px 8px rgba(0, 122, 255, 0.28)",
          }}
        >
          <WifiIcon size={15} />
        </div>
        <div className="min-w-0">
          <div className="text-[14px] font-semibold tracking-[-0.01em] text-[var(--sl-text-primary)]">
            ScreenLink
          </div>
          <div className="text-[11px] text-[var(--sl-text-secondary)]">局域网屏幕互联</div>
        </div>
      </div>

      {/* Local Host Status Card */}
      <div className="sl-card mb-4 p-3">
        <div className="flex items-center justify-between gap-2">
          <div className="flex min-w-0 items-center gap-2">
            <span className="flex h-7 w-7 shrink-0 items-center justify-center rounded-lg bg-[var(--sl-control-bg)] text-[var(--sl-text-primary)]">
              <OsIcon os={localInfo?.os_kind ?? "Windows"} size={15} />
            </span>
            <div className="min-w-0">
              <div className="truncate text-[12.5px] font-semibold text-[var(--sl-text-primary)]">
                {localInfo?.display_name ?? "正在初始化…"}
              </div>
              <div className="tabular-nums text-[11px] text-[var(--sl-text-secondary)]">
                {daemonStopped
                  ? "后台监听未运行"
                  : daemonConnected && localInfo && localInfo.quic_port > 0
                    ? `后台常驻 · UDP :${localInfo.quic_port}`
                    : localInfo && localInfo.quic_port > 0
                      ? `UDP :${localInfo.quic_port}`
                      : waylandBlocked
                        ? "仅主控模式"
                        : "端口未监听"}
              </div>
            </div>
          </div>
          <span
            className="h-2 w-2 shrink-0 rounded-full"
            style={{
              backgroundColor: daemonStopped
                ? "var(--sl-text-tertiary)"
                : localInfo?.accepting_connections && localInfo?.host_active
                  ? "var(--sl-green)"
                  : waylandBlocked || macPermsMissing
                    ? "var(--sl-orange)"
                    : "var(--sl-text-tertiary)",
            }}
            title={
              daemonStopped
                ? "后台监听服务未运行"
                : localInfo?.accepting_connections && localInfo?.host_active
                  ? "正在监听局域网连接"
                  : "未开启被控服务"
            }
          />
        </div>

        {/* Allow Being Controlled Switch */}
        <div className="mt-3 flex items-center justify-between border-t border-[var(--sl-border)] pt-2.5">
          <span className="text-[12px] font-medium text-[var(--sl-text-primary)]">允许被控</span>
          <button
            type="button"
            role="switch"
            aria-checked={Boolean(localInfo?.accepting_connections && !hostDisabled)}
            aria-label="允许被控"
            data-checked={Boolean(localInfo?.accepting_connections && !hostDisabled)}
            disabled={hostDisabled || toggling}
            onClick={handleSwitch}
            className="sl-switch"
            title={
              daemonStopped
                ? "请先启动后台监听服务"
                : waylandBlocked
                  ? "当前为 Linux Wayland 会话，仅支持作为控制端"
                  : !localInfo?.host_active
                    ? "请先授予系统所需权限以开启被控服务"
                    : "开启或暂停接受局域网远程控制"
            }
          >
            <span className="sl-switch-thumb" />
          </button>
        </div>

        {/* One-Click Host Daemon Start */}
        {daemonStopped && hostService.hostd_binary_found && (
          <button
            type="button"
            disabled={hostServiceBusy}
            onClick={() => void onStartHostService?.()}
            className="sl-btn sl-btn-secondary sl-btn-sm mt-2.5 w-full"
          >
            <PowerIcon size={13} />
            <span>{hostServiceBusy ? "正在启动…" : "启动监听服务"}</span>
          </button>
        )}

        {/* Local Fingerprint Badge */}
        {localInfo && (
          <div className="mt-2.5 flex items-center justify-between rounded-[9px] bg-[var(--sl-control-bg)] px-2.5 py-1.5">
            <div className="min-w-0">
              <div className="text-[10px] text-[var(--sl-text-secondary)]">本机配对指纹</div>
              <div className="sl-mono truncate text-[11.5px] font-semibold tracking-[0.02em] text-[var(--sl-text-primary)]">
                {localInfo.short_code}
              </div>
            </div>
            <button
              type="button"
              onClick={handleCopyCode}
              className="sl-transition flex h-6 w-6 shrink-0 items-center justify-center rounded-md text-[var(--sl-text-secondary)] hover:bg-[var(--sl-control-hover)] hover:text-[var(--sl-text-primary)]"
              title="复制本机指纹短码"
            >
              {copiedCode ? (
                <CheckIcon size={13} style={{ color: "var(--sl-green)" }} />
              ) : (
                <CopyIcon size={13} />
              )}
            </button>
          </div>
        )}
      </div>

      {/* Navigation Tabs */}
      <nav className="flex flex-1 flex-col gap-1" aria-label="主导航">
        {navItems.map((item) => {
          const active = activeTab === item.id;
          return (
            <button
              key={item.id}
              type="button"
              onClick={() => onSelectTab(item.id)}
              className="sl-transition flex w-full items-center justify-between rounded-[10px] px-2.5 py-2 text-left text-[13px] font-medium"
              style={{
                background: active ? "var(--sl-accent-soft)" : "transparent",
                color: active ? "var(--sl-accent)" : "var(--sl-text-primary)",
              }}
            >
              <span className="flex items-center gap-2.5">
                <span style={{ opacity: active ? 1 : 0.72 }}>{item.icon}</span>
                <span>{item.label}</span>
              </span>
              {item.badge !== undefined && (
                <span
                  className="tabular-nums rounded-full px-1.5 py-0.5 text-[11px] font-semibold leading-none"
                  style={{
                    background: active ? "var(--sl-accent)" : "var(--sl-control-bg)",
                    color: active ? "#ffffff" : "var(--sl-text-secondary)",
                  }}
                >
                  {item.badge}
                </span>
              )}
            </button>
          );
        })}
      </nav>

      {/* Active Incoming Control Badge */}
      {activeIncoming && (
        <div
          className="mt-3 rounded-[12px] border p-2.5"
          style={{
            background: "var(--sl-green-soft)",
            borderColor: "rgba(52, 199, 89, 0.28)",
          }}
        >
          <div className="flex items-center gap-1.5 text-[11.5px] font-semibold text-[var(--sl-green)]">
            <span
              className="h-2 w-2 rounded-full"
              style={{ backgroundColor: "var(--sl-green)" }}
            />
            正在被远程控制
          </div>
          <div className="mt-1 truncate text-[12.5px] font-medium text-[var(--sl-text-primary)]">
            {activeIncoming.displayName}
          </div>
          <div className="tabular-nums text-[11px] text-[var(--sl-text-secondary)]">
            {activeIncoming.remoteIp}
            {activeIncoming.trusted ? " · 已信任" : " · 本次授权"}
          </div>
          <button
            type="button"
            onClick={onDisconnectIncoming}
            className="sl-btn sl-btn-danger-soft sl-btn-sm mt-2 w-full"
          >
            <PowerIcon size={13} />
            <span>断开控制</span>
          </button>
        </div>
      )}

      {/* Footer Health Indicator */}
      <div className="mt-3 flex items-center justify-between border-t border-[var(--sl-border)] px-1.5 pt-2.5 text-[11px] text-[var(--sl-text-secondary)]">
        <span className="flex items-center gap-1.5">
          <span
            className="h-1.5 w-1.5 rounded-full"
            style={{
              backgroundColor: daemonStopped
                ? "var(--sl-text-tertiary)"
                : waylandBlocked || macPermsMissing
                  ? "var(--sl-orange)"
                  : "var(--sl-green)",
            }}
          />
          {daemonStopped
            ? "监听服务未运行"
            : waylandBlocked
              ? "Wayland 仅主控"
              : macPermsMissing
                ? "需系统权限"
                : "mTLS 加密就绪"}
        </span>
        <span className="tabular-nums text-[10.5px] opacity-75">v0.1</span>
      </div>
    </aside>
  );
}
