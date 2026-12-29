// 浏览器目标与隔离内存上下文归属跟踪器（零运行时 Electron 依赖，可直接由 Node 单测覆盖）。

import crypto from "node:crypto";
import type { CdpTargetInfoLike } from "./browserTabEvents.js";

const ISOLATED_PARTITION_PREFIX = "meshagent-browser-ctx-";

export interface DisposedContextResult {
  partition: string;
  revokedTargetIds: Set<string>;
}

export class BrowserTargetScope {
  private readonly onPartitionCreated: (partition: string) => void;
  private mainTargetId: string | null = null;
  private mainBrowserContextId: string | null = null;
  private readonly ownedTargetIds = new Set<string>();
  private readonly knownSubTargets = new Set<string>();
  private readonly allowedContextIds = new Set<string>();
  private readonly isolatedPartitions = new Map<string, string>();
  private readonly isolatedChromiumContextIds = new Map<string, string>();
  private readonly targetToChromiumCtx = new Map<string, string>();
  private readonly chromiumCtxToOwnedPages = new Map<string, Set<string>>();
  private readonly chromiumCtxToSubTargets = new Map<string, Set<string>>();
  private readonly openerToSubTargets = new Map<string, Set<string>>();
  private readonly subTargetToOpener = new Map<string, string>();

  constructor(
    onPartitionCreated: (partition: string) => void = () => undefined,
  ) {
    this.onPartitionCreated = onPartitionCreated;
  }

  setMainTargetInfo(info: CdpTargetInfoLike | null): void {
    this.mainTargetId = info?.targetId ?? null;
    this.mainBrowserContextId = info?.browserContextId ?? null;
  }

  getMainBrowserContextId(): string | null {
    return this.mainBrowserContextId;
  }

  getOwnedTargetIds(): ReadonlySet<string> {
    return this.ownedTargetIds;
  }

  hasTargetId(targetId: string | undefined): boolean {
    return Boolean(targetId && this.ownedTargetIds.has(targetId));
  }

  private addToIndex(
    map: Map<string, Set<string>>,
    key: string,
    value: string,
  ): void {
    let set = map.get(key);
    if (!set) {
      set = new Set<string>();
      map.set(key, set);
    }
    set.add(value);
  }

  private removeFromIndex(
    map: Map<string, Set<string>>,
    key: string,
    value: string,
  ): void {
    const set = map.get(key);
    if (!set) return;
    set.delete(value);
    if (set.size === 0) map.delete(key);
  }

  private recordOwnedPage(targetId: string, browserContextId?: string): void {
    this.ownedTargetIds.add(targetId);
    if (browserContextId && browserContextId !== this.mainBrowserContextId) {
      this.targetToChromiumCtx.set(targetId, browserContextId);
      this.addToIndex(this.chromiumCtxToOwnedPages, browserContextId, targetId);
    }
  }

  private recordSubTarget(
    targetId: string,
    browserContextId: string,
    openerId?: string,
  ): void {
    this.knownSubTargets.add(targetId);
    this.targetToChromiumCtx.set(targetId, browserContextId);
    this.addToIndex(this.chromiumCtxToSubTargets, browserContextId, targetId);
    if (openerId) {
      const prevOpener = this.subTargetToOpener.get(targetId);
      if (prevOpener && prevOpener !== openerId) {
        this.removeFromIndex(this.openerToSubTargets, prevOpener, targetId);
      }
      this.subTargetToOpener.set(targetId, openerId);
      this.addToIndex(this.openerToSubTargets, openerId, targetId);
    }
  }

  addOwnedTarget(targetId: string, browserContextId?: string): void {
    this.recordOwnedPage(targetId, browserContextId);
  }

  /** 级联删除目标及其全部经 openerId 派生的子目标白名单索引，杜绝集合泄漏。 */
  deleteTargetCascade(rootTargetId: string | null): Set<string> {
    const revoked = new Set<string>();
    if (!rootTargetId) return revoked;
    const queue = [rootTargetId];
    while (queue.length > 0) {
      const current = queue.shift();
      if (!current || revoked.has(current)) continue;
      revoked.add(current);
      this.ownedTargetIds.delete(current);
      this.knownSubTargets.delete(current);

      const ctxId = this.targetToChromiumCtx.get(current);
      if (ctxId) {
        this.targetToChromiumCtx.delete(current);
        this.removeFromIndex(this.chromiumCtxToOwnedPages, ctxId, current);
        this.removeFromIndex(this.chromiumCtxToSubTargets, ctxId, current);
      }
      const prevOpener = this.subTargetToOpener.get(current);
      if (prevOpener) {
        this.subTargetToOpener.delete(current);
        this.removeFromIndex(this.openerToSubTargets, prevOpener, current);
      }
      const children = this.openerToSubTargets.get(current);
      if (children) {
        this.openerToSubTargets.delete(current);
        for (const childId of children) {
          this.subTargetToOpener.delete(childId);
          queue.push(childId);
        }
      }
    }
    return revoked;
  }

  deleteOwnedTarget(targetId: string | null): void {
    this.deleteTargetCascade(targetId);
  }

  isTargetAllowed(targetId: string | undefined): boolean {
    if (!targetId || targetId === this.mainTargetId) return false;
    return (
      this.ownedTargetIds.has(targetId) || this.knownSubTargets.has(targetId)
    );
  }

  isTargetInfoAllowed(info: CdpTargetInfoLike | undefined): boolean {
    if (!info?.targetId || info.targetId === this.mainTargetId) return false;
    const ctxId = info.browserContextId;
    if (this.mainBrowserContextId && ctxId === this.mainBrowserContextId) {
      return false;
    }
    if (ctxId && this.allowedContextIds.has(ctxId)) {
      if (info.type === "page") {
        this.recordOwnedPage(info.targetId, ctxId);
      } else {
        this.recordSubTarget(info.targetId, ctxId, info.openerId);
      }
      return true;
    }
    if (this.ownedTargetIds.has(info.targetId)) return true;
    // openerId 命中时必须存在且严格匹配 opener 所属非主窗口上下文，防止产生无法回收的孤儿白名单。
    if (info.openerId && this.ownedTargetIds.has(info.openerId)) {
      const openerCtx = this.targetToChromiumCtx.get(info.openerId);
      if (!ctxId || !openerCtx || ctxId !== openerCtx) return false;
      this.recordSubTarget(info.targetId, openerCtx, info.openerId);
      return true;
    }
    return false;
  }

  createIsolatedContext(): string {
    const contextId = `mesh-ctx-${crypto.randomUUID()}`;
    this.ensureIsolatedPartition(contextId);
    return contextId;
  }

  hasIsolatedContext(contextId: string): boolean {
    return this.isolatedPartitions.has(contextId);
  }

  listIsolatedContextIds(): string[] {
    return Array.from(this.isolatedPartitions.keys());
  }

  ensureIsolatedPartition(contextId: string): string {
    const existing = this.isolatedPartitions.get(contextId);
    if (existing) return existing;
    // 无 persist: 前缀 => 严格内存隔离分区，绝不与 persist:meshagent-browser 共享 Cookie/存储。
    const hash = crypto
      .createHash("sha256")
      .update(contextId)
      .digest("hex")
      .slice(0, 24);
    const partition = `${ISOLATED_PARTITION_PREFIX}${hash}`;
    this.isolatedPartitions.set(contextId, partition);
    this.onPartitionCreated(partition);
    return partition;
  }

  registerCreatedTarget(
    targetInfo: CdpTargetInfoLike | null,
    requestedContextId: string | null,
  ): void {
    const chromiumCtxId = targetInfo?.browserContextId;
    const isNonMainCtx =
      Boolean(chromiumCtxId) && chromiumCtxId !== this.mainBrowserContextId;
    if (chromiumCtxId && isNonMainCtx) {
      this.allowedContextIds.add(chromiumCtxId);
      if (requestedContextId) {
        this.isolatedChromiumContextIds.set(requestedContextId, chromiumCtxId);
      }
    }
    if (targetInfo?.targetId) {
      this.recordOwnedPage(
        targetInfo.targetId,
        isNonMainCtx ? chromiumCtxId : undefined,
      );
    }
  }

  /** 同步摘除隔离上下文、其下全部自动登记的 page/sub target 及派生子目标白名单。 */
  takeContextForDispose(contextId: string): DisposedContextResult | null {
    const partition = this.isolatedPartitions.get(contextId);
    if (!partition) return null;
    this.isolatedPartitions.delete(contextId);
    const revokedTargetIds = new Set<string>();
    const chromiumCtxId = this.isolatedChromiumContextIds.get(contextId);
    if (chromiumCtxId) {
      this.isolatedChromiumContextIds.delete(contextId);
      this.allowedContextIds.delete(chromiumCtxId);
      const ownedPages = Array.from(
        this.chromiumCtxToOwnedPages.get(chromiumCtxId) ?? [],
      );
      const subs = Array.from(
        this.chromiumCtxToSubTargets.get(chromiumCtxId) ?? [],
      );
      this.chromiumCtxToOwnedPages.delete(chromiumCtxId);
      this.chromiumCtxToSubTargets.delete(chromiumCtxId);
      for (const id of [...ownedPages, ...subs]) {
        for (const revokedId of this.deleteTargetCascade(id)) {
          revokedTargetIds.add(revokedId);
        }
      }
    }
    return { partition, revokedTargetIds };
  }
}
