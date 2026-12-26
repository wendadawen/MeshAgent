// 网页标签视口与坐标映射：桌面侧栏始终保持桌面排版避免被缩成移动端微字，触屏窄屏自动启用高分移动排版。

import { useMesh } from "../../state/store";
import type { WebCdpInputEvent } from "../../protocol";
import { detachCdp } from "../../state/workspace";
import { isNarrowViewport } from "../../lib/format";

interface WebViewportSpec {
  width: number;
  height: number;
  dpr: number;
  mobile: boolean;
}

export interface StageFrame {
  base64: string;
  mime: string;
  width: number;
  height: number;
  frameId?: number;
  tabId?: string;
}

export type StageFrameSink = (frame: StageFrame | null) => void;

/** 连续滚轮与指针移动在途背压合并器：同一时刻最多 1 个同类 RPC 在途，积压位移自动累加，杜绝高延迟中继下的输入拥塞。 */
export function createContinuousInputQueue(
  send: (tabId: string, input: WebCdpInputEvent) => Promise<void>,
) {
  type Boundary = Extract<WebCdpInputEvent, { kind: "mouse_down" | "mouse_up" }>;
  type Pointer = Boundary | Extract<WebCdpInputEvent, { kind: "mouse_move" }>;
  let generation = 0;
  let wheelBusy = false;
  let pendingWheel: { tabId: string; x: number; y: number; dx: number; dy: number } | null = null;
  let pointerBusy = false;
  const pointers: { tabId: string; input: Pointer }[] = [];
  let lastSent: { tabId: string; x: number; y: number } | null = null;

  const flushWheel = () => {
    if (wheelBusy || !pendingWheel) return;
    const job = pendingWheel;
    pendingWheel = null;
    if (job.dx === 0 && job.dy === 0) return;
    const gen = generation;
    wheelBusy = true;
    const done = () => {
      if (gen !== generation) return;
      wheelBusy = false;
      flushWheel();
    };
    void send(job.tabId, {
      kind: "wheel",
      x: job.x,
      y: job.y,
      delta_x: job.dx,
      delta_y: job.dy,
    }).then(done, done);
  };

  // 按下、移动和释放共享一条串行通道，只有相邻移动可合并。释放前依据实际发出的位置补齐末次拖动。
  const flushPointer = () => {
    if (pointerBusy) return;
    const job = pointers.shift();
    if (!job) return;
    const { tabId } = job;
    let { input } = job;
    if (
      input.kind === "mouse_up" &&
      lastSent?.tabId === tabId &&
      (input.x !== lastSent.x || input.y !== lastSent.y)
    ) {
      pointers.unshift(job);
      const buttons = input.button === "right" ? 2 : input.button === "middle" ? 4 : 1;
      input = { kind: "mouse_move", x: input.x, y: input.y, buttons };
    }
    const gen = generation;
    pointerBusy = true;
    lastSent = input.kind === "mouse_up" ? null : { tabId, x: input.x, y: input.y };
    const done = () => {
      if (gen !== generation) return;
      pointerBusy = false;
      flushPointer();
    };
    void send(tabId, input).then(done, done);
  };

  const enqueuePointer = (tabId: string, input: Pointer) => {
    const tail = pointers.at(-1);
    if (
      input.kind === "mouse_move" &&
      tail?.tabId === tabId &&
      tail.input.kind === "mouse_move" &&
      tail.input.buttons === input.buttons
    ) {
      pointers.pop();
    }
    pointers.push({ tabId, input });
    flushPointer();
  };

  return {
    pushWheel(tabId: string, x: number, y: number, dx: number, dy: number) {
      if (dx === 0 && dy === 0) return;
      if (pendingWheel && pendingWheel.tabId === tabId) {
        pendingWheel.x = x;
        pendingWheel.y = y;
        pendingWheel.dx += dx;
        pendingWheel.dy += dy;
      } else {
        pendingWheel = { tabId, x, y, dx, dy };
      }
      flushWheel();
    },
    pushMove(tabId: string, x: number, y: number, buttons: number) {
      enqueuePointer(tabId, { kind: "mouse_move", x, y, buttons });
    },
    enqueueBoundary(tabId: string, input: Boundary) {
      enqueuePointer(tabId, input);
    },
    clear() {
      generation += 1;
      wheelBusy = pointerBusy = false;
      pendingWheel = null;
      lastSent = null;
      pointers.length = 0;
    },
  };
}

export interface StageZoomState {
  scale: number;
  tx: number;
  ty: number;
}

export interface WebScopeGuard {
  hubId: string;
  sessionId: string;
  isCurrent: () => boolean;
}

export interface WebAttachMeta {
  pendingTabId: string | null;
  hubId: string | null;
  sessionId: string | null;
  targetId: string | null;
  waitingFrame: string | null;
  resizingTab: string | null;
  lastViewportKey: string;
  lastSyncedUrl: string;
}

export function emptyAttachMeta(): WebAttachMeta {
  return {
    pendingTabId: null,
    hubId: null,
    sessionId: null,
    targetId: null,
    waitingFrame: null,
    resizingTab: null,
    lastViewportKey: "",
    lastSyncedUrl: "",
  };
}

export function clearTimerList(timers: number[]) {
  for (const id of timers) window.clearTimeout(id);
  timers.length = 0;
}

export function scheduleScopedTimer(
  timers: number[],
  scope: WebScopeGuard,
  fn: () => void,
  ms: number,
) {
  const id = window.setTimeout(() => {
    const idx = timers.indexOf(id);
    if (idx >= 0) timers.splice(idx, 1);
    if (scope.isCurrent()) fn();
  }, ms);
  timers.push(id);
}

export const IDENTITY_ZOOM: StageZoomState = { scale: 1, tx: 0, ty: 0 };

export interface TouchGesture {
  tabId: string | null;
  mode: "tap-or-scroll" | "pan" | "pinch" | "pinch-settled";
  startX: number;
  startY: number;
  lastX: number;
  lastY: number;
  moved: boolean;
  pinchDist: number;
  pinchMidX: number;
  pinchMidY: number;
  baseZoom: StageZoomState;
}

function touchDistance(a: Touch, b: Touch): number {
  return Math.hypot(a.clientX - b.clientX, a.clientY - b.clientY);
}

export function startPinchGesture(
  tabId: string | null,
  rect: { left: number; top: number },
  a: Touch,
  b: Touch,
  baseZoom: StageZoomState,
): TouchGesture {
  const midX = (a.clientX + b.clientX) / 2;
  const midY = (a.clientY + b.clientY) / 2;
  return {
    tabId,
    mode: "pinch",
    startX: midX,
    startY: midY,
    lastX: midX,
    lastY: midY,
    moved: true,
    pinchDist: Math.max(10, touchDistance(a, b)),
    pinchMidX: midX - rect.left,
    pinchMidY: midY - rect.top,
    baseZoom: { ...baseZoom },
  };
}

export function startSingleTouchGesture(
  tabId: string | null,
  touch: Touch,
  baseZoom: StageZoomState,
): TouchGesture {
  return {
    tabId,
    mode: baseZoom.scale > 1.02 ? "pan" : "tap-or-scroll",
    startX: touch.clientX,
    startY: touch.clientY,
    lastX: touch.clientX,
    lastY: touch.clientY,
    moved: false,
    pinchDist: 0,
    pinchMidX: 0,
    pinchMidY: 0,
    baseZoom: { ...baseZoom },
  };
}

export function computePinchZoom(
  rect: { left: number; top: number; width: number; height: number },
  gesture: TouchGesture,
  a: Touch,
  b: Touch,
): StageZoomState {
  const curDist = Math.max(10, touchDistance(a, b));
  const midX = (a.clientX + b.clientX) / 2 - rect.left;
  const midY = (a.clientY + b.clientY) / 2 - rect.top;
  const nextScale = Math.max(
    1,
    Math.min(3.5, gesture.baseZoom.scale * (curDist / gesture.pinchDist)),
  );
  const ratio = nextScale / gesture.baseZoom.scale;
  const nextTx = midX - (gesture.pinchMidX - gesture.baseZoom.tx) * ratio;
  const nextTy = midY - (gesture.pinchMidY - gesture.baseZoom.ty) * ratio;
  return clampStageZoom(rect, nextScale, nextTx, nextTy);
}

export function pointerButtonSpec(buttonCode: number): {
  button: "left" | "middle" | "right";
  mask: number;
} {
  if (buttonCode === 2) return { button: "right", mask: 2 };
  if (buttonCode === 1) return { button: "middle", mask: 4 };
  return { button: "left", mask: 1 };
}

export function keyModifierMask(e: {
  altKey: boolean;
  ctrlKey: boolean;
  metaKey: boolean;
  shiftKey: boolean;
}): number {
  return (e.altKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.metaKey ? 4 : 0) | (e.shiftKey ? 8 : 0);
}

export function clearStageCanvas(canvas: HTMLCanvasElement | null) {
  const ctx = canvas?.getContext("2d");
  if (!canvas || !ctx) return;
  ctx.setTransform(1, 0, 0, 1, 0, 0);
  ctx.clearRect(0, 0, canvas.width, canvas.height);
}

export function paintStageCanvas(
  canvas: HTMLCanvasElement,
  img: CanvasImageSource,
  zoom: StageZoomState,
  opts?: { interactive?: boolean; cachedSize?: { width: number; height: number } | null },
): StageZoomState | null {
  const rect =
    opts?.cachedSize && opts.cachedSize.width > 0 && opts.cachedSize.height > 0
      ? opts.cachedSize
      : canvas.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return null;
  const mobile = isNarrowViewport();
  const maxDpr = opts?.interactive || mobile ? 2 : 3;
  const dpr = Math.min(maxDpr, Math.max(1, window.devicePixelRatio || 2));
  const targetW = Math.max(1, Math.round(rect.width * dpr));
  const targetH = Math.max(1, Math.round(rect.height * dpr));
  if (canvas.width !== targetW || canvas.height !== targetH) {
    canvas.width = targetW;
    canvas.height = targetH;
  }
  const ctx = canvas.getContext("2d");
  if (!ctx) return null;
  const clamped = clampStageZoom(rect, zoom.scale, zoom.tx, zoom.ty);
  ctx.setTransform(1, 0, 0, 1, 0, 0);
  ctx.clearRect(0, 0, targetW, targetH);
  ctx.imageSmoothingEnabled = true;
  ctx.imageSmoothingQuality = opts?.interactive ? "low" : mobile ? "medium" : "high";
  ctx.setTransform(
    clamped.scale * dpr,
    0,
    0,
    clamped.scale * dpr,
    clamped.tx * dpr,
    clamped.ty * dpr,
  );
  ctx.drawImage(img, 0, 0, rect.width, rect.height);
  return clamped;
}

export function computeWebViewport(stage: HTMLElement | null, isDesktop: boolean): WebViewportSpec {
  const rect = stage?.getBoundingClientRect();
  const fallbackW = typeof window !== "undefined" ? Math.min(window.innerWidth, 1280) : 1280;
  const fallbackH = typeof window !== "undefined" ? Math.max(480, window.innerHeight - 140) : 800;
  const rawW = rect && rect.width >= 200 ? rect.width : fallbackW;
  const rawH = rect && rect.height >= 200 ? rect.height : fallbackH;
  const width = Math.max(320, Math.min(1920, Math.round(rawW)));
  const height = Math.max(320, Math.min(1600, Math.round(rawH)));
  const dpr =
    typeof window !== "undefined"
      ? Math.min(2, Math.max(1, Math.round(window.devicePixelRatio || 2)))
      : 2;
  // 桌面端即使侧栏宽度 < 640px 也严禁切入 mobile 仿真，否则内部 PC 后台系统会被缩放成极小字号。
  return { width, height, dpr, mobile: !isDesktop && width < 640 };
}

export function viewportKey(vp: WebViewportSpec): string {
  return `${vp.width}x${vp.height}@${vp.dpr}:${vp.mobile ? "m" : "d"}`;
}

export const SPECIAL_CDP_KEYS = new Set([
  "Enter",
  "Backspace",
  "Tab",
  "Escape",
  "Delete",
  "Home",
  "End",
  "PageUp",
  "PageDown",
  "ArrowUp",
  "ArrowDown",
  "ArrowLeft",
  "ArrowRight",
]);

export function isBlankBrowserUrl(url: string): boolean {
  return !url || url === "about:blank" || url.startsWith("chrome://newtab");
}

const HOST_PORT_RE = /^[^/\s:@]+:\d+(?:[/?#]|$)/;
const NON_HTTP_SCHEME_RE =
  /^(?:javascript|data|vbscript|file|blob|about|chrome|edge|view-source|ws|wss|ftp|mailto|tel|sms|intent|filesystem):/i;
const LOOPBACK_RE = /^(?:localhost|127(?:\.\d{1,3}){3}|\[::1\])(?::\d+)?(?:[/?#]|$)/i;
const FORBIDDEN_WEB_URL_CHARS_RE =
  /[\u0000-\u001f\u007f\s\u061c\u200b-\u200f\u202a-\u202e\u2060-\u2069\ufeff]/;
const MAX_WEB_URL_LEN = 2048;

/** 补全并严格校验用户输入地址：仅放行无凭据、无 BiDi/零宽控制符且长度受限的 http(s) URL。 */
export function normalizeWebUrl(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > MAX_WEB_URL_LEN || FORBIDDEN_WEB_URL_CHARS_RE.test(trimmed)) {
    return null;
  }
  let candidate: string;
  if (/^https?:/i.test(trimmed)) {
    if (!/^https?:\/\//i.test(trimmed)) return null;
    candidate = trimmed;
  } else {
    if (NON_HTTP_SCHEME_RE.test(trimmed)) return null;
    const scheme = /^[a-zA-Z][a-zA-Z\d+\-.]*:/.test(trimmed);
    // `localhost:5173` 的冒号是端口，不能当成协议，否则后面的回环分支永远走不到。
    if (scheme && !HOST_PORT_RE.test(trimmed)) return null;
    candidate = LOOPBACK_RE.test(trimmed) ? `http://${trimmed}` : `https://${trimmed}`;
  }
  try {
    const parsed = new URL(candidate);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    if (parsed.username || parsed.password) return null;
    if (!parsed.hostname.replace(/\.$/, "").trim()) return null;
    return candidate;
  } catch {
    return null;
  }
}

const detachQueues = new Map<string, Promise<void>>();

function isHubOnline(hubId: string | null): boolean {
  if (!hubId) return false;
  const s = useMesh.getState();
  return s.hubId === hubId && s.connection.state === "connected";
}

export function enqueueDetachIds(
  ownerHubId: string | null,
  ownerSessionId: string | null,
  ids: string[],
): Promise<void> {
  if (!ownerHubId || !ownerSessionId) return Promise.resolve();
  const key = `${ownerHubId}\0${ownerSessionId}`;
  const prev = detachQueues.get(key) ?? null;
  if (!isHubOnline(ownerHubId) || ids.length === 0) return prev ?? Promise.resolve();
  const run = async () => {
    for (const id of ids) {
      if (!isHubOnline(ownerHubId)) break;
      await detachCdp(id).catch(() => undefined);
    }
  };
  const next = prev ? prev.then(run) : run();
  const settled = next
    .catch(() => undefined)
    .finally(() => {
      if (detachQueues.get(key) === settled) detachQueues.delete(key);
    });
  detachQueues.set(key, settled);
  return settled;
}

/** 同源且路径匹配才算已抵达导航目标，防止 `https://example.com.evil.com` 同前缀欺骗提前解锁地址栏。 */
export function matchesNavGoalUrl(actualUrl: string, goalUrl: string): boolean {
  if (actualUrl === goalUrl) return true;
  try {
    const actual = new URL(actualUrl);
    const goal = new URL(goalUrl);
    if (actual.origin !== goal.origin) return false;
    if (actual.pathname === goal.pathname) return true;
    const prefix = goal.pathname.endsWith("/") ? goal.pathname : `${goal.pathname}/`;
    return actual.pathname.startsWith(prefix);
  } catch {
    return false;
  }
}

export function matchesWebTabEvent(
  eventSessionId: string | null,
  eventTabId: string,
  sessionId: string,
  rootOwnerId: string,
  attachedTabId: string | null,
  pendingTabId: string | null,
): boolean {
  if (eventSessionId && eventSessionId !== sessionId && eventSessionId !== rootOwnerId) {
    return false;
  }
  return eventTabId === attachedTabId || eventTabId === pendingTabId;
}

export function mimeForFrame(base64: string): string {
  return base64.startsWith("iVBOR")
    ? "image/png"
    : base64.startsWith("UklGR")
      ? "image/webp"
      : "image/jpeg";
}

export function clampStageZoom(
  rect: { width: number; height: number },
  scale: number,
  tx: number,
  ty: number,
): StageZoomState {
  if (!Number.isFinite(scale) || scale <= 1.01) {
    return { scale: 1, tx: 0, ty: 0 };
  }
  const s = Math.max(1, Math.min(3.5, scale));
  const rw = Number.isFinite(rect.width) ? Math.max(0, rect.width) : 0;
  const rh = Number.isFinite(rect.height) ? Math.max(0, rect.height) : 0;
  const minTx = rw * (1 - s);
  const minTy = rh * (1 - s);
  const safeTx = Number.isFinite(tx) ? tx : 0;
  const safeTy = Number.isFinite(ty) ? ty : 0;
  return {
    scale: s,
    tx: Math.max(minTx, Math.min(0, safeTx)),
    ty: Math.max(minTy, Math.min(0, safeTy)),
  };
}

export function mapStagePoint(
  el: HTMLElement,
  clientX: number,
  clientY: number,
  frameSize: { width: number; height: number },
  zoom: StageZoomState = { scale: 1, tx: 0, ty: 0 },
): { x: number; y: number } | null {
  const rect = el.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return null;
  const scale = Number.isFinite(zoom.scale) && zoom.scale > 0 ? zoom.scale : 1;
  const tx = Number.isFinite(zoom.tx) ? zoom.tx : 0;
  const ty = Number.isFinite(zoom.ty) ? zoom.ty : 0;
  const fw = Number.isFinite(frameSize.width) && frameSize.width > 0 ? frameSize.width : 0;
  const fh = Number.isFinite(frameSize.height) && frameSize.height > 0 ? frameSize.height : 0;
  if (fw <= 0 || fh <= 0) return null;
  const localX = (clientX - rect.left - tx) / scale;
  const localY = (clientY - rect.top - ty) / scale;
  if (!Number.isFinite(localX) || !Number.isFinite(localY)) return null;
  const clampedX = Math.max(0, Math.min(rect.width, localX));
  const clampedY = Math.max(0, Math.min(rect.height, localY));
  return {
    x: Math.round((clampedX / rect.width) * fw),
    y: Math.round((clampedY / rect.height) * fh),
  };
}
