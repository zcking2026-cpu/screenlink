import { useCallback, useEffect, useRef, useState } from "react";
import { ApprovalSheet } from "./components/ApprovalSheet";
import { DeviceListView } from "./components/DeviceListView";
import { PermissionBanner } from "./components/PermissionBanner";
import { PreferencesView } from "./components/PreferencesView";
import { RemoteSessionWindow } from "./components/RemoteSessionWindow";
import { type ActiveIncomingHostSession, type MainTab, Sidebar } from "./components/Sidebar";
import { TransfersView, isTransferActive } from "./components/TransfersView";
import { TrustedDevicesView } from "./components/TrustedDevicesView";
import {
  type ActiveIncomingSessionInfo,
  type AppPreferences,
  type BatchSummary,
  type CoreEvent,
  type DiscoveredPeerInfo,
  type HostApprovalDecision,
  type HostApprovalRequest,
  type HostServiceStatusDto,
  type LocalInfoDto,
  type PermissionReport,
  type PortFallbackNotice,
  type PreferencesPatch,
  type TransferProgressEvent,
  type TrustedPeerInfo,
  isTauriRuntime,
  onCoreEvent,
  onHostDaemonState,
  onPreferencesChanged,
  tauriApi,
} from "./lib/tauriApi";
import { probeWebGl2MaxTextureSize } from "./lib/webglRenderer";

function parseSessionIdFromHash(hash: string): string | null {
  const match = hash.match(/^#\/session\/([^/?#]+)/);
  if (!match) return null;
  try {
    return decodeURIComponent(match[1]);
  } catch {
    return match[1];
  }
}

function applyDocumentTheme(theme: string | undefined): void {
  const root = document.documentElement;
  if (theme === "light" || theme === "dark") {
    root.setAttribute("data-theme", theme);
  } else {
    root.removeAttribute("data-theme");
  }
}

function mapIncomingSession(
  incoming: ActiveIncomingSessionInfo | null
): ActiveIncomingHostSession | null {
  if (!incoming) return null;
  return {
    deviceId: incoming.device_id,
    displayName: incoming.display_name,
    osKind: incoming.os_kind,
    remoteIp: incoming.remote_ip,
    trusted: incoming.trusted,
  };
}

function arePreferencesEqual(a: AppPreferences, b: AppPreferences): boolean {
  return (
    a.display_name === b.display_name &&
    a.quic_port === b.quic_port &&
    a.discovery_port === b.discovery_port &&
    a.target_fps === b.target_fps &&
    a.default_quality === b.default_quality &&
    a.default_resolution === b.default_resolution &&
    a.clipboard_enabled === b.clipboard_enabled &&
    a.map_cmd_to_ctrl === b.map_cmd_to_ctrl &&
    a.receive_dir === b.receive_dir &&
    a.theme === b.theme &&
    a.accepting_connections === b.accepting_connections &&
    a.default_scale_mode === b.default_scale_mode &&
    a.hud_pinned === b.hud_pinned &&
    a.allowed_roots.length === b.allowed_roots.length &&
    a.allowed_roots.every((root, idx) => root === b.allowed_roots[idx])
  );
}

function MainAppWindow() {
  const [activeTab, setActiveTab] = useState<MainTab>("devices");
  const [localInfo, setLocalInfo] = useState<LocalInfoDto | null>(null);
  const [permissions, setPermissions] = useState<PermissionReport | null>(null);
  const [hostService, setHostService] = useState<HostServiceStatusDto | null>(null);
  const [hostServiceBusy, setHostServiceBusy] = useState(false);
  const [hostServiceError, setHostServiceError] = useState<string | null>(null);
  const [prefs, setPrefs] = useState<AppPreferences | null>(null);
  const [prefsVersion, setPrefsVersion] = useState(0);
  const [discoveredPeers, setDiscoveredPeers] = useState<DiscoveredPeerInfo[]>([]);
  const [trustedPeers, setTrustedPeers] = useState<TrustedPeerInfo[]>([]);
  const [approvalQueue, setApprovalQueue] = useState<HostApprovalRequest[]>([]);
  const [activeIncoming, setActiveIncoming] = useState<ActiveIncomingHostSession | null>(null);
  const [portFallback, setPortFallback] = useState<PortFallbackNotice | null>(null);
  const [elevationNotice, setElevationNotice] = useState<string | null>(null);
  const [transfers, setTransfers] = useState<TransferProgressEvent[]>([]);
  const [batches, setBatches] = useState<BatchSummary[]>([]);
  const [connectingTarget, setConnectingTarget] = useState<string | null>(null);
  const [connectError, setConnectError] = useState<string | null>(null);
  const [hostNoticeToast, setHostNoticeToast] = useState<string | null>(null);

  // Probe WebGL2 MAX_TEXTURE_SIZE once on startup
  const maxTextureSizeRef = useRef<number>(4096);
  const dismissedPortFallbackKeyRef = useRef<string | null>(null);
  const dismissedElevationMsgRef = useRef<string | null>(null);
  const prevDaemonConnectedRef = useRef<boolean | null>(null);
  const hostServiceBusyRef = useRef(false);
  const daemonStateEpochRef = useRef(0);
  const approvalDeltaEpochRef = useRef(0);
  const prefsEpochRef = useRef(0);
  const latestAuthoritativePrefsRef = useRef<AppPreferences | null>(null);
  useEffect(() => {
    maxTextureSizeRef.current = probeWebGl2MaxTextureSize();
  }, []);

  const applyHostServiceStatus = useCallback(
    (
      status: HostServiceStatusDto,
      options?: { preserveLiveApprovalsAndIncoming?: boolean; preservePrefs?: boolean }
    ) => {
      setHostService(status);
      if (!options?.preservePrefs && status.preferences !== null) {
        prefsEpochRef.current += 1;
        const nextPrefs = status.preferences;
        latestAuthoritativePrefsRef.current = nextPrefs;
        setPrefs((prev) => (prev && arePreferencesEqual(prev, nextPrefs) ? prev : nextPrefs));
        setPrefsVersion((v) => v + 1);
        applyDocumentTheme(nextPrefs.theme);
      }
      if (status.daemon_connected) {
        if (!options?.preserveLiveApprovalsAndIncoming) {
          setApprovalQueue(status.pending_approvals);
          setActiveIncoming(mapIncomingSession(status.active_incoming));
        }
      } else {
        if (!options?.preserveLiveApprovalsAndIncoming) {
          setApprovalQueue([]);
          setActiveIncoming(null);
        }
        setPortFallback(null);
        setElevationNotice(null);
      }
    },
    []
  );

  const refreshLocalAndPerms = useCallback(async () => {
    if (!isTauriRuntime()) return;
    const [infoRes, permRes] = await Promise.allSettled([
      tauriApi.getLocalInfo(),
      tauriApi.getPermissions(),
    ]);
    if (infoRes.status === "fulfilled") {
      setLocalInfo(infoRes.value);
      const pf = infoRes.value.port_fallback;
      if (pf) {
        const pfKey = `${pf.requested}:${pf.actual}`;
        if (dismissedPortFallbackKeyRef.current !== pfKey) {
          setPortFallback(pf);
        }
      } else {
        setPortFallback(null);
      }
      const elev = infoRes.value.last_elevation_notice;
      if (elev) {
        if (dismissedElevationMsgRef.current !== elev) {
          setElevationNotice(elev);
        }
      } else {
        setElevationNotice(null);
      }
    }
    if (permRes.status === "fulfilled") {
      setPermissions(permRes.value);
    }
  }, []);

  const refreshDiscovered = useCallback(async () => {
    if (!isTauriRuntime()) return;
    try {
      const list = await tauriApi.listDiscoveredPeers();
      setDiscoveredPeers(list);
    } catch {
      // Ignore transient poll errors
    }
  }, []);

  const refreshTrusted = useCallback(async () => {
    if (!isTauriRuntime()) return;
    try {
      const list = await tauriApi.listTrustedPeers();
      setTrustedPeers(list);
    } catch {
      // Ignore
    }
  }, []);

  // Ordered startup: register event listeners FIRST, then hydrate snapshots with epoch guards,
  // plus periodic LAN peer polling.
  useEffect(() => {
    if (!isTauriRuntime()) return;

    let active = true;
    const unlisteners: Array<() => void> = [];

    const handleDaemonState = (status: HostServiceStatusDto) => {
      if (!active) return;
      daemonStateEpochRef.current += 1;
      const prevConnected = prevDaemonConnectedRef.current;
      prevDaemonConnectedRef.current = status.daemon_connected;
      applyHostServiceStatus(status);
      void refreshLocalAndPerms();
      void refreshTrusted();
      void refreshDiscovered();
      if (status.daemon_connected && prevConnected !== true) {
        setHostServiceError(null);
        if (status.preferences === null) {
          const fetchPrefsEpoch = prefsEpochRef.current;
          void tauriApi
            .getPreferences()
            .then((p) => {
              if (!active || prefsEpochRef.current !== fetchPrefsEpoch) return;
              prefsEpochRef.current += 1;
              latestAuthoritativePrefsRef.current = p;
              setPrefs((prev) => (prev && arePreferencesEqual(prev, p) ? prev : p));
              setPrefsVersion((v) => v + 1);
              applyDocumentTheme(p.theme);
            })
            .catch(() => {});
        }
      }
    };

    const handleEvent = (ev: CoreEvent) => {
      if (!active) return;

      if ("HostApprovalRequested" in ev) {
        approvalDeltaEpochRef.current += 1;
        const req = ev.HostApprovalRequested;
        setApprovalQueue((prev) =>
          prev.some((r) => r.request_id === req.request_id) ? prev : [...prev, req]
        );
        return;
      }

      if ("HostApprovalExpired" in ev) {
        approvalDeltaEpochRef.current += 1;
        const { request_id } = ev.HostApprovalExpired;
        setApprovalQueue((prev) => prev.filter((r) => r.request_id !== request_id));
        return;
      }

      if ("HostApprovalResolved" in ev) {
        approvalDeltaEpochRef.current += 1;
        const { request_id } = ev.HostApprovalResolved;
        setApprovalQueue((prev) => prev.filter((r) => r.request_id !== request_id));
        return;
      }

      if ("HostSessionConnected" in ev) {
        approvalDeltaEpochRef.current += 1;
        const c = ev.HostSessionConnected;
        setActiveIncoming({
          deviceId: c.device_id,
          displayName: c.display_name,
          osKind: c.os_kind,
          remoteIp: c.remote_ip,
          trusted: c.trusted,
        });
        if (c.trusted) {
          const msg = `「${c.display_name}」已通过信任列表自动连接`;
          setHostNoticeToast(msg);
          window.setTimeout(() => {
            setHostNoticeToast((prev) => (prev === msg ? null : prev));
          }, 4200);
        }
        void refreshTrusted();
        return;
      }

      if ("HostSessionDisconnected" in ev) {
        approvalDeltaEpochRef.current += 1;
        setActiveIncoming(null);
        return;
      }

      if ("HostPortFallback" in ev) {
        const pf = ev.HostPortFallback;
        const pfKey = `${pf.requested}:${pf.actual}`;
        if (dismissedPortFallbackKeyRef.current !== pfKey) {
          setPortFallback(pf);
        }
        void refreshLocalAndPerms();
        return;
      }

      if ("InputElevationRequired" in ev) {
        const msg = ev.InputElevationRequired.message;
        if (dismissedElevationMsgRef.current !== msg) {
          setElevationNotice(msg);
        }
        return;
      }

      if ("PermissionStatusChanged" in ev) {
        setPermissions(ev.PermissionStatusChanged.report);
        void refreshLocalAndPerms();
        return;
      }

      if ("TrustedPeersChanged" in ev) {
        setTrustedPeers(ev.TrustedPeersChanged);
        void refreshDiscovered();
        return;
      }

      if ("TransferProgress" in ev) {
        const prog = ev.TransferProgress;
        setTransfers((prev) => {
          const idx = prev.findIndex(
            (t) =>
              t.transfer_id === prog.transfer_id &&
              t.direction === prog.direction &&
              t.session_id === prog.session_id
          );
          if (idx === -1) return [prog, ...prev].slice(0, 120);
          const next = [...prev];
          next[idx] = prog;
          return next;
        });
        return;
      }

      if ("BatchCompleted" in ev) {
        setBatches((prev) => [ev.BatchCompleted, ...prev].slice(0, 40));
      }
    };

    const handlePreferencesChanged = (nextPrefs: AppPreferences) => {
      if (!active) return;
      prefsEpochRef.current += 1;
      latestAuthoritativePrefsRef.current = nextPrefs;
      setPrefs((prev) => (prev && arePreferencesEqual(prev, nextPrefs) ? prev : nextPrefs));
      setPrefsVersion((v) => v + 1);
      applyDocumentTheme(nextPrefs.theme);
    };

    const startup = async () => {
      const [unlistenCore, unlistenDaemon, unlistenPrefs] = await Promise.all([
        onCoreEvent(handleEvent),
        onHostDaemonState(handleDaemonState),
        onPreferencesChanged(handlePreferencesChanged),
      ]);
      if (!active) {
        unlistenCore();
        unlistenDaemon();
        unlistenPrefs();
        return;
      }
      unlisteners.push(unlistenCore, unlistenDaemon, unlistenPrefs);

      const startDaemonEpoch = daemonStateEpochRef.current;
      const startDeltaEpoch = approvalDeltaEpochRef.current;
      const startPrefsEpoch = prefsEpochRef.current;

      await Promise.all([
        refreshLocalAndPerms(),
        tauriApi
          .getHostServiceStatus()
          .then((status) => {
            if (!active) return;
            // A newer complete HostServiceStatusDto already arrived via onHostDaemonState.
            if (daemonStateEpochRef.current !== startDaemonEpoch) {
              return;
            }
            if (prevDaemonConnectedRef.current === null) {
              prevDaemonConnectedRef.current = status.daemon_connected;
            }
            const preservePrefs = prefsEpochRef.current !== startPrefsEpoch;
            // An approval/session delta arrived while bootstrap was in flight; never overwrite
            // live approvalQueue / activeIncoming with the stale bootstrap snapshot.
            if (approvalDeltaEpochRef.current !== startDeltaEpoch) {
              applyHostServiceStatus(status, {
                preserveLiveApprovalsAndIncoming: true,
                preservePrefs,
              });
              return;
            }
            applyHostServiceStatus(status, { preservePrefs });
          })
          .catch(() => {}),
        refreshDiscovered(),
        refreshTrusted(),
        tauriApi
          .getPreferences()
          .then((p) => {
            if (!active || prefsEpochRef.current !== startPrefsEpoch) return;
            prefsEpochRef.current += 1;
            latestAuthoritativePrefsRef.current = p;
            setPrefs((prev) => (prev && arePreferencesEqual(prev, p) ? prev : p));
            setPrefsVersion((v) => v + 1);
            applyDocumentTheme(p.theme);
          })
          .catch(() => {}),
      ]);
    };
    void startup();

    const timer = window.setInterval(() => {
      void refreshDiscovered();
    }, 2500);
    return () => {
      active = false;
      window.clearInterval(timer);
      for (const unlisten of unlisteners) {
        unlisten();
      }
    };
  }, [applyHostServiceStatus, refreshLocalAndPerms, refreshDiscovered, refreshTrusted]);

  // Actions
  const runHostServiceAction = useCallback(
    async (action: () => Promise<HostServiceStatusDto>, label: string) => {
      if (hostServiceBusyRef.current) return;
      hostServiceBusyRef.current = true;
      setHostServiceBusy(true);
      setHostServiceError(null);
      try {
        const prevConnected = prevDaemonConnectedRef.current;
        const actionStartPrefsEpoch = prefsEpochRef.current;
        const next = await action();
        daemonStateEpochRef.current += 1;
        prevDaemonConnectedRef.current = next.daemon_connected;
        // Update service metadata & connection state while preserving authoritative preferences
        // delivered by the ordered event path (`PREFERENCES_CHANGED_TOPIC` / `HOST_DAEMON_STATE_TOPIC`).
        applyHostServiceStatus(next, { preservePrefs: true });
        await Promise.all([refreshLocalAndPerms(), refreshTrusted(), refreshDiscovered()]);
        if (
          next.daemon_connected &&
          prevConnected !== true &&
          next.preferences === null &&
          prefsEpochRef.current === actionStartPrefsEpoch
        ) {
          const fetchPrefsEpoch = prefsEpochRef.current;
          await tauriApi
            .getPreferences()
            .then((p) => {
              if (prefsEpochRef.current !== fetchPrefsEpoch) return;
              prefsEpochRef.current += 1;
              latestAuthoritativePrefsRef.current = p;
              setPrefs((prev) => (prev && arePreferencesEqual(prev, p) ? prev : p));
              setPrefsVersion((v) => v + 1);
              applyDocumentTheme(p.theme);
            })
            .catch(() => {});
        }
      } catch (err) {
        const msg = `${label}失败：${String(err)}`;
        setHostServiceError(msg);
      } finally {
        hostServiceBusyRef.current = false;
        setHostServiceBusy(false);
      }
    },
    [applyHostServiceStatus, refreshLocalAndPerms, refreshTrusted, refreshDiscovered]
  );

  const handleStartHostService = useCallback(
    () => runHostServiceAction(() => tauriApi.startHostService(), "启动监听服务"),
    [runHostServiceAction]
  );

  const handleStopHostService = useCallback(
    () => runHostServiceAction(() => tauriApi.stopHostService(), "停止监听服务"),
    [runHostServiceAction]
  );

  const handleRestartHostService = useCallback(
    () => runHostServiceAction(() => tauriApi.restartHostService(), "重启监听服务"),
    [runHostServiceAction]
  );

  const handleInstallHostService = useCallback(
    () => runHostServiceAction(() => tauriApi.installHostService(), "注册登录自启服务"),
    [runHostServiceAction]
  );

  const handleUninstallHostService = useCallback(
    () => runHostServiceAction(() => tauriApi.uninstallHostService(), "取消登录自启服务"),
    [runHostServiceAction]
  );

  const handleToggleAccepting = async (next: boolean) => {
    try {
      await tauriApi.setAcceptingConnections(next);
      await refreshLocalAndPerms();
    } catch (err) {
      setConnectError(String(err));
    }
  };

  const handleDisconnectIncoming = async () => {
    try {
      await tauriApi.disconnectActiveHostSession();
      setActiveIncoming(null);
    } catch (err) {
      setConnectError(String(err));
    }
  };

  const handleOpenPermissionSettings = async () => {
    try {
      await tauriApi.openPermissionSettings();
    } catch (err) {
      setConnectError(String(err));
    }
  };

  const handleRecheckPermissions = useCallback(async () => {
    if (!isTauriRuntime()) return;
    try {
      const report = await tauriApi.recheckPermissions();
      setPermissions(report);
      await refreshLocalAndPerms();
    } catch (err) {
      setConnectError(String(err));
    }
  }, [refreshLocalAndPerms]);

  const handleConnectDiscovered = async (peer: DiscoveredPeerInfo) => {
    setConnectingTarget(peer.addr);
    setConnectError(null);
    try {
      await tauriApi.connectDiscoveredPeer(
        peer.device_id_prefix_hex,
        peer.addr,
        maxTextureSizeRef.current
      );
    } catch (err) {
      setConnectError(`连接「${peer.display_name}」失败：${String(err)}`);
    } finally {
      setConnectingTarget(null);
    }
  };

  const handleConnectManual = async (addr: string) => {
    setConnectingTarget(addr);
    setConnectError(null);
    try {
      await tauriApi.connectManualPeer(addr, maxTextureSizeRef.current);
    } catch (err) {
      setConnectError(`连接 ${addr} 失败：${String(err)}`);
    } finally {
      setConnectingTarget(null);
    }
  };

  const handleRevokeTrusted = async (deviceId: string) => {
    try {
      await tauriApi.revokeTrustedPeer(deviceId);
      await Promise.all([refreshTrusted(), refreshDiscovered()]);
    } catch (err) {
      setConnectError(`撤销信任失败：${String(err)}`);
    }
  };

  const handleApprovalDecision = async (requestId: number, decision: HostApprovalDecision) => {
    try {
      await tauriApi.submitHostApproval(requestId, decision);
    } finally {
      setApprovalQueue((prev) => prev.filter((r) => r.request_id !== requestId));
    }
  };

  const handleUpdatePreferences = async (next: AppPreferences) => {
    const prevTheme = prefs?.theme;
    const commitEpoch = ++prefsEpochRef.current;
    applyDocumentTheme(next.theme);
    try {
      await tauriApi.updatePreferences(next);
      if (prefsEpochRef.current === commitEpoch) {
        latestAuthoritativePrefsRef.current = next;
        setPrefs(next);
        setPrefsVersion((v) => v + 1);
      }
      await refreshLocalAndPerms();
    } catch (err) {
      if (prefsEpochRef.current === commitEpoch) {
        applyDocumentTheme(prevTheme);
      }
      throw err;
    }
  };

  const handlePatchPreferences = async (patch: PreferencesPatch): Promise<AppPreferences> => {
    const prevTheme = prefs?.theme;
    const commitEpoch = ++prefsEpochRef.current;
    if (patch.theme !== undefined) {
      applyDocumentTheme(patch.theme);
    }
    try {
      const saved = await tauriApi.patchPreferences(patch);
      let authoritative = saved;
      if (prefsEpochRef.current === commitEpoch) {
        latestAuthoritativePrefsRef.current = saved;
        setPrefs((prev) => (prev && arePreferencesEqual(prev, saved) ? prev : saved));
        setPrefsVersion((v) => v + 1);
        applyDocumentTheme(saved.theme);
      } else if (latestAuthoritativePrefsRef.current !== null) {
        authoritative = latestAuthoritativePrefsRef.current;
      }
      if (
        patch.display_name !== undefined ||
        patch.quic_port !== undefined ||
        patch.discovery_port !== undefined ||
        patch.accepting_connections !== undefined
      ) {
        void refreshLocalAndPerms();
      }
      return authoritative;
    } catch (err) {
      if (prefsEpochRef.current === commitEpoch && patch.theme !== undefined) {
        applyDocumentTheme(prevTheme);
      }
      throw err;
    }
  };

  const handleCancelTransfer = async (sessionId: string, transferId: number) => {
    try {
      await tauriApi.cancelTransfer(sessionId, transferId);
    } catch {
      // Ignore if transfer already finished
    }
  };

  const handleClearFinishedTransfers = () => {
    setTransfers((prev) => prev.filter((t) => isTransferActive(t.state)));
    setBatches([]);
  };

  const activeTransferCount = transfers.filter((t) => isTransferActive(t.state)).length;
  const currentApproval = approvalQueue[0] ?? null;

  return (
    <div className="flex h-full w-full overflow-hidden bg-[var(--sl-canvas)]">
      <Sidebar
        activeTab={activeTab}
        onSelectTab={setActiveTab}
        localInfo={localInfo}
        permissions={permissions}
        hostService={hostService}
        hostServiceBusy={hostServiceBusy}
        activeIncoming={activeIncoming}
        activeTransferCount={activeTransferCount}
        trustedCount={trustedPeers.length}
        discoveredCount={discoveredPeers.length}
        onToggleAccepting={handleToggleAccepting}
        onDisconnectIncoming={handleDisconnectIncoming}
        onStartHostService={handleStartHostService}
      />

      <main className="relative flex min-w-0 flex-1 flex-col overflow-hidden">
        <PermissionBanner
          permissions={permissions}
          osKind={localInfo?.os_kind ?? null}
          portFallback={portFallback}
          elevationNotice={elevationNotice}
          onOpenSettings={handleOpenPermissionSettings}
          onRecheckPermissions={handleRecheckPermissions}
          onDismissPortFallback={() => {
            if (portFallback) {
              dismissedPortFallbackKeyRef.current = `${portFallback.requested}:${portFallback.actual}`;
            }
            setPortFallback(null);
          }}
          onDismissElevationNotice={() => {
            if (elevationNotice) {
              dismissedElevationMsgRef.current = elevationNotice;
            }
            setElevationNotice(null);
          }}
        />

        {hostServiceError && activeTab !== "preferences" && (
          <div
            role="alert"
            className="mx-6 mt-3 flex items-center justify-between gap-3 rounded-[12px] border px-3.5 py-2 text-[12.5px]"
            style={{
              background: "var(--sl-red-soft)",
              borderColor: "rgba(255, 59, 48, 0.28)",
              color: "var(--sl-red)",
            }}
          >
            <span className="min-w-0 break-words">{hostServiceError}</span>
            <button
              type="button"
              onClick={() => setHostServiceError(null)}
              className="shrink-0 text-[12px] font-medium underline opacity-85 hover:opacity-100"
            >
              知道了
            </button>
          </div>
        )}

        <div className="min-h-0 flex-1 overflow-hidden">
          {activeTab === "devices" && (
            <DeviceListView
              peers={discoveredPeers}
              connectingTarget={connectingTarget}
              errorMessage={connectError}
              onRefresh={refreshDiscovered}
              onConnectDiscovered={handleConnectDiscovered}
              onConnectManual={handleConnectManual}
              onClearError={() => setConnectError(null)}
            />
          )}

          {activeTab === "trusted" && (
            <TrustedDevicesView
              trustedPeers={trustedPeers}
              onRevoke={handleRevokeTrusted}
            />
          )}

          {activeTab === "transfers" && (
            <TransfersView
              transfers={transfers}
              batches={batches}
              onCancelTransfer={handleCancelTransfer}
              onClearFinished={handleClearFinishedTransfers}
            />
          )}

          {activeTab === "preferences" && (
            <PreferencesView
              prefs={prefs}
              prefsVersion={prefsVersion}
              localInfo={localInfo}
              permissions={permissions}
              hostService={hostService}
              hostServiceBusy={hostServiceBusy}
              hostServiceError={hostServiceError}
              onUpdatePreferences={handleUpdatePreferences}
              onPatchPreferences={handlePatchPreferences}
              onToggleAccepting={handleToggleAccepting}
              onInstallHostService={handleInstallHostService}
              onUninstallHostService={handleUninstallHostService}
              onStartHostService={handleStartHostService}
              onStopHostService={handleStopHostService}
              onRestartHostService={handleRestartHostService}
            />
          )}
        </div>

        {/* Non-blocking trusted auto-connect toast */}
        {hostNoticeToast && (
          <div className="pointer-events-none fixed bottom-4 right-5 z-40">
            <div className="sl-hud-capsule flex items-center gap-2 px-4 py-2 text-[12.5px] font-medium text-white">
              <span
                className="h-2 w-2 rounded-full"
                style={{ backgroundColor: "var(--sl-green)" }}
              />
              <span>{hostNoticeToast}</span>
            </div>
          </div>
        )}
      </main>

      {/* Incoming Host Approval Modal Sheet */}
      {currentApproval && (
        <ApprovalSheet request={currentApproval} onDecide={handleApprovalDecision} />
      )}
    </div>
  );
}

export function App() {
  const [sessionId, setSessionId] = useState<string | null>(() =>
    parseSessionIdFromHash(window.location.hash)
  );

  useEffect(() => {
    const onHashChange = () => {
      setSessionId(parseSessionIdFromHash(window.location.hash));
    };
    window.addEventListener("hashchange", onHashChange);
    return () => window.removeEventListener("hashchange", onHashChange);
  }, []);

  // Sync theme in standalone session windows too so drawer & verify sheets match user preference
  useEffect(() => {
    if (!sessionId || !isTauriRuntime()) return;
    let active = true;
    let themeEventReceived = false;
    let unlisten: (() => void) | null = null;
    void onPreferencesChanged((p) => {
      if (!active) return;
      themeEventReceived = true;
      applyDocumentTheme(p.theme);
    }).then((fn) => {
      if (active) {
        unlisten = fn;
      } else {
        fn();
      }
    });
    void tauriApi
      .getPreferences()
      .then((p) => {
        if (active && !themeEventReceived) applyDocumentTheme(p.theme);
      })
      .catch(() => {});
    return () => {
      active = false;
      unlisten?.();
    };
  }, [sessionId]);

  if (sessionId) {
    return <RemoteSessionWindow sessionId={sessionId} />;
  }

  return <MainAppWindow />;
}

export default App;
