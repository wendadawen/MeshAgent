// 前端通信抽象接口（7 大交接点之一）。
//
// `state/` 与 `views/` 只允许依赖本接口，严禁直接导入 Tauri API 或原生 WebSocket；
// 桌面端、移动端与未来网页端通过替换本接口的实现做到 100% 界面代码共用。

import type { Command, EventEnvelope, Reply, ServerInfo } from "../protocol";

/** 单个 Hub 的连接目标。 */
export interface HubTarget {
  hubId: string;
  name: string;
  lanUrls: string[];
  relayUrl?: string | null;
  token?: string | null;
}

/** Hub 连接状态快照。 */
export type HubConnectionState =
  | { state: "disconnected" }
  | { state: "connecting" }
  | {
      state: "connected";
      server: ServerInfo;
      latestSeq: number;
      latencyMs: number | null;
    }
  | { state: "reconnecting"; attempt: number; lastError: string };

/** 桥接层推送给状态层的统一事件。 */
export type BridgeEvent =
  | { kind: "state_changed"; hubId: string; connection: HubConnectionState }
  | { kind: "envelope"; hubId: string; envelope: EventEnvelope };

/** 本机后台守护进程状态（仅桌面端支持启停）。 */
export interface LocalDaemonStatus {
  supported: boolean;
  running: boolean;
  wsUrl: string | null;
  nodeName: string | null;
}

/** 宿主平台能力声明（用于按能力显隐局部按钮，避免在界面层写死平台判断）。 */
export interface BridgeCapabilities {
  canManageLocalDaemon: boolean;
  canNativeNotify: boolean;
}

/** 前端唯一允许调用的通信契约。 */
export interface ClientBridge {
  readonly capabilities: BridgeCapabilities;
  /** 连接指定 Hub（若已存在同 hubId 连接则更新重连）。 */
  connect(target: HubTarget): Promise<void>;
  /** 断开指定 Hub。 */
  disconnect(hubId: string): Promise<void>;
  /** 查询指定 Hub 当前连接状态。 */
  getHubState(hubId: string): Promise<HubConnectionState>;
  /** 向指定 Hub 发送强类型 RPC 指令并获取强类型返回。 */
  invoke(hubId: string, command: Command): Promise<Reply>;
  /** 订阅所有 Hub 的连接状态变化与实时事件流，返回取消订阅函数。 */
  subscribe(listener: (event: BridgeEvent) => void): () => void;
  /** 查询本机后台状态（移动端与网页端返回 supported: false）。 */
  localDaemonStatus(): Promise<LocalDaemonStatus>;
  /** 一键启动并连接本机后台服务（仅桌面端可用）。 */
  startLocalDaemon(): Promise<HubTarget>;
  /** 停止本机后台服务（仅桌面端可用）。 */
  stopLocalDaemon(): Promise<void>;
}
