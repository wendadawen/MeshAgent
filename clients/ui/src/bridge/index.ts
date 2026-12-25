// 运行时选择并缓存通信桥单例：Tauri 原生壳内用原生桥，纯浏览器开发时按需加载模拟桥。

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
      if (import.meta.env.VITE_MESH_BRIDGE !== "mock" && window.__TAURI_INTERNALS__ !== undefined) {
        return createTauriBridge();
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
