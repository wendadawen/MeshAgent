// Hub 控制面同步与单调序号守卫：负责设置、厂商、会话、Link/MCP 刷新与额度合并，避免同 Hub 乱序覆盖。

import type { HubScope, ProviderKind, ProviderQuota, Reply } from "../protocol";
import { refreshCollabIfDirty } from "./collaboration";
import { reportError, toError } from "./errors";
import { normalizeModelPrefs } from "./modelPrefs";
import * as notifyNav from "./notificationTarget";
import { currentHubEpoch, invoke, isHubEpoch, updateHubNetwork } from "./rpc";
import { captureSessionListToken, restoreSessionList, useMesh } from "./store";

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
function syncHubRelay(hubId: string | null, rawRelay: string | null) {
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
  syncRelay = false,
  reqSeq?: number,
) {
  if (reqSeq !== undefined && !claimSyncSeq("settings", reqSeq)) return;
  applyHubName(hubId, reply.name);
  if (syncRelay) syncHubRelay(hubId, reply.relay_url ?? null);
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

// 后台预拉与手动刷新共用序号：旧全量回包只能补入未被后续单厂商刷新覆盖的项。
let allQuotaSeq = 0;
const providerQuotaSeq = new Map<ProviderKind, number>();
export async function probeQuotas(epoch: number, provider?: ProviderKind) {
  if (!isHubEpoch(epoch)) return;
  const seq = nextSyncSeq();
  if (provider) providerQuotaSeq.set(provider, seq);
  else allQuotaSeq = seq;
  const fresh = (kind: ProviderKind) =>
    seq >= Math.max(allQuotaSeq, providerQuotaSeq.get(kind) ?? 0);
  const reply = await invoke({ type: "probe_provider_quotas", provider: provider ?? null });
  if (
    !isHubEpoch(epoch) ||
    reply.type !== "quotas" ||
    seq < allQuotaSeq ||
    (provider && !fresh(provider))
  )
    return;
  useMesh.setState((s) => {
    const incoming = reply.quotas.filter(
      (q) => fresh(q.provider) && (!provider || q.provider === provider),
    );
    return {
      quotas: provider
        ? mergeQuotas(s.quotas, incoming, provider)
        : [...incoming, ...s.quotas.filter((q) => !fresh(q.provider))],
    };
  });
}

const QUOTA_THROTTLE_MS = 120_000;
const lastQuotaProbe = new Map<string, number>();
export const clearQuotaThrottle = () => lastQuotaProbe.clear();

export async function probeQuotasSilent(epoch: number, provider?: ProviderKind) {
  const key = `${epoch}:${provider ?? "all"}`;
  const now = Date.now();
  if (now - (lastQuotaProbe.get(key) ?? 0) < QUOTA_THROTTLE_MS) return;
  lastQuotaProbe.set(key, now);
  try {
    await probeQuotas(epoch, provider);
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

async function syncLinksAndMcps(epoch: number) {
  const seq = nextSyncSeq();
  let linksReply: Reply;
  let mcpsReply: Reply;
  try {
    [linksReply, mcpsReply] = await Promise.all([
      invoke({ type: "list_links" }),
      invoke({ type: "list_external_mcps" }),
    ]);
  } catch (err) {
    if (isHubEpoch(epoch) && toError(err).code === "unauthorized") clearLinkIdentity(seq);
    throw err;
  }
  if (!isHubEpoch(epoch) || !claimSyncSeq("links", seq)) return;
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
export async function syncHubScopes(scopes: Set<HubScope>, epoch: number) {
  const tasks: Promise<unknown>[] = [];
  if (scopes.has("links")) tasks.push(syncLinksAndMcps(epoch));
  if (scopes.has("settings")) {
    const seq = nextSyncSeq();
    tasks.push(
      invoke({ type: "get_hub_settings" }).then((reply) => {
        if (isHubEpoch(epoch) && reply.type === "hub_settings") {
          applyHubSettingsReply(useMesh.getState().hubId, reply, true, seq);
        }
      }),
    );
  }
  if (scopes.has("providers")) {
    const seq = nextSyncSeq();
    tasks.push(
      invoke({ type: "list_providers", force_refresh: false }).then((reply) => {
        if (isHubEpoch(epoch) && reply.type === "providers" && claimSyncSeq("providers", seq)) {
          useMesh.setState({ providers: reply.providers });
        }
      }),
    );
  }
  if (scopes.has("mcps")) {
    const seq = nextSyncSeq();
    tasks.push(
      invoke({ type: "list_external_mcps" }).then((reply) => {
        if (isHubEpoch(epoch) && reply.type === "external_mcps" && claimSyncSeq("mcps", seq)) {
          useMesh.setState({ externalMcps: reply.servers });
        }
      }),
    );
  }
  await Promise.allSettled(tasks);
}

/** 连上 Hub 后并发拉取会话、厂商、设置与 Link 身份；全部写入按代际号与单调序号守卫。 */
export async function refreshHub() {
  const epoch = currentHubEpoch();
  const sessSeq = nextSyncSeq();
  const listToken = captureSessionListToken();
  const provSeq = nextSyncSeq();
  const setSeq = nextSyncSeq();
  notifyNav.markSessionsLoading(epoch);
  const results = await Promise.allSettled([
    invoke({ type: "list_sessions", include_archived: true, query: null })
      .then((reply) => {
        if (!isHubEpoch(epoch) || !claimSyncSeq("sessions", sessSeq)) return;
        if (reply.type !== "sessions") {
          notifyNav.finishSessionsLoading(epoch);
          return;
        }
        restoreSessionList(reply.sessions, listToken);
        const opened = notifyNav.applyNotificationOnSessionsReady(
          useMesh.getState().hubId,
          epoch,
          isHubEpoch,
        );
        if (opened && useMesh.getState().collabDirty[opened]) {
          void refreshCollabIfDirty(opened, epoch);
        }
      })
      .catch((err) => {
        notifyNav.finishSessionsLoading(epoch);
        throw err;
      }),
    invoke({ type: "list_providers", force_refresh: false }).then((reply) => {
      if (isHubEpoch(epoch) && reply.type === "providers" && claimSyncSeq("providers", provSeq)) {
        useMesh.setState({ providers: reply.providers });
      }
    }),
    invoke({ type: "get_hub_settings" }).then((reply) => {
      if (isHubEpoch(epoch) && reply.type === "hub_settings") {
        applyHubSettingsReply(useMesh.getState().hubId, reply, true, setSeq);
      }
    }),
    syncLinksAndMcps(epoch),
  ]);
  if (!isHubEpoch(epoch)) return;
  const failed = results.find((r) => r.status === "rejected");
  if (failed?.status === "rejected") reportError(failed.reason);
  void probeQuotasSilent(epoch);
}
