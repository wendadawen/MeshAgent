// Hub 级操作：Hub 启停、添加与移除 Hub、Hub 设置、Link 配对、改名与授权、目录浏览、汇总待处理。

import { create } from "zustand";
import type { HubNetworkPatch } from "../bridge/interface";
import type { ExternalMcpServer, LinkLevel, ProviderKind, Reply } from "../protocol";
import {
  applyHubSettingsReply,
  connectHub,
  currentHubEpoch,
  invoke,
  isHubEpoch,
  pairHub,
  removeHub,
  restartLocalHub,
  startLocalHub,
  updateHubNetwork,
} from "./connection";
import { alertError, errorLine, reportError, unexpected } from "./errors";
import { useMesh } from "./store";
import type { PendingItem } from "./types";

/** 启动同机 Hub（只有 Hub 所在机器能启动）。 */
export async function startHub() {
  try {
    await startLocalHub();
  } catch (err) {
    reportError(err);
  }
}

/** 停止当前 Hub（任何管理员 Link 都可以）。 */
export async function stopHub() {
  try {
    await invoke({ type: "stop_hub" });
  } catch (err) {
    reportError(err);
  }
}

/** 重启同机 Hub 以切换到最新内嵌版本。 */
export async function upgradeLocalHub() {
  try {
    await restartLocalHub();
  } catch (err) {
    reportError(err);
  }
}

/** 用配对码添加 Hub，成功返回 true。连不上新 Hub 时横幅不会体现，所以连接类错误也要提示。 */
export async function addHub(code: string): Promise<boolean> {
  try {
    await pairHub(code.trim());
    return true;
  } catch (err) {
    alertError(err);
    return false;
  }
}

export async function forgetHub(hubId: string) {
  try {
    await removeHub(hubId);
  } catch (err) {
    reportError(err);
  }
}

/** 切换到已保存的另一台 Hub。 */
export async function switchHub(hubId: string) {
  try {
    await connectHub(hubId);
  } catch (err) {
    reportError(err);
  }
}

/** 更新当前 Hub 在本 Link 保存的网络偏好并立即按新策略重连。 */
export async function setHubNetwork(patch: HubNetworkPatch) {
  const epoch = currentHubEpoch();
  const hubId = useMesh.getState().hubId;
  if (!hubId) return;
  try {
    await updateHubNetwork(hubId, patch);
    if (!isHubEpoch(epoch)) return;
    if (patch.networkMode !== undefined) {
      await connectHub(hubId);
    }
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

/** 修改本 Link 在当前 Hub 上显示的名称。 */
export async function renameCurrentLink(name: string) {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "rename_current_link", name });
    if (isHubEpoch(epoch) && reply.type === "link") {
      const { type: _, ...currentLink } = reply;
      useMesh.setState({ currentLink });
    }
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

export type DelegatedModelsMap = Partial<Record<ProviderKind, string[]>>;

const EMPTY_DELEGATED: DelegatedModelsMap = {};
const INIT_DELEGATION = {
  hubId: null as string | null,
  epoch: -1,
  delegatedModels: EMPTY_DELEGATED,
  loaded: false,
  loading: false,
  saving: false,
  refreshing: false,
  loadError: null as string | null,
  saveError: null as string | null,
};
export type DelegationState = typeof INIT_DELEGATION;
let delegationSeq = 0;

/** 当前 Hub 的全局派工授权状态（按 hubId 与 hubEpoch 隔离，切 Hub 自动作废旧回包）。 */
export const useDelegation = create<DelegationState>()(() => INIT_DELEGATION);

/** 规范化全局派工授权表：去首尾空白、去重并移除空数组键（空对象表示全部拒绝）。 */
export function normalizeDelegatedModels(
  raw: DelegatedModelsMap | null | undefined,
): DelegatedModelsMap {
  const out: DelegatedModelsMap = {};
  if (!raw) return out;
  for (const key of Object.keys(raw) as ProviderKind[]) {
    const ids = raw[key];
    if (!Array.isArray(ids)) continue;
    const deduped = [...new Set(ids.map((id) => id.trim()).filter(Boolean))];
    if (deduped.length > 0) out[key] = deduped;
  }
  return out;
}

const isCurrentTarget = (hubId: string, epoch: number, seq: number) =>
  seq === delegationSeq && isHubEpoch(epoch) && useMesh.getState().hubId === hubId;

/** 修改 Hub 名称、空闲休眠时长、自定义启用模型、全局派工授权、自动压缩策略或 WSS 中继地址（只传要改的字段）。 */
export async function updateHubSettings(patch: {
  name?: string;
  idleMinutes?: number;
  enabledModels?: Partial<Record<ProviderKind, string[]>>;
  delegatedModels?: DelegatedModelsMap;
  autoCompact?: Partial<Record<ProviderKind, string>>;
  relayUrl?: string;
}): Promise<boolean> {
  const epoch = currentHubEpoch();
  const targetHubId = useMesh.getState().hubId;
  try {
    const reply = await invoke({
      type: "update_hub_settings",
      name: patch.name ?? null,
      idle_minutes: patch.idleMinutes ?? null,
      enabled_models: patch.enabledModels ?? null,
      ...(patch.delegatedModels !== undefined
        ? { delegated_models: normalizeDelegatedModels(patch.delegatedModels) }
        : {}),
      relay_url: patch.relayUrl ?? null,
      auto_compact: patch.autoCompact,
    });
    if (reply.type === "hub_settings") {
      if (patch.relayUrl !== undefined && targetHubId) {
        // 同步剥离查询口令后的中继地址到请求发起时锁定的目标 Hub，防止切 Hub 后串写到另一台机器。
        const clean = (reply.relay_url ?? "").split("?")[0]?.replace(/\/+$/, "") ?? "";
        await updateHubNetwork(targetHubId, { relayUrl: clean });
      }
      if (!isHubEpoch(epoch) || useMesh.getState().hubId !== targetHubId) return true;
      applyHubSettingsReply(targetHubId, reply, false);
      if (targetHubId && useDelegation.getState().hubId === targetHubId) {
        const delegatedModels = normalizeDelegatedModels(reply.delegated_models);
        useDelegation.setState({ epoch, delegatedModels, loaded: true });
      }
      return true;
    }
    return false;
  } catch (err) {
    if (isHubEpoch(epoch) && useMesh.getState().hubId === targetHubId) reportError(err);
    return false;
  }
}

async function runDelegationRpc(
  mode: "load" | "save",
  targetHubId: string,
  epoch: number,
  nextMap?: DelegatedModelsMap,
): Promise<boolean> {
  const seq = (delegationSeq += 1);
  useDelegation.setState(
    mode === "load"
      ? { hubId: targetHubId, epoch, loading: true, loadError: null }
      : { saving: true, saveError: null },
  );
  try {
    const reply = await invoke(
      mode === "load"
        ? { type: "get_hub_settings" }
        : {
            type: "update_hub_settings",
            name: null,
            idle_minutes: null,
            enabled_models: null,
            delegated_models: normalizeDelegatedModels(nextMap),
            relay_url: null,
          },
    );
    if (!isCurrentTarget(targetHubId, epoch, seq)) return false;
    if (reply.type !== "hub_settings") throw unexpected(reply);
    applyHubSettingsReply(targetHubId, reply, false);
    useDelegation.setState((s) => ({
      ...INIT_DELEGATION,
      hubId: targetHubId,
      epoch,
      delegatedModels: normalizeDelegatedModels(reply.delegated_models),
      loaded: true,
      refreshing: s.refreshing,
    }));
    return true;
  } catch (err) {
    if (!isCurrentTarget(targetHubId, epoch, seq)) return false;
    const msg = errorLine(err);
    if (mode === "save") {
      reportError(err);
      useDelegation.setState({ saving: false, saveError: msg });
    } else {
      const loaded =
        useDelegation.getState().loaded && useDelegation.getState().hubId === targetHubId;
      useDelegation.setState({
        loading: false,
        loadError: loaded ? null : msg,
        saveError: loaded ? msg : null,
      });
    }
    return false;
  }
}

/** 随当前 Hub 与连接态同步全局派工授权；切 Hub 时立即清空旧主机视图并作废在途请求。 */
export async function syncDelegation(hubId: string | null, online: boolean): Promise<boolean> {
  const epoch = currentHubEpoch();
  delegationSeq += 1;
  const prev = useDelegation.getState();
  const same = hubId !== null && prev.hubId === hubId && prev.epoch === epoch;
  useDelegation.setState({
    ...INIT_DELEGATION,
    hubId,
    epoch,
    delegatedModels: same ? prev.delegatedModels : EMPTY_DELEGATED,
    loaded: same && prev.loaded,
  });
  return hubId && online ? runDelegationRpc("load", hubId, epoch) : false;
}

/** 写入当前 Hub 全局派工授权（仅传 delegated_models，保留其他设置；仅以 Hub 确认回包更新）。 */
export function saveDelegatedModels(delegatedModels: DelegatedModelsMap): Promise<boolean> {
  const epoch = currentHubEpoch();
  const hubId = useMesh.getState().hubId;
  const c = useDelegation.getState();
  if (!hubId || !c.loaded || c.hubId !== hubId || c.epoch !== epoch || c.loading || c.saving) {
    return Promise.resolve(false);
  }
  return runDelegationRpc("save", hubId, epoch, delegatedModels);
}

/** 切换单个模型的全局派工授权，保留其余厂商及失效/未探测项，绝不回落 enabledModels。 */
export function toggleDelegatedModel(provider: ProviderKind, modelId: string): Promise<boolean> {
  const id = modelId.trim();
  if (!id) return Promise.resolve(false);
  const next = normalizeDelegatedModels(useDelegation.getState().delegatedModels);
  const list = next[provider] ?? [];
  const rest = list.includes(id) ? list.filter((item) => item !== id) : [...list, id];
  if (rest.length > 0) next[provider] = rest;
  else delete next[provider];
  return saveDelegatedModels(next);
}

/** 清空当前 Hub 的全部派工授权（显式提交空对象，绝不扩大权限）。 */
export const clearDelegatedModels = (): Promise<boolean> => saveDelegatedModels(EMPTY_DELEGATED);

/** 刷新厂商探测与全局派工授权；探测失败不会清除已有授权。 */
export async function refreshDelegation(): Promise<void> {
  const epoch = currentHubEpoch();
  const hubId = useMesh.getState().hubId;
  const cur = useDelegation.getState();
  if (!hubId || cur.refreshing || cur.saving) return;
  useDelegation.setState({ refreshing: true });
  try {
    await Promise.all([refreshProviders(), runDelegationRpc("load", hubId, epoch)]);
  } finally {
    if (isHubEpoch(epoch) && useMesh.getState().hubId === hubId) {
      useDelegation.setState({ refreshing: false });
    }
  }
}

export async function refreshQuotas(provider?: ProviderKind, silent = false) {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({
      type: "probe_provider_quotas",
      provider: provider ?? null,
    });
    if (isHubEpoch(epoch) && reply.type === "quotas") {
      if (provider) {
        useMesh.setState((s) => {
          const next = new Map(reply.quotas.map((q) => [q.provider, q]));
          const merged = s.quotas.map((q) => next.get(q.provider) ?? q);
          for (const q of reply.quotas) {
            if (!merged.some((x) => x.provider === q.provider)) merged.push(q);
          }
          return { quotas: merged };
        });
      } else {
        useMesh.setState({ quotas: reply.quotas });
      }
    }
  } catch (err) {
    if (!silent && isHubEpoch(epoch)) reportError(err);
  }
}

/** 切换单个厂商下某个模型在 Hub 上是否对外显示。 */
export async function toggleProviderModel(
  provider: ProviderKind,
  modelId: string,
  allIds: string[],
) {
  const curMap = useMesh.getState().enabledModels;
  const current = curMap[provider] ?? allIds;
  const nextList = current.includes(modelId)
    ? current.filter((id) => id !== modelId)
    : [...current, modelId];
  const nextMap: Partial<Record<ProviderKind, string[]>> = { ...curMap };
  if (allIds.every((id) => nextList.includes(id))) {
    delete nextMap[provider];
  } else {
    nextMap[provider] = nextList;
  }
  await updateHubSettings({ enabledModels: nextMap });
}

/** 批量设置单个厂商在 Hub 上启用的模型（传 null 表示恢复全部启用）。 */
export async function setProviderEnabledModels(provider: ProviderKind, ids: string[] | null) {
  const nextMap: Partial<Record<ProviderKind, string[]>> = {
    ...useMesh.getState().enabledModels,
  };
  if (ids === null) {
    delete nextMap[provider];
  } else {
    nextMap[provider] = ids;
  }
  await updateHubSettings({ enabledModels: nextMap });
}

/** 设置单个厂商在 Hub 上的自动压缩策略（空字符串表示恢复 CLI 默认行为）。 */
export async function setProviderAutoCompact(
  provider: ProviderKind,
  value: string,
): Promise<boolean> {
  const nextMap: Partial<Record<ProviderKind, string>> = {
    ...useMesh.getState().autoCompact,
  };
  const trimmed = value.trim();
  if (!trimmed) {
    delete nextMap[provider];
  } else {
    nextMap[provider] = trimmed;
  }
  return updateHubSettings({ autoCompact: nextMap });
}

export async function refreshProviders() {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "list_providers", force_refresh: true });
    if (isHubEpoch(epoch) && reply.type === "providers") {
      useMesh.setState({ providers: reply.providers });
    }
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

export async function refreshLinks() {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "list_links" });
    if (isHubEpoch(epoch) && reply.type === "links") {
      useMesh.setState({ links: reply.links });
    }
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

export async function refreshProcesses() {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "list_processes" });
    if (isHubEpoch(epoch) && reply.type === "processes") {
      useMesh.setState({ processes: reply.processes });
    }
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

/** 手动启动单个会话的后台 CLI 常驻进程。 */
export async function wakeSession(sessionId: string) {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "wake_session", session_id: sessionId });
    if (reply.type !== "session") throw unexpected(reply);
    if (!isHubEpoch(epoch)) return;
    await refreshProcesses();
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

/** 手动休眠单个会话的空闲后台 CLI 常驻进程。 */
export async function sleepSession(sessionId: string) {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "sleep_session", session_id: sessionId });
    if (reply.type !== "session") throw unexpected(reply);
    if (!isHubEpoch(epoch)) return;
    await refreshProcesses();
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

export async function createPairingCode(
  level: LinkLevel,
): Promise<{ code: string; expiresAt: number } | null> {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "create_pairing_code", level });
    if (reply.type !== "pairing_code") throw unexpected(reply);
    if (!isHubEpoch(epoch)) return null;
    return { code: reply.code, expiresAt: reply.expires_at * 1000 };
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return null;
  }
}

export async function revokeLink(linkId: string) {
  const epoch = currentHubEpoch();
  try {
    await invoke({ type: "revoke_link", link_id: linkId });
    if (!isHubEpoch(epoch)) return;
    await refreshLinks();
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

/** 调整指定 Link 的权限级别（管理 / 读写）；若将自身降级为读写则清空管理列表避免触发 Forbidden。 */
export async function updateLinkLevel(linkId: string, level: LinkLevel) {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "update_link_level", link_id: linkId, level });
    if (!isHubEpoch(epoch)) return;
    let stillAdmin = useMesh.getState().currentLink?.level === "admin";
    if (reply.type === "link") {
      const { type: _, ...updated } = reply;
      if (useMesh.getState().currentLink?.id === updated.id) {
        stillAdmin = updated.level === "admin";
        useMesh.setState({
          currentLink: updated,
          links: stillAdmin ? useMesh.getState().links : [],
          externalMcps: stillAdmin ? useMesh.getState().externalMcps : [],
        });
      }
    }
    if (stillAdmin) await refreshLinks();
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

export type DirListing = Extract<Reply, { type: "dirs" }>;

export async function listDirs(path: string | null): Promise<DirListing> {
  const reply = await invoke({ type: "list_dirs", path });
  if (reply.type !== "dirs") throw unexpected(reply);
  return reply;
}

/** 汇总当前 Hub 所有等待处理的审批与提问（最新的在前，单个会话失败不影响其余汇总）。 */
export async function loadPending(): Promise<PendingItem[]> {
  const epoch = currentHubEpoch();
  const waiting = useMesh
    .getState()
    .sessions.filter((s) => s.status === "waiting_approval" && !s.archived);
  const results = await Promise.allSettled(
    waiting.map(async (session) => {
      const reply = await invoke({
        type: "get_session",
        session_id: session.id,
        before_seq: null,
        limit: 1,
      });
      if (!isHubEpoch(epoch) || reply.type !== "session_detail") return [] as PendingItem[];
      const items: PendingItem[] = [];
      for (const a of reply.pending_approvals) {
        if (a.history === true) {
          items.push({ kind: "history", sessionId: session.id, ts: a.created_at, id: a.id });
          continue;
        }
        if (a.awaiting_parent) continue;
        items.push({
          kind: "approval",
          sessionId: session.id,
          ts: a.created_at,
          id: a.id,
          command: a.summary,
          reason: a.detail,
        });
      }
      for (const q of reply.pending_questions) {
        if (q.awaiting_parent) continue;
        items.push({
          kind: "question",
          sessionId: session.id,
          ts: q.created_at,
          id: q.id,
          prompt: q.prompt,
          options: q.options,
        });
      }
      return items;
    }),
  );
  if (!isHubEpoch(epoch)) return [];
  const out: PendingItem[] = [];
  for (const res of results) {
    if (res.status === "fulfilled") out.push(...res.value);
  }
  return out.sort((a, b) => b.ts - a.ts);
}

/** 刷新 Hub 通用外部 MCP 清单（仅管理级 Link）。 */
export async function loadExternalMcps() {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "list_external_mcps" });
    if (isHubEpoch(epoch) && reply.type === "external_mcps") {
      useMesh.setState({ externalMcps: reply.servers });
    }
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

/** 新增或更新一条 Hub 通用外部 MCP 配置。 */
export async function saveExternalMcp(server: ExternalMcpServer): Promise<boolean> {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "save_external_mcp", server });
    if (reply.type !== "external_mcps") throw unexpected(reply);
    if (!isHubEpoch(epoch)) return false;
    useMesh.setState({ externalMcps: reply.servers });
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}

/** 删除一条 Hub 通用外部 MCP 配置。 */
export async function deleteExternalMcp(name: string): Promise<boolean> {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "delete_external_mcp", name });
    if (reply.type !== "external_mcps") throw unexpected(reply);
    if (!isHubEpoch(epoch)) return false;
    useMesh.setState({ externalMcps: reply.servers });
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}
