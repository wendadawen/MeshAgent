// Electron 主窗口 IPC 通道注册（策略与白名单定义见 ipcPolicy.ts）。

import {
  app,
  ipcMain,
  type BrowserWindow,
  type IpcMainEvent,
  type IpcMainInvokeEvent,
} from "electron";
import type { BrowserTabManager } from "./browserManager.js";
import type { BlockedPortRegistry } from "./browserSecurity.js";
import type { DesktopCoreClient } from "./coreClient.js";
import {
  ALLOWED_CORE_RPC_METHODS,
  APP_SCHEME,
  isAllowedCoreRpcMethod,
  isAllowedMainUrl,
  isTrustedMainIpcSender,
} from "./ipcPolicy.js";
import { isValidBrowserBounds, isValidSessionId } from "./mainHelpers.js";
import type { DesktopNavAction } from "./types.js";

export {
  ALLOWED_CORE_RPC_METHODS,
  APP_SCHEME,
  isAllowedCoreRpcMethod,
  isAllowedMainUrl,
  isTrustedMainIpcSender,
  isValidBrowserBounds,
  isValidSessionId,
};

export interface DesktopIpcDeps {
  win: BrowserWindow;
  devUrl: string | null;
  getCore: () => DesktopCoreClient | null;
  tabManager: BrowserTabManager;
  blockedPorts: BlockedPortRegistry;
  onLocalHubStarted: () => void;
  onUiReady: (url: string) => void;
}

/** 注册全部受 senderFrame 与来源校验保护的主窗口 IPC 通道。 */
export function registerDesktopIpcHandlers(deps: DesktopIpcDeps): void {
  const {
    win,
    devUrl,
    getCore,
    tabManager,
    blockedPorts,
    onLocalHubStarted,
    onUiReady,
  } = deps;
  const requireTrusted = (event: IpcMainInvokeEvent | IpcMainEvent): boolean =>
    isTrustedMainIpcSender(event, win, devUrl);

  const trustedHandle = <T>(
    channel: string,
    handler: (event: IpcMainInvokeEvent, ...args: never[]) => T | Promise<T>,
  ) => {
    ipcMain.handle(channel, (event, ...args) => {
      if (!requireTrusted(event)) {
        throw new Error("Forbidden IPC sender");
      }
      return handler(event, ...(args as never[]));
    });
  };
  const trustedOn = (
    channel: string,
    handler: (event: IpcMainEvent, ...args: never[]) => void,
  ) => {
    ipcMain.on(channel, (event, ...args) => {
      if (!requireTrusted(event)) return;
      handler(event, ...(args as never[]));
    });
  };

  ipcMain.handle(
    "mesh:core-invoke",
    async (event, method: unknown, params?: unknown) => {
      if (!requireTrusted(event)) {
        return {
          ok: false,
          error: { code: "forbidden", detail: "拒绝非主界面的 IPC 调用" },
        };
      }
      if (!isAllowedCoreRpcMethod(method)) {
        return {
          ok: false,
          error: { code: "forbidden", detail: "拒绝调用未授权的桌面核心指令" },
        };
      }
      if (
        params !== undefined &&
        params !== null &&
        (typeof params !== "object" || Array.isArray(params))
      ) {
        return {
          ok: false,
          error: { code: "invalid_input", detail: "指令参数必须为对象" },
        };
      }
      try {
        const core = getCore();
        if (!core) {
          return {
            ok: false,
            error: { code: "disconnected", detail: "桌面核心未运行" },
          };
        }
        const value = await core.invoke(
          method,
          params === null
            ? undefined
            : (params as Record<string, unknown> | undefined),
        );
        if (method === "mesh_start_local_hub") {
          blockedPorts.refreshHubPort();
          onLocalHubStarted();

        }
        return { ok: true, value };
      } catch (error) {
        return { ok: false, error };
      }
    },
  );
  trustedOn("mesh:ui-ready", (event, url:unknown) => {
    if (typeof url === "string" && event.senderFrame?.url === url) onUiReady(url);
  });
  trustedHandle("mesh:window-is-fullscreen", () => win.isFullScreen());
  trustedOn("mesh:window-set-badge", (_e, count: unknown) => {
    if (typeof count !== "number" || !Number.isInteger(count) || count < 0) return;
    app.setBadgeCount(count);
  });
  trustedHandle("mesh:browser-get-state", () => tabManager.snapshot());
  trustedOn("mesh:browser-set-session", (_e, sessionId: unknown) => {
    if (!isValidSessionId(sessionId)) return;
    tabManager.setActiveSession(sessionId ?? null);
  });
  trustedOn("mesh:browser-set-bounds", (_e, rect: unknown) => {
    if (!isValidBrowserBounds(rect)) return;
    tabManager.setBounds(rect);
  });
  trustedOn("mesh:browser-set-visible", (_e, visible: unknown) => {
    if (typeof visible !== "boolean") return;
    tabManager.setVisible(visible);
  });
  trustedHandle(
    "mesh:browser-create-tab",
    (_e, url?: string, sessionId?: string | null) =>
      tabManager
        .createTab(url, { activate: true, sessionId })
        .then((tab) => tab.id),
  );
  trustedHandle("mesh:browser-close-tab", (_e, id: string) =>
    tabManager.closeTab(id).then(() => undefined),
  );
  trustedHandle("mesh:browser-activate-tab", (_e, id: string) => {
    tabManager.activateTab(id);
  });
  trustedHandle(
    "mesh:browser-navigate",
    (_e, url: string, sessionId?: string | null) =>
      tabManager.navigateActive(url, sessionId),
  );
  trustedHandle(
    "mesh:browser-nav-action",
    (_e, action: DesktopNavAction, sessionId?: string | null) => {
      tabManager.navAction(action, sessionId);
    },
  );
  trustedHandle(
    "mesh:browser-toggle-devtools",
    (_e, sessionId?: string | null) => {
      tabManager.toggleDevTools(sessionId);
    },
  );
  trustedHandle(
    "mesh:browser-close-all-tabs",
    (_e, sessionId?: string | null) => tabManager.closeAllTabs(sessionId),
  );
}
