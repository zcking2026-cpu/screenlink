import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { PermissionBanner } from "../PermissionBanner";

const noopAsync = vi.fn(async () => {});
const noop = vi.fn();

describe("PermissionBanner — Linux X11 $DISPLAY vs macOS TCC labels", () => {
  it("renders Linux X11 unavailable banner without macOS TCC text or Open System Settings button", () => {
    const html = renderToStaticMarkup(
      <PermissionBanner
        osKind="Linux"
        permissions={{
          screen_recording_granted: false,
          accessibility_granted: false,
          wayland_host_blocked: false,
          guidance:
            "X11 display capture or input access is unavailable; verify DISPLAY and X11 session permissions.",
        }}
        portFallback={null}
        elevationNotice={null}
        onOpenSettings={noopAsync}
        onRecheckPermissions={noopAsync}
        onDismissPortFallback={noop}
        onDismissElevationNotice={noop}
      />
    );

    expect(html).toContain("Linux X11 显示会话不可用");
    expect(html).toContain("verify DISPLAY and X11 session permissions");
    expect(html).toContain("重新检测");
    expect(html).not.toContain("屏幕录制");
    expect(html).not.toContain("辅助功能");
    expect(html).not.toContain("打开系统设置");
  });

  it("renders macOS TCC banner with missing labels and Open System Settings button", () => {
    const html = renderToStaticMarkup(
      <PermissionBanner
        osKind="MacOS"
        permissions={{
          screen_recording_granted: false,
          accessibility_granted: false,
          wayland_host_blocked: false,
          guidance: "Grant Screen Recording and Accessibility permissions in System Settings.",
        }}
        portFallback={null}
        elevationNotice={null}
        onOpenSettings={noopAsync}
        onRecheckPermissions={noopAsync}
        onDismissPortFallback={noop}
        onDismissElevationNotice={noop}
      />
    );

    expect(html).toContain("屏幕录制、辅助功能");
    expect(html).toContain("打开系统设置");
    expect(html).toContain("重新检测");
    expect(html).not.toContain("Linux X11 显示会话不可用");
  });
});
