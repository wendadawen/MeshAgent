// 内置浏览器标签页事件监听与原生右键菜单（从 browserManager 拆出以保持职责清晰与单文件体量可控）。

import {
  clipboard,
  Menu,
  type BrowserWindow,
  type MenuItemConstructorOptions,
  type WebContentsView,
} from "electron";
import {
  attachTabNavigationGuards,
  sanitizeNavigationUrl,
} from "./browserSecurity.js";

export const MAX_TABS_PER_SESSION = 24;

export interface CdpTargetInfoLike {
  targetId?: string;
  type?: string;
  browserContextId?: string;
  openerId?: string;
}

interface TargetInfoCommandResult {
  targetInfo?: CdpTargetInfoLike;
}

export async function resolveTargetInfoForWebContents(
  wc: Electron.WebContents,
  timeoutMs = 2000,
): Promise<CdpTargetInfoLike | null> {
  if (wc.isDestroyed()) return null;
  const alreadyAttached = wc.debugger.isAttached();
  if (!alreadyAttached) {
    wc.debugger.attach("1.3");
  }
  let timer: ReturnType<typeof setTimeout> | null = null;
  try {
    const cmd = wc.debugger
      .sendCommand("Target.getTargetInfo")
      .catch(() => null) as Promise<TargetInfoCommandResult | null>;
    const res = await Promise.race([
      cmd,
      new Promise<null>((resolve) => {
        timer = setTimeout(() => resolve(null), timeoutMs);
      }),
    ]);
    return res?.targetInfo ?? null;
  } finally {
    if (timer !== null) clearTimeout(timer);
    if (!alreadyAttached && !wc.isDestroyed() && wc.debugger.isAttached()) {
      try {
        wc.debugger.detach();
      } catch {
        // 忽略窗口销毁期间分离调试器异常
      }
    }
  }
}

export function destroyOrphanView(
  win: BrowserWindow,
  view: WebContentsView,
  attached: boolean,
): void {
  if (attached && !win.isDestroyed()) {
    try {
      win.contentView.removeChildView(view);
    } catch {
      // 忽略窗口已销毁时的卸载异常
    }
  }
  try {
    if (!view.webContents.isDestroyed()) {
      view.webContents.close({ waitForBeforeUnload: false });
    }
  } catch {
    // 忽略已销毁视图异常
  }
}

export interface TabEventContext {
  id: string;
  sessionId: string | null;
  targetId: string | null;
  partition: string;
  requestedContextId: string | null;
  view: WebContentsView;
  title: string;
  url: string;
  loading: boolean;
  crashed: boolean;
  canGoBack: boolean;
  canGoForward: boolean;
}

export interface TabEventCallbacks {
  getMainWindow: () => BrowserWindow;
  getBlockedPorts: () => ReadonlySet<number>;
  getCurrentSessionId: () => string | null;
  getSessionTabCount: (sessionId: string | null) => number;
  onUserFocus: () => void;
  onMetaChanged: () => void;
  onHealthChanged: () => void;
  onDestroyed: (tabId: string) => void;
  onOpenPopup: (
    url: string,
    options: {
      activate: boolean;
      sessionId: string | null;
      partition: string;
      browserContextId: string | null;
    },
  ) => void;
}

export function attachTabListeners(
  tab: TabEventContext,
  cb: TabEventCallbacks,
): void {
  const wc = tab.view.webContents;
  const syncMeta = () => {
    if (wc.isDestroyed()) return;
    tab.url = wc.getURL() || tab.url;
    tab.title = wc.getTitle() || tab.url || "新标签页";
    tab.canGoBack = wc.navigationHistory.canGoBack();
    tab.canGoForward = wc.navigationHistory.canGoForward();
    cb.onMetaChanged();
  };

  wc.on("focus", () => cb.onUserFocus());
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
  wc.on("did-finish-load", () => {
    if (!tab.crashed) return;
    tab.crashed = false;
    cb.onHealthChanged();
  });
  wc.on("render-process-gone", () => {
    tab.loading = false;
    tab.crashed = true;
    cb.onHealthChanged();
  });
  wc.on("destroyed", () => cb.onDestroyed(tab.id));

  // 拦截 window.open / target=_blank：继承所属会话与隔离分区，并受数量上限保护。
  wc.setWindowOpenHandler(({ url: nextUrl }) => {
    const safe = sanitizeNavigationUrl(nextUrl, cb.getBlockedPorts());
    if (
      safe !== "about:blank" &&
      cb.getSessionTabCount(tab.sessionId) < MAX_TABS_PER_SESSION
    ) {
      cb.onOpenPopup(safe, {
        activate: tab.sessionId === cb.getCurrentSessionId(),
        sessionId: tab.sessionId,
        partition: tab.partition,
        browserContextId: tab.requestedContextId,
      });
    }
    return { action: "deny" };
  });

  attachTabNavigationGuards(wc, cb.getBlockedPorts);

  wc.on("context-menu", (_event, params) => {
    const win = cb.getMainWindow();
    if (win.isDestroyed()) return;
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
      { label: "检查元素", click: () => wc.inspectElement(params.x, params.y) },
    );
    Menu.buildFromTemplate(items).popup({ window: win });
  });
}
