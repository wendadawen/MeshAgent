// MeshAgent 桌面原生壳（Electron）：内嵌 120Hz 原生 Chromium 面板、隔离 CDP 代理、
// meshagent:// 与 meshpreview:// 自定义安全协议，核心业务全部委托给纯 Rust mesh-desktop-core。

import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  app,
  BrowserWindow,
  ipcMain,
  Menu,
  Notification,
  protocol,
  type MenuItemConstructorOptions,
} from "electron";
import {
  BrowserTabManager,
  resolveTargetInfoForWebContents,
} from "./browserManager.js";
import {
  startCdpIsolationProxy,
  type CdpIsolationProxyHandle,
} from "./cdpProxy.js";
import { DesktopCoreClient, resolveCorePaths } from "./coreClient.js";
import { HubBrowserSync } from "./hubBrowserSync.js";
import type {
  DesktopBrowserBounds,
  DesktopNavAction,
  HostEvent,
  PreviewResponseDto,
} from "./types.js";
import { WindowStateStore } from "./windowState.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SCHEME = "meshagent";
const PREVIEW_SCHEME = "meshpreview";

// 与移动端 tauri.conf.json 保持一致的严格内容安全策略（支持内嵌 meshpreview:// 本地 HTML 预览）。
const APP_CSP =
  "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; frame-src 'self' blob: meshpreview: http://meshpreview.localhost; connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

const MIME_BY_EXT: Record<string, string> = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".jpg": "image/jpeg",
  ".jpeg": "image/jpeg",
  ".webp": "image/webp",
  ".ico": "image/x-icon",
  ".woff": "font/woff",
  ".woff2": "font/woff2",
  ".ttf": "font/ttf",
  ".json": "application/json; charset=utf-8",
  ".wasm": "application/wasm",
};

// 单实例锁：重复打开应用时直接唤起已有主窗口。
if (!app.requestSingleInstanceLock()) {
  app.quit();
  process.exit(0);
}

app.setName("MeshAgent");

// 清理可能残留的 DevToolsActivePort，让 Chromium 分配无冲突的本机回环随机调试端口。
const devToolsPortFile = path.join(app.getPath("userData"), "DevToolsActivePort");
try {
  fs.rmSync(devToolsPortFile, { force: true });
} catch {
  // ignore
}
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
  // 编译后位于 clients/desktop/dist-electron/main.js -> 向上三级为仓库根
  return path.resolve(__dirname, "..", "..", "..");
}

function resolveUiDistDir(): string {
  if (app.isPackaged) {
    return path.join(app.getAppPath(), "ui-dist");
  }
  return path.join(resolveRepoRoot(), "clients", "ui", "dist");
}

async function readChromiumDebugPort(timeoutMs = 5000): Promise<number> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const content = fs.readFileSync(devToolsPortFile, "utf8");
      const firstLine = content.split(/\r?\n/, 1)[0]?.trim();
      const port = Number(firstLine);
      if (Number.isInteger(port) && port > 0 && port <= 65535) {
        return port;
      }
    } catch {
      // 文件尚未落盘，稍候重试
    }
    await new Promise((resolve) => setTimeout(resolve, 40));
  }
  throw new Error("未能在超时内读取 Chromium 内部调试端口");
}

function isAllowedMainUrl(raw: string, devUrl: string | null): boolean {
  if (raw === "about:blank") return true;
  try {
    const parsed = new URL(raw);
    if (parsed.username || parsed.password) return false;
    if (parsed.protocol === `${APP_SCHEME}:` && parsed.hostname === "app") {
      return true;
    }
    if (
      parsed.protocol === `${PREVIEW_SCHEME}:` &&
      parsed.hostname === "localhost"
    ) {
      return true;
    }
    if (devUrl) {
      const devParsed = new URL(devUrl);
      if (parsed.origin === devParsed.origin) return true;
    }
  } catch {
    return false;
  }
  return false;
}

function installApplicationMenu(): void {
  if (process.platform !== "darwin") return;
  const template: MenuItemConstructorOptions[] = [
    {
      label: app.name,
      submenu: [
        { role: "about", label: "关于 MeshAgent" },
        { type: "separator" },
        { role: "hide", label: "隐藏 MeshAgent" },
        { role: "hideOthers", label: "隐藏其他" },
        { role: "unhide", label: "全部显示" },
        { type: "separator" },
        { role: "quit", label: "退出 MeshAgent" },
      ],
    },
    {
      label: "编辑",
      submenu: [
        { role: "undo", label: "撤销" },
        { role: "redo", label: "重做" },
        { type: "separator" },
        { role: "cut", label: "剪切" },
        { role: "copy", label: "复制" },
        { role: "paste", label: "粘贴" },
        { role: "selectAll", label: "全选" },
      ],
    },
    {
      label: "视图",
      submenu: [
        { role: "reload", label: "重新加载" },
        { role: "togglefullscreen", label: "切换全屏" },
      ],
    },
    {
      label: "窗口",
      submenu: [
        { role: "minimize", label: "最小化" },
        { role: "close", label: "关闭窗口" },
      ],
    },
  ];
  Menu.setApplicationMenu(Menu.buildFromTemplate(template));
}

function scheduleRelaunchAndQuit(appPath: string, triggerQuit: () => void): void {
  if (process.platform === "darwin" && appPath.endsWith(".app")) {
    const helper = spawn(
      "/bin/sh",
      [
        "-c",
        'pid="$1"; target="$2"; i=0; while [ "$i" -lt 100 ] && kill -0 "$pid" 2>/dev/null; do sleep 0.1; i=$((i+1)); done; /usr/bin/open "$target"',
        "_",
        String(process.pid),
        appPath,
      ],
      { detached: true, stdio: "ignore" },
    );
    helper.unref();
  } else {
    app.relaunch();
  }
  triggerQuit();
}

let isQuitting = false;
let mainWindow: BrowserWindow | null = null;
let coreClient: DesktopCoreClient | null = null;
let cdpProxy: CdpIsolationProxyHandle | null = null;
let hubSync: HubBrowserSync | null = null;
let windowStore: WindowStateStore | null = null;
let hideGeneration = 0;
const activeNotifications = new Map<string, Notification>();

function revealMainWindow(): void {
  hideGeneration += 1;
  if (!mainWindow || mainWindow.isDestroyed()) return;
  if (mainWindow.isMinimized()) mainWindow.restore();
  mainWindow.show();
  mainWindow.focus();
  mainWindow.webContents.send("mesh:host-resume");
  void coreClient?.invoke("mesh_window_focused").catch(() => undefined);
}

app.on("second-instance", () => {
  revealMainWindow();
});

app.on("activate", () => {
  revealMainWindow();
});

app.on("before-quit", (event) => {
  if (isQuitting) return;
  isQuitting = true;
  event.preventDefault();
  windowStore?.flushNow();
  for (const n of activeNotifications.values()) {
    try {
      n.close();
    } catch {
      // ignore
    }
  }
  activeNotifications.clear();
  void (async () => {
    await hubSync?.unregister();
    await cdpProxy?.close();
    await coreClient?.shutdown();
    app.exit(0);
  })();
});

app.on("window-all-closed", () => {
  if (process.platform !== "darwin") {
    app.quit();
  }
});

app.whenReady().then(async () => {
  installApplicationMenu();
  const repoRoot = resolveRepoRoot();
  const corePaths = resolveCorePaths();
  fs.mkdirSync(corePaths.appDataDir, { recursive: true });
  fs.mkdirSync(corePaths.appCacheDir, { recursive: true });

  const devUrl = !app.isPackaged ? (process.env.MESH_DEV_URL ?? null) : null;
  const uiDistDir = resolveUiDistDir();

  windowStore = new WindowStateStore(corePaths.appDataDir);
  const core = new DesktopCoreClient(repoRoot, corePaths);
  coreClient = core;

  // 注册 meshagent://app 静态资源协议（含严格 CSP 与路径防穿越校验）。
  protocol.handle(APP_SCHEME, (request) => {
    const parsed = new URL(request.url);
    if (parsed.hostname !== "app") {
      return new Response("Not Found", { status: 404 });
    }
    const decodedPath = decodeURIComponent(parsed.pathname);
    const relPath =
      decodedPath === "/" || decodedPath === ""
        ? "index.html"
        : decodedPath.replace(/^\/+/, "");
    const resolvedRoot = path.resolve(uiDistDir);
    let filePath = path.resolve(resolvedRoot, relPath);
    if (
      filePath !== resolvedRoot &&
      !filePath.startsWith(`${resolvedRoot}${path.sep}`)
    ) {
      return new Response("Forbidden", { status: 403 });
    }
    if (!fs.existsSync(filePath) || fs.statSync(filePath).isDirectory()) {
      filePath = path.join(resolvedRoot, "index.html");
    }
    if (!fs.existsSync(filePath)) {
      return new Response("Frontend dist not found", { status: 404 });
    }
    const ext = path.extname(filePath).toLowerCase();
    const body = fs.readFileSync(filePath);
    return new Response(body, {
      status: 200,
      headers: {
        "Content-Type": MIME_BY_EXT[ext] ?? "application/octet-stream",
        "Content-Security-Policy": APP_CSP,
        "X-Content-Type-Options": "nosniff",
      },
    });
  });

  // 注册 meshpreview://localhost/<id> 本地隔离 HTML 预览协议（复用 mesh-connector 单一真源 CSP）。
  protocol.handle(PREVIEW_SCHEME, async (request) => {
    const parsed = new URL(request.url);
    const validHost =
      parsed.hostname.toLowerCase() === "localhost" && !parsed.port;
    const targetPath = validHost ? parsed.pathname : "";
    try {
      const dto = await core.invoke<PreviewResponseDto>(
        "mesh_fetch_html_preview",
        {
          method: request.method,
          path: targetPath,
        },
      );
      const headers: Record<string, string> = {
        "Content-Type": dto.content_type,
      };
      if (dto.csp) headers["Content-Security-Policy"] = dto.csp;
      if (dto.cache_control) headers["Cache-Control"] = dto.cache_control;
      if (dto.x_content_type_options) {
        headers["X-Content-Type-Options"] = dto.x_content_type_options;
      }
      return new Response(Buffer.from(dto.body_base64, "base64"), {
        status: dto.status,
        headers,
      });
    } catch {
      return new Response("Preview Error", { status: 500 });
    }
  });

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

  // 主窗口导航守卫：禁止任意外链劫持 MeshAgent 主界面。
  win.webContents.on("will-navigate", (event, navUrl) => {
    if (!isAllowedMainUrl(navUrl, devUrl)) {
      event.preventDefault();
    }
  });
  win.webContents.setWindowOpenHandler(() => ({ action: "deny" }));
  win.webContents.on("did-start-navigation", (_event, _url, _inPlace, isMainFrame) => {
    if (isMainFrame) {
      void core.invoke("mesh_window_reset").catch(() => undefined);
    }
  });

  win.on("focus", () => {
    void core.invoke("mesh_window_focused").catch(() => undefined);
  });

  win.on("enter-full-screen", () => {
    if (!win.isDestroyed()) {
      win.webContents.send("mesh:window-fullscreen", true);
    }
  });
  win.on("leave-full-screen", () => {
    if (!win.isDestroyed()) {
      win.webContents.send("mesh:window-fullscreen", false);
    }
  });

  // macOS 点红叉隐藏至后台保活（退出全屏动画结束后再隐藏，杜绝黑屏 Space）。
  win.on("close", (event) => {
    windowStore?.flushNow();
    if (process.platform === "darwin" && !isQuitting) {
      event.preventDefault();
      if (win.isFullScreen()) {
        const gen = ++hideGeneration;
        win.once("leave-full-screen", () => {
          if (gen === hideGeneration && !isQuitting && !win.isDestroyed()) {
            win.hide();
          }
        });
        win.setFullScreen(false);
      } else {
        win.hide();
      }
    }
  });

  const tabManager = new BrowserTabManager(win, (state) => {
    if (!win.isDestroyed()) {
      win.webContents.send("mesh:browser-state", state);
    }
  });

  // 注册桌面核心 RPC 与原生 Chromium 浏览器控制 IPC（必须在 loadURL 前完成）。
  // 返回结构化 { ok, value, error }，避免 Electron IPC 吞掉 Rust ErrorPayload 的 code 与 detail。
  ipcMain.handle(
    "mesh:core-invoke",
    async (_event, method: string, params?: Record<string, unknown>) => {
      try {
        const value = await core.invoke(method, params);
        if (method === "mesh_start_local_hub") {
          hubSync?.scheduleSync();
        }
        return { ok: true, value };
      } catch (error) {
        return { ok: false, error };
      }
    },
  );
  ipcMain.handle("mesh:window-is-fullscreen", () => win.isFullScreen());
  ipcMain.handle("mesh:browser-get-state", () => tabManager.snapshot());
  ipcMain.on("mesh:browser-set-session", (_e, sessionId: string | null) =>
    tabManager.setActiveSession(sessionId),
  );
  ipcMain.on("mesh:browser-set-bounds", (_e, rect: DesktopBrowserBounds) =>
    tabManager.setBounds(rect),
  );
  ipcMain.on("mesh:browser-set-visible", (_e, visible: boolean) =>
    tabManager.setVisible(visible),
  );
  ipcMain.handle(
    "mesh:browser-create-tab",
    (_e, url?: string, sessionId?: string | null) =>
      tabManager
        .createTab(url, { activate: true, sessionId })
        .then((tab) => tab.id),
  );
  ipcMain.handle("mesh:browser-close-tab", (_e, id: string) =>
    tabManager.closeTab(id).then(() => undefined),
  );
  ipcMain.handle("mesh:browser-activate-tab", (_e, id: string) => {
    tabManager.activateTab(id);
  });
  ipcMain.handle(
    "mesh:browser-navigate",
    (_e, url: string, sessionId?: string | null) =>
      tabManager.navigateActive(url, sessionId),
  );
  ipcMain.handle(
    "mesh:browser-nav-action",
    (_e, action: DesktopNavAction, sessionId?: string | null) => {
      tabManager.navAction(action, sessionId);
    },
  );
  ipcMain.handle(
    "mesh:browser-toggle-devtools",
    (_e, sessionId?: string | null) => {
      tabManager.toggleDevTools(sessionId);
    },
  );
  ipcMain.handle(
    "mesh:browser-close-all-tabs",
    (_e, sessionId?: string | null) => tabManager.closeAllTabs(sessionId),
  );

  // 订阅桌面核心事件：桥接事件转发前端、原生系统通知、自动更新重启。
  core.onEvent((event: HostEvent) => {
    if (event.event === "bridge") {
      if (!win.isDestroyed()) {
        win.webContents.send("mesh:bridge-event", event.payload);
      }
      hubSync?.handleCoreEvent(event);
      return;
    }
    if (event.event === "notify_show") {
      if (!Notification.isSupported()) return;
      const existing = activeNotifications.get(event.id);
      if (existing) existing.close();
      const note = new Notification({ title: event.title, body: event.body });
      activeNotifications.set(event.id, note);
      note.on("click", () => {
        const existed = !win.isDestroyed();
        activeNotifications.delete(event.id);
        revealMainWindow();
        void core
          .invoke("mesh_notify_clicked", {
            id: event.id,
            target: event.target ?? null,
            windowExisted: existed,
          })
          .catch(() => undefined);
      });
      note.on("close", () => {
        activeNotifications.delete(event.id);
        void core
          .invoke("mesh_notify_closed", { id: event.id })
          .catch(() => undefined);
      });
      note.show();
      return;
    }
    if (event.event === "notify_dismiss") {
      for (const id of event.ids) {
        const note = activeNotifications.get(id);
        if (note) {
          activeNotifications.delete(id);
          note.close();
        }
      }
      return;
    }
    if (event.event === "app_relaunch") {
      scheduleRelaunchAndQuit(event.app_path, () => {
        app.quit();
      });
    }
  });

  win.once("ready-to-show", () => {
    if (!win.isDestroyed()) win.show();
  });

  await win.loadURL(devUrl ?? `${APP_SCHEME}://app/`);

  // 获取主界面 targetId 以彻底隔离，然后启动带鉴权的回环 CDP 代理并自动向同机 Hub 注册。
  const mainTargetInfo = await resolveTargetInfoForWebContents(win.webContents);
  tabManager.setMainTargetId(mainTargetInfo?.targetId ?? null);

  const upstreamPort = await readChromiumDebugPort();
  cdpProxy = await startCdpIsolationProxy(upstreamPort, tabManager);
  hubSync = new HubBrowserSync(core, cdpProxy.port, cdpProxy.token);
  hubSync.scheduleSync();
}).catch((err: unknown) => {
  process.stderr.write(
    `[MeshAgent] 桌面端初始化失败: ${err instanceof Error ? err.message : String(err)}\n`,
  );
  app.quit();
});
