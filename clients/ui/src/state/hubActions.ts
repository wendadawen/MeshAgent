// Hub 级操作：Hub 启停、添加与移除 Hub、Hub 设置、Link 配对、改名与授权、目录浏览、汇总待处理。

import type { HubNetworkPatch } from "../bridge/interface";
import type { ExternalMcpServer, ProviderKind, Reply } from "../protocol";
import {
  canSetLocalHubAutoStart,
  connectHub,
  currentHubEpoch,
  invoke,
  isHubEpoch,
  isOnThisMachine,
  pairHub,
  removeHub,
  restartLocalHub,
  setLocalHubAutoStart,
  startLocalHub,
  updateHubNetwork,
} from "./connection";
import { applyHubSettingsReply, claimSyncSeq, mergeQuotas, nextSyncSeq } from "./hubSync";
import { alertError, fail, reportError, unexpected } from "./errors";
import { toast, useMesh } from "./store";
import type { PendingItem } from "./types";

let autoStartInFlight = false;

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
  const epoch = currentHubEpoch();
  try {
    await invoke({ type: "stop_hub" });
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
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

/** 显式开启或关闭同机 Hub 登录自启（仅在当前查看本机 Hub 且宿主明确支持时生效，绝不启停服务）。 */
export async function setHubAutoStart(enabled: boolean): Promise<boolean> {
  const { hubs, hubId, localHub } = useMesh.getState();
  const current = hubs.find((item) => item.hubId === hubId);
  if (
    autoStartInFlight ||
    !isOnThisMachine(current) ||
    !canSetLocalHubAutoStart() ||
    !localHub.supported ||
    localHub.autoStartSupported !== true
  ) {
    return false;
  }
  const epoch = currentHubEpoch();
  autoStartInFlight = true;
  try {
    const next = await setLocalHubAutoStart(enabled);
    if (!next || !isHubEpoch(epoch)) return false;
    if (next.autoStartSupported === true && next.autoStartEnabled === enabled) {
      toast(enabled ? "已开启登录时启动 Hub" : "已关闭登录时启动 Hub", "check");
      return true;
    }
    alertError(fail("unknown", "登录启动状态未生效"));
    return false;
  } catch (err) {
    if (isHubEpoch(epoch)) alertError(err);
    return false;
  } finally {
    autoStartInFlight = false;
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

/** 规范化全局派工授权表：去首尾空白、去重并移除空数组键（空对象表示全部拒绝）。 */
function normalizeDelegatedModels(
  raw: Partial<Record<ProviderKind, string[]>>,
): Partial<Record<ProviderKind, string[]>> {
  const out: Partial<Record<ProviderKind, string[]>> = {};
  for (const key of Object.keys(raw) as ProviderKind[]) {
    const ids = raw[key];
    if (!Array.isArray(ids)) continue;
    const deduped = [...new Set(ids.map((id) => id.trim()).filter(Boolean))];
    if (deduped.length > 0) out[key] = deduped;
  }
  return out;
}

/** 修改 Hub 名称、空闲休眠时长、自定义启用模型、全局派工授权、自动压缩策略或 WSS 中继地址（只传要改的字段）。 */
export async function updateHubSettings(patch: {
  name?: string;
  idleMinutes?: number;
  enabledModels?: Partial<Record<ProviderKind, string[]>>;
  delegatedModels?: Partial<Record<ProviderKind, string[]>>;
  autoCompact?: Partial<Record<ProviderKind, string>>;
  relayUrl?: string;
}): Promise<boolean> {
  const epoch = currentHubEpoch();
  const targetHubId = useMesh.getState().hubId;
  const reqSeq = nextSyncSeq();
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
      ...(patch.autoCompact !== undefined ? { auto_compact: patch.autoCompact } : {}),
    });
    if (reply.type === "hub_settings") {
      if (patch.relayUrl !== undefined && targetHubId) {
        // 同步剥离查询口令后的中继地址到请求发起时锁定的目标 Hub，防止切 Hub 后串写到另一台机器。
        const clean = (reply.relay_url ?? "").split("?")[0]?.replace(/\/+$/, "") ?? "";
        await updateHubNetwork(targetHubId, { relayUrl: clean });
      }
      if (!isHubEpoch(epoch) || useMesh.getState().hubId !== targetHubId) return true;
      applyHubSettingsReply(targetHubId, reply, undefined, reqSeq);
      return true;
    }
    return false;
  } catch (err) {
    if (isHubEpoch(epoch) && useMesh.getState().hubId === targetHubId) reportError(err);
    return false;
  }
}

/** 切换单个模型的全局派工授权（保留其余厂商及失效/未探测项；设置未拉取前禁止盲写）。 */
export async function toggleDelegatedModel(
  provider: ProviderKind,
  modelId: string,
): Promise<boolean> {
  const id = modelId.trim();
  const { idleMinutes, delegatedModels } = useMesh.getState();
  if (!id || idleMinutes === null) return false;
  const next = normalizeDelegatedModels(delegatedModels);
  const list = next[provider] ?? [];
  const rest = list.includes(id) ? list.filter((item) => item !== id) : [...list, id];
  if (rest.length > 0) next[provider] = rest;
  else delete next[provider];
  return updateHubSettings({ delegatedModels: next });
}

/** 清空当前 Hub 的全部派工授权（显式提交 {}，绝不扩大权限）。 */
export async function clearDelegatedModels(): Promise<boolean> {
  if (useMesh.getState().idleMinutes === null) return false;
  return updateHubSettings({ delegatedModels: {} });
}

export async function refreshQuotas(provider?: ProviderKind, silent = false) {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({
      type: "probe_provider_quotas",
      provider: provider ?? null,
    });
    if (isHubEpoch(epoch) && reply.type === "quotas") {
      useMesh.setState((s) => ({ quotas: mergeQuotas(s.quotas, reply.quotas, provider) }));
    }
  } catch (err) {
    if (!silent && isHubEpoch(epoch)) reportError(err);
  }
}

/** 切换单个厂商下某个模型在 Hub 上是否对外显示（设置未拉取前禁止盲写）。 */
export async function toggleProviderModel(
  provider: ProviderKind,
  modelId: string,
  allIds: string[],
) {
  const { idleMinutes, enabledModels: curMap } = useMesh.getState();
  if (idleMinutes === null) return;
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

/** 批量设置单个厂商在 Hub 上启用的模型（传 null 表示恢复全部启用；设置未拉取前禁止盲写）。 */
export async function setProviderEnabledModels(provider: ProviderKind, ids: string[] | null) {
  const { idleMinutes, enabledModels } = useMesh.getState();
  if (idleMinutes === null) return;
  const nextMap: Partial<Record<ProviderKind, string[]>> = { ...enabledModels };
  if (ids === null) {
    delete nextMap[provider];
  } else {
    nextMap[provider] = ids;
  }
  await updateHubSettings({ enabledModels: nextMap });
}

/** 设置单个厂商在 Hub 上的自动压缩策略（空字符串表示恢复 CLI 默认；设置未拉取前禁止盲写）。 */
export async function setProviderAutoCompact(
  provider: ProviderKind,
  value: string,
): Promise<boolean> {
  const { idleMinutes, autoCompact } = useMesh.getState();
  if (idleMinutes === null) return false;
  const nextMap: Partial<Record<ProviderKind, string>> = { ...autoCompact };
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
  const seq = nextSyncSeq();
  try {
    const reply = await invoke({ type: "list_providers", force_refresh: true });
    if (isHubEpoch(epoch) && reply.type === "providers" && claimSyncSeq("providers", seq)) {
      useMesh.setState({ providers: reply.providers });
    }
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

export async function refreshLinks() {
  const epoch = currentHubEpoch();
  const seq = nextSyncSeq();
  try {
    const reply = await invoke({ type: "list_links" });
    if (isHubEpoch(epoch) && reply.type === "links" && claimSyncSeq("links", seq)) {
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

/** 生成新的一次性配对码（统一签发平等的管理员权限，不再提供读写/管理分级）。 */
export async function createPairingCode(): Promise<{ code: string; expiresAt: number } | null> {
  if (useMesh.getState().currentLink?.level !== "admin") return null;
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "create_pairing_code", level: "admin" });
    if (reply.type !== "pairing_code") throw unexpected(reply);
    if (!isHubEpoch(epoch)) return null;
    return { code: reply.code, expiresAt: reply.expires_at * 1000 };
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return null;
  }
}

export async function revokeLink(linkId: string): Promise<boolean> {
  const current = useMesh.getState().currentLink;
  if (current?.level !== "admin" || current.id === linkId) return false;
  const epoch = currentHubEpoch();
  try {
    await invoke({ type: "revoke_link", link_id: linkId });
    if (!isHubEpoch(epoch)) return false;
    await refreshLinks();
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}

/** 由已授权管理员明确批准旧版读写 Link 升级为平等 Link（单向升级，不支持降级）。 */
export async function approveLinkUpgrade(linkId: string): Promise<boolean> {
  const { currentLink, links } = useMesh.getState();
  if (currentLink?.level !== "admin" || currentLink.id === linkId) return false;
  const target = links.find((item) => item.id === linkId);
  if (target && target.level === "admin") return false;
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "update_link_level", link_id: linkId, level: "admin" });
    if (!isHubEpoch(epoch)) return false;
    if (reply.type !== "link") throw unexpected(reply);
    const { type: _, ...updated } = reply;
    useMesh.setState((s) => ({
      links: s.links.map((item) => (item.id === updated.id ? updated : item)),
    }));
    await refreshLinks();
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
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
  const seq = nextSyncSeq();
  try {
    const reply = await invoke({ type: "list_external_mcps" });
    if (isHubEpoch(epoch) && reply.type === "external_mcps" && claimSyncSeq("mcps", seq)) {
      useMesh.setState({ externalMcps: reply.servers });
    }
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

/** 新增或更新一条 Hub 通用外部 MCP 配置。 */
export async function saveExternalMcp(server: ExternalMcpServer): Promise<boolean> {
  const epoch = currentHubEpoch();
  const seq = nextSyncSeq();
  try {
    const reply = await invoke({ type: "save_external_mcp", server });
    if (reply.type !== "external_mcps") throw unexpected(reply);
    if (!isHubEpoch(epoch)) return false;
    if (claimSyncSeq("mcps", seq)) useMesh.setState({ externalMcps: reply.servers });
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}

/** 删除一条 Hub 通用外部 MCP 配置。 */
export async function deleteExternalMcp(name: string): Promise<boolean> {
  const epoch = currentHubEpoch();
  const seq = nextSyncSeq();
  try {
    const reply = await invoke({ type: "delete_external_mcp", name });
    if (reply.type !== "external_mcps") throw unexpected(reply);
    if (!isHubEpoch(epoch)) return false;
    if (claimSyncSeq("mcps", seq)) useMesh.setState({ externalMcps: reply.servers });
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}
