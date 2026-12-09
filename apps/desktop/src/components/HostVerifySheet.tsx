import { useState } from "react";
import type { HostConfirmAction, HostIdentityPrompt } from "../lib/tauriApi";
import { ShieldAlertIcon, ShieldCheckIcon } from "./Icons";

interface HostVerifySheetProps {
  prompt: HostIdentityPrompt;
  onConfirm: (action: HostConfirmAction) => Promise<void>;
}

export function HostVerifySheet({ prompt, onConfirm }: HostVerifySheetProps) {
  const [submitting, setSubmitting] = useState(false);

  const submit = async (action: HostConfirmAction) => {
    if (submitting) return;
    setSubmitting(true);
    try {
      await onConfirm(action);
    } finally {
      setSubmitting(false);
    }
  };

  const isFirstUse = prompt.kind === "FirstUse";
  const keyMismatch =
    typeof prompt.kind === "object" && "KeyMismatch" in prompt.kind
      ? prompt.kind.KeyMismatch
      : null;
  const ambiguousPin =
    typeof prompt.kind === "object" && "AmbiguousPin" in prompt.kind
      ? prompt.kind.AmbiguousPin
      : null;
  const endpointConflict =
    typeof prompt.kind === "object" && "EndpointConflict" in prompt.kind
      ? prompt.kind.EndpointConflict
      : null;
  const isDanger = keyMismatch !== null || endpointConflict !== null;

  return (
    <div className="sl-sheet-backdrop" role="dialog" aria-modal="true" aria-label="主机身份指纹核对">
      <div className="sl-sheet-card max-w-[470px]">
        <div className="flex flex-col items-center text-center">
          <div
            className="mb-3 flex h-12 w-12 items-center justify-center rounded-2xl"
            style={{
              background: isDanger
                ? "var(--sl-red-soft)"
                : ambiguousPin
                  ? "var(--sl-orange-soft)"
                  : "var(--sl-accent-soft)",
              color: isDanger
                ? "var(--sl-red)"
                : ambiguousPin
                  ? "var(--sl-orange)"
                  : "var(--sl-accent)",
            }}
          >
            {isFirstUse ? <ShieldCheckIcon size={24} /> : <ShieldAlertIcon size={24} />}
          </div>

          <h2 className="m-0 text-[17px] font-semibold tracking-[-0.02em] text-[var(--sl-text-primary)]">
            {isFirstUse && "首次连接：请核对主机指纹"}
            {keyMismatch && "安全警告：远端主机密钥已变更"}
            {ambiguousPin && "发现多个同名短码记录，请核对主机指纹"}
            {endpointConflict && "安全警告：发现标识与 IP 记录冲突"}
          </h2>

          <p className="mt-1 text-[12.5px] text-[var(--sl-text-secondary)]">
            {isFirstUse &&
              "为防止局域网中间人冒充，请与目标主机屏幕上的本机配对短码核对一致后再继续。"}
            {keyMismatch &&
              "该地址上次连接时记录的 Ed25519 公钥指纹与当前证书不匹配。若对方重装了系统或更换了设备，请线下核对新指纹后再重新配对。"}
            {ambiguousPin &&
              "本地已知主机中存在多条匹配相同前缀的设备记录，请核对本次实际连接的完整指纹。"}
            {endpointConflict &&
              "局域网发现前缀对应的已知主机与当前 IP:端口对应的历史主机不一致，请核实目标设备身份。"}
          </p>
        </div>

        {/* Target Address + Actual Connected Fingerprint */}
        <div className="mt-4 flex flex-col gap-2.5">
          {keyMismatch && (
            <div
              className="rounded-[12px] border p-3"
              style={{
                background: "var(--sl-red-soft)",
                borderColor: "rgba(255, 59, 48, 0.30)",
              }}
            >
              <div className="text-[11px] font-medium text-[var(--sl-red)]">
                历史已记录指纹（{keyMismatch.last_display_name}）
              </div>
              <div className="sl-mono mt-0.5 text-[15px] font-semibold text-[var(--sl-text-primary)]">
                {keyMismatch.expected_short_code}
              </div>
              <div className="sl-mono sl-selectable mt-0.5 break-all text-[10px] text-[var(--sl-text-secondary)]">
                {keyMismatch.expected_device_id}
              </div>
            </div>
          )}

          {endpointConflict && (
            <div
              className="rounded-[12px] border p-3 text-[12px]"
              style={{
                background: "var(--sl-orange-soft)",
                borderColor: "rgba(255, 149, 0, 0.30)",
              }}
            >
              <div className="font-semibold text-[var(--sl-text-primary)]">冲突的历史主机记录</div>
              <div className="mt-1 text-[var(--sl-text-secondary)]">
                按设备前缀：{endpointConflict.by_prefix.display_name}（
                <span className="sl-mono">{endpointConflict.by_prefix.short_code}</span>）
              </div>
              <div className="mt-0.5 text-[var(--sl-text-secondary)]">
                按地址记录：{endpointConflict.by_addr.display_name}（
                <span className="sl-mono">{endpointConflict.by_addr.short_code}</span>）
              </div>
            </div>
          )}

          {ambiguousPin && (
            <div className="rounded-[12px] border border-[var(--sl-border)] bg-[var(--sl-control-bg)] p-3 text-[12px]">
              <div className="mb-1 font-medium text-[var(--sl-text-secondary)]">
                候选已知主机（{ambiguousPin.candidates.length}）
              </div>
              <div className="flex max-h-[88px] flex-col gap-1 overflow-y-auto">
                {ambiguousPin.candidates.map((c) => (
                  <div
                    key={c.host_device_id}
                    className="flex items-center justify-between text-[11.5px]"
                  >
                    <span className="truncate text-[var(--sl-text-primary)]">
                      {c.display_name} ({c.last_ip})
                    </span>
                    <span className="sl-mono text-[var(--sl-text-secondary)]">{c.short_code}</span>
                  </div>
                ))}
              </div>
            </div>
          )}

          <div className="rounded-[12px] border border-[var(--sl-border)] bg-[var(--sl-control-bg)] p-3.5">
            <div className="flex items-center justify-between text-[11.5px] text-[var(--sl-text-secondary)]">
              <span>{isFirstUse ? "目标主机指纹" : "当前连接的新主机指纹"}</span>
              <span className="tabular-nums">{prompt.addr}</span>
            </div>
            <div className="sl-mono sl-selectable mt-1 text-[19px] font-semibold tracking-[0.06em] text-[var(--sl-text-primary)]">
              {prompt.actual_short_code}
            </div>
            <div className="sl-mono sl-selectable mt-1 break-all text-[10.5px] leading-relaxed text-[var(--sl-text-tertiary)]">
              {prompt.actual_device_id}
            </div>
          </div>
        </div>

        {/* Actions */}
        <div className="mt-5 flex items-center justify-end gap-2.5">
          <button
            type="button"
            disabled={submitting}
            onClick={() => void submit("Reject")}
            className="sl-btn sl-btn-secondary flex-1"
          >
            {isDanger ? "立即断开（推荐）" : "取消连接"}
          </button>
          <button
            type="button"
            disabled={submitting}
            onClick={() => void submit(isFirstUse ? "ConfirmFirstUse" : "RePairAndReplace")}
            className={isDanger ? "sl-btn sl-btn-danger flex-1" : "sl-btn sl-btn-primary flex-1"}
          >
            {isFirstUse ? "确认指纹并连接" : "重新配对并替换信任"}
          </button>
        </div>
      </div>
    </div>
  );
}
