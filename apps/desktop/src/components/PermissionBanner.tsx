import { useEffect, useState } from "react";
import type { OsKind, PermissionReport, PortFallbackNotice } from "../lib/tauriApi";
import { AlertTriangleIcon, RefreshIcon, XIcon } from "./Icons";

interface PermissionBannerProps {
  permissions: PermissionReport | null;
  osKind?: OsKind | null;
  portFallback: PortFallbackNotice | null;
  elevationNotice: string | null;
  onOpenSettings: () => Promise<void>;
  onRecheckPermissions: () => Promise<void>;
  onDismissPortFallback: () => void;
  onDismissElevationNotice: () => void;
}

export function PermissionBanner({
  permissions,
  osKind = null,
  portFallback,
  elevationNotice,
  onOpenSettings,
  onRecheckPermissions,
  onDismissPortFallback,
  onDismissElevationNotice,
}: PermissionBannerProps) {
  const [checking, setChecking] = useState(false);

  const hostPermsMissing =
    permissions !== null &&
    !permissions.wayland_host_blocked &&
    (!permissions.screen_recording_granted || !permissions.accessibility_granted);

  const isLinuxX11Unavailable =
    hostPermsMissing &&
    (osKind === "Linux" || (osKind === null && Boolean(permissions?.guidance?.includes("X11"))));

  const missingMacPerms = hostPermsMissing && !isLinuxX11Unavailable;

  // Automatic recheck when the user returns focus from macOS System Settings
  useEffect(() => {
    if (!missingMacPerms) return;
    const handleFocus = () => {
      void onRecheckPermissions();
    };
    window.addEventListener("focus", handleFocus);
    return () => {
      window.removeEventListener("focus", handleFocus);
    };
  }, [missingMacPerms, onRecheckPermissions]);

  const handleManualRecheck = async () => {
    if (checking) return;
    setChecking(true);
    try {
      await onRecheckPermissions();
    } finally {
      setChecking(false);
    }
  };

  const hasWaylandBanner = Boolean(permissions?.wayland_host_blocked);
  const hasAny =
    missingMacPerms ||
    isLinuxX11Unavailable ||
    hasWaylandBanner ||
    portFallback !== null ||
    elevationNotice !== null;

  if (!hasAny) return null;

  const missingLabels: string[] = [];
  if (permissions && !permissions.screen_recording_granted) {
    missingLabels.push("屏幕录制");
  }
  if (permissions && !permissions.accessibility_granted) {
    missingLabels.push("辅助功能");
  }

  return (
    <div className="flex flex-col gap-2 px-6 pt-4">
      {/* Linux X11 $DISPLAY unavailable alert */}
      {isLinuxX11Unavailable && (
        <div
          className="flex flex-wrap items-center justify-between gap-3 rounded-[12px] border px-3.5 py-2.5"
          style={{
            background: "var(--sl-orange-soft)",
            borderColor: "rgba(255, 149, 0, 0.28)",
          }}
        >
          <div className="flex min-w-0 items-start gap-2.5">
            <AlertTriangleIcon
              size={16}
              className="mt-0.5 shrink-0"
              style={{ color: "var(--sl-orange)" }}
            />
            <div className="min-w-0">
              <div className="text-[12.5px] font-semibold text-[var(--sl-text-primary)]">
                Linux X11 显示会话不可用
              </div>
              <div className="text-[12px] text-[var(--sl-text-secondary)]">
                {permissions?.guidance ??
                  "无法连接到 X11 显示会话，请检查 DISPLAY 环境变量与 X11 会话权限后重新检测。"}
              </div>
            </div>
          </div>
          <div className="flex shrink-0 items-center gap-2">
            <button
              type="button"
              disabled={checking}
              onClick={handleManualRecheck}
              className="sl-btn sl-btn-secondary sl-btn-sm"
            >
              <RefreshIcon size={13} className={checking ? "animate-spin" : ""} />
              <span>重新检测</span>
            </button>
          </div>
        </div>
      )}

      {/* macOS Screen Recording / Accessibility missing alert */}
      {missingMacPerms && (
        <div
          className="flex flex-wrap items-center justify-between gap-3 rounded-[12px] border px-3.5 py-2.5"
          style={{
            background: "var(--sl-orange-soft)",
            borderColor: "rgba(255, 149, 0, 0.28)",
          }}
        >
          <div className="flex min-w-0 items-start gap-2.5">
            <AlertTriangleIcon
              size={16}
              className="mt-0.5 shrink-0"
              style={{ color: "var(--sl-orange)" }}
            />
            <div className="min-w-0">
              <div className="text-[12.5px] font-semibold text-[var(--sl-text-primary)]">
                需要系统权限才能作为被控端（缺少：{missingLabels.join("、")}）
              </div>
              <div className="text-[12px] text-[var(--sl-text-secondary)]">
                {permissions?.guidance ??
                  "请前往「系统设置 → 隐私与安全性」勾选 ScreenLink；返回本窗口后将自动刷新状态。"}
              </div>
            </div>
          </div>
          <div className="flex shrink-0 items-center gap-2">
            <button
              type="button"
              onClick={() => void onOpenSettings()}
              className="sl-btn sl-btn-primary sl-btn-sm"
            >
              打开系统设置
            </button>
            <button
              type="button"
              disabled={checking}
              onClick={handleManualRecheck}
              className="sl-btn sl-btn-secondary sl-btn-sm"
            >
              <RefreshIcon size={13} className={checking ? "animate-spin" : ""} />
              <span>重新检测</span>
            </button>
          </div>
        </div>
      )}

      {/* Linux Wayland Host blocked banner */}
      {hasWaylandBanner && (
        <div
          className="flex items-start gap-2.5 rounded-[12px] border px-3.5 py-2.5"
          style={{
            background: "var(--sl-orange-soft)",
            borderColor: "rgba(255, 149, 0, 0.28)",
          }}
        >
          <AlertTriangleIcon
            size={16}
            className="mt-0.5 shrink-0"
            style={{ color: "var(--sl-orange)" }}
          />
          <div className="min-w-0">
            <div className="text-[12.5px] font-semibold text-[var(--sl-text-primary)]">
              当前为 Wayland 会话，已自动切换为仅主控模式
            </div>
            <div className="text-[12px] text-[var(--sl-text-secondary)]">
              {permissions?.guidance ??
                "您仍可正常连接并远程控制局域网内的其他主机；如需本机被控，请在登录界面切换至 X11 会话。"}
            </div>
          </div>
        </div>
      )}

      {/* Subtle non-blocking UDP Port Fallback notice */}
      {portFallback && (
        <div className="flex items-center justify-between gap-3 rounded-[11px] border border-[var(--sl-border)] bg-[var(--sl-card)] px-3.5 py-2 text-[12px]">
          <div className="flex items-center gap-2 text-[var(--sl-text-secondary)]">
            <span
              className="h-2 w-2 shrink-0 rounded-full"
              style={{ backgroundColor: "var(--sl-orange)" }}
            />
            <span className="tabular-nums">
              默认端口 <strong className="text-[var(--sl-text-primary)]">{portFallback.requested}</strong>{" "}
              被占用，被控服务已自动切换至临时端口{" "}
              <strong className="text-[var(--sl-text-primary)]">{portFallback.actual}</strong>
            </span>
          </div>
          <button
            type="button"
            onClick={onDismissPortFallback}
            className="flex h-5 w-5 items-center justify-center rounded-md text-[var(--sl-text-tertiary)] hover:bg-[var(--sl-control-bg)] hover:text-[var(--sl-text-primary)]"
            aria-label="关闭端口回退提示"
          >
            <XIcon size={13} />
          </button>
        </div>
      )}

      {/* Subtle non-blocking Windows UAC Elevation notice */}
      {elevationNotice && (
        <div className="flex items-center justify-between gap-3 rounded-[11px] border border-[var(--sl-border)] bg-[var(--sl-card)] px-3.5 py-2 text-[12px]">
          <div className="flex items-center gap-2 text-[var(--sl-text-secondary)]">
            <span
              className="h-2 w-2 shrink-0 rounded-full"
              style={{ backgroundColor: "var(--sl-accent)" }}
            />
            <span>
              <strong className="text-[var(--sl-text-primary)]">目标窗口需管理员权限：</strong>
              {elevationNotice}
            </span>
          </div>
          <button
            type="button"
            onClick={onDismissElevationNotice}
            className="flex h-5 w-5 items-center justify-center rounded-md text-[var(--sl-text-tertiary)] hover:bg-[var(--sl-control-bg)] hover:text-[var(--sl-text-primary)]"
            aria-label="关闭管理员权限提示"
          >
            <XIcon size={13} />
          </button>
        </div>
      )}
    </div>
  );
}
