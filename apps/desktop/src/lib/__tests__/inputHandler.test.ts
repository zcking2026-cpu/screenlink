import { describe, expect, it, vi } from "vitest";
import { RemoteInputController, domCodeToHid } from "../inputHandler";
import {
  WS_OPCODE_KEY_EVENT,
  WS_OPCODE_RELEASE_ALL_KEYS,
  WS_OPCODE_TEXT_INPUT,
} from "../slvfProtocol";

describe("inputHandler — hybrid CJK IME, physical HID scancodes, shortcuts, and blur safety", () => {
  it("maps DOM KeyboardEvent.code to exact USB HID codes matching sl-input::keys", () => {
    expect(domCodeToHid("KeyA")).toBe(0x04);
    expect(domCodeToHid("KeyZ")).toBe(0x1d);
    expect(domCodeToHid("Digit1")).toBe(0x1e);
    expect(domCodeToHid("Digit0")).toBe(0x27);
    expect(domCodeToHid("Enter")).toBe(0x28);
    expect(domCodeToHid("Tab")).toBe(0x2b);
    expect(domCodeToHid("F1")).toBe(0x3a);
    expect(domCodeToHid("F12")).toBe(0x45);
    expect(domCodeToHid("ArrowUp")).toBe(0x52);
    expect(domCodeToHid("ControlLeft")).toBe(0xe0);
    expect(domCodeToHid("MetaLeft")).toBe(0xe3);

    // Cmd <-> Ctrl swap option
    expect(domCodeToHid("MetaLeft", true)).toBe(0xe0);
    expect(domCodeToHid("ControlLeft", true)).toBe(0xe3);
    expect(domCodeToHid("MetaRight", true)).toBe(0xe4);
    expect(domCodeToHid("ControlRight", true)).toBe(0xe7);
  });

  it("suppresses raw keydowns during CJK IME composition and emits 0x06 TextInput on compositionend", () => {
    const sent: Uint8Array[] = [];
    const canvas = document.createElement("canvas");
    const textarea = document.createElement("textarea");
    document.body.appendChild(canvas);
    document.body.appendChild(textarea);

    const controller = new RemoteInputController({
      displayId: 0,
      frameWidth: 1920,
      frameHeight: 1080,
      scaleMode: "fit",
      swapCmdCtrl: false,
      enabled: true,
      sendPacket: (pkt) => sent.push(pkt),
    });
    controller.attach(window, canvas, textarea);

    try {
      textarea.dispatchEvent(new CompositionEvent("compositionstart", { data: "" }));

      // Raw keydowns during active IME composition MUST be suppressed
      const composingKeyDown = new KeyboardEvent("keydown", {
        code: "KeyN",
        key: "Process",
        cancelable: true,
      });
      textarea.dispatchEvent(composingKeyDown);
      expect(sent).toHaveLength(0);

      // Commit CJK string "你好" -> emits exact 0x06 TextInput golden bytes
      textarea.value = "你好";
      textarea.dispatchEvent(new CompositionEvent("compositionend", { data: "你好" }));
      expect(sent).toHaveLength(1);
      expect(sent[0][0]).toBe(WS_OPCODE_TEXT_INPUT);
      expect(Array.from(sent[0])).toEqual([
        0x06,
        0x06, 0x00, 0x00, 0x00,
        0xe4, 0xbd, 0xa0, 0xe5, 0xa5, 0xbd,
      ]);
      expect(textarea.value).toBe("");
    } finally {
      controller.detach();
      canvas.remove();
      textarea.remove();
    }
  });

  it("intercepts browser shortcuts (Ctrl+W, Ctrl+R, Tab, F5) with preventDefault and emits 0x05 KeyEvent", () => {
    const sent: Uint8Array[] = [];
    const canvas = document.createElement("canvas");
    const textarea = document.createElement("textarea");
    document.body.appendChild(canvas);
    document.body.appendChild(textarea);

    const controller = new RemoteInputController({
      displayId: 0,
      frameWidth: 1920,
      frameHeight: 1080,
      scaleMode: "fit",
      swapCmdCtrl: false,
      enabled: true,
      sendPacket: (pkt) => sent.push(pkt),
    });
    controller.attach(window, canvas, textarea);

    try {
      for (const init of [
        { code: "KeyW", key: "w", ctrlKey: true, cancelable: true },
        { code: "KeyR", key: "r", ctrlKey: true, cancelable: true },
        { code: "Tab", key: "Tab", cancelable: true },
        { code: "F5", key: "F5", cancelable: true },
      ]) {
        const ev = new KeyboardEvent("keydown", init);
        const spy = vi.spyOn(ev, "preventDefault");
        textarea.dispatchEvent(ev);
        expect(spy).toHaveBeenCalled();
      }

      expect(sent).toHaveLength(4);
      expect(sent.every((p) => p[0] === WS_OPCODE_KEY_EVENT && p[3] === 1)).toBe(true);
      // KeyW = 0x1A, KeyR = 0x15, Tab = 0x2B, F5 = 0x3E
      expect(sent[0][1]).toBe(0x1a);
      expect(sent[1][1]).toBe(0x15);
      expect(sent[2][1]).toBe(0x2b);
      expect(sent[3][1]).toBe(0x3e);
    } finally {
      controller.detach();
      canvas.remove();
      textarea.remove();
    }
  });

  it("emits 0x07 ReleaseAllKeys automatically on window blur", () => {
    const sent: Uint8Array[] = [];
    const canvas = document.createElement("canvas");
    const textarea = document.createElement("textarea");
    document.body.appendChild(canvas);
    document.body.appendChild(textarea);

    const controller = new RemoteInputController({
      displayId: 0,
      frameWidth: 1920,
      frameHeight: 1080,
      scaleMode: "fit",
      swapCmdCtrl: false,
      enabled: true,
      sendPacket: (pkt) => sent.push(pkt),
    });
    controller.attach(window, canvas, textarea);

    try {
      textarea.dispatchEvent(new KeyboardEvent("keydown", { code: "ShiftLeft", key: "Shift" }));
      window.dispatchEvent(new Event("blur"));

      expect(sent).toHaveLength(2);
      expect(sent[0][0]).toBe(WS_OPCODE_KEY_EVENT);
      expect(Array.from(sent[1])).toEqual([WS_OPCODE_RELEASE_ALL_KEYS]);
    } finally {
      controller.detach();
      canvas.remove();
      textarea.remove();
    }
  });

  it("swaps MetaLeft <-> ControlLeft on keydown when swapCmdCtrl is enabled and ignores clicks inside letterbox bars", () => {
    const sent: Uint8Array[] = [];
    const canvas = document.createElement("canvas");
    const textarea = document.createElement("textarea");
    document.body.appendChild(canvas);
    document.body.appendChild(textarea);

    // 1000x800 canvas hosting 1920x1080 video -> letterbox top bar is [0, 118.75)
    vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue({
      left: 0,
      top: 0,
      right: 1000,
      bottom: 800,
      width: 1000,
      height: 800,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });

    const controller = new RemoteInputController({
      displayId: 0,
      frameWidth: 1920,
      frameHeight: 1080,
      scaleMode: "fit",
      swapCmdCtrl: true,
      enabled: true,
      sendPacket: (pkt) => sent.push(pkt),
    });
    controller.attach(window, canvas, textarea);

    try {
      textarea.dispatchEvent(new KeyboardEvent("keydown", { code: "MetaLeft", key: "Meta" }));
      expect(sent).toHaveLength(1);
      expect(sent[0][0]).toBe(WS_OPCODE_KEY_EVENT);
      // Swapped MetaLeft -> ControlLeft (0xE0)
      expect(sent[0][1]).toBe(0xe0);

      // Click inside top black letterbox bar (clientY = 20) -> must be ignored
      const barClick = new MouseEvent("pointerdown", { clientX: 500, clientY: 20, button: 0 });
      canvas.dispatchEvent(barClick);
      expect(sent).toHaveLength(1);

      // Click inside active video area (clientY = 400) -> emits 0x03 MouseButton (19 bytes)
      const videoClick = new MouseEvent("pointerdown", { clientX: 500, clientY: 400, button: 0 });
      canvas.dispatchEvent(videoClick);
      expect(sent).toHaveLength(2);
      expect(sent[1][0]).toBe(0x03);
      expect(sent[1].byteLength).toBe(19);
    } finally {
      controller.detach();
      canvas.remove();
      textarea.remove();
    }
  });

  it("emits ReleaseAllKeys when updateConfig toggles swapCmdCtrl or disables input while keys are held", () => {
    const sent: Uint8Array[] = [];
    const canvas = document.createElement("canvas");
    const textarea = document.createElement("textarea");
    document.body.appendChild(canvas);
    document.body.appendChild(textarea);

    const controller = new RemoteInputController({
      displayId: 0,
      frameWidth: 1920,
      frameHeight: 1080,
      scaleMode: "fit",
      swapCmdCtrl: false,
      enabled: true,
      sendPacket: (pkt) => sent.push(pkt),
    });
    controller.attach(window, canvas, textarea);

    try {
      // Hold ControlLeft then toggle swapCmdCtrl -> must release held keys before switching map
      textarea.dispatchEvent(new KeyboardEvent("keydown", { code: "ControlLeft", key: "Control" }));
      controller.updateConfig({ swapCmdCtrl: true });
      expect(sent).toHaveLength(2);
      expect(Array.from(sent[1])).toEqual([WS_OPCODE_RELEASE_ALL_KEYS]);

      // Hold KeyA then disable controller -> must emit ReleaseAllKeys before turning off
      textarea.dispatchEvent(new KeyboardEvent("keydown", { code: "KeyA", key: "a" }));
      controller.updateConfig({ enabled: false });
      expect(sent).toHaveLength(4);
      expect(Array.from(sent[3])).toEqual([WS_OPCODE_RELEASE_ALL_KEYS]);
    } finally {
      controller.detach();
      canvas.remove();
      textarea.remove();
    }
  });

  it("releases a modifier held before compositionstart even if keyup occurs during composition", () => {
    const sent: Uint8Array[] = [];
    const canvas = document.createElement("canvas");
    const textarea = document.createElement("textarea");
    document.body.appendChild(canvas);
    document.body.appendChild(textarea);

    const controller = new RemoteInputController({
      displayId: 0,
      frameWidth: 1920,
      frameHeight: 1080,
      scaleMode: "fit",
      swapCmdCtrl: false,
      enabled: true,
      sendPacket: (pkt) => sent.push(pkt),
    });
    controller.attach(window, canvas, textarea);

    try {
      // Press ShiftLeft before IME composition starts
      textarea.dispatchEvent(new KeyboardEvent("keydown", { code: "ShiftLeft", key: "Shift" }));
      expect(sent).toHaveLength(1);
      expect(Array.from(sent[0])).toEqual([WS_OPCODE_KEY_EVENT, 0xe1, 0x00, 0x01]);

      // Start CJK composition
      textarea.dispatchEvent(new CompositionEvent("compositionstart", { data: "" }));

      // Unpressed key's keyup during composition is still ignored
      textarea.dispatchEvent(new KeyboardEvent("keyup", { code: "KeyN", key: "Process" }));
      expect(sent).toHaveLength(1);

      // Releasing already-tracked ShiftLeft during composition MUST emit keyup
      textarea.dispatchEvent(new KeyboardEvent("keyup", { code: "ShiftLeft", key: "Shift" }));
      expect(sent).toHaveLength(2);
      expect(Array.from(sent[1])).toEqual([WS_OPCODE_KEY_EVENT, 0xe1, 0x00, 0x00]);
    } finally {
      controller.detach();
      canvas.remove();
      textarea.remove();
    }
  });

  it("releases lingering tracked non-modifier keys when MetaLeft is released (macOS WebKit quirk)", () => {
    const sent: Uint8Array[] = [];
    const canvas = document.createElement("canvas");
    const textarea = document.createElement("textarea");
    document.body.appendChild(canvas);
    document.body.appendChild(textarea);

    const controller = new RemoteInputController({
      displayId: 0,
      frameWidth: 1920,
      frameHeight: 1080,
      scaleMode: "fit",
      swapCmdCtrl: false,
      enabled: true,
      sendPacket: (pkt) => sent.push(pkt),
    });
    controller.attach(window, canvas, textarea);

    try {
      // Hold MetaLeft + KeyC (simulate macOS WebKit swallowing KeyC's keyup)
      textarea.dispatchEvent(new KeyboardEvent("keydown", { code: "MetaLeft", key: "Meta", metaKey: true }));
      textarea.dispatchEvent(new KeyboardEvent("keydown", { code: "KeyC", key: "c", metaKey: true }));
      expect(sent).toHaveLength(2);

      // Releasing MetaLeft MUST release both MetaLeft (0xE3) and lingering KeyC (0x06)
      textarea.dispatchEvent(new KeyboardEvent("keyup", { code: "MetaLeft", key: "Meta" }));
      expect(sent).toHaveLength(4);
      expect(Array.from(sent[2])).toEqual([WS_OPCODE_KEY_EVENT, 0xe3, 0x00, 0x00]);
      expect(Array.from(sent[3])).toEqual([WS_OPCODE_KEY_EVENT, 0x06, 0x00, 0x00]);
    } finally {
      controller.detach();
      canvas.remove();
      textarea.remove();
    }
  });
});
