// 本机回环 CDP 隔离代理（带 256-bit Bearer 鉴权）：
// - 彻底隐藏 Electron 主界面 BrowserWindow，仅暴露右侧面板托管的 WebContentsView；
// - 拦截 Target.createTarget / Target.closeTarget / Target.activateTarget 直接驱动面板标签页；
// - 阻断 Browser.close，避免 AI 断开时误退出桌面端。

import crypto from "node:crypto";
import http, { type IncomingMessage, type ServerResponse } from "node:http";
import type { Duplex } from "node:stream";
import { WebSocket, WebSocketServer } from "ws";
import {
  type BrowserTabManager,
  type CdpTargetInfoLike,
  sanitizeNavigationUrl,
} from "./browserManager.js";
import {
  bridgePageWs,
  FOCUS_GUARD_CDP_METHODS,
  isRecord,
  rawDataToUtf8,
  readOwnerHeader,
  timingSafeBearerMatch,
} from "./cdpHelpers.js";
import { captureSessionSnapshot } from "./remoteSnapshot.js";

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

interface CdpMessage {
  id?: number;
  method?: string;
  sessionId?: string;
  params?: {
    url?: string;
    targetId?: string;
    sessionId?: string;
    targetInfo?: CdpTargetInfoLike;
  };
  result?: {
    sessionId?: string;
    targetInfos?: CdpTargetInfoLike[];
  };
}

export interface CdpIsolationProxyHandle {
  port: number;
  token: string;
  close(): Promise<void>;
}

export async function startCdpIsolationProxy(
  upstreamPort: number,
  tabManager: BrowserTabManager,
): Promise<CdpIsolationProxyHandle> {
  const token = crypto.randomBytes(32).toString("hex");
  const instanceId = crypto.randomUUID();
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
    const copy: CdpTargetListItem = { ...item };
    if (copy.webSocketDebuggerUrl) {
      copy.webSocketDebuggerUrl = `ws://127.0.0.1:${proxyPort}/devtools/page/${copy.id}`;
    }
    delete copy.devtoolsFrontendUrl;
    return copy;
  };

  const server = http.createServer(
    async (req: IncomingMessage, res: ServerResponse) => {
      if (!timingSafeBearerMatch(req.headers.authorization, token)) {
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
          if (!isSafeQueryToken(owner)) {
            res.writeHead(400, { "Content-Type": "text/plain" });
            res.end("Invalid owner");
            return;
          }
          const rawTabId = urlObj.searchParams.get("tabId");
          const tabId = rawTabId !== null && rawTabId.length > 0 ? rawTabId.trim() : undefined;
          if (tabId !== undefined && !isSafeQueryToken(tabId)) {
            res.writeHead(400, { "Content-Type": "text/plain" });
            res.end("Invalid tabId");
            return;
          }
          const maxWidth = parseOptionalPositiveInt(urlObj.searchParams.get("maxWidth"));
          const quality = parseOptionalPositiveInt(urlObj.searchParams.get("quality"));
          const snap = await captureSessionSnapshot(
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
            sanitizeNavigationUrl(rawTarget),
            { activate: true, sessionId: ownerId, fromAutomation: true },
          );
          const list = await getAllowedTargets();
          const match = list.find((item) => item.id === tab.targetId);
          res.writeHead(200, { "Content-Type": "application/json" });
          res.end(
            JSON.stringify(
              match
                ? rewriteTarget(match)
                : { id: tab.targetId, type: "page", url: tab.url },
            ),
          );
          return;
        }

        if (pathname.startsWith("/json/close/")) {
          const targetId = pathname.slice("/json/close/".length);
          if (!tabManager.hasTargetId(targetId)) {
            res.writeHead(403, { "Content-Type": "text/plain" });
            res.end("Forbidden: target not owned");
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

  const wss = new WebSocketServer({ noServer: true });

  server.on("upgrade", async (req: IncomingMessage, socket: Duplex, head: Buffer) => {
    if (
      req.headers.origin ||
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
          bridgeBrowserWs(clientWs, wsUrl, tabManager, ownerId);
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
          bridgePageWs(clientWs, upstreamWsUrl, tabManager);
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
        for (const client of wss.clients) {
          try {
            client.close();
          } catch {
            // 忽略清理异常
          }
        }
        wss.close(() => server.close(() => resolve()));
      }),
  };
}

function bridgeBrowserWs(
  clientWs: WebSocket,
  upstreamWsUrl: string,
  tabManager: BrowserTabManager,
  ownerId: string | null,
): void {
  const upstreamWs = new WebSocket(upstreamWsUrl);
  const queue: string[] = [];
  const pendingFilterGetTargets = new Set<number>();
  const allowedSessionIds = new Set<string>();
  const attachedTargetIds = new Set<string>();
  const attachedWaiters = new Map<string, () => void>();
  const internalIds = new Set<number>();
  let nextInternalId = 900_000_000;

  const waitTargetAttached = (
    targetId: string | null,
    timeoutMs = 1500,
  ): Promise<void> => {
    if (!targetId || attachedTargetIds.has(targetId)) return Promise.resolve();
    return new Promise((resolve) => {
      const timer = setTimeout(() => {
        attachedWaiters.delete(targetId);
        resolve();
      }, timeoutMs);
      attachedWaiters.set(targetId, () => {
        clearTimeout(timer);
        attachedWaiters.delete(targetId);
        resolve();
      });
    });
  };

  const sendClient = (obj: unknown) => {
    if (clientWs.readyState === WebSocket.OPEN) {
      clientWs.send(JSON.stringify(obj));
    }
  };
  const sendUpstream = (raw: string) => {
    if (upstreamWs.readyState === WebSocket.OPEN) upstreamWs.send(raw);
    else if (upstreamWs.readyState === WebSocket.CONNECTING) queue.push(raw);
  };

  upstreamWs.on("open", () => {
    for (const raw of queue) upstreamWs.send(raw);
    queue.length = 0;
  });

  clientWs.on("message", async (data) => {
    const raw = rawDataToUtf8(data);
    let msg: CdpMessage;
    try {
      msg = JSON.parse(raw) as CdpMessage;
    } catch {
      return;
    }

    if (msg.sessionId) {
      if (!allowedSessionIds.has(msg.sessionId)) {
        sendClient({
          id: msg.id,
          error: { code: -32000, message: "Forbidden sessionId" },
        });
        return;
      }
      // 拦截 flattened session 内的 Page.bringToFront，防止 Playwright 每次点击/输入/快照抢走主窗口打字光标。
      if (msg.method === "Page.bringToFront") {
        sendClient({ id: msg.id, sessionId: msg.sessionId, result: {} });
        return;
      }
      if (msg.method && FOCUS_GUARD_CDP_METHODS.has(msg.method)) {
        tabManager.guardMainFocus();
      }
      sendUpstream(raw);
      return;
    }

    const method = msg.method;

    if (method === "Browser.close") {
      sendClient({ id: msg.id, result: {} });
      return;
    }

    if (method === "Target.createTarget") {
      try {
        const targetUrl = sanitizeNavigationUrl(msg.params?.url);
        const tab = await tabManager.createTab(targetUrl, {
          activate: true,
          sessionId: ownerId,
          fromAutomation: true,
        });
        await waitTargetAttached(tab.targetId, 1500);
        sendClient({ id: msg.id, result: { targetId: tab.targetId } });
      } catch (err) {
        sendClient({
          id: msg.id,
          error: {
            code: -32000,
            message: err instanceof Error ? err.message : String(err),
          },
        });
      }
      return;
    }

    if (method === "Target.closeTarget") {
      const targetId = msg.params?.targetId;
      if (!targetId || !tabManager.hasTargetId(targetId)) {
        sendClient({
          id: msg.id,
          error: {
            code: -32000,
            message: "Forbidden: cannot close non-browser target",
          },
        });
        return;
      }
      const ok = await tabManager.closeTabByTargetId(targetId);
      sendClient({ id: msg.id, result: { success: ok } });
      return;
    }

    if (method === "Target.activateTarget") {
      const targetId = msg.params?.targetId;
      if (!targetId || !tabManager.hasTargetId(targetId)) {
        sendClient({
          id: msg.id,
          error: { code: -32000, message: "Forbidden: target not owned" },
        });
        return;
      }
      tabManager.activateByTargetId(targetId, true);
      sendClient({ id: msg.id, result: {} });
      return;
    }

    if (method === "Target.attachToTarget") {
      const targetId = msg.params?.targetId;
      if (!tabManager.isTargetAllowed(targetId)) {
        sendClient({
          id: msg.id,
          error: { code: -32000, message: "Forbidden: target not owned" },
        });
        return;
      }
      sendUpstream(raw);
      return;
    }

    if (method === "Target.getTargets" && typeof msg.id === "number") {
      pendingFilterGetTargets.add(msg.id);
      sendUpstream(raw);
      return;
    }

    sendUpstream(raw);
  });

  upstreamWs.on("message", (data) => {
    const raw = rawDataToUtf8(data);
    let msg: CdpMessage;
    try {
      msg = JSON.parse(raw) as CdpMessage;
    } catch {
      return;
    }

    // 吞掉代理内部发出的 Target.detachFromTarget 回包，绝不转发给 Playwright。
    if (typeof msg.id === "number" && internalIds.has(msg.id)) {
      internalIds.delete(msg.id);
      return;
    }

    if (typeof msg.id === "number" && pendingFilterGetTargets.has(msg.id)) {
      pendingFilterGetTargets.delete(msg.id);
      if (msg.result?.targetInfos) {
        msg.result.targetInfos = msg.result.targetInfos.filter((info) =>
          tabManager.isTargetInfoAllowed(info),
        );
      }
      sendClient(msg);
      return;
    }

    if (typeof msg.id === "number" && typeof msg.result?.sessionId === "string") {
      allowedSessionIds.add(msg.result.sessionId);
      sendClient(msg);
      return;
    }

    if (msg.method === "Target.attachedToTarget") {
      const info = msg.params?.targetInfo;
      const sid = msg.params?.sessionId;
      if (tabManager.isTargetInfoAllowed(info)) {
        if (sid) allowedSessionIds.add(sid);
        sendClient(msg);
        if (info?.targetId) {
          attachedTargetIds.add(info.targetId);
          attachedWaiters.get(info.targetId)?.();
        }
      } else if (sid) {
        const intId = nextInternalId++;
        internalIds.add(intId);
        sendUpstream(
          JSON.stringify({
            id: intId,
            method: "Target.detachFromTarget",
            params: { sessionId: sid },
          }),
        );
      }
      return;
    }

    if (msg.method === "Target.detachedFromTarget") {
      const sid = msg.params?.sessionId;
      if (!sid || !allowedSessionIds.has(sid)) return;
      allowedSessionIds.delete(sid);
      sendClient(msg);
      return;
    }

    if (
      msg.method === "Target.targetCreated" ||
      msg.method === "Target.targetInfoChanged"
    ) {
      if (!tabManager.isTargetInfoAllowed(msg.params?.targetInfo)) return;
      sendClient(msg);
      return;
    }

    if (
      msg.method === "Target.targetDestroyed" ||
      msg.method === "Target.targetCrashed"
    ) {
      if (!tabManager.isTargetAllowed(msg.params?.targetId)) return;
      sendClient(msg);
      return;
    }

    if (msg.sessionId && !allowedSessionIds.has(msg.sessionId)) return;
    sendClient(msg);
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

function isSafeQueryToken(val: string): boolean {
  if (!val || val.length > 128) return false;
  for (let i = 0; i < val.length; i += 1) {
    const c = val.charCodeAt(i);
    if (c <= 0x20 || c >= 0x7f) return false;
  }
  return true;
}

function parseOptionalPositiveInt(raw: string | null): number | undefined {
  if (!raw) return undefined;
  if (!/^\d+$/.test(raw)) return undefined;
  const parsed = Number.parseInt(raw, 10);
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : undefined;
}
