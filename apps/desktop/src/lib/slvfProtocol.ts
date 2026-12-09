/**
 * Frozen binary bridge wire protocol between Rust (`sl-protocol::bridge` / `sl-codec`)
 * and the Tauri WebView (`ws_bridge.rs`).
 *
 * All multi-byte integers and IEEE-754 floats are little-endian (LE).
 */

export const SLVF_MAGIC_0 = 0x53; // 'S'
export const SLVF_MAGIC_1 = 0x4c; // 'L'
export const SLVF_MAGIC_2 = 0x56; // 'V'
export const SLVF_MAGIC_3 = 0x46; // 'F'
export const SLVF_HEADER_BYTES = 24;
export const SLVF_FLAG_FULL_SNAPSHOT = 0x0001;
export const SLVF_FLAG_GENERATION_CHANGED = 0x0002;

export const SLHV_MAGIC_0 = 0x53; // 'S'
export const SLHV_MAGIC_1 = 0x4c; // 'L'
export const SLHV_MAGIC_2 = 0x48; // 'H'
export const SLHV_MAGIC_3 = 0x56; // 'V'
export const SLHV_HEADER_BYTES = 40;
export const SLHV_FLAG_KEYFRAME = 0x0001;
export const SLHV_FLAG_GENERATION_CHANGED = 0x0002;
export const MAX_CODEC_CONFIG_BYTES = 4096;
export const MAX_HW_VIDEO_PAYLOAD_BYTES = 4 * 1024 * 1024;

export const WS_OPCODE_ACK = 0x01;
export const WS_OPCODE_POINTER_MOVE = 0x02;
export const WS_OPCODE_MOUSE_BUTTON = 0x03;
export const WS_OPCODE_MOUSE_SCROLL = 0x04;
export const WS_OPCODE_KEY_EVENT = 0x05;
export const WS_OPCODE_TEXT_INPUT = 0x06;
export const WS_OPCODE_RELEASE_ALL_KEYS = 0x07;
export const WS_OPCODE_PRESENT_STATS = 0x08;
export const WS_OPCODE_HW_ACK = 0x09;

export const MAX_TEXT_INPUT_BYTES = 4096;

export enum MouseButtonCode {
  Left = 0,
  Right = 1,
  Middle = 2,
  Back = 3,
  Forward = 4,
}

export interface SlvfTile {
  x: number;
  y: number;
  w: number;
  h: number;
  rgba: Uint8Array;
}

export interface SlvfPacket {
  frameSeq: bigint;
  width: number;
  height: number;
  generation: number;
  tileCount: number;
  flags: number;
  isFullSnapshot: boolean;
  isGenerationChanged: boolean;
  tiles: SlvfTile[];
}

export interface SlhvPacket {
  frameSeq: bigint;
  ptsUs: bigint;
  displayId: number;
  width: number;
  height: number;
  generation: number;
  flags: number;
  isKeyframe: boolean;
  isGenerationChanged: boolean;
  codecConfig: Uint8Array;
  data: Uint8Array;
}

const utf8Encoder = new TextEncoder();

function ensureFiniteFloat(val: number, name: string): number {
  if (!Number.isFinite(val)) {
    throw new RangeError(`Non-finite float value for ${name}: ${val}`);
  }
  return val;
}

/**
 * Parse a binary `SLVF` dirty-tile frame received from the localhost WebSocket bridge.
 *
 * Layout (all LE):
 * - Header (24 bytes):
 *   [0..4]   "SLVF"
 *   [4..12]  frame_seq: u64
 *   [12..14] width: u16
 *   [14..16] height: u16
 *   [16..20] generation: u32
 *   [20..22] tile_count: u16
 *   [22..24] flags: u16 (0x0001 FULL_SNAPSHOT, 0x0002 GENERATION_CHANGED)
 * - Per tile (repeated `tile_count` times):
 *   [0..2] x: u16, [2..4] y: u16, [4..6] w: u16, [6..8] h: u16, [8..8+w*h*4] raw RGBA bytes
 */
export function parseSlvfPacket(input: ArrayBuffer | Uint8Array): SlvfPacket {
  const bytes = input instanceof Uint8Array ? input : new Uint8Array(input);
  if (bytes.byteLength < SLVF_HEADER_BYTES) {
    throw new Error(
      `Truncated SLVF header: expected at least ${SLVF_HEADER_BYTES} bytes, got ${bytes.byteLength}`
    );
  }
  if (
    bytes[0] !== SLVF_MAGIC_0 ||
    bytes[1] !== SLVF_MAGIC_1 ||
    bytes[2] !== SLVF_MAGIC_2 ||
    bytes[3] !== SLVF_MAGIC_3
  ) {
    throw new Error("Invalid SLVF magic header");
  }

  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const frameSeq = view.getBigUint64(4, true);
  const width = view.getUint16(12, true);
  const height = view.getUint16(14, true);
  const generation = view.getUint32(16, true);
  const tileCount = view.getUint16(20, true);
  const flags = view.getUint16(22, true);

  if (width === 0 || height === 0) {
    throw new Error(`Invalid SLVF frame dimensions: ${width}x${height}`);
  }

  let offset = SLVF_HEADER_BYTES;
  const tiles: SlvfTile[] = new Array(tileCount);

  for (let i = 0; i < tileCount; i++) {
    if (offset + 8 > bytes.byteLength) {
      throw new Error(`Truncated SLVF tile header at index ${i}`);
    }
    const x = view.getUint16(offset, true);
    const y = view.getUint16(offset + 2, true);
    const w = view.getUint16(offset + 4, true);
    const h = view.getUint16(offset + 6, true);
    offset += 8;

    if (w === 0 || h === 0) {
      throw new Error(`Invalid zero-sized SLVF tile at index ${i}: ${w}x${h}`);
    }
    if (x + w > width || y + h > height) {
      throw new Error(
        `SLVF tile ${i} out of bounds: (${x},${y}) ${w}x${h} exceeds frame ${width}x${height}`
      );
    }

    const pixelBytes = w * h * 4;
    const end = offset + pixelBytes;
    if (end > bytes.byteLength) {
      throw new Error(
        `Truncated SLVF tile RGBA payload at index ${i}: expected ${pixelBytes} bytes`
      );
    }

    tiles[i] = {
      x,
      y,
      w,
      h,
      rgba: bytes.subarray(offset, end),
    };
    offset = end;
  }

  if (offset !== bytes.byteLength) {
    throw new Error(
      `Unexpected trailing bytes in SLVF packet: ${bytes.byteLength - offset} extra bytes`
    );
  }

  return {
    frameSeq,
    width,
    height,
    generation,
    tileCount,
    flags,
    isFullSnapshot: (flags & SLVF_FLAG_FULL_SNAPSHOT) !== 0,
    isGenerationChanged: (flags & SLVF_FLAG_GENERATION_CHANGED) !== 0,
    tiles,
  };
}

/** 0x01 WS_ACK (9 bytes LE): [0x01, frame_seq: u64] */
export function encodeWsAck(frameSeq: bigint | number): Uint8Array {
  const buf = new ArrayBuffer(9);
  const view = new DataView(buf);
  view.setUint8(0, WS_OPCODE_ACK);
  view.setBigUint64(1, typeof frameSeq === "bigint" ? frameSeq : BigInt(frameSeq), true);
  return new Uint8Array(buf);
}

/** 0x02 PointerMove (17 bytes LE): [0x02, display_id: u32, nx: f32, ny: f32, input_seq: u32] */
export function encodePointerMove(
  displayId: number,
  nx: number,
  ny: number,
  inputSeq: number
): Uint8Array {
  ensureFiniteFloat(nx, "nx");
  ensureFiniteFloat(ny, "ny");
  const buf = new ArrayBuffer(17);
  const view = new DataView(buf);
  view.setUint8(0, WS_OPCODE_POINTER_MOVE);
  view.setUint32(1, displayId >>> 0, true);
  view.setFloat32(5, nx, true);
  view.setFloat32(9, ny, true);
  view.setUint32(13, inputSeq >>> 0, true);
  return new Uint8Array(buf);
}

/**
 * 0x03 MouseButton (19 bytes LE):
 * [0x03, display_id: u32, nx: f32, ny: f32, input_seq: u32, button: u8, pressed: u8]
 */
export function encodeMouseButton(
  displayId: number,
  nx: number,
  ny: number,
  inputSeq: number,
  button: MouseButtonCode,
  pressed: boolean
): Uint8Array {
  ensureFiniteFloat(nx, "nx");
  ensureFiniteFloat(ny, "ny");
  if (button < MouseButtonCode.Left || button > MouseButtonCode.Forward) {
    throw new RangeError(`Invalid mouse button code: ${button}`);
  }
  const buf = new ArrayBuffer(19);
  const view = new DataView(buf);
  view.setUint8(0, WS_OPCODE_MOUSE_BUTTON);
  view.setUint32(1, displayId >>> 0, true);
  view.setFloat32(5, nx, true);
  view.setFloat32(9, ny, true);
  view.setUint32(13, inputSeq >>> 0, true);
  view.setUint8(17, button);
  view.setUint8(18, pressed ? 1 : 0);
  return new Uint8Array(buf);
}

/**
 * 0x04 MouseScroll (25 bytes LE):
 * [0x04, display_id: u32, nx: f32, ny: f32, input_seq: u32, dx: f32, dy: f32]
 */
export function encodeMouseScroll(
  displayId: number,
  nx: number,
  ny: number,
  inputSeq: number,
  dx: number,
  dy: number
): Uint8Array {
  ensureFiniteFloat(nx, "nx");
  ensureFiniteFloat(ny, "ny");
  ensureFiniteFloat(dx, "dx");
  ensureFiniteFloat(dy, "dy");
  const buf = new ArrayBuffer(25);
  const view = new DataView(buf);
  view.setUint8(0, WS_OPCODE_MOUSE_SCROLL);
  view.setUint32(1, displayId >>> 0, true);
  view.setFloat32(5, nx, true);
  view.setFloat32(9, ny, true);
  view.setUint32(13, inputSeq >>> 0, true);
  view.setFloat32(17, dx, true);
  view.setFloat32(21, dy, true);
  return new Uint8Array(buf);
}

/** 0x05 KeyEvent (4 bytes LE): [0x05, code: u16, pressed: u8] */
export function encodeKeyEvent(code: number, pressed: boolean): Uint8Array {
  if (!Number.isInteger(code) || code < 0 || code > 0xffff) {
    throw new RangeError(`Invalid PhysicalKeyCode: ${code}`);
  }
  const buf = new ArrayBuffer(4);
  const view = new DataView(buf);
  view.setUint8(0, WS_OPCODE_KEY_EVENT);
  view.setUint16(1, code, true);
  view.setUint8(3, pressed ? 1 : 0);
  return new Uint8Array(buf);
}

/** 0x06 TextInput (5 + N bytes LE, N <= 4096): [0x06, byte_len: u32, utf8_bytes...] */
export function encodeTextInput(text: string): Uint8Array {
  const encoded = utf8Encoder.encode(text);
  if (encoded.byteLength > MAX_TEXT_INPUT_BYTES) {
    throw new RangeError(
      `TextInput UTF-8 length ${encoded.byteLength} exceeds max ${MAX_TEXT_INPUT_BYTES} bytes`
    );
  }
  const out = new Uint8Array(5 + encoded.byteLength);
  const view = new DataView(out.buffer);
  view.setUint8(0, WS_OPCODE_TEXT_INPUT);
  view.setUint32(1, encoded.byteLength, true);
  out.set(encoded, 5);
  return out;
}

/** 0x07 ReleaseAllKeys (1 byte): [0x07] */
export function encodeReleaseAllKeys(): Uint8Array {
  return new Uint8Array([WS_OPCODE_RELEASE_ALL_KEYS]);
}

/**
 * Parse a binary `SLHV` hardware H.264 access-unit packet from the localhost WebSocket bridge.
 *
 * Layout (40-byte LE header):
 * - [0..4]   "SLHV" (0x53 0x4C 0x48 0x56)
 * - [4..12]  frame_seq: u64
 * - [12..20] pts_us: u64
 * - [20..24] display_id: u32
 * - [24..26] width: u16
 * - [26..28] height: u16
 * - [28..32] generation: u32
 * - [32..34] flags: u16 (0x0001 KEYFRAME, 0x0002 GENERATION_CHANGED)
 * - [34..36] config_len: u16 (max 4096)
 * - [36..40] payload_len: u32 (> 0, max 4 MiB)
 * - [40..40+config_len] codecConfig: ISO avcC record
 * - [40+config_len..40+config_len+payload_len] data: 4-byte BE AVCC access unit
 */
export function parseSlhvPacket(input: ArrayBuffer | Uint8Array): SlhvPacket {
  const bytes = input instanceof Uint8Array ? input : new Uint8Array(input);
  if (bytes.byteLength < SLHV_HEADER_BYTES) {
    throw new Error(
      `Truncated SLHV header: expected at least ${SLHV_HEADER_BYTES} bytes, got ${bytes.byteLength}`
    );
  }
  if (
    bytes[0] !== SLHV_MAGIC_0 ||
    bytes[1] !== SLHV_MAGIC_1 ||
    bytes[2] !== SLHV_MAGIC_2 ||
    bytes[3] !== SLHV_MAGIC_3
  ) {
    throw new Error("Invalid SLHV magic header");
  }

  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const frameSeq = view.getBigUint64(4, true);
  const ptsUs = view.getBigUint64(12, true);
  const displayId = view.getUint32(20, true);
  const width = view.getUint16(24, true);
  const height = view.getUint16(26, true);
  const generation = view.getUint32(28, true);
  const flags = view.getUint16(32, true);
  const configLen = view.getUint16(34, true);
  const payloadLen = view.getUint32(36, true);

  if (width === 0 || height === 0) {
    throw new Error(`Invalid SLHV frame dimensions: ${width}x${height}`);
  }
  if (configLen > MAX_CODEC_CONFIG_BYTES) {
    throw new Error(
      `SLHV codec_config length ${configLen} exceeds max ${MAX_CODEC_CONFIG_BYTES} bytes`
    );
  }
  if (payloadLen === 0) {
    throw new Error("Empty SLHV payload");
  }
  if (payloadLen > MAX_HW_VIDEO_PAYLOAD_BYTES) {
    throw new Error(
      `SLHV payload length ${payloadLen} exceeds max ${MAX_HW_VIDEO_PAYLOAD_BYTES} bytes`
    );
  }

  const expectedLen = SLHV_HEADER_BYTES + configLen + payloadLen;
  if (bytes.byteLength < expectedLen) {
    throw new Error(
      `Truncated SLHV packet: expected ${expectedLen} bytes, got ${bytes.byteLength}`
    );
  }
  if (bytes.byteLength > expectedLen) {
    throw new Error(
      `Unexpected trailing bytes in SLHV packet: ${bytes.byteLength - expectedLen} extra bytes`
    );
  }

  const configStart = SLHV_HEADER_BYTES;
  const payloadStart = configStart + configLen;

  return {
    frameSeq,
    ptsUs,
    displayId,
    width,
    height,
    generation,
    flags,
    isKeyframe: (flags & SLHV_FLAG_KEYFRAME) !== 0,
    isGenerationChanged: (flags & SLHV_FLAG_GENERATION_CHANGED) !== 0,
    codecConfig: bytes.subarray(configStart, payloadStart),
    data: bytes.subarray(payloadStart, expectedLen),
  };
}

/**
 * Derive an RFC 6381 uppercase hex H.264 codec string (`avc1.PPCCLL`) from an
 * ISO/IEC 14496-15 `avcC` configuration record.
 */
export function codecStringFromAvcC(avcc: Uint8Array): string {
  if (avcc.byteLength < 4 || avcc[0] !== 1) {
    throw new Error(
      `Invalid ISO avcC record: length=${avcc.byteLength}, version=${avcc.byteLength > 0 ? avcc[0] : "none"}`
    );
  }
  const hex = (byte: number) => byte.toString(16).toUpperCase().padStart(2, "0");
  return `avc1.${hex(avcc[1])}${hex(avcc[2])}${hex(avcc[3])}`;
}

/**
 * 0x08 PresentStats (17 bytes LE):
 * [0x08, submitted_draw_fps: f32, dropped_frames: u32, decode_ms: f32, present_ms: f32]
 */
export function encodePresentStats(
  submittedDrawFps: number,
  droppedFrames: number,
  decodeMs: number,
  presentMs: number
): Uint8Array {
  ensureFiniteFloat(submittedDrawFps, "submittedDrawFps");
  ensureFiniteFloat(decodeMs, "decodeMs");
  ensureFiniteFloat(presentMs, "presentMs");
  if (!Number.isFinite(droppedFrames) || droppedFrames < 0 || droppedFrames > 0xffffffff) {
    throw new RangeError(`Invalid droppedFrames value: ${droppedFrames}`);
  }
  const buf = new ArrayBuffer(17);
  const view = new DataView(buf);
  view.setUint8(0, WS_OPCODE_PRESENT_STATS);
  view.setFloat32(1, submittedDrawFps, true);
  view.setUint32(5, Math.trunc(droppedFrames) >>> 0, true);
  view.setFloat32(9, decodeMs, true);
  view.setFloat32(13, presentMs, true);
  return new Uint8Array(buf);
}

/** 0x09 HwAck (13 bytes LE): [0x09, generation: u32, frame_seq: u64] */
export function encodeWsHwAck(generation: number, frameSeq: bigint | number): Uint8Array {
  if (!Number.isInteger(generation) || generation < 0 || generation > 0xffffffff) {
    throw new RangeError(`Invalid HW ACK generation: ${generation}`);
  }
  const seq = typeof frameSeq === "bigint" ? frameSeq : BigInt(frameSeq);
  if (seq < 0n || seq > 0xffffffffffffffffn) {
    throw new RangeError(`Invalid HW ACK frameSeq: ${frameSeq}`);
  }
  const buf = new ArrayBuffer(13);
  const view = new DataView(buf);
  view.setUint8(0, WS_OPCODE_HW_ACK);
  view.setUint32(1, generation >>> 0, true);
  view.setBigUint64(5, seq, true);
  return new Uint8Array(buf);
}
