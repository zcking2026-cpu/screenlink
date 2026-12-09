import { type FormEvent, useState } from "react";
import { type DiscoveredPeerInfo, formatOsName } from "../lib/tauriApi";
import { OsIcon, RefreshIcon, ShieldCheckIcon, WifiIcon } from "./Icons";

interface DeviceListViewProps {
  peers: DiscoveredPeerInfo[];
  connectingTarget: string | null;
  errorMessage: string | null;
  onRefresh: () => Promise<void>;
  onConnectDiscovered: (peer: DiscoveredPeerInfo) => Promise<void>;
  onConnectManual: (addr: string) => Promise<void>;
  onClearError: () => void;
}

export function DeviceListView({
  peers,
  connectingTarget,
  errorMessage,
  onRefresh,
  onConnectDiscovered,
  onConnectManual,
  onClearError,
}: DeviceListViewProps) {
  const [manualAddr, setManualAddr] = useState("");
  const [refreshing, setRefreshing] = useState(false);

  const handleManualSubmit = async (e: FormEvent) => {
    e.preventDefault();
    const trimmed = manualAddr.trim();
    if (!trimmed || connectingTarget !== null) return;
    await onConnectManual(trimmed);
  };

  const handleRefresh = async () => {
    if (refreshing) return;
    setRefreshing(true);
    try {
      await onRefresh();
    } finally {
      setRefreshing(false);
    }
  };

  return (
    <div className="flex h-full flex-col overflow-y-auto px-6 py-5">
      {/* Header */}
      <div className="mb-4 flex items-center justify-between gap-4">
        <div>
          <h1 className="m-0 text-[20px] font-semibold tracking-[-0.02em] text-[var(--sl-text-primary)]">
            局域网设备
          </h1>
          <p className="mt-0.5 text-[12.5px] text-[var(--sl-text-secondary)]">
            自动发现同一局域网内在线的 ScreenLink 主机，或直接输入 IP 地址连接
          </p>
        </div>
        <button
          type="button"
          onClick={handleRefresh}
          disabled={refreshing}
          className="sl-btn sl-btn-secondary sl-btn-sm"
        >
          <RefreshIcon size={13} className={refreshing ? "animate-spin" : ""} />
          <span>刷新列表</span>
        </button>
      </div>

      {/* Quick Manual IP Connect Bar */}
      <form
        onSubmit={handleManualSubmit}
        className="sl-card mb-5 flex items-center gap-2.5 p-2.5 pl-3.5"
      >
        <input
          type="text"
          value={manualAddr}
          onChange={(e) => setManualAddr(e.target.value)}
          placeholder="输入目标主机 IP 或 IP:端口（如 192.168.1.20 或 192.168.1.20:27890）"
          className="tabular-nums min-w-0 flex-1 border-none bg-transparent text-[13px] text-[var(--sl-text-primary)] outline-none placeholder:text-[var(--sl-text-tertiary)]"
          aria-label="目标主机地址"
        />
        <button
          type="submit"
          disabled={!manualAddr.trim() || connectingTarget !== null}
          className="sl-btn sl-btn-primary sl-btn-sm"
        >
          {connectingTarget === manualAddr.trim() ? "正在连接…" : "快速直连"}
        </button>
      </form>

      {/* Error Strip */}
      {errorMessage && (
        <div
          className="mb-4 flex items-center justify-between gap-3 rounded-[12px] border px-3.5 py-2.5 text-[12.5px]"
          style={{
            background: "var(--sl-red-soft)",
            borderColor: "rgba(255, 59, 48, 0.28)",
            color: "var(--sl-red)",
          }}
        >
          <span className="min-w-0 break-words">{errorMessage}</span>
          <button
            type="button"
            onClick={onClearError}
            className="shrink-0 text-[12px] font-medium underline opacity-85 hover:opacity-100"
          >
            知道了
          </button>
        </div>
      )}

      {/* Discovered Peers List */}
      {peers.length === 0 ? (
        <div className="sl-card flex flex-1 flex-col items-center justify-center px-6 py-12 text-center">
          <div className="mb-3 flex h-12 w-12 items-center justify-center rounded-2xl bg-[var(--sl-control-bg)] text-[var(--sl-text-secondary)]">
            <WifiIcon size={22} />
          </div>
          <div className="text-[14px] font-medium text-[var(--sl-text-primary)]">
            正在搜索局域网内的设备…
          </div>
          <div className="mt-1 max-w-[360px] text-[12.5px] text-[var(--sl-text-secondary)]">
            请确认目标电脑已启动 ScreenLink 并开启「允许被控」。若路由器禁用组播或跨子网，可使用上方快速直连输入 IP。
          </div>
        </div>
      ) : (
        <div className="grid grid-cols-1 gap-3">
          {peers.map((peer) => {
            const busy = connectingTarget === peer.addr;
            return (
              <div
                key={`${peer.device_id_prefix_hex}-${peer.addr}`}
                className="sl-card sl-transition flex items-center justify-between gap-4 px-4 py-3.5 hover:border-[var(--sl-border-strong)]"
              >
                <div className="flex min-w-0 items-center gap-3.5">
                  <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-[11px] bg-[var(--sl-control-bg)] text-[var(--sl-text-primary)]">
                    <OsIcon os={peer.os_kind} size={20} />
                  </div>
                  <div className="min-w-0">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="truncate text-[14px] font-semibold text-[var(--sl-text-primary)]">
                        {peer.display_name}
                      </span>
                      <span className="sl-pill sl-pill-neutral">{formatOsName(peer.os_kind)}</span>
                      {peer.is_trusted || peer.is_known_host ? (
                        <span className="sl-pill sl-pill-green">
                          <ShieldCheckIcon size={12} />
                          <span>{peer.is_trusted ? "已信任免确认" : "已知主机"}</span>
                        </span>
                      ) : (
                        <span className="sl-pill sl-pill-neutral">首次连接需确认</span>
                      )}
                      {!peer.accepting_connections && (
                        <span className="sl-pill sl-pill-orange">暂停被控</span>
                      )}
                    </div>
                    <div className="tabular-nums mt-0.5 flex items-center gap-2 text-[12px] text-[var(--sl-text-secondary)]">
                      <span>{peer.addr}</span>
                      <span className="opacity-40">·</span>
                      <span className="sl-mono text-[11px] opacity-80">
                        ID {peer.device_id_prefix_hex.slice(0, 8).toUpperCase()}
                      </span>
                    </div>
                  </div>
                </div>

                <button
                  type="button"
                  disabled={!peer.accepting_connections || connectingTarget !== null}
                  onClick={() => void onConnectDiscovered(peer)}
                  className="sl-btn sl-btn-primary shrink-0"
                >
                  {busy ? "正在连接…" : "连接控制"}
                </button>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
