import { mapClientPointToRemote, type ScaleMode } from "./coords";
import {
  MAX_TEXT_INPUT_BYTES,
  MouseButtonCode,
  encodeKeyEvent,
  encodeMouseButton,
  encodeMouseScroll,
  encodePointerMove,
  encodeReleaseAllKeys,
  encodeTextInput,
} from "./slvfProtocol";

/**
 * Exact DOM `KeyboardEvent.code` -> USB HID Usage Page 0x07 (`sl_protocol::PhysicalKeyCode`)
 * lookup table matching `crates/sl-input/src/keys.rs` 100% verbatim.
 */
const DOM_CODE_TO_HID: Readonly<Record<string, number>> = {
  // Letters A..Z (0x04..0x1D)
  KeyA: 0x04,
  KeyB: 0x05,
  KeyC: 0x06,
  KeyD: 0x07,
  KeyE: 0x08,
  KeyF: 0x09,
  KeyG: 0x0a,
  KeyH: 0x0b,
  KeyI: 0x0c,
  KeyJ: 0x0d,
  KeyK: 0x0e,
  KeyL: 0x0f,
  KeyM: 0x10,
  KeyN: 0x11,
  KeyO: 0x12,
  KeyP: 0x13,
  KeyQ: 0x14,
  KeyR: 0x15,
  KeyS: 0x16,
  KeyT: 0x17,
  KeyU: 0x18,
  KeyV: 0x19,
  KeyW: 0x1a,
  KeyX: 0x1b,
  KeyY: 0x1c,
  KeyZ: 0x1d,

  // Digits 1..0 (0x1E..0x27)
  Digit1: 0x1e,
  Digit2: 0x1f,
  Digit3: 0x20,
  Digit4: 0x21,
  Digit5: 0x22,
  Digit6: 0x23,
  Digit7: 0x24,
  Digit8: 0x25,
  Digit9: 0x26,
  Digit0: 0x27,

  // Control & punctuation
  Enter: 0x28,
  NumpadEnter: 0x28,
  Escape: 0x29,
  Backspace: 0x2a,
  Tab: 0x2b,
  Space: 0x2c,
  Minus: 0x2d,
  Equal: 0x2e,
  BracketLeft: 0x2f,
  BracketRight: 0x30,
  Backslash: 0x31,
  Semicolon: 0x33,
  Quote: 0x34,
  Backquote: 0x35,
  Comma: 0x36,
  Period: 0x37,
  Slash: 0x38,
  CapsLock: 0x39,

  // Function keys F1..F12 (0x3A..0x45)
  F1: 0x3a,
  F2: 0x3b,
  F3: 0x3c,
  F4: 0x3d,
  F5: 0x3e,
  F6: 0x3f,
  F7: 0x40,
  F8: 0x41,
  F9: 0x42,
  F10: 0x43,
  F11: 0x44,
  F12: 0x45,

  // Navigation cluster (0x49..0x52)
  Insert: 0x49,
  Home: 0x4a,
  PageUp: 0x4b,
  Delete: 0x4c,
  End: 0x4d,
  PageDown: 0x4e,
  ArrowRight: 0x4f,
  ArrowLeft: 0x50,
  ArrowDown: 0x51,
  ArrowUp: 0x52,

  // Modifiers (0xE0..0xE7)
  ControlLeft: 0xe0,
  ShiftLeft: 0xe1,
  AltLeft: 0xe2,
  MetaLeft: 0xe3,
  ControlRight: 0xe4,
  ShiftRight: 0xe5,
  AltRight: 0xe6,
  MetaRight: 0xe7,
};

const INTERCEPTED_STANDALONE_CODES = new Set<string>([
  "Tab",
  "Escape",
  "Backspace",
  "Delete",
  "Home",
  "End",
  "PageUp",
  "PageDown",
  "ArrowUp",
  "ArrowDown",
  "ArrowLeft",
  "ArrowRight",
  "F1",
  "F2",
  "F3",
  "F4",
  "F5",
  "F6",
  "F7",
  "F8",
  "F9",
  "F10",
  "F11",
  "F12",
]);

const MODIFIER_HID_CODES = new Set<number>([
  0xe0, // ControlLeft
  0xe1, // ShiftLeft
  0xe2, // AltLeft
  0xe3, // MetaLeft
  0xe4, // ControlRight
  0xe5, // ShiftRight
  0xe6, // AltRight
  0xe7, // MetaRight
]);

const utf8Encoder = new TextEncoder();

/**
 * Translate a DOM `KeyboardEvent.code` to USB HID Usage Page 0x07 `PhysicalKeyCode`.
 * Optionally swaps Command (`MetaLeft`/`MetaRight`) and Control (`ControlLeft`/`ControlRight`).
 */
export function domCodeToHid(code: string, swapCmdCtrl = false): number | null {
  let mapped = DOM_CODE_TO_HID[code];
  if (mapped === undefined) {
    return null;
  }
  if (swapCmdCtrl) {
    if (mapped === 0xe3) mapped = 0xe0;
    else if (mapped === 0xe0) mapped = 0xe3;
    else if (mapped === 0xe7) mapped = 0xe4;
    else if (mapped === 0xe4) mapped = 0xe7;
  }
  return mapped;
}

/** Map DOM MouseEvent/PointerEvent `button` index to `MouseButtonCode`. */
export function domButtonToCode(button: number): MouseButtonCode | null {
  switch (button) {
    case 0:
      return MouseButtonCode.Left;
    case 1:
      return MouseButtonCode.Middle;
    case 2:
      return MouseButtonCode.Right;
    case 3:
      return MouseButtonCode.Back;
    case 4:
      return MouseButtonCode.Forward;
    default:
      return null;
  }
}

/** Split arbitrary Unicode text into chunks whose UTF-8 byte lengths are <= MAX_TEXT_INPUT_BYTES. */
function splitUtf8Chunks(text: string): string[] {
  if (utf8Encoder.encode(text).byteLength <= MAX_TEXT_INPUT_BYTES) {
    return [text];
  }
  const chunks: string[] = [];
  let current = "";
  let currentBytes = 0;
  for (const ch of text) {
    const chBytes = utf8Encoder.encode(ch).byteLength;
    if (currentBytes + chBytes > MAX_TEXT_INPUT_BYTES && current.length > 0) {
      chunks.push(current);
      current = ch;
      currentBytes = chBytes;
    } else {
      current += ch;
      currentBytes += chBytes;
    }
  }
  if (current.length > 0) {
    chunks.push(current);
  }
  return chunks;
}

export interface RemoteInputConfig {
  displayId: number;
  frameWidth: number;
  frameHeight: number;
  scaleMode: ScaleMode;
  swapCmdCtrl: boolean;
  enabled: boolean;
  sendPacket: (bytes: Uint8Array) => void;
  onPointerActivity?: (clientX: number, clientY: number) => void;
}

const POINTER_MOVE_MIN_INTERVAL_MS = 8; // Cap pointer datagram burst to ~120 Hz

/**
 * Hybrid Remote Input Controller:
 * - Combines a hidden `<textarea>` for CJK IME (`compositionstart`/`compositionend` -> `0x06 TextInput`)
 *   with physical `KeyboardEvent.code` -> USB HID scancode passthrough (`0x05 KeyEvent`).
 * - Intercepts browser/WebView shortcuts (`Ctrl/Cmd+W/R/T/S/C/V/A/Z`, `Tab`, `F1-F12`).
 * - Shares one monotonic `inputSeq` across `PointerMove`, `MouseButton`, and `MouseScroll`.
 * - Automatically sends `0x07 ReleaseAllKeys` on window `blur` or tab `visibilitychange`.
 */
export class RemoteInputController {
  private config: RemoteInputConfig;
  private targetWindow: Window | null = null;
  private canvas: HTMLElement | null = null;
  private imeTextarea: HTMLTextAreaElement | null = null;

  private composing = false;
  private inputSeq = 0;
  private lastMoveSentMs = 0;
  private pressedKeys = new Set<number>();
  private pressedButtons = new Set<MouseButtonCode>();

  constructor(config: RemoteInputConfig) {
    this.config = { ...config };
  }

  updateConfig(partial: Partial<RemoteInputConfig>): void {
    const disabling = this.config.enabled && partial.enabled === false;
    const swapChanged =
      partial.swapCmdCtrl !== undefined && partial.swapCmdCtrl !== this.config.swapCmdCtrl;

    if ((disabling || swapChanged) && (this.pressedKeys.size > 0 || this.pressedButtons.size > 0)) {
      this.releaseAllKeys();
    }
    this.config = { ...this.config, ...partial };
  }

  attach(targetWindow: Window, canvas: HTMLElement, imeTextarea: HTMLTextAreaElement): void {
    this.detach();
    this.targetWindow = targetWindow;
    this.canvas = canvas;
    this.imeTextarea = imeTextarea;

    imeTextarea.addEventListener("keydown", this.handleKeyDown);
    imeTextarea.addEventListener("keyup", this.handleKeyUp);
    imeTextarea.addEventListener("compositionstart", this.handleCompositionStart);
    imeTextarea.addEventListener("compositionend", this.handleCompositionEnd);
    imeTextarea.addEventListener("input", this.handleTextareaInput);

    canvas.addEventListener("pointermove", this.handlePointerMove);
    canvas.addEventListener("pointerdown", this.handlePointerDown);
    canvas.addEventListener("pointerup", this.handlePointerUp);
    canvas.addEventListener("wheel", this.handleWheel, { passive: false });
    canvas.addEventListener("contextmenu", this.handleContextMenu);

    targetWindow.addEventListener("blur", this.handleWindowBlur);
    targetWindow.document.addEventListener("visibilitychange", this.handleVisibilityChange);
  }

  detach(): void {
    if (this.imeTextarea) {
      this.imeTextarea.removeEventListener("keydown", this.handleKeyDown);
      this.imeTextarea.removeEventListener("keyup", this.handleKeyUp);
      this.imeTextarea.removeEventListener("compositionstart", this.handleCompositionStart);
      this.imeTextarea.removeEventListener("compositionend", this.handleCompositionEnd);
      this.imeTextarea.removeEventListener("input", this.handleTextareaInput);
    }
    if (this.canvas) {
      this.canvas.removeEventListener("pointermove", this.handlePointerMove);
      this.canvas.removeEventListener("pointerdown", this.handlePointerDown);
      this.canvas.removeEventListener("pointerup", this.handlePointerUp);
      this.canvas.removeEventListener("wheel", this.handleWheel);
      this.canvas.removeEventListener("contextmenu", this.handleContextMenu);
    }
    if (this.targetWindow) {
      this.targetWindow.removeEventListener("blur", this.handleWindowBlur);
      this.targetWindow.document.removeEventListener("visibilitychange", this.handleVisibilityChange);
    }
    this.targetWindow = null;
    this.canvas = null;
    this.imeTextarea = null;
    this.composing = false;
    this.pressedKeys.clear();
    this.pressedButtons.clear();
  }

  focusIme(): void {
    this.imeTextarea?.focus({ preventScroll: true });
  }

  releaseAllKeys(): void {
    this.composing = false;
    this.pressedKeys.clear();
    this.pressedButtons.clear();
    if (this.imeTextarea) {
      this.imeTextarea.value = "";
    }
    if (this.config.enabled) {
      this.config.sendPacket(encodeReleaseAllKeys());
    }
  }

  private nextInputSeq(): number {
    this.inputSeq = (this.inputSeq + 1) >>> 0;
    if (this.inputSeq === 0) {
      this.inputSeq = 1;
    }
    return this.inputSeq;
  }

  private shouldInterceptShortcut(e: KeyboardEvent): boolean {
    if (e.ctrlKey || e.metaKey || e.altKey) {
      return true;
    }
    return INTERCEPTED_STANDALONE_CODES.has(e.code);
  }

  private readonly handleCompositionStart = (): void => {
    this.composing = true;
  };

  private readonly handleCompositionEnd = (e: CompositionEvent): void => {
    this.composing = false;
    const committed = e.data || this.imeTextarea?.value || "";
    if (this.imeTextarea) {
      this.imeTextarea.value = "";
    }
    if (!this.config.enabled || committed.length === 0) {
      return;
    }
    for (const chunk of splitUtf8Chunks(committed)) {
      this.config.sendPacket(encodeTextInput(chunk));
    }
  };

  private readonly handleTextareaInput = (): void => {
    if (!this.composing && this.imeTextarea && this.imeTextarea.value.length > 0) {
      this.imeTextarea.value = "";
    }
  };

  private readonly handleKeyDown = (e: KeyboardEvent): void => {
    if (!this.config.enabled) return;

    // Suppress physical keydowns while CJK IME is composing
    if (this.composing || e.isComposing || e.key === "Process" || e.keyCode === 229) {
      return;
    }

    if (this.shouldInterceptShortcut(e)) {
      e.preventDefault();
    }

    const hid = domCodeToHid(e.code, this.config.swapCmdCtrl);
    if (hid === null) return;

    this.pressedKeys.add(hid);
    this.config.sendPacket(encodeKeyEvent(hid, true));
  };

  private readonly handleKeyUp = (e: KeyboardEvent): void => {
    if (!this.config.enabled) return;

    const hid = domCodeToHid(e.code, this.config.swapCmdCtrl);
    const wasTracked = hid !== null && this.pressedKeys.has(hid);
    const inComposition =
      this.composing || e.isComposing || e.key === "Process" || e.keyCode === 229;

    // During IME composition, suppress unpressed keys but still release any modifier/key
    // already tracked in pressedKeys (e.g., Shift/Ctrl held across compositionstart).
    if (inComposition && !wasTracked) {
      return;
    }

    if (!inComposition && this.shouldInterceptShortcut(e)) {
      e.preventDefault();
    }

    if (hid !== null) {
      this.pressedKeys.delete(hid);
      this.config.sendPacket(encodeKeyEvent(hid, false));
    }

    // macOS WebKit suppresses keyup for non-modifier keys pressed while Meta (Cmd) is held;
    // releasing Meta releases any lingering non-modifier keys so they never stick remotely.
    if (e.code === "MetaLeft" || e.code === "MetaRight") {
      for (const tracked of Array.from(this.pressedKeys)) {
        if (!MODIFIER_HID_CODES.has(tracked)) {
          this.pressedKeys.delete(tracked);
          this.config.sendPacket(encodeKeyEvent(tracked, false));
        }
      }
    }
  };

  private readonly handlePointerMove = (e: PointerEvent): void => {
    this.config.onPointerActivity?.(e.clientX, e.clientY);
    if (!this.config.enabled || !this.canvas) return;

    const now = performance.now();
    if (now - this.lastMoveSentMs < POINTER_MOVE_MIN_INTERVAL_MS) {
      return;
    }

    const point = mapClientPointToRemote(
      e.clientX,
      e.clientY,
      this.canvas.getBoundingClientRect(),
      this.config.frameWidth,
      this.config.frameHeight,
      this.config.scaleMode,
      { clampLetterbox: true, devicePixelRatio: window.devicePixelRatio || 1 }
    );
    if (!point) return;

    this.lastMoveSentMs = now;
    this.config.sendPacket(
      encodePointerMove(this.config.displayId, point.nx, point.ny, this.nextInputSeq())
    );
  };

  private readonly handlePointerDown = (e: PointerEvent): void => {
    this.config.onPointerActivity?.(e.clientX, e.clientY);
    this.focusIme();
    if (!this.config.enabled || !this.canvas) return;

    const button = domButtonToCode(e.button);
    if (button === null) return;

    const point = mapClientPointToRemote(
      e.clientX,
      e.clientY,
      this.canvas.getBoundingClientRect(),
      this.config.frameWidth,
      this.config.frameHeight,
      this.config.scaleMode,
      { clampLetterbox: false, devicePixelRatio: window.devicePixelRatio || 1 }
    );
    if (!point) return;

    e.preventDefault();
    try {
      this.canvas.setPointerCapture(e.pointerId);
    } catch {
      // Ignore if synthetic PointerEvent without active pointerId
    }
    this.pressedButtons.add(button);
    this.config.sendPacket(
      encodeMouseButton(
        this.config.displayId,
        point.nx,
        point.ny,
        this.nextInputSeq(),
        button,
        true
      )
    );
  };

  private readonly handlePointerUp = (e: PointerEvent): void => {
    if (!this.config.enabled || !this.canvas) return;

    const button = domButtonToCode(e.button);
    if (button === null) return;

    const wasPressed = this.pressedButtons.delete(button);
    const point = mapClientPointToRemote(
      e.clientX,
      e.clientY,
      this.canvas.getBoundingClientRect(),
      this.config.frameWidth,
      this.config.frameHeight,
      this.config.scaleMode,
      { clampLetterbox: wasPressed, devicePixelRatio: window.devicePixelRatio || 1 }
    );
    if (!point) return;

    try {
      if (this.canvas.hasPointerCapture(e.pointerId)) {
        this.canvas.releasePointerCapture(e.pointerId);
      }
    } catch {
      // Ignore if capture was not set
    }

    this.config.sendPacket(
      encodeMouseButton(
        this.config.displayId,
        point.nx,
        point.ny,
        this.nextInputSeq(),
        button,
        false
      )
    );
  };

  private readonly handleWheel = (e: WheelEvent): void => {
    if (!this.config.enabled || !this.canvas) return;

    const point = mapClientPointToRemote(
      e.clientX,
      e.clientY,
      this.canvas.getBoundingClientRect(),
      this.config.frameWidth,
      this.config.frameHeight,
      this.config.scaleMode,
      { clampLetterbox: false, devicePixelRatio: window.devicePixelRatio || 1 }
    );
    if (!point) return;

    e.preventDefault();
    let dx = e.deltaX;
    let dy = e.deltaY;
    if (e.deltaMode === 0) {
      // Pixel mode -> convert to standard wheel notches (~100px per notch)
      dx = dx / 100;
      dy = dy / 100;
    } else if (e.deltaMode === 2) {
      // Page mode
      dx = dx * 3;
      dy = dy * 3;
    }

    // Invert Y so wheel-up (DOM deltaY < 0) maps to positive native WHEEL_DELTA
    const remoteDx = Number.isFinite(dx) ? dx : 0;
    const remoteDy = Number.isFinite(dy) ? -dy : 0;
    if (Math.abs(remoteDx) < 1e-4 && Math.abs(remoteDy) < 1e-4) return;

    this.config.sendPacket(
      encodeMouseScroll(
        this.config.displayId,
        point.nx,
        point.ny,
        this.nextInputSeq(),
        remoteDx,
        remoteDy
      )
    );
  };

  private readonly handleContextMenu = (e: MouseEvent): void => {
    e.preventDefault();
  };

  private readonly handleWindowBlur = (): void => {
    this.releaseAllKeys();
  };

  private readonly handleVisibilityChange = (): void => {
    if (this.targetWindow?.document.hidden) {
      this.releaseAllKeys();
    }
  };
}
