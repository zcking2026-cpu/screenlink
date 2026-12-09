import { computeDisplayRect, type ScaleMode } from "./coords";
import type { SlvfPacket } from "./slvfProtocol";

const VERTEX_SHADER_SRC = `#version 300 es
in vec2 a_pos;
in vec2 a_uv;
out vec2 v_uv;
void main() {
  v_uv = a_uv;
  gl_Position = vec4(a_pos, 0.0, 1.0);
}
`;

const FRAGMENT_SHADER_SRC = `#version 300 es
precision mediump float;
uniform sampler2D u_tex;
in vec2 v_uv;
out vec4 outColor;
void main() {
  outColor = texture(u_tex, v_uv);
}
`;

/**
 * Probe the host GPU's WebGL2 `MAX_TEXTURE_SIZE` once on startup so `AuthHello`
 * caps remote HiDPI streaming resolution safely. Falls back to 4096 when WebGL2
 * is unavailable (e.g. headless test environments).
 */
export function probeWebGl2MaxTextureSize(): number {
  if (typeof document === "undefined") {
    return 4096;
  }
  try {
    const canvas = document.createElement("canvas");
    const gl = canvas.getContext("webgl2", {
      alpha: false,
      antialias: false,
      depth: false,
      stencil: false,
    });
    if (!gl) {
      return 4096;
    }
    const raw = Number(gl.getParameter(gl.MAX_TEXTURE_SIZE));
    const loseExt = gl.getExtension("WEBGL_lose_context");
    if (loseExt) {
      loseExt.loseContext();
    }
    if (Number.isFinite(raw) && raw >= 2048) {
      return Math.min(Math.floor(raw), 16384);
    }
    return 4096;
  } catch {
    return 4096;
  }
}

export interface WebGl2RendererOptions {
  onFramePresented: (frameSeq: bigint) => void;
  onFrameDimensionsChanged?: (width: number, height: number) => void;
  onContextLost?: () => void;
  onContextRestored?: () => void;
}

export interface PresentStatsSnapshot {
  submittedDrawFps: number;
  droppedFrames: number;
  presentMs: number;
}

export interface RenderVideoFrameOptions {
  generation?: number;
  pinUntilDrawn?: boolean;
}

interface PendingVideoFrame {
  frame: VideoFrame;
  width: number;
  height: number;
  queuedAtMs: number;
  onDrawn?: () => void;
  generation: number;
  pinned: boolean;
}

interface PendingSlvfPacket {
  packet: SlvfPacket;
  onDrawn?: () => void;
  queuedAtMs: number;
}

function safeNowMs(): number {
  return typeof performance !== "undefined" ? performance.now() : Date.now();
}

/**
 * High-performance WebGL2 renderer supporting both dirty-tile `SlvfPacket` frames
 * (`gl.texSubImage2D`) and hardware-decoded WebCodecs `VideoFrame` uploads
 * (`gl.texImage2D`), with zero-leak `VideoFrame.close()` lifecycle management.
 */
export class WebGl2FrameRenderer {
  private readonly canvas: HTMLCanvasElement;
  private readonly options: WebGl2RendererOptions;
  private gl: WebGL2RenderingContext | null = null;
  private program: WebGLProgram | null = null;
  private vao: WebGLVertexArrayObject | null = null;
  private vbo: WebGLBuffer | null = null;
  private texture: WebGLTexture | null = null;

  private texWidth = 0;
  private texHeight = 0;
  private maxTextureSize = 4096;
  private generation = 0;
  private scaleMode: ScaleMode = "fit";
  private cssWidth = 0;
  private cssHeight = 0;
  private dpr = 1;

  private pendingSlvfPackets: PendingSlvfPacket[] = [];
  private textureFromVideo = false;
  private pendingVideoFrame: PendingVideoFrame | null = null;
  private deferredVideoFrame: PendingVideoFrame | null = null;
  private rafId: number | null = null;
  private dirtyDraw = false;
  private needsRedraw = false;
  private disposed = false;

  private statsWindowStartMs = safeNowMs();
  private submittedDrawCount = 0;
  private droppedFrames = 0;
  private presentMsSum = 0;
  private presentMsSamples = 0;
  private lastPresentMs = 0;

  constructor(canvas: HTMLCanvasElement, options: WebGl2RendererOptions) {
    this.canvas = canvas;
    this.options = options;

    this.canvas.addEventListener("webglcontextlost", this.handleContextLost, false);
    this.canvas.addEventListener("webglcontextrestored", this.handleContextRestored, false);

    this.initContext();
  }

  get frameWidth(): number {
    return this.texWidth;
  }

  get frameHeight(): number {
    return this.texHeight;
  }

  get maxTextureSizeLimit(): number {
    return this.maxTextureSize;
  }

  get isReady(): boolean {
    return this.gl !== null && !this.gl.isContextLost();
  }

  private initContext(): void {
    const gl = this.canvas.getContext("webgl2", {
      alpha: false,
      antialias: false,
      depth: false,
      stencil: false,
      desynchronized: true,
      powerPreference: "high-performance",
      preserveDrawingBuffer: false,
    });
    if (!gl) {
      throw new Error("WebGL2 context unavailable");
    }
    this.gl = gl;

    const vert = this.compileShader(gl, gl.VERTEX_SHADER, VERTEX_SHADER_SRC);
    const frag = this.compileShader(gl, gl.FRAGMENT_SHADER, FRAGMENT_SHADER_SRC);
    const program = gl.createProgram();
    if (!program) {
      throw new Error("Failed to allocate WebGL2 program");
    }
    gl.attachShader(program, vert);
    gl.attachShader(program, frag);
    gl.linkProgram(program);
    gl.deleteShader(vert);
    gl.deleteShader(frag);

    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
      const log = gl.getProgramInfoLog(program) ?? "unknown link error";
      gl.deleteProgram(program);
      throw new Error(`WebGL2 program link failed: ${log}`);
    }
    this.program = program;

    const vao = gl.createVertexArray();
    const vbo = gl.createBuffer();
    if (!vao || !vbo) {
      throw new Error("Failed to allocate WebGL2 geometry buffers");
    }
    this.vao = vao;
    this.vbo = vbo;

    // Interleaved full-screen quad: [x, y, u, v] with top-left UV (0, 0) at clip (-1, +1)
    const quad = new Float32Array([
      -1, -1, 0, 1,
       1, -1, 1, 1,
      -1,  1, 0, 0,
       1,  1, 1, 0,
    ]);

    gl.bindVertexArray(vao);
    gl.bindBuffer(gl.ARRAY_BUFFER, vbo);
    gl.bufferData(gl.ARRAY_BUFFER, quad, gl.STATIC_DRAW);

    const posLoc = gl.getAttribLocation(program, "a_pos");
    const uvLoc = gl.getAttribLocation(program, "a_uv");
    gl.enableVertexAttribArray(posLoc);
    gl.vertexAttribPointer(posLoc, 2, gl.FLOAT, false, 16, 0);
    gl.enableVertexAttribArray(uvLoc);
    gl.vertexAttribPointer(uvLoc, 2, gl.FLOAT, false, 16, 8);
    gl.bindVertexArray(null);

    const tex = gl.createTexture();
    if (!tex) {
      throw new Error("Failed to allocate WebGL2 texture");
    }
    this.texture = tex;
    gl.bindTexture(gl.TEXTURE_2D, tex);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    this.applyFilterMode(gl);
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
    gl.clearColor(0, 0, 0, 1);

    const rawMaxTex = Number(gl.getParameter(gl.MAX_TEXTURE_SIZE));
    this.maxTextureSize =
      Number.isFinite(rawMaxTex) && rawMaxTex >= 2048
        ? Math.min(Math.floor(rawMaxTex), 16384)
        : 4096;
    this.texWidth = 0;
    this.texHeight = 0;
    this.textureFromVideo = false;
  }

  private compileShader(gl: WebGL2RenderingContext, type: number, source: string): WebGLShader {
    const shader = gl.createShader(type);
    if (!shader) {
      throw new Error("Failed to create WebGL2 shader");
    }
    gl.shaderSource(shader, source);
    gl.compileShader(shader);
    if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
      const log = gl.getShaderInfoLog(shader) ?? "unknown compile error";
      gl.deleteShader(shader);
      throw new Error(`WebGL2 shader compile failed: ${log}`);
    }
    return shader;
  }

  private applyFilterMode(gl: WebGL2RenderingContext): void {
    const filter = this.scaleMode === "actual" ? gl.NEAREST : gl.LINEAR;
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, filter);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, filter);
  }

  setScaleMode(mode: ScaleMode): void {
    if (this.scaleMode === mode) return;
    this.scaleMode = mode;
    if (this.gl && this.texture && !this.gl.isContextLost()) {
      this.gl.bindTexture(this.gl.TEXTURE_2D, this.texture);
      this.applyFilterMode(this.gl);
      if (this.texWidth > 0 && this.texHeight > 0) {
        this.needsRedraw = true;
        this.dirtyDraw = true;
        this.scheduleDraw();
      }
    }
  }

  resize(cssWidth: number, cssHeight: number, devicePixelRatio = window.devicePixelRatio || 1): void {
    if (!Number.isFinite(cssWidth) || !Number.isFinite(cssHeight) || cssWidth <= 0 || cssHeight <= 0) {
      return;
    }
    const safeDpr = Number.isFinite(devicePixelRatio) && devicePixelRatio > 0 ? devicePixelRatio : 1;
    this.cssWidth = cssWidth;
    this.cssHeight = cssHeight;
    this.dpr = safeDpr;

    const backingW = Math.max(1, Math.round(cssWidth * safeDpr));
    const backingH = Math.max(1, Math.round(cssHeight * safeDpr));
    if (this.canvas.width !== backingW || this.canvas.height !== backingH) {
      this.canvas.width = backingW;
      this.canvas.height = backingH;
    }
    if (this.texWidth > 0 && this.texHeight > 0) {
      this.needsRedraw = true;
      this.dirtyDraw = true;
      this.scheduleDraw();
    }
  }

  /**
   * Queue dirty RGBA tiles for VSync-aligned GPU upload, present, and WS_ACK.
   * Pixels remain queued until `drawFrame` selects Tile content for the animation tick so
   * `retireQueuedDraws(minGeneration)` can discard stale Tile work before it touches the texture.
   */
  applySlvfPacket(packet: SlvfPacket, onDrawn?: () => void): void {
    if (this.disposed) return;
    const gl = this.gl;
    if (!gl || gl.isContextLost() || !this.texture) {
      // Still ACK so the WS credit flow does not stall while context is temporarily lost.
      this.options.onFramePresented(packet.frameSeq);
      return;
    }

    if (
      packet.width <= 0 ||
      packet.height <= 0 ||
      packet.width > this.maxTextureSize ||
      packet.height > this.maxTextureSize
    ) {
      // Guard against oversized/invalid frames exceeding GPU MAX_TEXTURE_SIZE
      this.options.onFramePresented(packet.frameSeq);
      return;
    }

    const latestQueuedGen =
      this.pendingSlvfPackets.length > 0
        ? this.pendingSlvfPackets[this.pendingSlvfPackets.length - 1].packet.generation
        : 0;
    if (latestQueuedGen > 0 && packet.generation < latestQueuedGen) {
      this.options.onFramePresented(packet.frameSeq);
      return;
    }

    let superseded: PendingSlvfPacket[] = [];
    if (this.pendingSlvfPackets.length > 0 && packet.generation > latestQueuedGen) {
      superseded = this.pendingSlvfPackets;
      this.pendingSlvfPackets = [];
    }

    this.pendingSlvfPackets.push({
      packet,
      onDrawn,
      queuedAtMs: safeNowMs(),
    });
    this.dirtyDraw = true;
    this.scheduleDraw();

    for (const entry of superseded) {
      this.options.onFramePresented(entry.packet.frameSeq);
    }
  }

  private uploadSlvfPacketToTexture(gl: WebGL2RenderingContext, packet: SlvfPacket): boolean {
    gl.bindTexture(gl.TEXTURE_2D, this.texture);
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);

    const dimsChanged = packet.width !== this.texWidth || packet.height !== this.texHeight;
    const genChanged =
      this.textureFromVideo || packet.isGenerationChanged || packet.generation !== this.generation;

    if (dimsChanged || genChanged) {
      this.texWidth = packet.width;
      this.texHeight = packet.height;
      this.generation = packet.generation;
      this.textureFromVideo = false;
      gl.texImage2D(
        gl.TEXTURE_2D,
        0,
        gl.RGBA,
        packet.width,
        packet.height,
        0,
        gl.RGBA,
        gl.UNSIGNED_BYTE,
        null
      );
    }

    for (let i = 0; i < packet.tiles.length; i++) {
      const tile = packet.tiles[i];
      if (
        tile.w <= 0 ||
        tile.h <= 0 ||
        tile.x + tile.w > this.texWidth ||
        tile.y + tile.h > this.texHeight ||
        tile.rgba.byteLength < tile.w * tile.h * 4
      ) {
        continue;
      }
      gl.texSubImage2D(
        gl.TEXTURE_2D,
        0,
        tile.x,
        tile.y,
        tile.w,
        tile.h,
        gl.RGBA,
        gl.UNSIGNED_BYTE,
        tile.rgba
      );
    }

    return dimsChanged;
  }

  /**
   * Queue a hardware-decoded `VideoFrame` for VSync-aligned WebGL2 upload & draw.
   * Any superseded unpresented `VideoFrame` is closed immediately and counted in `droppedFrames`.
   *
   * When `opts.pinUntilDrawn` is set (candidate first IDR), follow-up delta frames of the same
   * generation do NOT overwrite or close the pinned IDR before `rAF` draws it; at most 1 latest
   * follow-up frame is held for the next `rAF`.
   */
  renderVideoFrame(
    frame: VideoFrame,
    width: number,
    height: number,
    onDrawn?: () => void,
    opts?: RenderVideoFrameOptions
  ): void {
    const closeFrame = (target: VideoFrame) => {
      try {
        target.close();
      } catch {
        // ignore already-closed frame
      }
    };

    if (this.disposed) {
      closeFrame(frame);
      return;
    }
    const gl = this.gl;
    if (!gl || gl.isContextLost() || !this.texture) {
      closeFrame(frame);
      return;
    }

    const effectiveW = width > 0 ? width : frame.displayWidth || frame.codedWidth || 0;
    const effectiveH = height > 0 ? height : frame.displayHeight || frame.codedHeight || 0;
    if (
      effectiveW <= 0 ||
      effectiveH <= 0 ||
      effectiveW > this.maxTextureSize ||
      effectiveH > this.maxTextureSize
    ) {
      closeFrame(frame);
      return;
    }

    const incoming: PendingVideoFrame = {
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
        closeFrame(this.pendingVideoFrame.frame);
        this.droppedFrames += 1;
        if (this.deferredVideoFrame !== null) {
          closeFrame(this.deferredVideoFrame.frame);
          this.droppedFrames += 1;
          this.deferredVideoFrame = null;
        }
        this.pendingVideoFrame = incoming;
      } else if (incomingGen > 0 && pendingGen > 0 && incomingGen < pendingGen) {
        closeFrame(incoming.frame);
        this.droppedFrames += 1;
        return;
      } else {
        if (this.deferredVideoFrame !== null) {
          closeFrame(this.deferredVideoFrame.frame);
          this.droppedFrames += 1;
        }
        this.deferredVideoFrame = incoming;
      }
    } else {
      const pendingGen = this.pendingVideoFrame.generation;
      const incomingGen = incoming.generation;
      if (incomingGen > 0 && pendingGen > 0 && incomingGen < pendingGen) {
        closeFrame(incoming.frame);
        this.droppedFrames += 1;
        return;
      }
      closeFrame(this.pendingVideoFrame.frame);
      this.droppedFrames += 1;
      this.pendingVideoFrame = incoming;
    }

    this.dirtyDraw = true;
    this.scheduleDraw();
  }

  /**
   * Cancel/close pending unpresented VideoFrames and queued Tile uploads on generation switch.
   * When `minGeneration` is supplied, only queued work belonging to strictly older (`< minGeneration`)
   * generations is retired before it ever touches the GPU texture, while bridge WS_ACK credits
   * for retired Tile packets are released immediately.
   */
  retireQueuedDraws(minGeneration?: number): void {
    const shouldRetire = (gen: number) => minGeneration === undefined || gen < minGeneration;

    if (this.pendingVideoFrame !== null && shouldRetire(this.pendingVideoFrame.generation)) {
      try {
        this.pendingVideoFrame.frame.close();
      } catch {
        // ignore
      }
      this.pendingVideoFrame = null;
    }
    if (this.deferredVideoFrame !== null && shouldRetire(this.deferredVideoFrame.generation)) {
      try {
        this.deferredVideoFrame.frame.close();
      } catch {
        // ignore
      }
      this.deferredVideoFrame = null;
    }
    if (this.pendingVideoFrame === null && this.deferredVideoFrame !== null) {
      this.pendingVideoFrame = this.deferredVideoFrame;
      this.deferredVideoFrame = null;
    }

    const retiredTileAcks: bigint[] = [];
    if (this.pendingSlvfPackets.length > 0) {
      const kept: PendingSlvfPacket[] = [];
      for (const entry of this.pendingSlvfPackets) {
        if (shouldRetire(entry.packet.generation)) {
          retiredTileAcks.push(entry.packet.frameSeq);
        } else {
          kept.push(entry);
        }
      }
      this.pendingSlvfPackets = kept;
    }

    if (
      this.pendingVideoFrame === null &&
      this.deferredVideoFrame === null &&
      this.pendingSlvfPackets.length === 0
    ) {
      this.dirtyDraw = this.needsRedraw;
    }

    if (!this.disposed) {
      for (const seq of retiredTileAcks) {
        this.options.onFramePresented(seq);
      }
    }
  }

  /**
   * Consume presentation metrics since the previous call.
   * Guarantees finite, non-negative numbers (zero NaN/Infinity).
   */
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
      this.presentMsSamples > 0
        ? this.presentMsSum / this.presentMsSamples
        : this.lastPresentMs;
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

  private scheduleDraw(): void {
    if (this.disposed || this.rafId !== null) return;
    this.rafId = window.requestAnimationFrame(this.drawFrame);
  }

  private readonly drawFrame = (): void => {
    this.rafId = null;
    if (this.disposed) {
      this.retireQueuedDraws();
      return;
    }

    const videoItem = this.pendingVideoFrame;
    this.pendingVideoFrame = null;
    if (this.deferredVideoFrame !== null) {
      this.pendingVideoFrame = this.deferredVideoFrame;
      this.deferredVideoFrame = null;
    }

    const gl = this.gl;
    if (!gl || gl.isContextLost() || !this.program || !this.vao || !this.texture) {
      if (videoItem) {
        try {
          videoItem.frame.close();
        } catch {
          // ignore
        }
      }
      if (this.pendingVideoFrame) {
        try {
          this.pendingVideoFrame.frame.close();
        } catch {
          // ignore
        }
        this.pendingVideoFrame = null;
      }
      const lostTiles = this.pendingSlvfPackets;
      this.pendingSlvfPackets = [];
      this.dirtyDraw = false;
      this.needsRedraw = false;
      for (const entry of lostTiles) {
        this.options.onFramePresented(entry.packet.frameSeq);
      }
      return;
    }

    const acks: bigint[] = [];
    let drawnTilePackets: PendingSlvfPacket[] = [];
    let tileDraw: (() => void) | undefined;
    let tileQueuedAtMs: number | null = null;

    if (videoItem !== null) {
      // VideoFrame selected for this tick: drop superseded queued Tile packets without touching
      // the GPU texture while keeping any strictly newer Tile generation for the next rAF.
      if (this.pendingSlvfPackets.length > 0) {
        const keptTiles: PendingSlvfPacket[] = [];
        for (const entry of this.pendingSlvfPackets) {
          if (videoItem.generation > 0 && entry.packet.generation > videoItem.generation) {
            keptTiles.push(entry);
          } else {
            acks.push(entry.packet.frameSeq);
          }
        }
        this.pendingSlvfPackets = keptTiles;
      }
    } else if (this.pendingSlvfPackets.length > 0) {
      drawnTilePackets = this.pendingSlvfPackets;
      this.pendingSlvfPackets = [];
    }

    let dimsChanged = false;
    let didDraw = false;
    try {
      if (videoItem !== null) {
        gl.bindTexture(gl.TEXTURE_2D, this.texture);
        gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
        const sameVideoDims =
          this.textureFromVideo &&
          videoItem.width === this.texWidth &&
          videoItem.height === this.texHeight;
        if (sameVideoDims) {
          gl.texSubImage2D(
            gl.TEXTURE_2D,
            0,
            0,
            0,
            gl.RGBA,
            gl.UNSIGNED_BYTE,
            videoItem.frame
          );
        } else {
          gl.texImage2D(
            gl.TEXTURE_2D,
            0,
            gl.RGBA,
            gl.RGBA,
            gl.UNSIGNED_BYTE,
            videoItem.frame
          );
        }
        if (videoItem.width !== this.texWidth || videoItem.height !== this.texHeight) {
          this.texWidth = videoItem.width;
          this.texHeight = videoItem.height;
          dimsChanged = true;
        }
        if (videoItem.generation > 0) {
          this.generation = videoItem.generation;
        }
        this.textureFromVideo = true;
        this.dirtyDraw = true;
      } else if (drawnTilePackets.length > 0) {
        let latestTileGen = 0;
        for (const entry of drawnTilePackets) {
          if (this.uploadSlvfPacketToTexture(gl, entry.packet)) {
            dimsChanged = true;
          }
          acks.push(entry.packet.frameSeq);
          if (entry.packet.generation > latestTileGen) {
            latestTileGen = entry.packet.generation;
            tileDraw = entry.onDrawn;
          } else if (entry.onDrawn && entry.packet.generation >= latestTileGen) {
            latestTileGen = entry.packet.generation;
            tileDraw = entry.onDrawn;
          }
          tileQueuedAtMs = entry.queuedAtMs;
        }
        this.dirtyDraw = true;
      }

      if ((this.dirtyDraw || this.needsRedraw) && this.texWidth > 0 && this.texHeight > 0) {
        this.dirtyDraw = false;
        this.needsRedraw = false;
        const backingW = this.canvas.width;
        const backingH = this.canvas.height;
        gl.viewport(0, 0, backingW, backingH);
        gl.clear(gl.COLOR_BUFFER_BIT);

        const cssW = this.cssWidth > 0 ? this.cssWidth : backingW / this.dpr;
        const cssH = this.cssHeight > 0 ? this.cssHeight : backingH / this.dpr;
        const rect = computeDisplayRect(
          cssW,
          cssH,
          this.texWidth,
          this.texHeight,
          this.scaleMode,
          this.dpr
        );

        if (rect) {
          const vx = Math.round(rect.x * this.dpr);
          const vw = Math.max(1, Math.round(rect.width * this.dpr));
          const vh = Math.max(1, Math.round(rect.height * this.dpr));
          // WebGL viewport Y=0 is at the bottom of the canvas
          const vy = Math.round(backingH - (rect.y + rect.height) * this.dpr);
          gl.viewport(vx, vy, vw, vh);

          gl.useProgram(this.program);
          gl.activeTexture(gl.TEXTURE0);
          gl.bindTexture(gl.TEXTURE_2D, this.texture);
          gl.bindVertexArray(this.vao);
          gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
          gl.bindVertexArray(null);
          didDraw = true;
        }
      } else {
        this.dirtyDraw = false;
        this.needsRedraw = false;
      }
    } finally {
      if (videoItem) {
        try {
          videoItem.frame.close();
        } catch {
          // ignore
        }
      }
    }

    if (didDraw && (videoItem !== null || drawnTilePackets.length > 0)) {
      this.submittedDrawCount += 1;
      const now = safeNowMs();
      const queuedAt = videoItem ? videoItem.queuedAtMs : tileQueuedAtMs;
      if (queuedAt !== null) {
        const elapsed = Math.max(0, now - queuedAt);
        if (Number.isFinite(elapsed)) {
          this.lastPresentMs = elapsed;
          this.presentMsSum += elapsed;
          this.presentMsSamples += 1;
        }
      }
    }

    if (dimsChanged && this.texWidth > 0 && this.texHeight > 0) {
      this.options.onFrameDimensionsChanged?.(this.texWidth, this.texHeight);
    }

    // Invoke display-metadata onDrawn ONLY for the content actually presented on this rAF.
    if (didDraw) {
      if (videoItem !== null) {
        videoItem.onDrawn?.();
      } else {
        tileDraw?.();
      }
    }

    // Emit WS_ACK independently of display-metadata commits so every dequeued Tile SLVF
    // packet releases its bridge credit without stalling.
    for (const seq of acks) {
      this.options.onFramePresented(seq);
    }

    // If a follow-up VideoFrame or strictly newer Tile generation remains queued, schedule next rAF.
    if (!this.disposed && (this.pendingVideoFrame !== null || this.pendingSlvfPackets.length > 0)) {
      this.dirtyDraw = true;
      this.scheduleDraw();
    }
  };

  private readonly handleContextLost = (ev: Event): void => {
    ev.preventDefault();
    if (this.rafId !== null) {
      window.cancelAnimationFrame(this.rafId);
      this.rafId = null;
    }
    this.needsRedraw = false;
    this.retireQueuedDraws();
    this.options.onContextLost?.();
  };

  private readonly handleContextRestored = (): void => {
    this.needsRedraw = false;
    this.retireQueuedDraws();
    if (this.disposed) return;
    try {
      this.initContext();
      this.options.onContextRestored?.();
    } catch {
      // Context restore failed; caller will recover via reconnect
    }
  };

  dispose(): void {
    this.disposed = true;
    this.needsRedraw = false;
    this.retireQueuedDraws();
    if (this.rafId !== null) {
      window.cancelAnimationFrame(this.rafId);
      this.rafId = null;
    }
    this.canvas.removeEventListener("webglcontextlost", this.handleContextLost, false);
    this.canvas.removeEventListener("webglcontextrestored", this.handleContextRestored, false);

    const gl = this.gl;
    if (gl && !gl.isContextLost()) {
      if (this.texture) gl.deleteTexture(this.texture);
      if (this.vbo) gl.deleteBuffer(this.vbo);
      if (this.vao) gl.deleteVertexArray(this.vao);
      if (this.program) gl.deleteProgram(this.program);
    }
    this.texture = null;
    this.vbo = null;
    this.vao = null;
    this.program = null;
    this.gl = null;
  }
}
