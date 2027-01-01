// CDP 单页直连 WebSocket 隔离桥（复用公共 WS 代理骨架 + 上游响应/事件严格过滤）。

import type { WebSocket } from "ws";
import type { BrowserTabManager, CdpTargetInfoLike } from "./browserManager.js";
import {
  createCdpWsPair,
  MAX_PENDING_UPSTREAM,
  isForbiddenSessionMethod,
  isPlainObject,
  rawDataToUtf8,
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
    autoAttach?: boolean;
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
  targetId: string,
): void {
  const pending = new Map<number, () => void>();
  const pair = createCdpWsPair(clientWs, upstreamWsUrl, activeUpstreams, () => {
    for (const finish of pending.values()) finish();
    pending.clear();
  });
  const { upstreamWs, isClosing, closeClient, sendClient, sendUpstream } = pair;

  clientWs.on("message", (data, isBinary) => {
    const msg = pair.parseClientFrame<CdpMessage>(data, isBinary);
    if (!msg) return;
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
      tabManager.activateByTargetId(targetId);
      sendClient({ id: msg.id, result: {} });
      return;
    }
    if (pending.has(msg.id) || pending.size >= MAX_PENDING_UPSTREAM) {
      sendClient({id:msg.id, error:{code:-32000, message:"网页请求重复或过多"}});
      return;
    }
    const finish = msg.method && tabManager.beginCommand(targetId, msg.method);
    if (finish) pending.set(msg.id, finish);
    if (!sendUpstream(JSON.stringify(msg))) closeClient(1011, "CDP send failed");
  });

  upstreamWs.on("message", (data, isBinary) => {
    if (isClosing()) return;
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
    if (typeof msg.id === "number") {
      pending.get(msg.id)?.();
      pending.delete(msg.id);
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
}
