// 本机回环 CDP 隔离代理（带 256-bit Bearer 鉴权与回环 Host 校验）：
// - 彻底隐藏 Electron 主界面 BrowserWindow，仅暴露右侧面板托管的 WebContentsView；
// - 拦截 Target.createTarget / closeTarget / activateTarget / createBrowserContext；
// - 退出时立即 terminate() 所有活跃 socket，避免苦等 30s 优雅关闭。

import crypto from "node:crypto";
import http, { type IncomingMessage, type ServerResponse } from "node:http";
import type { Duplex } from "node:stream";
import { WebSocket, WebSocketServer } from "ws";
import type { BrowserTabManager } from "./browserManager.js";
import { sanitizeNavigationUrl } from "./browserSecurity.js";
import { bridgeBrowserWs, bridgePageWs } from "./cdpBridge.js";
import {
  isAllowedLoopbackHost,
  isRecord,
  isSafeCdpToken,
  MAX_CDP_PAYLOAD_BYTES,
  readOwnerHeader,
  timingSafeBearerMatch,
} from "./cdpHelpers.js";

const PROXY_CLOSE_TIMEOUT_MS = 800;

export type SnapshotCapturer = (
  tabManager: BrowserTabManager,
  upstreamPort: number,
  ownerId: string,
  tabId?: string,
  maxWidth?: number,
  quality?: number,
) => Promise<unknown>;

interface CdpVersionJson {
  webSocketDebuggerUrl?: string;
  [key: string]: unknown;
}

interface CdpTargetListItem {
  id: string;
  type?: string;
  title?: string;
  url?: string;
  webSocketDebuggerUrl?: string;
  devtoolsFrontendUrl?: string;
  [key: string]: unknown;
}

export interface CdpIsolationProxyHandle {
  port: number;
  token: string;
  close(): Promise<void>;
}

export async function startCdpIsolationProxy(
  upstreamPort: number,
  tabManager: BrowserTabManager,
  captureSnapshot: SnapshotCapturer,
): Promise<CdpIsolationProxyHandle> {
  const token = crypto.randomBytes(32).toString("hex");
  const instanceId = crypto.randomUUID();
  const activeUpstreams = new Set<WebSocket>();
  let proxyPort = 0;

  const fetchUpstreamJson = async (pathname: string): Promise<unknown> => {
    const res = await fetch(`http://127.0.0.1:${upstreamPort}${pathname}`);
    if (!res.ok) throw new Error(`upstream ${pathname} -> HTTP ${res.status}`);
    return (await res.json()) as unknown;
  };

  const getAllowedTargets = async (): Promise<CdpTargetListItem[]> => {
    const raw = await fetchUpstreamJson("/json/list");
    if (!Array.isArray(raw)) return [];
    const ownedIds = tabManager.getOwnedTargetIds();
    return raw.filter(
      (item): item is CdpTargetListItem =>
        isRecord(item) && typeof item.id === "string" && ownedIds.has(item.id),
    );
  };

  const rewriteTarget = (item: CdpTargetListItem): CdpTargetListItem => {
    const copy: CdpTargetListItem = { ...item, ...tabManager.targetMetadata(item.id) };
    if (copy.webSocketDebuggerUrl) {
      copy.webSocketDebuggerUrl = `ws://127.0.0.1:${proxyPort}/devtools/page/${copy.id}`;
    }
    delete copy.devtoolsFrontendUrl;
    return copy;
  };

  const server = http.createServer(
    async (req: IncomingMessage, res: ServerResponse) => {
      if (
        !isAllowedLoopbackHost(req.headers.host, proxyPort) ||
        !timingSafeBearerMatch(req.headers.authorization, token)
      ) {
        res.writeHead(401, { "Content-Type": "text/plain" });
        res.end("Unauthorized");
        return;
      }
      try {
        const urlObj = new URL(req.url ?? "/", `http://127.0.0.1:${proxyPort}`);
        const pathname = urlObj.pathname.replace(/\/+$/, "") || "/";

        if (pathname === "/mesh/snapshot") {
          if (req.method !== "GET") {
            res.writeHead(405, { "Content-Type": "text/plain" });
            res.end("Method Not Allowed");
            return;
          }
          const owner = (urlObj.searchParams.get("owner") ?? "").trim();
          if (!isSafeCdpToken(owner)) {
            res.writeHead(400, { "Content-Type": "text/plain" });
            res.end("Invalid owner");
            return;
          }
          const rawTabId = urlObj.searchParams.get("tabId");
          const tabId = rawTabId !== null && rawTabId.length > 0 ? rawTabId.trim() : undefined;
          if (tabId !== undefined && !isSafeCdpToken(tabId)) {
            res.writeHead(400, { "Content-Type": "text/plain" });
            res.end("Invalid tabId");
            return;
          }
          const maxWidth = parseOptionalPositiveInt(urlObj.searchParams.get("maxWidth"));
          const quality = parseOptionalPositiveInt(urlObj.searchParams.get("quality"));
          const snap = await captureSnapshot(
            tabManager,
            upstreamPort,
            owner,
            tabId,
            maxWidth,
            quality,
          );
          res.writeHead(200, {
            "Content-Type": "application/json",
            "Cache-Control": "no-store",
          });
          res.end(JSON.stringify(snap));
          return;
        }

        if (pathname === "/json/version") {
          const rawVer = await fetchUpstreamJson("/json/version");
          const ver: CdpVersionJson = isRecord(rawVer) ? { ...rawVer } : {};
          ver.webSocketDebuggerUrl = `ws://127.0.0.1:${proxyPort}/devtools/browser/${instanceId}`;
          res.writeHead(200, { "Content-Type": "application/json" });
          res.end(JSON.stringify(ver));
          return;
        }

        if (pathname === "/json" || pathname === "/json/list") {
          const allowed = await getAllowedTargets();
          res.writeHead(200, { "Content-Type": "application/json" });
          res.end(JSON.stringify(allowed.map(rewriteTarget)));
          return;
        }

        if (pathname === "/json/new") {
          const rawTarget = urlObj.search
            ? decodeURIComponent(urlObj.search.slice(1))
            : "about:blank";
          const ownerId = readOwnerHeader(req);
          const tab = await tabManager.createTab(
            sanitizeNavigationUrl(rawTarget, tabManager.getBlockedPorts()),
            { activate: true, sessionId: ownerId, fromAutomation: true },
          );
          const match = await getAllowedTargets().then((list) =>
            list.find((item) => item.id === tab.targetId), () => undefined);
          if (!match || res.destroyed) {
            await tabManager.closeTab(tab.id);
            throw new Error("创建网页失败");
          }
          res.writeHead(200, { "Content-Type": "application/json" });
          res.end(JSON.stringify(rewriteTarget(match)));
          return;
        }

        if (pathname.startsWith("/json/close/")) {
          const targetId = pathname.slice("/json/close/".length);
          if (!tabManager.hasTargetId(targetId)) {
            res.writeHead(403, { "Content-Type": "text/plain" });
            res.end("Forbidden: target not owned");
            return;
          }
          if (urlObj.searchParams.has("evict") && !tabManager.targetMetadata(targetId).meshReclaimable) {
            res.writeHead(409);
            res.end("网页正在使用");
            return;
          }
          await tabManager.closeTabByTargetId(targetId);
          res.writeHead(200, { "Content-Type": "text/plain" });
          res.end("Target is closing");
          return;
        }

        if (pathname.startsWith("/json/activate/")) {
          const targetId = pathname.slice("/json/activate/".length);
          if (!tabManager.hasTargetId(targetId)) {
            res.writeHead(403, { "Content-Type": "text/plain" });
            res.end("Forbidden: target not owned");
            return;
          }
          tabManager.activateByTargetId(targetId);
          res.writeHead(200, { "Content-Type": "text/plain" });
          res.end("Target activated");
          return;
        }

        res.writeHead(404, { "Content-Type": "text/plain" });
        res.end("Not found");
      } catch (err) {
        res.writeHead(502, { "Content-Type": "text/plain" });
        res.end(err instanceof Error ? err.message : String(err));
      }
    },
  );

  const wss = new WebSocketServer({
    noServer: true,
    maxPayload: MAX_CDP_PAYLOAD_BYTES,
  });

  server.on("upgrade", async (req: IncomingMessage, socket: Duplex, head: Buffer) => {
    if (
      req.headers.origin ||
      !isAllowedLoopbackHost(req.headers.host, proxyPort) ||
      !timingSafeBearerMatch(req.headers.authorization, token)
    ) {
      socket.write("HTTP/1.1 401 Unauthorized\r\n\r\n");
      socket.destroy();
      return;
    }
    try {
      const urlObj = new URL(req.url ?? "/", `http://127.0.0.1:${proxyPort}`);
      const pathname = urlObj.pathname.replace(/\/+$/, "") || "/";

      if (
        pathname === `/devtools/browser/${instanceId}` ||
        pathname === "/devtools/browser"
      ) {
        const rawVer = await fetchUpstreamJson("/json/version");
        const wsUrl =
          isRecord(rawVer) && typeof rawVer.webSocketDebuggerUrl === "string"
            ? rawVer.webSocketDebuggerUrl
            : null;
        if (!wsUrl) {
          socket.write("HTTP/1.1 502 Bad Gateway\r\n\r\n");
          socket.destroy();
          return;
        }
        const ownerId = readOwnerHeader(req);
        wss.handleUpgrade(req, socket, head, (clientWs) => {
          bridgeBrowserWs(clientWs, wsUrl, tabManager, ownerId, activeUpstreams);
        });
        return;
      }

      if (pathname.startsWith("/devtools/page/")) {
        const targetId = pathname.slice("/devtools/page/".length);
        if (!tabManager.hasTargetId(targetId)) {
          socket.write("HTTP/1.1 403 Forbidden\r\n\r\n");
          socket.destroy();
          return;
        }
        const upstreamWsUrl = `ws://127.0.0.1:${upstreamPort}/devtools/page/${targetId}`;
        wss.handleUpgrade(req, socket, head, (clientWs) => {
          bridgePageWs(clientWs, upstreamWsUrl, tabManager, activeUpstreams, targetId);
        });
        return;
      }

      socket.write("HTTP/1.1 404 Not Found\r\n\r\n");
      socket.destroy();
    } catch {
      socket.write("HTTP/1.1 502 Bad Gateway\r\n\r\n");
      socket.destroy();
    }
  });

  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      if (addr && typeof addr !== "string") {
        proxyPort = addr.port;
        resolve();
      } else {
        reject(new Error("无法获取 CDP 隔离代理端口"));
      }
    });
  });

  return {
    port: proxyPort,
    token,
    close: () =>
      new Promise<void>((resolve) => {
        let settled = false;
        const finish = () => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          resolve();
        };
        const timer = setTimeout(finish, PROXY_CLOSE_TIMEOUT_MS);

        for (const client of wss.clients) {
          try {
            client.terminate();
          } catch {
            // 忽略清理异常
          }
        }
        for (const upstream of activeUpstreams) {
          try {
            upstream.terminate();
          } catch {
            // 忽略清理异常
          }
        }
        activeUpstreams.clear();
        server.closeAllConnections?.();
        wss.close(() => {
          server.close(() => finish());
        });
      }),
  };
}

function parseOptionalPositiveInt(raw: string | null): number | undefined {
  if (!raw) return undefined;
  if (!/^\d+$/.test(raw)) return undefined;
  const parsed = Number.parseInt(raw, 10);
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : undefined;
}
