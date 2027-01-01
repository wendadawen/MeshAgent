// Hub 级操作：Hub 启停、添加与移除 Hub、Hub 设置、Link 配对、改名与授权、目录浏览、汇总待处理。

import type { HubNetworkPatch } from "../bridge/interface";
import type {
  ClaudeCacheTtlConfig,
  ExternalMcpServer,
  ModelPrefs,
  ProviderKind,
  Reply,
} from "../protocol";
import {
  connectHub,
  currentHubEpoch,
  invoke,
  isHubEpoch,
  pairHub,
  pairLocalHub,
  removeHub,
  restartLocalHub,
  startLocalHub,
  updateHubNetwork,
} from "./connection";
import { alertError, fail, reportActionError } from "./errors";
import { normalizeRelayUrl } from "../lib/format";
import {
  applyHubSettingsReply,
  bumpHubNetworkSeq,
  claimReadSyncSeq,
  claimSyncSeq,
  currentHubNetworkSeq,
  hasNonEmptyRawRelay,
  markMcpsScopeSynced,
  nextSyncSeq,
  probeQuotas,
} from "./hubSync";
import { cleanIdMap, normalizeModelPrefs } from "./modelPrefs";
import { expectReply, runEpoch } from "./rpc";
import { DEFAULT_CLAUDE_CACHE_TTL, toast, useMesh } from "./store";
import type { PendingItem } from "./types";

const isConnected = () => useMesh.getState().connection.state === "connected";

const runAction = <T>(task: (epoch: number) => Promise<T>, fallback: T) =>
  runEpoch(task, fallback, (err, epoch) => {
    if (isHubEpoch(epoch)) reportActionError(err);
  });

async function runSafe(task: () => Promise<unknown>) {
  try {
    await task();
  } catch (err) {
    reportActionError(err);
  }
}

/** 启动同机 Hub（只有 Hub 所在机器能启动）。 */
export const startHub = () => runSafe(startLocalHub);

/** 停止当前 Hub（所有已配对 Link 完全平等，在线即可操作，服务端校验兜底）。 */
export const stopHub = () =>
  isConnected() ? runAction(() => invoke({ type: "stop_hub" }), undefined) : Promise.resolve();

/** 重启同机 Hub 以切换到最新内嵌版本（停服或重拉超时/异常一律显式告警，不被连接静默集吞掉）。 */
export async function upgradeLocalHub() {
  try {
    await restartLocalHub();
  } catch (err) {
    alertError(err);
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

/** 免配对码一键直连本机 Hub，成功返回 true。 */
export async function connectLocalHub(): Promise<boolean> {
  try {
    await pairLocalHub();
    return true;
  } catch (err) {
    alertError(err);
    return false;
  }
}

export const forgetHub = (hubId: string) => runSafe(() => removeHub(hubId));
export async function switchHub(hubId: string) {
  try {
    await connectHub(hubId);
  } catch (err) {
    alertError(err);
  }
}

/** 更新当前 Hub 在本 Link 保存的网络偏好（在线态由底层热重连；若处于普通离线态则顺带拉起连接）。 */
export async function setHubNetwork(patch: HubNetworkPatch): Promise<boolean> {
  const hubId = useMesh.getState().hubId;
  if (!hubId) {
    alertError(fail("disconnected"));
    return false;
  }
  const epoch = currentHubEpoch();
  bumpHubNetworkSeq();
  try {
    await updateHubNetwork(hubId, patch);
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) return false;
    const cur = useMesh.getState().connection;
    if (
      cur.state === "disconnected" &&
      (cur.reason === null ||
        (cur.reason.code !== "unauthorized" && cur.reason.code !== "protocol_mismatch"))
    ) {
      void connectHub(hubId).catch(() => undefined);
    }
    return true;
  } catch (err) {
    if (isHubEpoch(epoch) && useMesh.getState().hubId === hubId) alertError(err);
    return false;
  }
}

/** 修改本 Link 在当前 Hub 上显示的名称。 */
export async function renameCurrentLink(name: string) {
  if (!isConnected()) return;
  const seq = nextSyncSeq();
  await runAction(async (epoch) => {
    const reply = await invoke({ type: "rename_current_link", name });
    if (isHubEpoch(epoch) && reply.type === "link" && claimSyncSeq("links", seq)) {
      const { type: _, ...currentLink } = reply;
      useMesh.setState({ currentLink });
    }
  }, undefined);
}

interface HubSettingsPatch {
  name?: string;
  idleMinutes?: number;
  delegatedModels?: Partial<Record<ProviderKind, string[]>>;
  maxRunningChildren?: number;
  hiddenModels?: Partial<Record<ProviderKind, string[]>>;
  pinnedModels?: Partial<Record<ProviderKind, string[]>>;
  autoCompact?: Partial<Record<ProviderKind, string>>;
  claudeCacheTtl?: ClaudeCacheTtlConfig;
  browserMcpEnabled?: boolean;
  relayUrl?: string;
}

const settingsWriteQueues = new Map<number, Promise<void>>();

/** 按 Hub 代际号串行排队整表设置写操作，出队执行时再读取最新仓库状态，防并发覆盖丢更新。 */
function enqueueSettingsWrite<T>(task: () => Promise<T>, fallback: T): Promise<T> {
  const epoch = currentHubEpoch();
  const prev = settingsWriteQueues.get(epoch);
  const runTask = prev
    ? prev.then(() => (isHubEpoch(epoch) ? task() : fallback))
    : (async () => (isHubEpoch(epoch) ? await task() : fallback))();
  const tail = runTask.then(
    () => undefined,
    () => undefined,
  );
  settingsWriteQueues.set(epoch, tail);
  void tail.finally(() => {
    if (settingsWriteQueues.get(epoch) === tail) settingsWriteQueues.delete(epoch);
  });
  return runTask;
}

async function submitHubSettings(patch: HubSettingsPatch): Promise<boolean> {
  if (!isConnected()) return false;
  if (
    patch.idleMinutes !== undefined &&
    (!Number.isInteger(patch.idleMinutes) || patch.idleMinutes < 0)
  ) {
    alertError(fail("invalid_input", "休眠分钟数须为非负整数"));
    return false;
  }
  if (
    patch.maxRunningChildren !== undefined &&
    (!Number.isInteger(patch.maxRunningChildren) ||
      patch.maxRunningChildren < 1 ||
      patch.maxRunningChildren > 256)
  ) {
    alertError(fail("invalid_input", "同时运行子代理上限须为 1–256 的整数"));
    return false;
  }
  const targetHubId = useMesh.getState().hubId;
  const reqSeq = nextSyncSeq();
  return runEpoch(
    async (epoch) => {
      const reply = await invoke({
        type: "update_hub_settings",
        name: patch.name ?? null,
        idle_minutes: patch.idleMinutes ?? null,
        ...(patch.delegatedModels !== undefined
          ? { delegated_models: cleanIdMap(patch.delegatedModels) }
          : {}),
        ...(patch.maxRunningChildren !== undefined
          ? { max_running_children: patch.maxRunningChildren }
          : {}),
        relay_url: patch.relayUrl ?? null,
        ...(patch.autoCompact !== undefined ? { auto_compact: patch.autoCompact } : {}),
        ...(patch.claudeCacheTtl !== undefined ? { claude_cache_ttl: patch.claudeCacheTtl } : {}),
        ...(patch.browserMcpEnabled !== undefined
          ? { browser_mcp_enabled: patch.browserMcpEnabled }
          : {}),
        ...(patch.hiddenModels !== undefined
          ? { hidden_models: cleanIdMap(patch.hiddenModels) }
          : {}),
        ...(patch.pinnedModels !== undefined
          ? { pinned_models: cleanIdMap(patch.pinnedModels) }
          : {}),
      });
      if (reply.type !== "hub_settings") return false;
      if (!isHubEpoch(epoch) || useMesh.getState().hubId !== targetHubId) return false;
      applyHubSettingsReply(targetHubId, reply, false, reqSeq, false);
      if (patch.relayUrl !== undefined && targetHubId) {
        // 同步剥离查询口令后的中继地址到目标 Hub；远端非空（含纯 \uFEFF）但归一化为空时不盲目清空本机配置。
        const nonEmpty = hasNonEmptyRawRelay(reply.relay_url);
        const clean = nonEmpty ? normalizeRelayUrl(reply.relay_url) : "";
        if (!nonEmpty || clean) {
          bumpHubNetworkSeq();
          try {
            await updateHubNetwork(targetHubId, { relayUrl: clean });
          } catch (err) {
            if (isHubEpoch(epoch) && useMesh.getState().hubId === targetHubId) alertError(err);
            return false;
          }
        }
      }
      return true;
    },
    false,
    (err, epoch) => {
      if (isHubEpoch(epoch) && useMesh.getState().hubId === targetHubId) alertError(err);
    },
  );
}

/** 修改 Hub 名称、空闲休眠时长、自定义启用模型、全局派工授权、自动压缩策略、内置浏览器开关或 WSS 中继地址（只传要改的字段）。 */
export function updateHubSettings(patch: HubSettingsPatch): Promise<boolean> {
  return enqueueSettingsWrite(() => submitHubSettings(patch), false);
}

interface HubSettingsSnapshot {
  delegatedModels: Partial<Record<ProviderKind, string[]>>;
  autoCompact: Partial<Record<ProviderKind, string>>;
  claudeCacheTtl: ClaudeCacheTtlConfig;
  modelPrefs: ModelPrefs;
}

/** 整表字段直接基于本次 get_hub_settings 规范化后的最新回包构造补丁，杜绝并发 SyncScope 丢弃后覆写他端字段。 */
function editSettings(build: (latest: HubSettingsSnapshot) => HubSettingsPatch): Promise<boolean> {
  return enqueueSettingsWrite(() => {
    const targetHubId = useMesh.getState().hubId;
    return runEpoch(
      async (epoch) => {
        const { hubId, idleMinutes } = useMesh.getState();
        if (!hubId || idleMinutes === null || !isConnected()) return false;
        const seq = nextSyncSeq();
        const netSeq = currentHubNetworkSeq();
        const reply = expectReply(await invoke({ type: "get_hub_settings" }), "hub_settings");
        if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) return false;
        if (!applyHubSettingsReply(hubId, reply, true, seq, true, netSeq)) {
          toast("设置已被其他操作更新，请重试", "alert");
          return false;
        }
        if (!isHubEpoch(epoch)) return false;
        const latest: HubSettingsSnapshot = {
          delegatedModels: reply.delegated_models ?? {},
          autoCompact: reply.auto_compact ?? {},
          claudeCacheTtl: reply.claude_cache_ttl ?? DEFAULT_CLAUDE_CACHE_TTL,
          modelPrefs: normalizeModelPrefs(reply.model_prefs),
        };
        return submitHubSettings(build(latest));
      },
      false,
      (err, epoch) => {
        if (isHubEpoch(epoch) && useMesh.getState().hubId === targetHubId) alertError(err);
      },
    );
  }, false);
}

/** 切换单个模型的全局派工授权（保留其余厂商及失效/未探测项；设置未拉取前禁止盲写）。 */
export function toggleDelegatedModel(provider: ProviderKind, modelId: string): Promise<boolean> {
  const id = modelId.trim();
  if (!id) return Promise.resolve(false);
  return editSettings(({ delegatedModels }) => {
    const next = cleanIdMap(delegatedModels);
    const list = next[provider] ?? [];
    const rest = list.includes(id) ? list.filter((item) => item !== id) : [...list, id];
    if (rest.length > 0) next[provider] = rest;
    else delete next[provider];
    return { delegatedModels: next };
  });
}

/** 设置 Claude Code 主会话或子代理的 Prompt Cache TTL（仅增量覆盖改动项）。 */
export function setClaudeCacheTtl(patch: Partial<ClaudeCacheTtlConfig>): Promise<boolean> {
  return editSettings(({ claudeCacheTtl }) => ({
    claudeCacheTtl: { ...claudeCacheTtl, ...patch },
  }));
}

/** 清空当前 Hub 的全部派工授权（显式提交 {}，绝不扩大权限）。 */
export function clearDelegatedModels(): Promise<boolean> {
  return enqueueSettingsWrite(async () => {
    if (useMesh.getState().idleMinutes === null) return false;
    return submitHubSettings({ delegatedModels: {} });
  }, false);
}

export async function refreshQuotas(provider?: ProviderKind, silent = false) {
  await runEpoch(
    (epoch) => probeQuotas(epoch, provider),
    undefined,
    (err, epoch) => {
      if (!silent && isHubEpoch(epoch)) reportActionError(err);
    },
  );
}

/** 切换单个厂商下某个模型是否可见（统一写入 `hidden_models` 黑名单，厂商新发模型默认可见）。 */
export async function toggleProviderModel(provider: ProviderKind, modelId: string): Promise<void> {
  await editSettings(({ modelPrefs }) => {
    const baseHidden = modelPrefs.hidden_models?.[provider] ?? [];
    const hiding = !baseHidden.includes(modelId);
    const nextList = hiding ? [...baseHidden, modelId] : baseHidden.filter((id) => id !== modelId);
    const nextHidden: Partial<Record<ProviderKind, string[]>> = {
      ...(modelPrefs.hidden_models ?? {}),
    };
    if (nextList.length > 0) nextHidden[provider] = nextList;
    else delete nextHidden[provider];

    const nextPinned: Partial<Record<ProviderKind, string[]>> = {
      ...(modelPrefs.pinned_models ?? {}),
    };
    if (hiding && nextPinned[provider]?.includes(modelId)) {
      const rest = nextPinned[provider]!.filter((id) => id !== modelId);
      if (rest.length > 0) nextPinned[provider] = rest;
      else delete nextPinned[provider];
    }
    return { hiddenModels: nextHidden, pinnedModels: nextPinned };
  });
}

/** 批量设置单个厂商模型可见性（传 `null` 恢复全部显示；传 `[]` 将当前已知模型加入黑名单，未来新旗舰仍默认可见）。 */
export async function setProviderEnabledModels(
  provider: ProviderKind,
  ids: string[] | null,
  allIds: string[],
): Promise<void> {
  await editSettings(({ modelPrefs }) => {
    const nextHidden: Partial<Record<ProviderKind, string[]>> = {
      ...(modelPrefs.hidden_models ?? {}),
    };
    if (ids === null) {
      delete nextHidden[provider];
    } else if (ids.length === 0) {
      if (allIds.length > 0) nextHidden[provider] = [...new Set(allIds)];
      else delete nextHidden[provider];
    } else {
      const hidden = allIds.filter((id) => !ids.includes(id));
      if (hidden.length > 0) nextHidden[provider] = hidden;
      else delete nextHidden[provider];
    }
    const hiddenSet = new Set(nextHidden[provider] ?? []);
    const nextPinned: Partial<Record<ProviderKind, string[]>> = {
      ...(modelPrefs.pinned_models ?? {}),
    };
    const curPinned = nextPinned[provider];
    if (curPinned && hiddenSet.size > 0) {
      const rest = curPinned.filter((id) => !hiddenSet.has(id));
      if (rest.length > 0) nextPinned[provider] = rest;
      else delete nextPinned[provider];
    }
    return { hiddenModels: nextHidden, pinnedModels: nextPinned };
  });
}

/** 切换单个常用模型的置顶状态（按置顶顺序排在最前）。 */
export function togglePinnedModel(provider: ProviderKind, modelId: string): Promise<boolean> {
  const id = modelId.trim();
  if (!id) return Promise.resolve(false);
  return editSettings(({ modelPrefs }) => {
    const nextPinned: Partial<Record<ProviderKind, string[]>> = {
      ...(modelPrefs.pinned_models ?? {}),
    };
    const list = nextPinned[provider] ?? [];
    const rest = list.includes(id) ? list.filter((item) => item !== id) : [...list, id];
    if (rest.length > 0) nextPinned[provider] = rest;
    else delete nextPinned[provider];
    return { pinnedModels: nextPinned };
  });
}

/** 设置单个厂商在 Hub 上的自动压缩策略（空字符串表示恢复 CLI 默认；设置未拉取前禁止盲写）。 */
export function setProviderAutoCompact(provider: ProviderKind, value: string): Promise<boolean> {
  return editSettings(({ autoCompact }) => {
    const nextMap: Partial<Record<ProviderKind, string>> = { ...autoCompact };
    const trimmed = value.trim();
    if (!trimmed) delete nextMap[provider];
    else nextMap[provider] = trimmed;
    return { autoCompact: nextMap };
  });
}

export async function refreshProviders() {
  const seq = nextSyncSeq();
  await runAction(async (epoch) => {
    const reply = await invoke({ type: "list_providers", force_refresh: true });
    if (isHubEpoch(epoch) && reply.type === "providers" && claimSyncSeq("providers", seq)) {
      useMesh.setState({ providers: reply.providers });
    }
  }, undefined);
}

export async function refreshLinks() {
  if (!isConnected()) return;
  const seq = nextSyncSeq();
  await runAction(async (epoch) => {
    const reply = await invoke({ type: "list_links" });
    if (isHubEpoch(epoch) && reply.type === "links" && claimSyncSeq("links", seq)) {
      useMesh.setState({ links: reply.links });
    }
  }, undefined);
}

let processListSeq = 0;

/** 拉取后台进程列表。只采纳最后一次发出的回包，慢响应不能覆盖更新的快照。 */
export async function refreshProcesses() {
  const seq = (processListSeq += 1);
  await runAction(async (epoch) => {
    const reply = await invoke({ type: "list_processes" });
    if (isHubEpoch(epoch) && reply.type === "processes" && seq === processListSeq) {
      useMesh.setState({ processes: reply.processes });
    }
  }, undefined);
}

async function toggleSessionProcess(type: "wake_session" | "sleep_session", sessionId: string) {
  await runAction(async (epoch) => {
    expectReply(await invoke({ type, session_id: sessionId }), "session");
    if (isHubEpoch(epoch)) await refreshProcesses();
  }, undefined);
}

/** 手动启动单个会话的后台 CLI 常驻进程。 */
export const wakeSession = (sessionId: string) => toggleSessionProcess("wake_session", sessionId);

/** 手动休眠单个会话的空闲后台 CLI 常驻进程。 */
export const sleepSession = (sessionId: string) => toggleSessionProcess("sleep_session", sessionId);

/** 生成新的一次性配对码（所有配对端完全平等，不区分设备等级）。 */
export async function createPairingCode(): Promise<{ code: string; expiresAt: number } | null> {
  if (!isConnected()) return null;
  return runAction(async (epoch) => {
    const reply = expectReply(await invoke({ type: "create_pairing_code" }), "pairing_code");
    return isHubEpoch(epoch) ? { code: reply.code, expiresAt: reply.expires_at * 1000 } : null;
  }, null);
}

export async function revokeLink(linkId: string): Promise<boolean> {
  const current = useMesh.getState().currentLink;
  if (!isConnected() || !current || current.id === linkId) return false;
  return runAction(async (epoch) => {
    await invoke({ type: "revoke_link", link_id: linkId });
    if (!isHubEpoch(epoch)) return false;
    await refreshLinks();
    return true;
  }, false);
}

export type DirListing = Extract<Reply, { type: "dirs" }>;

export async function listDirs(path: string | null, after?: string): Promise<DirListing> {
  return expectReply(
    await invoke({ type: "list_dirs", path, ...(after ? { after } : {}) }),
    "dirs",
  );
}

/** 一次获取所有待决请求，包含不在本地缓存里的异步问题。 */
export async function loadPending(): Promise<PendingItem[]> {
  const epoch = currentHubEpoch();
  const reply = await invoke({ type: "list_pending" });
  if (!isHubEpoch(epoch) || reply.type !== "pending") return [];
  const items: PendingItem[] = reply.approvals.map((a) => ({
    kind: "approval",
    sessionId: a.session_id,
    ts: a.created_at,
    id: a.id,
    tool: a.tool_name,
    command: a.summary,
    reason: a.detail,
  }));
  for (const q of reply.questions) {
    if (q.awaiting_parent) continue;
    const first = q.items[0];
    const single = q.items.length <= 1;
    const quickChoice = q.items.length === 1 && !first?.multi_select;
    items.push({
      kind: "question",
      sessionId: q.session_id,
      ts: q.created_at,
      id: q.id,
      items: q.items,
      deferred: q.deferred,
      prompt: single
        ? (first?.prompt ?? "")
        : q.items
            .map((item) => item.prompt.trim())
            .filter(Boolean)
            .join("\n"),
      options: quickChoice ? (first?.options ?? []) : [],
    });
  }
  return items.sort((a, b) => b.ts - a.ts);
}

/** 刷新 Hub 通用外部 MCP 清单；仅在拿到最新 external_mcps 回包并通过序号守卫时返回 true，同步推进 mcpsSyncedRev。 */
export async function loadExternalMcps(): Promise<boolean> {
  if (!isConnected()) return false;
  const seq = nextSyncSeq();
  return runEpoch(async (epoch) => {
    const reply = await invoke({ type: "list_external_mcps" });
    if (!isHubEpoch(epoch) || reply.type !== "external_mcps") return false;
    if (claimReadSyncSeq("mcps", seq)) {
      useMesh.setState((s) => ({
        externalMcps: reply.servers,
        mcpsSyncedRev: s.mcpsSyncedRev + 1,
      }));
      markMcpsScopeSynced(epoch);
      return true;
    }
    return false;
  }, false);
}

async function mutateExternalMcps(
  cmd:
    | { type: "save_external_mcp"; server: ExternalMcpServer }
    | { type: "delete_external_mcp"; name: string },
): Promise<boolean> {
  if (!isConnected()) return false;
  const seq = nextSyncSeq();
  return runAction(async (epoch) => {
    const reply = expectReply(await invoke(cmd), "external_mcps");
    if (!isHubEpoch(epoch)) return false;
    if (claimSyncSeq("mcps", seq)) {
      useMesh.setState((s) => ({
        externalMcps: reply.servers,
        mcpsSyncedRev: s.mcpsSyncedRev + 1,
      }));
      markMcpsScopeSynced(epoch);
    }
    return true;
  }, false);
}

/** 新增或更新一条 Hub 通用外部 MCP 配置。 */
export const saveExternalMcp = (server: ExternalMcpServer) =>
  mutateExternalMcps({ type: "save_external_mcp", server });

/** 删除一条 Hub 通用外部 MCP 配置。 */
export const deleteExternalMcp = (name: string) =>
  mutateExternalMcps({ type: "delete_external_mcp", name });
