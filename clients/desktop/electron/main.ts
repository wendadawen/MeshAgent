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
import { BrowserTabManager } from "./browserManager.js";
import { BlockedPortRegistry } from "./browserSecurity.js";
import type { CdpIsolationProxyHandle } from "./cdpProxy.js";
import { DesktopCoreClient, resolveCorePaths } from "./coreClient.js";
import { HubBrowserSync } from "./hubBrowserSync.js";
import {
  APP_SCHEME,
  registerDesktopIpcHandlers,
} from "./ipcGuard.js";
import { PREVIEW_SCHEME } from "./mainHelpers.js";
import {
  createDesktopNetworkWatcher,
  installApplicationMenu,
  installMainWindowNavGuards,
  registerDesktopProtocols,
  scheduleRelaunchAndQuit,
  startCdpIsolationInBackground,
} from "./mainShell.js";
import { closeSnapshotCdpPool } from "./remoteSnapshot.js";
import type { HostEvent } from "./types.js";
import {
  clearActiveUiFileFallback,
  createUiConfirmWatchdog,
  resolveInitialUiFromCore,
  UI_CONFIRM_WATCHDOG_MS,
  validateReloadUiDistDir,
  type ActiveUiState,
  type InitialUiBundleDto,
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
let quitReady = false;
let wantsWindow = true;
let firstPaint = false;
let restoreMaximized = false;
let mainWindow: BrowserWindow | null = null;
let coreClient: DesktopCoreClient | null = null;
let cdpProxy: CdpIsolationProxyHandle | null = null;
let hubSync: HubBrowserSync | null = null;
let windowStore: WindowStateStore | null = null;
let hideGeneration = 0;
let crashTimestamps: number[] = [];
let coreRestartCount = 0;
let coreGeneration = 0;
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
  if (isQuitting) return;
  wantsWindow = true;
  hideGeneration += 1;
  if (!firstPaint || !mainWindow || mainWindow.isDestroyed()) return;
  if (mainWindow.isMinimized()) mainWindow.restore();
  if (restoreMaximized) {
    restoreMaximized = false;
    mainWindow.maximize();
  }
  mainWindow.show();
  mainWindow.focus();
  mainWindow.webContents.send("mesh:host-resume");
  void coreClient?.invoke("mesh_window_focused").catch(() => undefined);
}

app.on("second-instance", () => revealMainWindow());
app.on("activate", () => revealMainWindow());

app.on("before-quit", (event) => {
  if (quitReady) return;
  event.preventDefault();
  if (isQuitting) return;
  isQuitting = true;
  clearCoreTimers();
  if (netWatchTimer !== null) {
    clearInterval(netWatchTimer);
    netWatchTimer = null;
  }
  windowStore?.flushNow();
  removeDevToolsPortFile();
  clearAllActiveNotifications();
  closeSnapshotCdpPool();
  const hardExit = setTimeout(() => app.exit(0), QUIT_HARD_TIMEOUT_MS);
  void (async () => {
    try {
      // 正常关窗触发渲染器 pagehide，草稿同步落盘后再停核心。
      const win = mainWindow;
      if (win && !win.isDestroyed()) {
        await new Promise<void>((resolve) => {
          win.once("closed", resolve);
          win.close();
        });
      }
      await hubSync?.unregister();
      await Promise.all([cdpProxy?.close(), coreClient?.shutdown()]);
    } finally {
      clearTimeout(hardExit);
      quitReady = true;
      app.quit();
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
    let activeUi: ActiveUiState = {
      dir: bundledUiDistDir,
      usingBundle: false,
      confirmed: true,
    };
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
      minWidth: bounds.minWidth,
      minHeight: bounds.minHeight,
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
    restoreMaximized = bounds.maximized;

    const tabManager = new BrowserTabManager(
      win,
      (state) => {
        if (!win.isDestroyed())
          win.webContents.send("mesh:browser-state", state);
      },
      blockedPorts,
    );

    installMainWindowNavGuards(win, devUrl);
    win.webContents.on("did-start-navigation", (details) => {
      if (details.isMainFrame && !details.isSameDocument) {
        tabManager.setVisible(false);
        void coreClient?.invoke("mesh_window_reset").catch(() => undefined);
      }
    });
    const targetUrl = devUrl ?? `${APP_SCHEME}://app/`;
    const rollbackUiToBundled = (reloadNow: boolean): boolean => {
      if (!activeUi.usingBundle || activeUi.confirmed) return false;
      uiConfirmWatchdog.disarm();
      activeUi = { dir: bundledUiDistDir, usingBundle: false, confirmed: true };
      clearActiveUiFileFallback(corePaths.appDataDir);
      void coreClient?.invoke("mesh_rollback_ui_bundle").catch(() => undefined);
      if (reloadNow && !isQuitting && !win.isDestroyed()) {
        void win.webContents.session
          .clearCache()
          .catch(() => undefined)
          .finally(() => {
            if (!isQuitting && !win.isDestroyed()) {
              void win.loadURL(targetUrl).catch(() => undefined);
            }
          });
      }
      return true;
    };
    const uiConfirmWatchdog = createUiConfirmWatchdog(
      UI_CONFIRM_WATCHDOG_MS,
      () => {
        if (isQuitting || win.isDestroyed()) return;
        process.stderr.write(
          "[MeshAgent] 热更前端首屏确认超时，自动回滚至内置前端\n",
        );
        rollbackUiToBundled(true);
      },
    );
    win.webContents.on("render-process-gone", (_event, details) => {
      if (isQuitting || win.isDestroyed() || details.reason === "clean-exit")
        return;
      process.stderr.write(
        `[MeshAgent] 主渲染进程异常退出（reason=${details.reason}）\n`,
      );
      rollbackUiToBundled(false);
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
        wantsWindow = false;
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
      onUiConfirmed: () => {
        activeUi.confirmed = true;
        uiConfirmWatchdog.disarm();
      },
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
            const usingBundle = nextDir !== bundledUiDistDir;
            activeUi = { dir: nextDir, usingBundle, confirmed: !usingBundle };
            if (usingBundle) uiConfirmWatchdog.arm();
            else uiConfirmWatchdog.disarm();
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
            if (!win.isDestroyed()) win.webContents.send("mesh:bridge-event", {
              kind: "core_restarted", generation: ++coreGeneration,
            });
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

    // 打包态由 Rust 单一真源解析初始热更前端目录（含 protocol_version 与启动计数回滚校验）。
    if (app.isPackaged && coreClient) {
      const initialDto = await coreClient
        .invoke<InitialUiBundleDto | null>("mesh_resolve_initial_ui", {}, 3000)
        .catch(() => null);
      activeUi = resolveInitialUiFromCore(
        corePaths.appDataDir,
        bundledUiDistDir,
        initialDto,
      );
      if (activeUi.usingBundle && !activeUi.confirmed) {
        uiConfirmWatchdog.arm();
      }
    }

    startCdpIsolationInBackground({
      win,
      devToolsPortFile,
      removeDevToolsPortFile,
      blockedPorts,
      tabManager,
      isQuitting: () => isQuitting,
      getCore: () => coreClient,
      onReady: (proxy, sync) => {
        cdpProxy = proxy;
        hubSync = sync;
      },
    });

    win.once("ready-to-show", () => {
      firstPaint = true;
      if (wantsWindow) revealMainWindow();
    });
    await win.loadURL(targetUrl);
  })
  .catch((err: unknown) => {
    process.stderr.write(
      `[MeshAgent] 桌面端初始化失败: ${err instanceof Error ? err.message : String(err)}\n`,
    );
    app.quit();
  });
