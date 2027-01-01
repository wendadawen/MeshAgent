// CDP 浏览器级 WebSocket 双向隔离桥（单页桥已拆至 cdpPageBridge.ts 并重导出）。

import type { WebSocket } from "ws";
import type { BrowserTabManager } from "./browserManager.js";
import { dispatchTopLevelControlMethod } from "./cdpBridgeTargets.js";
import {
  ALLOWED_TOP_LEVEL_PASSTHROUGH_METHODS,
  createCdpWsPair,
  isForbiddenSessionMethod,
  isPlainObject,
  MAX_PENDING_UPSTREAM,
  MAX_UPSTREAM_CHAIN_BYTES,
  MAX_UPSTREAM_CHAIN_ITEMS,
  PENDING_UPSTREAM_TTL_MS,
  rawDataToUtf8,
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
  finish?: () => void;
}

export function bridgeBrowserWs(
  clientWs: WebSocket,
  upstreamWsUrl: string,
  tabManager: BrowserTabManager,
  ownerId: string | null,
  activeUpstreams: Set<WebSocket>,
): void {
  const pendingUpstream = new Map<number, PendingEntry>();
  let nextUpstreamId = 1;
  const allowedSessionIds = new Set<string>();
  const sessionToTargetId = new Map<string, string>();
  const attachedTargetIds = new Set<string>();
  const attachedWaiters = new Map<string, () => void>();
  let autoAttachEnabled = false;
  let upstreamChain: Promise<void> = Promise.resolve();
  let chainItems = 0;
  let chainBytes = 0;
  let upstreamPaused = false;

  const prunePendingUpstream = (now = Date.now()) => {
    for (const [id, entry] of pendingUpstream) {
      if (now - entry.createdAt >= PENDING_UPSTREAM_TTL_MS) {
        entry.finish?.();
        pendingUpstream.delete(id);
      }
    }
  };
  const pruneTimer = setInterval(() => prunePendingUpstream(), 15_000);
  pruneTimer.unref?.();

  const pair = createCdpWsPair(clientWs, upstreamWsUrl, activeUpstreams, () => {
    clearInterval(pruneTimer);
    for (const done of attachedWaiters.values()) done();
    attachedWaiters.clear();
    attachedTargetIds.clear();
    sessionToTargetId.clear();
    for (const entry of pendingUpstream.values()) entry.finish?.();
    pendingUpstream.clear();
    allowedSessionIds.clear();
  });
  const { upstreamWs, isClosing, closeClient, sendClient, sendUpstream } = pair;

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
      finish:
        targetId && msg.sessionId && msg.method
          ? tabManager.beginCommand(targetId, msg.method)
          : undefined,
      kind,
      targetId,
      createdAt: Date.now(),
    });
    const ok = sendUpstream(JSON.stringify({ ...msg, id: upstreamId }));
    if (!ok) {
      pendingUpstream.get(upstreamId)?.finish?.();
      pendingUpstream.delete(upstreamId);
    }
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
    if (!autoAttachEnabled || !targetId || attachedTargetIds.has(targetId)) {
      return Promise.resolve();
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        attachedWaiters.delete(targetId);
        reject(new Error("等待网页附着超时"));
      }, timeoutMs);
      attachedWaiters.set(targetId, () => {
        clearTimeout(timer);
        attachedWaiters.delete(targetId);
        resolve();
      });
    });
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

  clientWs.on("message", async (data, isBinary) => {
    const validMsg = pair.parseClientFrame<CdpMessage>(data, isBinary);
    if (!validMsg) return;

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
        const target = sessionToTargetId.get(validMsg.sessionId);
        if (target) tabManager.activateByTargetId(target);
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
      forwardUpstream(
        validMsg,
        "passthrough",
        sessionToTargetId.get(validMsg.sessionId),
      );
      return;
    }

    const method = validMsg.method;
    const handled = await dispatchTopLevelControlMethod(validMsg, {
      tabManager,
      ownerId,
      allowedSessionIds,
      isClosing,
      sendClient,
      forwardUpstream,
      waitTargetAttached,
      closeOrphanTab,
    });
    if (handled || isClosing()) return;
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
    if (method === "Target.setAutoAttach") {
      autoAttachEnabled = Boolean(validMsg.params?.autoAttach);
      if (validMsg.params) {
        validMsg.params = { ...validMsg.params, waitForDebuggerOnStart: false };
      }
    }
    forwardUpstream(validMsg, "passthrough");
  });

  const tagPage = (
    info: import("./browserManager.js").CdpTargetInfoLike | undefined,
  ) => {
    if (info?.type === "page" && info.targetId) {
      Object.assign(info, tabManager.targetMetadata(info.targetId));
    }
  };

  const handleUpstreamMessage = async (raw: string): Promise<void> => {
    if (isClosing()) return;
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
      pending.finish?.();
      if (pending.kind === "internal") return;
      if (pending.kind === "getTargets") {
        if (msg.result?.targetInfos) {
          msg.result.targetInfos = msg.result.targetInfos.filter((info) =>
            tabManager.isTargetInfoAllowed(info),
          );
          msg.result.targetInfos.forEach(tagPage);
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
      // 已有标签的分区可提前通过校验，须等创建完成后再读取真实的会话归属。
      if (
        (info?.type === "page" || !tabManager.isTargetInfoAllowed(info)) &&
        info?.browserContextId !== tabManager.getMainBrowserContextId() &&
        tabManager.hasPendingTabCreation()
      ) {
        await tabManager.waitPendingTabCreations();
        if (isClosing()) return;
      }
      if (tabManager.isTargetInfoAllowed(info)) {
        tagPage(info);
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
      tagPage(msg.params?.targetInfo);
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
    if (isClosing()) return;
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
          !isClosing() &&
          chainItems <= MAX_UPSTREAM_CHAIN_ITEMS / 2 &&
          chainBytes <= MAX_UPSTREAM_CHAIN_BYTES / 2
        ) {
          upstreamPaused = false;
          upstreamWs.resume();
        }
      });
  });
}
