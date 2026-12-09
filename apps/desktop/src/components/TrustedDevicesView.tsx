import { useState } from "react";
import {
  type TrustedPeerInfo,
  formatOsName,
  formatUnixTime,
} from "../lib/tauriApi";
import { OsIcon, ShieldCheckIcon, TrashIcon } from "./Icons";

interface TrustedDevicesViewProps {
  trustedPeers: TrustedPeerInfo[];
  onRevoke: (deviceId: string) => Promise<void>;
}

export function TrustedDevicesView({ trustedPeers, onRevoke }: TrustedDevicesViewProps) {
  const [revokingId, setRevokingId] = useState<string | null>(null);

  const handleRevoke = async (deviceId: string) => {
    if (revokingId) return;
    setRevokingId(deviceId);
    try {
      await onRevoke(deviceId);
    } finally {
      setRevokingId(null);
    }
  };

  return (
    <div className="flex h-full flex-col overflow-y-auto px-6 py-5">
      <div className="mb-5">
        <h1 className="m-0 text-[20px] font-semibold tracking-[-0.02em] text-[var(--sl-text-primary)]">
          已信任设备
        </h1>
        <p className="mt-0.5 text-[12.5px] text-[var(--sl-text-secondary)]">
          信任凭据绑定于对方设备的 Ed25519 公钥指纹；撤销信任后将立即断开其活跃连接
        </p>
      </div>

      {trustedPeers.length === 0 ? (
        <div className="sl-card flex flex-1 flex-col items-center justify-center px-6 py-12 text-center">
          <div className="mb-3 flex h-12 w-12 items-center justify-center rounded-2xl bg-[var(--sl-control-bg)] text-[var(--sl-text-secondary)]">
            <ShieldCheckIcon size={22} />
          </div>
          <div className="text-[14px] font-medium text-[var(--sl-text-primary)]">
            暂无已信任设备
          </div>
          <div className="mt-1 max-w-[360px] text-[12.5px] text-[var(--sl-text-secondary)]">
            当其他设备首次请求控制本机时，在授权弹窗中选择「信任并允许」，即可将其加入免授权信任列表。
          </div>
        </div>
      ) : (
        <div className="flex flex-col gap-3">
          {trustedPeers.map((peer) => (
            <div
              key={peer.device_id}
              className="sl-card flex items-center justify-between gap-4 px-4 py-3.5"
            >
              <div className="flex min-w-0 items-center gap-3.5">
                <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-[11px] bg-[var(--sl-green-soft)] text-[var(--sl-green)]">
                  <OsIcon os={peer.os_kind} size={20} />
                </div>
                <div className="min-w-0">
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="truncate text-[14px] font-semibold text-[var(--sl-text-primary)]">
                      {peer.display_name}
                    </span>
                    <span className="sl-pill sl-pill-neutral">{formatOsName(peer.os_kind)}</span>
                    <span className="sl-mono sl-pill sl-pill-green">{peer.short_code}</span>
                  </div>
                  <div className="sl-mono sl-selectable mt-1 truncate text-[11px] text-[var(--sl-text-tertiary)]">
                    SHA-256: {peer.device_id.slice(0, 24)}…{peer.device_id.slice(-12)}
                  </div>
                  <div className="tabular-nums mt-1 flex flex-wrap items-center gap-x-3 gap-y-0.5 text-[11.5px] text-[var(--sl-text-secondary)]">
                    <span>最近 IP：{peer.last_ip || "—"}</span>
                    <span>授权时间：{formatUnixTime(peer.trusted_at_unix)}</span>
                    <span>最近连接：{formatUnixTime(peer.last_connected_at_unix)}</span>
                  </div>
                </div>
              </div>

              <button
                type="button"
                disabled={revokingId === peer.device_id}
                onClick={() => void handleRevoke(peer.device_id)}
                className="sl-btn sl-btn-danger-soft sl-btn-sm shrink-0"
              >
                <TrashIcon size={13} />
                <span>{revokingId === peer.device_id ? "撤销中…" : "撤销信任"}</span>
              </button>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
