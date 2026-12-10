import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { RemoteHud } from "../../components/RemoteHud";
import {
  SessionLiveSettingsCoordinator,
  SessionMediaCommitCoordinator,
  computeEffectiveTargetFps,
  computeRequestedMode,
  computeTargetDimensions,
  computeUncoveredLiveMode,
  handoffFailedHw2dDrawToWebGl,
  shouldShowHw2dCanvas,
} from "../../components/RemoteSessionWindow";
import { HwVideo2DCanvasPresenter } from "../hwCanvasRenderer";
import {
  HwVideoDecoderController,
  MAX_DECODE_QUEUE_FOR_IMMEDIATE_ACK,
  type DecodedHwFrameMeta,
  type WebCodecsCapabilityProbeResult,
  probeWebCodecsCapabilities,
} from "../hwVideoRenderer";
import {
  SLHV_FLAG_GENERATION_CHANGED,
  SLHV_FLAG_KEYFRAME,
  SLVF_FLAG_FULL_SNAPSHOT,
  SLVF_FLAG_GENERATION_CHANGED,
  type SlhvPacket,
  type SlvfPacket,
} from "../slvfProtocol";
import type {
  DisplayInfo,
  HostCapabilities,
  HwVideoModeCap,
  SessionTelemetry,
} from "../tauriApi";
import { WebGl2FrameRenderer } from "../webglRenderer";

interface MockVideoFrame {
  timestamp: number;
  codedWidth: number;
  codedHeight: number;
  displayWidth: number;
  displayHeight: number;
  closed: boolean;
  close: ReturnType<typeof vi.fn>;
}

function createMockFrame(timestamp: number, width = 2560, height = 1440): MockVideoFrame {
  const frame: MockVideoFrame = {
    timestamp,
    codedWidth: width,
    codedHeight: height,
    displayWidth: width,
    displayHeight: height,
    closed: false,
    close: vi.fn(),
  };
  frame.close.mockImplementation(() => {
    frame.closed = true;
  });
  return frame;
}

class MockEncodedVideoChunk {
  readonly type: EncodedVideoChunkType;
  readonly timestamp: number;
  readonly data: Uint8Array;

  constructor(init: EncodedVideoChunkInit) {
    this.type = init.type;
    this.timestamp = init.timestamp;
    this.data =
      init.data instanceof Uint8Array
        ? new Uint8Array(init.data)
        : ArrayBuffer.isView(init.data)
          ? new Uint8Array(init.data.buffer, init.data.byteOffset, init.data.byteLength)
          : new Uint8Array(init.data);
  }
}

class MockVideoDecoder {
  static instances: MockVideoDecoder[] = [];
  static supportCheck: (config: VideoDecoderConfig) => Promise<VideoDecoderSupport> = async (
    config
  ) => ({
    supported: true,
    config,
  });

  static isConfigSupported(config: VideoDecoderConfig): Promise<VideoDecoderSupport> {
    return MockVideoDecoder.supportCheck(config);
  }

  state: CodecState = "unconfigured";
  decodeQueueSize = 0;
  configuredWith: VideoDecoderConfig | null = null;
  decodedChunks: MockEncodedVideoChunk[] = [];
  closed = false;
  ondequeue: ((ev: Event) => void) | null = null;

  readonly outputCb: (frame: VideoFrame) => void;
  readonly errorCb: (err: DOMException) => void;

  constructor(init: VideoDecoderInit) {
    this.outputCb = init.output;
    this.errorCb = init.error;
    MockVideoDecoder.instances.push(this);
  }

  configure(config: VideoDecoderConfig): void {
    this.configuredWith = config;
    this.state = "configured";
  }

  decode(chunk: EncodedVideoChunk): void {
    if (this.state !== "configured") {
      throw new Error("Decoder not configured");
    }
    this.decodedChunks.push(chunk as unknown as MockEncodedVideoChunk);
    this.decodeQueueSize += 1;
  }

  emitDequeue(): void {
    if (this.decodeQueueSize > 0) {
      this.decodeQueueSize -= 1;
    }
    this.ondequeue?.(new Event("dequeue"));
  }

  emitOutput(frame: MockVideoFrame): void {
    if (this.decodeQueueSize > 0) {
      this.decodeQueueSize -= 1;
    }
    this.outputCb(frame as unknown as VideoFrame);
  }

  emitError(message: string): void {
    this.state = "closed";
    this.errorCb(new DOMException(message, "EncodingError"));
  }

  close(): void {
    this.closed = true;
    this.state = "closed";
  }
}

const VALID_AVCC_HIGH_L60 = new Uint8Array([0x01, 0x64, 0x00, 0x3c, 0xff, 0xe1]);

function makeSlvfPacket(overrides: Partial<SlvfPacket> = {}): SlvfPacket {
  return {
    frameSeq: 1n,
    width: 1920,
    height: 1080,
    generation: 1,
    tileCount: 1,
    flags: SLVF_FLAG_FULL_SNAPSHOT | SLVF_FLAG_GENERATION_CHANGED,
    isFullSnapshot: true,
    isGenerationChanged: true,
    tiles: [
      {
        x: 0,
        y: 0,
        w: 4,
        h: 4,
        rgba: new Uint8Array(4 * 4 * 4),
      },
    ],
    ...overrides,
  };
}

function makeSlhvPacket(overrides: Partial<SlhvPacket> = {}): SlhvPacket {
  return {
    frameSeq: 10n,
    ptsUs: 100_000n,
    displayId: 2,
    width: 2560,
    height: 1440,
    generation: 2,
    flags: SLHV_FLAG_KEYFRAME | SLHV_FLAG_GENERATION_CHANGED,
    isKeyframe: true,
    isGenerationChanged: true,
    codecConfig: VALID_AVCC_HIGH_L60,
    data: new Uint8Array([0x00, 0x00, 0x00, 0x02, 0x65, 0x88]),
    ...overrides,
  };
}

async function flushMicrotasks(): Promise<void> {
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
}

describe("hwVideoRenderer — WebCodecs probe & HwVideoDecoderController", () => {
  const origVideoDecoder = globalThis.VideoDecoder;
  const origEncodedVideoChunk = globalThis.EncodedVideoChunk;

  beforeEach(() => {
    MockVideoDecoder.instances = [];
    MockVideoDecoder.supportCheck = async (config) => ({ supported: true, config });
    (globalThis as Record<string, unknown>).VideoDecoder = MockVideoDecoder;
    (globalThis as Record<string, unknown>).EncodedVideoChunk = MockEncodedVideoChunk;
  });

  afterEach(() => {
    if (origVideoDecoder === undefined) {
      delete (globalThis as Record<string, unknown>).VideoDecoder;
    } else {
      globalThis.VideoDecoder = origVideoDecoder;
    }
    if (origEncodedVideoChunk === undefined) {
      delete (globalThis as Record<string, unknown>).EncodedVideoChunk;
    } else {
      globalThis.EncodedVideoChunk = origEncodedVideoChunk;
    }
    vi.restoreAllMocks();
  });

  it("returns unsupported cleanly when VideoDecoder is unavailable", async () => {
    delete (globalThis as Record<string, unknown>).VideoDecoder;
    const res = await probeWebCodecsCapabilities();
    expect(res).toEqual({
      supported: false,
      acceptedProfiles: [],
      supportedModes: [],
    });
  });

  it("probes profiles, level ceilings, mode tiers, extraModes, and falls back to no-preference only when prefer-hardware fails", async () => {
    // Reject prefer-hardware completely, accept no-preference up to level 52 (0x34)
    MockVideoDecoder.supportCheck = async (config) => {
      if (config.hardwareAcceleration === "prefer-hardware") {
        return { supported: false, config };
      }
      const levelHex = config.codec.slice(-2);
      const level = Number.parseInt(levelHex, 16);
      return { supported: level <= 52, config };
    };

    const res = await probeWebCodecsCapabilities([
      { max_width: 2560, max_height: 1664, max_fps: 60 },
    ]);

    expect(res.supported).toBe(true);
    expect(res.acceptedProfiles).toEqual([
      { profile_idc: 0x64, constraint_flags: 0x00, max_level_idc: 52 },
      { profile_idc: 0x4d, constraint_flags: 0x00, max_level_idc: 52 },
      { profile_idc: 0x42, constraint_flags: 0xe0, max_level_idc: 52 },
    ]);
    // At level 52: 3840x2160@60, 2560x1440@144, 1920x1080@165, and extra 2560x1664@60 pass;
    // 3840x2160@120 and 2560x1440@165 require level 60 and are excluded.
    expect(res.supportedModes).toEqual(
      expect.arrayContaining([
        { max_width: 3840, max_height: 2160, max_fps: 60 },
        { max_width: 2560, max_height: 1440, max_fps: 144 },
        { max_width: 1920, max_height: 1080, max_fps: 165 },
        { max_width: 2560, max_height: 1664, max_fps: 60 },
      ])
    );
    expect(
      res.supportedModes.find((m) => m.max_width === 2560 && m.max_height === 1440)?.max_fps
    ).toBe(144);
    expect(
      res.supportedModes.find((m) => m.max_width === 3840 && m.max_height === 2160)?.max_fps
    ).toBe(60);
  });

  it("withholds candidate first-IDR ACK until onDrawn fires, then streams steady-state bounded backpressure ACKs", async () => {
    let clockMs = 100;
    const decodedCalls: Array<{
      frame: MockVideoFrame;
      meta: DecodedHwFrameMeta;
      onDrawn: () => void;
    }> = [];
    const acks: Array<{ generation: number; frameSeq: bigint }> = [];
    const fallbacks: string[] = [];

    const controller = new HwVideoDecoderController({
      onDecodedFrame: (frame, meta, onDrawn) => {
        decodedCalls.push({
          frame: frame as unknown as MockVideoFrame,
          meta,
          onDrawn,
        });
      },
      onHwAck: (generation, frameSeq) => {
        acks.push({ generation, frameSeq });
      },
      onFallbackToTile: (reason) => {
        fallbacks.push(reason);
      },
      nowMs: () => clockMs,
    });

    // Send candidate generation 2 IDR + queued delta frame while async configure resolves
    controller.handleSlhvPacket(makeSlhvPacket({ generation: 2, frameSeq: 10n, ptsUs: 1000n }));
    controller.handleSlhvPacket(
      makeSlhvPacket({
        generation: 2,
        frameSeq: 11n,
        ptsUs: 2000n,
        flags: 0,
        isKeyframe: false,
        isGenerationChanged: false,
        codecConfig: new Uint8Array(0),
      })
    );
    await flushMicrotasks();

    expect(MockVideoDecoder.instances).toHaveLength(1);
    const dec = MockVideoDecoder.instances[0];
    expect(dec.configuredWith?.codec).toBe("avc1.64003C");
    expect(dec.decodedChunks).toHaveLength(2);
    // CRITICAL: Neither candidate IDR nor queued delta frame is ACKed before first draw!
    expect(acks).toEqual([]);
    expect(controller.committedGeneration).toBe(0);

    // Decoder outputs candidate IDR frame
    clockMs = 104.5;
    const idrFrame = createMockFrame(1000);
    dec.emitOutput(idrFrame);
    expect(decodedCalls).toHaveLength(1);
    expect(decodedCalls[0].meta.isCandidateIdr).toBe(true);
    expect(decodedCalls[0].meta.decodeMs).toBeCloseTo(4.5, 4);
    expect(decodedCalls[0].meta.displayId).toBe(2);
    // Still NOT ACKed until WebGL2 invokes onDrawn!
    expect(acks).toEqual([]);
    expect(controller.committedGeneration).toBe(0);

    // WebGL2 uploads & draws candidate IDR -> invokes onDrawn
    decodedCalls[0].onDrawn();
    expect(controller.committedGeneration).toBe(2);
    // Candidate IDR ACK (10n) fires first, then queued delta ACK (11n) drains since queueSize <= 3
    expect(acks).toEqual([
      { generation: 2, frameSeq: 10n },
      { generation: 2, frameSeq: 11n },
    ]);

    // Steady-state frame with decodeQueueSize <= 3 -> immediate ACK
    controller.handleSlhvPacket(
      makeSlhvPacket({
        generation: 2,
        frameSeq: 12n,
        ptsUs: 3000n,
        flags: 0,
        isKeyframe: false,
        isGenerationChanged: false,
        codecConfig: new Uint8Array(0),
      })
    );
    expect(acks).toHaveLength(3);
    expect(acks[2]).toEqual({ generation: 2, frameSeq: 12n });

    // Backpressure test: push decodeQueueSize above threshold -> ACK deferred until output drains <= threshold
    dec.decodeQueueSize = MAX_DECODE_QUEUE_FOR_IMMEDIATE_ACK; // Next decode() makes decodeQueueSize === threshold + 1
    controller.handleSlhvPacket(
      makeSlhvPacket({
        generation: 2,
        frameSeq: 13n,
        ptsUs: 4000n,
        flags: 0,
        isKeyframe: false,
        isGenerationChanged: false,
        codecConfig: new Uint8Array(0),
      })
    );
    expect(dec.decodeQueueSize).toBe(MAX_DECODE_QUEUE_FOR_IMMEDIATE_ACK + 1);
    expect(acks).toHaveLength(3); // Held back by WebCodecs decodeQueueSize > threshold

    // Output drains decodeQueueSize -> deferred ACK flushes immediately!
    dec.emitOutput(createMockFrame(3000));
    expect(dec.decodeQueueSize).toBe(MAX_DECODE_QUEUE_FOR_IMMEDIATE_ACK);
    expect(acks).toHaveLength(4);
    expect(acks[3]).toEqual({ generation: 2, frameSeq: 13n });
    expect(fallbacks).toEqual([]);

    controller.dispose();
    expect(dec.closed).toBe(true);
  });

  it("closes stale-generation frames immediately and retires old decoders cleanly", async () => {
    const onDecodedFrame = vi.fn();
    const onHwAck = vi.fn();
    const onFallbackToTile = vi.fn();

    const controller = new HwVideoDecoderController({
      onDecodedFrame,
      onHwAck,
      onFallbackToTile,
    });

    // Configure generation 2
    controller.handleSlhvPacket(makeSlhvPacket({ generation: 2, frameSeq: 1n, ptsUs: 100n }));
    await flushMicrotasks();
    const decGen2 = MockVideoDecoder.instances[0];
    expect(decGen2.closed).toBe(false);

    // Host falls back to Tile at generation 3
    controller.retireGeneration(3);
    expect(decGen2.closed).toBe(true);
    expect(controller.activeGeneration).toBe(3);

    // Late output callback from retired generation 2 decoder MUST close frame and drop it
    const staleFrame = createMockFrame(100);
    decGen2.emitOutput(staleFrame);
    expect(staleFrame.closed).toBe(true);
    expect(onDecodedFrame).not.toHaveBeenCalled();
    expect(onHwAck).not.toHaveBeenCalled();

    // Late error callback from retired generation 2 decoder MUST NOT trigger Tile fallback
    decGen2.emitError("stale gen error");
    expect(onFallbackToTile).not.toHaveBeenCalled();

    // Stale packet from generation 2 is dropped silently
    controller.handleSlhvPacket(makeSlhvPacket({ generation: 2, frameSeq: 2n, ptsUs: 200n }));
    await flushMicrotasks();
    expect(MockVideoDecoder.instances).toHaveLength(1);

    controller.dispose();
  });

  it("triggers onFallbackToTile on VideoDecoder runtime error and on isConfigSupported rejection", async () => {
    const onFallbackToTile = vi.fn();
    const controller = new HwVideoDecoderController({
      onDecodedFrame: vi.fn(),
      onHwAck: vi.fn(),
      onFallbackToTile,
    });

    // Runtime decoder error triggers fallback and closes failing decoder
    controller.handleSlhvPacket(makeSlhvPacket({ generation: 2, frameSeq: 1n }));
    await flushMicrotasks();
    const dec = MockVideoDecoder.instances[0];
    dec.emitError("Hardware decoder lost");
    expect(dec.closed).toBe(true);
    expect(onFallbackToTile).toHaveBeenCalledTimes(1);
    expect(onFallbackToTile).toHaveBeenCalledWith(expect.stringContaining("Hardware decoder lost"));

    // Subsequent generation rejected by isConfigSupported triggers fallback cleanly
    MockVideoDecoder.supportCheck = async (config) => ({ supported: false, config });
    controller.handleSlhvPacket(makeSlhvPacket({ generation: 3, frameSeq: 1n }));
    await flushMicrotasks();
    expect(onFallbackToTile).toHaveBeenCalledTimes(2);
    expect(onFallbackToTile).toHaveBeenLastCalledWith(
      expect.stringContaining("WebCodecs unsupported config")
    );

    controller.dispose();
  });

  it("F-005: probes all eligible profiles across all candidate modes and builds a strictly compatible (acceptedProfiles x supportedModes) envelope", async () => {
    const probedCalls: Array<{ codec: string; width: number; height: number }> = [];
    // High (0x64) supports ONLY 1920x1080@60 (rejects 4K/1440p/1664p even at high level);
    // Main (0x4D) supports all tiers up to level 52 including 3840x2160@60, 2560x1440@144,
    // 1920x1080@165, and extraMode 2560x1664@60;
    // Constrained Baseline (0x42) supports ONLY 1920x1080@60.
    const checkSupport = (config: VideoDecoderConfig): boolean => {
      const profileHex = config.codec.slice(5, 7);
      const level = Number.parseInt(config.codec.slice(9, 11), 16);
      const w = config.codedWidth ?? 0;
      const h = config.codedHeight ?? 0;
      if (profileHex === "64" || profileHex === "42") {
        return w <= 1920 && h <= 1080 && level <= 42;
      }
      if (profileHex === "4D") {
        return level <= 52;
      }
      return false;
    };

    MockVideoDecoder.supportCheck = async (config) => {
      probedCalls.push({
        codec: config.codec,
        width: config.codedWidth ?? 0,
        height: config.codedHeight ?? 0,
      });
      return { supported: checkSupport(config), config };
    };

    // Case A: Requesting 2560x1664@60 -> must NOT short-circuit on High; selects Main ONLY
    // and excludes High & Baseline because neither confirmed all modes in supportedModes.
    const highResProbe = await probeWebCodecsCapabilities([
      { max_width: 2560, max_height: 1664, max_fps: 60 },
    ]);
    expect(highResProbe.supported).toBe(true);
    expect(highResProbe.acceptedProfiles).toEqual([
      { profile_idc: 0x4d, constraint_flags: 0x00, max_level_idc: 52 },
    ]);
    expect(highResProbe.supportedModes).toEqual(
      expect.arrayContaining([
        { max_width: 3840, max_height: 2160, max_fps: 60 },
        { max_width: 2560, max_height: 1440, max_fps: 144 },
        { max_width: 1920, max_height: 1080, max_fps: 165 },
        { max_width: 2560, max_height: 1664, max_fps: 60 },
      ])
    );
    // Exhaustive Cartesian invariant: EVERY (profile, mode) pair was individually confirmed!
    for (const p of highResProbe.acceptedProfiles) {
      for (const m of highResProbe.supportedModes) {
        const prefix = `avc1.${p.profile_idc.toString(16).toUpperCase().padStart(2, "0")}${p.constraint_flags.toString(16).toUpperCase().padStart(2, "0")}`;
        const matchingCall = probedCalls.find(
          (c) =>
            c.codec.startsWith(prefix) &&
            c.width === m.max_width &&
            c.height === m.max_height &&
            checkSupport({ codec: c.codec, codedWidth: c.width, codedHeight: c.height })
        );
        expect(matchingCall).toBeDefined();
      }
    }

    // Case B: Requesting 1920x1080@60 -> High (highest priority) covers it, and Main & Baseline
    // ALSO individually confirmed 1920x1080@60, so all 3 are strictly compatible with [1920x1080@60].
    const fhdProbe = await probeWebCodecsCapabilities([
      { max_width: 1920, max_height: 1080, max_fps: 60 },
    ]);
    expect(fhdProbe.supported).toBe(true);
    expect(fhdProbe.supportedModes).toEqual([{ max_width: 1920, max_height: 1080, max_fps: 60 }]);
    expect(fhdProbe.acceptedProfiles).toEqual([
      { profile_idc: 0x64, constraint_flags: 0x00, max_level_idc: 42 },
      { profile_idc: 0x4d, constraint_flags: 0x00, max_level_idc: 52 },
      { profile_idc: 0x42, constraint_flags: 0xe0, max_level_idc: 42 },
    ]);
  });

  it("F-006: ondequeue drains deferred steady-state ACKs without output(), ignores retired decoders, and keeps uncommitted candidates draw-gated", async () => {
    const decodedCalls: Array<{
      frame: MockVideoFrame;
      meta: DecodedHwFrameMeta;
      onDrawn: () => void;
    }> = [];
    const acks: Array<{ generation: number; frameSeq: bigint }> = [];

    const controller = new HwVideoDecoderController({
      onDecodedFrame: (frame, meta, onDrawn) => {
        decodedCalls.push({
          frame: frame as unknown as MockVideoFrame,
          meta,
          onDrawn,
        });
      },
      onHwAck: (generation, frameSeq) => {
        acks.push({ generation, frameSeq });
      },
      onFallbackToTile: vi.fn(),
    });

    // Candidate generation 2: IDR + delta
    controller.handleSlhvPacket(makeSlhvPacket({ generation: 2, frameSeq: 10n, ptsUs: 1000n }));
    controller.handleSlhvPacket(
      makeSlhvPacket({
        generation: 2,
        frameSeq: 11n,
        ptsUs: 2000n,
        flags: 0,
        isKeyframe: false,
        isGenerationChanged: false,
        codecConfig: new Uint8Array(0),
      })
    );
    await flushMicrotasks();

    const decGen2 = MockVideoDecoder.instances[0];
    expect(decGen2.ondequeue).toBeTypeOf("function");

    // Uncommitted candidate generation MUST remain strictly draw-gated even when ondequeue fires!
    decGen2.decodeQueueSize = 1;
    decGen2.emitDequeue();
    expect(acks).toEqual([]);
    expect(controller.committedGeneration).toBe(0);

    // Output & draw candidate IDR -> promotes generation 2 and drains deferred 11n
    decGen2.emitOutput(createMockFrame(1000));
    decodedCalls[0].onDrawn();
    expect(controller.committedGeneration).toBe(2);
    expect(acks).toEqual([
      { generation: 2, frameSeq: 10n },
      { generation: 2, frameSeq: 11n },
    ]);

    // Steady-state backpressure: push decodeQueueSize above threshold -> frame 12n deferred
    decGen2.decodeQueueSize = MAX_DECODE_QUEUE_FOR_IMMEDIATE_ACK;
    controller.handleSlhvPacket(
      makeSlhvPacket({
        generation: 2,
        frameSeq: 12n,
        ptsUs: 3000n,
        flags: 0,
        isKeyframe: false,
        isGenerationChanged: false,
        codecConfig: new Uint8Array(0),
      })
    );
    expect(decGen2.decodeQueueSize).toBe(MAX_DECODE_QUEUE_FOR_IMMEDIATE_ACK + 1);
    expect(acks).toHaveLength(2);

    // Trigger ondequeue WITHOUT emitting output() -> decodeQueueSize drops to threshold -> ACKs immediately!
    decGen2.emitDequeue();
    expect(decGen2.decodeQueueSize).toBe(MAX_DECODE_QUEUE_FOR_IMMEDIATE_ACK);
    expect(acks).toHaveLength(3);
    expect(acks[2]).toEqual({ generation: 2, frameSeq: 12n });

    // Defer another steady-state frame 13n, then retire gen 2 -> late ondequeue on retired decoder ignored!
    decGen2.decodeQueueSize = MAX_DECODE_QUEUE_FOR_IMMEDIATE_ACK + 1;
    controller.handleSlhvPacket(
      makeSlhvPacket({
        generation: 2,
        frameSeq: 13n,
        ptsUs: 4000n,
        flags: 0,
        isKeyframe: false,
        isGenerationChanged: false,
        codecConfig: new Uint8Array(0),
      })
    );
    expect(acks).toHaveLength(3);

    controller.retireGeneration(3);
    decGen2.decodeQueueSize = 1;
    decGen2.emitDequeue();
    expect(acks).toHaveLength(3);

    controller.dispose();
  });

  it("F-003 (controller guard): delta frame onDrawn cannot promote uncommitted candidate generation or emit candidate IDR ACK", async () => {
    const decodedCalls: Array<{
      frame: MockVideoFrame;
      meta: DecodedHwFrameMeta;
      onDrawn: () => void;
    }> = [];
    const acks: Array<{ generation: number; frameSeq: bigint }> = [];

    const controller = new HwVideoDecoderController({
      onDecodedFrame: (frame, meta, onDrawn) => {
        decodedCalls.push({
          frame: frame as unknown as MockVideoFrame,
          meta,
          onDrawn,
        });
      },
      onHwAck: (generation, frameSeq) => {
        acks.push({ generation, frameSeq });
      },
      onFallbackToTile: vi.fn(),
    });

    controller.handleSlhvPacket(makeSlhvPacket({ generation: 2, frameSeq: 10n, ptsUs: 1000n }));
    controller.handleSlhvPacket(
      makeSlhvPacket({
        generation: 2,
        frameSeq: 11n,
        ptsUs: 2000n,
        flags: 0,
        isKeyframe: false,
        isGenerationChanged: false,
        codecConfig: new Uint8Array(0),
      })
    );
    await flushMicrotasks();

    const dec = MockVideoDecoder.instances[0];
    dec.emitOutput(createMockFrame(1000));
    dec.emitOutput(createMockFrame(2000));
    expect(decodedCalls).toHaveLength(2);
    expect(decodedCalls[0].meta.isCandidateIdr).toBe(true);
    expect(decodedCalls[1].meta.isCandidateIdr).toBe(false);

    // Calling delta's onDrawn BEFORE candidate IDR draws MUST NOT promote or ACK!
    decodedCalls[1].onDrawn();
    expect(controller.committedGeneration).toBe(0);
    expect(acks).toEqual([]);

    // Calling the exact candidate IDR's onDrawn promotes generation 2 and emits IDR + deferred ACKs!
    decodedCalls[0].onDrawn();
    expect(controller.committedGeneration).toBe(2);
    expect(acks).toEqual([
      { generation: 2, frameSeq: 10n },
      { generation: 2, frameSeq: 11n },
    ]);

    controller.dispose();
  });
});

function createMockWebGl2Canvas(): {
  canvas: HTMLCanvasElement;
  gl: Record<string, unknown>;
} {
  const gl = {
    VERTEX_SHADER: 0x8b31,
    FRAGMENT_SHADER: 0x8b30,
    LINK_STATUS: 0x8b82,
    COMPILE_STATUS: 0x8b81,
    ARRAY_BUFFER: 0x8892,
    STATIC_DRAW: 0x88e4,
    FLOAT: 0x1406,
    TEXTURE_2D: 0x0de1,
    TEXTURE0: 0x84c0,
    TEXTURE_WRAP_S: 0x2802,
    TEXTURE_WRAP_T: 0x2803,
    TEXTURE_MIN_FILTER: 0x2801,
    TEXTURE_MAG_FILTER: 0x2800,
    CLAMP_TO_EDGE: 0x812f,
    LINEAR: 0x2601,
    NEAREST: 0x2600,
    UNPACK_ALIGNMENT: 0x0cf5,
    MAX_TEXTURE_SIZE: 0x0d33,
    RGBA: 0x1908,
    UNSIGNED_BYTE: 0x1401,
    COLOR_BUFFER_BIT: 0x4000,
    TRIANGLE_STRIP: 0x0005,
    isContextLost: vi.fn(() => false),
    createShader: vi.fn(() => ({})),
    shaderSource: vi.fn(),
    compileShader: vi.fn(),
    getShaderParameter: vi.fn(() => true),
    getShaderInfoLog: vi.fn(() => ""),
    deleteShader: vi.fn(),
    createProgram: vi.fn(() => ({})),
    attachShader: vi.fn(),
    linkProgram: vi.fn(),
    getProgramParameter: vi.fn(() => true),
    getProgramInfoLog: vi.fn(() => ""),
    deleteProgram: vi.fn(),
    createVertexArray: vi.fn(() => ({})),
    bindVertexArray: vi.fn(),
    deleteVertexArray: vi.fn(),
    createBuffer: vi.fn(() => ({})),
    bindBuffer: vi.fn(),
    bufferData: vi.fn(),
    deleteBuffer: vi.fn(),
    getAttribLocation: vi.fn(() => 0),
    enableVertexAttribArray: vi.fn(),
    vertexAttribPointer: vi.fn(),
    createTexture: vi.fn(() => ({})),
    bindTexture: vi.fn(),
    deleteTexture: vi.fn(),
    texParameteri: vi.fn(),
    pixelStorei: vi.fn(),
    clearColor: vi.fn(),
    getParameter: vi.fn(() => 8192),
    viewport: vi.fn(),
    clear: vi.fn(),
    useProgram: vi.fn(),
    activeTexture: vi.fn(),
    texImage2D: vi.fn(),
    texSubImage2D: vi.fn(),
    drawArrays: vi.fn(),
  };

  const canvas = document.createElement("canvas");
  canvas.width = 1280;
  canvas.height = 720;
  vi.spyOn(canvas, "getContext").mockReturnValue(gl as unknown as WebGL2RenderingContext);
  return { canvas, gl };
}

describe("WebGl2FrameRenderer — VideoFrame rendering, drop closing, and stats", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("closes superseded VideoFrames, uploads & draws latest frame via texImage2D, and tracks present stats", () => {
    let now = 1000;
    vi.spyOn(performance, "now").mockImplementation(() => now);
    let rafCallback: FrameRequestCallback | null = null;
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafCallback = cb;
      return 1;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {
      rafCallback = null;
    });

    const { canvas, gl } = createMockWebGl2Canvas();
    const onDimsChanged = vi.fn();
    const renderer = new WebGl2FrameRenderer(canvas, {
      onFramePresented: vi.fn(),
      onFrameDimensionsChanged: onDimsChanged,
    });
    renderer.resize(1280, 720, 1);

    const frame1 = createMockFrame(1000, 2560, 1440);
    const frame2 = createMockFrame(2000, 2560, 1440);
    const onDrawn1 = vi.fn();
    const onDrawn2 = vi.fn();

    now = 1010;
    renderer.renderVideoFrame(frame1 as unknown as VideoFrame, 2560, 1440, onDrawn1);
    expect(frame1.closed).toBe(false);

    // Frame 2 arrives before rAF -> frame1 MUST close immediately and increment droppedFrames
    now = 1014;
    renderer.renderVideoFrame(frame2 as unknown as VideoFrame, 2560, 1440, onDrawn2);
    expect(frame1.closed).toBe(true);
    expect(frame2.closed).toBe(false);

    // Trigger rAF draw
    now = 1016;
    expect(rafCallback).not.toBeNull();
    (rafCallback as unknown as FrameRequestCallback)(now);

    expect(gl.texImage2D).toHaveBeenCalledWith(
      gl.TEXTURE_2D,
      0,
      gl.RGBA,
      gl.RGBA,
      gl.UNSIGNED_BYTE,
      frame2
    );
    expect(gl.drawArrays).toHaveBeenCalledTimes(1);
    expect(frame2.closed).toBe(true);
    expect(onDimsChanged).toHaveBeenCalledWith(2560, 1440);
    expect(onDrawn1).not.toHaveBeenCalled();
    expect(onDrawn2).toHaveBeenCalledTimes(1);

    now = 1500;
    const stats = renderer.takePresentStats();
    expect(Number.isFinite(stats.submittedDrawFps)).toBe(true);
    expect(stats.submittedDrawFps).toBeCloseTo(2.0, 2);
    expect(stats.droppedFrames).toBe(1);
    expect(stats.presentMs).toBeCloseTo(2.0, 2);

    // retireQueuedDraws closes pending unpresented frame with zero leaks
    const frame3 = createMockFrame(3000, 1920, 1080);
    const onDrawn3 = vi.fn();
    renderer.renderVideoFrame(frame3 as unknown as VideoFrame, 1920, 1080, onDrawn3);
    renderer.retireQueuedDraws();
    expect(frame3.closed).toBe(true);
    if (rafCallback) {
      (rafCallback as unknown as FrameRequestCallback)(now + 16);
    }
    expect(onDrawn3).not.toHaveBeenCalled();

    renderer.dispose();
  });

  it("F-001: same-rAF Tile + H.264 draws H.264 without stale Tile callback clobbering metadata, while Tile WS_ACK still releases", () => {
    let rafCallback: FrameRequestCallback | null = null;
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafCallback = cb;
      return 1;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {
      rafCallback = null;
    });

    const { canvas, gl } = createMockWebGl2Canvas();
    const presentedAcks: bigint[] = [];
    const renderer = new WebGl2FrameRenderer(canvas, {
      onFramePresented: (seq) => presentedAcks.push(seq),
    });
    renderer.resize(1280, 720, 1);

    const tileOnDrawn1 = vi.fn();
    const tileOnDrawn2 = vi.fn();
    const videoOnDrawn = vi.fn();

    // Tile SLVF packet and newer H.264 VideoFrame both arrive before the same rAF
    renderer.applySlvfPacket(
      makeSlvfPacket({ frameSeq: 5n, generation: 1, width: 1920, height: 1080 }),
      tileOnDrawn1
    );
    const h264Frame = createMockFrame(2000, 2560, 1440);
    renderer.renderVideoFrame(h264Frame as unknown as VideoFrame, 2560, 1440, videoOnDrawn, {
      generation: 2,
      pinUntilDrawn: true,
    });

    expect(rafCallback).not.toBeNull();
    (rafCallback as unknown as FrameRequestCallback)(16);

    // VideoFrame overwrote texture and drew -> ONLY videoOnDrawn fires, NOT tileOnDrawn1!
    expect(gl.texImage2D).toHaveBeenCalledWith(
      gl.TEXTURE_2D,
      0,
      gl.RGBA,
      gl.RGBA,
      gl.UNSIGNED_BYTE,
      h264Frame
    );
    expect(videoOnDrawn).toHaveBeenCalledTimes(1);
    expect(tileOnDrawn1).not.toHaveBeenCalled();
    // Bridge credit WS_ACK for the dequeued Tile packet STILL releases cleanly!
    expect(presentedAcks).toEqual([5n]);

    // When only Tile packets from multiple generations land before the same rAF,
    // ONLY the latest Tile generation's onDrawn fires, while EVERY Tile packet releases WS_ACK!
    rafCallback = null;
    renderer.applySlvfPacket(
      makeSlvfPacket({ frameSeq: 6n, generation: 2, width: 1920, height: 1080 }),
      tileOnDrawn1
    );
    renderer.applySlvfPacket(
      makeSlvfPacket({ frameSeq: 7n, generation: 3, width: 2560, height: 1440 }),
      tileOnDrawn2
    );
    expect(rafCallback).not.toBeNull();
    (rafCallback as unknown as FrameRequestCallback)(32);

    expect(tileOnDrawn1).not.toHaveBeenCalled();
    expect(tileOnDrawn2).toHaveBeenCalledTimes(1);
    expect(presentedAcks).toEqual([5n, 6n, 7n]);

    renderer.dispose();
  });

  it("F-003: pins candidate first IDR against pre-commit delta VideoFrames and promotes/ACKs strictly when the exact IDR draws", async () => {
    const origVideoDecoder = globalThis.VideoDecoder;
    const origEncodedVideoChunk = globalThis.EncodedVideoChunk;
    MockVideoDecoder.instances = [];
    MockVideoDecoder.supportCheck = async (config) => ({ supported: true, config });
    (globalThis as Record<string, unknown>).VideoDecoder = MockVideoDecoder;
    (globalThis as Record<string, unknown>).EncodedVideoChunk = MockEncodedVideoChunk;

    try {
      const rafQueue: FrameRequestCallback[] = [];
      let nextRafId = 1;
      vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
        rafQueue.push(cb);
        return nextRafId++;
      });
      vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {
        rafQueue.length = 0;
      });

      const { canvas, gl } = createMockWebGl2Canvas();
      const renderer = new WebGl2FrameRenderer(canvas, {
        onFramePresented: vi.fn(),
      });
      renderer.resize(1280, 720, 1);

      const hwAcks: Array<{ generation: number; frameSeq: bigint }> = [];
      const commits: Array<{ generation: number; width: number; height: number; displayId?: number }> = [];

      const coordinator = new SessionMediaCommitCoordinator({
        applyTileToRenderer: (pkt, onDrawn) => renderer.applySlvfPacket(pkt, onDrawn),
        renderVideoToRenderer: (frame, w, h, onDrawn, opts) =>
          renderer.renderVideoFrame(frame, w, h, onDrawn, opts),
        releaseTileAck: vi.fn(),
        retireHwDecoder: vi.fn(),
        retireRendererDraws: (minGen) => renderer.retireQueuedDraws(minGen),
        onCommitDisplayState: (commit) => {
          commits.push({
            generation: commit.generation,
            width: commit.width,
            height: commit.height,
            displayId: commit.displayId,
          });
        },
      });

      const controller = new HwVideoDecoderController({
        onDecodedFrame: (frame, meta, onDrawn) => {
          coordinator.handleDecodedHwFrame(frame, meta, onDrawn);
        },
        onHwAck: (generation, frameSeq) => {
          hwAcks.push({ generation, frameSeq });
        },
        onFallbackToTile: vi.fn(),
      });

      // Submit candidate generation 2 IDR (seq 10) + two delta frames (seq 11, 12)
      controller.handleSlhvPacket(makeSlhvPacket({ generation: 2, frameSeq: 10n, ptsUs: 1000n }));
      controller.handleSlhvPacket(
        makeSlhvPacket({
          generation: 2,
          frameSeq: 11n,
          ptsUs: 2000n,
          flags: 0,
          isKeyframe: false,
          isGenerationChanged: false,
          codecConfig: new Uint8Array(0),
        })
      );
      controller.handleSlhvPacket(
        makeSlhvPacket({
          generation: 2,
          frameSeq: 12n,
          ptsUs: 3000n,
          flags: 0,
          isKeyframe: false,
          isGenerationChanged: false,
          codecConfig: new Uint8Array(0),
        })
      );
      await flushMicrotasks();

      const dec = MockVideoDecoder.instances[0];
      const idrFrame = createMockFrame(1000, 2560, 1440);
      const delta1 = createMockFrame(2000, 2560, 1440);
      const delta2 = createMockFrame(3000, 2560, 1440);

      // All three emerge from VideoDecoder BEFORE the first rAF runs!
      dec.emitOutput(idrFrame);
      dec.emitOutput(delta1);
      dec.emitOutput(delta2);

      // Candidate IDR MUST remain pinned (NOT closed!); delta1 was superseded by delta2!
      expect(idrFrame.closed).toBe(false);
      expect(delta1.closed).toBe(true);
      expect(delta2.closed).toBe(false);
      expect(controller.committedGeneration).toBe(0);
      expect(coordinator.committedGeneration).toBe(0);
      expect(hwAcks).toEqual([]);

      // First rAF MUST upload & draw the exact pinned candidate IDR!
      expect(rafQueue).toHaveLength(1);
      rafQueue.shift()!(16);

      expect(gl.texImage2D).toHaveBeenCalledWith(
        gl.TEXTURE_2D,
        0,
        gl.RGBA,
        gl.RGBA,
        gl.UNSIGNED_BYTE,
        idrFrame
      );
      expect(idrFrame.closed).toBe(true);
      expect(controller.committedGeneration).toBe(2);
      expect(coordinator.committedGeneration).toBe(2);
      expect(hwAcks).toEqual([
        { generation: 2, frameSeq: 10n },
        { generation: 2, frameSeq: 11n },
        { generation: 2, frameSeq: 12n },
      ]);
      expect(commits).toEqual([{ generation: 2, width: 2560, height: 1440, displayId: 2 }]);

      // Follow-up rAF was automatically scheduled to present deferred delta2 in-place via texSubImage2D!
      expect(rafQueue).toHaveLength(1);
      expect(delta2.closed).toBe(false);
      rafQueue.shift()!(32);
      expect(gl.texSubImage2D).toHaveBeenLastCalledWith(
        gl.TEXTURE_2D,
        0,
        0,
        0,
        gl.RGBA,
        gl.UNSIGNED_BYTE,
        delta2
      );
      expect(delta2.closed).toBe(true);

      // Once committed, normal latest-frame replacement resumes (delta3 replaced by delta4)
      const delta3 = createMockFrame(4000, 2560, 1440);
      const delta4 = createMockFrame(5000, 2560, 1440);
      controller.handleSlhvPacket(
        makeSlhvPacket({
          generation: 2,
          frameSeq: 13n,
          ptsUs: 4000n,
          flags: 0,
          isKeyframe: false,
          isGenerationChanged: false,
          codecConfig: new Uint8Array(0),
        })
      );
      controller.handleSlhvPacket(
        makeSlhvPacket({
          generation: 2,
          frameSeq: 14n,
          ptsUs: 5000n,
          flags: 0,
          isKeyframe: false,
          isGenerationChanged: false,
          codecConfig: new Uint8Array(0),
        })
      );
      dec.emitOutput(delta3);
      dec.emitOutput(delta4);
      expect(delta3.closed).toBe(true);
      expect(delta4.closed).toBe(false);

      controller.dispose();
      renderer.dispose();
    } finally {
      if (origVideoDecoder === undefined) {
        delete (globalThis as Record<string, unknown>).VideoDecoder;
      } else {
        globalThis.VideoDecoder = origVideoDecoder;
      }
      if (origEncodedVideoChunk === undefined) {
        delete (globalThis as Record<string, unknown>).EncodedVideoChunk;
      } else {
        globalThis.EncodedVideoChunk = origEncodedVideoChunk;
      }
    }
  });

  it("F-002: holds newer-gen Tile snapshot until VideoPipelineChanged arrives, commits display_id+geometry atomically, preserves gen G draws, and releases discarded credits", () => {
    const rafQueue: FrameRequestCallback[] = [];
    let nextRafId = 1;
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return nextRafId++;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {
      rafQueue.length = 0;
    });

    const { canvas } = createMockWebGl2Canvas();
    const ackedSeqs: bigint[] = [];
    const renderer = new WebGl2FrameRenderer(canvas, {
      onFramePresented: (seq) => ackedSeqs.push(seq),
    });
    renderer.resize(1280, 720, 1);

    const retiredHwGens: number[] = [];
    const commits: Array<{
      generation: number;
      width: number;
      height: number;
      displayId?: number;
      pipeline?: string;
      appliedFps?: number;
      advancedGeneration?: boolean;
      drawnLayer: "tile" | "hw";
    }> = [];

    const coordinator = new SessionMediaCommitCoordinator({
      applyTileToRenderer: (pkt, onDrawn) => renderer.applySlvfPacket(pkt, onDrawn),
      renderVideoToRenderer: (frame, w, h, onDrawn, opts) =>
        renderer.renderVideoFrame(frame, w, h, onDrawn, opts),
      releaseTileAck: (seq) => ackedSeqs.push(seq),
      retireHwDecoder: (minGen) => retiredHwGens.push(minGen),
      retireRendererDraws: (minGen) => renderer.retireQueuedDraws(minGen),
      onCommitDisplayState: (commit) => commits.push(commit),
    });

    // Startup: generation 1 Tile arrives BEFORE SessionSnapshot -> held until snapshot hydrates gen 1
    coordinator.handleSlvfPacket(
      makeSlvfPacket({ frameSeq: 1n, generation: 1, width: 1920, height: 1080 })
    );
    expect(coordinator.pendingTileCount).toBe(1);
    expect(commits).toEqual([]);
    expect(ackedSeqs).toEqual([]);

    coordinator.handleSessionSnapshotMeta(1, "Tile", 10, 60);
    expect(coordinator.pendingTileCount).toBe(0);
    expect(rafQueue).toHaveLength(1);
    rafQueue.shift()!(16);
    expect(coordinator.committedGeneration).toBe(1);
    expect(commits).toEqual([
      {
        generation: 1,
        width: 1920,
        height: 1080,
        displayId: 10,
        pipeline: "Tile",
        appliedFps: 60,
        advancedGeneration: true,
        drawnLayer: "tile",
      },
    ]);
    expect(ackedSeqs).toEqual([1n]);

    // Newer generation 2 Tile arrives BEFORE VideoPipelineChanged(gen=2) -> buffered!
    // Meanwhile a stale gen 1 VideoFrame queued in renderer will be retired when gen 2 arrives.
    const oldVideo = createMockFrame(900, 1920, 1080);
    renderer.renderVideoFrame(oldVideo as unknown as VideoFrame, 1920, 1080, vi.fn(), {
      generation: 1,
    });
    coordinator.handleSlvfPacket(
      makeSlvfPacket({ frameSeq: 20n, generation: 2, width: 2560, height: 1440 })
    );
    expect(coordinator.pendingTileCount).toBe(1);
    expect(coordinator.committedGeneration).toBe(1);
    expect(ackedSeqs).toEqual([1n]);

    // VideoPipelineChanged(Tile, gen=2, display_id=22, applied_fps=120) arrives:
    // Retires < 2 (closes oldVideo), flushes buffered gen 2 Tile, and commits atomically on draw!
    coordinator.handleVideoPipelineChanged({
      generation: 2,
      active: "Tile",
      display_id: 22,
      coded_width: 2560,
      coded_height: 1440,
      applied_fps: 120,
    });
    expect(retiredHwGens).toEqual([2]);
    expect(oldVideo.closed).toBe(true);
    expect(coordinator.pendingTileCount).toBe(0);

    // Calling VideoPipelineChanged(Tile, gen=2) again before rAF MUST NOT discard valid queued gen 2 draw!
    coordinator.handleVideoPipelineChanged({
      generation: 2,
      active: "Tile",
      display_id: 22,
      coded_width: 2560,
      coded_height: 1440,
      applied_fps: 120,
    });
    expect(rafQueue.length).toBeGreaterThanOrEqual(1);
    rafQueue.shift()!(32);

    expect(coordinator.committedGeneration).toBe(2);
    expect(commits).toHaveLength(2);
    expect(commits[1]).toEqual({
      generation: 2,
      width: 2560,
      height: 1440,
      displayId: 22,
      pipeline: "Tile",
      appliedFps: 120,
      advancedGeneration: true,
      drawnLayer: "tile",
    });
    expect(ackedSeqs).toEqual([1n, 20n]);

    // Buffered gen 3 Tile discarded when gen 4 arrives -> releases gen 3 WS_ACK credit immediately!
    coordinator.handleSlvfPacket(
      makeSlvfPacket({ frameSeq: 30n, generation: 3, width: 1280, height: 720 })
    );
    expect(coordinator.pendingTileCount).toBe(1);
    coordinator.handleVideoPipelineChanged({
      generation: 4,
      active: "Tile",
      display_id: 44,
      coded_width: 1920,
      coded_height: 1080,
      applied_fps: 60,
    });
    expect(coordinator.pendingTileCount).toBe(0);
    expect(ackedSeqs).toEqual([1n, 20n, 30n]);

    // Stale generation 1 packet arriving after gen 2 committed -> dropped & WS_ACK released immediately!
    coordinator.handleSlvfPacket(
      makeSlvfPacket({ frameSeq: 31n, generation: 1, width: 800, height: 600 })
    );
    expect(ackedSeqs).toEqual([1n, 20n, 30n, 31n]);
    expect(coordinator.committedGeneration).toBe(2);

    renderer.dispose();
  });

  it("Batch 3 F-002: retiring a queued Tile packet before rAF never uploads its pixels or invokes onDrawn while still releasing WS_ACK credit", () => {
    const rafQueue: FrameRequestCallback[] = [];
    let nextRafId = 1;
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return nextRafId++;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {
      rafQueue.length = 0;
    });

    const { canvas, gl } = createMockWebGl2Canvas();
    const presentedAcks: bigint[] = [];
    const renderer = new WebGl2FrameRenderer(canvas, {
      onFramePresented: (seq) => presentedAcks.push(seq),
    });
    renderer.resize(1280, 720, 1);

    // Phase 1: Queue a gen 1 Tile packet on an empty texture, then retire it BEFORE rAF.
    const retiredOnDrawn1 = vi.fn();
    renderer.applySlvfPacket(
      makeSlvfPacket({ frameSeq: 100n, generation: 1, width: 1920, height: 1080 }),
      retiredOnDrawn1
    );
    // Pixels must NOT touch the GPU texture before the animation tick selects Tile content.
    expect(gl.texImage2D).not.toHaveBeenCalled();
    expect(gl.texSubImage2D).not.toHaveBeenCalled();

    renderer.retireQueuedDraws(2);
    // Bridge credit WS_ACK releases immediately on retirement!
    expect(presentedAcks).toEqual([100n]);

    // Triggering the already-scheduled rAF must NOT upload, draw, or fire onDrawn!
    while (rafQueue.length > 0) {
      rafQueue.shift()!(16);
    }
    expect(gl.texImage2D).not.toHaveBeenCalled();
    expect(gl.texSubImage2D).not.toHaveBeenCalled();
    expect(gl.drawArrays).not.toHaveBeenCalled();
    expect(retiredOnDrawn1).not.toHaveBeenCalled();
    expect(renderer.frameWidth).toBe(0);
    expect(renderer.frameHeight).toBe(0);

    // Phase 2: Draw a real gen 2 Tile frame, then queue a gen 2 delta Tile packet and retire (< 3)
    // before rAF — the previously drawn gen 2 texture stays intact with zero extra GPU uploads/draws.
    const committedOnDrawn = vi.fn();
    renderer.applySlvfPacket(
      makeSlvfPacket({ frameSeq: 101n, generation: 2, width: 1920, height: 1080 }),
      committedOnDrawn
    );
    expect(rafQueue).toHaveLength(1);
    rafQueue.shift()!(32);
    expect(gl.texImage2D).toHaveBeenCalledTimes(1);
    expect(gl.texSubImage2D).toHaveBeenCalledTimes(1);
    expect(gl.drawArrays).toHaveBeenCalledTimes(1);
    expect(committedOnDrawn).toHaveBeenCalledTimes(1);
    expect(presentedAcks).toEqual([100n, 101n]);
    expect(renderer.frameWidth).toBe(1920);
    expect(renderer.frameHeight).toBe(1080);

    const retiredDeltaOnDrawn = vi.fn();
    renderer.applySlvfPacket(
      makeSlvfPacket({
        frameSeq: 102n,
        generation: 2,
        width: 2560,
        height: 1440,
        isGenerationChanged: false,
      }),
      retiredDeltaOnDrawn
    );
    // Still queued — zero extra uploads yet
    expect(gl.texImage2D).toHaveBeenCalledTimes(1);
    expect(gl.texSubImage2D).toHaveBeenCalledTimes(1);

    renderer.retireQueuedDraws(3);
    expect(presentedAcks).toEqual([100n, 101n, 102n]);

    while (rafQueue.length > 0) {
      rafQueue.shift()!(48);
    }
    expect(gl.texImage2D).toHaveBeenCalledTimes(1);
    expect(gl.texSubImage2D).toHaveBeenCalledTimes(1);
    expect(gl.drawArrays).toHaveBeenCalledTimes(1);
    expect(retiredDeltaOnDrawn).not.toHaveBeenCalled();
    expect(renderer.frameWidth).toBe(1920);
    expect(renderer.frameHeight).toBe(1080);

    renderer.dispose();
  });
});

describe("Batch 3 F-009 — SessionLiveSettingsCoordinator probe invalidation & setting order guards", () => {
  const highRefreshDisplay: DisplayInfo = {
    id: 1,
    name: "ProDisplay 165Hz",
    width_px: 2560,
    height_px: 1440,
    logical_width: 2560,
    logical_height: 1440,
    scale_factor: 1.0,
    x: 0,
    y: 0,
    is_primary: true,
    refresh_hz: 165,
  };

  const secondary4kDisplay: DisplayInfo = {
    id: 2,
    name: "4K Monitor",
    width_px: 3840,
    height_px: 2160,
    logical_width: 3840,
    logical_height: 2160,
    scale_factor: 1.0,
    x: 2560,
    y: 0,
    is_primary: false,
    refresh_hz: 120,
  };

  function createDeferred<T>() {
    let resolve!: (value: T) => void;
    let reject!: (reason?: unknown) => void;
    const promise = new Promise<T>((res, rej) => {
      resolve = res;
      reject = rej;
    });
    return { promise, resolve, reject };
  }

  it("prevents an older pending FPS probe from publishing a stale codec envelope or overwriting a newer FPS selection", async () => {
    const initialProbeResult: WebCodecsCapabilityProbeResult = {
      supported: true,
      acceptedProfiles: [{ profile_idc: 0x64, constraint_flags: 0x00, max_level_idc: 51 }],
      supportedModes: [{ max_width: 2560, max_height: 1440, max_fps: 60 }],
    };
    const stale165ProbeResult: WebCodecsCapabilityProbeResult = {
      supported: true,
      acceptedProfiles: [{ profile_idc: 0x64, constraint_flags: 0x00, max_level_idc: 60 }],
      supportedModes: [
        { max_width: 2560, max_height: 1440, max_fps: 165 },
        { max_width: 2560, max_height: 1440, max_fps: 60 },
      ],
    };

    const olderFpsProbeDeferred = createDeferred<WebCodecsCapabilityProbeResult>();
    const probeCapabilities = vi
      .fn<(extraModes?: HwVideoModeCap[]) => Promise<WebCodecsCapabilityProbeResult>>()
      .mockResolvedValueOnce(initialProbeResult)
      .mockReturnValueOnce(olderFpsProbeDeferred.promise);

    const negotiateVideoCodec = vi.fn(async () => {});
    const switchDisplay = vi.fn(async () => {});
    const setResolutionPreset = vi.fn(async () => {});
    const setTargetFps = vi.fn(async () => {});

    let currentFps: "Fps60" | "Fps165" = "Fps60";
    const coordinator = new SessionLiveSettingsCoordinator({
      getSessionContext: () => ({
        disposed: false,
        terminal: false,
        sessionSettingsHydrated: true,
        hwFallbackDisabled: false,
        hostSupportsH264: true,
        displays: [highRefreshDisplay],
        maxTextureSize: 4096,
        requestedDisplayId: 1,
        resolutionPreset: "Logical1x",
        targetFps: currentFps,
      }),
      probeCapabilities,
      negotiateVideoCodec,
      switchDisplay,
      setResolutionPreset,
      setTargetFps,
    });

    // Seed initial H.264 envelope covering 2560x1440@60
    await coordinator.negotiateEnvelope();
    expect(negotiateVideoCodec).toHaveBeenCalledTimes(1);
    expect(coordinator.negotiatedEnvelope?.supportedModes).toEqual([
      { max_width: 2560, max_height: 1440, max_fps: 60 },
    ]);

    // 1. User selects Fps165 (uncovered -> async probe hangs)
    currentFps = "Fps165";
    const olderFpsPromise = coordinator.applyTargetFps("Fps165");
    await flushMicrotasks();
    expect(probeCapabilities).toHaveBeenCalledTimes(2);
    expect(setTargetFps).not.toHaveBeenCalled();

    // 2. While Fps165 probe is still pending, user selects Fps60 (already covered -> completes immediately)
    currentFps = "Fps60";
    const newerApplied = await coordinator.applyTargetFps("Fps60");
    expect(newerApplied).toBe(true);
    expect(setTargetFps).toHaveBeenCalledTimes(1);
    expect(setTargetFps).toHaveBeenCalledWith("Fps60");

    // 3. Now the older Fps165 probe finally resolves AFTER Fps60 was already applied
    olderFpsProbeDeferred.resolve(stale165ProbeResult);
    const olderApplied = await olderFpsPromise;

    expect(olderApplied).toBe(false);
    // (a) Superseded older probe MUST NOT publish a stale negotiateVideoCodec envelope or mutate cache
    expect(negotiateVideoCodec).toHaveBeenCalledTimes(1);
    expect(coordinator.negotiatedEnvelope?.supportedModes).toEqual([
      { max_width: 2560, max_height: 1440, max_fps: 60 },
    ]);
    // (b) Superseded older FPS command MUST NOT be sent after the newer Fps60 selection
    expect(setTargetFps).toHaveBeenCalledTimes(1);
    expect(setTargetFps).toHaveBeenLastCalledWith("Fps60");
  });

  it("guards out-of-order probes across FPS, resolution preset, and display switch requests", async () => {
    const initialProbeResult: WebCodecsCapabilityProbeResult = {
      supported: true,
      acceptedProfiles: [{ profile_idc: 0x64, constraint_flags: 0x00, max_level_idc: 51 }],
      supportedModes: [{ max_width: 2560, max_height: 1440, max_fps: 60 }],
    };
    const staleResProbe = createDeferred<WebCodecsCapabilityProbeResult>();
    const staleDisplayProbe = createDeferred<WebCodecsCapabilityProbeResult>();
    const staleFps165Probe = createDeferred<WebCodecsCapabilityProbeResult>();
    const newerFps120Probe = createDeferred<WebCodecsCapabilityProbeResult>();

    const probeCapabilities = vi
      .fn<(extraModes?: HwVideoModeCap[]) => Promise<WebCodecsCapabilityProbeResult>>()
      .mockResolvedValueOnce(initialProbeResult)
      .mockReturnValueOnce(staleResProbe.promise)
      .mockReturnValueOnce(staleDisplayProbe.promise)
      .mockReturnValueOnce(staleFps165Probe.promise)
      .mockReturnValueOnce(newerFps120Probe.promise);

    const negotiateVideoCodec = vi.fn(async () => {});
    const switchDisplay = vi.fn(async () => {});
    const setResolutionPreset = vi.fn(async () => {});
    const setTargetFps = vi.fn(async () => {});

    let requestedDisplayId = 2;
    let resolutionPreset: "Logical1x" | "Cap1080p" | "Native" = "Logical1x";
    let targetFps: "Fps60" | "Fps120" | "Fps165" = "Fps60";

    const coordinator = new SessionLiveSettingsCoordinator({
      getSessionContext: () => ({
        disposed: false,
        terminal: false,
        sessionSettingsHydrated: true,
        hwFallbackDisabled: false,
        hostSupportsH264: true,
        displays: [highRefreshDisplay, secondary4kDisplay],
        maxTextureSize: 4096,
        requestedDisplayId,
        resolutionPreset,
        targetFps,
      }),
      probeCapabilities,
      negotiateVideoCodec,
      switchDisplay,
      setResolutionPreset,
      setTargetFps,
    });

    await coordinator.negotiateEnvelope();
    expect(negotiateVideoCodec).toHaveBeenCalledTimes(1);

    // Resolution race: Native (3840x2160@60 uncovered) hangs -> Cap1080p (covered) applies immediately
    resolutionPreset = "Native";
    const oldResPromise = coordinator.applyResolutionPreset("Native");
    await flushMicrotasks();
    resolutionPreset = "Cap1080p";
    expect(await coordinator.applyResolutionPreset("Cap1080p")).toBe(true);
    staleResProbe.resolve({
      supported: true,
      acceptedProfiles: [{ profile_idc: 0x64, constraint_flags: 0x00, max_level_idc: 52 }],
      supportedModes: [{ max_width: 3840, max_height: 2160, max_fps: 60 }],
    });
    expect(await oldResPromise).toBe(false);
    expect(setResolutionPreset).toHaveBeenCalledTimes(1);
    expect(setResolutionPreset).toHaveBeenCalledWith("Cap1080p");
    expect(negotiateVideoCodec).toHaveBeenCalledTimes(1);

    // Display switch race: Display 2 @ Native (uncovered) hangs -> Display 1 (2560x1440@60 covered) applies immediately
    resolutionPreset = "Native";
    requestedDisplayId = 2;
    const oldDisplayPromise = coordinator.applySwitchDisplay(2);
    await flushMicrotasks();
    requestedDisplayId = 1;
    expect(await coordinator.applySwitchDisplay(1)).toBe(true);
    staleDisplayProbe.resolve({
      supported: true,
      acceptedProfiles: [{ profile_idc: 0x64, constraint_flags: 0x00, max_level_idc: 52 }],
      supportedModes: [{ max_width: 3840, max_height: 2160, max_fps: 60 }],
    });
    expect(await oldDisplayPromise).toBe(false);
    expect(switchDisplay).toHaveBeenCalledTimes(1);
    expect(switchDisplay).toHaveBeenCalledWith(1);
    expect(negotiateVideoCodec).toHaveBeenCalledTimes(1);

    // Two uncovered FPS probes resolving out of order: Fps165 starts -> Fps120 starts & finishes -> Fps165 resolves late
    targetFps = "Fps165";
    const oldFps165Promise = coordinator.applyTargetFps("Fps165");
    await flushMicrotasks();
    targetFps = "Fps120";
    const newFps120Promise = coordinator.applyTargetFps("Fps120");
    await flushMicrotasks();

    const fps120Envelope: WebCodecsCapabilityProbeResult = {
      supported: true,
      acceptedProfiles: [{ profile_idc: 0x64, constraint_flags: 0x00, max_level_idc: 52 }],
      supportedModes: [{ max_width: 2560, max_height: 1440, max_fps: 120 }],
    };
    newerFps120Probe.resolve(fps120Envelope);
    expect(await newFps120Promise).toBe(true);
    expect(negotiateVideoCodec).toHaveBeenCalledTimes(2);
    expect(negotiateVideoCodec).toHaveBeenLastCalledWith(
      "H264",
      fps120Envelope.acceptedProfiles,
      fps120Envelope.supportedModes
    );
    expect(setTargetFps).toHaveBeenCalledTimes(1);
    expect(setTargetFps).toHaveBeenLastCalledWith("Fps120");

    // Late Fps165 resolution must NOT overwrite the Fps120 envelope or send Fps165
    staleFps165Probe.resolve({
      supported: true,
      acceptedProfiles: [{ profile_idc: 0x64, constraint_flags: 0x00, max_level_idc: 60 }],
      supportedModes: [{ max_width: 2560, max_height: 1440, max_fps: 165 }],
    });
    expect(await oldFps165Promise).toBe(false);
    expect(negotiateVideoCodec).toHaveBeenCalledTimes(2);
    expect(coordinator.negotiatedEnvelope?.supportedModes).toEqual([
      { max_width: 2560, max_height: 1440, max_fps: 120 },
    ]);
    expect(setTargetFps).toHaveBeenCalledTimes(1);
  });

  it("blocks negotiateEnvelope and all live setting probes while sessionSettingsHydrated is false", async () => {
    const probeCapabilities = vi.fn(async (): Promise<WebCodecsCapabilityProbeResult> => ({
      supported: true,
      acceptedProfiles: [{ profile_idc: 0x64, constraint_flags: 0x00, max_level_idc: 51 }],
      supportedModes: [{ max_width: 2560, max_height: 1440, max_fps: 60 }],
    }));
    const negotiateVideoCodec = vi.fn(async () => {});
    const switchDisplay = vi.fn(async () => {});
    const setResolutionPreset = vi.fn(async () => {});
    const setTargetFps = vi.fn(async () => {});

    let hydrated = false;
    const coordinator = new SessionLiveSettingsCoordinator({
      getSessionContext: () => ({
        disposed: false,
        terminal: false,
        sessionSettingsHydrated: hydrated,
        hwFallbackDisabled: false,
        hostSupportsH264: true,
        displays: [highRefreshDisplay, secondary4kDisplay],
        maxTextureSize: 4096,
        requestedDisplayId: 1,
        resolutionPreset: "Logical1x",
        targetFps: "Fps60",
      }),
      probeCapabilities,
      negotiateVideoCodec,
      switchDisplay,
      setResolutionPreset,
      setTargetFps,
    });

    await coordinator.negotiateEnvelope();
    expect(await coordinator.applySwitchDisplay(2)).toBe(false);
    expect(await coordinator.applyResolutionPreset("Cap1080p")).toBe(false);
    expect(await coordinator.applyTargetFps("Fps120")).toBe(false);
    expect(probeCapabilities).not.toHaveBeenCalled();
    expect(negotiateVideoCodec).not.toHaveBeenCalled();
    expect(switchDisplay).not.toHaveBeenCalled();
    expect(setResolutionPreset).not.toHaveBeenCalled();
    expect(setTargetFps).not.toHaveBeenCalled();

    hydrated = true;
    await coordinator.negotiateEnvelope();
    expect(probeCapabilities).toHaveBeenCalledTimes(1);
    expect(negotiateVideoCodec).toHaveBeenCalledTimes(1);
    expect(await coordinator.applySwitchDisplay(2)).toBe(true);
    expect(switchDisplay).toHaveBeenCalledWith(2);
  });
});

describe("F-004 — Host-exact requested mode calculation & live re-probe decisions", () => {
  const retina5k: DisplayInfo = {
    id: 1,
    name: "Studio Display 5K",
    width_px: 5120,
    height_px: 2880,
    logical_width: 2560,
    logical_height: 1440,
    scale_factor: 2.0,
    x: 0,
    y: 0,
    is_primary: true,
    refresh_hz: 60,
  };

  it("matches sl_capture::compute_target_dimensions and even >= 16 clamping across Logical1x, Cap1080p, Native, and maxTextureSize", () => {
    // 5K Retina @ 2.0x with 4096 vs 8192 maxTextureSize
    expect(computeTargetDimensions(5120, 2880, 2.0, "Logical1x", 4096)).toEqual({
      width: 2560,
      height: 1440,
    });
    expect(computeTargetDimensions(5120, 2880, 2.0, "Cap1080p", 4096)).toEqual({
      width: 1920,
      height: 1080,
    });
    expect(computeTargetDimensions(5120, 2880, 2.0, "Native", 4096)).toEqual({
      width: 4096,
      height: 2304,
    });
    expect(computeTargetDimensions(5120, 2880, 2.0, "Native", 8192)).toEqual({
      width: 5120,
      height: 2880,
    });

    // 16:10 2560x1600 Cap1080p matches Rust long-edge 1920 cap -> 1920x1200 (not 1728x1080!)
    const display16x10: DisplayInfo = {
      ...retina5k,
      id: 2,
      width_px: 2560,
      height_px: 1600,
      logical_width: 1280,
      logical_height: 800,
      scale_factor: 2.0,
      refresh_hz: 165,
    };
    expect(computeRequestedMode(display16x10, "Cap1080p", "MatchDisplay", 4096)).toEqual({
      max_width: 1920,
      max_height: 1200,
      max_fps: 165,
    });

    // Portrait 2160x3840 Cap1080p -> 1080x1920
    const portrait: DisplayInfo = {
      ...retina5k,
      id: 3,
      width_px: 2160,
      height_px: 3840,
      scale_factor: 2.0,
      refresh_hz: 60,
    };
    expect(computeRequestedMode(portrait, "Cap1080p", "Fps60", 4096)).toEqual({
      max_width: 1080,
      max_height: 1920,
      max_fps: 60,
    });

    // Odd dimensions round down to even >= 16; tiny displays clamp to 16
    const oddDisplay: DisplayInfo = {
      ...retina5k,
      id: 4,
      width_px: 1365,
      height_px: 767,
      scale_factor: 1.0,
      refresh_hz: null,
    };
    expect(computeRequestedMode(oddDisplay, "Native", "Fps120", 4096)).toEqual({
      max_width: 1364,
      max_height: 766,
      max_fps: 120,
    });

    const tinyDisplay: DisplayInfo = {
      ...retina5k,
      id: 5,
      width_px: 11,
      height_px: 9,
      scale_factor: 1.0,
      refresh_hz: null,
    };
    expect(computeRequestedMode(tinyDisplay, "Native", "MatchDisplay", 4096)).toEqual({
      max_width: 16,
      max_height: 16,
      max_fps: 60,
    });

    // TargetFps::effective_hz parity (null vs Some(165) vs low/high refresh)
    expect(computeEffectiveTargetFps("MatchDisplay", null)).toBe(60);
    expect(computeEffectiveTargetFps("MatchDisplay", 165)).toBe(165);
    expect(computeEffectiveTargetFps("MatchDisplay", 360)).toBe(240);
    expect(computeEffectiveTargetFps("MatchDisplay", 10)).toBe(30);
    expect(computeEffectiveTargetFps("Fps120", null)).toBe(120);
    expect(computeEffectiveTargetFps("Fps165", 165)).toBe(165);
    expect(computeEffectiveTargetFps("Fps165", 60)).toBe(60);
    expect(computeEffectiveTargetFps("Fps60", 10)).toBe(15);
  });

  it("re-probes uncovered modes even after an empty initial envelope while preserving permanent Tile fallback after runtime error", () => {
    const emptyEnvelope = {
      codec: null,
      acceptedProfiles: [],
      supportedModes: [],
    };

    // Empty initial envelope MUST still probe on live SwitchDisplay / SetResolutionPreset / SetTargetFps
    expect(
      computeUncoveredLiveMode({
        hwFallbackDisabled: false,
        hostSupportsH264: true,
        negotiatedEnvelope: emptyEnvelope,
        display: retina5k,
        preset: "Cap1080p",
        targetFps: "Fps60",
        maxTextureSize: 4096,
      })
    ).toEqual({ max_width: 1920, max_height: 1080, max_fps: 60 });

    // Runtime decoder error fallback (hwFallbackDisabled = true) MUST stay on Tile permanently!
    expect(
      computeUncoveredLiveMode({
        hwFallbackDisabled: true,
        hostSupportsH264: true,
        negotiatedEnvelope: emptyEnvelope,
        display: retina5k,
        preset: "Cap1080p",
        targetFps: "Fps60",
        maxTextureSize: 4096,
      })
    ).toBeNull();

    // Already covered mode skips redundant re-probe
    expect(
      computeUncoveredLiveMode({
        hwFallbackDisabled: false,
        hostSupportsH264: true,
        negotiatedEnvelope: {
          codec: "H264",
          acceptedProfiles: [{ profile_idc: 0x64, constraint_flags: 0x00, max_level_idc: 52 }],
          supportedModes: [{ max_width: 2560, max_height: 1440, max_fps: 120 }],
        },
        display: retina5k,
        preset: "Logical1x",
        targetFps: "Fps60",
        maxTextureSize: 4096,
      })
    ).toBeNull();

    // Uncovered Native 4096x2304@60 triggers live re-probe
    expect(
      computeUncoveredLiveMode({
        hwFallbackDisabled: false,
        hostSupportsH264: true,
        negotiatedEnvelope: {
          codec: "H264",
          acceptedProfiles: [{ profile_idc: 0x64, constraint_flags: 0x00, max_level_idc: 52 }],
          supportedModes: [{ max_width: 2560, max_height: 1440, max_fps: 120 }],
        },
        display: retina5k,
        preset: "Native",
        targetFps: "Fps60",
        maxTextureSize: 4096,
      })
    ).toEqual({ max_width: 4096, max_height: 2304, max_fps: 60 });
  });
});

describe("RemoteHud — Pipeline badge, display refresh rate, and adjustable FPS UI", () => {
  const baseTelemetry: SessionTelemetry = {
    rtt_ms: 2.1,
    fps: 59.4,
    capture_ms: 0.6,
    encode_ms: 1.1,
    decode_ms: 0.5,
    present_ms: 1.4,
    pipeline_latency_ms: 5.7,
    submitted_draw_fps: 164.2,
    dropped_frames: 0,
    active_pipeline: "HwH264",
    applied_fps: 165,
  };

  const baseCaps: HostCapabilities = {
    supported_shortcuts: ["AltTab"],
    supports_cursor_shape: true,
    supports_unicode_text: true,
    supported_hw_codecs: ["H264"],
  };

  const noop = () => {};

  it("renders H.264 pipeline badge, submitted_draw_fps, 7 FPS controls, and display cap hint", () => {
    const displays: DisplayInfo[] = [
      {
        id: 1,
        name: "DISPLAY1",
        width_px: 2560,
        height_px: 1440,
        logical_width: 1280,
        logical_height: 720,
        scale_factor: 2,
        x: 0,
        y: 0,
        is_primary: true,
        refresh_hz: 60,
      },
      {
        id: 2,
        name: "DISPLAY2",
        width_px: 1920,
        height_px: 1080,
        logical_width: 1920,
        logical_height: 1080,
        scale_factor: 1,
        x: 2560,
        y: 0,
        is_primary: false,
        refresh_hz: null,
      },
    ];

    const qualityHtml = renderToStaticMarkup(
      React.createElement(RemoteHud, {
        visible: true,
        pinned: true,
        onTogglePin: noop,
        peerName: "Workstation",
        telemetry: baseTelemetry,
        displays,
        activeDisplayId: 1,
        onSwitchDisplay: noop,
        scaleMode: "fit",
        onToggleScaleMode: noop,
        qualityMode: "Auto",
        onSetQualityMode: noop,
        resolutionPreset: "Logical1x",
        onSetResolutionPreset: noop,
        targetFps: "Fps165",
        onSetTargetFps: noop,
        activePipeline: "HwH264",
        appliedFps: 60,
        clipboardEnabled: true,
        onToggleClipboard: noop,
        capabilities: baseCaps,
        onSendShortcut: noop,
        drawerOpen: false,
        activeTransfersCount: 0,
        onToggleDrawer: noop,
        isFullscreen: false,
        onToggleFullscreen: noop,
        onDisconnect: noop,
        onHoverChange: noop,
        defaultOpenMenu: "quality",
      })
    );

    expect(qualityHtml).toContain("H.264");
    expect(qualityHtml).toContain("164 fps");
    expect(qualityHtml).toContain("自动 (H.264 硬解)");
    expect(qualityHtml).toContain("流畅 (低延迟)");
    expect(qualityHtml).toContain("文字锐利 (瓦片)");
    expect(qualityHtml).toContain("自动匹配屏幕");
    expect(qualityHtml).toContain("当前 60Hz");
    expect(qualityHtml).toContain("受屏幕 60Hz 上限限制");

    // Display menu shows Hz when known and omits Hz cleanly when null
    const displayHtml = renderToStaticMarkup(
      React.createElement(RemoteHud, {
        visible: true,
        pinned: true,
        onTogglePin: noop,
        peerName: "Workstation",
        telemetry: { ...baseTelemetry, submitted_draw_fps: 0, active_pipeline: "Tile" },
        displays,
        activeDisplayId: 2,
        onSwitchDisplay: noop,
        scaleMode: "fit",
        onToggleScaleMode: noop,
        qualityMode: "CrispText",
        onSetQualityMode: noop,
        resolutionPreset: "Logical1x",
        onSetResolutionPreset: noop,
        targetFps: "MatchDisplay",
        onSetTargetFps: noop,
        activePipeline: "Tile",
        appliedFps: 60,
        clipboardEnabled: true,
        onToggleClipboard: noop,
        capabilities: { ...baseCaps, supported_hw_codecs: [] },
        onSendShortcut: noop,
        drawerOpen: false,
        activeTransfersCount: 0,
        onToggleDrawer: noop,
        isFullscreen: false,
        onToggleFullscreen: noop,
        onDisconnect: noop,
        onHoverChange: noop,
        defaultOpenMenu: "display",
      })
    );

    expect(displayHtml).toContain("瓦片");
    expect(displayHtml).toContain("59 fps"); // falls back to telemetry.fps when submitted_draw_fps === 0
    expect(displayHtml).toContain("2560×1440 · 60Hz");
    expect(displayHtml).toContain("1920×1080");
    expect(displayHtml).not.toContain("1920×1080 · ");
  });

  it("shows unknown refresh rate hint when active display refresh_hz is null", () => {
    const unknownHzDisplay: DisplayInfo[] = [
      {
        id: 1,
        name: "VIRTUAL1",
        width_px: 1920,
        height_px: 1080,
        logical_width: 1920,
        logical_height: 1080,
        scale_factor: 1,
        x: 0,
        y: 0,
        is_primary: true,
        refresh_hz: null,
      },
    ];

    const html = renderToStaticMarkup(
      React.createElement(RemoteHud, {
        visible: true,
        pinned: true,
        onTogglePin: noop,
        peerName: "LinuxBox",
        telemetry: baseTelemetry,
        displays: unknownHzDisplay,
        activeDisplayId: 1,
        onSwitchDisplay: noop,
        scaleMode: "fit",
        onToggleScaleMode: noop,
        qualityMode: "Auto",
        onSetQualityMode: noop,
        resolutionPreset: "Logical1x",
        onSetResolutionPreset: noop,
        targetFps: "Fps120",
        onSetTargetFps: noop,
        activePipeline: "Tile",
        appliedFps: 120,
        clipboardEnabled: true,
        onToggleClipboard: noop,
        capabilities: { ...baseCaps, supported_hw_codecs: [] },
        onSendShortcut: noop,
        drawerOpen: false,
        activeTransfersCount: 0,
        onToggleDrawer: noop,
        isFullscreen: false,
        onToggleFullscreen: noop,
        onDisconnect: noop,
        onHoverChange: noop,
        defaultOpenMenu: "quality",
      })
    );

    expect(html).toContain("屏幕刷新率未知");
    expect(html).not.toContain("自动 (H.264 硬解)");
  });

  it("reuses the configured VideoDecoder in-place across same-config generation rollovers and drops trailing old-gen outputs", async () => {
    const origVD = globalThis.VideoDecoder;
    const origChunk = globalThis.EncodedVideoChunk;
    MockVideoDecoder.instances = [];
    MockVideoDecoder.supportCheck = async (config) => ({ supported: true, config });
    (globalThis as Record<string, unknown>).VideoDecoder = MockVideoDecoder;
    (globalThis as Record<string, unknown>).EncodedVideoChunk = MockEncodedVideoChunk;

    try {
      const decoded: Array<{ frame: MockVideoFrame; meta: DecodedHwFrameMeta; onDrawn: () => void }> =
        [];
      const acks: Array<{ generation: number; frameSeq: bigint }> = [];
      const controller = new HwVideoDecoderController({
        onDecodedFrame: (frame, meta, onDrawn) => {
          decoded.push({ frame: frame as unknown as MockVideoFrame, meta, onDrawn });
        },
        onHwAck: (generation, frameSeq) => acks.push({ generation, frameSeq }),
        onFallbackToTile: vi.fn(),
      });

      // Generation 2 initial IDR + commit
      controller.handleSlhvPacket(makeSlhvPacket({ generation: 2, frameSeq: 1n, ptsUs: 1000n }));
      await flushMicrotasks();
      expect(MockVideoDecoder.instances).toHaveLength(1);
      const dec = MockVideoDecoder.instances[0];
      expect(controller.getActiveHardwareAcceleration()).toBe("prefer-hardware");

      dec.emitOutput(createMockFrame(1000));
      decoded[0].onDrawn();
      expect(controller.committedGeneration).toBe(2);

      // Submit a gen 2 delta (pts 2000) that hasn't output yet, then roll over to gen 3 with IDENTICAL avcC/dims
      controller.handleSlhvPacket(
        makeSlhvPacket({
          generation: 2,
          frameSeq: 2n,
          ptsUs: 2000n,
          flags: 0,
          isKeyframe: false,
          isGenerationChanged: false,
          codecConfig: new Uint8Array(0),
        })
      );
      controller.handleSlhvPacket(makeSlhvPacket({ generation: 3, frameSeq: 1n, ptsUs: 3000n }));
      await flushMicrotasks();

      // Same-config rollover MUST reuse the existing VideoDecoder with zero rebuilds!
      expect(MockVideoDecoder.instances).toHaveLength(1);
      expect(dec.closed).toBe(false);

      // Trailing old-gen frame (pts 2000) pops out before gen 3 IDR -> closed & dropped silently!
      const staleTrailing = createMockFrame(2000);
      dec.emitOutput(staleTrailing);
      expect(staleTrailing.closed).toBe(true);
      expect(decoded).toHaveLength(1);

      // Gen 3 candidate IDR (pts 3000) pops out -> draw-gated, then promotes gen 3 on draw!
      const gen3Idr = createMockFrame(3000);
      dec.emitOutput(gen3Idr);
      expect(decoded).toHaveLength(2);
      expect(decoded[1].meta.generation).toBe(3);
      expect(decoded[1].meta.isCandidateIdr).toBe(true);
      expect(controller.committedGeneration).toBe(2);
      decoded[1].onDrawn();
      expect(controller.committedGeneration).toBe(3);
      expect(acks).toContainEqual({ generation: 3, frameSeq: 1n });

      controller.dispose();
    } finally {
      if (origVD === undefined) {
        delete (globalThis as Record<string, unknown>).VideoDecoder;
      } else {
        globalThis.VideoDecoder = origVD;
      }
      if (origChunk === undefined) {
        delete (globalThis as Record<string, unknown>).EncodedVideoChunk;
      } else {
        globalThis.EncodedVideoChunk = origChunk;
      }
    }
  });

  it("HwVideo2DCanvasPresenter presents VideoFrames via zero-copy drawImage without redundant full clears and closes frames cleanly", () => {
    let now = 500;
    vi.spyOn(performance, "now").mockImplementation(() => now);
    const rafQueue: FrameRequestCallback[] = [];
    let nextRafId = 1;
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return nextRafId++;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {
      rafQueue.length = 0;
    });

    const ctx2d = {
      imageSmoothingEnabled: true,
      imageSmoothingQuality: "low",
      fillStyle: "#000000",
      fillRect: vi.fn(),
      drawImage: vi.fn(),
    };
    const canvas = document.createElement("canvas");
    vi.spyOn(canvas, "getContext").mockReturnValue(ctx2d as unknown as CanvasRenderingContext2D);

    const presenter = new HwVideo2DCanvasPresenter(canvas);
    presenter.resize(1280, 800, 2); // 2560x1600 backing; 2560x1440 video has top/bottom letterbox

    const idr = createMockFrame(1000, 2560, 1440);
    const delta = createMockFrame(2000, 2560, 1440);
    const onIdrDrawn = vi.fn();
    const onDeltaDrawn = vi.fn();

    // Pinned candidate IDR must NOT be evicted by delta arriving before rAF
    now = 510;
    presenter.renderVideoFrame(idr as unknown as VideoFrame, 2560, 1440, onIdrDrawn, {
      generation: 2,
      pinUntilDrawn: true,
    });
    now = 512;
    presenter.renderVideoFrame(delta as unknown as VideoFrame, 2560, 1440, onDeltaDrawn, {
      generation: 2,
      pinUntilDrawn: false,
    });
    expect(idr.closed).toBe(false);
    expect(delta.closed).toBe(false);

    // First rAF draws pinned IDR, clears the 2 top/bottom letterbox bars once, closes IDR, schedules next rAF for delta
    now = 516;
    expect(rafQueue).toHaveLength(1);
    rafQueue.shift()!(now);
    expect(ctx2d.fillRect).toHaveBeenCalledTimes(2);
    expect(ctx2d.drawImage).toHaveBeenCalledTimes(1);
    expect(idr.closed).toBe(true);
    expect(onIdrDrawn).toHaveBeenCalledTimes(1);
    expect(delta.closed).toBe(false);

    // Second rAF draws delta on identical layout WITHOUT redundant fillRect!
    now = 524;
    expect(rafQueue).toHaveLength(1);
    rafQueue.shift()!(now);
    expect(ctx2d.fillRect).toHaveBeenCalledTimes(2);
    expect(ctx2d.drawImage).toHaveBeenCalledTimes(2);
    expect(delta.closed).toBe(true);
    expect(onDeltaDrawn).toHaveBeenCalledTimes(1);

    const stats = presenter.takePresentStats();
    expect(stats.droppedFrames).toBe(0);
    expect(stats.submittedDrawFps).toBeGreaterThan(0);
    presenter.dispose();
  });

  it("F-001: assigns monotonic timestamps across same-config decoder reuse when wire ptsUs resets, drops colliding old-gen output, and promotes strictly on real gen 3 IDR", async () => {
    const origVD = globalThis.VideoDecoder;
    const origChunk = globalThis.EncodedVideoChunk;
    MockVideoDecoder.instances = [];
    MockVideoDecoder.supportCheck = async (config) => ({ supported: true, config });
    (globalThis as Record<string, unknown>).VideoDecoder = MockVideoDecoder;
    (globalThis as Record<string, unknown>).EncodedVideoChunk = MockEncodedVideoChunk;

    try {
      const decoded: Array<{ frame: MockVideoFrame; meta: DecodedHwFrameMeta; onDrawn: () => void }> =
        [];
      const acks: Array<{ generation: number; frameSeq: bigint }> = [];
      const controller = new HwVideoDecoderController({
        onDecodedFrame: (frame, meta, onDrawn) => {
          decoded.push({ frame: frame as unknown as MockVideoFrame, meta, onDrawn });
        },
        onHwAck: (generation, frameSeq) => acks.push({ generation, frameSeq }),
        onFallbackToTile: vi.fn(),
      });

      // Generation 2 initial IDR (wire ptsUs = 500n) -> commits gen 2
      controller.handleSlhvPacket(makeSlhvPacket({ generation: 2, frameSeq: 1n, ptsUs: 500n }));
      await flushMicrotasks();
      expect(MockVideoDecoder.instances).toHaveLength(1);
      const dec = MockVideoDecoder.instances[0];
      expect(dec.decodedChunks[0].timestamp).toBe(500);
      dec.emitOutput(createMockFrame(500));
      decoded[0].onDrawn();
      expect(controller.committedGeneration).toBe(2);

      // In-flight gen 2 delta frame at wire ptsUs = 1000n (still inside decoder pipeline!)
      controller.handleSlhvPacket(
        makeSlhvPacket({
          generation: 2,
          frameSeq: 2n,
          ptsUs: 1000n,
          flags: 0,
          isKeyframe: false,
          isGenerationChanged: false,
          codecConfig: new Uint8Array(0),
        })
      );
      expect(dec.decodedChunks[1].timestamp).toBe(1000);

      // Same-config rollover to gen 3 IDR where wire ptsUs resets back to 1000n!
      controller.handleSlhvPacket(makeSlhvPacket({ generation: 3, frameSeq: 1n, ptsUs: 1000n }));
      await flushMicrotasks();

      // Reused decoder MUST NOT rebuild and MUST assign distinct chunk timestamps (1000 vs 1001)!
      expect(MockVideoDecoder.instances).toHaveLength(1);
      expect(dec.closed).toBe(false);
      expect(dec.decodedChunks).toHaveLength(3);
      expect(dec.decodedChunks[1].timestamp).toBe(1000);
      expect(dec.decodedChunks[2].timestamp).toBe(1001);

      // In-flight old-gen output (timestamp=1000) pops out -> MUST close & drop cleanly without promoting or ACKing gen 3!
      const staleOldGenFrame = createMockFrame(1000);
      dec.emitOutput(staleOldGenFrame);
      expect(staleOldGenFrame.closed).toBe(true);
      expect(decoded).toHaveLength(1);
      expect(controller.committedGeneration).toBe(2);
      expect(acks.some((a) => a.generation === 3)).toBe(false);

      // Real gen 3 IDR (timestamp=1001) pops out -> preserves real wire ptsUs=1000n and promotes strictly on draw!
      const realGen3Idr = createMockFrame(1001);
      dec.emitOutput(realGen3Idr);
      expect(realGen3Idr.closed).toBe(false);
      expect(decoded).toHaveLength(2);
      expect(decoded[1].meta.generation).toBe(3);
      expect(decoded[1].meta.frameSeq).toBe(1n);
      expect(decoded[1].meta.ptsUs).toBe(1000n);
      expect(decoded[1].meta.isCandidateIdr).toBe(true);
      expect(controller.committedGeneration).toBe(2);
      expect(acks.some((a) => a.generation === 3)).toBe(false);

      decoded[1].onDrawn();
      expect(controller.committedGeneration).toBe(3);
      expect(acks).toContainEqual({ generation: 3, frameSeq: 1n });

      // Unmatched output timestamp has no loose fallback -> closed & dropped strictly
      const unmatched = createMockFrame(9999);
      dec.emitOutput(unmatched);
      expect(unmatched.closed).toBe(true);
      expect(decoded).toHaveLength(2);

      controller.dispose();
    } finally {
      if (origVD === undefined) {
        delete (globalThis as Record<string, unknown>).VideoDecoder;
      } else {
        globalThis.VideoDecoder = origVD;
      }
      if (origChunk === undefined) {
        delete (globalThis as Record<string, unknown>).EncodedVideoChunk;
      } else {
        globalThis.EncodedVideoChunk = origChunk;
      }
    }
  });

  it("F-002: keeps visible layer & display metadata monotonic across two layers regardless of Tile vs HW draw callback order", () => {
    const queuedTileDraws: Array<{ gen: number; cb: () => void }> = [];
    const queuedHwDraws: Array<{ gen: number; cb: () => void }> = [];
    const retiredMinGens: number[] = [];

    let visibleLayer: "tile" | "hw" = "tile";
    let committedMeta: {
      generation: number;
      width: number;
      height: number;
      displayId?: number;
      pipeline?: string;
    } | null = null;
    const commits: Array<{ generation: number; drawnLayer: "tile" | "hw"; width: number; height: number }> = [];

    const coordinator = new SessionMediaCommitCoordinator({
      applyTileToRenderer: (pkt, onDrawn) => {
        queuedTileDraws.push({ gen: pkt.generation, cb: onDrawn });
      },
      renderVideoToRenderer: (_frame, _w, _h, onDrawn, opts) => {
        queuedHwDraws.push({ gen: opts.generation, cb: onDrawn });
      },
      releaseTileAck: vi.fn(),
      retireHwDecoder: vi.fn(),
      retireRendererDraws: (minGen) => {
        retiredMinGens.push(minGen);
      },
      onCommitDisplayState: (commit) => {
        visibleLayer = commit.drawnLayer;
        committedMeta = {
          generation: commit.generation,
          width: commit.width,
          height: commit.height,
          displayId: commit.displayId ?? committedMeta?.displayId,
          pipeline: commit.pipeline ?? committedMeta?.pipeline,
        };
        commits.push({
          generation: commit.generation,
          drawnLayer: commit.drawnLayer,
          width: commit.width,
          height: commit.height,
        });
      },
    });

    // Seed gen 1 Tile metadata and queue a gen 1 Tile draw (not drawn yet!)
    coordinator.handleSessionSnapshotMeta(1, "Tile", 10, 60);
    coordinator.handleSlvfPacket(
      makeSlvfPacket({ generation: 1, frameSeq: 1n, width: 1920, height: 1080 })
    );
    expect(queuedTileDraws).toHaveLength(1);

    // Order (a): gen 2 H.264 candidate IDR queues, draws & commits FIRST, then stale gen 1 Tile callback fires!
    const gen2Frame = createMockFrame(2000, 2560, 1440);
    const onGen2DecoderDrawn = vi.fn();
    coordinator.handleVideoPipelineChanged({
      generation: 2,
      active: "HwH264",
      display_id: 20,
      coded_width: 2560,
      coded_height: 1440,
      applied_fps: 120,
    });
    coordinator.handleDecodedHwFrame(
      gen2Frame as unknown as VideoFrame,
      {
        generation: 2,
        frameSeq: 1n,
        ptsUs: 2000n,
        displayId: 20,
        width: 2560,
        height: 1440,
        decodeMs: 1.0,
        isCandidateIdr: true,
      },
      onGen2DecoderDrawn
    );
    expect(queuedHwDraws).toHaveLength(1);

    // Gen 2 HW candidate IDR draws first -> commits gen 2, retires < 2 draws, switches layer to HW
    queuedHwDraws.shift()!.cb();
    expect(coordinator.committedGeneration).toBe(2);
    expect(visibleLayer).toBe("hw");
    expect(retiredMinGens).toContain(2);
    expect(committedMeta).toEqual({
      generation: 2,
      width: 2560,
      height: 1440,
      displayId: 20,
      pipeline: "HwH264",
    });
    expect(onGen2DecoderDrawn).toHaveBeenCalledTimes(1);

    // Stale gen 1 Tile callback fires AFTER gen 2 HW commit -> MUST NOT switch layer to tile or clobber metadata!
    queuedTileDraws.shift()!.cb();
    expect(visibleLayer).toBe("hw");
    expect(coordinator.committedGeneration).toBe(2);
    expect(committedMeta).toEqual({
      generation: 2,
      width: 2560,
      height: 1440,
      displayId: 20,
      pipeline: "HwH264",
    });
    expect(commits).toHaveLength(1);

    // Order (b): Queue a gen 2 HW steady-state draw AND a gen 3 Tile draw; gen 3 Tile commits FIRST,
    // then the stale gen 2 HW draw callback fires -> MUST NOT switch visible layer back to HW!
    const gen2Delta = createMockFrame(3000, 2560, 1440);
    const onGen2DeltaDrawn = vi.fn();
    coordinator.handleDecodedHwFrame(
      gen2Delta as unknown as VideoFrame,
      {
        generation: 2,
        frameSeq: 2n,
        ptsUs: 3000n,
        displayId: 20,
        width: 2560,
        height: 1440,
        decodeMs: 1.0,
        isCandidateIdr: false,
      },
      onGen2DeltaDrawn
    );
    expect(queuedHwDraws).toHaveLength(1);

    coordinator.handleVideoPipelineChanged({
      generation: 3,
      active: "Tile",
      display_id: 30,
      coded_width: 1920,
      coded_height: 1080,
      applied_fps: 60,
    });
    coordinator.handleSlvfPacket(
      makeSlvfPacket({ generation: 3, frameSeq: 10n, width: 1920, height: 1080 })
    );
    expect(queuedTileDraws).toHaveLength(1);

    // Gen 3 Tile draws & commits first -> retires < 3 draws and switches visible layer to tile
    queuedTileDraws.shift()!.cb();
    expect(coordinator.committedGeneration).toBe(3);
    expect(visibleLayer).toBe("tile");
    expect(retiredMinGens.filter((g) => g === 3).length).toBeGreaterThanOrEqual(2);
    expect(committedMeta).toEqual({
      generation: 3,
      width: 1920,
      height: 1080,
      displayId: 30,
      pipeline: "Tile",
    });

    // Stale gen 2 HW callback fires AFTER gen 3 Tile commit -> MUST NOT switch layer back to HW!
    queuedHwDraws.shift()!.cb();
    expect(visibleLayer).toBe("tile");
    expect(coordinator.committedGeneration).toBe(3);
    expect(onGen2DeltaDrawn).not.toHaveBeenCalled();
    expect(committedMeta).toEqual({
      generation: 3,
      width: 1920,
      height: 1080,
      displayId: 30,
      pipeline: "Tile",
    });
    expect(commits).toHaveLength(2);
  });

  it("F-004: HwVideo2DCanvasPresenter reuses a single staticSnapshotCanvas across consecutive resizes without recapturing downscaled pixels", () => {
    const rafQueue: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {
      rafQueue.length = 0;
    });

    const mainCtx = {
      imageSmoothingEnabled: true,
      imageSmoothingQuality: "low",
      fillStyle: "#000000",
      fillRect: vi.fn(),
      drawImage: vi.fn(),
    };
    const snapshotCtx = {
      drawImage: vi.fn(),
    };

    const mainCanvas = document.createElement("canvas");
    vi.spyOn(mainCanvas, "getContext").mockReturnValue(mainCtx as unknown as CanvasRenderingContext2D);

    let createdSnapshotCanvases = 0;
    const origCreateElement = document.createElement.bind(document);
    vi.spyOn(document, "createElement").mockImplementation(((tagName: string, options?: ElementCreationOptions) => {
      const el = origCreateElement(tagName, options);
      if (tagName.toLowerCase() === "canvas") {
        createdSnapshotCanvases += 1;
        vi.spyOn(el as HTMLCanvasElement, "getContext").mockReturnValue(
          snapshotCtx as unknown as CanvasRenderingContext2D
        );
      }
      return el;
    }) as typeof document.createElement);

    const presenter = new HwVideo2DCanvasPresenter(mainCanvas);
    presenter.resize(1280, 720, 1);

    // Draw first VideoFrame at 1280x720
    const frame1 = createMockFrame(1000, 1280, 720);
    presenter.renderVideoFrame(frame1 as unknown as VideoFrame, 1280, 720);
    rafQueue.shift()!(16);
    expect(createdSnapshotCanvases).toBe(0);
    expect(snapshotCtx.drawImage).toHaveBeenCalledTimes(0);

    // 3 consecutive resizes during window drag: snapshot canvas MUST be allocated & captured ONLY ONCE!
    presenter.resize(800, 450, 1);
    presenter.resize(400, 225, 1);
    presenter.resize(1280, 720, 1);

    expect(createdSnapshotCanvases).toBe(1);
    expect(snapshotCtx.drawImage).toHaveBeenCalledTimes(1);
    expect(snapshotCtx.drawImage).toHaveBeenCalledWith(mainCanvas, 0, 0, 1280, 720, 0, 0, 1280, 720);
    // Main canvas drew frame1 + 3 preserved-bitmap redraws from the crisp 1280x720 snapshot
    expect(mainCtx.drawImage).toHaveBeenCalledTimes(4);
    expect(mainCtx.drawImage.mock.calls[3][3]).toBe(1280);
    expect(mainCtx.drawImage.mock.calls[3][4]).toBe(720);

    // After a fresh VideoFrame draws, next resize recaptures into the SAME snapshot canvas (zero new allocation)
    const frame2 = createMockFrame(2000, 1280, 720);
    presenter.renderVideoFrame(frame2 as unknown as VideoFrame, 1280, 720);
    rafQueue.shift()!(32);
    presenter.resize(960, 540, 1);
    expect(createdSnapshotCanvases).toBe(1);
    expect(snapshotCtx.drawImage).toHaveBeenCalledTimes(2);

    presenter.dispose();
  });

  it("F-005: HwVideo2DCanvasPresenter marks isReady=false and hands unclosed candidate IDR VideoFrame to onDrawError when ctx.drawImage throws", () => {
    const rafQueue: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {
      rafQueue.length = 0;
    });

    const drawBoom = new DOMException("Unsupported VideoFrame pixel format", "InvalidStateError");
    const ctx2d = {
      imageSmoothingEnabled: true,
      imageSmoothingQuality: "low",
      fillStyle: "#000000",
      fillRect: vi.fn(),
      drawImage: vi.fn(() => {
        throw drawBoom;
      }),
    };
    const canvas = document.createElement("canvas");
    vi.spyOn(canvas, "getContext").mockReturnValue(ctx2d as unknown as CanvasRenderingContext2D);

    const onDrawError = vi.fn();
    const presenter = new HwVideo2DCanvasPresenter(canvas, { onDrawError });
    presenter.resize(1280, 720, 1);
    expect(presenter.isReady).toBe(true);

    const candidateIdr = createMockFrame(1000, 2560, 1440);
    const queuedDelta = createMockFrame(2000, 2560, 1440);
    const onIdrDrawn = vi.fn();
    const onDeltaDrawn = vi.fn();

    presenter.renderVideoFrame(candidateIdr as unknown as VideoFrame, 2560, 1440, onIdrDrawn, {
      generation: 2,
      pinUntilDrawn: true,
    });
    presenter.renderVideoFrame(queuedDelta as unknown as VideoFrame, 2560, 1440, onDeltaDrawn, {
      generation: 2,
      pinUntilDrawn: false,
    });

    expect(rafQueue).toHaveLength(1);
    rafQueue.shift()!(16);

    // Presenter MUST disable itself, close remaining queued frames, NOT invoke onIdrDrawn,
    // and hand the STILL-OPEN candidate IDR frame & metadata cleanly to onDrawError!
    expect(presenter.isReady).toBe(false);
    expect(queuedDelta.closed).toBe(true);
    expect(candidateIdr.closed).toBe(false);
    expect(onIdrDrawn).not.toHaveBeenCalled();
    expect(onDrawError).toHaveBeenCalledTimes(1);
    expect(onDrawError).toHaveBeenCalledWith(
      candidateIdr,
      2560,
      1440,
      onIdrDrawn,
      { generation: 2, pinUntilDrawn: true },
      drawBoom
    );

    // Subsequent frames submitted to the failed presenter close immediately without scheduling rAF
    const lateFrame = createMockFrame(3000, 2560, 1440);
    presenter.renderVideoFrame(lateFrame as unknown as VideoFrame, 2560, 1440);
    expect(lateFrame.closed).toBe(true);
    expect(rafQueue).toHaveLength(0);

    candidateIdr.close();
    presenter.dispose();
  });

  it("F-006: RemoteHud hover breakdown shows raw submitted_draw_fps (including 0 on stalls) and accurate H.264 accel mode wording", () => {
    const displays: DisplayInfo[] = [
      {
        id: 1,
        name: "DISPLAY1",
        width_px: 2560,
        height_px: 1440,
        logical_width: 2560,
        logical_height: 1440,
        scale_factor: 1,
        x: 0,
        y: 0,
        is_primary: true,
        refresh_hz: 120,
      },
    ];

    const preferHwHtml = renderToStaticMarkup(
      React.createElement(RemoteHud, {
        visible: true,
        pinned: true,
        onTogglePin: noop,
        peerName: "Workstation",
        telemetry: { ...baseTelemetry, fps: 120, submitted_draw_fps: 0, active_pipeline: "HwH264" },
        displays,
        activeDisplayId: 1,
        onSwitchDisplay: noop,
        scaleMode: "fit",
        onToggleScaleMode: noop,
        qualityMode: "Auto",
        onSetQualityMode: noop,
        resolutionPreset: "Logical1x",
        onSetResolutionPreset: noop,
        targetFps: "Fps120",
        onSetTargetFps: noop,
        activePipeline: "HwH264",
        appliedFps: 120,
        hwDecodeAccel: "prefer-hardware",
        clipboardEnabled: true,
        onToggleClipboard: noop,
        capabilities: baseCaps,
        onSendShortcut: noop,
        drawerOpen: false,
        activeTransfersCount: 0,
        onToggleDrawer: noop,
        isFullscreen: false,
        onToggleFullscreen: noop,
        onDisconnect: noop,
        onHoverChange: noop,
        defaultShowTelemetryTip: true,
      })
    );

    expect(preferHwHtml).toContain("H.264 (硬件优先)");
    expect(preferHwHtml).toContain("120 / 0 fps");

    const compatHtml = renderToStaticMarkup(
      React.createElement(RemoteHud, {
        visible: true,
        pinned: true,
        onTogglePin: noop,
        peerName: "Workstation",
        telemetry: { ...baseTelemetry, fps: 60, submitted_draw_fps: 59.8, active_pipeline: "HwH264" },
        displays,
        activeDisplayId: 1,
        onSwitchDisplay: noop,
        scaleMode: "fit",
        onToggleScaleMode: noop,
        qualityMode: "Auto",
        onSetQualityMode: noop,
        resolutionPreset: "Logical1x",
        onSetResolutionPreset: noop,
        targetFps: "Fps60",
        onSetTargetFps: noop,
        activePipeline: "HwH264",
        appliedFps: 60,
        hwDecodeAccel: "no-preference",
        clipboardEnabled: true,
        onToggleClipboard: noop,
        capabilities: baseCaps,
        onSendShortcut: noop,
        drawerOpen: false,
        activeTransfersCount: 0,
        onToggleDrawer: noop,
        isFullscreen: false,
        onToggleFullscreen: noop,
        onDisconnect: noop,
        onHoverChange: noop,
        defaultShowTelemetryTip: true,
      })
    );

    expect(compatHtml).toContain("H.264 (兼容模式)");
    expect(compatHtml).toContain("60 / 60 fps");
  });

  it("F-007: keeps the displayed 2D canvas visible and preserves its bitmap on layout-changing drawImage failure until WebGL2 commits its replacement draw", () => {
    const rafCallbacks = new Map<number, FrameRequestCallback>();
    let nextRafId = 1;
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      const id = nextRafId++;
      rafCallbacks.set(id, cb);
      return id;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation((id) => {
      rafCallbacks.delete(id);
    });
    const runNextRaf = (ts: number) => {
      const next = rafCallbacks.entries().next();
      if (next.done) return false;
      const [id, cb] = next.value;
      rafCallbacks.delete(id);
      cb(ts);
      return true;
    };

    // 1. Set up stacked WebGL2 canvas (underneath) and 2D HW canvas (on top)
    const { canvas: glCanvas, gl } = createMockWebGl2Canvas();
    const glRenderer = new WebGl2FrameRenderer(glCanvas, {
      onFramePresented: vi.fn(),
    });
    glRenderer.resize(1280, 720, 1);

    let failNext2dDraw = false;
    const drawOps: Array<{ op: "drawImage" | "fillRect"; args: unknown[] }> = [];
    const ctx2d = {
      imageSmoothingEnabled: true,
      imageSmoothingQuality: "low",
      fillStyle: "#000000",
      fillRect: vi.fn((...args: unknown[]) => {
        drawOps.push({ op: "fillRect", args });
      }),
      drawImage: vi.fn((...args: unknown[]) => {
        if (failNext2dDraw) {
          throw new DOMException("GPU surface lost on format switch", "InvalidStateError");
        }
        drawOps.push({ op: "drawImage", args });
      }),
    };
    const hwCanvas = document.createElement("canvas");
    vi.spyOn(hwCanvas, "getContext").mockReturnValue(ctx2d as unknown as CanvasRenderingContext2D);

    let hwCanvasVisible = false;
    let activeHwPresenter: HwVideo2DCanvasPresenter | null = null;
    const presenter = new HwVideo2DCanvasPresenter(hwCanvas, {
      onDrawError: (frame, width, height, onDrawn, opts) => {
        handoffFailedHw2dDrawToWebGl({
          frame,
          width,
          height,
          onDrawn,
          opts,
          clearActiveHwPresenter: () => {
            if (activeHwPresenter === presenter) {
              activeHwPresenter = null;
            }
          },
          disposeFailedPresenter: () => {
            presenter.dispose();
          },
          fallbackRenderVideoFrame: (f, w, h, cb, o) =>
            glRenderer.renderVideoFrame(f, w, h, cb, o),
          hideHwCanvasImmediately: () => {
            hwCanvasVisible = false;
          },
        });
      },
    });
    presenter.resize(1280, 720, 1);
    activeHwPresenter = presenter;

    const committedStates: Array<{
      generation: number;
      width: number;
      height: number;
      drawnLayer: "tile" | "hw";
      hwCanvasVisible: boolean;
    }> = [];

    const coordinator = new SessionMediaCommitCoordinator({
      applyTileToRenderer: (pkt, onDrawn) => glRenderer.applySlvfPacket(pkt, onDrawn),
      renderVideoToRenderer: (frame, width, height, onDrawn, opts) => {
        if (activeHwPresenter && activeHwPresenter.isReady) {
          activeHwPresenter.renderVideoFrame(frame, width, height, onDrawn, opts);
          return;
        }
        glRenderer.renderVideoFrame(frame, width, height, onDrawn, opts);
      },
      releaseTileAck: vi.fn(),
      retireHwDecoder: vi.fn(),
      retireRendererDraws: (minGen) => {
        glRenderer.retireQueuedDraws(minGen);
        activeHwPresenter?.retireQueuedDraws(minGen);
      },
      onCommitDisplayState: (commit) => {
        hwCanvasVisible = shouldShowHw2dCanvas(
          commit.drawnLayer,
          Boolean(activeHwPresenter?.isReady)
        );
        committedStates.push({
          generation: commit.generation,
          width: commit.width,
          height: commit.height,
          drawnLayer: commit.drawnLayer,
          hwCanvasVisible,
        });
      },
    });

    // 2. Commit initial gen-1 Tile frame onto WebGL2 underneath (hwCanvasVisible = false)
    coordinator.handleVideoPipelineChanged({
      generation: 1,
      active: "Tile",
      display_id: 1,
      coded_width: 1280,
      coded_height: 720,
      applied_fps: 60,
    });
    coordinator.handleSlvfPacket(
      makeSlvfPacket({
        generation: 1,
        frameSeq: 1n,
        width: 1280,
        height: 720,
        flags: SLVF_FLAG_FULL_SNAPSHOT | SLVF_FLAG_GENERATION_CHANGED,
        isFullSnapshot: true,
        isGenerationChanged: true,
      })
    );
    expect(runNextRaf(16)).toBe(true);
    expect(coordinator.committedGeneration).toBe(1);
    expect(hwCanvasVisible).toBe(false);

    // 3. Commit gen-2 HW H.264 letterboxed 4:3 frame on 2D canvas -> clears letterbox AFTER drawImage
    coordinator.handleVideoPipelineChanged({
      generation: 2,
      active: "HwH264",
      display_id: 1,
      coded_width: 960,
      coded_height: 720,
      applied_fps: 120,
    });
    const gen2Idr = createMockFrame(1000, 960, 720);
    const onGen2Drawn = vi.fn();
    coordinator.handleDecodedHwFrame(
      gen2Idr as unknown as VideoFrame,
      {
        generation: 2,
        frameSeq: 2n,
        ptsUs: 1000n,
        displayId: 1,
        width: 960,
        height: 720,
        decodeMs: 2,
        isCandidateIdr: true,
      },
      onGen2Drawn
    );
    expect(runNextRaf(32)).toBe(true);
    expect(coordinator.committedGeneration).toBe(2);
    expect(hwCanvasVisible).toBe(true);
    expect(onGen2Drawn).toHaveBeenCalledTimes(1);
    // drawImage MUST execute before letterbox margin fillRects, and margins must not overpaint [160..1120]
    expect(drawOps[0].op).toBe("drawImage");
    expect(drawOps.slice(1).map((op) => op.op)).toEqual(["fillRect", "fillRect"]);
    expect(drawOps[1].args).toEqual([0, 0, 160, 720]);
    expect(drawOps[2].args).toEqual([1120, 0, 160, 720]);

    // 4. Trigger a layout-changing gen-3 HW frame (1280x600 ultrawide) whose 2D drawImage THROWS!
    drawOps.length = 0;
    ctx2d.fillRect.mockClear();
    failNext2dDraw = true;
    coordinator.handleVideoPipelineChanged({
      generation: 3,
      active: "HwH264",
      display_id: 2,
      coded_width: 1280,
      coded_height: 600,
      applied_fps: 120,
    });
    const gen3Idr = createMockFrame(2000, 1280, 600);
    const onGen3Drawn = vi.fn();
    coordinator.handleDecodedHwFrame(
      gen3Idr as unknown as VideoFrame,
      {
        generation: 3,
        frameSeq: 3n,
        ptsUs: 2000n,
        displayId: 2,
        width: 1280,
        height: 600,
        decodeMs: 2,
        isCandidateIdr: true,
      },
      onGen3Drawn
    );

    // Execute the failing 2D rAF ONLY (WebGL2 replacement rAF has NOT executed yet!)
    expect(runNextRaf(48)).toBe(true);

    // INTERVAL ASSERTIONS (between 2D failure handoff and WebGL2 replacement draw):
    // - 2D canvas MUST NOT have cleared or mutated its displayed gen-2 bitmap
    expect(ctx2d.fillRect).not.toHaveBeenCalled();
    // - 2D presenter is retired and cleared, yet hwCanvasVisible MUST REMAIN TRUE until WebGL2 draws!
    expect(presenter.isReady).toBe(false);
    expect(activeHwPresenter).toBeNull();
    expect(hwCanvasVisible).toBe(true);
    // - Candidate IDR is handed off unclosed to WebGL2 and gen-3 has NOT committed yet
    expect(gen3Idr.closed).toBe(false);
    expect(onGen3Drawn).not.toHaveBeenCalled();
    expect(coordinator.committedGeneration).toBe(2);
    expect(rafCallbacks.size).toBe(1);

    // 5. Now execute WebGL2's replacement rAF -> uploads gen3Idr and atomically flips hwCanvasVisible=false
    expect(runNextRaf(64)).toBe(true);
    expect(gl.texImage2D).toHaveBeenCalledWith(
      gl.TEXTURE_2D,
      0,
      gl.RGBA,
      gl.RGBA,
      gl.UNSIGNED_BYTE,
      gen3Idr
    );
    expect(gen3Idr.closed).toBe(true);
    expect(onGen3Drawn).toHaveBeenCalledTimes(1);
    expect(coordinator.committedGeneration).toBe(3);
    expect(hwCanvasVisible).toBe(false);
    expect(committedStates[committedStates.length - 1]).toEqual({
      generation: 3,
      width: 1280,
      height: 600,
      drawnLayer: "hw",
      hwCanvasVisible: false,
    });

    glRenderer.dispose();
  });
});
