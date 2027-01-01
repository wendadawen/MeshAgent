// Hub 控制面同步与单调序号守卫：负责设置、厂商、会话、Link/MCP 刷新与额度合并，避免同 Hub 乱序覆盖。

import type { HubScope, ProviderKind, ProviderQuota, Reply } from "../protocol";
import { refreshCollabIfDirty } from "./collabRefresh";
import { alertError, reportError, toError } from "./errors";
import { normalizeRelayUrl } from "../lib/format";
import { normalizeModelPrefs } from "./modelPrefs";
import * as notifyNav from "./notificationTarget";
import { readShellCache, readTimelineCache, scheduleShellCacheWrite } from "./offlineCache";
import { currentHubEpoch, invoke, isHubEpoch, updateHubNetwork } from "./rpc";
import { captureSessionListToken } from "./sessionIndex";
import { DEFAULT_CLAUDE_CACHE_TTL, restoreSessionList, useMesh } from "./store";
import { captureHydrationGen, isHydrationCurrent } from "./timelineCache";

let syncSeq = 0;
const appliedSync = {
  settings: 0,
  modelPrefs: 0,
  sessions: 0,
  providers: 0,
  links: 0,
  mcps: 0,
};
const appliedReadSync = {
  settings: 0,
  modelPrefs: 0,
  sessions: 0,
  providers: 0,
  links: 0,
  mcps: 0,
};

type SyncScope = keyof typeof appliedSync;
export const nextSyncSeq = () => (syncSeq += 1);

/** 写操作或失效屏障序号认领：仅受更高写入/屏障序号限制，避免并发旧读先返回丢弃已提交写回包（详见 tests/bridgeAndRestStateFixes.test.ts BUG-562/984）。 */
export function claimSyncSeq(scope: SyncScope, seq: number): boolean {
  if (seq < appliedSync[scope]) return false;
  appliedSync[scope] = seq;
  return true;
}

/** 读操作序号认领：受最新已应用读/写序号双重限制，且不抬高写操作屏障。 */
export function claimReadSyncSeq(scope: SyncScope, seq: number): boolean {
  if (seq < appliedReadSync[scope] || seq < appliedSync[scope]) return false;
  appliedReadSync[scope] = seq;
  return true;
}

/** 同步当前 Hub 名称到标题与已保存 Hub 列表，无变化时返回原引用避免多余重渲染。 */
export function applyHubName(hubId: string | null, name: string) {
  const clean = name.trim();
  if (!clean) return;
  useMesh.setState((s) => {
    const nextHubName = s.hubId === hubId ? clean : s.hubName;
    const hubsChanged =
      Boolean(hubId) && s.hubs.some((item) => item.hubId === hubId && item.name !== clean);
    if (nextHubName === s.hubName && !hubsChanged) return s;
    return {
      hubName: nextHubName,
      hubs: hubsChanged
        ? s.hubs.map((item) => (item.hubId === hubId ? { ...item, name: clean } : item))
        : s.hubs,
    };
  });
}

let hubNetworkSeq = 0;
export const currentHubNetworkSeq = () => hubNetworkSeq;
export const bumpHubNetworkSeq = () => (hubNetworkSeq += 1);

/** 按 ASCII 空白判定远端 relay_url 是否非空（防止纯 `\uFEFF` 等不可见字符被 JS `.trim()` 误判为空）。 */
export function hasNonEmptyRawRelay(raw: string | null | undefined): boolean {
  if (typeof raw !== "string") return false;
  return raw.replace(/^[ \t\r\n\f]+|[ \t\r\n\f]+$/g, "").length > 0;
}

/** 将 Hub 下发的脱敏中继地址同步到本 Link 列表，确保手机离开局域网后可直接走中继。 */
function syncHubRelay(hubId: string | null, rawRelay: string | null) {
  if (!hubId) return;
  const nonEmpty = hasNonEmptyRawRelay(rawRelay);
  const clean = nonEmpty ? normalizeRelayUrl(rawRelay) : "";
  // 远端地址非空（含纯 \uFEFF / 畸形串）但前端归一化为空时，绝不盲目传 "" 清空本机已保存的中继地址。
  if (nonEmpty && !clean) return;
  const saved = useMesh.getState().hubs.find((h) => h.hubId === hubId)?.relayUrl ?? "";
  if (clean === saved) return;
  void updateHubNetwork(hubId, { relayUrl: clean }).catch(() => undefined);
}

/** 将 `hub_settings` 回包统一写入状态并按单调序号与 Hub 归属防乱序/跨 Hub 串写；返回是否实际采纳。 */
export function applyHubSettingsReply(
  hubId: string | null,
  reply: Extract<Reply, { type: "hub_settings" }>,
  syncRelay = false,
  reqSeq?: number,
  isRead = syncRelay,
  netSeq?: number,
): boolean {
  if (!hubId || useMesh.getState().hubId !== hubId) return false;
  const claim = isRead ? claimReadSyncSeq : claimSyncSeq;
  if (reqSeq !== undefined && !claim("settings", reqSeq)) return false;
  applyHubName(hubId, reply.name);
  if (syncRelay && (netSeq === undefined || netSeq === hubNetworkSeq)) {
    syncHubRelay(hubId, reply.relay_url ?? null);
  }
  const applyPrefs = reqSeq === undefined || claim("modelPrefs", reqSeq);
  useMesh.setState((s) => {
    if (s.hubId !== hubId) return s;
    return {
      idleMinutes: reply.idle_minutes,
      delegatedModels: reply.delegated_models ?? {},
      maxRunningChildren: reply.max_running_children ?? 32,
      autoCompact: reply.auto_compact ?? {},
      claudeCacheTtl: reply.claude_cache_ttl ?? DEFAULT_CLAUDE_CACHE_TTL,
      browserMcpEnabled: reply.browser_mcp_enabled ?? true,
      modelPrefs: applyPrefs ? normalizeModelPrefs(reply.model_prefs) : s.modelPrefs,
      relayUrl: reply.relay_url ?? null,
    };
  });
  return true;
}

function mergeQuotas(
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
  const prev = lastQuotaProbe.get(key);
  if (prev !== undefined && now - prev < QUOTA_THROTTLE_MS) return;
  lastQuotaProbe.set(key, now);
  try {
    await probeQuotas(epoch, provider);
  } catch {
    // 失败时回滚本次节流时间戳，避免瞬时网络抖动压制后续 120s 重试。
    if (lastQuotaProbe.get(key) === now) {
      if (prev === undefined) lastQuotaProbe.delete(key);
      else lastQuotaProbe.set(key, prev);
    }
  }
}

/** 仅作废链接与 MCP 的同步标记与序号（静默闪断宽限期内保留界面身份展示，重连后仍强制重新校验）。 */
export function invalidateLinkScopes(seq = nextSyncSeq()): boolean {
  if (!claimSyncSeq("links", seq)) return false;
  claimSyncSeq("mcps", seq);
  syncedScopes.delete("links");
  syncedScopes.delete("mcps");
  return true;
}

/** 断线后先让旧连接上尚未返回的身份和列表请求失效。 */
export function clearLinkIdentity(seq = nextSyncSeq()) {
  if (!invalidateLinkScopes(seq)) return;
  useMesh.setState({ currentLink: null, links: [], externalMcps: [] });
}

type ReadScope = HubScope | "sessions";
interface Flight {
  dirty: boolean;
  recovery: boolean;
  task: Promise<void>;
}
const flights = new Map<string, Flight>();
let syncedEpoch = -1;
const syncedScopes = new Set<ReadScope>();

function markScopeSynced(scope: ReadScope, epoch: number) {
  if (!isHubEpoch(epoch)) return;
  if (syncedEpoch !== epoch) {
    syncedEpoch = epoch;
    syncedScopes.clear();
  }
  syncedScopes.add(scope);
}

/** 判断指定代际下是否已完成至少一次线上会话列表同步（用于防止旧离线缓存覆写线上真源）。 */
export function isSessionsScopeSynced(epoch: number): boolean {
  return syncedEpoch === epoch && syncedScopes.has("sessions");
}

/** 标记指定代际已完成外部 MCP 清单同步。 */
export function markMcpsScopeSynced(epoch: number) {
  markScopeSynced("mcps", epoch);
}

function applyPendingNotificationIfReady(epoch: number) {
  const opened = notifyNav.applyNotificationOnSessionsReady(
    useMesh.getState().hubId,
    epoch,
    isHubEpoch,
  );
  const activeId = opened ?? useMesh.getState().activeId;
  if (activeId && useMesh.getState().collabDirty[activeId]) {
    void refreshCollabIfDirty(activeId, epoch);
  }
}

/** 异步水合本地离线缓存（会话列表壳 + 最近活跃对话快照），绝不用旧缓存覆盖已到达的线上真源。 */
export async function hydrateHubOffline(hubId: string, epoch: number) {
  const shellHydrationToken = captureHydrationGen(hubId, "__shell__");
  let shell: Awaited<ReturnType<typeof readShellCache>>;
  try {
    shell = await readShellCache(hubId);
  } catch {
    return;
  }
  if (
    !shell ||
    !Array.isArray(shell.sessions) ||
    !isHubEpoch(epoch) ||
    !isHydrationCurrent(hubId, "__shell__", shellHydrationToken) ||
    useMesh.getState().hubId !== hubId
  ) {
    return;
  }
  const validSessions = shell.sessions.filter(
    (item) => Boolean(item) && typeof item === "object" && typeof item.id === "string" && item.id,
  );
  if (validSessions.length === 0) return;
  let pickedActiveId: string | null = null;
  const validShellLast =
    shell.lastActiveId &&
    validSessions.some((item) => item.id === shell.lastActiveId && !item.archived)
      ? shell.lastActiveId
      : null;
  useMesh.setState((s) => {
    if (s.hubId !== hubId || isSessionsScopeSynced(epoch) || s.sessions.length > 0) {
      return s;
    }
    const skipAutoActive =
      Boolean(s.newChat) ||
      Boolean(s.notificationTarget) ||
      notifyNav.hasPendingNotification(hubId);
    const activeId = s.activeId ?? (skipAutoActive ? null : validShellLast);
    pickedActiveId = activeId;
    return { sessions: validSessions, ...(activeId ? { activeId } : {}) };
  });
  const targetSid = pickedActiveId ?? validShellLast;
  if (!targetSid || isSessionsScopeSynced(epoch)) return;
  const hydrationToken = captureHydrationGen(hubId, targetSid);
  let tlSnap: Awaited<ReturnType<typeof readTimelineCache>>;
  try {
    tlSnap = await readTimelineCache(hubId, targetSid);
  } catch {
    return;
  }
  if (
    !tlSnap ||
    !tlSnap.timeline ||
    !Array.isArray(tlSnap.timeline.entries) ||
    !isHubEpoch(epoch) ||
    !isHydrationCurrent(hubId, "__shell__", shellHydrationToken) ||
    !isHydrationCurrent(hubId, targetSid, hydrationToken) ||
    useMesh.getState().hubId !== hubId
  ) {
    return;
  }
  useMesh.setState((s) => {
    if (s.hubId !== hubId || isSessionsScopeSynced(epoch) || s.timelines[targetSid]) return s;
    const liveSess = s.sessions.find((item) => item.id === targetSid);
    // 会话列表已存在但目标会话缺失（已被删除）时禁止回填孤儿时间线。
    if (s.sessions.length > 0 && !liveSess) return s;
    if (liveSess && (liveSess.archived || liveSess.status === "waiting_approval")) return s;
    return { timelines: { ...s.timelines, [targetSid]: tlSnap.timeline } };
  });
}

/** 真正断线、漏帧、切 Hub 是读取屏障。`resetSynced=false` 仅用于同 Hub 闪断重连，保留已由 `since_seq` 续传覆盖的基线标记。 */
export function clearHubFlights(resetSynced = true) {
  flights.clear();
  if (resetSynced) {
    syncedEpoch = -1;
    syncedScopes.clear();
  }
}

async function readScope(scope: ReadScope, epoch: number, current: () => boolean) {
  const seq = nextSyncSeq();
  if (scope === "sessions") {
    const listToken = captureSessionListToken();
    notifyNav.markSessionsLoading(epoch);
    try {
      const reply = await invoke({ type: "list_sessions", include_archived: true, query: null });
      if (!current() || !claimReadSyncSeq("sessions", seq)) return;
      if (reply.type !== "sessions") return;
      restoreSessionList(reply.sessions, listToken);
      markScopeSynced("sessions", epoch);
      const st = useMesh.getState();
      scheduleShellCacheWrite(st.hubId, st.sessions, st.activeId);
      applyPendingNotificationIfReady(epoch);
    } finally {
      if (current()) notifyNav.finishSessionsLoading(epoch);
    }
    return;
  }
  if (scope === "settings") {
    const netSeq = currentHubNetworkSeq();
    const reply = await invoke({ type: "get_hub_settings" });
    if (
      current() &&
      reply.type === "hub_settings" &&
      applyHubSettingsReply(useMesh.getState().hubId, reply, true, seq, true, netSeq)
    ) {
      markScopeSynced("settings", epoch);
    }
    return;
  }
  if (scope === "providers") {
    const reply = await invoke({ type: "list_providers", force_refresh: false });
    if (current() && reply.type === "providers" && claimReadSyncSeq(scope, seq)) {
      useMesh.setState({ providers: reply.providers });
      markScopeSynced("providers", epoch);
    }
    return;
  }
  try {
    const reply = await invoke(
      scope === "links" ? { type: "list_links" } : { type: "list_external_mcps" },
    );
    if (!current() || !claimReadSyncSeq(scope, seq)) return;
    if (reply.type === "links") {
      const cur = useMesh.getState().currentLink;
      useMesh.setState({
        links: reply.links,
        currentLink: cur ? (reply.links.find((item) => item.id === cur.id) ?? cur) : cur,
      });
      markScopeSynced("links", epoch);
    } else if (reply.type === "external_mcps") {
      useMesh.setState((s) => ({
        externalMcps: reply.servers,
        mcpsSyncedRev: s.mcpsSyncedRev + 1,
      }));
      markScopeSynced("mcps", epoch);
    }
  } catch (err) {
    if (
      current() &&
      seq >= Math.max(appliedSync[scope], appliedReadSync[scope]) &&
      toError(err).code === "unauthorized"
    )
      clearLinkIdentity();
    throw err;
  }
}

function requestScope(
  scope: ReadScope,
  epoch: number,
  trigger: "initial" | "recovery" | "invalidate",
): Promise<void> {
  if (!isHubEpoch(epoch)) return Promise.resolve();
  const key = `${epoch}:${scope}`;
  const existing = flights.get(key);
  // 首次漏帧使先前的读取失效；同一轮恢复期间再漏帧只标脏，不能反复并发拉全量快照。
  if (existing && (trigger !== "recovery" || existing.recovery)) {
    if (trigger !== "initial") existing.dirty = true;
    return existing.task;
  }
  const slot: Flight = { dirty: false, recovery: trigger === "recovery", task: Promise.resolve() };
  flights.set(key, slot);
  const current = () => isHubEpoch(epoch) && flights.get(key) === slot;
  slot.task = (async () => {
    try {
      // 每次请求在途期间的任意多次失效只产生一个尾刷；尾刷期间再有新变更也不会丢失。
      do {
        slot.dirty = false;
        try {
          await readScope(scope, epoch, () => current() && !slot.dirty);
        } catch (err) {
          if (current() && !slot.dirty) throw err;
        }
      } while (current() && slot.dirty);
    } finally {
      if (flights.get(key) === slot) flights.delete(key);
    }
  })();
  return slot.task;
}

/** links 失效也刷新 MCP，使用同一 scope 集合消除同批双发。 */
export async function syncHubScopes(scopes: Set<HubScope>, epoch: number) {
  const needed = new Set(scopes);
  if (scopes.has("links")) needed.add("mcps");
  await Promise.allSettled([...needed].map((scope) => requestScope(scope, epoch, "invalidate")));
}

export async function refreshHub(recovery = false, options?: { skipSynced?: boolean }) {
  const epoch = currentHubEpoch();
  if (recovery) {
    syncedEpoch = -1;
    syncedScopes.clear();
  }
  const allScopes: ReadScope[] = ["sessions", "providers", "settings", "links", "mcps"];
  const scopes =
    !recovery && options?.skipSynced && syncedEpoch === epoch
      ? allScopes.filter((scope) => !syncedScopes.has(scope))
      : allScopes;
  // 重连跳过已同步的 sessions 拉取时，仍需立刻消费重连期间暂存的系统通知定位目标。
  if (
    !scopes.includes("sessions") &&
    isSessionsScopeSynced(epoch) &&
    useMesh.getState().connection.state === "connected"
  ) {
    applyPendingNotificationIfReady(epoch);
  }
  if (scopes.length === 0) return;
  const results = await Promise.allSettled(
    scopes.map((scope) => requestScope(scope, epoch, recovery ? "recovery" : "initial")),
  );
  if (!isHubEpoch(epoch) || useMesh.getState().connection.state !== "connected") return;
  let unauthorizedErr: unknown = null;
  const reportedCodes = new Set<string>();
  for (const r of results) {
    if (r.status !== "rejected") continue;
    const err = toError(r.reason);
    if (err.code === "unauthorized") {
      unauthorizedErr = r.reason;
      continue;
    }
    if (!reportedCodes.has(err.code)) {
      reportedCodes.add(err.code);
      reportError(r.reason);
    }
  }
  if (unauthorizedErr !== null) alertError(unauthorizedErr);
  void probeQuotasSilent(epoch);
}
