import { computeDisplayRect, type ScaleMode } from "./coords";
import type { PresentStatsSnapshot, RenderVideoFrameOptions } from "./webglRenderer";

export interface HwVideoCanvasPresenterOptions {
  onFrameDimensionsChanged?: (width: number, height: number) => void;
  onDrawError?: (
    frame: VideoFrame,
    width: number,
    height: number,
    onDrawn: (() => void) | undefined,
    opts: RenderVideoFrameOptions | undefined,
    error: unknown
  ) => void;
}

interface PendingCanvasVideoFrame {
  frame: VideoFrame;
  width: number;
  height: number;
  queuedAtMs: number;
  onDrawn?: () => void;
  generation: number;
  pinned: boolean;
}

function safeNowMs(): number {
  return typeof performance !== "undefined" ? performance.now() : Date.now();
}

function closeVideoFrame(target: VideoFrame): void {
  try {
    target.close();
  } catch {
    // ignore already-closed frames
  }
}

/**
 * Zero-copy hardware-composited 2D `<canvas>` presenter for WebCodecs `VideoFrame`s.
 *
 * Uses `CanvasRenderingContext2D.drawImage(videoFrame, dx, dy, dw, dh)` on a dedicated
 * `{ alpha: false, desynchronized: true }` canvas so Chromium (WebView2) and WebKit (WKWebView)
 * composite hardware-decoded NV12/IOSurface/D3D11 frames directly onto the GPU swapchain without
 * per-frame WebGL2 RGBA texture reallocations (`gl.texImage2D`) at 2.5K/3K/4K resolutions.
 */
export class HwVideo2DCanvasPresenter {
  private readonly canvas: HTMLCanvasElement;
  private readonly options: HwVideoCanvasPresenterOptions;
  private ctx: CanvasRenderingContext2D | null = null;

  private frameWidth = 0;
  private frameHeight = 0;
  private maxDimensionLimit = 16384;
  private scaleMode: ScaleMode = "fit";
  private cssWidth = 0;
  private cssHeight = 0;
  private dpr = 1;
  private lastLayoutKey = "";
  private lastDrawRect: { dx: number; dy: number; dw: number; dh: number } | null = null;
  private staticSnapshotCanvas: HTMLCanvasElement | null = null;
  private staticSnapshotDirty = true;

  private pendingVideoFrame: PendingCanvasVideoFrame | null = null;
  private deferredVideoFrame: PendingCanvasVideoFrame | null = null;
  private rafId: number | null = null;
  private disposed = false;
  private drawFailed = false;

  private statsWindowStartMs = safeNowMs();
  private submittedDrawCount = 0;
  private droppedFrames = 0;
  private presentMsSum = 0;
  private presentMsSamples = 0;
  private lastPresentMs = 0;

  constructor(
    canvas: HTMLCanvasElement,
    options: HwVideoCanvasPresenterOptions = {},
    maxDimensionLimit = 16384
  ) {
    this.canvas = canvas;
    this.options = options;
    this.maxDimensionLimit = Math.max(256, maxDimensionLimit);

    let ctx: CanvasRenderingContext2D | null = null;
    try {
      ctx = canvas.getContext("2d", {
        alpha: false,
        desynchronized: true,
      });
    } catch {
      ctx = null;
    }
    if (!ctx) {
      ctx = canvas.getContext("2d", { alpha: false }) ?? canvas.getContext("2d");
    }
    if (!ctx) {
      throw new Error("2D canvas context unavailable for hardware video presentation");
    }
    this.ctx = ctx;
    this.applySmoothing(ctx);
  }

  get isReady(): boolean {
    return !this.disposed && !this.drawFailed && this.ctx !== null;
  }

  private applySmoothing(ctx: CanvasRenderingContext2D): void {
    const smooth = this.scaleMode !== "actual";
    ctx.imageSmoothingEnabled = smooth;
    if (smooth && "imageSmoothingQuality" in ctx) {
      try {
        ctx.imageSmoothingQuality = "medium";
      } catch {
        // ignore unsupported quality hint
      }
    }
  }

  setScaleMode(mode: ScaleMode): void {
    if (this.scaleMode === mode) return;
    this.scaleMode = mode;
    this.lastLayoutKey = "";
    if (this.ctx && !this.disposed && !this.drawFailed) {
      this.applySmoothing(this.ctx);
      this.redrawPreservedBitmap(this.canvas.width, this.canvas.height);
    }
  }

  resize(cssWidth: number, cssHeight: number, devicePixelRatio = window.devicePixelRatio || 1): void {
    if (
      this.disposed ||
      this.drawFailed ||
      !Number.isFinite(cssWidth) ||
      !Number.isFinite(cssHeight) ||
      cssWidth <= 0 ||
      cssHeight <= 0
    ) {
      return;
    }
    const safeDpr = Number.isFinite(devicePixelRatio) && devicePixelRatio > 0 ? devicePixelRatio : 1;
    this.cssWidth = cssWidth;
    this.cssHeight = cssHeight;
    this.dpr = safeDpr;

    const backingW = Math.max(1, Math.round(cssWidth * safeDpr));
    const backingH = Math.max(1, Math.round(cssHeight * safeDpr));
    if (this.canvas.width !== backingW || this.canvas.height !== backingH) {
      this.redrawPreservedBitmap(backingW, backingH);
    }
  }

  private redrawPreservedBitmap(nextBackingW: number, nextBackingH: number): void {
    const prevRect = this.lastDrawRect;
    const prevW = this.canvas.width;
    const prevH = this.canvas.height;

    if (this.staticSnapshotDirty) {
      if (
        prevRect &&
        prevRect.dw > 0 &&
        prevRect.dh > 0 &&
        prevW > 0 &&
        prevH > 0 &&
        typeof document !== "undefined"
      ) {
        try {
          const tmp = this.staticSnapshotCanvas ?? document.createElement("canvas");
          if (tmp.width !== prevRect.dw || tmp.height !== prevRect.dh) {
            tmp.width = prevRect.dw;
            tmp.height = prevRect.dh;
          }
          const tmpCtx = tmp.getContext("2d", { alpha: false }) ?? tmp.getContext("2d");
          if (tmpCtx) {
            tmpCtx.drawImage(
              this.canvas,
              prevRect.dx,
              prevRect.dy,
              prevRect.dw,
              prevRect.dh,
              0,
              0,
              prevRect.dw,
              prevRect.dh
            );
            this.staticSnapshotCanvas = tmp;
            this.staticSnapshotDirty = false;
          } else {
            this.staticSnapshotCanvas = null;
          }
        } catch {
          this.staticSnapshotCanvas = null;
        }
      } else if (!prevRect) {
        this.staticSnapshotCanvas = null;
      }
    }

    const snapshot = !this.staticSnapshotDirty ? this.staticSnapshotCanvas : null;

    if (this.canvas.width !== nextBackingW || this.canvas.height !== nextBackingH) {
      this.canvas.width = nextBackingW;
      this.canvas.height = nextBackingH;
    }
    this.lastLayoutKey = "";

    const ctx = this.ctx;
    if (!ctx) return;
    this.applySmoothing(ctx);

    if (
      snapshot &&
      snapshot.width > 0 &&
      snapshot.height > 0 &&
      this.frameWidth > 0 &&
      this.frameHeight > 0
    ) {
      const cssW = this.cssWidth > 0 ? this.cssWidth : nextBackingW / this.dpr;
      const cssH = this.cssHeight > 0 ? this.cssHeight : nextBackingH / this.dpr;
      const rect = computeDisplayRect(
        cssW,
        cssH,
        this.frameWidth,
        this.frameHeight,
        this.scaleMode,
        this.dpr
      );
      if (rect && nextBackingW > 0 && nextBackingH > 0) {
        const dx = Math.round(rect.x * this.dpr);
        const dy = Math.round(rect.y * this.dpr);
        const dw = Math.max(1, Math.round(rect.width * this.dpr));
        const dh = Math.max(1, Math.round(rect.height * this.dpr));
        ctx.fillStyle = "#000000";
        ctx.fillRect(0, 0, nextBackingW, nextBackingH);
        ctx.drawImage(snapshot, 0, 0, snapshot.width, snapshot.height, dx, dy, dw, dh);
        this.lastDrawRect = { dx, dy, dw, dh };
        this.lastLayoutKey = `${nextBackingW}x${nextBackingH}:${dx},${dy},${dw},${dh}`;
      }
    }
  }

  renderVideoFrame(
    frame: VideoFrame,
    width: number,
    height: number,
    onDrawn?: () => void,
    opts?: RenderVideoFrameOptions
  ): void {
    if (this.disposed || this.drawFailed || !this.ctx) {
      closeVideoFrame(frame);
      return;
    }

    const effectiveW = width > 0 ? width : frame.displayWidth || frame.codedWidth || 0;
    const effectiveH = height > 0 ? height : frame.displayHeight || frame.codedHeight || 0;
    if (
      effectiveW <= 0 ||
      effectiveH <= 0 ||
      effectiveW > this.maxDimensionLimit ||
      effectiveH > this.maxDimensionLimit
    ) {
      closeVideoFrame(frame);
      return;
    }

    const incoming: PendingCanvasVideoFrame = {
      frame,
      width: effectiveW,
      height: effectiveH,
      queuedAtMs: safeNowMs(),
      onDrawn,
      generation: opts?.generation ?? 0,
      pinned: Boolean(opts?.pinUntilDrawn),
    };

    if (this.pendingVideoFrame === null) {
      this.pendingVideoFrame = incoming;
    } else if (this.pendingVideoFrame.pinned) {
      const pendingGen = this.pendingVideoFrame.generation;
      const incomingGen = incoming.generation;
      if (incomingGen > 0 && pendingGen > 0 && incomingGen > pendingGen) {
        closeVideoFrame(this.pendingVideoFrame.frame);
        this.droppedFrames += 1;
        if (this.deferredVideoFrame !== null) {
          closeVideoFrame(this.deferredVideoFrame.frame);
          this.droppedFrames += 1;
          this.deferredVideoFrame = null;
        }
        this.pendingVideoFrame = incoming;
      } else if (incomingGen > 0 && pendingGen > 0 && incomingGen < pendingGen) {
        closeVideoFrame(incoming.frame);
        this.droppedFrames += 1;
        return;
      } else {
        if (this.deferredVideoFrame !== null) {
          closeVideoFrame(this.deferredVideoFrame.frame);
          this.droppedFrames += 1;
        }
        this.deferredVideoFrame = incoming;
      }
    } else {
      const pendingGen = this.pendingVideoFrame.generation;
      const incomingGen = incoming.generation;
      if (incomingGen > 0 && pendingGen > 0 && incomingGen < pendingGen) {
        closeVideoFrame(incoming.frame);
        this.droppedFrames += 1;
        return;
      }
      closeVideoFrame(this.pendingVideoFrame.frame);
      this.droppedFrames += 1;
      this.pendingVideoFrame = incoming;
    }

    this.scheduleDraw();
  }

  retireQueuedDraws(minGeneration?: number): void {
    const shouldRetire = (gen: number) => minGeneration === undefined || gen < minGeneration;

    if (this.pendingVideoFrame !== null && shouldRetire(this.pendingVideoFrame.generation)) {
      closeVideoFrame(this.pendingVideoFrame.frame);
      this.pendingVideoFrame = null;
    }
    if (this.deferredVideoFrame !== null && shouldRetire(this.deferredVideoFrame.generation)) {
      closeVideoFrame(this.deferredVideoFrame.frame);
      this.deferredVideoFrame = null;
    }
    if (this.pendingVideoFrame === null && this.deferredVideoFrame !== null) {
      this.pendingVideoFrame = this.deferredVideoFrame;
      this.deferredVideoFrame = null;
    }
  }

  takePresentStats(): PresentStatsSnapshot {
    const now = safeNowMs();
    const elapsedSec = (now - this.statsWindowStartMs) / 1000;
    const rawFps =
      Number.isFinite(elapsedSec) && elapsedSec > 0.001
        ? this.submittedDrawCount / elapsedSec
        : 0;
    const submittedDrawFps = Number.isFinite(rawFps) && rawFps >= 0 ? rawFps : 0;

    const droppedFrames = this.droppedFrames;
    const rawPresentMs =
      this.presentMsSamples > 0 ? this.presentMsSum / this.presentMsSamples : this.lastPresentMs;
    const presentMs = Number.isFinite(rawPresentMs) && rawPresentMs >= 0 ? rawPresentMs : 0;

    this.statsWindowStartMs = now;
    this.submittedDrawCount = 0;
    this.droppedFrames = 0;
    this.presentMsSum = 0;
    this.presentMsSamples = 0;

    return {
      submittedDrawFps,
      droppedFrames,
      presentMs,
    };
  }

  private clearLetterboxMargins(
    ctx: CanvasRenderingContext2D,
    backingW: number,
    backingH: number,
    dx: number,
    dy: number,
    dw: number,
    dh: number
  ): void {
    const left = Math.max(0, Math.min(backingW, dx));
    const top = Math.max(0, Math.min(backingH, dy));
    const right = Math.max(0, Math.min(backingW, dx + dw));
    const bottom = Math.max(0, Math.min(backingH, dy + dh));
    if (left === 0 && top === 0 && right === backingW && bottom === backingH) {
      return;
    }
    ctx.fillStyle = "#000000";
    if (top > 0) {
      ctx.fillRect(0, 0, backingW, top);
    }
    if (bottom < backingH) {
      ctx.fillRect(0, bottom, backingW, backingH - bottom);
    }
    if (bottom > top) {
      if (left > 0) {
        ctx.fillRect(0, top, left, bottom - top);
      }
      if (right < backingW) {
        ctx.fillRect(right, top, backingW - right, bottom - top);
      }
    }
  }

  private scheduleDraw(): void {
    if (this.disposed || this.drawFailed || this.rafId !== null) return;
    this.rafId = window.requestAnimationFrame(this.drawFrame);
  }

  private readonly drawFrame = (): void => {
    this.rafId = null;
    if (this.disposed || this.drawFailed) {
      this.retireQueuedDraws();
      return;
    }

    const videoItem = this.pendingVideoFrame;
    this.pendingVideoFrame = null;
    if (this.deferredVideoFrame !== null) {
      this.pendingVideoFrame = this.deferredVideoFrame;
      this.deferredVideoFrame = null;
    }

    const ctx = this.ctx;
    if (!ctx || !videoItem) {
      if (videoItem) {
        closeVideoFrame(videoItem.frame);
      }
      return;
    }

    let dimsChanged = false;
    let didDraw = false;
    let handedOffFrame = false;
    let hasDrawError = false;
    let drawError: unknown = null;
    try {
      const backingW = this.canvas.width;
      const backingH = this.canvas.height;
      const cssW = this.cssWidth > 0 ? this.cssWidth : backingW / this.dpr;
      const cssH = this.cssHeight > 0 ? this.cssHeight : backingH / this.dpr;
      const rect = computeDisplayRect(
        cssW,
        cssH,
        videoItem.width,
        videoItem.height,
        this.scaleMode,
        this.dpr
      );

      if (rect && backingW > 0 && backingH > 0) {
        const dx = Math.round(rect.x * this.dpr);
        const dy = Math.round(rect.y * this.dpr);
        const dw = Math.max(1, Math.round(rect.width * this.dpr));
        const dh = Math.max(1, Math.round(rect.height * this.dpr));
        const layoutKey = `${backingW}x${backingH}:${dx},${dy},${dw},${dh}`;

        try {
          ctx.drawImage(videoItem.frame as unknown as CanvasImageSource, dx, dy, dw, dh);
        } catch (err) {
          this.drawFailed = true;
          this.retireQueuedDraws();
          hasDrawError = true;
          drawError = err;
          if (this.options.onDrawError) {
            handedOffFrame = true;
          }
        }

        if (!hasDrawError) {
          if (videoItem.width !== this.frameWidth || videoItem.height !== this.frameHeight) {
            this.frameWidth = videoItem.width;
            this.frameHeight = videoItem.height;
            dimsChanged = true;
          }
          if (layoutKey !== this.lastLayoutKey) {
            this.lastLayoutKey = layoutKey;
            this.clearLetterboxMargins(ctx, backingW, backingH, dx, dy, dw, dh);
          }
          this.lastDrawRect = { dx, dy, dw, dh };
          this.staticSnapshotDirty = true;
          didDraw = true;
        }
      }
    } finally {
      if (!handedOffFrame) {
        closeVideoFrame(videoItem.frame);
      }
    }

    if (hasDrawError) {
      if (handedOffFrame && this.options.onDrawError) {
        try {
          this.options.onDrawError(
            videoItem.frame,
            videoItem.width,
            videoItem.height,
            videoItem.onDrawn,
            {
              generation: videoItem.generation,
              pinUntilDrawn: videoItem.pinned,
            },
            drawError
          );
        } catch {
          closeVideoFrame(videoItem.frame);
        }
      }
      return;
    }

    if (didDraw) {
      this.submittedDrawCount += 1;
      const elapsed = Math.max(0, safeNowMs() - videoItem.queuedAtMs);
      if (Number.isFinite(elapsed)) {
        this.lastPresentMs = elapsed;
        this.presentMsSum += elapsed;
        this.presentMsSamples += 1;
      }
    }

    if (dimsChanged && this.frameWidth > 0 && this.frameHeight > 0) {
      this.options.onFrameDimensionsChanged?.(this.frameWidth, this.frameHeight);
    }

    if (didDraw) {
      videoItem.onDrawn?.();
    }

    if (!this.disposed && !this.drawFailed && this.pendingVideoFrame !== null) {
      this.scheduleDraw();
    }
  };

  dispose(): void {
    this.disposed = true;
    this.retireQueuedDraws();
    if (this.rafId !== null) {
      window.cancelAnimationFrame(this.rafId);
      this.rafId = null;
    }
    if (this.staticSnapshotCanvas) {
      this.staticSnapshotCanvas.width = 0;
      this.staticSnapshotCanvas.height = 0;
      this.staticSnapshotCanvas = null;
    }
    this.staticSnapshotDirty = true;
    this.ctx = null;
  }
}
