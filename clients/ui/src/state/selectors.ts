// 视图读取仓库的常用选择器（只订阅需要的那一小块，避免无关重绘）。

import { useShallow } from "zustand/react/shallow";
import { useMemo } from "react";
import type { HubEntry } from "../bridge/interface";
import { capabilities } from "./connection";
import { isOnThisMachine } from "./localHub";
import { compareSemver } from "../lib/format";
import { filterVisibleModels } from "./modelPrefs";
import { useMesh } from "./store";
import { sessionById, sessionGroups } from "./sessionIndex";
import { EMPTY_TIMELINE } from "./timeline";
import { useUpdater } from "./updater";
import {
  isStatusBusy,
  type ModelInfo,
  type ProviderKind,
  type QueuedMessage,
  type Session,
  type Timeline,
} from "./types";

interface HubStatus {
  current: HubEntry | undefined;
  online: boolean;
  /** 当前 Hub（或还没有 Hub 时）是一台已停止的同机 Hub，可以在本机启动。 */
  localStopped: boolean;
  /** 本机运行的 Hub 版本落后于当前桌面客户端，需要重启换新。 */
  localOutdated: { appVersion: string; serverVersion: string } | null;
  /** 一句话状态：「局域网 · 6ms」「已停止」「重连第 2 次」「离线」。 */
  meta: string;
  /** 状态指示点语义色（全端单一真源）。 */
  tone: "online" | "relay" | "warn" | "offline";
}

/** 判断当前选中的 Hub 是否位于本机（返回原始布尔值，避免无关 Hub 列表变化触发重绘）。 */
export function useIsLocalHub(): boolean {
  return useMesh((s) => isOnThisMachine(s.hubs.find((item) => item.hubId === s.hubId)));
}

/** 判断当前选中的 Hub 是否为远端主机（已存在且不在本机）。 */
export function useIsRemoteHub(): boolean {
  return useMesh((s) => {
    const hub = s.hubs.find((item) => item.hubId === s.hubId);
    return hub !== undefined && !isOnThisMachine(hub);
  });
}

/** 当前 Hub 的连接概况（横幅、侧栏、Hub 列表与 Hub 服务页共用）。 */
export function useHubStatus(): HubStatus {
  const hubs = useMesh((s) => s.hubs);
  const hubId = useMesh((s) => s.hubId);
  const connection = useMesh((s) => s.connection);
  const reconnectGrace = useMesh((s) => s.reconnectGrace);
  const localHub = useMesh((s) => s.localHub);
  const appVersion = useUpdater((s) => s.state.current);
  const current = hubs.find((hub) => hub.hubId === hubId);
  const online = connection.state === "connected";
  const localStopped =
    !online && localHub.supported && !localHub.running && (!current || isOnThisMachine(current));
  // 纯前端热更会抬高 state.current 但不会升级原生内嵌 mesh-server；优先以原生 appVersion 与后端 autoUpgradePending 为准。
  const targetHubVersion = localHub.appVersion ?? appVersion;
  const embeddedUpToDate =
    localHub.running && localHub.embedded && localHub.autoUpgradePending === false;
  const localOutdated =
    online &&
    capabilities().canStartLocalHub &&
    isOnThisMachine(current) &&
    !embeddedUpToDate &&
    targetHubVersion &&
    compareSemver(targetHubVersion, connection.server.version) > 0
      ? { appVersion: targetHubVersion, serverVersion: connection.server.version }
      : null;
  const viaLabel =
    connection.state === "connected" ? (connection.via === "relay" ? "中继" : "局域网") : "";
  const quietReconnecting =
    !localStopped && connection.state === "reconnecting" && reconnectGrace !== null;
  const meta =
    connection.state === "connected"
      ? connection.latencyMs !== null
        ? `${viaLabel} · ${connection.latencyMs}ms`
        : viaLabel
      : quietReconnecting
        ? reconnectGrace.meta
        : localStopped
          ? "已停止"
          : connection.state === "reconnecting"
            ? `重连第 ${connection.attempt} 次`
            : "离线";
  const tone: HubStatus["tone"] =
    connection.state === "connected"
      ? connection.via === "relay"
        ? "relay"
        : "online"
      : localStopped || connection.state === "disconnected"
        ? "offline"
        : quietReconnecting
          ? reconnectGrace.via === "relay"
            ? "relay"
            : "online"
          : "warn";
  return { current, online, localStopped, localOutdated, meta, tone };
}

/** 凭证被撤销或 Hub 身份变了：同一凭证再连也没用，只能重新配对。 */
export function useNeedsRepair(): boolean {
  return useMesh(
    ({ connection: c }) =>
      c.state === "disconnected" &&
      (c.reason?.code === "unauthorized" || c.reason?.code === "hub_key_mismatch"),
  );
}

const NO_MODELS: ModelInfo[] = [];
const NO_QUEUE: QueuedMessage[] = [];

export function useActiveSession(): Session | null {
  return useMesh((s) => sessionById(s.sessions, s.activeId) ?? null);
}

export function useSession(sessionId: string | null): Session | null {
  return useMesh((s) => sessionById(s.sessions, sessionId) ?? null);
}

export function useModels(kind: ProviderKind | undefined): ModelInfo[] {
  return useMesh((s) => s.providers.find((p) => p.kind === kind)?.models ?? NO_MODELS);
}

export function useVisibleModels(
  kind: ProviderKind | undefined,
  alwaysKeepId?: string | null,
): ModelInfo[] {
  const models = useModels(kind);
  const available = useMesh((s) => s.providers.find((p) => p.kind === kind)?.available ?? false);
  const hiddenIds = useMesh((s) => (kind ? s.modelPrefs.hidden_models?.[kind] : undefined));
  const pinnedIds = useMesh((s) => (kind ? s.modelPrefs.pinned_models?.[kind] : undefined));
  return useMemo(
    () =>
      available ? filterVisibleModels(models, alwaysKeepId, { hiddenIds, pinnedIds }) : NO_MODELS,
    [available, models, hiddenIds, pinnedIds, alwaysKeepId],
  );
}

export function useTimeline(sessionId: string | null): Timeline {
  return useMesh((s) => (sessionId ? (s.timelines[sessionId] ?? EMPTY_TIMELINE) : EMPTY_TIMELINE));
}

export function useQueue(sessionId: string | null): QueuedMessage[] {
  return useMesh((s) => (sessionId ? (s.queues[sessionId] ?? NO_QUEUE) : NO_QUEUE));
}

export function isBusy(session: Session | null | undefined): boolean {
  return isStatusBusy(session?.status);
}

/** 会话当前回合是否停在等待自动继续。 */
export function useWaitingResume(sessionId: string): boolean {
  return useMesh((s) => {
    const timeline = s.timelines[sessionId];
    const turn = timeline && timeline.open !== null ? timeline.entries[timeline.open] : undefined;
    return turn?.kind === "turn" && Boolean(turn.resumeAt);
  });
}

/** 任务面板只汇总当前会话和直属子会话；标题或进度变化不应触发整组任务重拉。 */
export function useTaskOwnerIds(sessionId: string): string[] {
  const select = useShallow((s: ReturnType<typeof useMesh.getState>) => [
    sessionId,
    ...(sessionGroups(s.sessions).children.get(sessionId) ?? []),
  ]);
  return useMesh(select);
}
