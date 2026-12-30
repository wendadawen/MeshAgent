// CDP 浏览器级 WebSocket 双向隔离桥（单页桥已拆至 cdpPageBridge.ts 并重导出）。

import { WebSocket } from "ws";
import type { BrowserTabManager } from "./browserManager.js";
import { dispatchTopLevelControlMethod } from "./cdpBridgeTargets.js";
import {
  ALLOWED_TOP_LEVEL_PASSTHROUGH_METHODS,
  BoundedQueue,
  createCloseGuard,
  FOCUS_GUARD_CDP_METHODS,
  isForbiddenSessionMethod,
  isPlainObject,
  isSafeCdpId,
  MAX_PENDING_UPSTREAM,
  MAX_UPSTREAM_CHAIN_BYTES,
  MAX_UPSTREAM_CHAIN_ITEMS,
  MAX_UPSTREAM_PAYLOAD_BYTES,
  MAX_WS_BUFFERED_BYTES,
  PENDING_UPSTREAM_TTL_MS,
  rawDataToUtf8,
  terminatePair,
  UPSTREAM_CHAIN_HARD_BYTES,
} from "./cdpHelpers.js";
import { bridgePageWs, type CdpMessage } from "./cdpPageBridge.js";

export { bridgePageWs };

type PendingKind =
  | "getTargets"
  | "getBrowserTargetInfo"
  | "attachToTarget"
  | "passthrough"
  | "internal";

interface PendingEntry {
  clientId: number | undefined;
  kind: PendingKind;
  targetId?: string;
  createdAt: number;
}

export function bridgeBrowserWs(
  clientWs: WebSocket,
  upstreamWsUrl: string,
  tabManager: BrowserTabManager,
  ownerId: string | null,
  activeUpstreams: Set<WebSocket>,
): void {
  const upstreamWs = new WebSocket(upstreamWsUrl, {
    maxPayload: MAX_UPSTREAM_PAYLOAD_BYTES,
  });
  activeUpstreams.add(upstreamWs);
  const queue = new BoundedQueue();
  const pendingUpstream = new Map<number, PendingEntry>();
  let nextUpstreamId = 1;
  const allowedSessionIds = new Set<string>();
  const sessionToTargetId = new Map<string, string>();
  const attachedTargetIds = new Set<string>();
  const attachedWaiters = new Map<string, () => void>();
  let closing = false;
  let cleaned = false;
  let upstreamChain: Promise<void> = Promise.resolve();
  let chainItems = 0;
  let chainBytes = 0;
  let upstreamPaused = false;

  const prunePendingUpstream = (now = Date.now()) => {
    for (const [id, entry] of pendingUpstream) {
      if (now - entry.createdAt >= PENDING_UPSTREAM_TTL_MS) {
        pendingUpstream.delete(id);
      }
    }
  };
  const pruneTimer = setInterval(() => prunePendingUpstream(), 15_000);
  pruneTimer.unref?.();

  const { closeClient, clearTimer: clearCloseTimer } = createCloseGuard(
    clientWs,
    () => {
      closing = true;
    },
    () => cleanup(),
  );
  const closeOrphanTab = async (tab: {
    id: string;
    targetId: string | null;
  }) => {
    if (tab.targetId) {
      await tabManager.closeTabByTargetId(tab.targetId).catch(() => undefined);
    } else {
      await tabManager.closeTab(tab.id).catch(() => undefined);
    }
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
  const forwardUpstream = (
    msg: CdpMessage & { id: number },
    kind: Exclude<PendingKind, "internal">,
    targetId?: string,
  ): boolean => {
    prunePendingUpstream();
    if (pendingUpstream.size >= MAX_PENDING_UPSTREAM) {
      sendClient({
        id: msg.id,
        error: { code: -32000, message: "Too many pending CDP requests" },
      });
      return false;
    }
    const upstreamId = nextUpstreamId++;
    pendingUpstream.set(upstreamId, {
      clientId: msg.id,
      kind,
      targetId,
      createdAt: Date.now(),
    });
    const ok = sendUpstream(JSON.stringify({ ...msg, id: upstreamId }));
    if (!ok) pendingUpstream.delete(upstreamId);
    return ok;
  };
  const sendInternalDetach = (sessionId: string) => {
    prunePendingUpstream();
    if (pendingUpstream.size >= MAX_PENDING_UPSTREAM) {
      closeClient(1011, "Too many pending CDP requests");
      return;
    }
    const upstreamId = nextUpstreamId++;
    pendingUpstream.set(upstreamId, {
      clientId: undefined,
      kind: "internal",
      createdAt: Date.now(),
    });
    const ok = sendUpstream(
      JSON.stringify({
        id: upstreamId,
        method: "Target.detachFromTarget",
        params: { sessionId },
      }),
    );
    if (!ok) pendingUpstream.delete(upstreamId);
  };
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
  const cleanup = () => {
    closing = true;
    if (cleaned) return;
    cleaned = true;
    clearCloseTimer();
    clearInterval(pruneTimer);
    queue.clear();
    for (const done of attachedWaiters.values()) done();
    attachedWaiters.clear();
    attachedTargetIds.clear();
    sessionToTargetId.clear();
    pendingUpstream.clear();
    allowedSessionIds.clear();
    terminatePair(clientWs, upstreamWs, activeUpstreams);
  };
  const hasValidOuterSession = (msg: CdpMessage): boolean =>
    msg.sessionId === undefined ||
    (typeof msg.sessionId === "string" &&
      msg.sessionId.length > 0 &&
      allowedSessionIds.has(msg.sessionId));
  const deleteSessionsForTarget = (targetId: string): void => {
    for (const [sid, tid] of sessionToTargetId) {
      if (tid === targetId) {
        sessionToTargetId.delete(sid);
        allowedSessionIds.delete(sid);
      }
    }
  };
  const hasAnySessionForTarget = (targetId: string): boolean => {
    for (const tid of sessionToTargetId.values()) {
      if (tid === targetId) return true;
    }
    return false;
  };

  upstreamWs.on("open", () => {
    if (closing) return;
    queue.flush(upstreamWs);
  });

  clientWs.on("message", async (data, isBinary) => {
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
    const validMsg = msg as CdpMessage & { id: number };

    if (validMsg.sessionId !== undefined) {
      if (
        typeof validMsg.sessionId !== "string" ||
        !allowedSessionIds.has(validMsg.sessionId)
      ) {
        sendClient({
          id: validMsg.id,
          error: { code: -32000, message: "Forbidden sessionId" },
        });
        return;
      }
      if (isForbiddenSessionMethod(validMsg, tabManager, allowedSessionIds)) {
        sendClient({
          id: validMsg.id,
          sessionId: validMsg.sessionId,
          error: { code: -32000, message: "Forbidden CDP method" },
        });
        return;
      }
      if (validMsg.method === "Page.bringToFront") {
        sendClient({
          id: validMsg.id,
          sessionId: validMsg.sessionId,
          result: {},
        });
        return;
      }
      if (validMsg.method === "Target.setAutoAttach" && validMsg.params) {
        validMsg.params = { ...validMsg.params, waitForDebuggerOnStart: false };
      }
      if (validMsg.method && FOCUS_GUARD_CDP_METHODS.has(validMsg.method)) {
        tabManager.guardMainFocus();
      }
      forwardUpstream(validMsg, "passthrough");
      return;
    }

    const method = validMsg.method;
    const handled = await dispatchTopLevelControlMethod(validMsg, {
      tabManager,
      ownerId,
      allowedSessionIds,
      isClosing: () => closing,
      sendClient,
      forwardUpstream,
      waitTargetAttached,
      closeOrphanTab,
    });
    if (handled || closing) return;
    if (
      typeof method !== "string" ||
      !ALLOWED_TOP_LEVEL_PASSTHROUGH_METHODS.has(method)
    ) {
      sendClient({
        id: validMsg.id,
        error: { code: -32000, message: "Forbidden CDP method" },
      });
      return;
    }
    if (method === "Target.setAutoAttach" && validMsg.params) {
      validMsg.params = { ...validMsg.params, waitForDebuggerOnStart: false };
    }
    forwardUpstream(validMsg, "passthrough");
  });

  const handleUpstreamMessage = async (raw: string): Promise<void> => {
    if (closing) return;
    let msg: CdpMessage;
    try {
      const parsed: unknown = JSON.parse(raw);
      if (!isPlainObject(parsed)) return;
      msg = parsed as CdpMessage;
    } catch {
      return;
    }
    if (typeof msg.id === "number") {
      const pending = pendingUpstream.get(msg.id);
      if (!pending) return;
      pendingUpstream.delete(msg.id);
      if (pending.kind === "internal") return;
      if (pending.kind === "getTargets") {
        if (msg.result?.targetInfos) {
          msg.result.targetInfos = msg.result.targetInfos.filter((info) =>
            tabManager.isTargetInfoAllowed(info),
          );
        }
        sendClient({ ...msg, id: pending.clientId });
        return;
      }
      if (pending.kind === "getBrowserTargetInfo") {
        const rawTid = msg.result?.targetInfo?.targetId;
        const targetId =
          typeof rawTid === "string" && rawTid.length > 0 ? rawTid : "browser";
        sendClient({
          id: pending.clientId,
          result: {
            targetInfo: {
              targetId,
              type: "browser",
              title: "",
              url: "",
              attached: true,
              canAccessOpener: false,
            },
          },
        });
        return;
      }
      if (pending.kind === "attachToTarget") {
        const sid = msg.result?.sessionId;
        if (typeof sid === "string" && sid.length > 0) {
          allowedSessionIds.add(sid);
          if (pending.targetId) sessionToTargetId.set(sid, pending.targetId);
        }
        sendClient({ ...msg, id: pending.clientId });
        return;
      }
      if (typeof msg.result?.sessionId === "string") return;
      if (!hasValidOuterSession(msg)) return;
      sendClient({ ...msg, id: pending.clientId });
      return;
    }
    if (msg.method === "Target.attachedToTarget") {
      if (!hasValidOuterSession(msg)) return;
      const info = msg.params?.targetInfo;
      const sid = msg.params?.sessionId;
      if (typeof sid !== "string" || !sid) return;
      let allowed = tabManager.isTargetInfoAllowed(info);
      if (
        !allowed &&
        info?.browserContextId !== tabManager.getMainBrowserContextId() &&
        tabManager.hasPendingTabCreation()
      ) {
        await tabManager.waitPendingTabCreations();
        if (closing) return;
        allowed = tabManager.isTargetInfoAllowed(info);
      }
      if (allowed) {
        allowedSessionIds.add(sid);
        if (info?.targetId) sessionToTargetId.set(sid, info.targetId);
        sendClient(msg);
        if (info?.targetId) {
          attachedTargetIds.add(info.targetId);
          attachedWaiters.get(info.targetId)?.();
        }
      } else {
        sendInternalDetach(sid);
      }
      return;
    }
    if (msg.method === "Target.detachedFromTarget") {
      if (!hasValidOuterSession(msg)) return;
      const sid = msg.params?.sessionId;
      if (typeof sid !== "string" || !sid || !allowedSessionIds.has(sid)) {
        return;
      }
      const targetId = sessionToTargetId.get(sid);
      sessionToTargetId.delete(sid);
      allowedSessionIds.delete(sid);
      if (targetId && !hasAnySessionForTarget(targetId)) {
        attachedTargetIds.delete(targetId);
      }
      sendClient(msg);
      return;
    }
    if (
      msg.method === "Target.targetCreated" ||
      msg.method === "Target.targetInfoChanged"
    ) {
      if (!hasValidOuterSession(msg)) return;
      if (!tabManager.isTargetInfoAllowed(msg.params?.targetInfo)) return;
      sendClient(msg);
      return;
    }
    if (
      msg.method === "Target.targetDestroyed" ||
      msg.method === "Target.targetCrashed"
    ) {
      if (!hasValidOuterSession(msg)) return;
      const targetId = msg.params?.targetId;
      const wasAllowed = tabManager.isTargetAllowed(targetId);
      if (msg.method === "Target.targetDestroyed" && targetId) {
        attachedTargetIds.delete(targetId);
        deleteSessionsForTarget(targetId);
        tabManager.revokeTarget(targetId);
      }
      if (!wasAllowed) return;
      sendClient(msg);
      return;
    }
    if (!hasValidOuterSession(msg)) return;
    sendClient(msg);
  };

  upstreamWs.on("message", (data, isBinary) => {
    if (closing) return;
    if (isBinary) {
      closeClient(1003, "Binary frames are not supported");
      return;
    }
    const raw = rawDataToUtf8(data);
    const size = Buffer.byteLength(raw, "utf8");
    chainItems += 1;
    chainBytes += size;
    if (
      !upstreamPaused &&
      (chainItems >= MAX_UPSTREAM_CHAIN_ITEMS ||
        chainBytes >= MAX_UPSTREAM_CHAIN_BYTES)
    ) {
      upstreamPaused = true;
      upstreamWs.pause();
    }
    if (
      chainItems > MAX_UPSTREAM_CHAIN_ITEMS * 2 ||
      chainBytes > UPSTREAM_CHAIN_HARD_BYTES
    ) {
      closeClient(1011, "Upstream message queue overflow");
      return;
    }
    upstreamChain = upstreamChain
      .then(() => handleUpstreamMessage(raw))
      .catch(() => undefined)
      .finally(() => {
        chainItems -= 1;
        chainBytes -= size;
        if (
          upstreamPaused &&
          !closing &&
          chainItems <= MAX_UPSTREAM_CHAIN_ITEMS / 2 &&
          chainBytes <= MAX_UPSTREAM_CHAIN_BYTES / 2
        ) {
          upstreamPaused = false;
          upstreamWs.resume();
        }
      });
  });

  clientWs.on("close", cleanup);
  clientWs.on("error", cleanup);
  upstreamWs.on("close", cleanup);
  upstreamWs.on("error", cleanup);
}
