// 右侧面板原生 Chromium 多标签管理器：基于 Electron WebContentsView + 独立持久化分区，
// 实现 120Hz 原生渲染与原子级 browserContextId 隔离（彻底保护主界面窗口）。

import {
  clipboard,
  Menu,
  type BrowserWindow,
  type MenuItemConstructorOptions,
  WebContentsView,
} from "electron";
import type {
  DesktopBrowserBounds,
  DesktopBrowserState,
  DesktopNavAction,
} from "./types.js";

const BROWSER_PARTITION = "persist:meshagent-browser";

export interface CdpTargetInfoLike {
  targetId?: string;
  type?: string;
  browserContextId?: string;
  openerId?: string;
}

export interface RemoteSessionTab {
  id: string;
  targetId: string | null;
  title: string;
  url: string;
  active: boolean;
  webContents: Electron.WebContents;
}

interface ManagedTab {
  id: string;
  sessionId: string | null;
  targetId: string | null;
  view: WebContentsView;
  title: string;
  url: string;
  loading: boolean;
  canGoBack: boolean;
  canGoForward: boolean;
}

const SESSION_KEY_NONE = "";
const normalizeSessionId = (raw?: string | null): string | null => {
  const s = (raw ?? "").trim();
  return s ? s : null;
};
const sessionMapKey = (sessionId: string | null): string =>
  sessionId ?? SESSION_KEY_NONE;

interface TargetInfoCommandResult {
  targetInfo?: CdpTargetInfoLike;
}

export async function resolveTargetInfoForWebContents(
  wc: Electron.WebContents,
): Promise<CdpTargetInfoLike | null> {
  if (wc.isDestroyed()) return null;
  const alreadyAttached = wc.debugger.isAttached();
  if (!alreadyAttached) {
    wc.debugger.attach("1.3");
  }
  try {
    const res = (await wc.debugger.sendCommand(
      "Target.getTargetInfo",
    )) as TargetInfoCommandResult;
    return res.targetInfo ?? null;
  } finally {
    if (!alreadyAttached && !wc.isDestroyed() && wc.debugger.isAttached()) {
      wc.debugger.detach();
    }
  }
}

export function sanitizeNavigationUrl(raw: string | undefined): string {
  const trimmed = (raw ?? "").trim();
  if (!trimmed || trimmed === "about:blank") return "about:blank";
  let candidate = trimmed;
  if (!/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(candidate)) {
    const looksLocal =
      /^(localhost|127\.0\.0\.1|\[::1\])(?::\d+)?(\/|$)/i.test(candidate);
    candidate = `${looksLocal ? "http" : "https"}://${candidate}`;
  }
  try {
    const parsed = new URL(candidate);
    if (parsed.protocol === "http:" || parsed.protocol === "https:") {
      return parsed.href;
    }
  } catch {
    return "about:blank";
  }
  return "about:blank";
}

export class BrowserTabManager {
  private readonly win: BrowserWindow;
  private readonly onStateChanged: (state: DesktopBrowserState) => void;
  private readonly tabs: ManagedTab[] = [];
  private currentSessionId: string | null = null;
  private readonly activeBySession = new Map<string, string>();
  private bounds: DesktopBrowserBounds = { x: 0, y: 0, width: 1, height: 1 };
  private visible = false;
  private seq = 1;
  private mainTargetId: string | null = null;
  private browserContextId: string | null = null;
  private preserveMainFocusUntil = 0;
  private readonly ownedTargetIds = new Set<string>();
  private readonly knownSubTargets = new Set<string>();

  constructor(
    win: BrowserWindow,
    onStateChanged: (state: DesktopBrowserState) => void,
  ) {
    this.win = win;
    this.onStateChanged = onStateChanged;
  }

  setMainTargetId(targetId: string | null): void {
    this.mainTargetId = targetId;
  }

  getOwnedTargetIds(): ReadonlySet<string> {
    return this.ownedTargetIds;
  }

  hasTargetId(targetId: string | undefined): boolean {
    return Boolean(targetId && this.ownedTargetIds.has(targetId));
  }

  isTargetAllowed(targetId: string | undefined): boolean {
    if (!targetId || targetId === this.mainTargetId) return false;
    return this.ownedTargetIds.has(targetId) || this.knownSubTargets.has(targetId);
  }

  isTargetInfoAllowed(info: CdpTargetInfoLike | undefined): boolean {
    if (!info?.targetId || info.targetId === this.mainTargetId) return false;
    // 原子级零竞态隔离：只要属于专属浏览器分区 browserContextId，首帧事件即被放行。
    if (this.browserContextId && info.browserContextId === this.browserContextId) {
      if (info.type === "page") this.ownedTargetIds.add(info.targetId);
      else this.knownSubTargets.add(info.targetId);
      return true;
    }
    if (this.ownedTargetIds.has(info.targetId)) return true;
    if (info.openerId && this.ownedTargetIds.has(info.openerId)) {
      this.knownSubTargets.add(info.targetId);
      return true;
    }
    return false;
  }

  /** AI 自动化操控网页前记录主窗口焦点状态，在短时间窗内阻止子 WebContentsView 抢走输入框光标。 */
  guardMainFocus(durationMs = 450): void {
    if (this.win.isDestroyed()) return;
    if (this.win.webContents.isFocused()) {
      this.preserveMainFocusUntil = Math.max(
        this.preserveMainFocusUntil,
        Date.now() + durationMs,
      );
    }
  }

  private restoreMainFocusIfGuarded(): void {
    if (
      Date.now() < this.preserveMainFocusUntil &&
      !this.win.isDestroyed() &&
      !this.win.webContents.isFocused()
    ) {
      this.win.webContents.focus();
    }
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
    const fallback = this.tabs.find((t) => t.sessionId === sessionId)?.id ?? null;
    if (fallback) this.activeBySession.set(key, fallback);
    else this.activeBySession.delete(key);
    return fallback;
  }

  /** 仅供远端只读抓屏查询当前会话归属的标签页（绝不改动焦点、可见性或内部激活状态）。 */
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
      webContents: tab.view.webContents,
    }));
  }

  snapshot(): DesktopBrowserState {
    const activeBySession: Record<string, string> = {};
    for (const [k, v] of this.activeBySession) {
      if (this.tabs.some((t) => t.id === v && sessionMapKey(t.sessionId) === k)) {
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
        tab.id === shownId;
      tab.view.setVisible(show);
      if (show) {
        tab.view.setBounds({ x, y, width, height });
      }
    }
    this.restoreMainFocusIfGuarded();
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

  async createTab(
    rawUrl?: string,
    options: {
      activate?: boolean;
      sessionId?: string | null;
      fromAutomation?: boolean;
    } = {},
  ): Promise<{ id: string; targetId: string | null; url: string }> {
    const activate = options.activate ?? true;
    const ownerSessionId =
      options.sessionId !== undefined
        ? normalizeSessionId(options.sessionId)
        : this.currentSessionId;
    if (options.fromAutomation) this.guardMainFocus(600);
    const targetUrl = sanitizeNavigationUrl(rawUrl);
    const id = `tab-${this.seq++}`;
    const view = new WebContentsView({
      webPreferences: {
        partition: BROWSER_PARTITION,
        contextIsolation: true,
        nodeIntegration: false,
        sandbox: true,
      },
    });
    if (!this.win.isDestroyed()) {
      this.win.contentView.addChildView(view);
      view.setVisible(false);
    }

    const wc = view.webContents;
    const targetInfo = await resolveTargetInfoForWebContents(wc);
    const targetId = targetInfo?.targetId ?? null;
    if (targetInfo?.browserContextId && !this.browserContextId) {
      this.browserContextId = targetInfo.browserContextId;
    }
    if (targetId) this.ownedTargetIds.add(targetId);

    const tab: ManagedTab = {
      id,
      sessionId: ownerSessionId,
      targetId,
      view,
      title: targetUrl === "about:blank" ? "新标签页" : targetUrl,
      url: targetUrl,
      loading: false,
      canGoBack: false,
      canGoForward: false,
    };
    this.tabs.push(tab);

    const syncMeta = () => {
      if (wc.isDestroyed()) return;
      tab.url = wc.getURL() || tab.url;
      tab.title = wc.getTitle() || tab.url || "新标签页";
      tab.canGoBack = wc.navigationHistory.canGoBack();
      tab.canGoForward = wc.navigationHistory.canGoForward();
      this.emitState();
    };

    wc.on("focus", () => {
      this.restoreMainFocusIfGuarded();
    });
    wc.on("did-start-loading", () => {
      tab.loading = true;
      syncMeta();
    });
    wc.on("did-stop-loading", () => {
      tab.loading = false;
      syncMeta();
    });
    wc.on("did-navigate", syncMeta);
    wc.on("did-navigate-in-page", syncMeta);
    wc.on("page-title-updated", syncMeta);
    wc.on("destroyed", () => {
      const idx = this.tabs.findIndex((item) => item.id === id);
      if (idx >= 0) {
        const [removed] = this.tabs.splice(idx, 1);
        if (targetId) this.ownedTargetIds.delete(targetId);
        const key = sessionMapKey(removed.sessionId);
        if (this.activeBySession.get(key) === id) {
          this.activeBySession.delete(key);
          this.resolveActiveIdFor(removed.sessionId);
        }
        this.applyLayout();
        this.emitState();
      }
    });

    // 拦截 target=_blank / window.open，直接作为同会话面板内新标签打开。
    wc.setWindowOpenHandler(({ url: nextUrl }) => {
      const safe = sanitizeNavigationUrl(nextUrl);
      if (safe !== "about:blank") {
        void this.createTab(safe, {
          activate: true,
          sessionId: tab.sessionId,
        });
      }
      return { action: "deny" };
    });

    // 阻止网页跳转到 file:// 等非法本地协议。
    wc.on("will-navigate", (event, navUrl) => {
      if (!/^https?:\/\//i.test(navUrl) && navUrl !== "about:blank") {
        event.preventDefault();
      }
    });

    // 原生系统右键菜单（前进/后退/刷新/复制粘贴/检查元素）。
    wc.on("context-menu", (_event, params) => {
      if (this.win.isDestroyed()) return;
      const items: MenuItemConstructorOptions[] = [
        {
          label: "后退",
          enabled: wc.navigationHistory.canGoBack(),
          click: () => wc.navigationHistory.goBack(),
        },
        {
          label: "前进",
          enabled: wc.navigationHistory.canGoForward(),
          click: () => wc.navigationHistory.goForward(),
        },
        { label: "重新加载", click: () => wc.reload() },
        { type: "separator" },
      ];
      if (params.selectionText) {
        items.push({
          label: "复制",
          click: () => clipboard.writeText(params.selectionText),
        });
      }
      if (params.isEditable) {
        items.push(
          { role: "cut", label: "剪切" },
          { role: "copy", label: "复制" },
          { role: "paste", label: "粘贴" },
          { role: "selectAll", label: "全选" },
        );
      }
      items.push(
        { type: "separator" },
        {
          label: "检查元素",
          click: () => wc.inspectElement(params.x, params.y),
        },
      );
      Menu.buildFromTemplate(items).popup({ window: this.win });
    });

    const key = sessionMapKey(ownerSessionId);
    if (activate || !this.activeBySession.has(key)) {
      this.activeBySession.set(key, id);
    }
    this.applyLayout();
    this.emitState();

    // 即使是 about:blank 也显式 loadURL 以触发渲染进程提交，确保 Playwright ctx.newPage() 不挂死。
    wc.loadURL(targetUrl).catch(() => undefined);
    this.restoreMainFocusIfGuarded();
    return { id, targetId, url: targetUrl };
  }

  activateTab(id: string): boolean {
    const tab = this.tabs.find((item) => item.id === id);
    if (!tab) return false;
    this.activeBySession.set(sessionMapKey(tab.sessionId), tab.id);
    this.applyLayout();
    this.emitState();
    return true;
  }

  activateByTargetId(targetId: string, fromAutomation = false): boolean {
    const tab = this.tabs.find((item) => item.targetId === targetId);
    if (!tab) return false;
    if (fromAutomation) this.guardMainFocus(450);
    this.activeBySession.set(sessionMapKey(tab.sessionId), tab.id);
    // 后台会话的 AI 切换其内部标签时仅更新该会话记录，绝不打断用户当前查看的其他会话网页。
    if (tab.sessionId === this.currentSessionId) {
      this.applyLayout();
    }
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

  async navigateActive(rawUrl: string, sessionId?: string | null): Promise<void> {
    const safeUrl = sanitizeNavigationUrl(rawUrl);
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
    else wc.openDevTools({ mode: "detach" });
  }

  async closeTab(id: string): Promise<boolean> {
    const idx = this.tabs.findIndex((item) => item.id === id);
    if (idx < 0) return false;
    const [tab] = this.tabs.splice(idx, 1);
    if (tab.targetId) this.ownedTargetIds.delete(tab.targetId);
    if (!this.win.isDestroyed()) {
      try {
        this.win.contentView.removeChildView(tab.view);
      } catch {
        // 忽略窗口已销毁时的卸载异常
      }
    }
    try {
      if (!tab.view.webContents.isDestroyed()) {
        tab.view.webContents.close({ waitForBeforeUnload: false });
      }
    } catch {
      // 忽略已关闭视图异常
    }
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
    const ids = this.tabs
      .filter((tab) => scoped === undefined || tab.sessionId === scoped)
      .map((tab) => tab.id);
    for (const id of ids) {
      await this.closeTab(id);
    }
  }
}
