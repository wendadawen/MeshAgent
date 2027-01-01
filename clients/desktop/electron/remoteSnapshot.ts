// 移动端/远端只读查看桌面端浏览器画面的按会话隔离抓帧器：
// 零焦点抢占、纯 TS JPEG 帧头解析免全帧 RGBA 解码直透原始 Base64、按 targetId 复用带空闲回收的回环 CDP WS。

import { nativeImage, type NativeImage } from "electron";
import { WebSocket } from "ws";
import type { BrowserTabManager, RemoteSessionTab } from "./browserManager.js";
import { isRecord, rawDataToUtf8 } from "./cdpHelpers.js";
import { parseJpegDimensions } from "./mainHelpers.js";

export { parseJpegDimensions };

const DEFAULT_MAX_WIDTH = 960;
const MIN_MAX_WIDTH = 320;
const MAX_MAX_WIDTH = 1280;

const DEFAULT_QUALITY = 65;
const MIN_QUALITY = 30;
const MAX_QUALITY = 85;
const FALLBACK_QUALITY = 45;

const MAX_FRAME_BYTES = 384 * 1024;
const MAX_SNAPSHOT_WS_PAYLOAD = 4 * 1024 * 1024;
const TOTAL_SNAPSHOT_TIMEOUT_MS = 3500;
const CDP_CAPTURE_TIMEOUT_MS = 2000;
const CDP_POOL_IDLE_MS = 15_000;
const JPEG_HEADER_BASE64_PREFIX_CHARS = 88 * 1024; // ~66 KiB 解码前缀，足以覆盖含 EXIF/ICC 的 SOF0/SOF2 帧头

const inFlightSnapshots = new Map<string, Promise<RemoteSnapshotPayload>>();

export interface RemoteSnapshotTab {
  crashed: boolean;
  id: string;
  title: string;
  url: string;
  active: boolean;
}

export interface RemoteSnapshotPayload {
  available: boolean;
  tabs: RemoteSnapshotTab[];
  active_tab_id: string | null;
  title: string;
  url: string;
  mime_type: string;
  image_base64: string;
  width: number;
  height: number;
  captured_at: number;
}

interface EncodedFrame {
  base64: string;
  width: number;
  height: number;
}

function estimateBase64Bytes(b64: string): number {
  const len = b64.length;
  if (len === 0) return 0;
  let padding = 0;
  if (b64.endsWith("==")) padding = 2;
  else if (b64.endsWith("=")) padding = 1;
  return Math.floor((len * 3) / 4) - padding;
}

function clampInt(
  raw: number | undefined,
  min: number,
  max: number,
  fallback: number,
): number {
  if (typeof raw !== "number" || !Number.isFinite(raw)) return fallback;
  return Math.max(min, Math.min(max, Math.round(raw)));
}

interface PendingCdpCapture {
  resolve: (data: string | null) => void;
  timer: ReturnType<typeof setTimeout>;
}

class PooledCdpPageConn {
  private readonly ws: WebSocket;
  private readonly pending = new Map<number, PendingCdpCapture>();
  private readonly openWaiters: Array<(ok: boolean) => void> = [];
  private nextId = 1;
  private ready = false;
  private closed = false;
  private idleTimer: ReturnType<typeof setTimeout> | null = null;

  constructor(
    wsUrl: string,
    private readonly onEvict: () => void,
  ) {
    this.ws = new WebSocket(wsUrl, { maxPayload: MAX_SNAPSHOT_WS_PAYLOAD });
    this.ws.once("open", () => {
      if (this.closed) return;
      this.ready = true;
      for (const w of this.openWaiters.splice(0)) w(true);
      this.bumpIdleTimer();
    });
    this.ws.on("message", (data, isBinary) => {
      if (isBinary) {
        this.destroy();
        return;
      }
      try {
        const parsed: unknown = JSON.parse(rawDataToUtf8(data));
        if (!isRecord(parsed) || typeof parsed.id !== "number") return;
        const entry = this.pending.get(parsed.id);
        if (!entry) return;
        this.pending.delete(parsed.id);
        clearTimeout(entry.timer);
        const result = parsed.result;
        const b64 =
          isRecord(result) &&
          typeof result.data === "string" &&
          result.data.length > 0
            ? result.data
            : null;
        entry.resolve(b64);
        this.bumpIdleTimer();
      } catch {
        // ignore malformed frame
      }
    });
    this.ws.once("error", () => this.destroy());
    this.ws.once("close", () => this.destroy());
  }

  private bumpIdleTimer(): void {
    if (this.idleTimer !== null) clearTimeout(this.idleTimer);
    if (this.closed || this.pending.size > 0) return;
    this.idleTimer = setTimeout(() => this.destroy(), CDP_POOL_IDLE_MS);
    this.idleTimer.unref?.();
  }

  isUsable(): boolean {
    return (
      !this.closed &&
      (this.ws.readyState === WebSocket.OPEN ||
        this.ws.readyState === WebSocket.CONNECTING)
    );
  }

  destroy(): void {
    if (this.closed) return;
    this.closed = true;
    if (this.idleTimer !== null) {
      clearTimeout(this.idleTimer);
      this.idleTimer = null;
    }
    this.onEvict();
    for (const w of this.openWaiters.splice(0)) w(false);
    for (const entry of this.pending.values()) {
      clearTimeout(entry.timer);
      entry.resolve(null);
    }
    this.pending.clear();
    try {
      this.ws.terminate();
    } catch {
      // ignore
    }
  }

  async capture(quality: number, timeoutMs: number): Promise<string | null> {
    if (this.closed || timeoutMs <= 0) return null;
    if (this.idleTimer !== null) {
      clearTimeout(this.idleTimer);
      this.idleTimer = null;
    }
    const deadline = Date.now() + timeoutMs;
    if (!this.ready) {
      const opened = await new Promise<boolean>((resolve) => {
        const timer = setTimeout(() => resolve(false), timeoutMs);
        this.openWaiters.push((ok) => {
          clearTimeout(timer);
          resolve(ok);
        });
      });
      if (!opened || this.closed) return null;
    }
    const remain = deadline - Date.now();
    if (remain <= 0 || this.ws.readyState !== WebSocket.OPEN) return null;
    const id = this.nextId++;
    return new Promise<string | null>((resolve) => {
      const timer = setTimeout(() => {
        if (!this.pending.delete(id)) return;
        resolve(null);
        this.bumpIdleTimer();
      }, remain);
      this.pending.set(id, { resolve, timer });
      try {
        this.ws.send(
          JSON.stringify({
            id,
            method: "Page.captureScreenshot",
            params: { format: "jpeg", quality, fromSurface: true },
          }),
        );
      } catch {
        this.pending.delete(id);
        clearTimeout(timer);
        this.destroy();
        resolve(null);
      }
    });
  }
}

const cdpPagePool = new Map<string, PooledCdpPageConn>();

export function closeSnapshotCdpPool(): void {
  for (const conn of Array.from(cdpPagePool.values())) {
    conn.destroy();
  }
  cdpPagePool.clear();
}

/** 优先经复用的本机回环 CDP 单页通道抓取 JPEG Base64（不发 Page.bringToFront，零焦点干扰）。 */
function captureViaCdp(
  upstreamPort: number,
  targetId: string,
  quality: number,
  timeoutMs: number,
): Promise<string | null> {
  if (timeoutMs <= 0) return Promise.resolve(null);
  const key = `${upstreamPort}\0${targetId}`;
  let conn = cdpPagePool.get(key);
  if (!conn || !conn.isUsable()) {
    conn?.destroy();
    const wsUrl = `ws://127.0.0.1:${upstreamPort}/devtools/page/${encodeURIComponent(targetId)}`;
    conn = new PooledCdpPageConn(wsUrl, () => {
      if (cdpPagePool.get(key) === conn) cdpPagePool.delete(key);
    });
    cdpPagePool.set(key, conn);
  }
  return conn.capture(quality, timeoutMs);
}

/** 兜底直接调用 Electron WebContents.capturePage()（带剩余预算超时与 render-process-gone 监听）。 */
async function captureViaWebContents(
  tab: RemoteSessionTab,
  timeoutMs: number,
): Promise<NativeImage | null> {
  const wc = tab.webContents;
  if (timeoutMs <= 0 || wc.isDestroyed() || wc.isCrashed()) return null;
  let timer: ReturnType<typeof setTimeout> | null = null;
  const onGone = () => finishAbort();
  let finishAbort: () => void = () => undefined;
  const abortPromise = new Promise<null>((resolve) => {
    finishAbort = () => resolve(null);
    timer = setTimeout(() => resolve(null), timeoutMs);
    wc.once("render-process-gone", onGone);
  });
  try {
    const image = await Promise.race<NativeImage | null>([
      wc.capturePage().catch(() => null),
      abortPromise,
    ]);
    if (!image || image.isEmpty()) return null;
    return image;
  } catch {
    return null;
  } finally {
    if (timer !== null) clearTimeout(timer);
    if (!wc.isDestroyed()) {
      wc.removeListener("render-process-gone", onGone);
    }
  }
}

/** 将 NativeImage 按最大宽度等比缩放并压缩为 ≤ 384 KiB 的有界 JPEG。 */
function encodeBoundedJpeg(
  source: NativeImage,
  maxWidth: number,
  quality: number,
): EncodedFrame | null {
  if (source.isEmpty()) return null;
  let image = source;
  let size = image.getSize();
  if (size.width <= 0 || size.height <= 0) return null;

  if (size.width > maxWidth) {
    image = image.resize({ width: maxWidth, quality: "good" });
    size = image.getSize();
    if (size.width <= 0 || size.height <= 0) return null;
  }

  let jpeg = image.toJPEG(quality);
  if (jpeg.length > MAX_FRAME_BYTES) {
    jpeg = image.toJPEG(Math.min(quality, FALLBACK_QUALITY));
  }
  if (jpeg.length > MAX_FRAME_BYTES && size.width > MIN_MAX_WIDTH) {
    const scale = Math.sqrt(MAX_FRAME_BYTES / jpeg.length) * 0.92;
    const nextWidth = Math.max(MIN_MAX_WIDTH, Math.floor(size.width * scale));
    if (nextWidth < size.width) {
      image = image.resize({ width: nextWidth, quality: "good" });
      size = image.getSize();
      jpeg = image.toJPEG(Math.min(quality, FALLBACK_QUALITY));
    }
  }
  if (jpeg.length === 0 || jpeg.length > MAX_FRAME_BYTES) return null;

  return {
    base64: jpeg.toString("base64"),
    width: size.width,
    height: size.height,
  };
}

/** 从 CDP JPEG 原始 Base64 构造有界帧：通过 SOF0/SOF2 帧头直读宽高，尺寸与体积合规时直接透传原始 Base64。 */
function processCdpBase64(
  rawBase64: string,
  maxWidth: number,
  quality: number,
): EncodedFrame | null {
  const byteLen = estimateBase64Bytes(rawBase64);
  if (byteLen > 0 && byteLen <= MAX_FRAME_BYTES) {
    const prefixLen = Math.min(rawBase64.length, JPEG_HEADER_BASE64_PREFIX_CHARS);
    const alignedPrefix = prefixLen - (prefixLen % 4);
    const headerBuf = Buffer.from(
      alignedPrefix > 0 ? rawBase64.slice(0, alignedPrefix) : rawBase64,
      "base64",
    );
    const dims = parseJpegDimensions(headerBuf);
    if (dims && dims.width <= maxWidth) {
      return { base64: rawBase64, width: dims.width, height: dims.height };
    }
  }
  const rawBuf = Buffer.from(rawBase64, "base64");
  const dims = parseJpegDimensions(rawBuf);
  if (dims && dims.width <= maxWidth && rawBuf.length <= MAX_FRAME_BYTES) {
    return { base64: rawBase64, width: dims.width, height: dims.height };
  }
  const image = nativeImage.createFromBuffer(rawBuf);
  if (image.isEmpty()) return null;
  const size = image.getSize();
  if (size.width <= 0 || size.height <= 0) return null;
  if (size.width <= maxWidth && rawBuf.length <= MAX_FRAME_BYTES) {
    return { base64: rawBase64, width: size.width, height: size.height };
  }
  return encodeBoundedJpeg(image, maxWidth, quality);
}

/**
 * 抓取指定会话（顶层 `ownerId`）归属的浏览器网页实时快照。
 * 严禁越权访问其他会话或主窗口画面；若目标 `tabId` 不在当前会话中，自动回落本会话激活标签。
 */
export async function captureSessionSnapshot(
  tabManager: BrowserTabManager,
  upstreamPort: number,
  ownerId: string,
  tabId?: string,
  maxWidth?: number,
  quality?: number,
): Promise<RemoteSnapshotPayload> {
  const clampedMaxWidth = clampInt(
    maxWidth,
    MIN_MAX_WIDTH,
    MAX_MAX_WIDTH,
    DEFAULT_MAX_WIDTH,
  );
  const clampedQuality = clampInt(
    quality,
    MIN_QUALITY,
    MAX_QUALITY,
    DEFAULT_QUALITY,
  );

  const sessionTabs = tabManager.getSessionTabsForRemote(ownerId);
  const tabs: RemoteSnapshotTab[] = sessionTabs.map((t) => ({
    id: t.id,
    title: t.title,
    url: t.url,
    active: t.active,
    crashed: t.crashed,
  }));

  if (sessionTabs.length === 0) {
    return {
      available: true,
      tabs: [],
      active_tab_id: null,
      title: "",
      url: "",
      mime_type: "image/jpeg",
      image_base64: "",
      width: 0,
      height: 0,
      captured_at: Date.now(),
    };
  }

  const trimmedTabId = tabId?.trim();
  const target =
    (trimmedTabId ? sessionTabs.find((t) => t.id === trimmedTabId) : undefined) ??
    sessionTabs.find((t) => t.active) ??
    sessionTabs[0]!;

  const flightKey = `${ownerId}\0${target.id}\0${clampedMaxWidth}\0${clampedQuality}`;
  const existing = inFlightSnapshots.get(flightKey);
  if (existing) return existing;

  const finish = !target.crashed && target.targetId ? tabManager.beginCommand(target.targetId, "Page.captureScreenshot") : undefined;
  const task = (async (): Promise<RemoteSnapshotPayload> => {
    const deadline = Date.now() + TOTAL_SNAPSHOT_TIMEOUT_MS;
    let frame: EncodedFrame | null = null;
    if (!target.crashed && target.targetId) {
      const cdpBudget = Math.min(CDP_CAPTURE_TIMEOUT_MS, deadline - Date.now());
      const cdpBase64 = await captureViaCdp(
        upstreamPort,
        target.targetId,
        clampedQuality,
        cdpBudget,
      );
      if (cdpBase64) {
        frame = processCdpBase64(cdpBase64, clampedMaxWidth, clampedQuality);
      }
    }

    if (!frame && !target.crashed) {
      const fallbackBudget = deadline - Date.now();
      const fallbackImg = await captureViaWebContents(target, fallbackBudget);
      if (fallbackImg) {
        frame = encodeBoundedJpeg(fallbackImg, clampedMaxWidth, clampedQuality);
      }
    }

    return {
      available: true,
      tabs,
      active_tab_id: target.id,
      title: target.title,
      url: target.url,
      mime_type: "image/jpeg",
      image_base64: frame?.base64 ?? "",
      width: frame?.width ?? 0,
      height: frame?.height ?? 0,
      captured_at: Date.now(),
    };
  })();

  const wc = target.webContents;
  const onGone = () => {
    cdpPagePool.get(`${upstreamPort}\0${target.targetId}`)?.destroy();
    if (inFlightSnapshots.get(flightKey) === task) inFlightSnapshots.delete(flightKey);
  };
  wc.once("render-process-gone", onGone);
  inFlightSnapshots.set(flightKey, task);
  try {
    return await task;
  } finally {
    finish?.();
    wc.off("render-process-gone", onGone);
    if (inFlightSnapshots.get(flightKey) === task) {
      inFlightSnapshots.delete(flightKey);
    }
  }
}
