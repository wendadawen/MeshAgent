// CDP 浏览器级顶层 Target.* / Browser.close 控制指令分发（从 cdpBridge.ts 拆出以保持单文件精简）。

import { sanitizeNavigationUrl } from "./browserSecurity.js";
import type { BrowserTabManager } from "./browserManager.js";
import { isSafeCdpToken } from "./cdpHelpers.js";
import type { CdpMessage } from "./cdpPageBridge.js";

export interface BrowserTargetDispatchCtx {
  tabManager: BrowserTabManager;
  ownerId: string | null;
  allowedSessionIds: ReadonlySet<string>;
  isClosing: () => boolean;
  sendClient: (obj: unknown) => void;
  forwardUpstream: (
    msg: CdpMessage & { id: number },
    kind: "getTargets" | "attachToTarget" | "passthrough",
    targetId?: string,
  ) => boolean;
  waitTargetAttached: (
    targetId: string | null,
    timeoutMs?: number,
  ) => Promise<void>;
  closeOrphanTab: (tab: {
    id: string;
    targetId: string | null;
  }) => Promise<void>;
}

/** 处理受控的顶层 Target.* / Browser.close 指令；返回 true 表示已消费。 */
export async function dispatchTopLevelControlMethod(
  validMsg: CdpMessage & { id: number },
  ctx: BrowserTargetDispatchCtx,
): Promise<boolean> {
  const { tabManager, sendClient, isClosing } = ctx;
  const method = validMsg.method;
  if (method === "Browser.close") {
    sendClient({ id: validMsg.id, result: {} });
    return true;
  }
  if (method === "Target.createBrowserContext") {
    sendClient({
      id: validMsg.id,
      result: { browserContextId: tabManager.createIsolatedContext() },
    });
    return true;
  }
  if (method === "Target.getBrowserContexts") {
    sendClient({
      id: validMsg.id,
      result: { browserContextIds: tabManager.listIsolatedContextIds() },
    });
    return true;
  }
  if (method === "Target.disposeBrowserContext") {
    const ctxId = validMsg.params?.browserContextId;
    if (typeof ctxId !== "string" || !isSafeCdpToken(ctxId)) {
      sendClient({
        id: validMsg.id,
        error: { code: -32602, message: "Invalid browserContextId" },
      });
      return true;
    }
    const disposed = await tabManager.disposeIsolatedContext(ctxId);
    if (isClosing()) return true;
    if (!disposed) {
      sendClient({
        id: validMsg.id,
        error: {
          code: -32000,
          message: "Forbidden: browserContextId not owned",
        },
      });
      return true;
    }
    sendClient({ id: validMsg.id, result: {} });
    return true;
  }
  if (method === "Target.createTarget") {
    try {
      const rawCtxId = validMsg.params?.browserContextId;
      let browserContextId: string | null = null;
      if (rawCtxId !== undefined && rawCtxId !== "") {
        if (typeof rawCtxId !== "string" || !isSafeCdpToken(rawCtxId)) {
          sendClient({
            id: validMsg.id,
            error: { code: -32602, message: "Invalid browserContextId" },
          });
          return true;
        }
        if (rawCtxId === tabManager.getMainBrowserContextId()) {
          sendClient({
            id: validMsg.id,
            error: {
              code: -32000,
              message: "Forbidden: browserContextId belongs to main window",
            },
          });
          return true;
        }
        if (!tabManager.hasIsolatedContext(rawCtxId)) {
          sendClient({
            id: validMsg.id,
            error: {
              code: -32000,
              message: "Forbidden: browserContextId not registered",
            },
          });
          return true;
        }
        browserContextId = rawCtxId;
      }
      const targetUrl = sanitizeNavigationUrl(
        validMsg.params?.url,
        tabManager.getBlockedPorts(),
      );
      const tab = await tabManager.createTab(targetUrl, {
        activate: true,
        sessionId: ctx.ownerId,
        fromAutomation: true,
        browserContextId,
      });
      if (isClosing()) {
        await ctx.closeOrphanTab(tab);
        return true;
      }
      await ctx.waitTargetAttached(tab.targetId, 1500);
      if (isClosing()) {
        await ctx.closeOrphanTab(tab);
        return true;
      }
      sendClient({ id: validMsg.id, result: { targetId: tab.targetId } });
    } catch (err) {
      if (isClosing()) return true;
      sendClient({
        id: validMsg.id,
        error: {
          code: -32000,
          message: err instanceof Error ? err.message : String(err),
        },
      });
    }
    return true;
  }
  if (method === "Target.closeTarget") {
    const targetId = validMsg.params?.targetId;
    if (!targetId || !tabManager.hasTargetId(targetId)) {
      sendClient({
        id: validMsg.id,
        error: {
          code: -32000,
          message: "Forbidden: cannot close non-browser target",
        },
      });
      return true;
    }
    const ok = await tabManager.closeTabByTargetId(targetId);
    if (isClosing()) return true;
    sendClient({ id: validMsg.id, result: { success: ok } });
    return true;
  }
  if (method === "Target.activateTarget") {
    const targetId = validMsg.params?.targetId;
    if (!targetId || !tabManager.hasTargetId(targetId)) {
      sendClient({
        id: validMsg.id,
        error: { code: -32000, message: "Forbidden: target not owned" },
      });
      return true;
    }
    tabManager.activateByTargetId(targetId, true);
    sendClient({ id: validMsg.id, result: {} });
    return true;
  }
  if (method === "Target.attachToTarget") {
    const targetId = validMsg.params?.targetId;
    if (!tabManager.isTargetAllowed(targetId)) {
      sendClient({
        id: validMsg.id,
        error: { code: -32000, message: "Forbidden: target not owned" },
      });
      return true;
    }
    ctx.forwardUpstream(validMsg, "attachToTarget", targetId);
    return true;
  }
  if (method === "Target.detachFromTarget") {
    const sid = validMsg.params?.sessionId;
    if (typeof sid !== "string" || !ctx.allowedSessionIds.has(sid)) {
      sendClient({
        id: validMsg.id,
        error: { code: -32000, message: "Forbidden: sessionId not owned" },
      });
      return true;
    }
    ctx.forwardUpstream(validMsg, "passthrough");
    return true;
  }
  if (method === "Target.getTargetInfo") {
    const targetId = validMsg.params?.targetId;
    if (!targetId || !tabManager.isTargetAllowed(targetId)) {
      sendClient({
        id: validMsg.id,
        error: { code: -32000, message: "Forbidden: target not owned" },
      });
      return true;
    }
    ctx.forwardUpstream(validMsg, "passthrough");
    return true;
  }
  if (method === "Target.getTargets") {
    ctx.forwardUpstream(validMsg, "getTargets");
    return true;
  }
  return false;
}
