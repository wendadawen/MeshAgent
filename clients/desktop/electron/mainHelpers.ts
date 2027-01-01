// Electron 主进程纯辅助函数（零运行时 Electron 依赖，可直接由 Node 单测覆盖）。

import fs from "node:fs";
import { APP_SCHEME, hasCtrlOrOuterWs, isAllowedMainUrl } from "./ipcPolicy.js";
import type { DesktopBrowserBounds } from "./types.js";

export const PREVIEW_SCHEME = "meshpreview";
export const FRAME_CHAIN_TRUNCATED_SENTINEL = "mesh-frame-chain-truncated://";

export const MIME_BY_EXT: Record<string, string> = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".jpg": "image/jpeg",
  ".jpeg": "image/jpeg",
  ".webp": "image/webp",
  ".ico": "image/x-icon",
  ".woff": "font/woff",
  ".woff2": "font/woff2",
  ".ttf": "font/ttf",
  ".json": "application/json; charset=utf-8",
  ".wasm": "application/wasm",
};

const MAX_COORD_ABS = 32_768;
const MAX_DIMENSION = 32_768;

function isPreviewUrl(raw: string): boolean {
  if (hasCtrlOrOuterWs(raw)) return false;
  try {
    const parsed = new URL(raw);
    return (
      parsed.protocol === `${PREVIEW_SCHEME}:` &&
      parsed.hostname.toLowerCase() === "localhost" &&
      !parsed.port &&
      !parsed.username &&
      !parsed.password
    );
  } catch {
    return false;
  }
}

function isAllowedMainAppBlob(raw: string, devUrl: string | null): boolean {
  if (hasCtrlOrOuterWs(raw) || !raw.startsWith("blob:")) return false;
  if (raw.startsWith(`blob:${APP_SCHEME}://app/`)) return true;
  if (devUrl) {
    try {
      const devOrigin = new URL(devUrl).origin;
      if (devOrigin === "null") return false;
      return raw.startsWith(`blob:${devOrigin}/`);
    } catch {
      return false;
    }
  }
  return false;
}

/**
 * 校验主窗口内嵌子框架导航目标（基于完整祖先帧 URL 链）：
 * - 任一祖先为 meshpreview:// 或非主应用源时，一律拒绝跳往 blob:、主应用或 about:blank/srcdoc 逃逸；
 * - 仅放行主应用同源前缀的 blob:，拒绝跨源与不透明 blob:null/。
 */
export function isAllowedMainSubframeUrl(
  raw: string,
  devUrl: string | null,
  ancestorFrameUrls: readonly (string | null | undefined)[] = [],
): boolean {
  if (hasCtrlOrOuterWs(raw)) return false;
  const nonEmpty = ancestorFrameUrls.filter(
    (u): u is string => typeof u === "string" && u.length > 0,
  );
  if (nonEmpty.includes(FRAME_CHAIN_TRUNCATED_SENTINEL)) return false;
  const hasPreviewAncestor = nonEmpty.some(isPreviewUrl);
  const hasBlobAncestor = nonEmpty.some((u) => u.startsWith("blob:"));
  const hasUntrustedAncestor = nonEmpty.some(
    (u) =>
      u !== "about:blank" &&
      u !== "about:srcdoc" &&
      !isPreviewUrl(u) &&
      !isAllowedMainUrl(u, devUrl) &&
      !isAllowedMainAppBlob(u, devUrl),
  );
  const hasMainAppAncestor = nonEmpty.some(
    (u) => u !== "about:blank" && isAllowedMainUrl(u, devUrl),
  );
  if (isPreviewUrl(raw)) return hasMainAppAncestor && !hasUntrustedAncestor;
  if (hasPreviewAncestor || hasBlobAncestor || hasUntrustedAncestor) {
    return false;
  }
  if (raw === "about:blank" || raw === "about:srcdoc") {
    return hasMainAppAncestor;
  }
  if (raw.startsWith("blob:")) {
    return hasMainAppAncestor && isAllowedMainAppBlob(raw, devUrl);
  }
  return hasMainAppAncestor && isAllowedMainUrl(raw, devUrl);
}

export function isValidSessionId(
  value: unknown,
): value is string | null | undefined {
  return value === undefined || value === null || typeof value === "string";
}

export function isValidBrowserBounds(
  value: unknown,
): value is DesktopBrowserBounds {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    return false;
  }
  const r = value as Record<string, unknown>;
  return (
    typeof r.x === "number" &&
    Number.isFinite(r.x) &&
    r.x >= -MAX_COORD_ABS &&
    r.x <= MAX_COORD_ABS &&
    typeof r.y === "number" &&
    Number.isFinite(r.y) &&
    r.y >= -MAX_COORD_ABS &&
    r.y <= MAX_COORD_ABS &&
    typeof r.width === "number" &&
    Number.isFinite(r.width) &&
    r.width > 0 &&
    r.width <= MAX_DIMENSION &&
    typeof r.height === "number" &&
    Number.isFinite(r.height) &&
    r.height > 0 &&
    r.height <= MAX_DIMENSION
  );
}

/** 纯 TS 解析 JPEG SOF0/SOF1/SOF2/SOF3 帧头宽高，免去全帧 RGBA 解码。 */
export function parseJpegDimensions(
  buf: Buffer,
): { width: number; height: number } | null {
  if (buf.length < 4 || buf[0] !== 0xff || buf[1] !== 0xd8) return null;
  let i = 2;
  while (i + 1 < buf.length) {
    if (buf[i] !== 0xff) return null;
    while (i < buf.length && buf[i] === 0xff) i += 1;
    if (i >= buf.length) return null;
    const marker = buf[i]!;
    i += 1;
    if (marker === 0xd9 || marker === 0xda) return null;
    if (marker === 0x01 || (marker >= 0xd0 && marker <= 0xd7)) continue;
    if (i + 2 > buf.length) return null;
    const segLen = buf.readUInt16BE(i);
    if (segLen < 2 || i + segLen > buf.length) return null;
    if (
      (marker === 0xc0 ||
        marker === 0xc1 ||
        marker === 0xc2 ||
        marker === 0xc3) &&
      segLen >= 7
    ) {
      const height = buf.readUInt16BE(i + 3);
      const width = buf.readUInt16BE(i + 5);
      return width > 0 && height > 0 ? { width, height } : null;
    }
    i += segLen;
  }
  return null;
}

export async function readChromiumDebugPort(
  portFile: string,
  timeoutMs = 5000,
): Promise<number> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const content = fs.readFileSync(portFile, "utf8");
      const firstLine = content.split(/\r?\n/, 1)[0]?.trim();
      const port = Number(firstLine);
      if (Number.isInteger(port) && port > 0 && port <= 65535) {
        return port;
      }
    } catch {
      // 文件尚未落盘，稍候重试
    }
    await new Promise((resolve) => setTimeout(resolve, 40));
  }
  throw new Error("未能在超时内读取 Chromium 内部调试端口");
}
