// 视图读取仓库的常用选择器（只订阅需要的那一小块，避免无关重绘）。

import { useShallow } from "zustand/react/shallow";
import { useMemo } from "react";
import type { HubEntry } from "../bridge/interface";
import { capabilities, isOnThisMachine } from "./connection";
import { compareSemver } from "./format";
import { useMesh } from "./store";
import { EMPTY_TIMELINE } from "./timeline";
import { useUpdater } from "./updater";
import type {
  ModelInfo,
  ProviderKind,
  QueuedMessage,
  Session,
  SessionStatus,
  Timeline,
} from "./types";

export interface HubStatus {
  current: HubEntry | undefined;
  online: boolean;
  /** 当前 Hub（或还没有 Hub 时）是一台已停止的同机 Hub，可以在本机启动。 */
  localStopped: boolean;
  /** 本机运行的 Hub 版本落后于当前桌面客户端，需要重启换新。 */
  localOutdated: { appVersion: string; serverVersion: string } | null;
  /** 一句话状态：「局域网 · 6ms」「已停止」「重连第 2 次」「离线」。 */
  meta: string;
}

/** 当前 Hub 的连接概况（横幅、侧栏、Hub 列表与 Hub 服务页共用）。 */
export function useHubStatus(): HubStatus {
  const hubs = useMesh((s) => s.hubs);
  const hubId = useMesh((s) => s.hubId);
  const connection = useMesh((s) => s.connection);
  const localHub = useMesh((s) => s.localHub);
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const appVersion = useUpdater((s) => s.state.current);
  const current = hubs.find((hub) => hub.hubId === hubId);
  const online = connection.state === "connected";
  const localStopped =
    !online && localHub.supported && !localHub.running && (!current || isOnThisMachine(current));
  const localOutdated =
    online &&
    isAdmin &&
    capabilities().canStartLocalHub &&
    isOnThisMachine(current) &&
    appVersion &&
    compareSemver(appVersion, connection.server.version) > 0
      ? { appVersion, serverVersion: connection.server.version }
      : null;
  const viaLabel =
    connection.state === "connected" ? (connection.via === "relay" ? "中继" : "局域网") : "";
  const meta =
    connection.state === "connected"
      ? connection.latencyMs !== null
        ? `${viaLabel} · ${connection.latencyMs}ms`
        : viaLabel
      : localStopped
        ? "已停止"
        : connection.state === "reconnecting"
          ? `重连第 ${connection.attempt} 次`
          : "离线";
  return { current, online, localStopped, localOutdated, meta };
}

const NO_MODELS: ModelInfo[] = [];
const NO_QUEUE: QueuedMessage[] = [];

export function useActiveSession(): Session | null {
  return useMesh((s) => s.sessions.find((x) => x.id === s.activeId) ?? null);
}

export function useSession(sessionId: string | null): Session | null {
  return useMesh((s) => (sessionId ? (s.sessions.find((x) => x.id === sessionId) ?? null) : null));
}

export function useModels(kind: ProviderKind | undefined): ModelInfo[] {
  return useMesh((s) => s.providers.find((p) => p.kind === kind)?.models ?? NO_MODELS);
}

/** 按用户自定义勾选过滤模型；未自定义时返回全部，并可强制保留当前会话正在使用的模型。 */
export function filterVisibleModels(
  models: ModelInfo[],
  enabledIds: string[] | undefined,
  alwaysKeepId?: string | null,
): ModelInfo[] {
  if (enabledIds === undefined) return models;
  return models.filter((m) => enabledIds.includes(m.id) || (alwaysKeepId && m.id === alwaysKeepId));
}

export function useVisibleModels(
  kind: ProviderKind | undefined,
  alwaysKeepId?: string | null,
): ModelInfo[] {
  const models = useModels(kind);
  const enabledIds = useMesh((s) => (kind ? s.enabledModels[kind] : undefined));
  return useMemo(
    () => filterVisibleModels(models, enabledIds, alwaysKeepId),
    [models, enabledIds, alwaysKeepId],
  );
}

export function useTimeline(sessionId: string | null): Timeline {
  return useMesh((s) => (sessionId ? (s.timelines[sessionId] ?? EMPTY_TIMELINE) : EMPTY_TIMELINE));
}

export function useQueue(sessionId: string | null): QueuedMessage[] {
  return useMesh((s) => (sessionId ? (s.queues[sessionId] ?? NO_QUEUE) : NO_QUEUE));
}

export function isStatusBusy(status: SessionStatus | undefined): boolean {
  return status === "running" || status === "waiting_approval";
}

export function isBusy(session: Session | null | undefined): boolean {
  return isStatusBusy(session?.status);
}

/** 任务面板只汇总当前会话和直属子会话；标题或进度变化不应触发整组任务重拉。 */
export function useTaskOwnerIds(sessionId: string): string[] {
  const select = useShallow((s: ReturnType<typeof useMesh.getState>) => [
    sessionId,
    ...s.sessions
      .filter((item) => item.parent_id === sessionId && !item.archived)
      .map((item) => item.id)
      .sort(),
  ]);
  return useMesh(select);
}
