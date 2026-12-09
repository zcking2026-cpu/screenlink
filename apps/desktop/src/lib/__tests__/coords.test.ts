import { describe, expect, it } from "vitest";
import { computeDisplayRect, mapClientPointToRemote } from "../coords";

describe("coords — Fit/1:1 viewport and letterbox-safe pointer mapping", () => {
  it("computes letterbox (top/bottom bars) and pillarbox (left/right bars) rects in Fit mode", () => {
    // 16:9 frame inside 1000x800 tall container -> width=1000, height=562.5, top/bottom bars = 118.75
    const letterbox = computeDisplayRect(1000, 800, 1920, 1080, "fit");
    expect(letterbox).not.toBeNull();
    expect(letterbox!.x).toBeCloseTo(0, 5);
    expect(letterbox!.width).toBeCloseTo(1000, 5);
    expect(letterbox!.height).toBeCloseTo(562.5, 5);
    expect(letterbox!.y).toBeCloseTo(118.75, 5);

    // 4:3 frame inside 1600x600 wide container -> height=600, width=800, left/right bars = 400
    const pillarbox = computeDisplayRect(1600, 600, 1200, 900, "fit");
    expect(pillarbox).not.toBeNull();
    expect(pillarbox!.y).toBeCloseTo(0, 5);
    expect(pillarbox!.height).toBeCloseTo(600, 5);
    expect(pillarbox!.width).toBeCloseTo(800, 5);
    expect(pillarbox!.x).toBeCloseTo(400, 5);
  });

  it("maps pointer coordinates accurately inside video rect and handles letterbox bars cleanly", () => {
    const canvasRect = { left: 100, top: 50, width: 1000, height: 800 };
    // Video occupies y=[118.75, 681.25] relative to canvas top (50) -> clientY [168.75, 731.25]
    const center = mapClientPointToRemote(600, 450, canvasRect, 1920, 1080, "fit");
    expect(center).not.toBeNull();
    expect(center!.insideVideo).toBe(true);
    expect(center!.nx).toBeCloseTo(0.5, 5);
    expect(center!.ny).toBeCloseTo(0.5, 5);

    // Click inside top black bar (clientY = 60 -> local y = 10 < 118.75)
    const clampedBar = mapClientPointToRemote(600, 60, canvasRect, 1920, 1080, "fit", {
      clampLetterbox: true,
    });
    expect(clampedBar).not.toBeNull();
    expect(clampedBar!.insideVideo).toBe(false);
    expect(clampedBar!.ny).toBe(0);
    expect(clampedBar!.nx).toBeCloseTo(0.5, 5);

    // Ignoring letterbox click returns null cleanly
    const ignoredBar = mapClientPointToRemote(600, 60, canvasRect, 1920, 1080, "fit", {
      clampLetterbox: false,
    });
    expect(ignoredBar).toBeNull();
  });

  it("maps 1:1 (actual) scaling with HiDPI devicePixelRatio", () => {
    // 1920x1080 frame at DPR 2 -> 960x540 CSS pixels centered in 1200x800 viewport -> x=120, y=130
    const rect = computeDisplayRect(1200, 800, 1920, 1080, "actual", 2);
    expect(rect).toEqual({ x: 120, y: 130, width: 960, height: 540 });

    const topLeft = mapClientPointToRemote(120, 130, { left: 0, top: 0, width: 1200, height: 800 }, 1920, 1080, "actual", {
      devicePixelRatio: 2,
    });
    expect(topLeft).toEqual({ nx: 0, ny: 0, insideVideo: true });

    const bottomRight = mapClientPointToRemote(1080, 670, { left: 0, top: 0, width: 1200, height: 800 }, 1920, 1080, "actual", {
      devicePixelRatio: 2,
    });
    expect(bottomRight).toEqual({ nx: 1, ny: 1, insideVideo: true });
  });

  it("returns null (never NaN or Infinity) for 0x0 canvas, 0x0 framebuffer, or non-finite inputs", () => {
    expect(computeDisplayRect(0, 0, 1920, 1080, "fit")).toBeNull();
    expect(computeDisplayRect(1000, 800, 0, 0, "fit")).toBeNull();
    expect(computeDisplayRect(-10, 800, 1920, 1080, "fit")).toBeNull();
    expect(computeDisplayRect(Number.NaN, 800, 1920, 1080, "fit")).toBeNull();

    const zeroCanvas = mapClientPointToRemote(
      10,
      10,
      { left: 0, top: 0, width: 0, height: 0 },
      1920,
      1080,
      "fit"
    );
    expect(zeroCanvas).toBeNull();

    const zeroFrame = mapClientPointToRemote(
      10,
      10,
      { left: 0, top: 0, width: 800, height: 600 },
      0,
      0,
      "fit"
    );
    expect(zeroFrame).toBeNull();

    const nanClient = mapClientPointToRemote(
      Number.NaN,
      Number.POSITIVE_INFINITY,
      { left: 0, top: 0, width: 800, height: 600 },
      1920,
      1080,
      "fit"
    );
    expect(nanClient).toBeNull();
  });
});
