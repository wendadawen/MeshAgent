// 视图读取仓库的常用选择器（只订阅需要的那一小块，避免无关重绘）。

import { useMemo } from "react";
import type { HubEntry } from "../bridge/interface";
import { capabilities, isOnThisMachine } from "./connection";
import { compareSemver } from "./format";
import { useMesh } from "./store";
import { EMPTY_TIMELINE } from "./timeline";
import { useUpdater } from "./updater";
import type {
  AccountProfile,
  ModelInfo,
  ProviderInfo,
  ProviderKind,
  ProxyEntry,
  QueuedMessage,
  Session,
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

export function useProvider(kind: ProviderKind | undefined): ProviderInfo | null {
  return useMesh((s) => s.providers.find((p) => p.kind === kind) ?? null);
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

export function isBusy(session: Session | null): boolean {
  return session?.status === "running" || session?.status === "waiting_approval";
}

/** 构造某厂商「本机默认登录」策略记录的约定 ID。 */
export function defaultAccountId(provider: ProviderKind): string {
  return `default:${provider}`;
}

/** 构造代理池条目的完整代理 URL。 */
export function proxyEntryUrl(entry: ProxyEntry): string {
  return `${entry.scheme.toLowerCase()}://${entry.endpoint}`;
}

/** 列出指定厂商下用户创建的自定义隔离账号（不含 default:<provider> 默认策略行）。 */
export function customAccountsOf(
  accounts: AccountProfile[],
  provider: ProviderKind,
): AccountProfile[] {
  const defId = defaultAccountId(provider);
  return accounts.filter((a) => a.provider === provider && a.id !== defId);
}

/** 查找会话当前绑定的账号展示名（未绑定自定义账号时显示「本机登录」）。 */
export function useAccountLabel(provider: ProviderKind, accountId: string | null): string {
  return useMesh((s) => {
    if (!accountId) return "本机登录";
    return (
      s.accounts.find((a) => a.provider === provider && a.id === accountId)?.label ?? "本机登录"
    );
  });
}

/** 查找会话当前生效的代理与防国内直连摘要。 */
export function useAccountProxySummary(provider: ProviderKind, accountId: string | null): string {
  return useMesh((s) => {
    const targetId = accountId ?? defaultAccountId(provider);
    const profile = s.accounts.find((a) => a.id === targetId);
    if (!profile) return "直连";
    const proxyName = profile.proxy_url
      ? (s.proxies.find((p) => proxyEntryUrl(p) === profile.proxy_url)?.name ?? profile.proxy_url)
      : "直连";
    return profile.block_cn_direct ? `${proxyName} · 防国内直连` : proxyName;
  });
}
