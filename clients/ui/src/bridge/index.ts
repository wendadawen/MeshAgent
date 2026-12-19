// 运行时选择通信桥：Tauri 原生壳内用原生桥，纯浏览器开发时按需加载模拟桥。

import type { ClientBridge } from "./interface";
import { createTauriBridge } from "./tauri";

declare global {
  interface Window {
    __TAURI_INTERNALS__?: unknown;
  }
}

export async function loadBridge(): Promise<ClientBridge> {
  if (import.meta.env.VITE_MESH_BRIDGE !== "mock" && window.__TAURI_INTERNALS__ !== undefined) {
    return createTauriBridge();
  }
  const { createMockBridge } = await import("./mock");
  return createMockBridge();
}
