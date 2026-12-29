// Electron 桌面主进程原生菜单、重启辅助与自定义安全协议注册（从 main.ts 拆出以控制单文件体量）。

import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { app, Menu, protocol, type MenuItemConstructorOptions } from "electron";
import type { DesktopCoreClient } from "./coreClient.js";
import { APP_SCHEME } from "./ipcPolicy.js";
import { MIME_BY_EXT, PREVIEW_SCHEME } from "./mainHelpers.js";
import type { PreviewResponseDto } from "./types.js";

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
  uiDistDir: string,
  appCsp: string,
  getCore: () => DesktopCoreClient | null,
): void {
  protocol.handle(APP_SCHEME, (request) => {
    const parsed = new URL(request.url);
    if (parsed.hostname !== "app") {
      return new Response("Not Found", { status: 404 });
    }
    let decodedPath: string;
    try {
      decodedPath = decodeURIComponent(parsed.pathname);
    } catch {
      return new Response("Bad Request", { status: 400 });
    }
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
      return new Response("未找到前端构建产物", { status: 404 });
    }
    const ext = path.extname(filePath).toLowerCase();
    const body = fs.readFileSync(filePath);
    return new Response(body, {
      status: 200,
      headers: {
        "Content-Type": MIME_BY_EXT[ext] ?? "application/octet-stream",
        "Content-Security-Policy": appCsp,
        "X-Content-Type-Options": "nosniff",
      },
    });
  });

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
