// 右侧面板原生 Chromium 多标签管理器：基于 Electron WebContentsView + 独立分区，
// 实现 120Hz 原生渲染、原子级 browserContextId 隔离、独立内存上下文与完整安全防线。

import { session, type BrowserWindow, WebContentsView } from "electron";
import { PageWork } from "./pageWork.js";
import { BrowserTargetScope } from "./browserContexts.js";
import {
  BlockedPortRegistry,
  BROWSER_PARTITION,
  installBrowserPartitionSecurity,
  sanitizeNavigationUrl,
} from "./browserSecurity.js";
import {
  attachTabListeners,
  destroyOrphanView,
  resolveTargetInfoForWebContents,
  type CdpTargetInfoLike,
  type TabEventContext,
} from "./browserTabEvents.js";
import type {
  DesktopBrowserBounds,
  DesktopBrowserState,
  DesktopNavAction,
} from "./types.js";

export type { CdpTargetInfoLike };
export { resolveTargetInfoForWebContents, sanitizeNavigationUrl };

export interface RemoteSessionTab {
  id: string;
  targetId: string | null;
  title: string;
  url: string;
  active: boolean;
  crashed: boolean;
  webContents: Electron.WebContents;
}

interface ManagedTab extends TabEventContext {
  work: PageWork;
  reclaimable: boolean;
  lastUsed: number;
}

interface CreateTabOptions {
  activate?: boolean;
  sessionId?: string | null;
  fromAutomation?: boolean;
  browserContextId?: string | null;
  partition?: string;
}

const SESSION_KEY_NONE = "";
const normalizeSessionId = (raw?: string | null): string | null => {
  const s = (raw ?? "").trim();
  return s ? s : null;
};
const sessionMapKey = (sessionId: string | null): string =>
  sessionId ?? SESSION_KEY_NONE;

export class BrowserTabManager {
  private readonly win: BrowserWindow;
  private readonly onStateChanged: (state: DesktopBrowserState) => void;
  private readonly blockedPorts: BlockedPortRegistry;
  private readonly tabs: ManagedTab[] = [];
  private currentSessionId: string | null = null;
  private readonly activeBySession = new Map<string, string>();
  private bounds: DesktopBrowserBounds = { x: 0, y: 0, width: 1, height: 1 };
  private visible = false;
  private seq = 1;
  private readonly scope: BrowserTargetScope;
  private readonly pendingCreations = new Set<Promise<void>>();
  private closeAllEpoch = 0;
  private readonly sessionCloseEpoch = new Map<string, number>();

  constructor(
    win: BrowserWindow,
    onStateChanged: (state: DesktopBrowserState) => void,
    blockedPorts = new BlockedPortRegistry(),
  ) {
    this.win = win;
    this.onStateChanged = onStateChanged;
    this.blockedPorts = blockedPorts;
    this.scope = new BrowserTargetScope((partition) => {
      installBrowserPartitionSecurity(session.fromPartition(partition), () =>
        this.blockedPorts.ports(),
      );
    });
    // 预先在默认浏览器分区上安装权限/下载/SSRF 安全防线。
    installBrowserPartitionSecurity(
      session.fromPartition(BROWSER_PARTITION),
      () => this.blockedPorts.ports(),
    );
  }

  setMainTargetInfo(info: CdpTargetInfoLike | null): void {
    this.scope.setMainTargetInfo(info);
  }

  getMainBrowserContextId(): string | null {
    return this.scope.getMainBrowserContextId();
  }

  getBlockedPorts(): ReadonlySet<number> {
    return this.blockedPorts.ports();
  }

  getOwnedTargetIds(): ReadonlySet<string> {
    return this.scope.getOwnedTargetIds();
  }

  hasTargetId(targetId: string | undefined): boolean {
    return this.scope.hasTargetId(targetId);
  }

  hasPendingTabCreation(): boolean {
    return this.pendingCreations.size > 0;
  }

  async waitPendingTabCreations(): Promise<void> {
    if (this.pendingCreations.size === 0) return;
    await Promise.allSettled(Array.from(this.pendingCreations));
  }

  isTargetAllowed(targetId: string | undefined): boolean {
    return this.scope.isTargetAllowed(targetId);
  }

  isTargetInfoAllowed(info: CdpTargetInfoLike | undefined): boolean {
    return this.scope.isTargetInfoAllowed(info);
  }

  revokeTarget(targetId: string): void {
    this.scope.deleteTargetCascade(targetId);
  }

  createIsolatedContext(): string {
    return this.scope.createIsolatedContext();
  }

  hasIsolatedContext(contextId: string): boolean {
    return this.scope.hasIsolatedContext(contextId);
  }

  listIsolatedContextIds(): string[] {
    return this.scope.listIsolatedContextIds();
  }

  async disposeIsolatedContext(contextId: string): Promise<boolean> {
    const disposed = this.scope.takeContextForDispose(contextId);
    if (!disposed) return false;
    const { partition, revokedTargetIds } = disposed;
    const ids = this.tabs
      .filter(
        (tab) =>
          tab.requestedContextId === contextId ||
          (tab.targetId !== null && revokedTargetIds.has(tab.targetId)),
      )
      .map((tab) => tab.id);
    try {
      for (const id of ids) {
        try {
          await this.closeTab(id);
        } catch {
          // 单个标签销毁异常不阻断其余标签与存储清理
        }
      }
    } finally {
      try {
        await session.fromPartition(partition).clearStorageData();
      } catch {
        // 忽略清理异常
      }
    }
    return true;
  }

  beginCommand(targetId: string, method: string): (() => void) | undefined {
    const tab = this.tabs.find((t) => t.targetId === targetId);
    if (!tab || tab.view.webContents.isDestroyed()) return;
    tab.lastUsed = Date.now();
    return tab.work.begin(method);
  }

  private getSessionEpoch(sessionId: string | null): number {
    return this.sessionCloseEpoch.get(sessionMapKey(sessionId)) ?? 0;
  }

  private resolveActiveIdFor(sessionId: string | null): string | null {
    const key = sessionMapKey(sessionId);
    const saved = this.activeBySession.get(key);
    if (
      saved &&
      this.tabs.some((t) => t.id === saved && t.sessionId === sessionId)
    ) {
      return saved;
    }
    const fallback =
      this.tabs.find((t) => t.sessionId === sessionId)?.id ?? null;
    if (fallback) this.activeBySession.set(key, fallback);
    else this.activeBySession.delete(key);
    return fallback;
  }

  targetMetadata(targetId: string) {
    const tab = this.tabs.find((t) => t.targetId === targetId);
    return {
      meshOwner: tab?.sessionId ?? null,
      meshLastUsed: tab?.lastUsed ?? 0,
      meshReclaimable: Boolean(tab?.reclaimable &&
        this.resolveActiveIdFor(tab.sessionId) !== tab.id &&
        !tab.view.webContents.isFocused()),
    };
  }

  getSessionTabsForRemote(ownerId: string): RemoteSessionTab[] {
    const owner = normalizeSessionId(ownerId);
    if (!owner) return [];
    const scoped = this.tabs.filter(
      (tab) => tab.sessionId === owner && !tab.view.webContents.isDestroyed(),
    );
    if (scoped.length === 0) return [];
    const savedActive = this.activeBySession.get(owner);
    const activeId =
      savedActive && scoped.some((tab) => tab.id === savedActive)
        ? savedActive
        : scoped[0].id;
    return scoped.map((tab) => ({
      id: tab.id,
      targetId: tab.targetId,
      title: tab.title || tab.url || "新标签页",
      url: tab.url,
      active: tab.id === activeId,
      crashed: tab.crashed,
      webContents: tab.view.webContents,
    }));
  }

  snapshot(): DesktopBrowserState {
    const activeBySession: Record<string, string> = {};
    for (const [k, v] of this.activeBySession) {
      if (
        this.tabs.some((t) => t.id === v && sessionMapKey(t.sessionId) === k)
      ) {
        activeBySession[k] = v;
      }
    }
    return {
      activeId: this.resolveActiveIdFor(this.currentSessionId),
      activeSessionId: this.currentSessionId,
      activeBySession,
      visible: this.visible,
      tabs: this.tabs.map((tab) => ({
        id: tab.id,
        sessionId: tab.sessionId,
        title: tab.title || tab.url || "新标签页",
        url: tab.url,
        loading: tab.loading,
        crashed: tab.crashed,
        canGoBack: tab.canGoBack,
        canGoForward: tab.canGoForward,
      })),
    };
  }

  private emitState(): void {
    this.onStateChanged(this.snapshot());
  }

  private applyLayout(): void {
    if (this.win.isDestroyed()) return;
    const width = Math.max(0, Math.round(this.bounds.width));
    const height = Math.max(0, Math.round(this.bounds.height));
    const hasArea = width >= 2 && height >= 2;
    const x = Math.max(0, Math.round(this.bounds.x));
    const y = Math.max(0, Math.round(this.bounds.y));
    const shownId = this.resolveActiveIdFor(this.currentSessionId);

    for (const tab of this.tabs) {
      const show =
        this.visible &&
        hasArea &&
        tab.sessionId === this.currentSessionId &&
        !tab.crashed && tab.id === shownId;
      tab.work.setVisible(show);
      if (show) {
        tab.view.setBounds({ x, y, width, height });
      }
    }
  }

  setActiveSession(sessionId: string | null): void {
    const next = normalizeSessionId(sessionId);
    if (this.currentSessionId === next) return;
    this.currentSessionId = next;
    this.applyLayout();
    this.emitState();
  }

  setBounds(bounds: DesktopBrowserBounds): void {
    this.bounds = bounds;
    this.applyLayout();
  }

  setVisible(visible: boolean): void {
    const next = Boolean(visible);
    const changed = this.visible !== next;
    this.visible = next;
    this.applyLayout();
    if (changed) this.emitState();
  }

  private cleanupView(
    view: WebContentsView,
    attached: boolean,
    targetId: string | null,
  ): void {
    this.scope.deleteOwnedTarget(targetId);
    destroyOrphanView(this.win, view, attached);
  }

  private bindTabEvents(tab: ManagedTab): void {
    attachTabListeners(tab, {
      getMainWindow: () => this.win,
      getBlockedPorts: () => this.blockedPorts.ports(),
      getCurrentSessionId: () => this.currentSessionId,
      getSessionTabCount: (sid) =>
        this.tabs.filter((t) => t.sessionId === sid).length,
      onUserFocus: () => { tab.reclaimable = false; },
      onHealthChanged: () => { this.applyLayout(); this.emitState(); },
      onMetaChanged: () => this.emitState(),
      onDestroyed: (tabId) => {
        const idx = this.tabs.findIndex((item) => item.id === tabId);
        if (idx < 0) return;
        const [removed] = this.tabs.splice(idx, 1);
        this.scope.deleteOwnedTarget(removed.targetId);
        const key = sessionMapKey(removed.sessionId);
        if (this.activeBySession.get(key) === tabId) {
          this.activeBySession.delete(key);
          this.resolveActiveIdFor(removed.sessionId);
        }
        this.applyLayout();
        this.emitState();
      },
      onOpenPopup: (url, opts) => {
        void this.createTab(url, opts).catch(() => undefined);
      },
    });
  }

  async createTab(
    rawUrl?: string,
    options: CreateTabOptions = {},
  ): Promise<{ id: string; targetId: string | null; url: string }> {
    const activate = options.activate ?? true;
    const ownerSessionId =
      options.sessionId !== undefined
        ? normalizeSessionId(options.sessionId)
        : this.currentSessionId;
    const requestedContextId = options.browserContextId?.trim() || null;
    if (
      requestedContextId &&
      requestedContextId === this.scope.getMainBrowserContextId()
    ) {
      throw new Error("禁止在主窗口 browserContextId 中创建浏览器标签");
    }
    if (
      requestedContextId &&
      !this.scope.hasIsolatedContext(requestedContextId)
    ) {
      throw new Error("未登记的隔离 browserContextId");
    }
    const partition =
      options.partition ??
      (requestedContextId
        ? this.scope.ensureIsolatedPartition(requestedContextId)
        : BROWSER_PARTITION);
    installBrowserPartitionSecurity(session.fromPartition(partition), () =>
      this.blockedPorts.ports(),
    );
    const targetUrl = sanitizeNavigationUrl(rawUrl, this.blockedPorts.ports());
    const id = `tab-${this.seq++}`;
    const closeEpoch = this.closeAllEpoch;
    const sessionEpoch = this.getSessionEpoch(ownerSessionId);

    const view = new WebContentsView({
      webPreferences: {
        partition,
        contextIsolation: true,
        nodeIntegration: false,
        sandbox: true,
        focusOnNavigation: false,
      },
    });
    view.setVisible(false);
    const {width, height} = this.bounds;
    view.setBounds(width >= 2 && height >= 2
      ? { x: 0, y: 0, width: Math.round(width), height: Math.round(height) }
      : { x: 0, y: 0, width: 1280, height: 800 });
    const wc = view.webContents;
    let targetId: string | null = null;
    let attachedToWindow = false;
    let doneResolve: () => void = () => undefined;
    const creationMarker = new Promise<void>((resolve) => {
      doneResolve = resolve;
    });
    this.pendingCreations.add(creationMarker);

    try {
      // 关键修复：先解析 targetInfo 并校验取消/上下文释放状态，再登记归属与 addChildView，防竞态污染白名单或误拆首标签。
      const targetInfo = await resolveTargetInfoForWebContents(wc);
      targetId = targetInfo?.targetId ?? null;
      if (!targetId) throw new Error("无法获取网页目标");
      if (
        this.win.isDestroyed() ||
        wc.isDestroyed() ||
        closeEpoch !== this.closeAllEpoch ||
        sessionEpoch !== this.getSessionEpoch(ownerSessionId)
      ) {
        throw new Error("标签页创建已取消");
      }
      if (
        requestedContextId &&
        !this.scope.hasIsolatedContext(requestedContextId)
      ) {
        throw new Error("隔离上下文已释放");
      }
      this.scope.registerCreatedTarget(targetInfo, requestedContextId);

      this.win.contentView.addChildView(view);
      attachedToWindow = true;

      const tab: ManagedTab = {
        id,
        sessionId: ownerSessionId,
        targetId,
        partition,
        requestedContextId,
        view,
        work: new PageWork(view, this.win),
        reclaimable: Boolean(options.fromAutomation),
        lastUsed: Date.now(),
        title: targetUrl === "about:blank" ? "新标签页" : targetUrl,
        url: targetUrl,
        loading: false,
        crashed: false,
        canGoBack: false,
        canGoForward: false,
      };
      this.tabs.push(tab);
      this.bindTabEvents(tab);

      const key = sessionMapKey(ownerSessionId);
      if (activate || !this.activeBySession.has(key)) {
        this.activeBySession.set(key, id);
      }
      this.applyLayout();
      this.emitState();
    } catch (err) {
      this.cleanupView(view, attachedToWindow, targetId);
      throw err;
    } finally {
      this.pendingCreations.delete(creationMarker);
      doneResolve();
    }

    const finish = this.beginCommand(targetId, "Page.navigate");
    void wc.loadURL(targetUrl).then(finish, finish);
    return { id, targetId, url: targetUrl };
  }

  activateTab(id: string): boolean {
    const tab = this.tabs.find((item) => item.id === id);
    if (!tab) return false;
    tab.reclaimable = false;
    return this.select(tab);
  }

  activateByTargetId(targetId: string): boolean {
    const tab = this.tabs.find((item) => item.targetId === targetId);
    if (!tab) return false;
    return this.select(tab);
  }

  private select(tab: ManagedTab): boolean {
    tab.lastUsed = Date.now();
    this.activeBySession.set(sessionMapKey(tab.sessionId), tab.id);
    if (tab.sessionId === this.currentSessionId) this.applyLayout();
    this.emitState();
    return true;
  }

  activeTab(sessionId?: string | null): ManagedTab | null {
    const targetSession =
      sessionId !== undefined
        ? normalizeSessionId(sessionId)
        : this.currentSessionId;
    const activeId = this.resolveActiveIdFor(targetSession);
    return activeId
      ? (this.tabs.find((item) => item.id === activeId) ?? null)
      : null;
  }

  async navigateActive(
    rawUrl: string,
    sessionId?: string | null,
  ): Promise<void> {
    const safeUrl = sanitizeNavigationUrl(rawUrl, this.blockedPorts.ports());
    const active = this.activeTab(sessionId);
    if (!active) {
      await this.createTab(safeUrl, { activate: true, sessionId });
      return;
    }
    if (!active.view.webContents.isDestroyed()) {
      await active.view.webContents.loadURL(safeUrl).catch(() => undefined);
    }
  }

  navAction(action: DesktopNavAction, sessionId?: string | null): void {
    const wc = this.activeTab(sessionId)?.view.webContents;
    if (!wc || wc.isDestroyed()) return;
    if (action === "back" && wc.navigationHistory.canGoBack()) {
      wc.navigationHistory.goBack();
    } else if (action === "forward" && wc.navigationHistory.canGoForward()) {
      wc.navigationHistory.goForward();
    } else if (action === "reload") {
      wc.reload();
    }
  }

  toggleDevTools(sessionId?: string | null): void {
    const wc = this.activeTab(sessionId)?.view.webContents;
    if (!wc || wc.isDestroyed()) return;
    if (wc.isDevToolsOpened()) wc.closeDevTools();
    else wc.openDevTools({ mode: "detach", activate: true });
  }

  async closeTab(id: string): Promise<boolean> {
    const idx = this.tabs.findIndex((item) => item.id === id);
    if (idx < 0) return false;
    const [tab] = this.tabs.splice(idx, 1);
    tab.work.dispose();
    this.cleanupView(tab.view, tab.work.attached, tab.targetId);
    const key = sessionMapKey(tab.sessionId);
    if (this.activeBySession.get(key) === id) {
      const sibling =
        this.tabs
          .slice(0, idx)
          .reverse()
          .find((item) => item.sessionId === tab.sessionId) ??
        this.tabs.find((item) => item.sessionId === tab.sessionId) ??
        null;
      if (sibling) this.activeBySession.set(key, sibling.id);
      else this.activeBySession.delete(key);
    }
    this.applyLayout();
    this.emitState();
    return true;
  }

  async closeTabByTargetId(targetId: string): Promise<boolean> {
    const tab = this.tabs.find((item) => item.targetId === targetId);
    return tab ? this.closeTab(tab.id) : false;
  }

  async closeAllTabs(sessionId?: string | null): Promise<void> {
    const scoped =
      sessionId !== undefined ? normalizeSessionId(sessionId) : undefined;
    if (scoped === undefined) {
      this.closeAllEpoch += 1;
    } else {
      const key = sessionMapKey(scoped);
      this.sessionCloseEpoch.set(
        key,
        (this.sessionCloseEpoch.get(key) ?? 0) + 1,
      );
    }
    const ids = this.tabs
      .filter((tab) => scoped === undefined || tab.sessionId === scoped)
      .map((tab) => tab.id);
    for (const id of ids) {
      await this.closeTab(id);
    }
  }
}
