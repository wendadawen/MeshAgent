// 移动端/远端只读查看桌面端浏览器画面的按会话隔离抓帧器：
// 零焦点抢占（不发 Page.bringToFront，不切换主界面标签）、支持隐藏/非激活标签抓取、有界 JPEG 压缩。

import { nativeImage, type NativeImage } from "electron";
import { WebSocket } from "ws";
import type { BrowserTabManager, RemoteSessionTab } from "./browserManager.js";
import { isRecord, rawDataToUtf8 } from "./cdpHelpers.js";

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

const inFlightSnapshots = new Map<string, Promise<RemoteSnapshotPayload>>();

export interface RemoteSnapshotTab {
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

function clampInt(
  raw: number | undefined,
  min: number,
  max: number,
  fallback: number,
): number {
  if (typeof raw !== "number" || !Number.isFinite(raw)) return fallback;
  return Math.max(min, Math.min(max, Math.round(raw)));
}

/** 优先经本机回环 CDP 单页通道抓取 JPEG（不发 Page.bringToFront，兼容隐藏标签且零焦点干扰）。 */
function captureViaCdp(
  upstreamPort: number,
  targetId: string,
  quality: number,
  timeoutMs: number,
): Promise<Buffer | null> {
  if (timeoutMs <= 0) return Promise.resolve(null);
  return new Promise<Buffer | null>((resolve) => {
    const wsUrl = `ws://127.0.0.1:${upstreamPort}/devtools/page/${encodeURIComponent(targetId)}`;
    const ws = new WebSocket(wsUrl, { maxPayload: MAX_SNAPSHOT_WS_PAYLOAD });
    let settled = false;

    const finish = (buf: Buffer | null) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      try {
        ws.terminate();
      } catch {
        // 忽略关闭异常
      }
      resolve(buf);
    };

    const timer = setTimeout(() => finish(null), timeoutMs);

    ws.once("open", () => {
      try {
        ws.send(
          JSON.stringify({
            id: 1,
            method: "Page.captureScreenshot",
            params: {
              format: "jpeg",
              quality,
              fromSurface: true,
            },
          }),
        );
      } catch {
        finish(null);
      }
    });

    ws.on("message", (data, isBinary) => {
      if (isBinary) {
        finish(null);
        return;
      }
      try {
        const parsed: unknown = JSON.parse(rawDataToUtf8(data));
        if (!isRecord(parsed) || parsed.id !== 1) return;
        const result = parsed.result;
        if (isRecord(result) && typeof result.data === "string" && result.data.length > 0) {
          finish(Buffer.from(result.data, "base64"));
        } else {
          finish(null);
        }
      } catch {
        finish(null);
      }
    });

    ws.once("error", () => finish(null));
    ws.once("close", () => finish(null));
  });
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
    const lowerQuality = Math.min(quality, FALLBACK_QUALITY);
    jpeg = image.toJPEG(lowerQuality);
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

/** 从 CDP JPEG 原始字节构造有界帧：尺寸和体积均合规时免二次重编码。 */
function processCdpBuffer(
  rawBuf: Buffer,
  maxWidth: number,
  quality: number,
): EncodedFrame | null {
  const image = nativeImage.createFromBuffer(rawBuf);
  if (image.isEmpty()) return null;
  const size = image.getSize();
  if (size.width <= 0 || size.height <= 0) return null;
  if (size.width <= maxWidth && rawBuf.length <= MAX_FRAME_BYTES) {
    return {
      base64: rawBuf.toString("base64"),
      width: size.width,
      height: size.height,
    };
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
  const clampedMaxWidth = clampInt(maxWidth, MIN_MAX_WIDTH, MAX_MAX_WIDTH, DEFAULT_MAX_WIDTH);
  const clampedQuality = clampInt(quality, MIN_QUALITY, MAX_QUALITY, DEFAULT_QUALITY);

  const sessionTabs = tabManager.getSessionTabsForRemote(ownerId);
  const tabs: RemoteSnapshotTab[] = sessionTabs.map((t) => ({
    id: t.id,
    title: t.title,
    url: t.url,
    active: t.active,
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
    sessionTabs[0];

  const flightKey = `${ownerId}\0${target.id}\0${clampedMaxWidth}\0${clampedQuality}`;
  const existing = inFlightSnapshots.get(flightKey);
  if (existing) return existing;

  const task = (async (): Promise<RemoteSnapshotPayload> => {
    const deadline = Date.now() + TOTAL_SNAPSHOT_TIMEOUT_MS;
    let frame: EncodedFrame | null = null;
    if (target.targetId) {
      const cdpBudget = Math.min(CDP_CAPTURE_TIMEOUT_MS, deadline - Date.now());
      const cdpBuf = await captureViaCdp(upstreamPort, target.targetId, clampedQuality, cdpBudget);
      if (cdpBuf) {
        frame = processCdpBuffer(cdpBuf, clampedMaxWidth, clampedQuality);
      }
    }

    if (!frame) {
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

  inFlightSnapshots.set(flightKey, task);
  try {
    return await task;
  } finally {
    if (inFlightSnapshots.get(flightKey) === task) {
      inFlightSnapshots.delete(flightKey);
    }
  }
}
