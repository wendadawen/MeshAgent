// MeshAgent 桌面原生壳（Electron）：内嵌 120Hz 原生 Chromium 面板、隔离 CDP 代理、
// meshagent:// 与 meshpreview:// 自定义安全协议，核心业务全部委托给纯 Rust mesh-desktop-core。

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  app,
  BrowserWindow,
  dialog,
  Notification,
  powerMonitor,
  protocol,
} from "electron";
import {
  BrowserTabManager,
  resolveTargetInfoForWebContents,
} from "./browserManager.js";
import { BlockedPortRegistry } from "./browserSecurity.js";
import {
  startCdpIsolationProxy,
  type CdpIsolationProxyHandle,
} from "./cdpProxy.js";
import { DesktopCoreClient, resolveCorePaths } from "./coreClient.js";
import { HubBrowserSync } from "./hubBrowserSync.js";
import {
  APP_SCHEME,
  isAllowedMainUrl,
  registerDesktopIpcHandlers,
} from "./ipcGuard.js";
import {
  FRAME_CHAIN_TRUNCATED_SENTINEL,
  isAllowedMainSubframeUrl,
  PREVIEW_SCHEME,
  readChromiumDebugPort,
} from "./mainHelpers.js";
import {
  createDesktopNetworkWatcher,
  installApplicationMenu,
  registerDesktopProtocols,
  scheduleRelaunchAndQuit,
} from "./mainShell.js";
import { captureSessionSnapshot } from "./remoteSnapshot.js";
import type { HostEvent } from "./types.js";
import {
  resolveInitialUiDistDir,
  rollbackUnconfirmedUiBundle,
  validateReloadUiDistDir,
} from "./uiBundle.js";
import { WindowStateStore } from "./windowState.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const QUIT_HARD_TIMEOUT_MS = 5000;
const CRASH_WINDOW_MS = 30_000;
const MAX_CRASH_RELOADS = 3;
const MAX_CORE_RESTARTS = 2;
const CORE_STABLE_RESET_MS = 45_000;

const APP_CSP =
  "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; frame-src 'self' blob: meshpreview: http://meshpreview.localhost; connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

if (!app.requestSingleInstanceLock()) {
  app.quit();
  process.exit(0);
}

app.setName("MeshAgent");

const devToolsPortFile = path.join(
  app.getPath("userData"),
  "DevToolsActivePort",
);
function removeDevToolsPortFile(): void {
  try {
    fs.rmSync(devToolsPortFile, { force: true });
  } catch {
    // ignore
  }
}

removeDevToolsPortFile();
app.commandLine.appendSwitch("remote-debugging-address", "127.0.0.1");
app.commandLine.appendSwitch("remote-debugging-port", "0");

protocol.registerSchemesAsPrivileged([
  {
    scheme: APP_SCHEME,
    privileges: {
      standard: true,
      secure: true,
      supportFetchAPI: true,
      corsEnabled: true,
      stream: true,
    },
  },
  {
    scheme: PREVIEW_SCHEME,
    privileges: {
      standard: true,
      secure: true,
      supportFetchAPI: true,
    },
  },
]);

function resolveRepoRoot(): string {
  return path.resolve(__dirname, "..", "..", "..");
}

function resolveUiDistDir(): string {
  if (app.isPackaged) return path.join(app.getAppPath(), "ui-dist");
  return path.join(resolveRepoRoot(), "clients", "ui", "dist");
}

interface ActiveNotification {
  note: Notification;
  suppressClose: boolean;
}

let isQuitting = false;
let mainWindow: BrowserWindow | null = null;
let coreClient: DesktopCoreClient | null = null;
let cdpProxy: CdpIsolationProxyHandle | null = null;
let hubSync: HubBrowserSync | null = null;
let windowStore: WindowStateStore | null = null;
let hideGeneration = 0;
let crashTimestamps: number[] = [];
let coreRestartCount = 0;
let coreRestartTimer: NodeJS.Timeout | null = null;
let coreStableTimer: NodeJS.Timeout | null = null;
let netWatchTimer: NodeJS.Timeout | null = null;
const activeNotifications = new Map<string, ActiveNotification>();

function wakeActiveConnections(): void {
  if (isQuitting) return;
  void coreClient?.invoke("mesh_wake_active").catch(() => undefined);
  if (mainWindow && !mainWindow.isDestroyed()) {
    mainWindow.webContents.send("mesh:host-resume", { nativeWoke: true });
  }
}

function startDesktopNetworkWatcher(): void {
  if (netWatchTimer === null) {
    netWatchTimer = createDesktopNetworkWatcher(() => isQuitting, wakeActiveConnections);
  }
}

function clearCoreTimers(): void {
  if (coreRestartTimer !== null) {
    clearTimeout(coreRestartTimer);
    coreRestartTimer = null;
  }
  if (coreStableTimer !== null) {
    clearTimeout(coreStableTimer);
    coreStableTimer = null;
  }
}

function closeNotificationProgrammatically(id: string): void {
  const entry = activeNotifications.get(id);
  if (!entry) return;
  entry.suppressClose = true;
  activeNotifications.delete(id);
  try {
    entry.note.close();
  } catch {
    // ignore
  }
}

function clearAllActiveNotifications(): void {
  for (const id of Array.from(activeNotifications.keys())) {
    closeNotificationProgrammatically(id);
  }
}

function revealMainWindow(): void {
  hideGeneration += 1;
  if (!mainWindow || mainWindow.isDestroyed()) return;
  if (mainWindow.isMinimized()) mainWindow.restore();
  mainWindow.show();
  mainWindow.focus();
  mainWindow.webContents.send("mesh:host-resume");
  void coreClient?.invoke("mesh_window_focused").catch(() => undefined);
}

app.on("second-instance", () => revealMainWindow());
app.on("activate", () => revealMainWindow());

app.on("before-quit", (event) => {
  if (isQuitting) return;
  isQuitting = true;
  event.preventDefault();
  clearCoreTimers();
  if (netWatchTimer !== null) {
    clearInterval(netWatchTimer);
    netWatchTimer = null;
  }
  windowStore?.flushNow();
  removeDevToolsPortFile();
  clearAllActiveNotifications();
  const hardExit = setTimeout(() => app.exit(0), QUIT_HARD_TIMEOUT_MS);
  void (async () => {
    try {
      await hubSync?.unregister();
      await Promise.all([cdpProxy?.close(), coreClient?.shutdown()]);
    } finally {
      clearTimeout(hardExit);
      app.exit(0);
    }
  })();
});

app.on("window-all-closed", () => {
  if (process.platform !== "darwin") app.quit();
});

app
  .whenReady()
  .then(async () => {
    installApplicationMenu();
    const repoRoot = resolveRepoRoot();
    const corePaths = resolveCorePaths();
    fs.mkdirSync(corePaths.appDataDir, { recursive: true });
    fs.mkdirSync(corePaths.appCacheDir, { recursive: true });

    const devUrl = !app.isPackaged ? (process.env.MESH_DEV_URL ?? null) : null;
    const bundledUiDistDir = resolveUiDistDir();
    let activeUi = app.isPackaged
      ? resolveInitialUiDistDir(
          corePaths.appDataDir,
          bundledUiDistDir,
          app.getVersion(),
        )
      : { dir: bundledUiDistDir, usingBundle: false };
    const blockedPorts = new BlockedPortRegistry();

    windowStore = new WindowStateStore(corePaths.appDataDir);
    coreClient = new DesktopCoreClient(repoRoot, corePaths);
    registerDesktopProtocols(() => activeUi.dir, APP_CSP, () => coreClient);

    const bounds = windowStore.initialOptions();
    const win = new BrowserWindow({
      x: bounds.x,
      y: bounds.y,
      width: bounds.width,
      height: bounds.height,
      minWidth: 860,
      minHeight: 560,
      title: "MeshAgent",
      ...(process.platform === "darwin"
        ? {
            titleBarStyle: "hiddenInset" as const,
            trafficLightPosition: { x: 18, y: 25 },
          }
        : {}),
      show: false,
      webPreferences: {
        preload: path.join(__dirname, "preload.cjs"),
        contextIsolation: true,
        nodeIntegration: false,
        sandbox: true,
      },
    });
    mainWindow = win;
    windowStore.attach(win);
    if (bounds.maximized) win.maximize();

    const tabManager = new BrowserTabManager(
      win,
      (state) => {
        if (!win.isDestroyed())
          win.webContents.send("mesh:browser-state", state);
      },
      blockedPorts,
    );

    function collectFrameChainUrls(
      frame: Electron.WebFrameMain | null | undefined,
    ): string[] {
      const urls: string[] = [];
      let cur = frame ?? null;
      for (let i = 0; i < 32; i += 1) {
        if (!cur) return urls;
        urls.push(cur.url);
        cur = cur.parent;
      }
      if (cur) urls.push(FRAME_CHAIN_TRUNCATED_SENTINEL);
      return urls;
    }

    // 主窗口顶层与子框架导航守卫：基于完整祖先帧链禁跳外网、跨源/不透明 blob 及两步逃逸。
    win.webContents.on("will-navigate", (event, navUrl) => {
      if (!isAllowedMainUrl(navUrl, devUrl)) event.preventDefault();
    });
    win.webContents.on("will-frame-navigate", (details) => {
      const ok = details.isMainFrame
        ? isAllowedMainUrl(details.url, devUrl)
        : isAllowedMainSubframeUrl(
            details.url,
            devUrl,
            collectFrameChainUrls(details.frame),
          );
      if (!ok) details.preventDefault();
    });
    win.webContents.on("will-redirect", (details) => {
      const ok = details.isMainFrame
        ? isAllowedMainUrl(details.url, devUrl)
        : isAllowedMainSubframeUrl(
            details.url,
            devUrl,
            collectFrameChainUrls(details.frame),
          );
      if (!ok) details.preventDefault();
    });
    win.webContents.setWindowOpenHandler(() => ({ action: "deny" }));
    win.webContents.on("did-start-navigation", (details) => {
      if (details.isMainFrame && !details.isSameDocument) {
        tabManager.setVisible(false);
        void coreClient?.invoke("mesh_window_reset").catch(() => undefined);
      }
    });
    const targetUrl = devUrl ?? `${APP_SCHEME}://app/`;
    win.webContents.on("render-process-gone", (_event, details) => {
      if (isQuitting || win.isDestroyed() || details.reason === "clean-exit")
        return;
      process.stderr.write(
        `[MeshAgent] 主渲染进程异常退出（reason=${details.reason}）\n`,
      );
      if (activeUi.usingBundle && rollbackUnconfirmedUiBundle(corePaths.appDataDir)) {
        activeUi = { dir: bundledUiDistDir, usingBundle: false };
      }
      tabManager.setVisible(false);
      void coreClient?.invoke("mesh_window_reset").catch(() => undefined);
      const now = Date.now();
      crashTimestamps = crashTimestamps.filter(
        (ts) => now - ts < CRASH_WINDOW_MS,
      );
      if (crashTimestamps.length >= MAX_CRASH_RELOADS) {
        process.stderr.write(
          "[MeshAgent] 主渲染进程短期内连续崩溃，停止自动重载\n",
        );
        void dialog
          .showMessageBox(win, {
            type: "error",
            title: "MeshAgent 界面异常",
            message: "主界面短期内连续崩溃，已停止自动重载。",
            buttons: ["重新加载", "退出"],
            defaultId: 0,
            cancelId: 1,
          })
          .then(({ response }) => {
            if (response === 0 && !isQuitting && !win.isDestroyed()) {
              crashTimestamps = [];
              void win.loadURL(targetUrl).catch(() => undefined);
            } else if (response === 1) {
              app.quit();
            }
          })
          .catch(() => undefined);
        return;
      }
      crashTimestamps.push(now);
      setTimeout(() => {
        if (!isQuitting && !win.isDestroyed()) {
          void win.loadURL(targetUrl).catch(() => undefined);
        }
      }, 300);
    });

    win.on("focus", () => {
      void coreClient?.invoke("mesh_window_focused").catch(() => undefined);
    });
    win.on("enter-full-screen", () => {
      if (!win.isDestroyed())
        win.webContents.send("mesh:window-fullscreen", true);
    });
    win.on("leave-full-screen", () => {
      if (!win.isDestroyed())
        win.webContents.send("mesh:window-fullscreen", false);
    });
    win.on("close", (event) => {
      windowStore?.flushNow();
      if (process.platform === "darwin" && !isQuitting) {
        event.preventDefault();
        if (win.isFullScreen()) {
          const gen = ++hideGeneration;
          win.once("leave-full-screen", () => {
            if (gen === hideGeneration && !isQuitting && !win.isDestroyed())
              win.hide();
          });
          win.setFullScreen(false);
        } else {
          win.hide();
        }
      }
    });

    registerDesktopIpcHandlers({
      win,
      devUrl,
      getCore: () => coreClient,
      tabManager,
      blockedPorts,
      onLocalHubStarted: () => hubSync?.scheduleSync(),
    });

    const bindCoreInstance = (core: DesktopCoreClient): void => {
      clearCoreTimers();
      coreStableTimer = setTimeout(() => {
        coreStableTimer = null;
        if (!isQuitting && coreClient === core) coreRestartCount = 0;
      }, CORE_STABLE_RESET_MS);
      const releaseNotification = (id: string, entry: ActiveNotification) => {
        if (entry.suppressClose || activeNotifications.get(id) !== entry)
          return;
        activeNotifications.delete(id);
        void core.invoke("mesh_notify_closed", { id }).catch(() => undefined);
      };
      core.onEvent((event: HostEvent) => {
        if (isQuitting || coreClient !== core) return;
        if (event.event === "bridge") {
          if (!win.isDestroyed())
            win.webContents.send("mesh:bridge-event", event.payload);
          hubSync?.handleCoreEvent(event);
          return;
        }
        if (event.event === "notify_show") {
          if (!Notification.isSupported()) {
            void core
              .invoke("mesh_notify_closed", { id: event.id })
              .catch(() => undefined);
            return;
          }
          closeNotificationProgrammatically(event.id);
          const note = new Notification({
            title: event.title,
            body: event.body,
          });
          const entry: ActiveNotification = { note, suppressClose: false };
          activeNotifications.set(event.id, entry);
          note.on("click", () => {
            if (entry.suppressClose || isQuitting || coreClient !== core)
              return;
            const existed = !win.isDestroyed();
            entry.suppressClose = true;
            if (activeNotifications.get(event.id) === entry)
              activeNotifications.delete(event.id);
            void core
              .invoke("mesh_notify_clicked", {
                id: event.id,
                target: event.target ?? null,
                windowExisted: existed,
              })
              .catch(() => undefined);
            revealMainWindow();
          });
          note.on("close", () => releaseNotification(event.id, entry));
          note.on("failed", () => releaseNotification(event.id, entry));
          try {
            note.show();
          } catch {
            releaseNotification(event.id, entry);
          }
          return;
        }
        if (event.event === "notify_dismiss") {
          for (const id of event.ids) closeNotificationProgrammatically(id);
          return;
        }
        if (event.event === "app_relaunch") {
          scheduleRelaunchAndQuit(event.app_path, () => app.quit());
          return;
        }
        if (event.event === "ui_reload") {
          const nextDir = validateReloadUiDistDir(
            corePaths.appDataDir,
            bundledUiDistDir,
            event.ui_dist_dir,
          );
          if (nextDir && !win.isDestroyed()) {
            activeUi = { dir: nextDir, usingBundle: nextDir !== bundledUiDistDir };
            void win.webContents.session
              .clearCache()
              .catch(() => undefined)
              .finally(() => {
                if (!isQuitting && !win.isDestroyed()) {
                  void win.loadURL(targetUrl).catch(() => undefined);
                }
              });
          }
        }
      });
      core.onUnexpectedExit((info) => {
        if (isQuitting || coreClient !== core) return;
        clearCoreTimers();
        clearAllActiveNotifications();
        process.stderr.write(`[MeshAgent] 桌面核心意外退出：${info.detail}\n`);
        if (coreRestartCount >= MAX_CORE_RESTARTS) {
          dialog.showErrorBox(
            "MeshAgent 桌面核心异常退出",
            `桌面核心多次异常退出（${info.detail}），请重启应用。`,
          );
          return;
        }
        coreRestartCount += 1;
        coreRestartTimer = setTimeout(() => {
          coreRestartTimer = null;
          if (isQuitting) return;
          try {
            clearAllActiveNotifications();
            const nextCore = new DesktopCoreClient(repoRoot, corePaths);
            coreClient = nextCore;
            bindCoreInstance(nextCore);
            if (cdpProxy) {
              hubSync = new HubBrowserSync(
                nextCore,
                cdpProxy.port,
                cdpProxy.token,
                blockedPorts,
              );
              hubSync.scheduleSync();
            }
            if (!win.isDestroyed()) win.webContents.send("mesh:host-resume");
          } catch (err) {
            dialog.showErrorBox(
              "MeshAgent 桌面核心重启失败",
              err instanceof Error ? err.message : String(err),
            );
          }
        }, 500 * coreRestartCount);
      });
    };
    bindCoreInstance(coreClient);
    powerMonitor.on("resume", wakeActiveConnections);
    powerMonitor.on("unlock-screen", wakeActiveConnections);
    startDesktopNetworkWatcher();

    // 独立拉黑调试端口并删除端口文件，绝不因窗口 target 解析失败或超时而跳过。
    let upstreamPort: number | null = null;
    try {
      upstreamPort = await readChromiumDebugPort(devToolsPortFile);
      blockedPorts.setUpstreamPort(upstreamPort);
    } catch (err) {
      process.stderr.write(
        `[MeshAgent] 读取 Chromium 调试端口失败: ${err instanceof Error ? err.message : String(err)}\n`,
      );
    } finally {
      removeDevToolsPortFile();
    }
    if (upstreamPort !== null) {
      try {
        const mainTargetInfo = await resolveTargetInfoForWebContents(
          win.webContents,
        );
        tabManager.setMainTargetInfo(mainTargetInfo);
        if (mainTargetInfo?.targetId) {
          cdpProxy = await startCdpIsolationProxy(
            upstreamPort,
            tabManager,
            captureSessionSnapshot,
          );
          blockedPorts.setCdpProxyPort(cdpProxy.port);
          if (coreClient) {
            hubSync = new HubBrowserSync(
              coreClient,
              cdpProxy.port,
              cdpProxy.token,
              blockedPorts,
            );
            hubSync.scheduleSync();
          }
        }
      } catch (err) {
        process.stderr.write(
          `[MeshAgent] 内置浏览器隔离代理启动失败: ${err instanceof Error ? err.message : String(err)}\n`,
        );
      }
    }

    win.once("ready-to-show", () => {
      if (!win.isDestroyed()) win.show();
    });
    await win.loadURL(targetUrl);
  })
  .catch((err: unknown) => {
    process.stderr.write(
      `[MeshAgent] 桌面端初始化失败: ${err instanceof Error ? err.message : String(err)}\n`,
    );
    app.quit();
  });
