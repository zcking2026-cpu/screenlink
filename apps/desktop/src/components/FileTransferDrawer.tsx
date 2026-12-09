import { useCallback, useEffect, useState } from "react";
import {
  type BatchSummary,
  type DirEntry,
  type DownloadKind,
  type TransferProgressEvent,
  formatBytes,
  formatSpeed,
  tauriApi,
} from "../lib/tauriApi";
import {
  ChevronRightIcon,
  DownloadIcon,
  FileIcon,
  FolderIcon,
  RefreshIcon,
  UploadIcon,
  XIcon,
} from "./Icons";
import { isTransferActive } from "./TransfersView";

type DrawerTab = "queue" | "remote";

interface FileTransferDrawerProps {
  open: boolean;
  sessionId: string;
  sessionActive: boolean;
  defaultReceiveDir: string;
  transfers: TransferProgressEvent[];
  batches: BatchSummary[];
  downloadError: string | null;
  onClose: () => void;
  onClearDownloadError: () => void;
}

export function FileTransferDrawer({
  open,
  sessionId,
  sessionActive,
  defaultReceiveDir,
  transfers,
  batches,
  downloadError,
  onClose,
  onClearDownloadError,
}: FileTransferDrawerProps) {
  const [tab, setTab] = useState<DrawerTab>("queue");
  const [remoteInitialized, setRemoteInitialized] = useState(false);
  const [currentPath, setCurrentPath] = useState<string>("");
  const [pathStack, setPathStack] = useState<string[]>([]);
  const [entries, setEntries] = useState<DirEntry[]>([]);
  const [loadingDir, setLoadingDir] = useState(false);
  const [drawerError, setDrawerError] = useState<string | null>(null);
  const [actionNotice, setActionNotice] = useState<string | null>(null);

  // Reset remote browser state whenever sessionId changes
  useEffect(() => {
    setRemoteInitialized(false);
    setCurrentPath("");
    setPathStack([]);
    setEntries([]);
    setDrawerError(null);
  }, [sessionId]);

  const loadDir = useCallback(
    async (path: string | null): Promise<boolean> => {
      if (!sessionActive) return false;
      setLoadingDir(true);
      setDrawerError(null);
      try {
        const res = await tauriApi.listRemoteDir(sessionId, path);
        setCurrentPath(res.current_path);
        const sorted = [...res.entries].sort((a, b) => {
          if (a.is_dir !== b.is_dir) return a.is_dir ? -1 : 1;
          return a.name.localeCompare(b.name, "zh-CN");
        });
        setEntries(sorted);
        return true;
      } catch (err) {
        setDrawerError(String(err));
        return false;
      } finally {
        setLoadingDir(false);
      }
    },
    [sessionActive, sessionId]
  );

  // Auto-load remote allowed_roots ONCE when user opens the Remote tab (no empty-dir / error retry loop!)
  useEffect(() => {
    if (open && tab === "remote" && sessionActive && !remoteInitialized && !loadingDir) {
      setRemoteInitialized(true);
      void loadDir(null);
    }
  }, [open, tab, sessionActive, remoteInitialized, loadingDir, loadDir]);

  if (!open) return null;

  const handleOpenFolder = async (folderPath: string) => {
    const prevPath = currentPath;
    const ok = await loadDir(folderPath);
    if (ok) {
      setPathStack((prev) => [...prev, prevPath]);
    }
  };

  const handleGoRoot = async () => {
    const ok = await loadDir(null);
    if (ok) {
      setPathStack([]);
    }
  };

  const handleGoBack = async () => {
    const prevStack = [...pathStack];
    const target = prevStack.pop();
    const ok = await loadDir(target && target.length > 0 ? target : null);
    if (ok) {
      setPathStack(prevStack);
    }
  };

  const handleUploadFiles = async (targetDir: string | null) => {
    setDrawerError(null);
    try {
      const files = await tauriApi.pickFiles("选择要上传到远端的文件");
      if (files.length === 0) return;
      await tauriApi.uploadLocalPaths(sessionId, files, targetDir);
      setTab("queue");
      setActionNotice(`已加入 ${files.length} 个上传任务`);
      window.setTimeout(() => setActionNotice(null), 2200);
    } catch (err) {
      setDrawerError(`上传文件失败：${String(err)}`);
    }
  };

  const handleUploadFolder = async (targetDir: string | null) => {
    setDrawerError(null);
    try {
      const folder = await tauriApi.pickDirectory("选择要上传到远端的文件夹");
      if (!folder) return;
      await tauriApi.uploadLocalPaths(sessionId, [folder], targetDir);
      setTab("queue");
      setActionNotice("已开始递归上传所选文件夹");
      window.setTimeout(() => setActionNotice(null), 2200);
    } catch (err) {
      setDrawerError(`上传文件夹失败：${String(err)}`);
    }
  };

  const handleDownloadEntry = async (entry: DirEntry, chooseDest: boolean) => {
    setDrawerError(null);
    try {
      let destDir = defaultReceiveDir;
      if (chooseDest || !destDir) {
        const picked = await tauriApi.pickDirectory("选择本地保存目录");
        if (!picked) return;
        destDir = picked;
      }
      const kind: DownloadKind = entry.is_dir ? "FolderBatch" : "SingleFile";
      await tauriApi.requestFileDownload(sessionId, entry.path, destDir, kind);
      setTab("queue");
      setActionNotice(`已开始下载「${entry.name}」`);
      window.setTimeout(() => setActionNotice(null), 2200);
    } catch (err) {
      setDrawerError(`发起下载失败：${String(err)}`);
    }
  };

  const handleCancelTransfer = async (transferId: number) => {
    try {
      await tauriApi.cancelTransfer(sessionId, transferId);
    } catch {
      // Transfer may have already completed
    }
  };

  const handleCancelBatch = async (batchId: number) => {
    try {
      await tauriApi.cancelBatch(sessionId, batchId);
      setActionNotice(`已请求取消批次 #${batchId}`);
      window.setTimeout(() => setActionNotice(null), 2000);
    } catch (err) {
      setDrawerError(`取消批次失败：${String(err)}`);
    }
  };

  return (
    <aside
      className="sl-glass-panel fixed bottom-3 right-3 top-16 z-30 flex w-[364px] flex-col overflow-hidden rounded-[16px] shadow-2xl"
      aria-label="文件传输与远端文件抽屉"
    >
      {/* Header */}
      <div className="flex items-center justify-between border-b border-[var(--sl-border)] px-4 py-3">
        <div className="sl-segmented flex-1">
          <button
            type="button"
            data-active={tab === "queue"}
            onClick={() => setTab("queue")}
            className="sl-segmented-item flex-1"
          >
            传输队列
          </button>
          <button
            type="button"
            data-active={tab === "remote"}
            onClick={() => setTab("remote")}
            className="sl-segmented-item flex-1"
          >
            远端文件
          </button>
        </div>
        <button
          type="button"
          onClick={onClose}
          className="ml-2 flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-[var(--sl-text-secondary)] hover:bg-[var(--sl-control-bg)] hover:text-[var(--sl-text-primary)]"
          aria-label="关闭文件抽屉"
        >
          <XIcon size={15} />
        </button>
      </div>

      {/* Shared Notices & Errors (visible across both Queue & Remote tabs) */}
      {actionNotice && (
        <div className="border-b border-[var(--sl-border)] bg-[var(--sl-accent-soft)] px-4 py-1.5 text-[12px] text-[var(--sl-accent)]">
          {actionNotice}
        </div>
      )}
      {drawerError && (
        <div className="flex items-center justify-between gap-2 border-b border-[var(--sl-border)] bg-[var(--sl-red-soft)] px-4 py-2 text-[12px] text-[var(--sl-red)]">
          <span className="min-w-0 break-words">{drawerError}</span>
          <button
            type="button"
            onClick={() => setDrawerError(null)}
            className="shrink-0 underline"
          >
            关闭
          </button>
        </div>
      )}
      {downloadError && (
        <div className="flex items-center justify-between gap-2 border-b border-[var(--sl-border)] bg-[var(--sl-red-soft)] px-4 py-2 text-[12px] text-[var(--sl-red)]">
          <span className="min-w-0 break-words">{downloadError}</span>
          <button
            type="button"
            onClick={onClearDownloadError}
            className="shrink-0 underline"
          >
            关闭
          </button>
        </div>
      )}

      {/* Tab 1: Transfer Queue */}
      {tab === "queue" ? (
        <div className="flex flex-1 flex-col overflow-hidden">
          <div className="flex items-center justify-between gap-1.5 border-b border-[var(--sl-border)] px-3.5 py-2.5">
            <span className="truncate text-[11.5px] text-[var(--sl-text-secondary)]">
              拖入窗口或点击上传
            </span>
            <div className="flex shrink-0 items-center gap-1.5">
              <button
                type="button"
                disabled={!sessionActive}
                onClick={() => void handleUploadFolder(null)}
                className="sl-btn sl-btn-secondary sl-btn-sm"
                title="选择本地文件夹递归上传"
              >
                <FolderIcon size={13} />
                <span>上传文件夹</span>
              </button>
              <button
                type="button"
                disabled={!sessionActive}
                onClick={() => void handleUploadFiles(null)}
                className="sl-btn sl-btn-primary sl-btn-sm"
              >
                <UploadIcon size={13} />
                <span>上传文件</span>
              </button>
            </div>
          </div>

          <div className="flex-1 overflow-y-auto p-3">
            {transfers.length === 0 && batches.length === 0 ? (
              <div className="flex h-full flex-col items-center justify-center px-4 text-center text-[12.5px] text-[var(--sl-text-secondary)]">
                <FolderIcon size={24} className="mb-2 opacity-60" />
                <div>当前会话暂无文件传输任务</div>
                <div className="mt-1 text-[11.5px] opacity-80">
                  可将本地文件直接拖拽进远程桌面窗口，或切换至「远端文件」浏览下载
                </div>
              </div>
            ) : (
              <div className="flex flex-col gap-2.5">
                {batches.map((b) => (
                  <div
                    key={`b-${b.session_id ?? "host"}-${b.batch_id}-${b.root_path}`}
                    className="rounded-[11px] border border-[var(--sl-border)] bg-[var(--sl-card)] p-2.5 text-[11.5px]"
                  >
                    <div className="flex items-center justify-between">
                      <span className="font-semibold text-[var(--sl-text-primary)]">
                        目录批次 #{b.batch_id}
                      </span>
                      <span className="sl-pill sl-pill-green">已完成</span>
                    </div>
                    <div className="tabular-nums mt-1 text-[var(--sl-text-secondary)]">
                      {b.completed_files} 文件 · {b.declared_dirs} 目录
                      {b.skipped_entries.length > 0 ? ` · 跳过 ${b.skipped_entries.length}` : ""}
                    </div>
                  </div>
                ))}

                {transfers.map((item) => {
                  const active = isTransferActive(item.state);
                  const pct =
                    item.total_bytes > 0
                      ? Math.min(100, Math.round((item.bytes_transferred / item.total_bytes) * 100))
                      : active
                        ? 0
                        : 100;
                  const failedMsg =
                    typeof item.state === "object" && "Failed" in item.state
                      ? item.state.Failed
                      : null;

                  return (
                    <div
                      key={`${item.session_id ?? "host"}:${item.direction}:${item.transfer_id}`}
                      className="rounded-[11px] border border-[var(--sl-border)] bg-[var(--sl-card)] p-3"
                    >
                      <div className="flex items-center justify-between gap-2">
                        <div className="min-w-0">
                          <div className="truncate text-[12.5px] font-medium text-[var(--sl-text-primary)]">
                            {item.file_name}
                          </div>
                          <div className="tabular-nums mt-0.5 text-[11px] text-[var(--sl-text-secondary)]">
                            {item.direction === "Upload" ? "上传" : "下载"}
                            {item.batch_id !== null ? ` · 批次 #${item.batch_id}` : ""} ·{" "}
                            {formatBytes(item.bytes_transferred)} / {formatBytes(item.total_bytes)}
                            {active && item.speed_bps > 0 ? ` · ${formatSpeed(item.speed_bps)}` : ""}
                          </div>
                        </div>
                        {active ? (
                          <div className="flex shrink-0 items-center gap-1">
                            {item.batch_id !== null && (
                              <button
                                type="button"
                                onClick={() => void handleCancelBatch(item.batch_id!)}
                                className="rounded-md bg-[var(--sl-red-soft)] px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--sl-red)] hover:brightness-95"
                                title="取消整个文件夹批次"
                              >
                                取消批次
                              </button>
                            )}
                            <button
                              type="button"
                              onClick={() => void handleCancelTransfer(item.transfer_id)}
                              className="flex h-6 w-6 shrink-0 items-center justify-center rounded-md bg-[var(--sl-control-bg)] text-[var(--sl-text-secondary)] hover:bg-[var(--sl-red-soft)] hover:text-[var(--sl-red)]"
                              title="取消此文件"
                            >
                              <XIcon size={12} />
                            </button>
                          </div>
                        ) : (
                          <span
                            className={`sl-pill shrink-0 ${
                              failedMsg
                                ? "sl-pill-red"
                                : item.state === "Cancelled"
                                  ? "sl-pill-orange"
                                  : "sl-pill-green"
                            }`}
                          >
                            {failedMsg
                              ? "失败"
                              : item.state === "Cancelled"
                                ? "已取消"
                                : "完成"}
                          </span>
                        )}
                      </div>

                      <div className="mt-2 h-1 w-full overflow-hidden rounded-full bg-[var(--sl-control-bg)]">
                        <div
                          className="h-full rounded-full transition-[width] duration-150"
                          style={{
                            width: `${pct}%`,
                            backgroundColor: failedMsg
                              ? "var(--sl-red)"
                              : !active
                                ? "var(--sl-green)"
                                : "var(--sl-accent)",
                          }}
                        />
                      </div>
                      {failedMsg && (
                        <div className="mt-1 text-[11px] text-[var(--sl-red)]">{failedMsg}</div>
                      )}
                    </div>
                  );
                })}
              </div>
            )}
          </div>
        </div>
      ) : (
        /* Tab 2: Remote File Browser */
        <div className="flex flex-1 flex-col overflow-hidden">
          {/* Breadcrumb & Actions Bar */}
          <div className="flex items-center justify-between gap-2 border-b border-[var(--sl-border)] px-3.5 py-2">
            <div className="flex min-w-0 items-center gap-1 text-[12px]">
              <button
                type="button"
                onClick={() => void handleGoRoot()}
                className="shrink-0 font-medium text-[var(--sl-accent)] hover:underline"
              >
                共享根目录
              </button>
              {currentPath && (
                <>
                  <ChevronRightIcon size={12} className="shrink-0 opacity-50" />
                  <span
                    className="truncate text-[var(--sl-text-secondary)]"
                    title={currentPath}
                  >
                    {currentPath}
                  </span>
                </>
              )}
            </div>
            <div className="flex shrink-0 items-center gap-1">
              {pathStack.length > 0 && (
                <button
                  type="button"
                  onClick={() => void handleGoBack()}
                  className="sl-btn sl-btn-secondary sl-btn-sm"
                >
                  上级
                </button>
              )}
              <button
                type="button"
                disabled={loadingDir}
                onClick={() => void loadDir(currentPath || null)}
                className="flex h-7 w-7 items-center justify-center rounded-lg bg-[var(--sl-control-bg)] text-[var(--sl-text-secondary)] hover:bg-[var(--sl-control-hover)]"
                title="刷新目录"
              >
                <RefreshIcon size={13} className={loadingDir ? "animate-spin" : ""} />
              </button>
            </div>
          </div>

          {/* Upload into current browsed remote directory */}
          {currentPath && (
            <div className="flex items-center justify-between border-b border-[var(--sl-border)] bg-[var(--sl-control-bg)] px-3.5 py-1.5 text-[11.5px]">
              <span className="truncate text-[var(--sl-text-secondary)]">上传到当前目录</span>
              <div className="flex shrink-0 items-center gap-2.5">
                <button
                  type="button"
                  onClick={() => void handleUploadFiles(currentPath)}
                  className="font-medium text-[var(--sl-accent)] hover:underline"
                >
                  选择文件
                </button>
                <button
                  type="button"
                  onClick={() => void handleUploadFolder(currentPath)}
                  className="font-medium text-[var(--sl-accent)] hover:underline"
                >
                  选择文件夹
                </button>
              </div>
            </div>
          )}

          <div className="flex-1 overflow-y-auto p-2">
            {loadingDir ? (
              <div className="flex h-32 items-center justify-center text-[12.5px] text-[var(--sl-text-secondary)]">
                正在读取远端目录…
              </div>
            ) : entries.length === 0 ? (
              <div className="flex h-32 items-center justify-center text-[12.5px] text-[var(--sl-text-secondary)]">
                此目录为空
              </div>
            ) : (
              <div className="flex flex-col gap-1">
                {entries.map((entry) => (
                  <div
                    key={entry.path}
                    className="sl-transition group flex items-center justify-between gap-2 rounded-[10px] px-2.5 py-2 hover:bg-[var(--sl-control-bg)]"
                  >
                    <button
                      type="button"
                      onClick={() => {
                        if (entry.is_dir) {
                          void handleOpenFolder(entry.path);
                        }
                      }}
                      className="flex min-w-0 flex-1 items-center gap-2.5 border-none bg-transparent p-0 text-left"
                      style={{ cursor: entry.is_dir ? "pointer" : "default" }}
                    >
                      {entry.is_dir ? (
                        <FolderIcon size={16} className="shrink-0 text-[var(--sl-accent)]" />
                      ) : (
                        <FileIcon size={16} className="shrink-0 text-[var(--sl-text-secondary)]" />
                      )}
                      <div className="min-w-0">
                        <div className="truncate text-[12.5px] font-medium text-[var(--sl-text-primary)]">
                          {entry.name}
                        </div>
                        <div className="tabular-nums text-[11px] text-[var(--sl-text-tertiary)]">
                          {entry.is_dir ? "文件夹" : formatBytes(entry.size)}
                        </div>
                      </div>
                    </button>

                    <button
                      type="button"
                      onClick={() => void handleDownloadEntry(entry, false)}
                      className="sl-btn sl-btn-secondary sl-btn-sm shrink-0 opacity-85 group-hover:opacity-100"
                      title={
                        defaultReceiveDir
                          ? `下载至 ${defaultReceiveDir}`
                          : "选择本地保存目录并下载"
                      }
                    >
                      <DownloadIcon size={12} />
                      <span>下载</span>
                    </button>
                  </div>
                ))}
              </div>
            )}
          </div>
        </div>
      )}
    </aside>
  );
}
