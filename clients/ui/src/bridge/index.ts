// 运行时选择并缓存通信桥单例：优先 Electron 桌面端原生桥，其次 Tauri 原生桥，纯浏览器开发时按需加载模拟桥。

import { createElectronBridge } from "./electron";
import type { ClientBridge } from "./interface";
import { createTauriBridge } from "./tauri";

declare global {
  interface Window {
    __TAURI_INTERNALS__?: unknown;
  }
}

let bridgePromise: Promise<ClientBridge> | null = null;

export function loadBridge(): Promise<ClientBridge> {
  if (!bridgePromise) {
    bridgePromise = (async () => {
      if (import.meta.env.VITE_MESH_BRIDGE !== "mock") {
        if (window.__MESH_ELECTRON__ != null) {
          return createElectronBridge();
        }
        if (window.__TAURI_INTERNALS__ != null) {
          return createTauriBridge();
        }
      }
      const { createMockBridge } = await import("./mock");
      return createMockBridge();
    })().catch((err) => {
      bridgePromise = null;
      throw err;
    });
  }
  return bridgePromise;
}
