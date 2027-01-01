// Electron CDP 隔离代理的公共鉴权、请求头校验、大小上限常量与解析辅助函数。

import crypto from "node:crypto";
import type { IncomingMessage } from "node:http";
import { WebSocket, type RawData } from "ws";

export const MAX_CDP_PAYLOAD_BYTES = 64 * 1024 * 1024;
export const MAX_UPSTREAM_PAYLOAD_BYTES = 64 * 1024 * 1024;
export const MAX_WS_QUEUE_ITEMS = 256;
export const MAX_WS_QUEUE_BYTES = 4 * 1024 * 1024;
export const MAX_PENDING_UPSTREAM = 1024;
export const PENDING_UPSTREAM_TTL_MS = 60_000;
export const MAX_UPSTREAM_CHAIN_ITEMS = 512;
export const MAX_UPSTREAM_CHAIN_BYTES = 64 * 1024 * 1024;
export const UPSTREAM_CHAIN_HARD_BYTES =
  MAX_UPSTREAM_CHAIN_BYTES * 2 + MAX_UPSTREAM_PAYLOAD_BYTES;
export const MAX_WS_BUFFERED_BYTES = 64 * 1024 * 1024;
export const CLOSE_FALLBACK_TIMEOUT_MS = 500;

export function isPlainObject(
  value: unknown,
): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function isSafeCdpId(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value);
}

export const FOCUS_GUARD_CDP_METHODS = new Set([
  "Input.dispatchMouseEvent",
  "Input.dispatchKeyEvent",
  "Input.insertText",
  "DOM.focus",
  "Page.navigate",
]);

/** 仅允许直接透传的只读/发现类顶层 CDP 方法（严禁放行 attachToBrowserTarget 或 Browser.set* / grant* / crash*）。 */
export const ALLOWED_TOP_LEVEL_PASSTHROUGH_METHODS = new Set([
  "Browser.getVersion",
  "Target.setDiscoverTargets",
  "Target.setAutoAttach",
  "SystemInfo.getInfo",
]);

export interface CdpMethodCheckMessage {
  method?: string;
  params?: {
    targetId?: string;
    sessionId?: string;
  };
}

export interface CdpTargetGuard {
  isTargetAllowed(targetId: string | undefined): boolean;
}

/** 校验会话级（扁平 sessionId 或单页直连 WS）CDP 方法，封死越权域与下载路径修改。 */
export function isForbiddenSessionMethod(
  msg: CdpMethodCheckMessage,
  tabManager: CdpTargetGuard,
  allowedSessionIds?: ReadonlySet<string>,
): boolean {
  const method = msg.method;
  if (typeof method !== "string" || !method) return true;
  if (method.startsWith("Browser.") || method === "Page.setDownloadBehavior") {
    return true;
  }
  if (!method.startsWith("Target.")) return false;
  if (method === "Target.setAutoAttach") return !allowedSessionIds;
  if (method === "Target.getTargetInfo") {
    const targetId = msg.params?.targetId;
    return targetId !== undefined && !tabManager.isTargetAllowed(targetId);
  }
  if (method === "Target.detachFromTarget" && allowedSessionIds) {
    const sid = msg.params?.sessionId;
    return typeof sid !== "string" || !allowedSessionIds.has(sid);
  }
  return true;
}

export class BoundedQueue {
  private readonly items: string[] = [];
  private totalBytes = 0;

  push(raw: string): boolean {
    const size = Buffer.byteLength(raw, "utf8");
    if (
      this.items.length >= MAX_WS_QUEUE_ITEMS ||
      this.totalBytes + size > MAX_WS_QUEUE_BYTES
    ) {
      return false;
    }
    this.items.push(raw);
    this.totalBytes += size;
    return true;
  }

  flush(ws: WebSocket): void {
    for (const raw of this.items) {
      if (ws.readyState === 1) ws.send(raw);
    }
    this.clear();
  }

  clear(): void {
    this.items.length = 0;
    this.totalBytes = 0;
  }
}

export function createCloseGuard(
  clientWs: WebSocket,
  onCloseStart: () => void,
  onCleanup: () => void,
): {
  closeClient: (code: number, reason: string) => void;
  clearTimer: () => void;
} {
  let fallbackTimer: NodeJS.Timeout | null = null;
  const clearTimer = () => {
    if (fallbackTimer !== null) {
      clearTimeout(fallbackTimer);
      fallbackTimer = null;
    }
  };
  const closeClient = (code: number, reason: string) => {
    onCloseStart();
    clientWs.close(code, reason);
    if (fallbackTimer === null) {
      fallbackTimer = setTimeout(() => {
        fallbackTimer = null;
        onCleanup();
      }, CLOSE_FALLBACK_TIMEOUT_MS);
      fallbackTimer.unref?.();
    }
  };
  return { closeClient, clearTimer };
}

export function terminatePair(
  clientWs: WebSocket,
  upstreamWs: WebSocket,
  upstreamSet: Set<WebSocket>,
): void {
  upstreamSet.delete(upstreamWs);
  try {
    clientWs.terminate();
  } catch {
    // ignore
  }
  try {
    upstreamWs.terminate();
  } catch {
    // ignore
  }
}

export function timingSafeBearerMatch(
  headerValue: string | undefined,
  expectedToken: string,
): boolean {
  if (!headerValue) return false;
  const prefix = "Bearer ";
  if (!headerValue.startsWith(prefix)) return false;
  const actual = Buffer.from(headerValue.slice(prefix.length), "utf8");
  const expected = Buffer.from(expectedToken, "utf8");
  if (actual.length !== expected.length) return false;
  return crypto.timingSafeEqual(actual, expected);
}

export function isAllowedLoopbackHost(
  hostHeader: string | undefined,
  proxyPort: number,
): boolean {
  if (!hostHeader) return true;
  const normalized = hostHeader.trim().toLowerCase();
  return (
    normalized === `127.0.0.1:${proxyPort}` ||
    normalized === `localhost:${proxyPort}` ||
    normalized === `[::1]:${proxyPort}`
  );
}

export function rawDataToUtf8(data: RawData): string {
  if (typeof data === "string") return data;
  if (Buffer.isBuffer(data)) return data.toString("utf8");
  if (Array.isArray(data)) return Buffer.concat(data).toString("utf8");
  return Buffer.from(data).toString("utf8");
}

export function readOwnerHeader(req: IncomingMessage): string | null {
  const raw = req.headers["x-mesh-owner"];
  const val = Array.isArray(raw) ? raw[0] : raw;
  if (!val || val.length > 128) return null;
  return isSafeCdpToken(val) ? val : null;
}

export function isSafeCdpToken(val: string): boolean {
  if (!val || val.length > 128) return false;
  for (let i = 0; i < val.length; i += 1) {
    const c = val.charCodeAt(i);
    if (c <= 0x20 || c >= 0x7f) return false;
  }
  return true;
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

export interface CdpWsPair {
  upstreamWs: WebSocket;
  isClosing: () => boolean;
  closeClient: (code: number, reason: string) => void;
  sendClient: (obj: unknown) => void;
  sendUpstream: (raw: string) => boolean;
  cleanup: () => void;
  parseClientFrame: <T extends { id?: unknown }>(
    data: RawData,
    isBinary: boolean,
  ) => (T & { id: number }) | null;
}

/** 创建客户端与上游 Chromium 间的双向 CDP WebSocket 骨架（统一背压、排队、解析与幂等清理）。 */
export function createCdpWsPair(
  clientWs: WebSocket,
  upstreamWsUrl: string,
  activeUpstreams: Set<WebSocket>,
  onCleanup?: () => void,
): CdpWsPair {
  const upstreamWs = new WebSocket(upstreamWsUrl, {
    maxPayload: MAX_UPSTREAM_PAYLOAD_BYTES,
  });
  activeUpstreams.add(upstreamWs);
  const queue = new BoundedQueue();
  let closing = false;
  let cleaned = false;

  const { closeClient, clearTimer: clearCloseTimer } = createCloseGuard(
    clientWs,
    () => {
      closing = true;
    },
    () => cleanup(),
  );

  const cleanup = () => {
    closing = true;
    if (cleaned) return;
    cleaned = true;
    clearCloseTimer();
    queue.clear();
    onCleanup?.();
    terminatePair(clientWs, upstreamWs, activeUpstreams);
  };

  const sendClient = (obj: unknown) => {
    if (closing || clientWs.readyState !== WebSocket.OPEN) return;
    if (clientWs.bufferedAmount > MAX_WS_BUFFERED_BYTES) {
      closeClient(1011, "Client buffer overflow");
      return;
    }
    clientWs.send(JSON.stringify(obj));
  };

  const sendUpstream = (raw: string): boolean => {
    if (closing) return false;
    if (upstreamWs.readyState === WebSocket.OPEN) {
      if (upstreamWs.bufferedAmount > MAX_WS_BUFFERED_BYTES) {
        closeClient(1011, "Upstream buffer overflow");
        return false;
      }
      upstreamWs.send(raw);
      return true;
    }
    if (upstreamWs.readyState === WebSocket.CONNECTING) {
      if (!queue.push(raw)) {
        closeClient(1011, "Pending message queue overflow");
        return false;
      }
      return true;
    }
    return false;
  };

  const parseClientFrame = <T extends { id?: unknown }>(
    data: RawData,
    isBinary: boolean,
  ): (T & { id: number }) | null => {
    if (closing) return null;
    if (isBinary) {
      closeClient(1003, "Binary frames are not supported");
      return null;
    }
    let parsed: unknown;
    try {
      parsed = JSON.parse(rawDataToUtf8(data));
    } catch {
      closeClient(1007, "Invalid JSON frame");
      return null;
    }
    if (!isPlainObject(parsed)) {
      closeClient(1007, "Invalid CDP message");
      return null;
    }
    if (!isSafeCdpId(parsed.id)) {
      sendClient({
        id: null,
        error: { code: -32600, message: "Invalid request id" },
      });
      return null;
    }
    return parsed as T & { id: number };
  };

  upstreamWs.on("open", () => {
    if (!closing) queue.flush(upstreamWs);
  });
  clientWs.on("close", cleanup);
  clientWs.on("error", cleanup);
  upstreamWs.on("close", cleanup);
  upstreamWs.on("error", cleanup);

  return {
    upstreamWs,
    isClosing: () => closing,
    closeClient,
    sendClient,
    sendUpstream,
    cleanup,
    parseClientFrame,
  };
}
