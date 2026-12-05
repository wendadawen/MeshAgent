// 运行时通信桥自动选择（优先 Tauri 原生壳；纯浏览器模式默认使用内存模拟桥便于秒级热开发）。

import type { ClientBridge } from "./interface";
import { createMockBridge } from "./mock";
import { createTauriBridge } from "./tauri";

export type {
  BridgeCapabilities,
  BridgeEvent,
  ClientBridge,
  HostConnectionState,
  HostTarget,
  LocalDaemonStatus,
} from "./interface";

declare global {
  interface Window {
    __TAURI_INTERNALS__?: unknown;
  }
}

export function createActiveBridge(): ClientBridge {
  const mode = import.meta.env.VITE_MESH_BRIDGE;
  if (mode === "mock") {
    return createMockBridge();
  }
  if (typeof window !== "undefined" && window.__TAURI_INTERNALS__ !== undefined) {
    return createTauriBridge();
  }
  return createMockBridge();
}
