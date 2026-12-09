import {
  type BatchSummary,
  type TransferItemState,
  type TransferProgressEvent,
  formatBytes,
  formatSpeed,
} from "../lib/tauriApi";
import { ArrowUpDownIcon, DownloadIcon, UploadIcon, XIcon } from "./Icons";

interface TransfersViewProps {
  transfers: TransferProgressEvent[];
  batches: BatchSummary[];
  onCancelTransfer?: (sessionId: string, transferId: number) => Promise<void>;
  onClearFinished: () => void;
}

export function isTransferActive(state: TransferItemState): boolean {
  return state === "Queued" || state === "Active";
}

function renderStateBadge(state: TransferItemState) {
  if (state === "Queued") {
    return <span className="sl-pill sl-pill-neutral">排队中</span>;
  }
  if (state === "Active") {
    return <span className="sl-pill sl-pill-blue">传输中</span>;
  }
  if (state === "Cancelled") {
    return <span className="sl-pill sl-pill-orange">已取消</span>;
  }
  if (typeof state === "object" && "Completed" in state) {
    return <span className="sl-pill sl-pill-green">已完成</span>;
  }
  return <span className="sl-pill sl-pill-red">失败</span>;
}

export function TransfersView({
  transfers,
  batches,
  onCancelTransfer,
  onClearFinished,
}: TransfersViewProps) {
  const hasFinished = transfers.some((t) => !isTransferActive(t.state)) || batches.length > 0;

  return (
    <div className="flex h-full flex-col overflow-y-auto px-6 py-5">
      <div className="mb-5 flex items-center justify-between gap-4">
        <div>
          <h1 className="m-0 text-[20px] font-semibold tracking-[-0.02em] text-[var(--sl-text-primary)]">
            传输记录
          </h1>
          <p className="mt-0.5 text-[12.5px] text-[var(--sl-text-secondary)]">
            所有独立 QUIC 通道上的双向文件与文件夹传输实时状态与历史记录
          </p>
        </div>
        {hasFinished && (
          <button
            type="button"
            onClick={onClearFinished}
            className="sl-btn sl-btn-secondary sl-btn-sm"
          >
            清除已完成
          </button>
        )}
      </div>

      {transfers.length === 0 && batches.length === 0 ? (
        <div className="sl-card flex flex-1 flex-col items-center justify-center px-6 py-12 text-center">
          <div className="mb-3 flex h-12 w-12 items-center justify-center rounded-2xl bg-[var(--sl-control-bg)] text-[var(--sl-text-secondary)]">
            <ArrowUpDownIcon size={22} />
          </div>
          <div className="text-[14px] font-medium text-[var(--sl-text-primary)]">
            暂无文件传输记录
          </div>
          <div className="mt-1 max-w-[360px] text-[12.5px] text-[var(--sl-text-secondary)]">
            在远程控制窗口中直接拖入文件或文件夹，或在右侧「文件传输」抽屉中发起上传与下载。
          </div>
        </div>
      ) : (
        <div className="flex flex-col gap-3">
          {batches.map((b) => (
            <div
              key={`batch-${b.session_id ?? "host"}-${b.batch_id}-${b.root_path}`}
              className="sl-card px-4 py-3"
            >
              <div className="flex items-center justify-between gap-2">
                <div className="truncate text-[13px] font-semibold text-[var(--sl-text-primary)]">
                  文件夹批次 #{b.batch_id} · {b.root_path}
                </div>
                <span className="sl-pill sl-pill-green shrink-0">批次完结</span>
              </div>
              <div className="tabular-nums mt-1 text-[12px] text-[var(--sl-text-secondary)]">
                完成 {b.completed_files} 个文件 · {b.declared_dirs} 个目录
                {b.failed_files > 0 ? ` · 失败 ${b.failed_files}` : ""}
                {b.cancelled_files > 0 ? ` · 取消 ${b.cancelled_files}` : ""}
                {b.skipped_entries.length > 0 ? ` · 跳过 ${b.skipped_entries.length} 项` : ""}
              </div>
            </div>
          ))}

          {transfers.map((item) => {
            const pct =
              item.total_bytes > 0
                ? Math.min(100, Math.round((item.bytes_transferred / item.total_bytes) * 100))
                : item.state !== "Queued" && item.state !== "Active"
                  ? 100
                  : 0;
            const active = isTransferActive(item.state);
            const errorText =
              typeof item.state === "object" && "Failed" in item.state ? item.state.Failed : null;
            const savedPath =
              typeof item.state === "object" && "Completed" in item.state
                ? item.state.Completed
                : null;

            return (
              <div
                key={`${item.session_id ?? "host"}:${item.direction}:${item.transfer_id}`}
                className="sl-card px-4 py-3.5"
              >
                <div className="flex items-center justify-between gap-3">
                  <div className="flex min-w-0 items-center gap-2.5">
                    <span
                      className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg"
                      style={{
                        background:
                          item.direction === "Upload"
                            ? "var(--sl-accent-soft)"
                            : "var(--sl-green-soft)",
                        color:
                          item.direction === "Upload" ? "var(--sl-accent)" : "var(--sl-green)",
                      }}
                    >
                      {item.direction === "Upload" ? (
                        <UploadIcon size={15} />
                      ) : (
                        <DownloadIcon size={15} />
                      )}
                    </span>
                    <div className="min-w-0">
                      <div className="truncate text-[13.5px] font-medium text-[var(--sl-text-primary)]">
                        {item.file_name}
                      </div>
                      <div className="tabular-nums mt-0.5 flex flex-wrap items-center gap-x-2 text-[11.5px] text-[var(--sl-text-secondary)]">
                        <span>{item.direction === "Upload" ? "上传" : "下载"}</span>
                        <span>·</span>
                        <span>
                          {formatBytes(item.bytes_transferred)} / {formatBytes(item.total_bytes)}
                        </span>
                        {active && item.speed_bps > 0 && (
                          <>
                            <span>·</span>
                            <span>{formatSpeed(item.speed_bps)}</span>
                          </>
                        )}
                      </div>
                    </div>
                  </div>

                  <div className="flex shrink-0 items-center gap-2">
                    {renderStateBadge(item.state)}
                    {active && item.session_id && onCancelTransfer && (
                      <button
                        type="button"
                        onClick={() => void onCancelTransfer(item.session_id!, item.transfer_id)}
                        className="flex h-7 w-7 items-center justify-center rounded-lg bg-[var(--sl-control-bg)] text-[var(--sl-text-secondary)] hover:bg-[var(--sl-red-soft)] hover:text-[var(--sl-red)]"
                        title="取消传输"
                      >
                        <XIcon size={14} />
                      </button>
                    )}
                  </div>
                </div>

                {/* Progress Bar */}
                <div className="mt-2.5 h-1.5 w-full overflow-hidden rounded-full bg-[var(--sl-control-bg)]">
                  <div
                    className="h-full rounded-full transition-[width] duration-150"
                    style={{
                      width: `${pct}%`,
                      backgroundColor: errorText
                        ? "var(--sl-red)"
                        : item.state === "Cancelled"
                          ? "var(--sl-orange)"
                          : !active
                            ? "var(--sl-green)"
                            : "var(--sl-accent)",
                    }}
                  />
                </div>

                {savedPath && (
                  <div className="sl-selectable mt-1.5 truncate text-[11px] text-[var(--sl-text-tertiary)]">
                    已保存至：{savedPath}
                  </div>
                )}
                {errorText && (
                  <div className="mt-1.5 text-[11.5px] text-[var(--sl-red)]">{errorText}</div>
                )}
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
