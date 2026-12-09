import { useEffect, useState } from "react";
import {
  type AppPreferences,
  type LocalInfoDto,
  type PermissionReport,
  type QualityMode,
  type ResolutionPreset,
  type TargetFps,
  tauriApi,
} from "../lib/tauriApi";
import { CheckIcon, FolderIcon, PlusIcon, TrashIcon } from "./Icons";

interface PreferencesViewProps {
  prefs: AppPreferences | null;
  localInfo: LocalInfoDto | null;
  permissions: PermissionReport | null;
  onUpdatePreferences: (next: AppPreferences) => Promise<void>;
  onToggleAccepting: (accepting: boolean) => Promise<void>;
}

export function PreferencesView({
  prefs,
  localInfo,
  permissions,
  onUpdatePreferences,
  onToggleAccepting,
}: PreferencesViewProps) {
  const [draft, setDraft] = useState<AppPreferences | null>(prefs);
  const [quicPortText, setQuicPortText] = useState<string>(
    prefs ? String(prefs.quic_port) : "27890"
  );
  const [saving, setSaving] = useState(false);
  const [savedToast, setSavedToast] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (prefs) {
      setDraft(prefs);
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

  const persist = async (next: AppPreferences) => {
    const previous = prefs ?? draft;
    setDraft(next);
    setQuicPortText(String(next.quic_port));
    setSaving(true);
    setError(null);
    try {
      await onUpdatePreferences(next);
      setSavedToast(true);
      window.setTimeout(() => setSavedToast(false), 1400);
    } catch (err) {
      // Roll back draft & theme on persistence failure
      setDraft(previous);
      setQuicPortText(String(previous.quic_port));
      const root = document.documentElement;
      if (previous.theme === "light" || previous.theme === "dark") {
        root.setAttribute("data-theme", previous.theme);
      } else {
        root.removeAttribute("data-theme");
      }
      setError(String(err));
    } finally {
      setSaving(false);
    }
  };

  const handleAddAllowedRoot = async () => {
    try {
      const picked = await tauriApi.pickDirectory("选择要共享的根目录");
      if (!picked) return;
      if (draft.allowed_roots.includes(picked)) return;
      await persist({
        ...draft,
        allowed_roots: [...draft.allowed_roots, picked],
      });
    } catch (err) {
      setError(String(err));
    }
  };

  const handleRemoveAllowedRoot = async (root: string) => {
    if (draft.allowed_roots.length <= 1) {
      setError("至少需保留一个共享根目录。");
      return;
    }
    await persist({
      ...draft,
      allowed_roots: draft.allowed_roots.filter((r) => r !== root),
    });
  };

  const handlePickReceiveDir = async () => {
    try {
      const picked = await tauriApi.pickDirectory("选择默认文件接收目录");
      if (!picked) return;
      await persist({
        ...draft,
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
    const discPort = Math.max(1024, Math.min(65535, Number(draft.discovery_port) || 27891));
    setQuicPortText(String(port));
    await persist({
      ...draft,
      display_name: draft.display_name.trim() || "ScreenLink Device",
      quic_port: port,
      discovery_port: discPort,
    });
  };

  const hostDisabled = Boolean(permissions?.wayland_host_blocked) || !localInfo?.host_active;

  return (
    <div className="flex h-full flex-col overflow-y-auto px-6 py-5">
      <div className="mb-5 flex items-center justify-between gap-4">
        <div>
          <h1 className="m-0 text-[20px] font-semibold tracking-[-0.02em] text-[var(--sl-text-primary)]">
            偏好设置
          </h1>
          <p className="mt-0.5 text-[12.5px] text-[var(--sl-text-secondary)]">
            帧率、画质、共享目录白名单与外设行为修改后即时生效
          </p>
        </div>
        {savedToast && (
          <span className="sl-pill sl-pill-green">
            <CheckIcon size={12} />
            <span>已保存</span>
          </span>
        )}
      </div>

      {error && (
        <div
          className="mb-4 rounded-[12px] border px-3.5 py-2.5 text-[12.5px]"
          style={{
            background: "var(--sl-red-soft)",
            borderColor: "rgba(255, 59, 48, 0.28)",
            color: "var(--sl-red)",
          }}
        >
          {error}
        </div>
      )}

      <div className="flex flex-col gap-5 pb-6">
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
                    onClick={() => void persist({ ...draft, target_fps: opt.value })}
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
                    onClick={() => void persist({ ...draft, default_quality: opt.value })}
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
                    onClick={() => void persist({ ...draft, default_resolution: opt.value })}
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
                      onClick={() => void handleRemoveAllowedRoot(root)}
                      className="flex h-6 w-6 shrink-0 items-center justify-center rounded-md text-[var(--sl-text-tertiary)] hover:bg-[var(--sl-red-soft)] hover:text-[var(--sl-red)]"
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
                    onChange={(e) => setDraft({ ...draft, display_name: e.target.value })}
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
                      const digits = e.target.value.replace(/[^0-9]/g, "").slice(0, 5);
                      setQuicPortText(digits);
                    }}
                    onBlur={() => {
                      const clamped = clampPort(quicPortText, draft.quic_port);
                      setQuicPortText(String(clamped));
                      setDraft({ ...draft, quic_port: clamped });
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
                端口有效范围 1024–65535；修改 QUIC 端口将在下次重启 ScreenLink 后生效。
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
                    onClick={() => void persist({ ...draft, theme: opt.value })}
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
                aria-checked={draft.map_cmd_to_ctrl}
                data-checked={draft.map_cmd_to_ctrl}
                disabled={saving}
                onClick={() => void persist({ ...draft, map_cmd_to_ctrl: !draft.map_cmd_to_ctrl })}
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
                  void persist({ ...draft, clipboard_enabled: !draft.clipboard_enabled })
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
                  {permissions?.wayland_host_blocked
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
