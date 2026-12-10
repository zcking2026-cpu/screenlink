import { useCallback, useEffect, useRef, useState } from "react";
import type { ScaleMode } from "../lib/coords";
import {
  HwVideoDecoderController,
  type DecodedHwFrameMeta,
  type WebCodecsCapabilityProbeResult,
  probeWebCodecsCapabilities,
} from "../lib/hwVideoRenderer";
import { RemoteInputController } from "../lib/inputHandler";
import {
  SLHV_MAGIC_0,
  SLHV_MAGIC_1,
  SLHV_MAGIC_2,
  SLHV_MAGIC_3,
  SLVF_MAGIC_0,
  SLVF_MAGIC_1,
  SLVF_MAGIC_2,
  SLVF_MAGIC_3,
  type SlvfPacket,
  encodePresentStats,
  encodeWsAck,
  encodeWsHwAck,
  parseSlhvPacket,
  parseSlvfPacket,
} from "../lib/slvfProtocol";
import {
  type AvcProfileSpec,
  type BatchSummary,
  type CaptureStatus,
  type ControllerSessionState,
  type CoreEvent,
  type CursorShapeEvent,
  type DisplayInfo,
  type HostCapabilities,
  type HostConfirmAction,
  type HostIdentityPrompt,
  type HostInfo,
  type HwVideoModeCap,
  type OsKind,
  type QualityMode,
  type ResolutionPreset,
  type SessionSnapshot,
  type SessionTelemetry,
  type ShortcutId,
  type TargetFps,
  type TransferProgressEvent,
  type VideoCodecKind,
  type VideoPipelineKind,
  closeCurrentWindow,
  formatCloseReason,
  formatRejectReason,
  onCoreEvent,
  onNativeDragDrop,
  onPreferencesChanged,
  setCurrentWindowTitle,
  tauriApi,
  toggleWindowFullscreen,
} from "../lib/tauriApi";
import { HwVideo2DCanvasPresenter } from "../lib/hwCanvasRenderer";
import {
  type RenderVideoFrameOptions,
  WebGl2FrameRenderer,
  probeWebGl2MaxTextureSize,
} from "../lib/webglRenderer";
import { FileTransferDrawer } from "./FileTransferDrawer";
import { HostVerifySheet } from "./HostVerifySheet";
import { AlertTriangleIcon, LockIcon, UploadIcon } from "./Icons";
import { RemoteHud } from "./RemoteHud";
import { isTransferActive } from "./TransfersView";

const CURSOR_LRU_LIMIT = 32;
const HUD_AUTOHIDE_MS = 2500;
const PRESENT_STATS_INTERVAL_MS = 500;
const GENERATION_META_LIMIT = 32;
const MAX_PENDING_TILE_PACKETS = 2;
const LOGICAL_1X_MAX_LONG_EDGE = 2560;
const CAP_1080P_MAX_LONG_EDGE = 1920;
const MIN_TEXTURE_SIZE = 256;

const DEFAULT_TELEMETRY: SessionTelemetry = {
  rtt_ms: 0,
  fps: 0,
  capture_ms: 0,
  encode_ms: 0,
  decode_ms: 0,
  present_ms: 0,
  pipeline_latency_ms: 0,
  submitted_draw_fps: 0,
  dropped_frames: 0,
  active_pipeline: "Tile",
  applied_fps: 60,
};

export interface GenerationMeta {
  active: VideoPipelineKind;
  displayId: number;
  width: number;
  height: number;
  appliedFps: number;
}

export interface NegotiatedVideoEnvelope {
  codec: VideoCodecKind | null;
  acceptedProfiles: AvcProfileSpec[];
  supportedModes: HwVideoModeCap[];
}

export interface MediaCommitCallbacks {
  applyTileToRenderer: (pkt: SlvfPacket, onDrawn: () => void) => void;
  renderVideoToRenderer: (
    frame: VideoFrame,
    width: number,
    height: number,
    onDrawn: () => void,
    opts: { generation: number; pinUntilDrawn: boolean }
  ) => void;
  releaseTileAck: (frameSeq: bigint) => void;
  retireHwDecoder: (minGeneration: number) => void;
  retireRendererDraws: (minGeneration: number) => void;
  onCommitDisplayState: (commit: {
    generation: number;
    width: number;
    height: number;
    displayId?: number;
    pipeline?: VideoPipelineKind;
    appliedFps?: number;
    advancedGeneration: boolean;
    drawnLayer: "tile" | "hw";
  }) => void;
  onPipelineMetaUpdate?: (update: {
    generation: number;
    active: VideoPipelineKind;
    displayId: number;
    appliedFps: number;
    alreadyCommittedGen: boolean;
  }) => void;
}

/**
 * Coordinates atomic generation-scoped Tile & HW H.264 display commits:
 * - Buffers newer-generation Tile `SLVF` packets (bounded to `MAX_PENDING_TILE_PACKETS`)
 *   when `VideoPipelineChanged` / `SessionSnapshot` metadata has not arrived yet so
 *   `display_id` and geometry commit atomically on draw.
 * - Releases `WS_ACK` credits immediately for any stale or superseded buffered Tile packets.
 * - Retires only strictly older (`< G`) queued draws when `VideoPipelineChanged(Tile, G)` arrives.
 * - Guards all display-metadata commits monotonically by generation and strictly gates
 *   uncommitted H.264 generations on their candidate IDR draw.
 */
export class SessionMediaCommitCoordinator {
  private readonly callbacks: MediaCommitCallbacks;
  private _committedGeneration = 0;
  private generationMeta = new Map<number, GenerationMeta>();
  private pendingTiles: SlvfPacket[] = [];

  constructor(callbacks: MediaCommitCallbacks) {
    this.callbacks = callbacks;
  }

  get committedGeneration(): number {
    return this._committedGeneration;
  }

  get pendingTileCount(): number {
    return this.pendingTiles.length;
  }

  reset(): void {
    this._committedGeneration = 0;
    this.generationMeta.clear();
    this.pendingTiles = [];
  }

  clearPendingTilesWithoutAck(): void {
    this.pendingTiles = [];
  }

  private storeGenerationMeta(generation: number, meta: GenerationMeta): void {
    this.generationMeta.set(generation, meta);
    if (this.generationMeta.size > GENERATION_META_LIMIT) {
      const oldestKey = this.generationMeta.keys().next().value;
      if (oldestKey !== undefined) {
        this.generationMeta.delete(oldestKey);
      }
    }
  }

  private discardPendingTiles(predicate: (pkt: SlvfPacket) => boolean): void {
    if (this.pendingTiles.length === 0) return;
    const kept: SlvfPacket[] = [];
    for (const pkt of this.pendingTiles) {
      if (predicate(pkt)) {
        this.callbacks.releaseTileAck(pkt.frameSeq);
      } else {
        kept.push(pkt);
      }
    }
    this.pendingTiles = kept;
  }

  private flushPendingTilesForGeneration(generation: number, meta: GenerationMeta): void {
    if (this.pendingTiles.length === 0) return;
    const ready: SlvfPacket[] = [];
    const remaining: SlvfPacket[] = [];
    for (const pkt of this.pendingTiles) {
      if (pkt.generation === generation) {
        ready.push(pkt);
      } else {
        remaining.push(pkt);
      }
    }
    this.pendingTiles = remaining;
    for (const pkt of ready) {
      this.applyTileWithCommit(pkt, meta);
    }
  }

  handleSessionSnapshotMeta(
    generation: number,
    active: VideoPipelineKind,
    displayId: number,
    appliedFps: number
  ): void {
    if (generation <= 0) return;
    if (!this.generationMeta.has(generation)) {
      const meta: GenerationMeta = {
        active,
        displayId,
        width: 0,
        height: 0,
        appliedFps,
      };
      this.storeGenerationMeta(generation, meta);
      if (active === "Tile" && generation >= this._committedGeneration) {
        this.discardPendingTiles((p) => p.generation < generation);
        this.flushPendingTilesForGeneration(generation, meta);
      }
    }
  }

  handleVideoPipelineChanged(payload: {
    generation: number;
    active: VideoPipelineKind;
    display_id: number;
    coded_width: number;
    coded_height: number;
    applied_fps: number;
  }): void {
    if (payload.generation < this._committedGeneration) {
      return;
    }

    const meta: GenerationMeta = {
      active: payload.active,
      displayId: payload.display_id,
      width: payload.coded_width,
      height: payload.coded_height,
      appliedFps: payload.applied_fps,
    };
    this.storeGenerationMeta(payload.generation, meta);

    if (payload.active === "Tile") {
      this.callbacks.retireHwDecoder(payload.generation);
      // Only retire queued draws strictly older than `payload.generation`!
      this.callbacks.retireRendererDraws(payload.generation);
      this.discardPendingTiles((p) => p.generation < payload.generation);
      this.flushPendingTilesForGeneration(payload.generation, meta);
    }

    this.callbacks.onPipelineMetaUpdate?.({
      generation: payload.generation,
      active: payload.active,
      displayId: payload.display_id,
      appliedFps: payload.applied_fps,
      alreadyCommittedGen: payload.generation === this._committedGeneration,
    });
  }

  handleSlvfPacket(pkt: SlvfPacket): void {
    if (pkt.generation < this._committedGeneration) {
      this.callbacks.releaseTileAck(pkt.frameSeq);
      return;
    }

    if (pkt.generation === this._committedGeneration) {
      this.applyTileWithCommit(pkt, this.generationMeta.get(pkt.generation));
      return;
    }

    // Newer generation Tile packet (`pkt.generation > this._committedGeneration`)
    const meta = this.generationMeta.get(pkt.generation);
    if (meta !== undefined) {
      this.discardPendingTiles((p) => p.generation < pkt.generation);
      this.flushPendingTilesForGeneration(pkt.generation, meta);
      this.applyTileWithCommit(pkt, meta);
      return;
    }

    // Matching metadata has not arrived yet: hold bounded pending Tile packets
    if (this.pendingTiles.some((p) => p.generation > pkt.generation)) {
      this.callbacks.releaseTileAck(pkt.frameSeq);
      return;
    }

    this.discardPendingTiles((p) => p.generation < pkt.generation);

    if (pkt.isFullSnapshot) {
      this.discardPendingTiles(() => true);
      this.pendingTiles.push(pkt);
      return;
    }

    while (this.pendingTiles.length >= MAX_PENDING_TILE_PACKETS) {
      const evicted = this.pendingTiles.shift();
      if (evicted) {
        this.callbacks.releaseTileAck(evicted.frameSeq);
      }
    }
    this.pendingTiles.push(pkt);
  }

  private applyTileWithCommit(pkt: SlvfPacket, resolvedMeta?: GenerationMeta): void {
    const pktGen = pkt.generation;
    const pktWidth = pkt.width;
    const pktHeight = pkt.height;
    this.callbacks.applyTileToRenderer(pkt, () => {
      // Strictly monotonic by generation: never regress display metadata to an older generation
      if (pktGen < this._committedGeneration) {
        return;
      }
      const advanced = pktGen > this._committedGeneration;
      if (advanced) {
        this._committedGeneration = pktGen;
        this.discardPendingTiles((p) => p.generation < pktGen);
        this.callbacks.retireRendererDraws(pktGen);
        const meta = this.generationMeta.get(pktGen) ?? resolvedMeta;
        this.callbacks.onCommitDisplayState({
          generation: pktGen,
          width: pktWidth,
          height: pktHeight,
          displayId: meta?.displayId,
          pipeline: meta?.active ?? "Tile",
          appliedFps: meta?.appliedFps,
          advancedGeneration: true,
          drawnLayer: "tile",
        });
      } else {
        this.callbacks.onCommitDisplayState({
          generation: pktGen,
          width: pktWidth,
          height: pktHeight,
          advancedGeneration: false,
          drawnLayer: "tile",
        });
      }
    });
  }

  handleDecodedHwFrame(
    frame: VideoFrame,
    meta: DecodedHwFrameMeta,
    onDecoderDrawn: () => void
  ): void {
    if (meta.generation < this._committedGeneration) {
      try {
        frame.close();
      } catch {
        // ignore
      }
      return;
    }

    this.callbacks.renderVideoToRenderer(
      frame,
      meta.width,
      meta.height,
      () => {
        if (meta.generation < this._committedGeneration) {
          return;
        }
        if (meta.generation > this._committedGeneration && !meta.isCandidateIdr) {
          return;
        }
        const advanced = meta.generation > this._committedGeneration;
        if (advanced) {
          this._committedGeneration = meta.generation;
          this.discardPendingTiles((p) => p.generation < meta.generation);
          this.callbacks.retireRendererDraws(meta.generation);
        }
        const genMeta = this.generationMeta.get(meta.generation);
        this.callbacks.onCommitDisplayState({
          generation: meta.generation,
          width: meta.width,
          height: meta.height,
          displayId: meta.displayId,
          pipeline: advanced ? "HwH264" : undefined,
          appliedFps: advanced ? genMeta?.appliedFps : undefined,
          advancedGeneration: advanced,
          drawnLayer: "hw",
        });
        onDecoderDrawn();
      },
      {
        generation: meta.generation,
        pinUntilDrawn: meta.isCandidateIdr,
      }
    );
  }
}

function fixedTargetFpsValue(fps: TargetFps): number | null {
  switch (fps) {
    case "Fps30":
      return 30;
    case "Fps60":
      return 60;
    case "Fps90":
      return 90;
    case "Fps120":
      return 120;
    case "Fps144":
      return 144;
    case "Fps165":
      return 165;
    case "MatchDisplay":
      return null;
  }
}

/**
 * Mirror `sl_capture::compute_target_dimensions(phys_w, phys_h, scale_factor, preset, max_tex)`
 * verbatim so live re-probing predicts the exact Host capture dimensions before negotiation.
 */
export function computeTargetDimensions(
  physW: number,
  physH: number,
  scaleFactor: number,
  preset: ResolutionPreset,
  maxTextureSize = 4096
): { width: number; height: number } {
  if (!Number.isFinite(physW) || !Number.isFinite(physH) || physW <= 0 || physH <= 0) {
    return { width: 1, height: 1 };
  }

  const safeMaxTex = Number.isFinite(maxTextureSize) ? Math.floor(maxTextureSize) : 4096;
  const maxTex = Math.min(65535, Math.max(MIN_TEXTURE_SIZE, safeMaxTex));

  let baseW: number;
  let baseH: number;
  let edgeCap: number;

  if (preset === "Logical1x") {
    const sf = Number.isFinite(scaleFactor) && scaleFactor > 1.0 ? scaleFactor : 1.0;
    baseW = Math.max(1, Math.round(physW / sf));
    baseH = Math.max(1, Math.round(physH / sf));
    edgeCap = Math.min(LOGICAL_1X_MAX_LONG_EDGE, maxTex);
  } else if (preset === "Cap1080p") {
    baseW = physW;
    baseH = physH;
    edgeCap = Math.min(CAP_1080P_MAX_LONG_EDGE, maxTex);
  } else {
    baseW = physW;
    baseH = physH;
    edgeCap = maxTex;
  }

  const longEdge = Math.max(baseW, baseH);
  let scaledW = baseW;
  let scaledH = baseH;
  if (longEdge > edgeCap) {
    const ratio = edgeCap / longEdge;
    scaledW = Math.round(baseW * ratio);
    scaledH = Math.round(baseH * ratio);
  }

  const outW = Math.min(edgeCap, Math.max(1, Math.trunc(scaledW)));
  const outH = Math.min(edgeCap, Math.max(1, Math.trunc(scaledH)));
  return { width: outW, height: outH };
}

/**
 * Mirror `sl_protocol::TargetFps::effective_hz(display_refresh_hz, None)` verbatim before any
 * previously negotiated decoder FPS ceiling is applied.
 */
export function computeEffectiveTargetFps(
  targetFps: TargetFps,
  displayRefreshHz: number | null | undefined
): number {
  const validRefresh =
    displayRefreshHz != null && Number.isFinite(displayRefreshHz) && displayRefreshHz > 0
      ? Math.floor(displayRefreshHz)
      : null;

  const fixed = fixedTargetFpsValue(targetFps);
  if (fixed === null) {
    const base = validRefresh ?? 60;
    return Math.min(240, Math.max(30, base));
  }

  if (validRefresh !== null) {
    const clampedDisplay = Math.min(240, Math.max(15, validRefresh));
    return Math.max(1, Math.min(fixed, clampedDisplay));
  }
  return Math.max(1, fixed);
}

/**
 * Compute the exact requested H.264 `(width, height, fps)` tuple matching Host's
 * `select_hw_plan` geometry (`compute_target_dimensions`, even `>= 16`, `effective_hz`).
 */
export function computeRequestedMode(
  display: DisplayInfo | undefined,
  preset: ResolutionPreset,
  targetFps: TargetFps,
  maxTextureSize = 4096
): HwVideoModeCap | null {
  if (!display || display.width_px <= 0 || display.height_px <= 0) {
    return null;
  }

  const { width, height } = computeTargetDimensions(
    display.width_px,
    display.height_px,
    display.scale_factor,
    preset,
    maxTextureSize
  );
  const evenW = Math.max(16, Math.min(65534, width & ~1));
  const evenH = Math.max(16, Math.min(65534, height & ~1));
  const requestedFps = computeEffectiveTargetFps(targetFps, display.refresh_hz);

  return {
    max_width: evenW,
    max_height: evenH,
    max_fps: Math.max(1, Math.min(65535, requestedFps)),
  };
}

export function isModeCovered(
  mode: HwVideoModeCap,
  supportedModes: readonly HwVideoModeCap[]
): boolean {
  return supportedModes.some(
    (cap) =>
      mode.max_width <= cap.max_width &&
      mode.max_height <= cap.max_height &&
      mode.max_fps <= cap.max_fps
  );
}

export interface LiveProbeCheckInput {
  hwFallbackDisabled: boolean;
  hostSupportsH264: boolean;
  negotiatedEnvelope: NegotiatedVideoEnvelope | null;
  display: DisplayInfo | undefined;
  preset: ResolutionPreset;
  targetFps: TargetFps;
  maxTextureSize: number;
}

/**
 * Determine whether a live display / preset / FPS change requires probing an uncovered mode.
 * Probes even if an earlier initial probe returned an empty envelope, while strictly
 * preserving permanent Tile fallback after a runtime decoder failure (`hwFallbackDisabled`).
 */
export function computeUncoveredLiveMode(input: LiveProbeCheckInput): HwVideoModeCap | null {
  if (input.hwFallbackDisabled || !input.hostSupportsH264) {
    return null;
  }
  const requested = computeRequestedMode(
    input.display,
    input.preset,
    input.targetFps,
    input.maxTextureSize
  );
  if (!requested) {
    return null;
  }
  const env = input.negotiatedEnvelope;
  if (env && env.codec === "H264" && isModeCovered(requested, env.supportedModes)) {
    return null;
  }
  return requested;
}

export type LiveSettingKind = "display" | "resolution" | "fps";

export interface LiveSettingsSessionContext {
  disposed: boolean;
  terminal: boolean;
  sessionSettingsHydrated: boolean;
  hwFallbackDisabled: boolean;
  hostSupportsH264: boolean;
  displays: readonly DisplayInfo[];
  maxTextureSize: number;
  requestedDisplayId: number;
  resolutionPreset: ResolutionPreset;
  targetFps: TargetFps;
}

export interface LiveSettingsCoordinatorDeps {
  getSessionContext: () => LiveSettingsSessionContext;
  probeCapabilities: (extraModes?: HwVideoModeCap[]) => Promise<WebCodecsCapabilityProbeResult>;
  negotiateVideoCodec: (
    codec: VideoCodecKind | null,
    acceptedProfiles: AvcProfileSpec[],
    supportedModes: HwVideoModeCap[]
  ) => Promise<void>;
  switchDisplay: (displayId: number) => Promise<void>;
  setResolutionPreset: (preset: ResolutionPreset) => Promise<string | null | void>;
  setTargetFps: (fps: TargetFps) => Promise<string | null | void>;
  onPersistenceWarning?: (warning: string) => void;
}

/**
 * Coordinates WebCodecs capability probing and live display/resolution/FPS changes with
 * monotonic probe tokens and per-setting request sequence guards so an older pending mode
 * probe can never publish a stale codec envelope or overwrite a newer setting selection.
 */
export class SessionLiveSettingsCoordinator {
  private readonly deps: LiveSettingsCoordinatorDeps;
  private _negotiatedEnvelope: NegotiatedVideoEnvelope | null = null;
  private probeToken = 0;
  private settingSeq: Record<LiveSettingKind, number> = {
    display: 0,
    resolution: 0,
    fps: 0,
  };

  constructor(deps: LiveSettingsCoordinatorDeps) {
    this.deps = deps;
  }

  get negotiatedEnvelope(): NegotiatedVideoEnvelope | null {
    return this._negotiatedEnvelope;
  }

  invalidateProbes(): void {
    this.probeToken += 1;
  }

  markHwFallbackDisabled(): void {
    this.probeToken += 1;
    this._negotiatedEnvelope = {
      codec: null,
      acceptedProfiles: [],
      supportedModes: [],
    };
  }

  reset(): void {
    this.probeToken += 1;
    this.settingSeq.display += 1;
    this.settingSeq.resolution += 1;
    this.settingSeq.fps += 1;
    this._negotiatedEnvelope = null;
  }

  async negotiateEnvelope(extraModes?: HwVideoModeCap[]): Promise<void> {
    const ctx = this.deps.getSessionContext();
    if (
      !ctx.sessionSettingsHydrated ||
      ctx.disposed ||
      ctx.terminal ||
      ctx.hwFallbackDisabled ||
      !ctx.hostSupportsH264
    ) {
      return;
    }

    const token = ++this.probeToken;
    try {
      const probe = await this.deps.probeCapabilities(extraModes);
      const afterCtx = this.deps.getSessionContext();
      if (
        !afterCtx.sessionSettingsHydrated ||
        afterCtx.disposed ||
        afterCtx.terminal ||
        afterCtx.hwFallbackDisabled ||
        token !== this.probeToken
      ) {
        return;
      }
      if (
        probe.supported &&
        probe.acceptedProfiles.length > 0 &&
        probe.supportedModes.length > 0
      ) {
        await this.deps.negotiateVideoCodec(
          "H264",
          probe.acceptedProfiles,
          probe.supportedModes
        );
        const postCtx = this.deps.getSessionContext();
        if (
          !postCtx.sessionSettingsHydrated ||
          postCtx.disposed ||
          postCtx.terminal ||
          postCtx.hwFallbackDisabled ||
          token !== this.probeToken
        ) {
          return;
        }
        // Always rebuild the advertised envelope cleanly from the confirmed (profile, mode) matrix
        this._negotiatedEnvelope = {
          codec: "H264",
          acceptedProfiles: probe.acceptedProfiles,
          supportedModes: probe.supportedModes,
        };
      } else {
        this._negotiatedEnvelope = {
          codec: null,
          acceptedProfiles: [],
          supportedModes: [],
        };
      }
    } catch (err) {
      console.warn("Failed to probe/negotiate WebCodecs H.264 capability envelope:", err);
    }
  }

  async ensureModeNegotiatedBeforeLiveChange(
    displayId: number,
    preset: ResolutionPreset,
    fps: TargetFps
  ): Promise<void> {
    const ctx = this.deps.getSessionContext();
    if (!ctx.sessionSettingsHydrated) {
      return;
    }
    const targetDisplay = ctx.displays.find((d) => d.id === displayId) ?? ctx.displays[0];
    const uncovered = computeUncoveredLiveMode({
      hwFallbackDisabled: ctx.hwFallbackDisabled,
      hostSupportsH264: ctx.hostSupportsH264,
      negotiatedEnvelope: this._negotiatedEnvelope,
      display: targetDisplay,
      preset,
      targetFps: fps,
      maxTextureSize: ctx.maxTextureSize,
    });
    if (!uncovered) {
      // Invalidate any older in-flight probe so it cannot resolve later and publish an envelope
      // for a superseded setting selection.
      this.probeToken += 1;
      return;
    }
    await this.negotiateEnvelope([uncovered]);
  }

  async applySwitchDisplay(displayId: number): Promise<boolean> {
    const ctx = this.deps.getSessionContext();
    if (!ctx.sessionSettingsHydrated || ctx.disposed || ctx.terminal) {
      return false;
    }
    const reqSeq = ++this.settingSeq.display;
    await this.ensureModeNegotiatedBeforeLiveChange(
      displayId,
      ctx.resolutionPreset,
      ctx.targetFps
    );
    const afterCtx = this.deps.getSessionContext();
    if (
      !afterCtx.sessionSettingsHydrated ||
      afterCtx.disposed ||
      afterCtx.terminal ||
      reqSeq !== this.settingSeq.display
    ) {
      return false;
    }
    await this.deps.switchDisplay(displayId);
    return true;
  }

  async applyResolutionPreset(preset: ResolutionPreset): Promise<boolean> {
    const ctx = this.deps.getSessionContext();
    if (!ctx.sessionSettingsHydrated || ctx.disposed || ctx.terminal) {
      return false;
    }
    const reqSeq = ++this.settingSeq.resolution;
    await this.ensureModeNegotiatedBeforeLiveChange(
      ctx.requestedDisplayId,
      preset,
      ctx.targetFps
    );
    const afterCtx = this.deps.getSessionContext();
    if (
      !afterCtx.sessionSettingsHydrated ||
      afterCtx.disposed ||
      afterCtx.terminal ||
      reqSeq !== this.settingSeq.resolution
    ) {
      return false;
    }
    const warning = await this.deps.setResolutionPreset(preset);
    if (typeof warning === "string" && warning.trim().length > 0) {
      this.deps.onPersistenceWarning?.(warning);
    }
    return true;
  }

  async applyTargetFps(fps: TargetFps): Promise<boolean> {
    const ctx = this.deps.getSessionContext();
    if (!ctx.sessionSettingsHydrated || ctx.disposed || ctx.terminal) {
      return false;
    }
    const reqSeq = ++this.settingSeq.fps;
    await this.ensureModeNegotiatedBeforeLiveChange(
      ctx.requestedDisplayId,
      ctx.resolutionPreset,
      fps
    );
    const afterCtx = this.deps.getSessionContext();
    if (
      !afterCtx.sessionSettingsHydrated ||
      afterCtx.disposed ||
      afterCtx.terminal ||
      reqSeq !== this.settingSeq.fps
    ) {
      return false;
    }
    const warning = await this.deps.setTargetFps(fps);
    if (typeof warning === "string" && warning.trim().length > 0) {
      this.deps.onPersistenceWarning?.(warning);
    }
    return true;
  }
}

export class OrderedLiveControlTracker<T> {
  private _confirmed: T;
  private seq = 0;
  private confirmedSeq = 0;
  private pending = new Set<number>();

  constructor(initial: T) {
    this._confirmed = initial;
  }

  get confirmed(): T {
    return this._confirmed;
  }

  seed(value: T): void {
    this.seq += 1;
    this.confirmedSeq = this.seq;
    this._confirmed = value;
    this.pending.clear();
  }

  begin(): number {
    this.seq += 1;
    this.pending.add(this.seq);
    return this.seq;
  }

  private hasNewerPending(seq: number): boolean {
    for (const pendingSeq of this.pending) {
      if (pendingSeq > seq) {
        return true;
      }
    }
    return false;
  }

  succeed(seq: number, value: T): { shouldApply: boolean; value: T } {
    this.pending.delete(seq);
    if (seq > this.confirmedSeq) {
      this.confirmedSeq = seq;
      this._confirmed = value;
    }
    return {
      shouldApply: !this.hasNewerPending(seq),
      value: this._confirmed,
    };
  }

  skip(seq: number): { shouldApply: boolean; value: T } {
    this.pending.delete(seq);
    return {
      shouldApply: this.pending.size === 0,
      value: this._confirmed,
    };
  }

  fail(seq: number): { shouldApply: boolean; value: T } {
    this.pending.delete(seq);
    return {
      shouldApply: !this.hasNewerPending(seq),
      value: this._confirmed,
    };
  }
}

function collectDisplayExtraModes(
  displays: readonly DisplayInfo[],
  preset: ResolutionPreset,
  fps: TargetFps,
  maxTextureSize: number,
  activeDisplayId?: number
): HwVideoModeCap[] {
  const ordered = [...displays].sort((a, b) => {
    if (activeDisplayId !== undefined) {
      if (a.id === activeDisplayId && b.id !== activeDisplayId) return -1;
      if (b.id === activeDisplayId && a.id !== activeDisplayId) return 1;
    }
    if (a.is_primary !== b.is_primary) return a.is_primary ? -1 : 1;
    return 0;
  });

  const extras: HwVideoModeCap[] = [];
  for (const d of ordered) {
    const requested = computeRequestedMode(d, preset, fps, maxTextureSize);
    if (requested) extras.push(requested);
    const nativeMode = computeRequestedMode(d, "Native", "MatchDisplay", maxTextureSize);
    if (nativeMode) extras.push(nativeMode);
  }
  return extras;
}

export interface Hw2dDrawFallbackHandoff {
  frame: VideoFrame;
  width: number;
  height: number;
  onDrawn?: () => void;
  opts?: RenderVideoFrameOptions;
  clearActiveHwPresenter: () => void;
  disposeFailedPresenter: () => void;
  fallbackRenderVideoFrame:
    | ((
        frame: VideoFrame,
        width: number,
        height: number,
        onDrawn?: () => void,
        opts?: RenderVideoFrameOptions
      ) => void)
    | null;
  hideHwCanvasImmediately: () => void;
}

/**
 * Handles a runtime 2D Canvas `drawImage(VideoFrame)` failure without prematurely hiding the
 * last committed 2D bitmap: keeps the 2D canvas visible until WebGL2's accepted replacement draw
 * commits and switches the active layer atomically.
 */
export function handoffFailedHw2dDrawToWebGl(handoff: Hw2dDrawFallbackHandoff): void {
  handoff.clearActiveHwPresenter();
  handoff.disposeFailedPresenter();
  if (handoff.fallbackRenderVideoFrame) {
    handoff.fallbackRenderVideoFrame(
      handoff.frame,
      handoff.width,
      handoff.height,
      handoff.onDrawn,
      handoff.opts
    );
    return;
  }
  handoff.hideHwCanvasImmediately();
  try {
    handoff.frame.close();
  } catch {
    // ignore close errors on fallback cleanup
  }
}

export function shouldShowHw2dCanvas(
  drawnLayer: "tile" | "hw",
  hwPresenterReady: boolean
): boolean {
  return drawnLayer === "hw" && hwPresenterReady;
}

function isTerminalState(
  state: ControllerSessionState
): state is Extract<ControllerSessionState, object> {
  return typeof state === "object" && ("Rejected" in state || "Closed" in state);
}

function buildCursorCssValue(cursor: CursorShapeEvent): string | null {
  if (!cursor.visible) return "none";
  if (
    cursor.width === 0 ||
    cursor.height === 0 ||
    cursor.rgba.length < cursor.width * cursor.height * 4
  ) {
    return null;
  }
  if (typeof document === "undefined") return null;
  try {
    const offscreen = document.createElement("canvas");
    offscreen.width = cursor.width;
    offscreen.height = cursor.height;
    const ctx = offscreen.getContext("2d");
    if (!ctx) return null;
    const imgData = new ImageData(
      new Uint8ClampedArray(cursor.rgba),
      cursor.width,
      cursor.height
    );
    ctx.putImageData(imgData, 0, 0);
    const dataUrl = offscreen.toDataURL("image/png");
    const hx = Math.min(cursor.width - 1, Math.max(0, cursor.hotspot_x));
    const hy = Math.min(cursor.height - 1, Math.max(0, cursor.hotspot_y));
    return `url("${dataUrl}") ${hx} ${hy}, auto`;
  } catch {
    return null;
  }
}

export function normalizeScaleMode(raw: string | undefined): ScaleMode {
  return raw?.toLowerCase() === "actual" ? "actual" : "fit";
}

interface RemoteSessionWindowProps {
  sessionId: string;
}

export function RemoteSessionWindow({ sessionId }: RemoteSessionWindowProps) {
  const [sessionState, setSessionState] = useState<ControllerSessionState>("Connecting");
  const [localOs, setLocalOs] = useState<OsKind | null>(null);
  const [hostInfo, setHostInfo] = useState<HostInfo | null>(null);
  const [capabilities, setCapabilities] = useState<HostCapabilities | null>(null);
  const [displays, setDisplays] = useState<DisplayInfo[]>([]);
  const [activeDisplayId, setActiveDisplayId] = useState<number>(0);
  const [identityPrompt, setIdentityPrompt] = useState<HostIdentityPrompt | null>(null);
  const [captureStatus, setCaptureStatus] = useState<CaptureStatus>("Active");
  const [telemetry, setTelemetry] = useState<SessionTelemetry>(DEFAULT_TELEMETRY);
  const [clipboardEnabled, setClipboardEnabled] = useState<boolean>(true);
  const [qualityMode, setQualityMode] = useState<QualityMode>("Auto");
  const [resolutionPreset, setResolutionPreset] = useState<ResolutionPreset>("Logical1x");
  const [targetFps, setTargetFps] = useState<TargetFps>("Fps60");
  const [sessionSettingsHydrated, setSessionSettingsHydrated] = useState<boolean>(false);
  const [activePipeline, setActivePipeline] = useState<VideoPipelineKind>("Tile");
  const [appliedFps, setAppliedFps] = useState<number>(60);
  const [hwDecodeAccel, setHwDecodeAccel] = useState<HardwareAcceleration | null>(null);
  const [scaleMode, setScaleMode] = useState<ScaleMode>("fit");
  const [mapCmdToCtrlPref, setMapCmdToCtrlPref] = useState<boolean>(true);
  const [defaultReceiveDir, setDefaultReceiveDir] = useState<string>("");

  const [frameSize, setFrameSize] = useState<{ width: number; height: number }>({
    width: 0,
    height: 0,
  });
  const [hasFirstFrame, setHasFirstFrame] = useState<boolean>(false);
  const [cursorCss, setCursorCss] = useState<string>("default");
  const [hudVisible, setHudVisible] = useState<boolean>(true);
  const [hudPinned, setHudPinned] = useState<boolean>(false);
  const [hudHovering, setHudHovering] = useState<boolean>(false);
  const [drawerOpen, setDrawerOpen] = useState<boolean>(false);
  const [isFullscreen, setIsFullscreen] = useState<boolean>(false);
  const [dragOver, setDragOver] = useState<boolean>(false);
  const [transfers, setTransfers] = useState<TransferProgressEvent[]>([]);
  const [batches, setBatches] = useState<BatchSummary[]>([]);
  const [downloadError, setDownloadError] = useState<string | null>(null);
  const [actionToast, setActionToast] = useState<string | null>(null);
  const [bridgeError, setBridgeError] = useState<string | null>(null);
  const [webglError, setWebglError] = useState<string | null>(null);

  const viewportRef = useRef<HTMLDivElement | null>(null);
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const hwCanvasRef = useRef<HTMLCanvasElement | null>(null);
  const imeRef = useRef<HTMLTextAreaElement | null>(null);
  const rendererRef = useRef<WebGl2FrameRenderer | null>(null);
  const hwPresenterRef = useRef<HwVideo2DCanvasPresenter | null>(null);
  const hwDecoderRef = useRef<HwVideoDecoderController | null>(null);
  const inputRef = useRef<RemoteInputController | null>(null);
  const wsRef = useRef<WebSocket | null>(null);
  const connectEpochRef = useRef<number>(0);
  const reconnectAttemptRef = useRef<number>(0);
  const reconnectTimerRef = useRef<number | null>(null);
  const hudTimerRef = useRef<number | null>(null);
  const cursorCacheRef = useRef<Map<string, string>>(new Map());
  const sessionStateRef = useRef<ControllerSessionState>("Connecting");
  const lastFrameGenRef = useRef<number>(0);
  const lastFrameSeqRef = useRef<bigint>(0n);
  const mediaCoordinatorRef = useRef<SessionMediaCommitCoordinator | null>(null);
  const maxTextureSizeRef = useRef<number>(4096);
  const capabilitiesRef = useRef<HostCapabilities | null>(null);
  const displaysRef = useRef<DisplayInfo[]>([]);
  const requestedDisplayIdRef = useRef<number>(0);
  const resolutionPresetRef = useRef<ResolutionPreset>("Logical1x");
  const targetFpsRef = useRef<TargetFps>("Fps60");
  const sessionSettingsHydratedRef = useRef<boolean>(false);
  const qualityTrackerRef = useRef(new OrderedLiveControlTracker<QualityMode>("Auto"));
  const resolutionTrackerRef = useRef(new OrderedLiveControlTracker<ResolutionPreset>("Logical1x"));
  const targetFpsTrackerRef = useRef(new OrderedLiveControlTracker<TargetFps>("Fps60"));
  const clipboardTrackerRef = useRef(new OrderedLiveControlTracker<boolean>(true));
  const liveSettingsCoordinatorRef = useRef<SessionLiveSettingsCoordinator | null>(null);
  const initialHwProbeStartedRef = useRef<boolean>(false);
  const hwFallbackDisabledRef = useRef<boolean>(false);
  const disposedRef = useRef<boolean>(false);
  const prefsEventSeqRef = useRef<number>(0);
  const confirmedScaleModeRef = useRef<ScaleMode>("fit");
  const scaleActionSeqRef = useRef<number>(0);
  const confirmedScaleActionSeqRef = useRef<number>(0);
  const pendingScaleActionSeqRef = useRef<number | null>(null);
  const pendingScaleIntentRef = useRef<ScaleMode | null>(null);
  const confirmedHudPinnedRef = useRef<boolean>(false);
  const hudPinnedActionSeqRef = useRef<number>(0);
  const confirmedHudPinnedActionSeqRef = useRef<number>(0);
  const pendingHudPinnedActionSeqRef = useRef<number | null>(null);
  const pendingHudPinnedIntentRef = useRef<boolean | null>(null);

  sessionStateRef.current = sessionState;
  capabilitiesRef.current = capabilities;
  displaysRef.current = displays;
  resolutionPresetRef.current = resolutionPreset;
  targetFpsRef.current = targetFps;

  const isSessionTerminal = isTerminalState(sessionState);
  const isSessionActive = sessionState === "Active";

  // Only swap Cmd <-> Ctrl across macOS <-> non-macOS peers (never Windows->Windows, macOS->macOS, etc.)
  const effectiveSwapCmdCtrl =
    mapCmdToCtrlPref &&
    localOs !== null &&
    hostInfo !== null &&
    (localOs === "MacOS") !== (hostInfo.os_kind === "MacOS");

  const showToast = useCallback((msg: string) => {
    setActionToast(msg);
    window.setTimeout(() => {
      setActionToast((prev) => (prev === msg ? null : prev));
    }, 2400);
  }, []);

  const clearReconnectTimer = useCallback(() => {
    if (reconnectTimerRef.current !== null) {
      window.clearTimeout(reconnectTimerRef.current);
      reconnectTimerRef.current = null;
    }
  }, []);

  const teardownWs = useCallback(() => {
    const prev = wsRef.current;
    wsRef.current = null;
    if (prev) {
      prev.onopen = null;
      prev.onmessage = null;
      prev.onerror = null;
      prev.onclose = null;
      try {
        prev.close();
      } catch {
        // Ignore close errors on stale sockets
      }
    }
    hwDecoderRef.current?.resetForReconnect();
    mediaCoordinatorRef.current?.clearPendingTilesWithoutAck();
    rendererRef.current?.retireQueuedDraws();
    hwPresenterRef.current?.retireQueuedDraws();
  }, []);

  const enterTerminalState = useCallback(
    (nextState: ControllerSessionState) => {
      sessionStateRef.current = nextState;
      connectEpochRef.current += 1;
      liveSettingsCoordinatorRef.current?.invalidateProbes();
      clearReconnectTimer();
      teardownWs();
      mediaCoordinatorRef.current?.reset();
      mediaCoordinatorRef.current = null;
      hwDecoderRef.current?.dispose();
      hwDecoderRef.current = null;
      setIdentityPrompt(null);
      setSessionState(nextState);
    },
    [clearReconnectTimer, teardownWs]
  );

  const applyCursorEvent = useCallback((cursor: CursorShapeEvent) => {
    if (!cursor.visible) {
      setCursorCss("none");
      return;
    }
    const cache = cursorCacheRef.current;
    const cached = cache.get(cursor.shape_hash_hex);
    if (cached) {
      cache.delete(cursor.shape_hash_hex);
      cache.set(cursor.shape_hash_hex, cached);
      setCursorCss(cached);
      return;
    }
    const cssVal = buildCursorCssValue(cursor);
    if (cssVal) {
      if (cache.size >= CURSOR_LRU_LIMIT) {
        const oldestKey = cache.keys().next().value;
        if (oldestKey !== undefined) {
          cache.delete(oldestKey);
        }
      }
      cache.set(cursor.shape_hash_hex, cssVal);
      setCursorCss(cssVal);
    } else {
      setCursorCss("default");
    }
  }, []);

  const sendBinaryPacket = useCallback((bytes: Uint8Array) => {
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(bytes);
    }
  }, []);

  const negotiateHwVideoEnvelope = useCallback(async (extraModes?: HwVideoModeCap[]) => {
    await liveSettingsCoordinatorRef.current?.negotiateEnvelope(extraModes);
  }, []);

  // --- HUD auto-hide timer (2.5s inactivity) ---
  const bumpHudVisibility = useCallback(() => {
    setHudVisible(true);
    if (hudTimerRef.current !== null) {
      window.clearTimeout(hudTimerRef.current);
      hudTimerRef.current = null;
    }
    hudTimerRef.current = window.setTimeout(() => {
      setHudVisible(false);
    }, HUD_AUTOHIDE_MS);
  }, []);

  useEffect(() => {
    if (hudPinned || hudHovering || !isSessionActive) {
      setHudVisible(true);
      if (hudTimerRef.current !== null) {
        window.clearTimeout(hudTimerRef.current);
        hudTimerRef.current = null;
      }
      return;
    }
    bumpHudVisibility();
    return () => {
      if (hudTimerRef.current !== null) {
        window.clearTimeout(hudTimerRef.current);
        hudTimerRef.current = null;
      }
    };
  }, [hudPinned, hudHovering, isSessionActive, bumpHudVisibility]);

  // --- Authenticated Localhost Binary WebSocket Bridge (epoch-guarded, StrictMode-safe) ---
  const connectBridge = useCallback(
    async (attempt = 0) => {
      if (disposedRef.current || isTerminalState(sessionStateRef.current)) {
        return;
      }

      const epoch = ++connectEpochRef.current;
      reconnectAttemptRef.current = attempt;
      clearReconnectTimer();
      teardownWs();

      try {
        const info = await tauriApi.getSessionBridgeInfo(sessionId);
        if (
          disposedRef.current ||
          epoch !== connectEpochRef.current ||
          isTerminalState(sessionStateRef.current)
        ) {
          return;
        }

        // Pass single-use 256-bit token via subprotocol (keeps secret out of URL logs)
        const ws = new WebSocket(info.ws_url, [`screenlink.token.${info.ws_token}`]);
        ws.binaryType = "arraybuffer";
        wsRef.current = ws;

        ws.onopen = () => {
          if (disposedRef.current || epoch !== connectEpochRef.current || wsRef.current !== ws) {
            return;
          }
          reconnectAttemptRef.current = 0;
          setBridgeError(null);
        };

        ws.onmessage = (ev: MessageEvent) => {
          if (disposedRef.current || epoch !== connectEpochRef.current || wsRef.current !== ws) {
            return;
          }
          if (!(ev.data instanceof ArrayBuffer)) return;
          const bytes = new Uint8Array(ev.data);
          if (bytes.byteLength < 4) return;

          const isSlvf =
            bytes[0] === SLVF_MAGIC_0 &&
            bytes[1] === SLVF_MAGIC_1 &&
            bytes[2] === SLVF_MAGIC_2 &&
            bytes[3] === SLVF_MAGIC_3;
          const isSlhv =
            bytes[0] === SLHV_MAGIC_0 &&
            bytes[1] === SLHV_MAGIC_1 &&
            bytes[2] === SLHV_MAGIC_2 &&
            bytes[3] === SLHV_MAGIC_3;

          if (isSlvf) {
            try {
              const pkt = parseSlvfPacket(bytes);
              const isFreshFrame =
                pkt.generation > lastFrameGenRef.current ||
                (pkt.generation === lastFrameGenRef.current &&
                  pkt.frameSeq > lastFrameSeqRef.current);
              if (isFreshFrame) {
                lastFrameGenRef.current = pkt.generation;
                lastFrameSeqRef.current = pkt.frameSeq;
                // Only clear UAC SecureDesktopPaused / Recovering when a genuinely newer frame arrives
                setCaptureStatus((prev) => (prev !== "Active" ? "Active" : prev));
              }
              const coordinator = mediaCoordinatorRef.current;
              if (coordinator !== null) {
                coordinator.handleSlvfPacket(pkt);
              } else {
                // Keep WS credit flow alive without falsely marking first frame rendered
                sendBinaryPacket(encodeWsAck(pkt.frameSeq));
              }
            } catch (err) {
              console.warn("Failed to parse SLVF packet:", err);
            }
            return;
          }

          if (isSlhv) {
            try {
              const pkt = parseSlhvPacket(bytes);
              const isFreshFrame =
                pkt.generation > lastFrameGenRef.current ||
                (pkt.generation === lastFrameGenRef.current &&
                  pkt.frameSeq > lastFrameSeqRef.current);
              if (isFreshFrame) {
                lastFrameGenRef.current = pkt.generation;
                lastFrameSeqRef.current = pkt.frameSeq;
                setCaptureStatus((prev) => (prev !== "Active" ? "Active" : prev));
              }
              hwDecoderRef.current?.handleSlhvPacket(pkt);
            } catch (err) {
              console.warn("Failed to parse SLHV packet:", err);
            }
            return;
          }

          console.warn(
            "Unknown binary bridge frame magic:",
            bytes[0],
            bytes[1],
            bytes[2],
            bytes[3]
          );
        };

        ws.onerror = () => {
          // Handled cleanly in onclose
        };

        ws.onclose = () => {
          if (wsRef.current !== ws || epoch !== connectEpochRef.current || disposedRef.current) {
            return;
          }
          wsRef.current = null;
          hwDecoderRef.current?.resetForReconnect();
          mediaCoordinatorRef.current?.clearPendingTilesWithoutAck();
          rendererRef.current?.retireQueuedDraws();
          hwPresenterRef.current?.retireQueuedDraws();
          if (isTerminalState(sessionStateRef.current)) {
            return;
          }
          const nextAttempt = reconnectAttemptRef.current + 1;
          reconnectAttemptRef.current = nextAttempt;
          const delayMs = Math.min(2000, 250 * Math.pow(2, nextAttempt - 1));
          reconnectTimerRef.current = window.setTimeout(() => {
            void connectBridge(nextAttempt);
          }, delayMs);
        };
      } catch (err) {
        if (
          disposedRef.current ||
          epoch !== connectEpochRef.current ||
          isTerminalState(sessionStateRef.current)
        ) {
          return;
        }
        setBridgeError(String(err));
        if (attempt < 5) {
          const nextAttempt = attempt + 1;
          const delayMs = Math.min(2000, 300 * nextAttempt);
          reconnectTimerRef.current = window.setTimeout(() => {
            void connectBridge(nextAttempt);
          }, delayMs);
        }
      }
    },
    [sessionId, clearReconnectTimer, teardownWs, sendBinaryPacket]
  );

  // --- Mount: WebGL2 renderer + WebCodecs HW Decoder + Hybrid Input Controller + Immediate WS Bridge ---
  useEffect(() => {
    disposedRef.current = false;
    lastFrameGenRef.current = 0;
    lastFrameSeqRef.current = 0n;
    initialHwProbeStartedRef.current = false;
    hwFallbackDisabledRef.current = false;

    const liveSettingsCoordinator = new SessionLiveSettingsCoordinator({
      getSessionContext: () => ({
        disposed: disposedRef.current,
        terminal: isTerminalState(sessionStateRef.current),
        sessionSettingsHydrated: sessionSettingsHydratedRef.current,
        hwFallbackDisabled: hwFallbackDisabledRef.current,
        hostSupportsH264: Boolean(capabilitiesRef.current?.supported_hw_codecs?.includes("H264")),
        displays: displaysRef.current,
        maxTextureSize: rendererRef.current?.maxTextureSizeLimit ?? maxTextureSizeRef.current,
        requestedDisplayId: requestedDisplayIdRef.current,
        resolutionPreset: resolutionPresetRef.current,
        targetFps: targetFpsRef.current,
      }),
      probeCapabilities: probeWebCodecsCapabilities,
      negotiateVideoCodec: (codec, acceptedProfiles, supportedModes) =>
        tauriApi.negotiateVideoCodec(sessionId, codec, acceptedProfiles, supportedModes),
      switchDisplay: (displayId) => tauriApi.switchDisplay(sessionId, displayId),
      setResolutionPreset: (preset) => tauriApi.setResolutionPreset(sessionId, preset),
      setTargetFps: (fps) => tauriApi.setTargetFps(sessionId, fps),
      onPersistenceWarning: (warning) => {
        showToast(`已应用于当前会话，但保存默认设置失败：${warning}`);
      },
    });
    liveSettingsCoordinatorRef.current = liveSettingsCoordinator;

    const canvas = canvasRef.current;
    const hwCanvas = hwCanvasRef.current;
    const ime = imeRef.current;
    const viewport = viewportRef.current;

    const setHwCanvasVisible = (visible: boolean) => {
      const el = hwCanvasRef.current;
      if (!el) return;
      el.style.opacity = visible ? "1" : "0";
      el.style.visibility = visible ? "visible" : "hidden";
    };
    setHwCanvasVisible(false);

    if (canvas) {
      try {
        const renderer = new WebGl2FrameRenderer(canvas, {
          onFramePresented: (frameSeq) => {
            sendBinaryPacket(encodeWsAck(frameSeq));
          },
          onContextLost: () => {
            showToast("显卡渲染上下文临时中断，正在恢复…");
          },
          onContextRestored: () => {
            showToast("渲染上下文已恢复，正在刷新完整画面");
            void connectBridge(0);
          },
        });
        rendererRef.current = renderer;
        maxTextureSizeRef.current = renderer.maxTextureSizeLimit;
        setWebglError(null);
        if (viewport) {
          const r = viewport.getBoundingClientRect();
          renderer.resize(r.width, r.height, window.devicePixelRatio || 1);
        }
      } catch (err) {
        rendererRef.current = null;
        maxTextureSizeRef.current = probeWebGl2MaxTextureSize();
        setWebglError(`WebGL2 初始化失败，无法渲染远程画面：${String(err)}`);
      }
    } else {
      maxTextureSizeRef.current = probeWebGl2MaxTextureSize();
    }

    if (hwCanvas) {
      try {
        const hwPresenter = new HwVideo2DCanvasPresenter(
          hwCanvas,
          {
            onDrawError: (frame, width, height, onDrawn, opts, err) => {
              console.warn(
                "2D hardware canvas drawImage failed, falling back to WebGL2 presenter:",
                err
              );
              const renderer = rendererRef.current;
              handoffFailedHw2dDrawToWebGl({
                frame,
                width,
                height,
                onDrawn,
                opts,
                clearActiveHwPresenter: () => {
                  if (hwPresenterRef.current === hwPresenter) {
                    hwPresenterRef.current = null;
                  }
                },
                disposeFailedPresenter: () => {
                  hwPresenter.dispose();
                },
                fallbackRenderVideoFrame: renderer
                  ? (f, w, h, cb, o) => renderer.renderVideoFrame(f, w, h, cb, o)
                  : null,
                hideHwCanvasImmediately: () => {
                  setHwCanvasVisible(false);
                },
              });
            },
          },
          maxTextureSizeRef.current
        );
        hwPresenterRef.current = hwPresenter;
        if (viewport) {
          const r = viewport.getBoundingClientRect();
          hwPresenter.resize(r.width, r.height, window.devicePixelRatio || 1);
        }
      } catch {
        // Gracefully fall back to WebGl2FrameRenderer.renderVideoFrame when 2D canvas is unavailable
        hwPresenterRef.current = null;
      }
    }

    const coordinator = new SessionMediaCommitCoordinator({
      applyTileToRenderer: (pkt, onDrawn) => {
        const renderer = rendererRef.current;
        if (renderer !== null) {
          renderer.applySlvfPacket(pkt, onDrawn);
        } else {
          sendBinaryPacket(encodeWsAck(pkt.frameSeq));
        }
      },
      renderVideoToRenderer: (frame, width, height, onDrawn, opts) => {
        const hwPresenter = hwPresenterRef.current;
        if (hwPresenter && hwPresenter.isReady) {
          hwPresenter.renderVideoFrame(frame, width, height, onDrawn, opts);
          return;
        }
        const renderer = rendererRef.current;
        if (!renderer) {
          try {
            frame.close();
          } catch {
            // ignore
          }
          return;
        }
        renderer.renderVideoFrame(frame, width, height, onDrawn, opts);
      },
      releaseTileAck: (frameSeq) => {
        sendBinaryPacket(encodeWsAck(frameSeq));
      },
      retireHwDecoder: (minGeneration) => {
        hwDecoderRef.current?.retireGeneration(minGeneration);
      },
      retireRendererDraws: (minGeneration) => {
        rendererRef.current?.retireQueuedDraws(minGeneration);
        hwPresenterRef.current?.retireQueuedDraws(minGeneration);
      },
      onCommitDisplayState: (commit) => {
        setHwCanvasVisible(
          shouldShowHw2dCanvas(commit.drawnLayer, Boolean(hwPresenterRef.current?.isReady))
        );
        setHasFirstFrame(true);
        setFrameSize((prev) =>
          prev.width === commit.width && prev.height === commit.height
            ? prev
            : { width: commit.width, height: commit.height }
        );
        if (commit.displayId !== undefined) {
          const nextDisplayId = commit.displayId;
          setActiveDisplayId((prev) => (prev === nextDisplayId ? prev : nextDisplayId));
        }
        if (commit.pipeline !== undefined) {
          setActivePipeline(commit.pipeline);
          if (commit.pipeline === "HwH264") {
            setHwDecodeAccel(hwDecoderRef.current?.getActiveHardwareAcceleration() ?? null);
          } else {
            setHwDecodeAccel(null);
          }
        }
        if (commit.appliedFps !== undefined) {
          setAppliedFps(commit.appliedFps);
        }
      },
      onPipelineMetaUpdate: (update) => {
        setAppliedFps(update.appliedFps);
        if (update.alreadyCommittedGen && update.active === "Tile") {
          setActivePipeline("Tile");
          setHwDecodeAccel(null);
          setActiveDisplayId((prev) => (prev === update.displayId ? prev : update.displayId));
        }
      },
    });
    mediaCoordinatorRef.current = coordinator;

    const hwDecoder = new HwVideoDecoderController({
      onDecodedFrame: (frame, meta, onDrawn) => {
        coordinator.handleDecodedHwFrame(frame, meta, onDrawn);
      },
      onHwAck: (generation, frameSeq) => {
        sendBinaryPacket(encodeWsHwAck(generation, frameSeq));
      },
      onFallbackToTile: (reason) => {
        console.warn("WebCodecs H.264 decoder error, falling back to Tile:", reason);
        hwFallbackDisabledRef.current = true;
        liveSettingsCoordinatorRef.current?.markHwFallbackDisabled();
        void tauriApi.negotiateVideoCodec(sessionId, null, [], []).catch(() => {});
      },
    });
    hwDecoderRef.current = hwDecoder;

    if (canvas && ime) {
      const controller = new RemoteInputController({
        displayId: 0,
        frameWidth: 0,
        frameHeight: 0,
        scaleMode: "fit",
        swapCmdCtrl: false,
        enabled: false,
        sendPacket: sendBinaryPacket,
        onPointerActivity: (_x, y) => {
          if (y <= 52) {
            bumpHudVisibility();
          }
        },
      });
      controller.attach(window, canvas, ime);
      inputRef.current = controller;
    }

    // Periodically report merged Tile + HW 2D presentation stats to the Rust bridge every 500 ms
    const statsTimer = window.setInterval(() => {
      const ws = wsRef.current;
      const renderer = rendererRef.current;
      const hwPresenter = hwPresenterRef.current;
      if (!ws || ws.readyState !== WebSocket.OPEN || (!renderer && !hwPresenter)) return;
      const tileStats = renderer?.takePresentStats();
      const hwStats = hwPresenter?.takePresentStats();
      const hwFps = hwStats?.submittedDrawFps ?? 0;
      const tileFps = tileStats?.submittedDrawFps ?? 0;
      const submittedDrawFps = hwFps + tileFps;
      const droppedFrames = (hwStats?.droppedFrames ?? 0) + (tileStats?.droppedFrames ?? 0);
      const presentMs =
        hwFps > 0 && hwStats
          ? hwStats.presentMs
          : tileFps > 0 && tileStats
            ? tileStats.presentMs
            : hwStats && hwStats.presentMs > 0
              ? hwStats.presentMs
              : (tileStats?.presentMs ?? 0);
      const decodeMs = hwDecoderRef.current?.getLastDecodeMs() ?? 0;
      try {
        sendBinaryPacket(
          encodePresentStats(
            Number.isFinite(submittedDrawFps) ? submittedDrawFps : 0,
            droppedFrames,
            Number.isFinite(decodeMs) ? decodeMs : 0,
            Number.isFinite(presentMs) ? presentMs : 0
          )
        );
      } catch {
        // Ignore transient invalid stats
      }
    }, PRESENT_STATS_INTERVAL_MS);

    // CRITICAL: Connect authenticated WS bridge immediately on mount to cancel 10s OrphanBridgeTimeout
    void connectBridge(0);

    return () => {
      disposedRef.current = true;
      connectEpochRef.current += 1;
      liveSettingsCoordinatorRef.current?.reset();
      liveSettingsCoordinatorRef.current = null;
      window.clearInterval(statsTimer);
      clearReconnectTimer();
      teardownWs();
      mediaCoordinatorRef.current?.reset();
      mediaCoordinatorRef.current = null;
      hwDecoderRef.current?.dispose();
      hwDecoderRef.current = null;
      inputRef.current?.detach();
      inputRef.current = null;
      hwPresenterRef.current?.dispose();
      hwPresenterRef.current = null;
      rendererRef.current?.dispose();
      rendererRef.current = null;
    };
  }, [
    sessionId,
    connectBridge,
    clearReconnectTimer,
    teardownWs,
    sendBinaryPacket,
    bumpHudVisibility,
    showToast,
  ]);

  // --- Keep WebGL2 canvas sized smoothly on viewport resize & Fit/1:1 switch ---
  useEffect(() => {
    const viewport = viewportRef.current;
    const canvas = canvasRef.current;
    if (!viewport || !canvas) return;

    const syncSize = () => {
      const dpr = window.devicePixelRatio || 1;
      const vr = viewport.getBoundingClientRect();
      const hwCanvas = hwCanvasRef.current;
      if (scaleMode === "actual" && frameSize.width > 0 && frameSize.height > 0) {
        const targetW = Math.max(vr.width, frameSize.width / dpr);
        const targetH = Math.max(vr.height, frameSize.height / dpr);
        canvas.style.width = `${targetW}px`;
        canvas.style.height = `${targetH}px`;
        rendererRef.current?.resize(targetW, targetH, dpr);
        if (hwCanvas) {
          hwCanvas.style.width = `${targetW}px`;
          hwCanvas.style.height = `${targetH}px`;
          hwPresenterRef.current?.resize(targetW, targetH, dpr);
        }
      } else {
        canvas.style.width = "100%";
        canvas.style.height = "100%";
        rendererRef.current?.resize(vr.width, vr.height, dpr);
        if (hwCanvas) {
          hwCanvas.style.width = "100%";
          hwCanvas.style.height = "100%";
          hwPresenterRef.current?.resize(vr.width, vr.height, dpr);
        }
      }
    };

    rendererRef.current?.setScaleMode(scaleMode);
    hwPresenterRef.current?.setScaleMode(scaleMode);
    syncSize();

    const ro = new ResizeObserver(syncSize);
    ro.observe(viewport);
    window.addEventListener("resize", syncSize);
    return () => {
      ro.disconnect();
      window.removeEventListener("resize", syncSize);
    };
  }, [scaleMode, frameSize.width, frameSize.height]);

  // --- Sync input controller config whenever state changes ---
  useEffect(() => {
    inputRef.current?.updateConfig({
      displayId: activeDisplayId,
      frameWidth: frameSize.width,
      frameHeight: frameSize.height,
      scaleMode,
      swapCmdCtrl: effectiveSwapCmdCtrl,
      enabled: isSessionActive && identityPrompt === null,
    });
    if (isSessionActive && identityPrompt === null) {
      inputRef.current?.focusIme();
    }
  }, [
    activeDisplayId,
    frameSize.width,
    frameSize.height,
    scaleMode,
    effectiveSwapCmdCtrl,
    isSessionActive,
    identityPrompt,
  ]);

  // --- Subscribe to CoreEvents FIRST, then hydrate snapshot, localOs, and preferences ---
  useEffect(() => {
    let active = true;
    let unlisten: (() => void) | null = null;
    let unlistenPrefs: (() => void) | null = null;
    let snapshotRetryTimer: number | null = null;
    let receivedLiveLifecycleEvent = false;
    sessionSettingsHydratedRef.current = false;
    setSessionSettingsHydrated(false);
    let deferredActivation: {
      displays: DisplayInfo[];
      capabilities: HostCapabilities;
      displayId: number;
    } | null = null;

    const handleEvent = (ev: CoreEvent) => {
      if (!active) return;

      if ("HostIdentityConfirmationRequired" in ev) {
        const prompt = ev.HostIdentityConfirmationRequired;
        if (prompt.session_id === sessionId) {
          receivedLiveLifecycleEvent = true;
          sessionStateRef.current = "PendingHostIdentityConfirmation";
          setIdentityPrompt(prompt);
          setSessionState("PendingHostIdentityConfirmation");
        }
        return;
      }

      if ("ControllerSessionActivated" in ev) {
        const payload = ev.ControllerSessionActivated;
        if (payload.session_id === sessionId) {
          receivedLiveLifecycleEvent = true;
          sessionStateRef.current = "Active";
          setSessionState("Active");
          setIdentityPrompt(null);
          setHostInfo(payload.host_info);
          capabilitiesRef.current = payload.capabilities;
          setCapabilities(payload.capabilities);
          displaysRef.current = payload.displays;
          setDisplays(payload.displays);
          const primary = payload.displays.find((d) => d.is_primary) ?? payload.displays[0];
          if (primary) {
            requestedDisplayIdRef.current = primary.id;
            if ((mediaCoordinatorRef.current?.committedGeneration ?? 0) === 0) {
              setActiveDisplayId(primary.id);
            }
          }
          void setCurrentWindowTitle(`ScreenLink — ${payload.host_info.display_name}`);
          if (
            !initialHwProbeStartedRef.current &&
            payload.capabilities.supported_hw_codecs?.includes("H264")
          ) {
            if (!sessionSettingsHydratedRef.current) {
              deferredActivation = {
                displays: payload.displays,
                capabilities: payload.capabilities,
                displayId: primary?.id ?? requestedDisplayIdRef.current,
              };
            } else {
              initialHwProbeStartedRef.current = true;
              const maxTex = rendererRef.current?.maxTextureSizeLimit ?? maxTextureSizeRef.current;
              const extras = collectDisplayExtraModes(
                payload.displays,
                resolutionPresetRef.current,
                targetFpsRef.current,
                maxTex,
                requestedDisplayIdRef.current
              );
              void negotiateHwVideoEnvelope(extras);
            }
          }
        }
        return;
      }

      if ("ControllerSessionRejected" in ev) {
        const payload = ev.ControllerSessionRejected;
        if (payload.session_id === sessionId) {
          receivedLiveLifecycleEvent = true;
          enterTerminalState({ Rejected: payload.reason });
        }
        return;
      }

      if ("ControllerSessionClosed" in ev) {
        const payload = ev.ControllerSessionClosed;
        if (payload.session_id === sessionId) {
          receivedLiveLifecycleEvent = true;
          if (
            typeof sessionStateRef.current === "object" &&
            "Rejected" in sessionStateRef.current
          ) {
            connectEpochRef.current += 1;
            clearReconnectTimer();
            teardownWs();
            return;
          }
          enterTerminalState({ Closed: payload.reason });
        }
        return;
      }

      if ("CaptureStatusChanged" in ev) {
        if (ev.CaptureStatusChanged.session_id === sessionId) {
          setCaptureStatus(ev.CaptureStatusChanged.status);
        }
        return;
      }

      if ("CursorShapeUpdated" in ev) {
        if (ev.CursorShapeUpdated.session_id === sessionId) {
          applyCursorEvent(ev.CursorShapeUpdated);
        }
        return;
      }

      if ("TelemetryUpdated" in ev) {
        if (ev.TelemetryUpdated.session_id === sessionId) {
          const tel = ev.TelemetryUpdated.telemetry;
          setTelemetry(tel);
          if (tel.applied_fps > 0) {
            setAppliedFps(tel.applied_fps);
          }
        }
        return;
      }

      if ("VideoPipelineChanged" in ev) {
        const payload = ev.VideoPipelineChanged;
        if (payload.session_id === sessionId) {
          mediaCoordinatorRef.current?.handleVideoPipelineChanged(payload);
        }
        return;
      }

      if ("FileDownloadRejected" in ev) {
        if (ev.FileDownloadRejected.session_id === sessionId) {
          setDownloadError(`下载被远端拒绝：${ev.FileDownloadRejected.reason}`);
        }
        return;
      }

      if ("TransferProgress" in ev) {
        const prog = ev.TransferProgress;
        if (prog.session_id === sessionId) {
          setTransfers((prev) => {
            const idx = prev.findIndex(
              (t) =>
                t.session_id === prog.session_id &&
                t.direction === prog.direction &&
                t.transfer_id === prog.transfer_id
            );
            if (idx === -1) return [prog, ...prev].slice(0, 100);
            const next = [...prev];
            next[idx] = prog;
            return next;
          });
        }
        return;
      }

      if ("BatchCompleted" in ev) {
        const summary = ev.BatchCompleted;
        if (summary.session_id === sessionId) {
          setBatches((prev) => [summary, ...prev].slice(0, 30));
        }
      }
    };

    const init = async () => {
      const [coreUnlisten, prefsUnlisten] = await Promise.all([
        onCoreEvent(handleEvent),
        onPreferencesChanged((nextPrefs) => {
          if (!active) return;
          prefsEventSeqRef.current += 1;
          setMapCmdToCtrlPref(nextPrefs.map_cmd_to_ctrl);
          setDefaultReceiveDir(nextPrefs.receive_dir);
          const nextScale = normalizeScaleMode(nextPrefs.default_scale_mode);
          confirmedScaleModeRef.current = nextScale;
          if (pendingScaleActionSeqRef.current === null) {
            setScaleMode(nextScale);
          }
          const nextPinned = Boolean(nextPrefs.hud_pinned);
          confirmedHudPinnedRef.current = nextPinned;
          if (pendingHudPinnedActionSeqRef.current === null) {
            setHudPinned(nextPinned);
          }
        }),
      ]);
      if (!active) {
        coreUnlisten();
        prefsUnlisten();
        return;
      }
      unlisten = coreUnlisten;
      unlistenPrefs = prefsUnlisten;

      const fetchPrefsSeq = prefsEventSeqRef.current;
      const startScaleSeq = scaleActionSeqRef.current;
      const startPinSeq = hudPinnedActionSeqRef.current;

      const localTask = tauriApi
        .getLocalInfo()
        .then((info) => {
          if (!active) return;
          setLocalOs(info.os_kind);
        })
        .catch(() => {});

      const prefsTask = tauriApi
        .getPreferences()
        .then((p) => {
          if (!active || prefsEventSeqRef.current !== fetchPrefsSeq) return;
          setMapCmdToCtrlPref(p.map_cmd_to_ctrl);
          setDefaultReceiveDir(p.receive_dir);
          if (scaleActionSeqRef.current === startScaleSeq) {
            const nextScale = normalizeScaleMode(p.default_scale_mode);
            confirmedScaleActionSeqRef.current = scaleActionSeqRef.current;
            confirmedScaleModeRef.current = nextScale;
            setScaleMode(nextScale);
          }
          if (hudPinnedActionSeqRef.current === startPinSeq) {
            const nextPinned = Boolean(p.hud_pinned);
            confirmedHudPinnedActionSeqRef.current = hudPinnedActionSeqRef.current;
            confirmedHudPinnedRef.current = nextPinned;
            setHudPinned(nextPinned);
          }
        })
        .catch(() => {});

      const snapshotTask = (async () => {
        const MAX_SNAPSHOT_ATTEMPTS = 5;
        const SNAPSHOT_RETRY_DELAY_MS = 120;
        let snap: SessionSnapshot | null = null;
        for (let attempt = 1; attempt <= MAX_SNAPSHOT_ATTEMPTS; attempt += 1) {
          if (!active || disposedRef.current || isTerminalState(sessionStateRef.current)) {
            return;
          }
          try {
            snap = await tauriApi.getSessionSnapshot(sessionId);
            break;
          } catch {
            if (
              attempt >= MAX_SNAPSHOT_ATTEMPTS ||
              !active ||
              disposedRef.current ||
              isTerminalState(sessionStateRef.current)
            ) {
              return;
            }
            await new Promise<void>((resolve) => {
              snapshotRetryTimer = window.setTimeout(() => {
                snapshotRetryTimer = null;
                resolve();
              }, SNAPSHOT_RETRY_DELAY_MS);
            });
          }
        }
        if (!snap || !active || disposedRef.current) return;

        if (!receivedLiveLifecycleEvent) {
          if (isTerminalState(snap.state)) {
            enterTerminalState(snap.state);
          } else {
            sessionStateRef.current = snap.state;
            setSessionState(snap.state);
            setIdentityPrompt(snap.pending_identity_prompt);
          }
        }
        if (snap.host_info) setHostInfo(snap.host_info);
        if (snap.capabilities) {
          capabilitiesRef.current = snap.capabilities;
          setCapabilities(snap.capabilities);
        }
        if (snap.displays.length > 0) {
          displaysRef.current = snap.displays;
          setDisplays(snap.displays);
          const initialDisplay =
            snap.displays.find((d) => d.id === snap.active_display_id) ??
            snap.displays.find((d) => d.is_primary) ??
            snap.displays[0];
          if (initialDisplay) {
            requestedDisplayIdRef.current = initialDisplay.id;
            if ((mediaCoordinatorRef.current?.committedGeneration ?? 0) === 0) {
              setActiveDisplayId(initialDisplay.id);
            }
          }
        }
        if (snap.pipeline_generation > 0) {
          mediaCoordinatorRef.current?.handleSessionSnapshotMeta(
            snap.pipeline_generation,
            snap.active_pipeline,
            snap.active_display_id,
            snap.applied_fps
          );
        }
        if (snap.pipeline_generation >= (mediaCoordinatorRef.current?.committedGeneration ?? 0)) {
          setActivePipeline(snap.active_pipeline);
          setAppliedFps(snap.applied_fps);
        }
        setCaptureStatus(snap.capture_status);
        setTelemetry(snap.telemetry);
        clipboardTrackerRef.current.seed(snap.clipboard_enabled);
        qualityTrackerRef.current.seed(snap.quality_mode);
        resolutionTrackerRef.current.seed(snap.resolution_preset);
        targetFpsTrackerRef.current.seed(snap.target_fps);
        setClipboardEnabled(snap.clipboard_enabled);
        setQualityMode(snap.quality_mode);
        resolutionPresetRef.current = snap.resolution_preset;
        setResolutionPreset(snap.resolution_preset);
        targetFpsRef.current = snap.target_fps;
        setTargetFps(snap.target_fps);
        if (snap.cursor) applyCursorEvent(snap.cursor);
        if (snap.host_info) {
          void setCurrentWindowTitle(`ScreenLink — ${snap.host_info.display_name}`);
        }
        sessionSettingsHydratedRef.current = true;
        setSessionSettingsHydrated(true);

        const probeDisplays = deferredActivation?.displays ?? snap.displays;
        const probeCaps = deferredActivation?.capabilities ?? snap.capabilities;
        const probeDisplayId = deferredActivation?.displayId ?? snap.active_display_id;
        deferredActivation = null;
        if (
          (sessionStateRef.current === "Active" || snap.state === "Active") &&
          !isTerminalState(sessionStateRef.current) &&
          !initialHwProbeStartedRef.current &&
          probeCaps?.supported_hw_codecs?.includes("H264")
        ) {
          initialHwProbeStartedRef.current = true;
          const maxTex = rendererRef.current?.maxTextureSizeLimit ?? maxTextureSizeRef.current;
          const extras = collectDisplayExtraModes(
            probeDisplays,
            snap.resolution_preset,
            snap.target_fps,
            maxTex,
            probeDisplayId
          );
          void negotiateHwVideoEnvelope(extras);
        }
      })();

      await Promise.all([localTask, prefsTask, snapshotTask]);
    };

    void init();
    return () => {
      active = false;
      if (snapshotRetryTimer !== null) {
        window.clearTimeout(snapshotRetryTimer);
        snapshotRetryTimer = null;
      }
      unlisten?.();
      unlistenPrefs?.();
    };
  }, [
    sessionId,
    applyCursorEvent,
    enterTerminalState,
    clearReconnectTimer,
    teardownWs,
    negotiateHwVideoEnvelope,
  ]);

  // --- Native Tauri Drag-and-Drop Upload ---
  useEffect(() => {
    let active = true;
    let unlisten: (() => void) | null = null;

    const bind = async () => {
      unlisten = await onNativeDragDrop((ev) => {
        if (!active) return;
        if (ev.type === "enter" || ev.type === "over") {
          if (sessionStateRef.current === "Active") {
            setDragOver(true);
          }
        } else if (ev.type === "leave") {
          setDragOver(false);
        } else if (ev.type === "drop") {
          setDragOver(false);
          if (sessionStateRef.current === "Active" && ev.paths.length > 0) {
            void tauriApi
              .uploadLocalPaths(sessionId, ev.paths, null)
              .then(() => {
                setDrawerOpen(true);
                showToast(`已开始上传 ${ev.paths.length} 个项目`);
              })
              .catch((err) => {
                setDownloadError(`拖放上传失败：${String(err)}`);
              });
          }
        }
      });
    };

    void bind();
    return () => {
      active = false;
      unlisten?.();
    };
  }, [sessionId, showToast]);

  // --- Control Actions ---
  const handleConfirmIdentity = async (action: HostConfirmAction) => {
    try {
      if (action === "Reject") {
        await tauriApi.confirmHostIdentity(sessionId, action);
        await closeCurrentWindow();
        return;
      }
      setIdentityPrompt(null);
      sessionStateRef.current = "Connecting";
      setSessionState("Connecting");
      await tauriApi.confirmHostIdentity(sessionId, action);
    } catch (err) {
      try {
        const snap = await tauriApi.getSessionSnapshot(sessionId);
        if (isTerminalState(snap.state)) {
          enterTerminalState(snap.state);
        } else {
          sessionStateRef.current = snap.state;
          setSessionState(snap.state);
          setIdentityPrompt(snap.pending_identity_prompt);
        }
      } catch {
        enterTerminalState({ Closed: { InternalError: String(err) } });
      }
    }
  };

  const handleSwitchDisplay = async (displayId: number) => {
    if (!sessionSettingsHydratedRef.current) return;
    requestedDisplayIdRef.current = displayId;
    inputRef.current?.focusIme();
    try {
      await liveSettingsCoordinatorRef.current?.applySwitchDisplay(displayId);
    } catch (err) {
      showToast(`切换显示器失败：${String(err)}`);
    }
  };

  const handleSetQuality = async (mode: QualityMode) => {
    if (!sessionSettingsHydratedRef.current) return;
    const seq = qualityTrackerRef.current.begin();
    setQualityMode(mode);
    inputRef.current?.focusIme();
    try {
      const warning = await tauriApi.setQualityMode(sessionId, mode);
      if (disposedRef.current) return;
      const outcome = qualityTrackerRef.current.succeed(seq, mode);
      if (outcome.shouldApply) {
        setQualityMode(outcome.value);
      }
      if (warning && warning.trim().length > 0) {
        showToast(`已应用于当前会话，但保存默认设置失败：${warning}`);
      }
    } catch (err) {
      if (disposedRef.current) return;
      const outcome = qualityTrackerRef.current.fail(seq);
      if (outcome.shouldApply) {
        setQualityMode(outcome.value);
      }
      showToast(`切换画质失败：${String(err)}`);
    }
  };

  const handleSetResolution = async (preset: ResolutionPreset) => {
    if (!sessionSettingsHydratedRef.current) return;
    const coordinator = liveSettingsCoordinatorRef.current;
    if (!coordinator) return;
    const seq = resolutionTrackerRef.current.begin();
    resolutionPresetRef.current = preset;
    setResolutionPreset(preset);
    inputRef.current?.focusIme();
    try {
      const applied = await coordinator.applyResolutionPreset(preset);
      if (disposedRef.current) return;
      const outcome = applied
        ? resolutionTrackerRef.current.succeed(seq, preset)
        : resolutionTrackerRef.current.skip(seq);
      if (outcome.shouldApply) {
        resolutionPresetRef.current = outcome.value;
        setResolutionPreset(outcome.value);
      }
    } catch (err) {
      if (disposedRef.current) return;
      const outcome = resolutionTrackerRef.current.fail(seq);
      if (outcome.shouldApply) {
        resolutionPresetRef.current = outcome.value;
        setResolutionPreset(outcome.value);
      }
      showToast(`切换分辨率失败：${String(err)}`);
    }
  };

  const handleSetTargetFps = async (fps: TargetFps) => {
    if (!sessionSettingsHydratedRef.current) return;
    const coordinator = liveSettingsCoordinatorRef.current;
    if (!coordinator) return;
    const seq = targetFpsTrackerRef.current.begin();
    targetFpsRef.current = fps;
    setTargetFps(fps);
    inputRef.current?.focusIme();
    try {
      const applied = await coordinator.applyTargetFps(fps);
      if (disposedRef.current) return;
      const outcome = applied
        ? targetFpsTrackerRef.current.succeed(seq, fps)
        : targetFpsTrackerRef.current.skip(seq);
      if (outcome.shouldApply) {
        targetFpsRef.current = outcome.value;
        setTargetFps(outcome.value);
      }
    } catch (err) {
      if (disposedRef.current) return;
      const outcome = targetFpsTrackerRef.current.fail(seq);
      if (outcome.shouldApply) {
        targetFpsRef.current = outcome.value;
        setTargetFps(outcome.value);
      }
      showToast(`切换帧率失败：${String(err)}`);
    }
  };

  const handleToggleClipboard = async () => {
    if (!sessionSettingsHydratedRef.current) return;
    const next = !clipboardEnabled;
    const seq = clipboardTrackerRef.current.begin();
    setClipboardEnabled(next);
    inputRef.current?.focusIme();
    try {
      const warning = await tauriApi.setClipboardEnabled(sessionId, next);
      if (disposedRef.current) return;
      const outcome = clipboardTrackerRef.current.succeed(seq, next);
      if (outcome.shouldApply) {
        setClipboardEnabled(outcome.value);
      }
      if (warning && warning.trim().length > 0) {
        showToast(`已应用于当前会话，但保存默认设置失败：${warning}`);
      } else {
        showToast(next ? "双向剪贴板同步已开启" : "双向剪贴板同步已暂停");
      }
    } catch (err) {
      if (disposedRef.current) return;
      const outcome = clipboardTrackerRef.current.fail(seq);
      if (outcome.shouldApply) {
        setClipboardEnabled(outcome.value);
      }
      showToast(`设置剪贴板失败：${String(err)}`);
    }
  };

  const handleSendShortcut = async (shortcut: ShortcutId) => {
    inputRef.current?.focusIme();
    try {
      await tauriApi.sendShortcut(sessionId, shortcut);
    } catch (err) {
      showToast(`发送快捷键失败：${String(err)}`);
    }
  };

  const handleToggleFullscreen = async () => {
    inputRef.current?.releaseAllKeys();
    const next = await toggleWindowFullscreen();
    setIsFullscreen(next);
    inputRef.current?.focusIme();
  };

  const handleDisconnect = async () => {
    inputRef.current?.releaseAllKeys();
    connectEpochRef.current += 1;
    liveSettingsCoordinatorRef.current?.invalidateProbes();
    clearReconnectTimer();
    teardownWs();
    try {
      await tauriApi.closeSession(sessionId);
    } finally {
      await closeCurrentWindow();
    }
  };

  const activeTransfersCount = transfers.filter((t) => isTransferActive(t.state)).length;
  const peerLabel = hostInfo?.display_name ?? identityPrompt?.addr ?? "远端主机";
  const visibleOverlayError = webglError ?? bridgeError;

  return (
    <div className="relative h-full w-full overflow-hidden bg-black select-none">
      {/* Hidden IME Textarea for CJK Composition + Physical Key Capture */}
      <textarea
        ref={imeRef}
        aria-label="远程键盘与中文输入法捕获"
        autoComplete="off"
        autoCorrect="off"
        autoCapitalize="off"
        spellCheck={false}
        className="pointer-events-none fixed left-0 top-0 h-1 w-1 opacity-0"
      />

      {/* Edge-to-Edge Remote Desktop Viewport */}
      <div
        ref={viewportRef}
        className={`relative h-full w-full bg-black ${
          scaleMode === "actual" ? "overflow-auto" : "overflow-hidden"
        }`}
        onClick={() => inputRef.current?.focusIme()}
      >
        <canvas
          ref={canvasRef}
          className="block h-full w-full outline-none"
          style={{ cursor: isSessionActive ? cursorCss : "default" }}
        />
        <canvas
          ref={hwCanvasRef}
          aria-hidden="true"
          className="pointer-events-none absolute left-0 top-0 block h-full w-full outline-none"
          style={{ opacity: 0, visibility: "hidden" }}
        />
      </div>

      {/* Floating Frosted Capsule HUD */}
      {isSessionActive && (
        <RemoteHud
          visible={hudVisible}
          pinned={hudPinned}
          onTogglePin={() => {
            const current = pendingHudPinnedIntentRef.current ?? confirmedHudPinnedRef.current;
            const next = !current;
            const actionSeq = ++hudPinnedActionSeqRef.current;
            const startEventSeq = prefsEventSeqRef.current;
            pendingHudPinnedActionSeqRef.current = actionSeq;
            pendingHudPinnedIntentRef.current = next;
            setHudPinned(next);
            void tauriApi
              .patchViewerPreferences({ hudPinned: next })
              .then((saved) => {
                if (disposedRef.current) return;
                const confirmed = Boolean(saved.hud_pinned);
                if (
                  prefsEventSeqRef.current === startEventSeq &&
                  actionSeq > confirmedHudPinnedActionSeqRef.current
                ) {
                  confirmedHudPinnedActionSeqRef.current = actionSeq;
                  confirmedHudPinnedRef.current = confirmed;
                }
                if (pendingHudPinnedActionSeqRef.current === actionSeq) {
                  pendingHudPinnedActionSeqRef.current = null;
                  pendingHudPinnedIntentRef.current = null;
                  setHudPinned(confirmedHudPinnedRef.current);
                }
              })
              .catch((err) => {
                if (disposedRef.current) return;
                showToast(`保存视图偏好失败：${String(err)}`);
                if (pendingHudPinnedActionSeqRef.current === actionSeq) {
                  pendingHudPinnedActionSeqRef.current = null;
                  pendingHudPinnedIntentRef.current = null;
                  setHudPinned(confirmedHudPinnedRef.current);
                }
              });
            inputRef.current?.focusIme();
          }}
          peerName={peerLabel}
          telemetry={telemetry}
          displays={displays}
          activeDisplayId={activeDisplayId}
          onSwitchDisplay={(id) => void handleSwitchDisplay(id)}
          scaleMode={scaleMode}
          onToggleScaleMode={() => {
            const current = pendingScaleIntentRef.current ?? confirmedScaleModeRef.current;
            const next: ScaleMode = current === "fit" ? "actual" : "fit";
            const actionSeq = ++scaleActionSeqRef.current;
            const startEventSeq = prefsEventSeqRef.current;
            pendingScaleActionSeqRef.current = actionSeq;
            pendingScaleIntentRef.current = next;
            setScaleMode(next);
            void tauriApi
              .patchViewerPreferences({ defaultScaleMode: next })
              .then((saved) => {
                if (disposedRef.current) return;
                const confirmed = normalizeScaleMode(saved.default_scale_mode);
                if (
                  prefsEventSeqRef.current === startEventSeq &&
                  actionSeq > confirmedScaleActionSeqRef.current
                ) {
                  confirmedScaleActionSeqRef.current = actionSeq;
                  confirmedScaleModeRef.current = confirmed;
                }
                if (pendingScaleActionSeqRef.current === actionSeq) {
                  pendingScaleActionSeqRef.current = null;
                  pendingScaleIntentRef.current = null;
                  setScaleMode(confirmedScaleModeRef.current);
                }
              })
              .catch((err) => {
                if (disposedRef.current) return;
                showToast(`保存视图偏好失败：${String(err)}`);
                if (pendingScaleActionSeqRef.current === actionSeq) {
                  pendingScaleActionSeqRef.current = null;
                  pendingScaleIntentRef.current = null;
                  setScaleMode(confirmedScaleModeRef.current);
                }
              });
            inputRef.current?.focusIme();
          }}
          qualityMode={qualityMode}
          onSetQualityMode={(m) => void handleSetQuality(m)}
          resolutionPreset={resolutionPreset}
          onSetResolutionPreset={(p) => void handleSetResolution(p)}
          targetFps={targetFps}
          onSetTargetFps={(f) => void handleSetTargetFps(f)}
          activePipeline={activePipeline}
          appliedFps={appliedFps}
          streamResolution={frameSize}
          hwDecodeAccel={hwDecodeAccel}
          clipboardEnabled={clipboardEnabled}
          onToggleClipboard={() => void handleToggleClipboard()}
          capabilities={capabilities}
          onSendShortcut={(s) => void handleSendShortcut(s)}
          drawerOpen={drawerOpen}
          activeTransfersCount={activeTransfersCount}
          onToggleDrawer={() => setDrawerOpen((o) => !o)}
          isFullscreen={isFullscreen}
          onToggleFullscreen={() => void handleToggleFullscreen()}
          onDisconnect={() => void handleDisconnect()}
          onHoverChange={setHudHovering}
          settingsReady={sessionSettingsHydrated}
        />
      )}

      {/* Slide-over Frosted File Transfer & Remote Browser Drawer */}
      <FileTransferDrawer
        open={drawerOpen}
        sessionId={sessionId}
        sessionActive={isSessionActive}
        defaultReceiveDir={defaultReceiveDir}
        transfers={transfers}
        batches={batches}
        downloadError={downloadError}
        onClose={() => {
          setDrawerOpen(false);
          inputRef.current?.focusIme();
        }}
        onClearDownloadError={() => setDownloadError(null)}
      />

      {/* Translucent Apple Pause Pill for Windows UAC Secure Desktop / Recovering */}
      {isSessionActive && captureStatus !== "Active" && (
        <div className="pointer-events-none fixed inset-x-0 bottom-8 z-30 flex justify-center px-4">
          <div className="sl-hud-capsule flex items-center gap-2.5 px-4 py-2 text-[13px] font-medium text-white">
            <LockIcon size={15} style={{ color: "var(--sl-orange)" }} />
            <span>
              {captureStatus === "SecureDesktopPaused"
                ? "远端正在显示 UAC 安全桌面，操作完成后自动恢复"
                : "正在恢复远端桌面采集，请稍候…"}
            </span>
          </div>
        </div>
      )}

      {/* Transient Subtle Action Toast */}
      {actionToast && (
        <div className="pointer-events-none fixed inset-x-0 bottom-5 z-50 flex justify-center">
          <div className="sl-hud-capsule px-4 py-1.5 text-[12.5px] font-medium text-white/95">
            {actionToast}
          </div>
        </div>
      )}

      {/* Native Tauri Drag-and-Drop Frosted Overlay */}
      {dragOver && (
        <div
          className="pointer-events-none fixed inset-0 z-50 flex items-center justify-center p-8"
          style={{
            background: "rgba(10, 132, 255, 0.14)",
            backdropFilter: "blur(10px)",
            WebkitBackdropFilter: "blur(10px)",
          }}
        >
          <div className="flex flex-col items-center rounded-[22px] border-2 border-dashed border-white/60 bg-black/55 px-10 py-8 text-center text-white shadow-2xl">
            <div className="mb-3 flex h-14 w-14 items-center justify-center rounded-2xl bg-[#0a84ff]/25 text-[#5ac8fa]">
              <UploadIcon size={28} />
            </div>
            <div className="text-[17px] font-semibold">松开鼠标即可发送至远端电脑</div>
            <div className="mt-1 text-[12.5px] text-white/75">
              支持单文件、多文件及文件夹，走独立高速 QUIC 通道绝不阻塞画面
            </div>
          </div>
        </div>
      )}

      {/* Host Identity Verification Modal Sheet (FirstUse / KeyMismatch / AmbiguousPin / EndpointConflict) */}
      {identityPrompt && (
        <HostVerifySheet prompt={identityPrompt} onConfirm={handleConfirmIdentity} />
      )}

      {/* Connecting / Waiting / WebGL2 Failure Overlay (never blank!) */}
      {!isSessionTerminal && !identityPrompt && (!isSessionActive || !hasFirstFrame || webglError !== null) && (
        <div className="fixed inset-0 z-20 flex items-center justify-center bg-black/75 p-6 backdrop-blur-md">
          <div className="sl-hud-popover flex w-full max-w-[380px] flex-col items-center p-6 text-center">
            {webglError ? (
              <div
                className="mb-3.5 flex h-12 w-12 items-center justify-center rounded-2xl"
                style={{
                  background: "rgba(255, 59, 48, 0.18)",
                  color: "#ff453a",
                }}
              >
                <AlertTriangleIcon size={24} />
              </div>
            ) : (
              <div className="mb-4 h-8 w-8 animate-spin rounded-full border-2 border-white/20 border-t-[#0a84ff]" />
            )}
            <div className="text-[15px] font-semibold text-white">
              {webglError
                ? "远程画面渲染器不可用"
                : isSessionActive
                  ? "正在接收首帧画面…"
                  : "等待对方主机确认…"}
            </div>
            <div className="mt-1.5 text-[12.5px] text-white/65">
              {webglError
                ? "当前环境未能创建 WebGL2 硬件渲染上下文，请检查系统显卡驱动或硬件加速设置。"
                : isSessionActive
                  ? `已与「${peerLabel}」建立 QUIC mTLS 加密连接`
                  : "首次连接需由目标主机在弹窗中点击允许；若对方已信任本机将自动接入"}
            </div>
            {visibleOverlayError && (
              <div className="mt-2.5 w-full break-words rounded-lg bg-[#ff3b30]/20 px-3 py-1.5 text-[11.5px] text-[#ff6961]">
                {visibleOverlayError}
              </div>
            )}
            <button
              type="button"
              onClick={() => void handleDisconnect()}
              className="sl-btn sl-btn-secondary sl-btn-sm mt-5 border-white/15 bg-white/10 text-white hover:bg-white/20"
            >
              {webglError ? "关闭窗口" : "取消连接"}
            </button>
          </div>
        </div>
      )}

      {/* Rejected / Disconnected Terminal Overlay */}
      {isTerminalState(sessionState) && (
        <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/80 p-6 backdrop-blur-md">
          <div className="sl-hud-popover flex w-full max-w-[390px] flex-col items-center p-6 text-center">
            <div
              className="mb-3.5 flex h-12 w-12 items-center justify-center rounded-2xl"
              style={{
                background: "rgba(255, 59, 48, 0.18)",
                color: "#ff453a",
              }}
            >
              <AlertTriangleIcon size={24} />
            </div>
            <div className="text-[16px] font-semibold text-white">
              {"Rejected" in sessionState ? "连接请求被拒绝" : "远程会话已断开"}
            </div>
            <div className="mt-1.5 text-[13px] text-white/75">
              {"Rejected" in sessionState
                ? formatRejectReason(sessionState.Rejected)
                : formatCloseReason(sessionState.Closed)}
            </div>
            <button
              type="button"
              onClick={() => void closeCurrentWindow()}
              className="sl-btn sl-btn-primary mt-5 w-full"
            >
              关闭窗口
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
