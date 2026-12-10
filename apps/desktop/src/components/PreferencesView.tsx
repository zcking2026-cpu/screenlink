import { useEffect, useRef, useState } from "react";
import {
  type AppPreferences,
  type HostServiceStatusDto,
  type LocalInfoDto,
  type PermissionReport,
  type PreferencesPatch,
  type QualityMode,
  type ResolutionPreset,
  type TargetFps,
  formatServiceMechanism,
  tauriApi,
} from "../lib/tauriApi";
import {
  AlertTriangleIcon,
  CheckIcon,
  FolderIcon,
  PlusIcon,
  PowerIcon,
  RefreshIcon,
  TrashIcon,
} from "./Icons";

function arePrefFieldValuesEqual<K extends keyof AppPreferences>(
  key: K,
  a: AppPreferences[K],
  b: AppPreferences[K]
): boolean {
  if (key === "allowed_roots") {
    const arrA = a as string[];
    const arrB = b as string[];
    return arrA.length === arrB.length && arrA.every((item, idx) => item === arrB[idx]);
  }
  return a === b;
}

function reconcileSavedPreferences(
  base: AppPreferences,
  patch: PreferencesPatch,
  saved: AppPreferences,
  currentAuthoritative: AppPreferences
): AppPreferences {
  const reconciled: AppPreferences = { ...currentAuthoritative };
  for (const key of Object.keys(patch) as Array<keyof AppPreferences>) {
    if (patch[key] === undefined) continue;
    if (arePrefFieldValuesEqual(key, currentAuthoritative[key], base[key])) {
      (reconciled as unknown as Record<string, unknown>)[key] = saved[key];
    }
  }
  return reconciled;
}

interface PreferencesViewProps {
  prefs: AppPreferences | null;
  localInfo: LocalInfoDto | null;
  permissions: PermissionReport | null;
  hostService: HostServiceStatusDto | null;
  hostServiceBusy?: boolean;
  hostServiceError?: string | null;
  onUpdatePreferences: (next: AppPreferences) => Promise<void>;
  onPatchPreferences?: (patch: PreferencesPatch) => Promise<AppPreferences>;
  onToggleAccepting: (accepting: boolean) => Promise<void>;
  onInstallHostService: () => Promise<void>;
  onUninstallHostService: () => Promise<void>;
  onStartHostService: () => Promise<void>;
  onStopHostService: () => Promise<void>;
  onRestartHostService: () => Promise<void>;
}

export function PreferencesView({
  prefs,
  localInfo,
  permissions,
  hostService,
  hostServiceBusy = false,
  hostServiceError = null,
  onUpdatePreferences,
  onPatchPreferences,
  onToggleAccepting,
  onInstallHostService,
  onUninstallHostService,
  onStartHostService,
  onStopHostService,
  onRestartHostService,
}: PreferencesViewProps) {
  const [draft, setDraft] = useState<AppPreferences | null>(prefs);
  const [quicPortText, setQuicPortText] = useState<string>(
    prefs ? String(prefs.quic_port) : "27890"
  );
  const [saving, setSaving] = useState(false);
  const [savedToast, setSavedToast] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const savingRef = useRef(false);
  const latestPrefsRef = useRef<AppPreferences | null>(prefs ?? draft);
  const incomingPrefsSeqRef = useRef(0);
  const dirtyDisplayNameRef = useRef(false);
  const dirtyQuicPortRef = useRef(false);
  const displayNameEditSeqRef = useRef(0);
  const quicPortEditSeqRef = useRef(0);

  useEffect(() => {
    if (!prefs) return;
    incomingPrefsSeqRef.current += 1;
    latestPrefsRef.current = prefs;
    setDraft((prev) => {
      if (!prev) return prefs;
      return {
        ...prefs,
        display_name: dirtyDisplayNameRef.current ? prev.display_name : prefs.display_name,
        quic_port: dirtyQuicPortRef.current ? prev.quic_port : prefs.quic_port,
      };
    });
    if (!dirtyQuicPortRef.current) {
      setQuicPortText(String(prefs.quic_port));
    }
  }, [prefs]);

  if (!draft) {
    return (
      <div className="flex h-full items-center justify-center text-[13px] text-[var(--sl-text-secondary)]">
        正在加载偏好设置…
      </div>
    );
  }

  const persistPatch = async (
    patch: PreferencesPatch,
    options?: { clearIdentityDirty?: boolean }
  ) => {
    if (savingRef.current) return;
    savingRef.current = true;
    const startPrefsSeq = incomingPrefsSeqRef.current;
    const startNameEditSeq = displayNameEditSeqRef.current;
    const startPortEditSeq = quicPortEditSeqRef.current;
    const base = latestPrefsRef.current ?? draft;
    const optimisticMerged: AppPreferences = { ...base, ...patch };
    const optimisticDraft: AppPreferences = {
      ...optimisticMerged,
      display_name:
        patch.display_name !== undefined
          ? optimisticMerged.display_name
          : dirtyDisplayNameRef.current
            ? draft.display_name
            : optimisticMerged.display_name,
      quic_port:
        patch.quic_port !== undefined
          ? optimisticMerged.quic_port
          : dirtyQuicPortRef.current
            ? draft.quic_port
            : optimisticMerged.quic_port,
    };
    setDraft(optimisticDraft);
    if (patch.quic_port !== undefined || !dirtyQuicPortRef.current) {
      setQuicPortText(String(optimisticDraft.quic_port));
    }
    setSaving(true);
    setError(null);
    try {
      let saved: AppPreferences;
      if (onPatchPreferences) {
        saved = await onPatchPreferences(patch);
      } else {
        await onUpdatePreferences(optimisticMerged);
        saved = optimisticMerged;
      }
      if (options?.clearIdentityDirty) {
        if (displayNameEditSeqRef.current === startNameEditSeq) {
          dirtyDisplayNameRef.current = false;
        }
        if (quicPortEditSeqRef.current === startPortEditSeq) {
          dirtyQuicPortRef.current = false;
        }
      }
      const reconciled =
        incomingPrefsSeqRef.current === startPrefsSeq
          ? saved
          : reconcileSavedPreferences(base, patch, saved, latestPrefsRef.current ?? saved);
      latestPrefsRef.current = reconciled;
      setDraft((prev) => {
        const keepName = dirtyDisplayNameRef.current;
        const keepPort = dirtyQuicPortRef.current;
        return {
          ...reconciled,
          display_name: keepName && prev ? prev.display_name : reconciled.display_name,
          quic_port: keepPort && prev ? prev.quic_port : reconciled.quic_port,
        };
      });
      if (!dirtyQuicPortRef.current) {
        setQuicPortText(String(reconciled.quic_port));
      }
      setSavedToast(true);
      window.setTimeout(() => setSavedToast(false), 1400);
    } catch (err) {
      // Roll back draft & theme to the latest authoritative preferences on persistence failure
      const rollback = latestPrefsRef.current ?? base;
      if (patch.display_name !== undefined && displayNameEditSeqRef.current === startNameEditSeq) {
        dirtyDisplayNameRef.current = false;
      }
      if (patch.quic_port !== undefined && quicPortEditSeqRef.current === startPortEditSeq) {
        dirtyQuicPortRef.current = false;
      }
      setDraft((prev) => {
        const keepName = dirtyDisplayNameRef.current;
        const keepPort = dirtyQuicPortRef.current;
        return {
          ...rollback,
          display_name: keepName && prev ? prev.display_name : rollback.display_name,
          quic_port: keepPort && prev ? prev.quic_port : rollback.quic_port,
        };
      });
      if (!dirtyQuicPortRef.current) {
        setQuicPortText(String(rollback.quic_port));
      }
      const root = document.documentElement;
      if (rollback.theme === "light" || rollback.theme === "dark") {
        root.setAttribute("data-theme", rollback.theme);
      } else {
        root.removeAttribute("data-theme");
      }
      setError(String(err));
    } finally {
      savingRef.current = false;
      setSaving(false);
    }
  };

  const handleAddAllowedRoot = async () => {
    if (savingRef.current) return;
    try {
      const picked = await tauriApi.pickDirectory("选择要共享的根目录");
      if (!picked || savingRef.current) return;
      const base = latestPrefsRef.current ?? draft;
      if (base.allowed_roots.includes(picked)) return;
      await persistPatch({
        allowed_roots: [...base.allowed_roots, picked],
      });
    } catch (err) {
      setError(String(err));
    }
  };

  const handleRemoveAllowedRoot = async (root: string) => {
    if (savingRef.current) return;
    const base = latestPrefsRef.current ?? draft;
    if (base.allowed_roots.length <= 1) {
      setError("至少需保留一个共享根目录。");
      return;
    }
    await persistPatch({
      allowed_roots: base.allowed_roots.filter((r) => r !== root),
    });
  };

  const handlePickReceiveDir = async () => {
    if (savingRef.current) return;
    try {
      const picked = await tauriApi.pickDirectory("选择默认文件接收目录");
      if (!picked || savingRef.current) return;
      await persistPatch({
        receive_dir: picked,
      });
    } catch (err) {
      setError(String(err));
    }
  };

  const clampPort = (raw: string, fallback: number): number => {
    const parsed = Number.parseInt(raw.trim(), 10);
    if (!Number.isFinite(parsed)) return fallback;
    return Math.max(1024, Math.min(65535, parsed));
  };

  const handleSaveIdentityAndPorts = async () => {
    const port = clampPort(quicPortText, 27890);
    const base = latestPrefsRef.current ?? draft;
    const discPort = Math.max(1024, Math.min(65535, Number(base.discovery_port) || 27891));
    setQuicPortText(String(port));
    await persistPatch(
      {
        display_name: draft.display_name.trim() || "ScreenLink Device",
        quic_port: port,
        discovery_port: discPort,
      },
      { clearIdentityDirty: true }
    );
  };

  const runServiceAction = async (action: () => Promise<void>) => {
    setError(null);
    try {
      await action();
    } catch (err) {
      setError(String(err));
    }
  };

  const daemonStopped = hostService !== null && !hostService.daemon_connected;
  const hostDisabled =
    daemonStopped || Boolean(permissions?.wayland_host_blocked) || !localInfo?.host_active;
  const binaryRequiredControlsDisabled =
    !hostService || !hostService.hostd_binary_found || hostServiceBusy;
  const stopControlDisabled =
    !hostService || !hostService.daemon_connected || hostServiceBusy;
  const autostartSwitchDisabled =
    !hostService ||
    hostServiceBusy ||
    (!hostService.autostart_installed && !hostService.hostd_binary_found);
  const displayedError = error ?? hostServiceError;

  return (
    <div className="flex h-full flex-col overflow-y-auto px-6 py-5">
      <div className="mb-5 flex items-center justify-between gap-4">
        <div>
          <h1 className="m-0 text-[20px] font-semibold tracking-[-0.02em] text-[var(--sl-text-primary)]">
            偏好设置
          </h1>
          <p className="mt-0.5 text-[12.5px] text-[var(--sl-text-secondary)]">
            常驻监听服务、帧率画质、共享目录白名单与外设行为统一在此管理
          </p>
        </div>
        {savedToast && (
          <span className="sl-pill sl-pill-green">
            <CheckIcon size={12} />
            <span>已保存</span>
          </span>
        )}
      </div>

      {displayedError && (
        <div
          className="mb-4 rounded-[12px] border px-3.5 py-2.5 text-[12.5px]"
          style={{
            background: "var(--sl-red-soft)",
            borderColor: "rgba(255, 59, 48, 0.28)",
            color: "var(--sl-red)",
          }}
        >
          {displayedError}
        </div>
      )}

      <div className="flex flex-col gap-5 pb-6">
        {/* Section 0: Resident Host Daemon Service */}
        <section>
          <h2 className="mb-2 px-1 text-[12px] font-semibold uppercase tracking-[0.04em] text-[var(--sl-text-secondary)]">
            常驻监听服务（Host Daemon）
          </h2>
          <div className="sl-card divide-y divide-[var(--sl-border)]">
            {/* Row 1: Runtime status, binary path & controls */}
            <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3.5">
              <div className="min-w-0 flex-1">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="text-[13.5px] font-medium text-[var(--sl-text-primary)]">
                    服务状态
                  </span>
                  {hostService === null ? (
                    <span className="sl-pill sl-pill-neutral">正在检测…</span>
                  ) : hostService.daemon_connected ? (
                    <span className="sl-pill sl-pill-green tabular-nums">
                      <span
                        className="h-1.5 w-1.5 rounded-full"
                        style={{ backgroundColor: "var(--sl-green)" }}
                      />
                      <span>
                        {hostService.daemon_pid !== null
                          ? `运行中 · PID ${hostService.daemon_pid}`
                          : "运行中"}
                      </span>
                    </span>
                  ) : (
                    <span className="sl-pill sl-pill-neutral">
                      <span
                        className="h-1.5 w-1.5 rounded-full"
                        style={{ backgroundColor: "var(--sl-text-tertiary)" }}
                      />
                      <span>未运行</span>
                    </span>
                  )}
                </div>
                <div className="mt-1 text-[12px] text-[var(--sl-text-secondary)]">
                  {hostService
                    ? formatServiceMechanism(hostService.service_mechanism)
                    : "正在获取系统登录自启机制…"}
                </div>
                {hostService?.hostd_binary_path && (
                  <div
                    className="sl-mono sl-selectable mt-1 truncate text-[11.5px] text-[var(--sl-text-tertiary)]"
                    title={hostService.hostd_binary_path}
                  >
                    {hostService.hostd_binary_path}
                  </div>
                )}
                {hostService && !hostService.hostd_binary_found && (
                  <div className="mt-1 text-[11.5px] text-[var(--sl-orange)]">
                    未检测到同目录 screenlink-hostd 可执行文件，请检查应用打包或安装目录。
                  </div>
                )}
              </div>

              <div className="flex shrink-0 items-center gap-2">
                {hostService?.daemon_connected ? (
                  <>
                    <button
                      type="button"
                      disabled={binaryRequiredControlsDisabled}
                      onClick={() => void runServiceAction(onRestartHostService)}
                      className="sl-btn sl-btn-secondary sl-btn-sm"
                    >
                      <RefreshIcon size={13} />
                      <span>重启服务</span>
                    </button>
                    <button
                      type="button"
                      disabled={stopControlDisabled}
                      onClick={() => void runServiceAction(onStopHostService)}
                      className="sl-btn sl-btn-danger-soft sl-btn-sm"
                    >
                      <PowerIcon size={13} />
                      <span>停止服务</span>
                    </button>
                  </>
                ) : (
                  <button
                    type="button"
                    disabled={binaryRequiredControlsDisabled}
                    onClick={() => void runServiceAction(onStartHostService)}
                    className="sl-btn sl-btn-primary sl-btn-sm"
                  >
                    <PowerIcon size={13} />
                    <span>{hostServiceBusy ? "处理中…" : "启动服务"}</span>
                  </button>
                )}
              </div>
            </div>

            {/* Conditional inline warning on registered autostart path mismatch */}
            {hostService?.path_mismatch && (
              <div
                className="flex flex-wrap items-center justify-between gap-3 px-4 py-3"
                style={{ background: "var(--sl-orange-soft)" }}
              >
                <div className="flex min-w-0 flex-1 items-start gap-2.5">
                  <AlertTriangleIcon
                    size={15}
                    className="mt-0.5 shrink-0"
                    style={{ color: "var(--sl-orange)" }}
                  />
                  <div className="min-w-0">
                    <div className="text-[12.5px] font-medium text-[var(--sl-text-primary)]">
                      自启注册路径与当前应用路径不一致
                    </div>
                    <div className="sl-selectable mt-0.5 break-all text-[11.5px] text-[var(--sl-text-secondary)]">
                      当前系统自启指向：{hostService.registered_binary_path ?? "未知路径"}
                      ；建议重新注册以同步至当前版本。
                    </div>
                  </div>
                </div>
                <button
                  type="button"
                  disabled={binaryRequiredControlsDisabled}
                  onClick={() => void runServiceAction(onInstallHostService)}
                  className="sl-btn sl-btn-secondary sl-btn-sm shrink-0"
                >
                  重新注册自启路径
                </button>
              </div>
            )}

            {/* Row 2: Login Autostart Toggle */}
            <div className="flex items-center justify-between gap-3 px-4 py-3">
              <div>
                <div className="text-[13.5px] font-medium text-[var(--sl-text-primary)]">
                  登录时自动启动监听服务
                </div>
                <div className="text-[12px] text-[var(--sl-text-secondary)]">
                  {hostService
                    ? `通过 ${formatServiceMechanism(hostService.service_mechanism)} 在登录桌面后自动常驻运行`
                    : "在当前用户登录会话中自动启动后台被控监听"}
                </div>
              </div>
              <button
                type="button"
                role="switch"
                aria-label="登录时自动启动监听服务"
                aria-checked={Boolean(hostService?.autostart_installed)}
                data-checked={Boolean(hostService?.autostart_installed)}
                disabled={autostartSwitchDisabled}
                onClick={() =>
                  void runServiceAction(
                    hostService?.autostart_installed
                      ? onUninstallHostService
                      : onInstallHostService
                  )
                }
                className="sl-switch"
              >
                <span className="sl-switch-thumb" />
              </button>
            </div>
          </div>
          <p className="mt-2 px-1 text-[11.5px] text-[var(--sl-text-tertiary)]">
            关闭主窗口仅退出控制端界面，后台监听服务将继续在登录会话中常驻运行。
          </p>
        </section>

        {/* Section 1: Performance */}
        <section>
          <h2 className="mb-2 px-1 text-[12px] font-semibold uppercase tracking-[0.04em] text-[var(--sl-text-secondary)]">
            画面与性能
          </h2>
          <div className="sl-card divide-y divide-[var(--sl-border)]">
            {/* Target FPS */}
            <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3">
              <div>
                <div className="text-[13.5px] font-medium text-[var(--sl-text-primary)]">
                  目标帧率
                </div>
                <div className="text-[12px] text-[var(--sl-text-secondary)]">
                  支持 30–165 Hz 高刷与自动匹配远端屏幕刷新率；弱 Wi-Fi 可选 30/60 降载
                </div>
              </div>
              <div className="sl-segmented flex-wrap" role="radiogroup" aria-label="目标帧率">
                {(
                  [
                    { value: "Fps30", label: "30" },
                    { value: "Fps60", label: "60" },
                    { value: "Fps90", label: "90" },
                    { value: "Fps120", label: "120" },
                    { value: "Fps144", label: "144" },
                    { value: "Fps165", label: "165" },
                    { value: "MatchDisplay", label: "自动匹配屏幕" },
                  ] as Array<{ value: TargetFps; label: string }>
                ).map((opt) => (
                  <button
                    key={opt.value}
                    type="button"
                    data-active={draft.target_fps === opt.value}
                    disabled={saving}
                    onClick={() => void persistPatch({ target_fps: opt.value })}
                    className="sl-segmented-item tabular-nums !px-2.5"
                  >
                    {opt.label}
                  </button>
                ))}
              </div>
            </div>

            {/* Default Quality */}
            <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3">
              <div>
                <div className="text-[13.5px] font-medium text-[var(--sl-text-primary)]">
                  默认画质策略
                </div>
                <div className="text-[12px] text-[var(--sl-text-secondary)]">
                  自动与流畅优先启用 GPU H.264 硬件编解码；文字锐利使用瓦片模式回精文本区域
                </div>
              </div>
              <div className="sl-segmented" role="radiogroup" aria-label="默认画质">
                {(
                  [
                    { value: "Auto", label: "自动 (H.264 硬解)" },
                    { value: "Smooth", label: "流畅 (低延迟)" },
                    { value: "CrispText", label: "文字锐利 (瓦片)" },
                  ] as Array<{ value: QualityMode; label: string }>
                ).map((opt) => (
                  <button
                    key={opt.value}
                    type="button"
                    data-active={draft.default_quality === opt.value}
                    disabled={saving}
                    onClick={() => void persistPatch({ default_quality: opt.value })}
                    className="sl-segmented-item"
                  >
                    {opt.label}
                  </button>
                ))}
              </div>
            </div>

            {/* Default Resolution */}
            <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3">
              <div>
                <div className="text-[13.5px] font-medium text-[var(--sl-text-primary)]">
                  默认采集分辨率
                </div>
                <div className="text-[12px] text-[var(--sl-text-secondary)]">
                  高分屏推荐使用逻辑 1x（自适应封顶 2560 px）兼顾清晰与延迟
                </div>
              </div>
              <div className="sl-segmented" role="radiogroup" aria-label="默认分辨率">
                {(
                  [
                    { value: "Logical1x", label: "逻辑 1x" },
                    { value: "Cap1080p", label: "1080p" },
                    { value: "Native", label: "原生" },
                  ] as Array<{ value: ResolutionPreset; label: string }>
                ).map((opt) => (
                  <button
                    key={opt.value}
                    type="button"
                    data-active={draft.default_resolution === opt.value}
                    disabled={saving}
                    onClick={() => void persistPatch({ default_resolution: opt.value })}
                    className="sl-segmented-item"
                  >
                    {opt.label}
                  </button>
                ))}
              </div>
            </div>
          </div>
        </section>

        {/* Section 2: Files & Security */}
        <section>
          <h2 className="mb-2 px-1 text-[12px] font-semibold uppercase tracking-[0.04em] text-[var(--sl-text-secondary)]">
            文件共享与网络端口
          </h2>
          <div className="sl-card divide-y divide-[var(--sl-border)]">
            {/* Allowed Roots */}
            <div className="px-4 py-3.5">
              <div className="flex items-center justify-between gap-3">
                <div>
                  <div className="text-[13.5px] font-medium text-[var(--sl-text-primary)]">
                    共享根目录白名单
                  </div>
                  <div className="text-[12px] text-[var(--sl-text-secondary)]">
                    远端仅能浏览、下载或指定上传至以下授权目录（句柄级防越界保护）
                  </div>
                </div>
                <button
                  type="button"
                  disabled={saving}
                  onClick={() => void handleAddAllowedRoot()}
                  className="sl-btn sl-btn-secondary sl-btn-sm shrink-0"
                >
                  <PlusIcon size={13} />
                  <span>添加目录</span>
                </button>
              </div>
              <div className="mt-3 flex flex-col gap-1.5">
                {draft.allowed_roots.map((root) => (
                  <div
                    key={root}
                    className="flex items-center justify-between gap-2 rounded-[9px] bg-[var(--sl-control-bg)] px-3 py-1.5"
                  >
                    <div className="flex min-w-0 items-center gap-2">
                      <FolderIcon size={14} className="shrink-0 text-[var(--sl-accent)]" />
                      <span className="sl-selectable truncate text-[12.5px] text-[var(--sl-text-primary)]">
                        {root}
                      </span>
                    </div>
                    <button
                      type="button"
                      disabled={saving}
                      onClick={() => void handleRemoveAllowedRoot(root)}
                      className="flex h-6 w-6 shrink-0 items-center justify-center rounded-md text-[var(--sl-text-tertiary)] hover:bg-[var(--sl-red-soft)] hover:text-[var(--sl-red)] disabled:cursor-not-allowed disabled:opacity-40"
                      title="移除此共享目录"
                    >
                      <TrashIcon size={13} />
                    </button>
                  </div>
                ))}
              </div>
            </div>

            {/* Receive Dir */}
            <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3">
              <div className="min-w-0 flex-1">
                <div className="text-[13.5px] font-medium text-[var(--sl-text-primary)]">
                  默认文件接收目录
                </div>
                <div className="sl-selectable mt-0.5 truncate text-[12px] text-[var(--sl-text-secondary)]">
                  {draft.receive_dir}
                </div>
              </div>
              <button
                type="button"
                disabled={saving}
                onClick={() => void handlePickReceiveDir()}
                className="sl-btn sl-btn-secondary sl-btn-sm shrink-0"
              >
                <FolderIcon size={13} />
                <span>更改目录</span>
              </button>
            </div>

            {/* Device Name & QUIC Port */}
            <div className="px-4 py-3.5">
              <div className="flex flex-wrap items-end gap-3">
                <label className="flex min-w-[180px] flex-1 flex-col gap-1">
                  <span className="text-[12px] font-medium text-[var(--sl-text-secondary)]">
                    本机显示名称
                  </span>
                  <input
                    type="text"
                    value={draft.display_name}
                    onChange={(e) => {
                      displayNameEditSeqRef.current += 1;
                      dirtyDisplayNameRef.current = true;
                      const value = e.target.value;
                      setDraft((prev) => (prev ? { ...prev, display_name: value } : prev));
                    }}
                    className="sl-input"
                  />
                </label>
                <label className="flex w-[124px] flex-col gap-1">
                  <span className="text-[12px] font-medium text-[var(--sl-text-secondary)]">
                    QUIC 端口 (UDP)
                  </span>
                  <input
                    type="text"
                    inputMode="numeric"
                    value={quicPortText}
                    onChange={(e) => {
                      quicPortEditSeqRef.current += 1;
                      dirtyQuicPortRef.current = true;
                      const digits = e.target.value.replace(/[^0-9]/g, "").slice(0, 5);
                      setQuicPortText(digits);
                    }}
                    onBlur={() => {
                      const clamped = clampPort(quicPortText, draft.quic_port);
                      setQuicPortText(String(clamped));
                      setDraft((prev) => (prev ? { ...prev, quic_port: clamped } : prev));
                    }}
                    className="sl-input tabular-nums"
                  />
                </label>
                <button
                  type="button"
                  disabled={saving}
                  onClick={() => void handleSaveIdentityAndPorts()}
                  className="sl-btn sl-btn-primary"
                >
                  应用更改
                </button>
              </div>
              <div className="mt-1.5 text-[11.5px] text-[var(--sl-text-tertiary)]">
                端口有效范围 1024–65535；修改 QUIC 端口后点击上方「重启服务」即可生效。
              </div>
            </div>
          </div>
        </section>

        {/* Section 3: Appearance & Input */}
        <section>
          <h2 className="mb-2 px-1 text-[12px] font-semibold uppercase tracking-[0.04em] text-[var(--sl-text-secondary)]">
            外观与交互输入
          </h2>
          <div className="sl-card divide-y divide-[var(--sl-border)]">
            {/* Theme */}
            <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3">
              <div>
                <div className="text-[13.5px] font-medium text-[var(--sl-text-primary)]">
                  外观主题
                </div>
                <div className="text-[12px] text-[var(--sl-text-secondary)]">
                  自动适配浅色与深色模式，遵循系统视觉语言
                </div>
              </div>
              <div className="sl-segmented" role="radiogroup" aria-label="外观主题">
                {[
                  { value: "system", label: "跟随系统" },
                  { value: "light", label: "浅色" },
                  { value: "dark", label: "深色" },
                ].map((opt) => (
                  <button
                    key={opt.value}
                    type="button"
                    data-active={draft.theme === opt.value}
                    disabled={saving}
                    onClick={() => void persistPatch({ theme: opt.value })}
                    className="sl-segmented-item"
                  >
                    {opt.label}
                  </button>
                ))}
              </div>
            </div>

            {/* Cmd <-> Ctrl swap */}
            <div className="flex items-center justify-between gap-3 px-4 py-3">
              <div>
                <div className="text-[13.5px] font-medium text-[var(--sl-text-primary)]">
                  Cmd ↔ Ctrl 跨系统映射
                </div>
                <div className="text-[12px] text-[var(--sl-text-secondary)]">
                  在 macOS 与 Windows / Linux 互控时自动互换主修饰键，复制粘贴更顺手
                </div>
              </div>
              <button
                type="button"
                role="switch"
                aria-label="Cmd ↔ Ctrl 跨系统映射"
                aria-checked={draft.map_cmd_to_ctrl}
                data-checked={draft.map_cmd_to_ctrl}
                disabled={saving}
                onClick={() => void persistPatch({ map_cmd_to_ctrl: !draft.map_cmd_to_ctrl })}
                className="sl-switch"
              >
                <span className="sl-switch-thumb" />
              </button>
            </div>

            {/* Clipboard Sync Default */}
            <div className="flex items-center justify-between gap-3 px-4 py-3">
              <div>
                <div className="text-[13.5px] font-medium text-[var(--sl-text-primary)]">
                  默认开启双向剪贴板同步
                </div>
                <div className="text-[12px] text-[var(--sl-text-secondary)]">
                  自动同步纯文本（≤ 4 MB）与图片（≤ 16 MB），内置哈希防回环抑制
                </div>
              </div>
              <button
                type="button"
                role="switch"
                aria-checked={draft.clipboard_enabled}
                data-checked={draft.clipboard_enabled}
                disabled={saving}
                onClick={() =>
                  void persistPatch({ clipboard_enabled: !draft.clipboard_enabled })
                }
                className="sl-switch"
              >
                <span className="sl-switch-thumb" />
              </button>
            </div>

            {/* Accepting Connections toggle */}
            <div className="flex items-center justify-between gap-3 px-4 py-3">
              <div>
                <div className="text-[13.5px] font-medium text-[var(--sl-text-primary)]">
                  允许本机接受远程连接
                </div>
                <div className="text-[12px] text-[var(--sl-text-secondary)]">
                  {daemonStopped
                    ? "请先在上方启动常驻监听服务后再开启接受远程连接"
                    : permissions?.wayland_host_blocked
                      ? "当前 Wayland 会话仅支持作为控制端"
                      : "关闭后本机仍可主动连接控制局域网内的其他主机"}
                </div>
              </div>
              <button
                type="button"
                role="switch"
                aria-checked={Boolean(localInfo?.accepting_connections && !hostDisabled)}
                data-checked={Boolean(localInfo?.accepting_connections && !hostDisabled)}
                disabled={hostDisabled}
                onClick={() => void onToggleAccepting(!localInfo?.accepting_connections)}
                className="sl-switch"
              >
                <span className="sl-switch-thumb" />
              </button>
            </div>
          </div>
        </section>
      </div>
    </div>
  );
}
