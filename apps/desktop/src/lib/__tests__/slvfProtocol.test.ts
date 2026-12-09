import { describe, expect, it } from "vitest";
import {
  MAX_CODEC_CONFIG_BYTES,
  MAX_HW_VIDEO_PAYLOAD_BYTES,
  MAX_TEXT_INPUT_BYTES,
  MouseButtonCode,
  SLHV_FLAG_GENERATION_CHANGED,
  SLHV_FLAG_KEYFRAME,
  SLHV_HEADER_BYTES,
  SLVF_FLAG_FULL_SNAPSHOT,
  SLVF_FLAG_GENERATION_CHANGED,
  SLVF_HEADER_BYTES,
  codecStringFromAvcC,
  encodeKeyEvent,
  encodeMouseButton,
  encodeMouseScroll,
  encodePointerMove,
  encodePresentStats,
  encodeReleaseAllKeys,
  encodeTextInput,
  encodeWsAck,
  encodeWsHwAck,
  parseSlhvPacket,
  parseSlvfPacket,
} from "../slvfProtocol";

/** Helper to construct a valid SLVF binary packet in exact Rust LE wire format. */
function buildSlvfBytes(params: {
  magic?: string;
  frameSeq: bigint;
  width: number;
  height: number;
  generation: number;
  flags: number;
  tiles: Array<{ x: number; y: number; w: number; h: number; rgba: Uint8Array }>;
}): Uint8Array {
  const totalTileBytes = params.tiles.reduce((acc, t) => acc + 8 + t.rgba.byteLength, 0);
  const buf = new ArrayBuffer(SLVF_HEADER_BYTES + totalTileBytes);
  const view = new DataView(buf);
  const bytes = new Uint8Array(buf);

  const magic = params.magic ?? "SLVF";
  for (let i = 0; i < 4; i++) {
    bytes[i] = magic.charCodeAt(i);
  }
  view.setBigUint64(4, params.frameSeq, true);
  view.setUint16(12, params.width, true);
  view.setUint16(14, params.height, true);
  view.setUint32(16, params.generation, true);
  view.setUint16(20, params.tiles.length, true);
  view.setUint16(22, params.flags, true);

  let offset = SLVF_HEADER_BYTES;
  for (const tile of params.tiles) {
    view.setUint16(offset, tile.x, true);
    view.setUint16(offset + 2, tile.y, true);
    view.setUint16(offset + 4, tile.w, true);
    view.setUint16(offset + 6, tile.h, true);
    offset += 8;
    bytes.set(tile.rgba, offset);
    offset += tile.rgba.byteLength;
  }

  return bytes;
}

/** Helper to construct an SLHV binary packet in exact 40-byte LE Rust wire format. */
function buildSlhvBytes(params: {
  magic?: string;
  frameSeq: bigint;
  ptsUs: bigint;
  displayId: number;
  width: number;
  height: number;
  generation: number;
  flags: number;
  codecConfig: Uint8Array;
  data: Uint8Array;
  overrideConfigLen?: number;
  overridePayloadLen?: number;
}): Uint8Array {
  const buf = new ArrayBuffer(
    SLHV_HEADER_BYTES + params.codecConfig.byteLength + params.data.byteLength
  );
  const view = new DataView(buf);
  const bytes = new Uint8Array(buf);

  const magic = params.magic ?? "SLHV";
  for (let i = 0; i < 4; i++) {
    bytes[i] = magic.charCodeAt(i);
  }
  view.setBigUint64(4, params.frameSeq, true);
  view.setBigUint64(12, params.ptsUs, true);
  view.setUint32(20, params.displayId, true);
  view.setUint16(24, params.width, true);
  view.setUint16(26, params.height, true);
  view.setUint32(28, params.generation, true);
  view.setUint16(32, params.flags, true);
  view.setUint16(34, params.overrideConfigLen ?? params.codecConfig.byteLength, true);
  view.setUint32(36, params.overridePayloadLen ?? params.data.byteLength, true);

  bytes.set(params.codecConfig, SLHV_HEADER_BYTES);
  bytes.set(params.data, SLHV_HEADER_BYTES + params.codecConfig.byteLength);
  return bytes;
}

describe("slvfProtocol — Rust golden byte parity", () => {
  it("encodes all 7 binary client opcodes (0x01..0x07) matching sl-protocol golden fixtures byte-for-byte", () => {
    // 0x01 WS_ACK (9 bytes) — golden fixture from crates/sl-protocol/tests/protocol_tests.rs
    const ack = encodeWsAck(0x0102030405060708n);
    expect(Array.from(ack)).toEqual([0x01, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01]);

    // 0x02 PointerMove (17 bytes)
    const ptr = encodePointerMove(0x11223344, 0.5, 0.25, 0x55667788);
    expect(ptr.byteLength).toBe(17);
    expect(Array.from(ptr)).toEqual([
      0x02,
      0x44, 0x33, 0x22, 0x11,
      0x00, 0x00, 0x00, 0x3f,
      0x00, 0x00, 0x80, 0x3e,
      0x88, 0x77, 0x66, 0x55,
    ]);

    // 0x03 MouseButton (19 bytes)
    const btn = encodeMouseButton(1, 0.75, 1.0, 42, MouseButtonCode.Right, true);
    expect(btn.byteLength).toBe(19);
    expect(Array.from(btn)).toEqual([
      0x03,
      0x01, 0x00, 0x00, 0x00,
      0x00, 0x00, 0x40, 0x3f,
      0x00, 0x00, 0x80, 0x3f,
      0x2a, 0x00, 0x00, 0x00,
      0x01,
      0x01,
    ]);

    // 0x04 MouseScroll (25 bytes)
    const scroll = encodeMouseScroll(2, 0.5, 0.5, 99, -1.5, 2.0);
    expect(scroll.byteLength).toBe(25);
    expect(Array.from(scroll)).toEqual([
      0x04,
      0x02, 0x00, 0x00, 0x00,
      0x00, 0x00, 0x00, 0x3f,
      0x00, 0x00, 0x00, 0x3f,
      0x63, 0x00, 0x00, 0x00,
      0x00, 0x00, 0xc0, 0xbf,
      0x00, 0x00, 0x00, 0x40,
    ]);

    // 0x05 KeyEvent (4 bytes)
    const key = encodeKeyEvent(0x012b, false);
    expect(Array.from(key)).toEqual([0x05, 0x2b, 0x01, 0x00]);

    // 0x06 TextInput (5 + N bytes, UTF-8 Chinese "你好")
    const text = encodeTextInput("你好");
    expect(Array.from(text)).toEqual([
      0x06,
      0x06, 0x00, 0x00, 0x00,
      0xe4, 0xbd, 0xa0, 0xe5, 0xa5, 0xbd,
    ]);

    // 0x07 ReleaseAllKeys (1 byte)
    const rel = encodeReleaseAllKeys();
    expect(Array.from(rel)).toEqual([0x07]);
  });

  it("rejects non-finite floats and TextInput exceeding 4096 UTF-8 bytes", () => {
    expect(() => encodePointerMove(1, Number.NaN, 0.5, 1)).toThrow();
    expect(() => encodePointerMove(1, 0.5, Number.POSITIVE_INFINITY, 1)).toThrow();
    expect(() => encodeMouseButton(1, Number.NaN, 0.5, 1, MouseButtonCode.Left, true)).toThrow();
    expect(() => encodeMouseScroll(1, 0.5, 0.5, 1, Number.NEGATIVE_INFINITY, 0)).toThrow();

    // Exact 4096-byte ASCII passes; 4097-byte ASCII and 1366 Chinese chars (4098 bytes) fail.
    const maxOk = encodeTextInput("a".repeat(MAX_TEXT_INPUT_BYTES));
    expect(maxOk.byteLength).toBe(5 + MAX_TEXT_INPUT_BYTES);
    expect(() => encodeTextInput("a".repeat(MAX_TEXT_INPUT_BYTES + 1))).toThrow();
    expect(() => encodeTextInput("中".repeat(1366))).toThrow();
  });

  it("parses 24-byte LE SLVF golden packets for delta, generation change, and full snapshot", () => {
    const rgbaTile = new Uint8Array(64 * 64 * 4);
    for (let i = 0; i < rgbaTile.length; i += 4) {
      rgbaTile[i] = 200;
      rgbaTile[i + 1] = 100;
      rgbaTile[i + 2] = 50;
      rgbaTile[i + 3] = 255;
    }

    // Normal delta matching sl-codec golden fixture (128x128, single tile at 64,0)
    const deltaRaw = buildSlvfBytes({
      frameSeq: 2n,
      width: 128,
      height: 128,
      generation: 1,
      flags: 0,
      tiles: [{ x: 64, y: 0, w: 64, h: 64, rgba: rgbaTile }],
    });
    expect(Array.from(deltaRaw.slice(0, 24))).toEqual([
      0x53, 0x4c, 0x56, 0x46, // "SLVF"
      0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // frame_seq = 2 LE
      0x80, 0x00, // width = 128 LE
      0x80, 0x00, // height = 128 LE
      0x01, 0x00, 0x00, 0x00, // generation = 1 LE
      0x01, 0x00, // tile_count = 1 LE
      0x00, 0x00, // flags = 0 LE
    ]);

    const delta = parseSlvfPacket(deltaRaw);
    expect(delta.frameSeq).toBe(2n);
    expect(delta.width).toBe(128);
    expect(delta.height).toBe(128);
    expect(delta.generation).toBe(1);
    expect(delta.tileCount).toBe(1);
    expect(delta.flags).toBe(0);
    expect(delta.isFullSnapshot).toBe(false);
    expect(delta.isGenerationChanged).toBe(false);
    expect(delta.tiles).toHaveLength(1);
    expect(delta.tiles[0]).toMatchObject({ x: 64, y: 0, w: 64, h: 64 });
    expect(delta.tiles[0].rgba.byteLength).toBe(64 * 64 * 4);
    expect(Array.from(delta.tiles[0].rgba.slice(0, 4))).toEqual([200, 100, 50, 255]);

    // Generation changed + full snapshot flags
    const smallRgba = new Uint8Array([1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]);
    const snapRaw = buildSlvfBytes({
      frameSeq: 0x0102030405060708n,
      width: 2,
      height: 2,
      generation: 9,
      flags: SLVF_FLAG_FULL_SNAPSHOT | SLVF_FLAG_GENERATION_CHANGED,
      tiles: [{ x: 0, y: 0, w: 2, h: 2, rgba: smallRgba }],
    });
    const snap = parseSlvfPacket(snapRaw);
    expect(snap.frameSeq).toBe(0x0102030405060708n);
    expect(snap.generation).toBe(9);
    expect(snap.isFullSnapshot).toBe(true);
    expect(snap.isGenerationChanged).toBe(true);
  });

  it("rejects malformed, truncated, out-of-bounds, and trailing-byte SLVF packets", () => {
    const valid = buildSlvfBytes({
      frameSeq: 1n,
      width: 4,
      height: 4,
      generation: 1,
      flags: 0,
      tiles: [{ x: 0, y: 0, w: 2, h: 2, rgba: new Uint8Array(16) }],
    });

    // Too short for header
    expect(() => parseSlvfPacket(valid.slice(0, 23))).toThrow();

    // Bad magic
    const badMagic = new Uint8Array(valid);
    badMagic[0] = 0x58;
    expect(() => parseSlvfPacket(badMagic)).toThrow();

    // Truncated tile payload
    expect(() => parseSlvfPacket(valid.slice(0, valid.byteLength - 1))).toThrow();

    // Trailing extra byte
    const withTrailing = new Uint8Array(valid.byteLength + 1);
    withTrailing.set(valid, 0);
    expect(() => parseSlvfPacket(withTrailing)).toThrow();

    // Out-of-bounds tile (x + w > width)
    const oob = buildSlvfBytes({
      frameSeq: 1n,
      width: 4,
      height: 4,
      generation: 1,
      flags: 0,
      tiles: [{ x: 3, y: 0, w: 2, h: 2, rgba: new Uint8Array(16) }],
    });
    expect(() => parseSlvfPacket(oob)).toThrow();

    // Zero frame dimensions
    const zeroDim = buildSlvfBytes({
      frameSeq: 1n,
      width: 0,
      height: 4,
      generation: 1,
      flags: 0,
      tiles: [],
    });
    expect(() => parseSlvfPacket(zeroDim)).toThrow();
  });

  it("encodes 0x08 PresentStats and 0x09 HwAck matching Rust sl-protocol golden fixtures byte-for-byte", () => {
    // 0x08 PresentStats (17 bytes LE) — matches crates/sl-protocol/tests/protocol_tests.rs
    const stats = encodePresentStats(165.0, 3, 0.5, 1.25);
    expect(stats.byteLength).toBe(17);
    expect(Array.from(stats)).toEqual([
      0x08,
      0x00, 0x00, 0x25, 0x43, // 165.0 f32 LE
      0x03, 0x00, 0x00, 0x00, // dropped_frames = 3 LE
      0x00, 0x00, 0x00, 0x3f, // decode_ms = 0.5 f32 LE
      0x00, 0x00, 0xa0, 0x3f, // present_ms = 1.25 f32 LE
    ]);

    // 0x09 HwAck (13 bytes LE) — matches crates/sl-protocol/tests/protocol_tests.rs
    const hwAck = encodeWsHwAck(7, 0x0102030405060708n);
    expect(hwAck.byteLength).toBe(13);
    expect(Array.from(hwAck)).toEqual([
      0x09,
      0x07, 0x00, 0x00, 0x00,
      0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01,
    ]);

    // Reject non-finite floats and invalid fields
    expect(() => encodePresentStats(Number.NaN, 0, 0, 0)).toThrow();
    expect(() => encodePresentStats(60, 0, Number.POSITIVE_INFINITY, 0)).toThrow();
    expect(() => encodePresentStats(60, 0, 0, Number.NEGATIVE_INFINITY)).toThrow();
    expect(() => encodePresentStats(60, -1, 0, 0)).toThrow();
    expect(() => encodeWsHwAck(-1, 1n)).toThrow();
    expect(() => encodeWsHwAck(1, -1n)).toThrow();
  });

  it("parses 40-byte LE SLHV golden packets for IDR and delta frames", () => {
    const cfg = new Uint8Array([0x01, 0x64, 0x00, 0x3c]);
    const payload = new Uint8Array([0x00, 0x00, 0x00, 0x02, 0x65, 0x88]);
    const raw = buildSlhvBytes({
      frameSeq: 42n,
      ptsUs: 123456n,
      displayId: 9,
      width: 2560,
      height: 1440,
      generation: 3,
      flags: SLHV_FLAG_KEYFRAME | SLHV_FLAG_GENERATION_CHANGED,
      codecConfig: cfg,
      data: payload,
    });

    expect(raw.byteLength).toBe(SLHV_HEADER_BYTES + cfg.byteLength + payload.byteLength);
    expect(Array.from(raw.slice(0, 40))).toEqual([
      0x53, 0x4c, 0x48, 0x56, // "SLHV"
      0x2a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // frame_seq = 42 LE
      0x40, 0xe2, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, // pts_us = 123456 LE
      0x09, 0x00, 0x00, 0x00, // display_id = 9 LE
      0x00, 0x0a, // width = 2560 LE
      0xa0, 0x05, // height = 1440 LE
      0x03, 0x00, 0x00, 0x00, // generation = 3 LE
      0x03, 0x00, // flags = KEYFRAME | GENERATION_CHANGED LE
      0x04, 0x00, // config_len = 4 LE
      0x06, 0x00, 0x00, 0x00, // payload_len = 6 LE
    ]);

    const parsed = parseSlhvPacket(raw);
    expect(parsed.frameSeq).toBe(42n);
    expect(parsed.ptsUs).toBe(123456n);
    expect(parsed.displayId).toBe(9);
    expect(parsed.width).toBe(2560);
    expect(parsed.height).toBe(1440);
    expect(parsed.generation).toBe(3);
    expect(parsed.flags).toBe(SLHV_FLAG_KEYFRAME | SLHV_FLAG_GENERATION_CHANGED);
    expect(parsed.isKeyframe).toBe(true);
    expect(parsed.isGenerationChanged).toBe(true);
    expect(Array.from(parsed.codecConfig)).toEqual([0x01, 0x64, 0x00, 0x3c]);
    expect(Array.from(parsed.data)).toEqual([0x00, 0x00, 0x00, 0x02, 0x65, 0x88]);

    // Delta P-frame with empty codecConfig
    const pFrameRaw = buildSlhvBytes({
      frameSeq: 43n,
      ptsUs: 130000n,
      displayId: 9,
      width: 2560,
      height: 1440,
      generation: 3,
      flags: 0,
      codecConfig: new Uint8Array(0),
      data: new Uint8Array([0x00, 0x00, 0x00, 0x02, 0x41, 0x9a]),
    });
    const pFrame = parseSlhvPacket(pFrameRaw);
    expect(pFrame.isKeyframe).toBe(false);
    expect(pFrame.isGenerationChanged).toBe(false);
    expect(pFrame.codecConfig.byteLength).toBe(0);
    expect(pFrame.data.byteLength).toBe(6);
  });

  it("rejects truncated, oversized, zero-dimension, zero-payload, bad-magic, and trailing SLHV packets", () => {
    const valid = buildSlhvBytes({
      frameSeq: 1n,
      ptsUs: 1000n,
      displayId: 1,
      width: 1920,
      height: 1080,
      generation: 2,
      flags: SLHV_FLAG_KEYFRAME,
      codecConfig: new Uint8Array([0x01, 0x64, 0x00, 0x34]),
      data: new Uint8Array([0x00, 0x00, 0x00, 0x02, 0x65, 0x88]),
    });

    // Truncated header & body
    expect(() => parseSlhvPacket(valid.slice(0, SLHV_HEADER_BYTES - 1))).toThrow();
    expect(() => parseSlhvPacket(valid.slice(0, valid.byteLength - 1))).toThrow();

    // Trailing extra byte
    const withTrailing = new Uint8Array(valid.byteLength + 1);
    withTrailing.set(valid, 0);
    withTrailing[withTrailing.byteLength - 1] = 0xaa;
    expect(() => parseSlhvPacket(withTrailing)).toThrow();

    // Bad magic
    const badMagic = new Uint8Array(valid);
    badMagic[2] = 0x56; // SLVV
    expect(() => parseSlhvPacket(badMagic)).toThrow();

    // Zero dimensions
    const zeroW = buildSlhvBytes({
      frameSeq: 1n,
      ptsUs: 1000n,
      displayId: 1,
      width: 0,
      height: 1080,
      generation: 2,
      flags: 0,
      codecConfig: new Uint8Array(0),
      data: new Uint8Array([1, 2, 3, 4]),
    });
    expect(() => parseSlhvPacket(zeroW)).toThrow();

    // Zero payload
    const zeroPayload = buildSlhvBytes({
      frameSeq: 1n,
      ptsUs: 1000n,
      displayId: 1,
      width: 1920,
      height: 1080,
      generation: 2,
      flags: 0,
      codecConfig: new Uint8Array(0),
      data: new Uint8Array(0),
    });
    expect(() => parseSlhvPacket(zeroPayload)).toThrow();

    // Oversized config (> 4096)
    const oversizedConfig = buildSlhvBytes({
      frameSeq: 1n,
      ptsUs: 1000n,
      displayId: 1,
      width: 1920,
      height: 1080,
      generation: 2,
      flags: 0,
      codecConfig: new Uint8Array(4),
      data: new Uint8Array(4),
      overrideConfigLen: MAX_CODEC_CONFIG_BYTES + 1,
    });
    expect(() => parseSlhvPacket(oversizedConfig)).toThrow();

    // Oversized payload (> 4 MiB)
    const oversizedPayload = buildSlhvBytes({
      frameSeq: 1n,
      ptsUs: 1000n,
      displayId: 1,
      width: 1920,
      height: 1080,
      generation: 2,
      flags: 0,
      codecConfig: new Uint8Array(0),
      data: new Uint8Array(4),
      overridePayloadLen: MAX_HW_VIDEO_PAYLOAD_BYTES + 1,
    });
    expect(() => parseSlhvPacket(oversizedPayload)).toThrow();
  });

  it("derives RFC 6381 uppercase avc1.PPCCLL codec strings from ISO avcC and rejects malformed records", () => {
    expect(codecStringFromAvcC(new Uint8Array([0x01, 0x64, 0x00, 0x3c]))).toBe("avc1.64003C");
    expect(codecStringFromAvcC(new Uint8Array([0x01, 0x4d, 0x00, 0x34, 0xff]))).toBe("avc1.4D0034");
    expect(codecStringFromAvcC(new Uint8Array([0x01, 0x42, 0xe0, 0x2a]))).toBe("avc1.42E02A");
    expect(codecStringFromAvcC(new Uint8Array([0x01, 0x64, 0x00, 0x0f]))).toBe("avc1.64000F");

    expect(() => codecStringFromAvcC(new Uint8Array(0))).toThrow();
    expect(() => codecStringFromAvcC(new Uint8Array([0x01, 0x64, 0x00]))).toThrow();
    expect(() => codecStringFromAvcC(new Uint8Array([0x02, 0x64, 0x00, 0x3c]))).toThrow();
  });
});
