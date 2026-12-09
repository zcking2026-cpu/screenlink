import { useEffect, useState } from "react";
import {
  type HostApprovalDecision,
  type HostApprovalRequest,
  formatOsName,
} from "../lib/tauriApi";
import { OsIcon, ShieldCheckIcon } from "./Icons";

interface ApprovalSheetProps {
  request: HostApprovalRequest;
  onDecide: (requestId: number, decision: HostApprovalDecision) => Promise<void>;
}

export function ApprovalSheet({ request, onDecide }: ApprovalSheetProps) {
  const [remaining, setRemaining] = useState(request.expires_in_secs);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    setRemaining(request.expires_in_secs);
    const started = Date.now();
    const timer = window.setInterval(() => {
      const elapsed = Math.floor((Date.now() - started) / 1000);
      setRemaining(Math.max(0, request.expires_in_secs - elapsed));
    }, 500);
    return () => window.clearInterval(timer);
  }, [request.request_id, request.expires_in_secs]);

  const submit = async (decision: HostApprovalDecision) => {
    if (submitting) return;
    setSubmitting(true);
    try {
      await onDecide(request.request_id, decision);
    } finally {
      setSubmitting(false);
    }
  };

  const pct =
    request.expires_in_secs > 0
      ? Math.max(0, Math.min(100, (remaining / request.expires_in_secs) * 100))
      : 0;

  return (
    <div className="sl-sheet-backdrop" role="dialog" aria-modal="true" aria-label="远程控制授权请求">
      <div className="sl-sheet-card">
        {/* Top Icon + Title */}
        <div className="flex flex-col items-center text-center">
          <div
            className="mb-3 flex h-12 w-12 items-center justify-center rounded-2xl"
            style={{
              background: request.has_active_session
                ? "var(--sl-orange-soft)"
                : "var(--sl-accent-soft)",
              color: request.has_active_session ? "var(--sl-orange)" : "var(--sl-accent)",
            }}
          >
            <OsIcon os={request.os_kind} size={24} />
          </div>
          <h2 className="m-0 text-[17px] font-semibold tracking-[-0.02em] text-[var(--sl-text-primary)]">
            {request.has_active_session ? "新的远程控制请求（需替换当前连接）" : "收到远程控制请求"}
          </h2>
          <p className="mt-1 text-[12.5px] text-[var(--sl-text-secondary)]">
            {request.has_active_session
              ? "本机当前已有活跃的远程控制会话，同意后将先释放全部按键并断开旧连接。"
              : "请核对下方请求设备与配对短码，确认无误后再放行控制。"}
          </p>
        </div>

        {/* Peer Details Card */}
        <div className="mt-4 rounded-[12px] border border-[var(--sl-border)] bg-[var(--sl-control-bg)] p-3.5">
          <div className="flex items-center justify-between gap-2">
            <span className="truncate text-[14px] font-semibold text-[var(--sl-text-primary)]">
              {request.display_name}
            </span>
            <span className="sl-pill sl-pill-neutral">{formatOsName(request.os_kind)}</span>
          </div>
          <div className="tabular-nums mt-1 text-[12px] text-[var(--sl-text-secondary)]">
            来源 IP：{request.remote_ip}
            {request.is_trusted_peer ? " · 已在信任列表中" : ""}
          </div>

          <div className="mt-3 border-t border-[var(--sl-border)] pt-2.5">
            <div className="text-[11px] text-[var(--sl-text-secondary)]">设备核对短码</div>
            <div className="sl-mono sl-selectable mt-0.5 text-[18px] font-semibold tracking-[0.06em] text-[var(--sl-text-primary)]">
              {request.short_code}
            </div>
            <div className="sl-mono sl-selectable mt-1 break-all text-[10.5px] leading-relaxed text-[var(--sl-text-tertiary)]">
              {request.device_id}
            </div>
          </div>
        </div>

        {/* Countdown progress */}
        <div className="mt-3.5">
          <div className="tabular-nums mb-1 flex items-center justify-between text-[11.5px] text-[var(--sl-text-secondary)]">
            <span>等待授权确认</span>
            <span>{remaining} 秒后自动拒绝</span>
          </div>
          <div className="h-1 w-full overflow-hidden rounded-full bg-[var(--sl-control-bg)]">
            <div
              className="h-full rounded-full transition-[width] duration-500"
              style={{
                width: `${pct}%`,
                backgroundColor: remaining <= 10 ? "var(--sl-orange)" : "var(--sl-accent)",
              }}
            />
          </div>
        </div>

        {/* 3 Clear Actions */}
        <div className="mt-5 flex flex-col gap-2">
          {request.has_active_session ? (
            <>
              {!request.is_trusted_peer && (
                <button
                  type="button"
                  disabled={submitting}
                  onClick={() => void submit("ReplaceActiveAndTrust")}
                  className="sl-btn sl-btn-primary w-full"
                >
                  <ShieldCheckIcon size={15} />
                  <span>替换当前连接并永久信任</span>
                </button>
              )}
              <div className="grid grid-cols-2 gap-2">
                <button
                  type="button"
                  disabled={submitting}
                  onClick={() => void submit("Reject")}
                  className="sl-btn sl-btn-secondary"
                >
                  拒绝
                </button>
                <button
                  type="button"
                  disabled={submitting}
                  onClick={() => void submit("ReplaceActive")}
                  className={
                    request.is_trusted_peer ? "sl-btn sl-btn-primary" : "sl-btn sl-btn-secondary"
                  }
                >
                  仅本次替换连接
                </button>
              </div>
            </>
          ) : (
            <>
              <button
                type="button"
                disabled={submitting}
                onClick={() => void submit("AllowAndTrust")}
                className="sl-btn sl-btn-primary w-full"
              >
                <ShieldCheckIcon size={15} />
                <span>信任并允许（下次免授权）</span>
              </button>
              <div className="grid grid-cols-2 gap-2">
                <button
                  type="button"
                  disabled={submitting}
                  onClick={() => void submit("Reject")}
                  className="sl-btn sl-btn-secondary"
                >
                  拒绝
                </button>
                <button
                  type="button"
                  disabled={submitting}
                  onClick={() => void submit("AllowOnce")}
                  className="sl-btn sl-btn-secondary"
                >
                  仅本次允许
                </button>
              </div>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
