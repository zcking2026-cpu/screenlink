import { codecStringFromAvcC, type SlhvPacket } from "./slvfProtocol";
import type { AvcProfileSpec, HwVideoModeCap } from "./tauriApi";

const PROBE_PROFILES: ReadonlyArray<{ profile_idc: number; constraint_flags: number }> = [
  { profile_idc: 0x64, constraint_flags: 0x00 }, // High
  { profile_idc: 0x4d, constraint_flags: 0x00 }, // Main
  { profile_idc: 0x42, constraint_flags: 0xe0 }, // Constrained Baseline
];

const PROBE_LEVELS: readonly number[] = [62, 60, 52, 51, 42];

const DEFAULT_MODE_TIERS: readonly HwVideoModeCap[] = [
  { max_width: 3840, max_height: 2160, max_fps: 120 },
  { max_width: 3840, max_height: 2160, max_fps: 60 },
  { max_width: 2560, max_height: 1440, max_fps: 165 },
  { max_width: 2560, max_height: 1440, max_fps: 144 },
  { max_width: 2560, max_height: 1440, max_fps: 120 },
  { max_width: 2560, max_height: 1440, max_fps: 60 },
  { max_width: 1920, max_height: 1080, max_fps: 165 },
  { max_width: 1920, max_height: 1080, max_fps: 120 },
  { max_width: 1920, max_height: 1080, max_fps: 60 },
];

// ITU-T H.264 Table A-1 macroblock limits for probed levels
const H264_LEVEL_LIMITS: ReadonlyArray<{ levelIdc: number; maxFs: number; maxMbps: number }> = [
  { levelIdc: 42, maxFs: 8704, maxMbps: 522240 },
  { levelIdc: 51, maxFs: 36864, maxMbps: 983040 },
  { levelIdc: 52, maxFs: 36864, maxMbps: 2073600 },
  { levelIdc: 60, maxFs: 139264, maxMbps: 4177920 },
  { levelIdc: 62, maxFs: 139264, maxMbps: 16711680 },
];

export const MAX_DECODE_QUEUE_FOR_IMMEDIATE_ACK = 5;
const MAX_PENDING_CONFIG_PACKETS = 12;
const MAX_PENDING_META_ENTRIES = 64;

export interface WebCodecsCapabilityProbeResult {
  supported: boolean;
  acceptedProfiles: AvcProfileSpec[];
  supportedModes: HwVideoModeCap[];
}

export interface DecodedHwFrameMeta {
  generation: number;
  frameSeq: bigint;
  ptsUs: bigint;
  displayId: number;
  width: number;
  height: number;
  decodeMs: number;
  isCandidateIdr: boolean;
}

export interface HwVideoDecoderControllerOptions {
  onDecodedFrame: (frame: VideoFrame, meta: DecodedHwFrameMeta, onDrawn: () => void) => void;
  onHwAck: (generation: number, frameSeq: bigint) => void;
  onFallbackToTile: (reason: string) => void;
  hardwareAcceleration?: HardwareAcceleration;
  nowMs?: () => number;
}

interface PendingDecodeMeta {
  generation: number;
  frameSeq: bigint;
  ptsUs: bigint;
  displayId: number;
  width: number;
  height: number;
  submitMs: number;
  isCandidateIdr: boolean;
}

interface PendingAckItem {
  generation: number;
  frameSeq: bigint;
}

function hexByte(value: number): string {
  return (value & 0xff).toString(16).toUpperCase().padStart(2, "0");
}

function buildAvcCodecString(profileIdc: number, constraintFlags: number, levelIdc: number): string {
  return `avc1.${hexByte(profileIdc)}${hexByte(constraintFlags)}${hexByte(levelIdc)}`;
}

function minRequiredH264Level(width: number, height: number, fps: number): number | null {
  const mbW = Math.ceil(width / 16);
  const mbH = Math.ceil(height / 16);
  const mbFrame = mbW * mbH;
  const mbPerSec = mbFrame * fps;
  for (const entry of H264_LEVEL_LIMITS) {
    if (mbFrame <= entry.maxFs && mbPerSec <= entry.maxMbps) {
      return entry.levelIdc;
    }
  }
  return null;
}

function bytesToHex(bytes: Uint8Array): string {
  let out = "";
  for (let i = 0; i < bytes.byteLength; i++) {
    out += hexByte(bytes[i]);
  }
  return out;
}

async function isConfigSupportedSafe(config: VideoDecoderConfig): Promise<boolean> {
  try {
    const res = await VideoDecoder.isConfigSupported(config);
    return Boolean(res?.supported);
  } catch {
    return false;
  }
}

function modeKey(mode: HwVideoModeCap): string {
  return `${mode.max_width}x${mode.max_height}@${mode.max_fps}`;
}

function normalizeModeCap(mode: HwVideoModeCap): HwVideoModeCap | null {
  if (
    !Number.isFinite(mode.max_width) ||
    !Number.isFinite(mode.max_height) ||
    !Number.isFinite(mode.max_fps) ||
    mode.max_width < 16 ||
    mode.max_height < 16 ||
    mode.max_fps < 1
  ) {
    return null;
  }
  return {
    max_width: Math.min(65535, Math.floor(mode.max_width)),
    max_height: Math.min(65535, Math.floor(mode.max_height)),
    max_fps: Math.min(65535, Math.floor(mode.max_fps)),
  };
}

function modeCoveredByList(target: HwVideoModeCap, modes: readonly HwVideoModeCap[]): boolean {
  return modes.some(
    (cap) =>
      target.max_width <= cap.max_width &&
      target.max_height <= cap.max_height &&
      target.max_fps <= cap.max_fps
  );
}

interface ProfileMatrixEntry {
  profile: AvcProfileSpec;
  confirmedKeys: Set<string>;
  maxModes: HwVideoModeCap[];
}

async function probeEnvelopeWithAccel(
  hardwareAcceleration: HardwareAcceleration,
  modeCandidates: readonly HwVideoModeCap[],
  extraModes?: readonly HwVideoModeCap[]
): Promise<{ acceptedProfiles: AvcProfileSpec[]; supportedModes: HwVideoModeCap[] }> {
  const uniqueModeMap = new Map<string, HwVideoModeCap>();
  for (const raw of modeCandidates) {
    const normalized = normalizeModeCap(raw);
    if (!normalized) continue;
    const key = modeKey(normalized);
    if (!uniqueModeMap.has(key)) {
      uniqueModeMap.set(key, normalized);
    }
  }
  const uniqueModes = Array.from(uniqueModeMap.values());

  const normalizedExtrasMap = new Map<string, HwVideoModeCap>();
  if (extraModes) {
    for (const raw of extraModes) {
      const normalized = normalizeModeCap(raw);
      if (!normalized) continue;
      const key = modeKey(normalized);
      if (!normalizedExtrasMap.has(key)) {
        normalizedExtrasMap.set(key, normalized);
      }
      if (!uniqueModeMap.has(key)) {
        uniqueModeMap.set(key, normalized);
        uniqueModes.push(normalized);
      }
    }
  }
  const normalizedExtras = Array.from(normalizedExtrasMap.values());

  if (uniqueModes.length === 0) {
    return { acceptedProfiles: [], supportedModes: [] };
  }

  let fallbackProbeDims: { width: number; height: number } | null = null;
  for (const m of uniqueModes) {
    if (m.max_width < 1920 || m.max_height < 1080) {
      if (
        fallbackProbeDims === null ||
        m.max_width * m.max_height < fallbackProbeDims.width * fallbackProbeDims.height
      ) {
        fallbackProbeDims = { width: m.max_width, height: m.max_height };
      }
    }
  }

  const eligibleProfiles: AvcProfileSpec[] = [];

  for (const profile of PROBE_PROFILES) {
    let maxLevel: number | null = null;
    for (const level of PROBE_LEVELS) {
      const codec = buildAvcCodecString(profile.profile_idc, profile.constraint_flags, level);
      const supported = await isConfigSupportedSafe({
        codec,
        codedWidth: 1920,
        codedHeight: 1080,
        hardwareAcceleration,
        optimizeForLatency: true,
      });
      if (supported) {
        maxLevel = level;
        break;
      }
    }
    if (maxLevel === null && fallbackProbeDims !== null) {
      for (const level of PROBE_LEVELS) {
        const codec = buildAvcCodecString(profile.profile_idc, profile.constraint_flags, level);
        const supported = await isConfigSupportedSafe({
          codec,
          codedWidth: fallbackProbeDims.width,
          codedHeight: fallbackProbeDims.height,
          hardwareAcceleration,
          optimizeForLatency: true,
        });
        if (supported) {
          maxLevel = level;
          break;
        }
      }
    }
    if (maxLevel !== null) {
      eligibleProfiles.push({
        profile_idc: profile.profile_idc,
        constraint_flags: profile.constraint_flags,
        max_level_idc: maxLevel,
      });
    }
  }

  if (eligibleProfiles.length === 0) {
    return { acceptedProfiles: [], supportedModes: [] };
  }

  // Probe EVERY eligible profile against EVERY candidate mode tier (no cross-profile short-circuit)
  const matrix: ProfileMatrixEntry[] = [];

  for (const profile of eligibleProfiles) {
    const confirmedKeys = new Set<string>();
    const bestByDims = new Map<string, HwVideoModeCap>();

    for (const mode of uniqueModes) {
      const neededLevel = minRequiredH264Level(mode.max_width, mode.max_height, mode.max_fps);
      if (neededLevel === null || profile.max_level_idc < neededLevel) {
        continue;
      }
      const codec = buildAvcCodecString(
        profile.profile_idc,
        profile.constraint_flags,
        neededLevel
      );
      const ok = await isConfigSupportedSafe({
        codec,
        codedWidth: mode.max_width,
        codedHeight: mode.max_height,
        hardwareAcceleration,
        optimizeForLatency: true,
      });
      if (ok) {
        confirmedKeys.add(modeKey(mode));
        const dimKey = `${mode.max_width}x${mode.max_height}`;
        const prev = bestByDims.get(dimKey);
        if (!prev || mode.max_fps > prev.max_fps) {
          bestByDims.set(dimKey, mode);
        }
      }
    }

    const maxModes = Array.from(bestByDims.values());
    if (maxModes.length > 0) {
      matrix.push({ profile, confirmedKeys, maxModes });
    }
  }

  if (matrix.length === 0) {
    return { acceptedProfiles: [], supportedModes: [] };
  }

  // Choose the highest-priority confirmed profile that covers the most requested extraModes (if any)
  let anchor = matrix[0];
  if (normalizedExtras.length > 0) {
    let bestCoverage = -1;
    for (const entry of matrix) {
      let covered = 0;
      for (const extra of normalizedExtras) {
        if (modeCoveredByList(extra, entry.maxModes)) {
          covered += 1;
        }
      }
      if (covered > bestCoverage) {
        bestCoverage = covered;
        anchor = entry;
      }
    }
  }

  const supportedModes = anchor.maxModes;
  // Include ONLY profiles that individually confirmed EVERY mode in `supportedModes`
  const acceptedProfiles = matrix
    .filter((entry) => supportedModes.every((m) => entry.confirmedKeys.has(modeKey(m))))
    .map((entry) => entry.profile);

  return { acceptedProfiles, supportedModes };
}

/**
 * Probe the owning WebView's WebCodecs H.264 capability envelope across profiles
 * (High / Main / Constrained Baseline), levels (6.2..4.2), and resolution/FPS tiers.
 */
export async function probeWebCodecsCapabilities(
  extraModes?: HwVideoModeCap[]
): Promise<WebCodecsCapabilityProbeResult> {
  if (
    typeof VideoDecoder === "undefined" ||
    typeof VideoDecoder.isConfigSupported !== "function" ||
    typeof EncodedVideoChunk === "undefined"
  ) {
    return { supported: false, acceptedProfiles: [], supportedModes: [] };
  }

  const modeCandidates: HwVideoModeCap[] = [...DEFAULT_MODE_TIERS];
  if (extraModes && extraModes.length > 0) {
    modeCandidates.push(...extraModes);
  }

  let probed = await probeEnvelopeWithAccel("prefer-hardware", modeCandidates, extraModes);
  if (probed.acceptedProfiles.length === 0 || probed.supportedModes.length === 0) {
    probed = await probeEnvelopeWithAccel("no-preference", modeCandidates, extraModes);
  }

  return {
    supported: probed.acceptedProfiles.length > 0 && probed.supportedModes.length > 0,
    acceptedProfiles: probed.acceptedProfiles,
    supportedModes: probed.supportedModes,
  };
}

/**
 * Generation-aware WebCodecs H.264 decoder controller with zero-black-screen
 * candidate handoff, strict stale-generation frame closing, and bounded
 * `decodeQueueSize` backpressure ACKs.
 */
export class HwVideoDecoderController {
  private readonly options: HwVideoDecoderControllerOptions;
  private readonly preferredHwAccel: HardwareAcceleration;
  private readonly nowMs: () => number;

  private decoder: VideoDecoder | null = null;
  private nextDecoderInstanceId = 0;
  private activeDecoderInstanceId = 0;
  private decoderGeneration = 0;
  private decoderConfigKey = "";
  private activeHwAcceleration: HardwareAcceleration | null = null;
  private lastChunkTimestamp = -1;

  private _activeGeneration = 0;
  private _committedGeneration = 0;
  private awaitingKeyframe = true;

  private configEpoch = 0;
  private configuringGeneration = 0;
  private configuringConfigKey = "";
  private pendingPacketsForConfiguringGen: SlhvPacket[] = [];

  private pendingDecodeMeta = new Map<number, PendingDecodeMeta[]>();
  private pendingDecodeMetaCount = 0;
  private candidateIdrSeenForGen = new Set<number>();
  private candidateIdrSeqForGen = new Map<number, bigint>();
  private candidateIdrEmittedForGen = new Set<number>();
  private uncommittedAcks: PendingAckItem[] = [];
  private deferredAcks: PendingAckItem[] = [];
  private fallbackReportedForGen = new Set<number>();

  private lastDecodeMs = 0;
  private disposed = false;

  constructor(options: HwVideoDecoderControllerOptions) {
    this.options = options;
    this.preferredHwAccel = options.hardwareAcceleration ?? "prefer-hardware";
    this.nowMs =
      options.nowMs ??
      (() => (typeof performance !== "undefined" ? performance.now() : Date.now()));
  }

  get activeGeneration(): number {
    return this._activeGeneration;
  }

  get committedGeneration(): number {
    return this._committedGeneration;
  }

  getLastDecodeMs(): number {
    return Number.isFinite(this.lastDecodeMs) && this.lastDecodeMs >= 0 ? this.lastDecodeMs : 0;
  }

  getActiveHardwareAcceleration(): HardwareAcceleration | null {
    return this.activeHwAcceleration;
  }

  handleSlhvPacket(packet: SlhvPacket): void {
    if (this.disposed) return;

    // Drop stale-generation packets unconditionally
    if (packet.generation < this._activeGeneration) {
      return;
    }

    const isNewGeneration = packet.generation > this._activeGeneration;
    if (isNewGeneration) {
      this._activeGeneration = packet.generation;
      this.awaitingKeyframe = true;
      this.configEpoch += 1;
      this.configuringGeneration = 0;
      this.configuringConfigKey = "";
      this.pendingPacketsForConfiguringGen = [];
      this.pruneStaleLedgerEntries(packet.generation);
    }

    // While an async configure for this generation is in progress, buffer packets in order
    if (this.configuringGeneration === packet.generation) {
      if (packet.isKeyframe && packet.codecConfig.byteLength >= 4) {
        const key = this.makeConfigKeySafe(packet);
        if (key === null) {
          return;
        }
        if (key !== this.configuringConfigKey) {
          this.startConfigureForGeneration(packet);
        } else {
          // Fresher IDR for the exact same in-flight config supersedes buffered packets
          this.pendingPacketsForConfiguringGen = [packet];
        }
        return;
      }
      if (this.pendingPacketsForConfiguringGen.length < MAX_PENDING_CONFIG_PACKETS) {
        this.pendingPacketsForConfiguringGen.push(packet);
      }
      return;
    }

    const needsConfigure =
      this.decoder === null ||
      this.decoder.state !== "configured" ||
      this.decoderGeneration !== packet.generation ||
      this.awaitingKeyframe ||
      packet.isGenerationChanged;

    if (needsConfigure) {
      if (!packet.isKeyframe || packet.codecConfig.byteLength < 4) {
        // Wait for an IDR keyframe carrying ISO avcC before configuring
        return;
      }
      // Fast-path in-place decoder reuse across generation rollovers when codec/dims/avcC are
      // identical: avoids 30-120ms GPU VideoDecoder teardown & async isConfigSupported stalls!
      if (this.decoder !== null && this.decoder.state === "configured") {
        const key = this.makeConfigKeySafe(packet);
        if (key === null) {
          return;
        }
        if (key === this.decoderConfigKey) {
          this.decoderGeneration = packet.generation;
          this.awaitingKeyframe = false;
          if (packet.generation > this._committedGeneration) {
            this.candidateIdrSeenForGen.delete(packet.generation);
            this.candidateIdrSeqForGen.delete(packet.generation);
            this.candidateIdrEmittedForGen.delete(packet.generation);
            this.uncommittedAcks = this.uncommittedAcks.filter(
              (a) => a.generation !== packet.generation
            );
          }
          this.submitPacketToDecoder(packet);
          return;
        }
      }
      this.startConfigureForGeneration(packet);
      return;
    }

    // Active configured decoder for this generation; reconfigure if keyframe changed avcC/dimensions
    if (packet.isKeyframe && packet.codecConfig.byteLength >= 4) {
      const key = this.makeConfigKeySafe(packet);
      if (key === null) {
        return;
      }
      if (key !== this.decoderConfigKey) {
        this.startConfigureForGeneration(packet);
        return;
      }
    }

    this.submitPacketToDecoder(packet);
  }

  /**
   * Retire any HW decoder & pending state belonging to generations `< newGeneration`.
   * Called when Host falls back to Tile at `newGeneration`.
   */
  retireGeneration(newGeneration: number): void {
    if (newGeneration > this._activeGeneration) {
      this._activeGeneration = newGeneration;
    }
    this.configEpoch += 1;
    this.configuringGeneration = 0;
    this.configuringConfigKey = "";
    this.pendingPacketsForConfiguringGen = [];
    this.awaitingKeyframe = true;
    this.pruneStaleLedgerEntries(newGeneration);

    if (this.decoder && this.decoderGeneration < newGeneration) {
      this.closeActiveDecoder();
    }
  }

  /**
   * Reset transient in-flight queues and close any open decoder when the localhost WS
   * bridge closes/reconnects so we release GPU resources and wait cleanly for the rollover IDR.
   */
  resetForReconnect(): void {
    this.configEpoch += 1;
    this.configuringGeneration = 0;
    this.configuringConfigKey = "";
    this.pendingPacketsForConfiguringGen = [];
    this.awaitingKeyframe = true;
    this.uncommittedAcks = [];
    this.deferredAcks = [];
    this.pendingDecodeMeta.clear();
    this.pendingDecodeMetaCount = 0;
    this.clearUncommittedCandidateTracking();
    this.closeActiveDecoder();
  }

  dispose(): void {
    this.disposed = true;
    this.configEpoch += 1;
    this.configuringGeneration = 0;
    this.configuringConfigKey = "";
    this.pendingPacketsForConfiguringGen = [];
    this.uncommittedAcks = [];
    this.deferredAcks = [];
    this.pendingDecodeMeta.clear();
    this.pendingDecodeMetaCount = 0;
    this.candidateIdrSeenForGen.clear();
    this.candidateIdrSeqForGen.clear();
    this.candidateIdrEmittedForGen.clear();
    this.fallbackReportedForGen.clear();
    this.closeActiveDecoder();
  }

  private clearUncommittedCandidateTracking(): void {
    for (const gen of this.candidateIdrSeenForGen) {
      if (gen > this._committedGeneration) {
        this.candidateIdrSeenForGen.delete(gen);
      }
    }
    for (const gen of this.candidateIdrSeqForGen.keys()) {
      if (gen > this._committedGeneration) {
        this.candidateIdrSeqForGen.delete(gen);
      }
    }
    for (const gen of this.candidateIdrEmittedForGen) {
      if (gen > this._committedGeneration) {
        this.candidateIdrEmittedForGen.delete(gen);
      }
    }
  }

  private closeActiveDecoder(): void {
    const existing = this.decoder;
    this.decoder = null;
    this.activeDecoderInstanceId = 0;
    this.decoderGeneration = 0;
    this.decoderConfigKey = "";
    this.activeHwAcceleration = null;
    this.lastChunkTimestamp = -1;
    this.pendingDecodeMeta.clear();
    this.pendingDecodeMetaCount = 0;
    if (existing) {
      try {
        existing.close();
      } catch {
        // Ignore close errors on already-closed decoders
      }
    }
  }

  private pruneStaleLedgerEntries(minGen: number): void {
    this.uncommittedAcks = this.uncommittedAcks.filter((item) => item.generation >= minGen);
    this.deferredAcks = this.deferredAcks.filter((item) => item.generation >= minGen);
    for (const [ts, list] of this.pendingDecodeMeta.entries()) {
      const kept = list.filter((m) => m.generation >= minGen);
      this.pendingDecodeMetaCount -= list.length - kept.length;
      if (kept.length === 0) {
        this.pendingDecodeMeta.delete(ts);
      } else {
        this.pendingDecodeMeta.set(ts, kept);
      }
    }
    for (const gen of this.candidateIdrSeenForGen) {
      if (gen < minGen) {
        this.candidateIdrSeenForGen.delete(gen);
      }
    }
    for (const gen of this.candidateIdrSeqForGen.keys()) {
      if (gen < minGen) {
        this.candidateIdrSeqForGen.delete(gen);
      }
    }
    for (const gen of this.candidateIdrEmittedForGen) {
      if (gen < minGen) {
        this.candidateIdrEmittedForGen.delete(gen);
      }
    }
  }

  private makeConfigKeySafe(packet: SlhvPacket): string | null {
    try {
      const codec = codecStringFromAvcC(packet.codecConfig);
      return `${codec}:${packet.width}x${packet.height}:${bytesToHex(packet.codecConfig)}`;
    } catch (err) {
      this.triggerFallback(
        packet.generation,
        err instanceof Error ? err.message : "Invalid ISO avcC record"
      );
      return null;
    }
  }

  private startConfigureForGeneration(packet: SlhvPacket): void {
    if (typeof VideoDecoder === "undefined" || typeof EncodedVideoChunk === "undefined") {
      this.triggerFallback(packet.generation, "WebCodecs VideoDecoder is unavailable");
      return;
    }

    let codec: string;
    try {
      codec = codecStringFromAvcC(packet.codecConfig);
    } catch (err) {
      this.triggerFallback(
        packet.generation,
        err instanceof Error ? err.message : "Invalid ISO avcC record"
      );
      return;
    }

    const configKey = `${codec}:${packet.width}x${packet.height}:${bytesToHex(packet.codecConfig)}`;
    const epoch = ++this.configEpoch;
    const gen = packet.generation;
    if (gen > this._committedGeneration) {
      this.candidateIdrSeenForGen.delete(gen);
      this.candidateIdrSeqForGen.delete(gen);
      this.candidateIdrEmittedForGen.delete(gen);
      this.uncommittedAcks = this.uncommittedAcks.filter((a) => a.generation !== gen);
    }
    this.configuringGeneration = gen;
    this.configuringConfigKey = configKey;
    this.pendingPacketsForConfiguringGen = [packet];

    // Copy avcC into a standalone ArrayBuffer with byteOffset 0 for strict WebCodecs compatibility
    const description = packet.codecConfig.slice();
    const primaryConfig: VideoDecoderConfig = {
      codec,
      codedWidth: packet.width,
      codedHeight: packet.height,
      description,
      optimizeForLatency: true,
      hardwareAcceleration: this.preferredHwAccel,
    };

    void this.configureDecoderAsync(epoch, gen, configKey, primaryConfig);
  }

  private async configureDecoderAsync(
    epoch: number,
    gen: number,
    configKey: string,
    primaryConfig: VideoDecoderConfig
  ): Promise<void> {
    let acceptedConfig: VideoDecoderConfig | null = null;

    if (typeof VideoDecoder.isConfigSupported === "function") {
      if (await isConfigSupportedSafe(primaryConfig)) {
        acceptedConfig = primaryConfig;
      } else if (primaryConfig.hardwareAcceleration === "prefer-hardware") {
        const fallbackConfig: VideoDecoderConfig = {
          ...primaryConfig,
          hardwareAcceleration: "no-preference",
        };
        if (await isConfigSupportedSafe(fallbackConfig)) {
          acceptedConfig = fallbackConfig;
        }
      }
    } else {
      acceptedConfig = primaryConfig;
    }

    if (this.disposed || epoch !== this.configEpoch || gen < this._activeGeneration) {
      return;
    }

    if (!acceptedConfig) {
      this.configuringGeneration = 0;
      this.configuringConfigKey = "";
      this.pendingPacketsForConfiguringGen = [];
      this.closeActiveDecoder();
      this.triggerFallback(
        gen,
        `WebCodecs unsupported config: ${primaryConfig.codec} ${primaryConfig.codedWidth}x${primaryConfig.codedHeight}`
      );
      return;
    }

    const instanceId = ++this.nextDecoderInstanceId;
    let freshDecoder: VideoDecoder;
    try {
      freshDecoder = new VideoDecoder({
        output: (frame) => this.handleDecoderOutput(instanceId, frame),
        error: (err) => this.handleDecoderError(instanceId, err),
      });
      freshDecoder.ondequeue = () => this.handleDecoderDequeue(instanceId, freshDecoder);
      freshDecoder.configure(acceptedConfig);
    } catch (err) {
      this.configuringGeneration = 0;
      this.configuringConfigKey = "";
      this.pendingPacketsForConfiguringGen = [];
      this.closeActiveDecoder();
      this.triggerFallback(
        gen,
        err instanceof Error ? err.message : `VideoDecoder configure failed: ${String(err)}`
      );
      return;
    }

    if (this.disposed || epoch !== this.configEpoch || gen < this._activeGeneration) {
      try {
        freshDecoder.close();
      } catch {
        // ignore
      }
      return;
    }

    // Only replace and close the previous decoder once the fresh decoder is configured
    const previousDecoder = this.decoder;
    this.decoder = freshDecoder;
    this.activeDecoderInstanceId = instanceId;
    this.decoderGeneration = gen;
    this.decoderConfigKey = configKey;
    this.activeHwAcceleration = acceptedConfig.hardwareAcceleration ?? "no-preference";
    this.lastChunkTimestamp = -1;
    this.pendingDecodeMeta.clear();
    this.pendingDecodeMetaCount = 0;
    this.configuringGeneration = 0;
    this.configuringConfigKey = "";
    this.awaitingKeyframe = false;

    if (previousDecoder && previousDecoder !== freshDecoder) {
      try {
        previousDecoder.close();
      } catch {
        // ignore
      }
    }

    const queued = this.pendingPacketsForConfiguringGen;
    this.pendingPacketsForConfiguringGen = [];
    for (const pkt of queued) {
      if (this.disposed || this.decoder !== freshDecoder || pkt.generation < this._activeGeneration) {
        break;
      }
      this.submitPacketToDecoder(pkt);
    }
  }

  private submitPacketToDecoder(packet: SlhvPacket): void {
    const decoder = this.decoder;
    if (
      this.disposed ||
      !decoder ||
      decoder.state !== "configured" ||
      this.decoderGeneration !== packet.generation
    ) {
      return;
    }

    const wirePts = Number(packet.ptsUs);
    const decodeTimestamp =
      Number.isFinite(wirePts) && wirePts > this.lastChunkTimestamp
        ? wirePts
        : this.lastChunkTimestamp + 1;
    this.lastChunkTimestamp = decodeTimestamp;

    const isUncommittedGen = packet.generation > this._committedGeneration;
    const isCandidateIdr =
      isUncommittedGen &&
      packet.isKeyframe &&
      !this.candidateIdrSeenForGen.has(packet.generation);

    if (isCandidateIdr) {
      this.candidateIdrSeenForGen.add(packet.generation);
      this.candidateIdrSeqForGen.set(packet.generation, packet.frameSeq);
    }

    const meta: PendingDecodeMeta = {
      generation: packet.generation,
      frameSeq: packet.frameSeq,
      ptsUs: packet.ptsUs,
      displayId: packet.displayId,
      width: packet.width,
      height: packet.height,
      submitMs: this.nowMs(),
      isCandidateIdr,
    };

    this.recordPendingMeta(decodeTimestamp, meta);

    try {
      const chunk = new EncodedVideoChunk({
        type: packet.isKeyframe ? "key" : "delta",
        timestamp: decodeTimestamp,
        data: packet.data,
      });
      decoder.decode(chunk);
    } catch (err) {
      this.handleDecoderError(this.activeDecoderInstanceId, err);
      return;
    }

    if (isCandidateIdr) {
      // Strictly withhold candidate IDR ACK until WebGL2 uploads & draws the decoded VideoFrame
      this.uncommittedAcks.push({
        generation: packet.generation,
        frameSeq: packet.frameSeq,
      });
      return;
    }

    if (packet.generation > this._committedGeneration) {
      // Hold subsequent frames of an uncommitted generation behind candidate IDR draw commit
      this.deferredAcks.push({
        generation: packet.generation,
        frameSeq: packet.frameSeq,
      });
      return;
    }

    // Steady-state frame on an already-committed generation: bounded WebCodecs backpressure
    if (
      this.deferredAcks.length === 0 &&
      decoder.decodeQueueSize <= MAX_DECODE_QUEUE_FOR_IMMEDIATE_ACK
    ) {
      this.options.onHwAck(packet.generation, packet.frameSeq);
    } else {
      this.deferredAcks.push({
        generation: packet.generation,
        frameSeq: packet.frameSeq,
      });
    }
  }

  private recordPendingMeta(timestamp: number, meta: PendingDecodeMeta): void {
    if (this.pendingDecodeMetaCount >= MAX_PENDING_META_ENTRIES) {
      const oldestKey = this.pendingDecodeMeta.keys().next().value;
      if (oldestKey !== undefined) {
        const list = this.pendingDecodeMeta.get(oldestKey);
        if (list) {
          this.pendingDecodeMetaCount -= list.length;
        }
        this.pendingDecodeMeta.delete(oldestKey);
      }
    }
    const existing = this.pendingDecodeMeta.get(timestamp);
    if (existing) {
      existing.push(meta);
    } else {
      this.pendingDecodeMeta.set(timestamp, [meta]);
    }
    this.pendingDecodeMetaCount += 1;
  }

  private takePendingMeta(
    decoderGen: number,
    timestamp: number
  ): PendingDecodeMeta | undefined {
    const list = this.pendingDecodeMeta.get(timestamp);
    if (list && list.length > 0) {
      const idx = list.findIndex((m) => m.generation === decoderGen);
      if (idx !== -1) {
        const [matched] = list.splice(idx, 1);
        this.pendingDecodeMetaCount = Math.max(0, this.pendingDecodeMetaCount - 1);
        if (list.length === 0) {
          this.pendingDecodeMeta.delete(timestamp);
        }
        return matched;
      }
    }
    return undefined;
  }

  private flushDeferredAcks(): void {
    const decoder = this.decoder;
    if (this.disposed || !decoder) return;

    while (
      this.deferredAcks.length > 0 &&
      decoder.decodeQueueSize <= MAX_DECODE_QUEUE_FOR_IMMEDIATE_ACK
    ) {
      const next = this.deferredAcks[0];
      if (next.generation < this._activeGeneration) {
        this.deferredAcks.shift();
        continue;
      }
      if (next.generation > this._committedGeneration) {
        // Still waiting for candidate generation draw commit
        break;
      }
      this.deferredAcks.shift();
      this.options.onHwAck(next.generation, next.frameSeq);
    }
  }

  private handleDecoderDequeue(instanceId: number, sourceDecoder: VideoDecoder): void {
    const decoderGen = this.decoderGeneration;
    if (
      this.disposed ||
      this.decoder !== sourceDecoder ||
      instanceId !== this.activeDecoderInstanceId ||
      decoderGen !== this._activeGeneration ||
      decoderGen !== this._committedGeneration
    ) {
      return;
    }
    this.flushDeferredAcks();
  }

  private handleDecoderOutput(instanceId: number, frame: VideoFrame): void {
    const decoderGen = this.decoderGeneration;
    if (
      this.disposed ||
      instanceId !== this.activeDecoderInstanceId ||
      decoderGen === 0 ||
      decoderGen < this._activeGeneration
    ) {
      try {
        frame.close();
      } catch {
        // ignore close errors on stale frames
      }
      return;
    }

    const pending = this.takePendingMeta(decoderGen, frame.timestamp);
    if (pending === undefined) {
      // Trailing old-gen output pruned on rollover or unmatched output: close & drop strictly
      try {
        frame.close();
      } catch {
        // ignore close errors on stale/unmatched frames
      }
      return;
    }

    const decodeMs = Math.max(0, this.nowMs() - pending.submitMs);
    if (Number.isFinite(decodeMs)) {
      this.lastDecodeMs = decodeMs;
    }

    const width =
      pending.width > 0 ? pending.width : frame.displayWidth || frame.codedWidth || 0;
    const height =
      pending.height > 0 ? pending.height : frame.displayHeight || frame.codedHeight || 0;

    let isCandidateIdr = false;
    if (pending.isCandidateIdr && !this.candidateIdrEmittedForGen.has(decoderGen)) {
      isCandidateIdr = true;
      this.candidateIdrEmittedForGen.add(decoderGen);
    }

    const meta: DecodedHwFrameMeta = {
      generation: decoderGen,
      frameSeq: pending.frameSeq,
      ptsUs: pending.ptsUs,
      displayId: pending.displayId,
      width,
      height,
      decodeMs,
      isCandidateIdr,
    };

    // If this generation is already committed, drain backpressured ACKs now that queue size decreased
    if (this._committedGeneration === decoderGen) {
      this.flushDeferredAcks();
    }

    let drawnCalled = false;
    const onDrawn = () => {
      if (drawnCalled || this.disposed || decoderGen < this._activeGeneration) {
        return;
      }
      drawnCalled = true;
      if (decoderGen > this._committedGeneration) {
        // Strictly promote & ACK an uncommitted generation ONLY from its exact candidate IDR's draw!
        if (!meta.isCandidateIdr) {
          return;
        }
        this._committedGeneration = decoderGen;
        const expectedIdrSeq = this.candidateIdrSeqForGen.get(decoderGen) ?? meta.frameSeq;
        const candidateAcks = this.uncommittedAcks.filter((a) => a.generation === decoderGen);
        this.uncommittedAcks = this.uncommittedAcks.filter((a) => a.generation > decoderGen);
        this.candidateIdrSeqForGen.delete(decoderGen);
        if (candidateAcks.length > 0) {
          for (const ack of candidateAcks) {
            this.options.onHwAck(ack.generation, ack.frameSeq);
          }
        } else {
          this.options.onHwAck(decoderGen, expectedIdrSeq);
        }
        this.flushDeferredAcks();
      }
    };

    try {
      this.options.onDecodedFrame(frame, meta, onDrawn);
    } catch {
      try {
        frame.close();
      } catch {
        // ignore
      }
    }
  }

  private handleDecoderError(instanceId: number, err: unknown): void {
    const decoderGen = this.decoderGeneration;
    if (
      this.disposed ||
      instanceId !== this.activeDecoderInstanceId ||
      decoderGen < this._activeGeneration
    ) {
      return;
    }
    this.configEpoch += 1;
    this.configuringGeneration = 0;
    this.configuringConfigKey = "";
    this.pendingPacketsForConfiguringGen = [];
    this.uncommittedAcks = [];
    this.deferredAcks = [];
    this.pendingDecodeMeta.clear();
    this.pendingDecodeMetaCount = 0;
    this.clearUncommittedCandidateTracking();
    this.awaitingKeyframe = true;
    this.closeActiveDecoder();

    const reason = err instanceof Error ? err.message : String(err);
    this.triggerFallback(decoderGen, reason);
  }

  private triggerFallback(generation: number, reason: string): void {
    if (this.disposed || this.fallbackReportedForGen.has(generation)) {
      return;
    }
    this.fallbackReportedForGen.add(generation);
    this.options.onFallbackToTile(reason);
  }
}
