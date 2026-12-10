import { useEffect, useRef, useState } from "react";
import type { ScaleMode } from "../lib/coords";
import {
  type DisplayInfo,
  type HostCapabilities,
  type QualityMode,
  type ResolutionPreset,
  type SessionTelemetry,
  type ShortcutId,
  type TargetFps,
  type VideoPipelineKind,
  formatShortcutLabel,
} from "../lib/tauriApi";
import {
  CheckIcon,
  ClipboardIcon,
  FolderIcon,
  KeyboardIcon,
  MaximizeIcon,
  MinimizeIcon,
  MonitorIcon,
  PinIcon,
  PowerIcon,
  SlidersIcon,
} from "./Icons";

export type RemoteHudOpenMenu = null | "display" | "quality" | "shortcuts";

const FIXED_FPS_OPTIONS: ReadonlyArray<{ id: TargetFps; label: string; hz: number }> = [
  { id: "Fps30", label: "30", hz: 30 },
  { id: "Fps60", label: "60", hz: 60 },
  { id: "Fps90", label: "90", hz: 90 },
  { id: "Fps120", label: "120", hz: 120 },
  { id: "Fps144", label: "144", hz: 144 },
  { id: "Fps165", label: "165", hz: 165 },
];

function requestedFixedFps(targetFps: TargetFps): number | null {
  const match = FIXED_FPS_OPTIONS.find((opt) => opt.id === targetFps);
  return match ? match.hz : null;
}

export interface RemoteHudProps {
  visible: boolean;
  pinned: boolean;
  onTogglePin: () => void;
  peerName: string;
  telemetry: SessionTelemetry;
  displays: DisplayInfo[];
  activeDisplayId: number;
  onSwitchDisplay: (displayId: number) => void;
  scaleMode: ScaleMode;
  onToggleScaleMode: () => void;
  qualityMode: QualityMode;
  onSetQualityMode: (mode: QualityMode) => void;
  resolutionPreset: ResolutionPreset;
  onSetResolutionPreset: (preset: ResolutionPreset) => void;
  targetFps: TargetFps;
  onSetTargetFps: (fps: TargetFps) => void;
  activePipeline?: VideoPipelineKind;
  appliedFps?: number;
  streamResolution?: { width: number; height: number };
  hwDecodeAccel?: HardwareAcceleration | null;
  clipboardEnabled: boolean;
  onToggleClipboard: () => void;
  capabilities: HostCapabilities | null;
  onSendShortcut: (shortcut: ShortcutId) => void;
  drawerOpen: boolean;
  activeTransfersCount: number;
  onToggleDrawer: () => void;
  isFullscreen: boolean;
  onToggleFullscreen: () => void;
  onDisconnect: () => void;
  onHoverChange: (hovering: boolean) => void;
  settingsReady?: boolean;
  defaultOpenMenu?: RemoteHudOpenMenu;
  defaultShowTelemetryTip?: boolean;
}

export function RemoteHud({
  visible,
  pinned,
  onTogglePin,
  peerName,
  telemetry,
  displays,
  activeDisplayId,
  onSwitchDisplay,
  scaleMode,
  onToggleScaleMode,
  qualityMode,
  onSetQualityMode,
  resolutionPreset,
  onSetResolutionPreset,
  targetFps,
  onSetTargetFps,
  activePipeline,
  appliedFps,
  streamResolution,
  hwDecodeAccel,
  clipboardEnabled,
  onToggleClipboard,
  capabilities,
  onSendShortcut,
  drawerOpen,
  activeTransfersCount,
  onToggleDrawer,
  isFullscreen,
  onToggleFullscreen,
  onDisconnect,
  onHoverChange,
  settingsReady = true,
  defaultOpenMenu = null,
  defaultShowTelemetryTip = false,
}: RemoteHudProps) {
  const [openMenu, setOpenMenu] = useState<RemoteHudOpenMenu>(defaultOpenMenu);
  const [showTelemetryTip, setShowTelemetryTip] = useState(defaultShowTelemetryTip);
  const capsuleRef = useRef<HTMLDivElement | null>(null);

  const shouldShow = visible || pinned || openMenu !== null;
  const supportedShortcuts = capabilities?.supported_shortcuts ?? [];
  const hostSupportsHw = (capabilities?.supported_hw_codecs ?? []).includes("H264");
  const effectivePipeline: VideoPipelineKind =
    activePipeline ?? telemetry.active_pipeline ?? "Tile";
  const effectiveAppliedFps =
    appliedFps && appliedFps > 0
      ? appliedFps
      : telemetry.applied_fps > 0
        ? telemetry.applied_fps
        : 60;
  const displayedFps =
    telemetry.submitted_draw_fps > 0 ? telemetry.submitted_draw_fps : telemetry.fps;

  const activeDisplayIdx = Math.max(
    0,
    displays.findIndex((d) => d.id === activeDisplayId)
  );
  const activeDisplay = displays.find((d) => d.id === activeDisplayId) ?? displays[0] ?? null;
  const fixedFps = requestedFixedFps(targetFps);
  const displayHz =
    activeDisplay && activeDisplay.refresh_hz != null && activeDisplay.refresh_hz > 0
      ? activeDisplay.refresh_hz
      : null;

  let fpsCapHint: string | null = null;
  if (activeDisplay !== null && displayHz === null) {
    fpsCapHint = "屏幕刷新率未知";
  } else if (displayHz !== null && fixedFps !== null && fixedFps > displayHz) {
    fpsCapHint = `受屏幕 ${displayHz}Hz 上限限制`;
  } else if (
    effectivePipeline === "HwH264" &&
    effectiveAppliedFps > 0 &&
    fixedFps !== null &&
    effectiveAppliedFps < Math.min(fixedFps, displayHz ?? fixedFps)
  ) {
    fpsCapHint = `受解码能力 ${effectiveAppliedFps}Hz 上限限制`;
  }

  // Dismiss any open HUD popover on outside pointerdown or Escape key
  useEffect(() => {
    if (openMenu === null) return;

    const handlePointerDown = (ev: PointerEvent) => {
      if (capsuleRef.current && !capsuleRef.current.contains(ev.target as Node)) {
        setOpenMenu(null);
      }
    };
    const handleKeyDown = (ev: KeyboardEvent) => {
      if (ev.key === "Escape") {
        setOpenMenu(null);
      }
    };

    document.addEventListener("pointerdown", handlePointerDown, true);
    window.addEventListener("keydown", handleKeyDown, true);
    return () => {
      document.removeEventListener("pointerdown", handlePointerDown, true);
      window.removeEventListener("keydown", handleKeyDown, true);
    };
  }, [openMenu]);

  const toggleMenu = (menu: RemoteHudOpenMenu) => {
    if (!settingsReady && (menu === "display" || menu === "quality")) {
      return;
    }
    setOpenMenu((prev) => (prev === menu ? null : menu));
  };

  return (
    <div className="pointer-events-none fixed inset-x-0 top-0 z-40 flex flex-col items-center pt-3">
      <div
        ref={capsuleRef}
        onMouseEnter={() => onHoverChange(true)}
        onMouseLeave={() => {
          onHoverChange(false);
          setShowTelemetryTip(false);
        }}
        onMouseDown={(e) => e.preventDefault()}
        className="sl-hud-capsule sl-transition relative flex items-center gap-1 px-2.5 py-1.5"
        style={{
          pointerEvents: shouldShow ? "auto" : "none",
          transform: shouldShow ? "translateY(0)" : "translateY(-135%)",
          opacity: shouldShow ? 1 : 0,
        }}
      >
        {/* Pin Toggle */}
        <button
          type="button"
          onClick={onTogglePin}
          className="sl-transition flex h-7 w-7 items-center justify-center rounded-full"
          style={{
            background: pinned ? "rgba(10, 132, 255, 0.28)" : "transparent",
            color: pinned ? "#5ac8fa" : "rgba(255, 255, 255, 0.72)",
          }}
          title={pinned ? "取消固定工具栏" : "固定顶部工具栏"}
        >
          <PinIcon size={14} />
        </button>

        {/* Peer Name + Live Status */}
        <div className="flex max-w-[160px] items-center gap-1.5 px-1.5">
          <span
            className="h-2 w-2 shrink-0 rounded-full"
            style={{ backgroundColor: "var(--sl-green)" }}
          />
          <span className="truncate text-[12.5px] font-medium text-white">{peerName}</span>
        </div>

        {/* Live Telemetry Pill + Pipeline Badge + Hover Breakdown */}
        <div
          className="relative"
          onMouseEnter={() => setShowTelemetryTip(true)}
          onMouseLeave={() => setShowTelemetryTip(false)}
        >
          <div className="tabular-nums flex cursor-default items-center gap-1.5 rounded-full bg-white/10 px-2.5 py-1 text-[11.5px] font-medium text-white/90">
            <span
              className="rounded-full px-1.5 py-[1px] text-[10px] font-semibold tracking-[0.01em]"
              style={{
                background:
                  effectivePipeline === "HwH264"
                    ? "rgba(10, 132, 255, 0.28)"
                    : "rgba(255, 255, 255, 0.12)",
                color: effectivePipeline === "HwH264" ? "#70d7ff" : "rgba(255, 255, 255, 0.78)",
              }}
            >
              {effectivePipeline === "HwH264" ? "H.264" : "瓦片"}
            </span>
            <span>{Math.round(displayedFps)} fps</span>
            <span className="opacity-40">·</span>
            <span>{Math.round(telemetry.rtt_ms)} ms</span>
          </div>

          {showTelemetryTip && (
            <div className="sl-hud-popover tabular-nums absolute left-1/2 top-full z-50 mt-2.5 w-[238px] -translate-x-1/2 p-3 text-[11.5px]">
              <div className="mb-2 flex items-center justify-between border-b border-white/10 pb-1.5">
                <span className="font-semibold text-white">端到端延迟分解</span>
                <span className="font-semibold text-[#34c759]">
                  {telemetry.pipeline_latency_ms.toFixed(1)} ms
                </span>
              </div>
              <div className="flex flex-col gap-1 text-white/80">
                <div className="flex justify-between">
                  <span className="text-white/55">当前管线</span>
                  <span className="font-medium text-white">
                    {effectivePipeline === "HwH264"
                      ? hwDecodeAccel === "no-preference"
                        ? "H.264 (兼容模式)"
                        : "H.264 (硬件优先)"
                      : "瓦片传输"}{" "}
                    · {effectiveAppliedFps}Hz
                  </span>
                </div>
                {streamResolution && streamResolution.width > 0 && streamResolution.height > 0 && (
                  <div className="flex justify-between">
                    <span className="text-white/55">当前分辨率</span>
                    <span>
                      {streamResolution.width}×{streamResolution.height}
                    </span>
                  </div>
                )}
                <div className="flex justify-between">
                  <span className="text-white/55">收帧 / 绘制</span>
                  <span>
                    {telemetry.fps.toFixed(0)} / {telemetry.submitted_draw_fps.toFixed(0)} fps
                    {telemetry.dropped_frames > 0 ? ` · 丢 ${telemetry.dropped_frames}` : ""}
                  </span>
                </div>
                <div className="my-0.5 h-[1px] bg-white/10" />
                <div className="flex justify-between">
                  <span className="text-white/55">采集 (capture)</span>
                  <span>{telemetry.capture_ms.toFixed(1)} ms</span>
                </div>
                <div className="flex justify-between">
                  <span className="text-white/55">编码 (encode)</span>
                  <span>{telemetry.encode_ms.toFixed(1)} ms</span>
                </div>
                <div className="flex justify-between">
                  <span className="text-white/55">网络 (QUIC RTT)</span>
                  <span>{telemetry.rtt_ms.toFixed(1)} ms</span>
                </div>
                <div className="flex justify-between">
                  <span className="text-white/55">解码 (decode)</span>
                  <span>{telemetry.decode_ms.toFixed(1)} ms</span>
                </div>
                <div className="flex justify-between">
                  <span className="text-white/55">
                    呈现 ({effectivePipeline === "HwH264" ? "2D 直出" : "WebGL"})
                  </span>
                  <span>{telemetry.present_ms.toFixed(1)} ms</span>
                </div>
              </div>
            </div>
          )}
        </div>

        <div className="mx-1 h-4 w-[1px] bg-white/15" />

        {/* Multi-Monitor Switcher (only shown when >1 display) */}
        {displays.length > 1 && (
          <div className="relative">
            <button
              type="button"
              disabled={!settingsReady}
              onClick={() => toggleMenu("display")}
              className="sl-transition flex h-7 items-center gap-1 rounded-full px-2 text-[12px] text-white/85 hover:bg-white/12 disabled:cursor-not-allowed disabled:opacity-45"
              style={{
                background: openMenu === "display" ? "rgba(255,255,255,0.16)" : undefined,
              }}
              title="切换远端显示器"
            >
              <MonitorIcon size={14} />
              <span className="tabular-nums">屏 {activeDisplayIdx + 1}</span>
            </button>

            {openMenu === "display" && (
              <div className="sl-hud-popover absolute left-1/2 top-full z-50 mt-2.5 w-[252px] -translate-x-1/2 p-1.5">
                <div className="px-2.5 py-1 text-[11px] font-medium text-white/50">选择显示器</div>
                {displays.map((d, idx) => {
                  const active = d.id === activeDisplayId;
                  const label = d.name || `显示器 ${idx + 1}`;
                  const refreshSuffix =
                    d.refresh_hz != null && d.refresh_hz > 0 ? ` · ${d.refresh_hz}Hz` : "";
                  return (
                    <button
                      key={d.id}
                      type="button"
                      disabled={!settingsReady}
                      onClick={() => {
                        onSwitchDisplay(d.id);
                        setOpenMenu(null);
                      }}
                      className="flex w-full items-center justify-between gap-2 rounded-[9px] px-2.5 py-1.5 text-left text-[12px] text-white/90 hover:bg-white/12 disabled:cursor-not-allowed disabled:opacity-45"
                    >
                      <div className="min-w-0">
                        <div className="truncate font-medium">
                          {label}
                          {d.is_primary ? "（主屏）" : ""}
                        </div>
                        <div className="tabular-nums text-[10.5px] text-white/55">
                          {d.width_px}×{d.height_px}
                          {refreshSuffix}
                        </div>
                      </div>
                      {active && <CheckIcon size={14} style={{ color: "#0a84ff" }} />}
                    </button>
                  );
                })}
              </div>
            )}
          </div>
        )}

        {/* Fit / 1:1 Scale Toggle */}
        <button
          type="button"
          onClick={onToggleScaleMode}
          className="sl-transition tabular-nums flex h-7 items-center rounded-full px-2.5 text-[12px] font-medium text-white/85 hover:bg-white/12"
          title={
            scaleMode === "fit" ? "当前适应窗口，点击切换 1:1 原始像素" : "当前 1:1，点击切换适应窗口"
          }
        >
          {scaleMode === "fit" ? "适应" : "1:1"}
        </button>

        {/* Quality / Resolution / FPS Popover */}
        <div className="relative">
          <button
            type="button"
            disabled={!settingsReady}
            onClick={() => toggleMenu("quality")}
            className="sl-transition flex h-7 w-7 items-center justify-center rounded-full text-white/85 hover:bg-white/12 disabled:cursor-not-allowed disabled:opacity-45"
            style={{
              background: openMenu === "quality" ? "rgba(255,255,255,0.16)" : undefined,
            }}
            title="画质、分辨率与帧率"
          >
            <SlidersIcon size={14} />
          </button>

          {openMenu === "quality" && (
            <div className="sl-hud-popover absolute left-1/2 top-full z-50 mt-2.5 w-[292px] -translate-x-1/2 p-3">
              <div className="mb-3">
                <div className="mb-1.5 text-[11px] font-medium text-white/55">画质模式</div>
                <div className="flex flex-col gap-1 rounded-[10px] bg-white/8 p-1">
                  {(
                    [
                      {
                        id: "Auto",
                        label: hostSupportsHw ? "自动 (H.264 硬解)" : "自动",
                      },
                      { id: "Smooth", label: "流畅 (低延迟)" },
                      { id: "CrispText", label: "文字锐利 (瓦片)" },
                    ] as Array<{ id: QualityMode; label: string }>
                  ).map((q) => (
                    <button
                      key={q.id}
                      type="button"
                      disabled={!settingsReady}
                      data-active={qualityMode === q.id}
                      onClick={() => onSetQualityMode(q.id)}
                      className="flex items-center justify-between rounded-[7px] px-2.5 py-1.5 text-left text-[11.5px] font-medium disabled:cursor-not-allowed disabled:opacity-45"
                      style={{
                        background: qualityMode === q.id ? "#0a84ff" : "transparent",
                        color: qualityMode === q.id ? "#ffffff" : "rgba(255,255,255,0.78)",
                      }}
                    >
                      <span>{q.label}</span>
                      {qualityMode === q.id && <CheckIcon size={12} />}
                    </button>
                  ))}
                </div>
              </div>

              <div className="mb-3">
                <div className="mb-1.5 text-[11px] font-medium text-white/55">采集分辨率</div>
                <div className="grid grid-cols-3 gap-1 rounded-[9px] bg-white/8 p-0.5">
                  {(
                    [
                      { id: "Logical1x", label: "逻辑 1x" },
                      { id: "Cap1080p", label: "1080p" },
                      { id: "Native", label: "原生" },
                    ] as Array<{ id: ResolutionPreset; label: string }>
                  ).map((r) => (
                    <button
                      key={r.id}
                      type="button"
                      disabled={!settingsReady}
                      data-active={resolutionPreset === r.id}
                      onClick={() => onSetResolutionPreset(r.id)}
                      className="rounded-[7px] py-1 text-[11.5px] font-medium disabled:cursor-not-allowed disabled:opacity-45"
                      style={{
                        background: resolutionPreset === r.id ? "#0a84ff" : "transparent",
                        color: resolutionPreset === r.id ? "#ffffff" : "rgba(255,255,255,0.75)",
                      }}
                    >
                      {r.label}
                    </button>
                  ))}
                </div>
              </div>

              <div>
                <div className="mb-1.5 flex items-center justify-between gap-2 text-[11px]">
                  <span className="font-medium text-white/55">目标帧率</span>
                  <span className="tabular-nums font-medium text-[#70d7ff]">
                    当前 {effectiveAppliedFps}Hz
                  </span>
                </div>
                <div className="flex flex-col gap-1 rounded-[10px] bg-white/8 p-1">
                  <div className="grid grid-cols-6 gap-1">
                    {FIXED_FPS_OPTIONS.map((f) => (
                      <button
                        key={f.id}
                        type="button"
                        disabled={!settingsReady}
                        data-active={targetFps === f.id}
                        onClick={() => onSetTargetFps(f.id)}
                        className="tabular-nums rounded-[7px] py-1 text-[11px] font-medium disabled:cursor-not-allowed disabled:opacity-45"
                        style={{
                          background: targetFps === f.id ? "#0a84ff" : "transparent",
                          color: targetFps === f.id ? "#ffffff" : "rgba(255,255,255,0.78)",
                        }}
                      >
                        {f.label}
                      </button>
                    ))}
                  </div>
                  <button
                    type="button"
                    disabled={!settingsReady}
                    data-active={targetFps === "MatchDisplay"}
                    onClick={() => onSetTargetFps("MatchDisplay")}
                    className="tabular-nums flex items-center justify-center gap-1 rounded-[7px] py-1 text-[11.5px] font-medium disabled:cursor-not-allowed disabled:opacity-45"
                    style={{
                      background: targetFps === "MatchDisplay" ? "#0a84ff" : "transparent",
                      color: targetFps === "MatchDisplay" ? "#ffffff" : "rgba(255,255,255,0.8)",
                    }}
                  >
                    <span>自动匹配屏幕</span>
                    {displayHz !== null && (
                      <span className="opacity-75">({displayHz}Hz)</span>
                    )}
                  </button>
                </div>
                {fpsCapHint && (
                  <div className="mt-1.5 px-0.5 text-[10.5px] text-[#ffd60a]/90">
                    {fpsCapHint}
                  </div>
                )}
              </div>
            </div>
          )}
        </div>

        {/* Clipboard Toggle */}
        <button
          type="button"
          disabled={!settingsReady}
          onClick={onToggleClipboard}
          className="sl-transition flex h-7 w-7 items-center justify-center rounded-full disabled:cursor-not-allowed disabled:opacity-45"
          style={{
            background: clipboardEnabled ? "rgba(10, 132, 255, 0.28)" : "transparent",
            color: clipboardEnabled ? "#5ac8fa" : "rgba(255, 255, 255, 0.72)",
          }}
          title={clipboardEnabled ? "双向剪贴板同步：已开启" : "双向剪贴板同步：已暂停"}
        >
          <ClipboardIcon size={14} />
        </button>

        {/* HostCapabilities-Gated Shortcuts Popover */}
        {supportedShortcuts.length > 0 && (
          <div className="relative">
            <button
              type="button"
              onClick={() => toggleMenu("shortcuts")}
              className="sl-transition flex h-7 w-7 items-center justify-center rounded-full text-white/85 hover:bg-white/12"
              style={{
                background: openMenu === "shortcuts" ? "rgba(255,255,255,0.16)" : undefined,
              }}
              title="发送系统快捷键"
            >
              <KeyboardIcon size={14} />
            </button>

            {openMenu === "shortcuts" && (
              <div className="sl-hud-popover absolute right-0 top-full z-50 mt-2.5 w-[216px] p-1.5">
                <div className="px-2.5 py-1 text-[11px] font-medium text-white/50">
                  远端支持快捷键
                </div>
                {supportedShortcuts.map((shortcut) => {
                  const info = formatShortcutLabel(shortcut);
                  return (
                    <button
                      key={shortcut}
                      type="button"
                      onClick={() => {
                        onSendShortcut(shortcut);
                        setOpenMenu(null);
                      }}
                      className="flex w-full items-center justify-between rounded-[9px] px-2.5 py-1.5 text-[12px] text-white/90 hover:bg-white/12"
                    >
                      <span>{info.name}</span>
                      <span className="sl-mono rounded bg-white/10 px-1.5 py-0.5 text-[10.5px] text-white/75">
                        {info.keys}
                      </span>
                    </button>
                  );
                })}
              </div>
            )}
          </div>
        )}

        {/* File Transfer Drawer Toggle */}
        <button
          type="button"
          onClick={onToggleDrawer}
          className="sl-transition relative flex h-7 w-7 items-center justify-center rounded-full"
          style={{
            background: drawerOpen ? "rgba(10, 132, 255, 0.28)" : "transparent",
            color: drawerOpen ? "#5ac8fa" : "rgba(255, 255, 255, 0.85)",
          }}
          title="文件传输与远端目录浏览器"
        >
          <FolderIcon size={14} />
          {activeTransfersCount > 0 && (
            <span
              className="tabular-nums absolute -right-0.5 -top-0.5 flex h-3.5 min-w-[14px] items-center justify-center rounded-full px-1 text-[9.5px] font-bold text-white"
              style={{ backgroundColor: "var(--sl-accent)" }}
            >
              {activeTransfersCount}
            </span>
          )}
        </button>

        {/* Fullscreen Toggle */}
        <button
          type="button"
          onClick={onToggleFullscreen}
          className="sl-transition flex h-7 w-7 items-center justify-center rounded-full text-white/85 hover:bg-white/12"
          title={isFullscreen ? "退出全屏" : "全屏显示"}
        >
          {isFullscreen ? <MinimizeIcon size={14} /> : <MaximizeIcon size={14} />}
        </button>

        <div className="mx-1 h-4 w-[1px] bg-white/15" />

        {/* Disconnect Button */}
        <button
          type="button"
          onClick={onDisconnect}
          className="sl-transition flex h-7 items-center gap-1 rounded-full px-2.5 text-[12px] font-medium text-white"
          style={{ backgroundColor: "var(--sl-red)" }}
          title="断开远程控制会话"
        >
          <PowerIcon size={13} />
          <span>断开</span>
        </button>
      </div>
    </div>
  );
}
