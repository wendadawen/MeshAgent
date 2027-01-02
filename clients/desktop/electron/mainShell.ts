// Electron 桌面主进程原生菜单、重启辅助、自定义安全协议注册与并行 CDP 代理引导（从 main.ts 拆出以控制单文件体量）。

import { spawn } from "node:child_process";
import os from "node:os";
import {
  app,
  clipboard,
  Menu,
  protocol,
  type BrowserWindow,
  type MenuItemConstructorOptions,
} from "electron";
import {
  resolveTargetInfoForWebContents,
  type BrowserTabManager,
} from "./browserManager.js";
import type { BlockedPortRegistry } from "./browserSecurity.js";
import {
  startCdpIsolationProxy,
  type CdpIsolationProxyHandle,
} from "./cdpProxy.js";
import type { DesktopCoreClient } from "./coreClient.js";
import { HubBrowserSync } from "./hubBrowserSync.js";
import {
  APP_SCHEME,
  isAllowedMainUrl,
} from "./ipcPolicy.js";
import {
  FRAME_CHAIN_TRUNCATED_SENTINEL,
  isAllowedMainSubframeUrl,
  PREVIEW_SCHEME,
  readChromiumDebugPort,
} from "./mainHelpers.js";
import { captureSessionSnapshot } from "./remoteSnapshot.js";
import type { PreviewResponseDto } from "./types.js";
import { createAppProtocolHandler } from "./uiBundle.js";

export function createDesktopNetworkWatcher(
  isQuitting: () => boolean,
  onChange: () => void,
): NodeJS.Timeout {
  const fingerprint = (): string => {
    const addrs: string[] = [];
    for (const [name, list] of Object.entries(os.networkInterfaces())) {
      if (!list) continue;
      for (const info of list) {
        if (info.internal) continue;
        if (
          info.family === "IPv4" ||
          (info.family === "IPv6" && !info.address.startsWith("fe80:"))
        ) {
          addrs.push(`${name}:${info.address}`);
        }
      }
    }
    addrs.sort();
    return addrs.join(",");
  };
  let prev = fingerprint();
  let emptyTicks = 0;
  const timer = setInterval(() => {
    if (isQuitting()) return;
    const next = fingerprint();
    if (!next) {
      emptyTicks += 1;
      return;
    }
    const recovered = emptyTicks >= 2;
    emptyTicks = 0;
    if (next !== prev || recovered) {
      prev = next;
      onChange();
    }
  }, 5000);
  timer.unref();
  return timer;
}

export function installApplicationMenu(): void {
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
        { role: "toggleDevTools", label: "开发者工具" },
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

export function scheduleRelaunchAndQuit(
  appPath: string,
  triggerQuit: () => void,
): void {
  if (process.platform === "darwin" && appPath.endsWith(".app")) {
    const helper = spawn(
      "/bin/sh",
      [
        "-c",
        'pid="$1"; target="$2"; i=0; while [ "$i" -lt 150 ] && kill -0 "$pid" 2>/dev/null; do sleep 0.1; i=$((i+1)); done; /usr/bin/open -- "$target"',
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

export function registerDesktopProtocols(
  getUiDistDir: () => string,
  appCsp: string,
  getCore: () => DesktopCoreClient | null,
): void {
  const handleAppRequest = createAppProtocolHandler(getUiDistDir, appCsp);
  protocol.handle(APP_SCHEME, (request) => handleAppRequest(request));

  protocol.handle(PREVIEW_SCHEME, async (request) => {
    const parsed = new URL(request.url);
    const validHost =
      parsed.hostname.toLowerCase() === "localhost" && !parsed.port;
    const targetPath = validHost ? parsed.pathname : "";
    try {
      const activeCore = getCore();
      if (!activeCore) return new Response("Core Unavailable", { status: 503 });
      const dto = await activeCore.invoke<PreviewResponseDto>(
        "mesh_fetch_html_preview",
        { method: request.method, path: targetPath },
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
}

/** 主窗口顶层与子框架导航守卫：基于完整祖先帧链禁跳外网、跨源/不透明 blob 及两步逃逸。 */
export function installMainWindowNavGuards(
  win: BrowserWindow,
  devUrl: string | null,
): void {
  const collectFrameChainUrls = (
    frame: Electron.WebFrameMain | null | undefined,
  ): string[] => {
    const urls: string[] = [];
    let cur = frame ?? null;
    for (let i = 0; i < 32; i += 1) {
      if (!cur) return urls;
      urls.push(cur.url);
      cur = cur.parent;
    }
    if (cur) urls.push(FRAME_CHAIN_TRUNCATED_SENTINEL);
    return urls;
  };
  win.webContents.on("will-navigate", (event, navUrl) => {
    if (!isAllowedMainUrl(navUrl, devUrl)) event.preventDefault();
  });
  const guardSubframe = (details: {
    url: string;
    isMainFrame: boolean;
    frame: Electron.WebFrameMain | null;
    preventDefault: () => void;
  }) => {
    const ok = details.isMainFrame
      ? isAllowedMainUrl(details.url, devUrl)
      : isAllowedMainSubframeUrl(
          details.url,
          devUrl,
          collectFrameChainUrls(details.frame),
        );
    if (!ok) details.preventDefault();
  };
  win.webContents.on("will-frame-navigate", guardSubframe);
  win.webContents.on("will-redirect", guardSubframe);
  win.webContents.setWindowOpenHandler(() => ({ action: "deny" }));
}

/** 主界面右键：选中文字可复制，输入框可剪切粘贴，链接可复制；界面自己有菜单的地方不弹。 */
export function installMainWindowContextMenu(win: BrowserWindow): void {
  win.webContents.on("context-menu", (_event, params) => {
    if (win.isDestroyed()) return;
    const items: MenuItemConstructorOptions[] = [];
    if (params.linkURL) {
      items.push({
        label: "复制链接",
        click: () => clipboard.writeText(params.linkURL),
      });
    }
    if (params.isEditable) {
      items.push(
        { role: "cut", label: "剪切", enabled: params.editFlags.canCut },
        { role: "copy", label: "复制", enabled: params.editFlags.canCopy },
        { role: "paste", label: "粘贴", enabled: params.editFlags.canPaste },
        { role: "selectAll", label: "全选" },
      );
    } else if (params.selectionText.trim()) {
      items.push({ role: "copy", label: "复制" });
    }
    if (items.length > 0) Menu.buildFromTemplate(items).popup({ window: win });
  });
}

export interface BackgroundCdpInitDeps {
  win: BrowserWindow;
  devToolsPortFile: string;
  removeDevToolsPortFile: () => void;
  blockedPorts: BlockedPortRegistry;
  tabManager: BrowserTabManager;
  isQuitting: () => boolean;
  getCore: () => DesktopCoreClient | null;
  onReady: (proxy: CdpIsolationProxyHandle, sync: HubBrowserSync | null) => void;
}

/** 与主窗口 `loadURL` 并行异步初始化隔离 CDP 代理与 Hub 浏览器同步，消除冷启动首屏 100-5000ms 串行阻塞。 */
export function startCdpIsolationInBackground(
  deps: BackgroundCdpInitDeps,
): void {
  const {
    win,
    devToolsPortFile,
    removeDevToolsPortFile,
    blockedPorts,
    tabManager,
    isQuitting,
    getCore,
    onReady,
  } = deps;
  void (async () => {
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
    if (upstreamPort === null || isQuitting() || win.isDestroyed()) return;
    try {
      const mainTargetInfo = await resolveTargetInfoForWebContents(
        win.webContents,
      );
      if (isQuitting() || win.isDestroyed()) return;
      tabManager.setMainTargetInfo(mainTargetInfo);
      if (!mainTargetInfo?.targetId) return;
      const proxy = await startCdpIsolationProxy(
        upstreamPort,
        tabManager,
        captureSessionSnapshot,
      );
      if (isQuitting() || win.isDestroyed()) {
        await proxy.close();
        return;
      }
      blockedPorts.setCdpProxyPort(proxy.port);
      const core = getCore();
      const sync = core
        ? new HubBrowserSync(core, proxy.port, proxy.token, blockedPorts)
        : null;
      onReady(proxy, sync);
      sync?.scheduleSync();
    } catch (err) {
      process.stderr.write(
        `[MeshAgent] 内置浏览器隔离代理启动失败: ${err instanceof Error ? err.message : String(err)}\n`,
      );
    }
  })();
}
