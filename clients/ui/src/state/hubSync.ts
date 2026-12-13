// Hub 控制面同步与单调序号守卫：负责设置、厂商、会话、Link/MCP 刷新与额度合并，避免同 Hub 乱序覆盖。

import type { HubEntry, HubNetworkPatch } from "../bridge/interface";
import type { Command, HubScope, ProviderKind, ProviderQuota, Reply } from "../protocol";
import { reportError, toError } from "./errors";
import { normalizeModelPrefs } from "./modelPrefs";
import * as notifyNav from "./notificationTarget";
import { restoreSessionList, useMesh } from "./store";

export interface HubSyncDeps {
  invoke: (command: Command) => Promise<Reply>;
  currentHubEpoch: () => number;
  isHubEpoch: (epoch: number) => boolean;
  updateHubNetwork: (hubId: string, patch: HubNetworkPatch) => Promise<HubEntry>;
  refreshCollabIfDirty: (parentId: string, epoch?: number) => Promise<void>;
}

let syncSeq = 0;
const appliedSync = {
  settings: 0,
  modelPrefs: 0,
  sessions: 0,
  providers: 0,
  links: 0,
  mcps: 0,
};

export type SyncScope = keyof typeof appliedSync;
export const nextSyncSeq = () => (syncSeq += 1);

export function claimSyncSeq(scope: SyncScope, seq: number): boolean {
  if (seq < appliedSync[scope]) return false;
  appliedSync[scope] = seq;
  return true;
}

/** 同步当前 Hub 名称到标题与已保存 Hub 列表，避免改名后侧栏/设置列表仍残留旧名。 */
export function applyHubName(hubId: string | null, name: string) {
  const clean = name.trim();
  if (!clean) return;
  useMesh.setState((s) => ({
    hubName: s.hubId === hubId ? clean : s.hubName,
    hubs: hubId
      ? s.hubs.map((item) =>
          item.hubId === hubId && item.name !== clean ? { ...item, name: clean } : item,
        )
      : s.hubs,
  }));
}

/** 将 Hub 下发的脱敏中继地址同步到本 Link 列表，确保手机离开局域网后可直接走中继。 */
function syncHubRelay(
  hubId: string | null,
  rawRelay: string | null,
  updateHubNetwork: HubSyncDeps["updateHubNetwork"],
) {
  if (!hubId) return;
  const clean = (rawRelay ?? "").split("?")[0]?.replace(/\/+$/, "") ?? "";
  const saved = useMesh.getState().hubs.find((h) => h.hubId === hubId)?.relayUrl ?? "";
  if (clean === saved) return;
  void updateHubNetwork(hubId, { relayUrl: clean }).catch(() => undefined);
}

/** 将 `hub_settings` 回包统一写入状态并按单调序号防同 Hub 乱序覆盖。 */
export function applyHubSettingsReply(
  hubId: string | null,
  reply: Extract<Reply, { type: "hub_settings" }>,
  updateHubNetwork?: HubSyncDeps["updateHubNetwork"],
  reqSeq?: number,
) {
  if (reqSeq !== undefined && !claimSyncSeq("settings", reqSeq)) return;
  applyHubName(hubId, reply.name);
  if (updateHubNetwork) syncHubRelay(hubId, reply.relay_url ?? null, updateHubNetwork);
  const applyPrefs = reqSeq === undefined || claimSyncSeq("modelPrefs", reqSeq);
  useMesh.setState((s) => ({
    idleMinutes: reply.idle_minutes,
    enabledModels: reply.enabled_models,
    delegatedModels: reply.delegated_models ?? {},
    autoCompact: reply.auto_compact ?? {},
    browserMcpEnabled: reply.browser_mcp_enabled ?? true,
    modelPrefs: applyPrefs ? normalizeModelPrefs(reply.model_prefs) : s.modelPrefs,
    relayUrl: reply.relay_url ?? null,
  }));
}

export function mergeQuotas(
  current: ProviderQuota[],
  incoming: ProviderQuota[],
  provider?: ProviderKind,
): ProviderQuota[] {
  if (!provider) return incoming;
  const next = new Map(incoming.map((q) => [q.provider, q]));
  const merged = current.map((q) => next.get(q.provider) ?? q);
  for (const q of incoming) if (!merged.some((x) => x.provider === q.provider)) merged.push(q);
  return merged;
}

const QUOTA_THROTTLE_MS = 120_000;
const lastQuotaProbe = new Map<string, number>();
export const clearQuotaThrottle = () => lastQuotaProbe.clear();

export async function probeQuotasSilent(deps: HubSyncDeps, epoch: number, provider?: ProviderKind) {
  const key = `${epoch}:${provider ?? "all"}`;
  const now = Date.now();
  if (now - (lastQuotaProbe.get(key) ?? 0) < QUOTA_THROTTLE_MS) return;
  lastQuotaProbe.set(key, now);
  try {
    const reply = await deps.invoke({ type: "probe_provider_quotas", provider: provider ?? null });
    if (!deps.isHubEpoch(epoch) || reply.type !== "quotas") return;
    useMesh.setState((s) => ({ quotas: mergeQuotas(s.quotas, reply.quotas, provider) }));
  } catch {
    // 后台预拉额度失败静默忽略，用户点击弹层刷新时仍可显式报错。
  }
}

/** 断线后先让旧连接上尚未返回的身份和列表请求失效。 */
export function clearLinkIdentity(seq = nextSyncSeq()) {
  if (!claimSyncSeq("links", seq)) return;
  claimSyncSeq("mcps", seq);
  useMesh.setState({ currentLink: null, links: [], externalMcps: [] });
}

async function syncLinksAndMcps(deps: HubSyncDeps, epoch: number) {
  const seq = nextSyncSeq();
  let linksReply: Reply;
  let mcpsReply: Reply;
  try {
    [linksReply, mcpsReply] = await Promise.all([
      deps.invoke({ type: "list_links" }),
      deps.invoke({ type: "list_external_mcps" }),
    ]);
  } catch (err) {
    if (deps.isHubEpoch(epoch) && toError(err).code === "unauthorized") clearLinkIdentity(seq);
    throw err;
  }
  if (!deps.isHubEpoch(epoch) || !claimSyncSeq("links", seq)) return;
  const cur = useMesh.getState().currentLink;
  const nextCurrent =
    linksReply.type === "links" && cur
      ? (linksReply.links.find((item) => item.id === cur.id) ?? cur)
      : cur;
  useMesh.setState({
    ...(linksReply.type === "links" ? { links: linksReply.links, currentLink: nextCurrent } : {}),
    ...(mcpsReply.type === "external_mcps" && claimSyncSeq("mcps", seq)
      ? { externalMcps: mcpsReply.servers }
      : {}),
  });
}

/** 收到 Hub 控制面变更广播后按域轻量同步，并按代际号与单调序号防串台乱序。 */
export async function syncHubScopes(deps: HubSyncDeps, scopes: Set<HubScope>, epoch: number) {
  const tasks: Promise<unknown>[] = [];
  if (scopes.has("links")) tasks.push(syncLinksAndMcps(deps, epoch));
  if (scopes.has("settings")) {
    const seq = nextSyncSeq();
    tasks.push(
      deps.invoke({ type: "get_hub_settings" }).then((reply) => {
        if (deps.isHubEpoch(epoch) && reply.type === "hub_settings") {
          applyHubSettingsReply(useMesh.getState().hubId, reply, deps.updateHubNetwork, seq);
        }
      }),
    );
  }
  if (scopes.has("providers")) {
    const seq = nextSyncSeq();
    tasks.push(
      deps.invoke({ type: "list_providers", force_refresh: false }).then((reply) => {
        if (deps.isHubEpoch(epoch) && reply.type === "providers" && claimSyncSeq("providers", seq))
          useMesh.setState({ providers: reply.providers });
      }),
    );
  }
  if (scopes.has("mcps") && useMesh.getState().currentLink !== null) {
    const seq = nextSyncSeq();
    tasks.push(
      deps.invoke({ type: "list_external_mcps" }).then((reply) => {
        if (deps.isHubEpoch(epoch) && reply.type === "external_mcps" && claimSyncSeq("mcps", seq))
          useMesh.setState({ externalMcps: reply.servers });
      }),
    );
  }
  await Promise.allSettled(tasks);
}

/** 连上 Hub 后并发拉取会话、厂商、设置与 Link 身份；全部写入按代际号与单调序号守卫。 */
export async function refreshHubWith(deps: HubSyncDeps) {
  const epoch = deps.currentHubEpoch();
  const sessSeq = nextSyncSeq();
  const provSeq = nextSyncSeq();
  const setSeq = nextSyncSeq();
  notifyNav.markSessionsLoading(epoch);
  const results = await Promise.allSettled([
    deps
      .invoke({ type: "list_sessions", include_archived: true, query: null })
      .then((reply) => {
        if (!deps.isHubEpoch(epoch) || !claimSyncSeq("sessions", sessSeq)) return;
        if (reply.type !== "sessions") {
          notifyNav.clearNotificationTargetForEpoch(epoch);
          return;
        }
        restoreSessionList(reply.sessions);
        const opened = notifyNav.applyNotificationOnSessionsReady(
          useMesh.getState().hubId,
          epoch,
          deps.isHubEpoch,
        );
        if (opened && useMesh.getState().collabDirty[opened]) {
          void deps.refreshCollabIfDirty(opened, epoch);
        }
      })
      .catch((err) => {
        notifyNav.clearNotificationTargetForEpoch(epoch);
        throw err;
      }),
    deps.invoke({ type: "list_providers", force_refresh: false }).then((reply) => {
      if (
        deps.isHubEpoch(epoch) &&
        reply.type === "providers" &&
        claimSyncSeq("providers", provSeq)
      )
        useMesh.setState({ providers: reply.providers });
    }),
    deps.invoke({ type: "get_hub_settings" }).then((reply) => {
      if (deps.isHubEpoch(epoch) && reply.type === "hub_settings") {
        applyHubSettingsReply(useMesh.getState().hubId, reply, deps.updateHubNetwork, setSeq);
      }
    }),
    syncLinksAndMcps(deps, epoch),
  ]);
  if (!deps.isHubEpoch(epoch)) return;
  const failed = results.find((r) => r.status === "rejected");
  if (failed?.status === "rejected") reportError(failed.reason);
  void probeQuotasSilent(deps, epoch);
}
