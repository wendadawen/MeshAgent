// Electron CDP 隔离代理的公共鉴权、会话头解析、防焦点抢占方法集与单页 WS 桥接辅助函数。

import crypto from "node:crypto";
import type { IncomingMessage } from "node:http";
import { WebSocket, type RawData } from "ws";
import type { BrowserTabManager } from "./browserManager.js";

export const FOCUS_GUARD_CDP_METHODS = new Set([
  "Input.dispatchMouseEvent",
  "Input.dispatchKeyEvent",
  "Input.insertText",
  "DOM.focus",
  "Page.navigate",
]);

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
  for (let i = 0; i < val.length; i += 1) {
    const c = val.charCodeAt(i);
    if (c <= 0x20 || c >= 0x7f) return null;
  }
  return val;
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

export function bridgePageWs(
  clientWs: WebSocket,
  upstreamWsUrl: string,
  tabManager: BrowserTabManager,
): void {
  const upstreamWs = new WebSocket(upstreamWsUrl);
  const queue: (string | Buffer)[] = [];

  upstreamWs.on("open", () => {
    for (const msg of queue) upstreamWs.send(msg);
    queue.length = 0;
  });
  clientWs.on("message", (data, isBinary) => {
    if (!isBinary) {
      const raw = rawDataToUtf8(data);
      try {
        const msg = JSON.parse(raw) as { id?: number; method?: string };
        // 拦截 Page.bringToFront，防止 AI 每次操控网页时抢走主窗口聊天输入框光标。
        if (msg.method === "Page.bringToFront") {
          if (clientWs.readyState === WebSocket.OPEN) {
            clientWs.send(JSON.stringify({ id: msg.id, result: {} }));
          }
          return;
        }
        if (msg.method && FOCUS_GUARD_CDP_METHODS.has(msg.method)) {
          tabManager.guardMainFocus();
        }
      } catch {
        // 非 JSON 帧直接透传
      }
      if (upstreamWs.readyState === WebSocket.OPEN) upstreamWs.send(raw);
      else if (upstreamWs.readyState === WebSocket.CONNECTING) queue.push(raw);
      return;
    }
    const payload = Buffer.isBuffer(data)
      ? data
      : Buffer.from(rawDataToUtf8(data));
    if (upstreamWs.readyState === WebSocket.OPEN) upstreamWs.send(payload);
    else if (upstreamWs.readyState === WebSocket.CONNECTING) queue.push(payload);
  });
  upstreamWs.on("message", (data, isBinary) => {
    if (clientWs.readyState === WebSocket.OPEN) {
      clientWs.send(isBinary ? data : rawDataToUtf8(data));
    }
  });
  const closeBoth = () => {
    try {
      clientWs.close();
    } catch {
      // ignore
    }
    try {
      upstreamWs.close();
    } catch {
      // ignore
    }
  };
  clientWs.on("close", closeBoth);
  clientWs.on("error", closeBoth);
  upstreamWs.on("close", closeBoth);
  upstreamWs.on("error", closeBoth);
}
