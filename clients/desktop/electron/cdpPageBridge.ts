// CDP 单页直连 WebSocket 隔离桥（重序列化转发 + 上游响应/事件严格过滤）。

import { WebSocket } from "ws";
import type { BrowserTabManager, CdpTargetInfoLike } from "./browserManager.js";
import {
  BoundedQueue,
  createCloseGuard,
  FOCUS_GUARD_CDP_METHODS,
  isForbiddenSessionMethod,
  isPlainObject,
  isSafeCdpId,
  MAX_UPSTREAM_PAYLOAD_BYTES,
  MAX_WS_BUFFERED_BYTES,
  rawDataToUtf8,
  terminatePair,
} from "./cdpHelpers.js";

export interface CdpMessage {
  id?: number;
  method?: string;
  sessionId?: string;
  params?: {
    url?: string;
    targetId?: string;
    sessionId?: string;
    browserContextId?: string;
    behavior?: string;
    waitForDebuggerOnStart?: boolean;
    targetInfo?: CdpTargetInfoLike;
    [key: string]: unknown;
  };
  result?: {
    sessionId?: string;
    targetInfo?: CdpTargetInfoLike;
    targetInfos?: CdpTargetInfoLike[];
  };
}

export function bridgePageWs(
  clientWs: WebSocket,
  upstreamWsUrl: string,
  tabManager: BrowserTabManager,
  activeUpstreams: Set<WebSocket>,
): void {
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
  const sendClient = (obj: unknown) => {
    if (closing || clientWs.readyState !== WebSocket.OPEN) return;
    if (clientWs.bufferedAmount > MAX_WS_BUFFERED_BYTES) {
      closeClient(1011, "Client buffer overflow");
      return;
    }
    clientWs.send(JSON.stringify(obj));
  };
  const cleanup = () => {
    closing = true;
    if (cleaned) return;
    cleaned = true;
    clearCloseTimer();
    queue.clear();
    terminatePair(clientWs, upstreamWs, activeUpstreams);
  };

  upstreamWs.on("open", () => {
    if (closing) return;
    queue.flush(upstreamWs);
  });
  clientWs.on("message", (data, isBinary) => {
    if (closing) return;
    if (isBinary) {
      closeClient(1003, "Binary frames are not supported");
      return;
    }
    let msg: CdpMessage;
    try {
      const parsed: unknown = JSON.parse(rawDataToUtf8(data));
      if (!isPlainObject(parsed)) {
        closeClient(1007, "Invalid CDP message");
        return;
      }
      msg = parsed as CdpMessage;
    } catch {
      closeClient(1007, "Invalid JSON frame");
      return;
    }
    if (!isSafeCdpId(msg.id)) {
      sendClient({
        id: null,
        error: { code: -32600, message: "Invalid request id" },
      });
      return;
    }
    if (msg.sessionId !== undefined) {
      sendClient({
        id: msg.id,
        error: { code: -32000, message: "Forbidden sessionId" },
      });
      return;
    }
    if (isForbiddenSessionMethod(msg, tabManager)) {
      sendClient({
        id: msg.id,
        error: { code: -32000, message: "Forbidden CDP method" },
      });
      return;
    }
    if (msg.method === "Page.bringToFront") {
      sendClient({ id: msg.id, result: {} });
      return;
    }
    if (msg.method && FOCUS_GUARD_CDP_METHODS.has(msg.method)) {
      tabManager.guardMainFocus();
    }
    const cleanRaw = JSON.stringify(msg);
    if (upstreamWs.readyState === WebSocket.OPEN) {
      if (upstreamWs.bufferedAmount > MAX_WS_BUFFERED_BYTES) {
        closeClient(1011, "Upstream buffer overflow");
        return;
      }
      upstreamWs.send(cleanRaw);
    } else if (upstreamWs.readyState === WebSocket.CONNECTING) {
      if (!queue.push(cleanRaw)) {
        closeClient(1011, "Pending message queue overflow");
      }
    }
  });
  upstreamWs.on("message", (data, isBinary) => {
    if (closing) return;
    if (isBinary) {
      closeClient(1003, "Binary frames are not supported");
      return;
    }
    let msg: CdpMessage;
    try {
      const parsed: unknown = JSON.parse(rawDataToUtf8(data));
      if (!isPlainObject(parsed)) return;
      msg = parsed as CdpMessage;
    } catch {
      return;
    }
    if (typeof msg.result?.sessionId === "string") return;
    if (msg.sessionId !== undefined) return;
    if (typeof msg.method === "string" && msg.method.startsWith("Target.")) {
      if (
        msg.method === "Target.targetCreated" ||
        msg.method === "Target.targetInfoChanged"
      ) {
        if (!tabManager.isTargetInfoAllowed(msg.params?.targetInfo)) return;
      } else if (
        msg.method === "Target.targetDestroyed" ||
        msg.method === "Target.targetCrashed"
      ) {
        if (!tabManager.isTargetAllowed(msg.params?.targetId)) return;
      } else {
        return;
      }
    }
    sendClient(msg);
  });
  clientWs.on("close", cleanup);
  clientWs.on("error", cleanup);
  upstreamWs.on("close", cleanup);
  upstreamWs.on("error", cleanup);
}
