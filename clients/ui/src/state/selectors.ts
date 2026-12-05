// 视图读取仓库的常用选择器（只订阅需要的那一小块，避免无关重绘）。

import type { HubEntry } from "../bridge/interface";
import { isOnThisMachine } from "./connection";
import { useMesh } from "./store";
import { EMPTY_TIMELINE } from "./timeline";
import type { ModelInfo, ProviderInfo, ProviderKind, QueuedMessage, Session, SlashCommand, Timeline } from "./types";

export interface HubStatus {
  current: HubEntry | undefined;
  online: boolean;
  /** 当前 Hub（或还没有 Hub 时）是一台已停止的同机 Hub，可以在本机启动。 */
  localStopped: boolean;
  /** 一句话状态：「局域网 · 6ms」「已停止」「重连第 2 次」「离线」。 */
  meta: string;
}

/** 当前 Hub 的连接概况（横幅、侧栏、Hub 列表与 Hub 服务页共用）。 */
export function useHubStatus(): HubStatus {
  const hubs = useMesh((s) => s.hubs);
  const hubId = useMesh((s) => s.hubId);
  const connection = useMesh((s) => s.connection);
  const localHub = useMesh((s) => s.localHub);
  const current = hubs.find((hub) => hub.hubId === hubId);
  const online = connection.state === "connected";
  const localStopped = !online && localHub.supported && !localHub.running && (!current || isOnThisMachine(current));
  const meta =
    connection.state === "connected"
      ? connection.latencyMs !== null
        ? `局域网 · ${connection.latencyMs}ms`
        : "局域网"
      : localStopped
        ? "已停止"
        : connection.state === "reconnecting"
          ? `重连第 ${connection.attempt} 次`
          : "离线";
  return { current, online, localStopped, meta };
}

const NO_MODELS: ModelInfo[] = [];
const NO_QUEUE: QueuedMessage[] = [];
const NO_SLASH: SlashCommand[] = [];

export function useActiveSession(): Session | null {
  return useMesh((s) => s.sessions.find((x) => x.id === s.activeId) ?? null);
}

export function useSession(sessionId: string | null): Session | null {
  return useMesh((s) => (sessionId ? (s.sessions.find((x) => x.id === sessionId) ?? null) : null));
}

export function useProvider(kind: ProviderKind | undefined): ProviderInfo | null {
  return useMesh((s) => s.providers.find((p) => p.kind === kind) ?? null);
}

export function useModels(kind: ProviderKind | undefined): ModelInfo[] {
  return useMesh((s) => s.providers.find((p) => p.kind === kind)?.models ?? NO_MODELS);
}

export function useTimeline(sessionId: string | null): Timeline {
  return useMesh((s) => (sessionId ? (s.timelines[sessionId] ?? EMPTY_TIMELINE) : EMPTY_TIMELINE));
}

export function useQueue(sessionId: string | null): QueuedMessage[] {
  return useMesh((s) => (sessionId ? (s.queues[sessionId] ?? NO_QUEUE) : NO_QUEUE));
}

export function useSlash(sessionId: string | null): SlashCommand[] {
  return useMesh((s) => (sessionId ? (s.slash[sessionId] ?? NO_SLASH) : NO_SLASH));
}

export function isBusy(session: Session | null): boolean {
  return session?.status === "running" || session?.status === "waiting_approval";
}
