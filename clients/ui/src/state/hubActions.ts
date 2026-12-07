// Hub 级操作：Hub 启停、添加与移除 Hub、Hub 设置、Link 配对、改名与授权、目录浏览、汇总待处理。

import type { HubNetworkPatch } from "../bridge/interface";
import type {
  AccountProfile,
  DirEntryInfo,
  LinkLevel,
  ProviderKind,
  ProxyEntry,
} from "../protocol";
import {
  applyHubName,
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
import { alertError, reportError, unexpected } from "./errors";
import { toast, useMesh } from "./store";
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
    toast("本机 Hub 已重启换新", "check");
  } catch (err) {
    reportError(err);
  }
}

/** 用配对码添加 Hub，成功返回 true。连不上新 Hub 时横幅不会体现，所以连接类错误也要提示。 */
export async function addHub(code: string): Promise<boolean> {
  try {
    const hub = await pairHub(code.trim());
    toast(`已添加 ${hub.name}`, "check");
    return true;
  } catch (err) {
    alertError(err);
    return false;
  }
}

export async function forgetHub(hubId: string) {
  try {
    await removeHub(hubId);
    toast("已移除", "check");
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

/** 更新当前 Hub 在本 Link 保存的网络偏好（局域网优先 / 移动网络走中继）并立即按新策略重连。 */
export async function setHubNetwork(patch: HubNetworkPatch) {
  const epoch = currentHubEpoch();
  const hubId = useMesh.getState().hubId;
  if (!hubId) return;
  try {
    await updateHubNetwork(hubId, patch);
    if (!isHubEpoch(epoch)) return;
    if (patch.lanFirst !== undefined || patch.useRelay !== undefined) {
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

/** 修改 Hub 名称、空闲休眠时长、自定义启用模型、自动压缩策略、WSS 中继地址或代理池（只传要改的字段）。 */
export async function updateHubSettings(patch: {
  name?: string;
  idleMinutes?: number;
  enabledModels?: Partial<Record<ProviderKind, string[]>>;
  autoCompact?: Partial<Record<ProviderKind, string>>;
  relayUrl?: string;
  proxies?: ProxyEntry[];
}): Promise<boolean> {
  const epoch = currentHubEpoch();
  const targetHubId = useMesh.getState().hubId;
  try {
    const reply = await invoke({
      type: "update_hub_settings",
      name: patch.name ?? null,
      idle_minutes: patch.idleMinutes ?? null,
      enabled_models: patch.enabledModels ?? null,
      relay_url: patch.relayUrl ?? null,
      proxies: patch.proxies ?? null,
      auto_compact: patch.autoCompact,
    });
    if (reply.type === "hub_settings") {
      if (patch.relayUrl !== undefined && targetHubId) {
        // 同步剥离查询口令后的中继地址到请求发起时锁定的目标 Hub，防止切 Hub 后串写到另一台机器。
        const clean = (reply.relay_url ?? "").split("?")[0]?.replace(/\/+$/, "") ?? "";
        await updateHubNetwork(targetHubId, { relayUrl: clean });
      }
      if (!isHubEpoch(epoch)) return true;
      applyHubName(targetHubId, reply.name);
      useMesh.setState({
        idleMinutes: reply.idle_minutes,
        enabledModels: reply.enabled_models,
        autoCompact: reply.auto_compact ?? {},
        relayUrl: reply.relay_url ?? null,
        proxies: reply.proxies ?? [],
      });
      if (patch.relayUrl !== undefined) {
        toast(reply.relay_url ? "中继地址已保存" : "已关闭远程中继", "check");
      }
      if (patch.proxies !== undefined) {
        toast("代理列表已更新", "check");
      }
      if (patch.autoCompact !== undefined) {
        toast("自动压缩策略已保存，空闲会话自动生效", "check");
      }
      return true;
    }
    return false;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}

export async function refreshAccounts() {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "list_accounts" });
    if (isHubEpoch(epoch) && reply.type === "accounts") {
      useMesh.setState({ accounts: reply.accounts });
    }
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

/** 新增或更新厂商账号（含默认账号策略）；apiKey 仅写不回显。 */
export async function saveAccount(
  profile: AccountProfile,
  apiKey?: string | null,
): Promise<boolean> {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({
      type: "save_account",
      profile,
      api_key: apiKey ?? null,
    });
    if (reply.type !== "account") throw unexpected(reply);
    if (!isHubEpoch(epoch)) return false;
    await refreshAccounts();
    toast("账号设置已保存", "check");
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}

export async function deleteAccount(accountId: string) {
  const epoch = currentHubEpoch();
  try {
    await invoke({ type: "delete_account", account_id: accountId });
    if (!isHubEpoch(epoch)) return;
    await refreshAccounts();
    toast("账号已删除", "check");
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

export async function refreshQuotas(provider?: ProviderKind) {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({
      type: "probe_account_quotas",
      provider: provider ?? null,
    });
    if (isHubEpoch(epoch) && reply.type === "quotas") {
      useMesh.setState({ quotas: reply.quotas });
    }
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

export interface ProxyCheckResult {
  ok: boolean;
  exitCountry: string | null;
  latencyMs: number | null;
  detail: string;
}

/** 实测出口代理连通性、延迟与出口国家（可开启防国内直连校验）。 */
export async function testProxy(
  proxyUrl: string,
  blockCnDirect = false,
): Promise<ProxyCheckResult | null> {
  try {
    const reply = await invoke({
      type: "test_proxy",
      proxy_url: proxyUrl,
      block_cn_direct: blockCnDirect,
    });
    if (reply.type !== "proxy_check") throw unexpected(reply);
    return {
      ok: reply.ok,
      exitCountry: reply.exit_country,
      latencyMs: reply.latency_ms,
      detail: reply.detail,
    };
  } catch (err) {
    reportError(err);
    return null;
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
      toast("检测完成", "check");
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
  try {
    const reply = await invoke({ type: "wake_session", session_id: sessionId });
    if (reply.type !== "session") throw unexpected(reply);
    toast("后台进程已启动", "check");
    await refreshProcesses();
  } catch (err) {
    reportError(err);
  }
}

/** 手动休眠单个会话的空闲后台 CLI 常驻进程。 */
export async function sleepSession(sessionId: string) {
  try {
    const reply = await invoke({ type: "sleep_session", session_id: sessionId });
    if (reply.type !== "session") throw unexpected(reply);
    toast("后台进程已休眠", "check");
    await refreshProcesses();
  } catch (err) {
    reportError(err);
  }
}

/** 一键休眠当前 Hub 下全部空闲的常驻 CLI 子进程。 */
export async function sleepIdleSessions() {
  try {
    const reply = await invoke({ type: "sleep_idle_sessions" });
    if (reply.type !== "slept") throw unexpected(reply);
    toast(reply.count > 0 ? `已休眠 ${reply.count} 个空闲进程` : "没有可休眠的空闲进程", "check");
    await refreshProcesses();
  } catch (err) {
    reportError(err);
  }
}

export async function createPairingCode(
  level: LinkLevel,
): Promise<{ code: string; expiresAt: number } | null> {
  try {
    const reply = await invoke({ type: "create_pairing_code", level });
    if (reply.type !== "pairing_code") throw unexpected(reply);
    return { code: reply.code, expiresAt: reply.expires_at * 1000 };
  } catch (err) {
    reportError(err);
    return null;
  }
}

export async function revokeLink(linkId: string) {
  try {
    await invoke({ type: "revoke_link", link_id: linkId });
    toast("已踢下线", "check");
    await refreshLinks();
  } catch (err) {
    reportError(err);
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
        });
      }
    }
    toast("权限已更新", "check");
    if (stillAdmin) await refreshLinks();
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

export interface DirListing {
  current: string;
  parent: string | null;
  entries: DirEntryInfo[];
}

export async function listDirs(path: string | null): Promise<DirListing> {
  const reply = await invoke({ type: "list_dirs", path });
  if (reply.type !== "dirs") throw unexpected(reply);
  return {
    current: reply.current,
    parent: reply.parent,
    entries: reply.entries.filter((e) => e.is_dir),
  };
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
