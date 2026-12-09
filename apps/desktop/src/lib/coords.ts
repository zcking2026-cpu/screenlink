/**
 * Viewport rectangle calculation and pointer coordinate mapping for Fit & 1:1 scaling.
 *
 * Strictly guards against zero-sized canvases, zero-sized framebuffers, non-finite inputs,
 * and letterbox/pillarbox black bars so normalized coordinates never produce NaN or Infinity.
 */

export type ScaleMode = "fit" | "actual";

export interface DisplayRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface ClientRectLike {
  left: number;
  top: number;
  width: number;
  height: number;
}

export interface NormalizedPoint {
  nx: number;
  ny: number;
  insideVideo: boolean;
}

export interface MapPointOptions {
  /** If false, clicks inside black letterbox/pillarbox bars return null. Defaults to true. */
  clampLetterbox?: boolean;
  /** Device pixel ratio used in "actual" (1:1) mode. Defaults to 1. */
  devicePixelRatio?: number;
}

function clamp01(value: number): number {
  if (value <= 0) return 0;
  if (value >= 1) return 1;
  return value;
}

function isPositiveFinite(n: number): boolean {
  return Number.isFinite(n) && n > 0;
}

/**
 * Compute the rendered video rectangle inside a container of `(containerWidth, containerHeight)`
 * CSS pixels for a remote framebuffer of `(frameWidth, frameHeight)` pixels.
 */
export function computeDisplayRect(
  containerWidth: number,
  containerHeight: number,
  frameWidth: number,
  frameHeight: number,
  scaleMode: ScaleMode,
  devicePixelRatio = 1
): DisplayRect | null {
  if (
    !isPositiveFinite(containerWidth) ||
    !isPositiveFinite(containerHeight) ||
    !isPositiveFinite(frameWidth) ||
    !isPositiveFinite(frameHeight)
  ) {
    return null;
  }

  if (scaleMode === "actual") {
    const safeDpr = isPositiveFinite(devicePixelRatio) ? devicePixelRatio : 1;
    const width = frameWidth / safeDpr;
    const height = frameHeight / safeDpr;
    const x = width < containerWidth ? (containerWidth - width) / 2 : 0;
    const y = height < containerHeight ? (containerHeight - height) / 2 : 0;
    return { x, y, width, height };
  }

  // Fit mode: preserve aspect ratio centered inside container
  const frameAspect = frameWidth / frameHeight;
  const containerAspect = containerWidth / containerHeight;

  let width: number;
  let height: number;
  if (frameAspect > containerAspect) {
    // Letterbox (bars top and bottom)
    width = containerWidth;
    height = containerWidth / frameAspect;
  } else {
    // Pillarbox (bars left and right)
    height = containerHeight;
    width = containerHeight * frameAspect;
  }

  const x = (containerWidth - width) / 2;
  const y = (containerHeight - height) / 2;
  return { x, y, width, height };
}

/**
 * Map a DOM PointerEvent/MouseEvent `(clientX, clientY)` into normalized remote display
 * coordinates `(nx, ny)` in `[0.0, 1.0]`.
 *
 * Returns `null` when canvas or framebuffer dimensions are invalid/zero, inputs are non-finite,
 * or the pointer falls in a letterbox bar with `clampLetterbox: false`.
 */
export function mapClientPointToRemote(
  clientX: number,
  clientY: number,
  canvasRect: ClientRectLike,
  frameWidth: number,
  frameHeight: number,
  scaleMode: ScaleMode,
  options?: MapPointOptions
): NormalizedPoint | null {
  if (
    !Number.isFinite(clientX) ||
    !Number.isFinite(clientY) ||
    !Number.isFinite(canvasRect.left) ||
    !Number.isFinite(canvasRect.top)
  ) {
    return null;
  }

  const displayRect = computeDisplayRect(
    canvasRect.width,
    canvasRect.height,
    frameWidth,
    frameHeight,
    scaleMode,
    options?.devicePixelRatio ?? 1
  );
  if (!displayRect || !isPositiveFinite(displayRect.width) || !isPositiveFinite(displayRect.height)) {
    return null;
  }

  const localX = clientX - canvasRect.left;
  const localY = clientY - canvasRect.top;

  const insideVideo =
    localX >= displayRect.x &&
    localX <= displayRect.x + displayRect.width &&
    localY >= displayRect.y &&
    localY <= displayRect.y + displayRect.height;

  const clampLetterbox = options?.clampLetterbox ?? true;
  if (!insideVideo && !clampLetterbox) {
    return null;
  }

  const nx = clamp01((localX - displayRect.x) / displayRect.width);
  const ny = clamp01((localY - displayRect.y) / displayRect.height);

  if (!Number.isFinite(nx) || !Number.isFinite(ny)) {
    return null;
  }

  return { nx, ny, insideVideo };
}
