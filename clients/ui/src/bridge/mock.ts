// 内存模拟通信桥：供纯浏览器 `npm run dev:mock` 秒级预览所有界面状态（由前端子代理完善场景）。

import type { Command, Reply } from "../protocol";
import type {
  BridgeEvent,
  ClientBridge,
  HostConnectionState,
  HostTarget,
  LocalDaemonStatus,
} from "./interface";

export function createMockBridge(): ClientBridge {
  const listeners = new Set<(event: BridgeEvent) => void>();
  const states = new Map<string, HostConnectionState>();

  const emit = (event: BridgeEvent): void => {
    for (const listener of listeners) {
      listener(event);
    }
  };

  return {
    capabilities: {
      canManageLocalDaemon: true,
      canNativeNotify: false,
    },
    async connect(target: HostTarget): Promise<void> {
      const next: HostConnectionState = {
        state: "connected",
        server: {
          node_id: target.hostId,
          name: target.name,
          version: "0.1.0",
          platform: "macos",
        },
        latestSeq: 0,
        latencyMs: 2,
      };
      states.set(target.hostId, next);
      emit({ kind: "state_changed", hostId: target.hostId, connection: next });
    },
    async disconnect(hostId: string): Promise<void> {
      const next: HostConnectionState = { state: "disconnected" };
      states.set(hostId, next);
      emit({ kind: "state_changed", hostId, connection: next });
    },
    async getHostState(hostId: string): Promise<HostConnectionState> {
      return states.get(hostId) ?? { state: "disconnected" };
    },
    async invoke(_hostId: string, command: Command): Promise<Reply> {
      if (command.type === "ping") {
        return { type: "pong", server_time: Date.now() };
      }
      return { type: "ok" };
    },
    subscribe(listener: (event: BridgeEvent) => void): () => void {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    async localDaemonStatus(): Promise<LocalDaemonStatus> {
      return {
        supported: true,
        running: true,
        wsUrl: "ws://127.0.0.1:39771/ws",
        nodeName: "本机模拟节点",
      };
    },
    async startLocalDaemon(): Promise<HostTarget> {
      return {
        hostId: "local",
        name: "本机模拟节点",
        lanUrls: ["ws://127.0.0.1:39771/ws"],
        token: "mock-token",
      };
    },
    async stopLocalDaemon(): Promise<void> {
      // 模拟停止本机后台
    },
  };
}
