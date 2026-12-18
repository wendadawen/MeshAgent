// Hub 级操作：Hub 启停、添加与移除 Hub、Hub 设置、Link 配对、改名与授权、目录浏览、汇总待处理。

import type { HubNetworkPatch } from "../bridge/interface";
import type { ExternalMcpServer, ProviderKind, Reply } from "../protocol";
import {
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
import { alertError, fail, reportError } from "./errors";
import { normalizeRelayUrl } from "./format";
import { applyHubSettingsReply, claimSyncSeq, probeQuotas, nextSyncSeq } from "./hubSync";
import { expectReply, runEpoch } from "./rpc";
import { useMesh } from "./store";
import type { PendingItem } from "./types";

const isConnected = () => useMesh.getState().connection.state === "connected";

async function runSafe(task: () => Promise<unknown>) {
  try {
    await task();
  } catch (err) {
    reportError(err);
  }
}

/** 启动同机 Hub（只有 Hub 所在机器能启动）。 */
export const startHub = () => runSafe(startLocalHub);

/** 停止当前 Hub（所有已配对 Link 完全平等，在线即可操作，服务端校验兜底）。 */
export const stopHub = () =>
  isConnected() ? runEpoch(() => invoke({ type: "stop_hub" }), undefined) : Promise.resolve();

/** 重启同机 Hub 以切换到最新内嵌版本。 */
export const upgradeLocalHub = () => runSafe(restartLocalHub);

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

export const forgetHub = (hubId: string) => runSafe(() => removeHub(hubId));
export const switchHub = (hubId: string) => runSafe(() => connectHub(hubId));

/** 更新当前 Hub 在本 Link 保存的网络偏好并立即按新策略重连。 */
export async function setHubNetwork(patch: HubNetworkPatch): Promise<boolean> {
  const hubId = useMesh.getState().hubId;
  if (!hubId) {
    alertError(fail("disconnected"));
    return false;
  }
  let epoch = currentHubEpoch();
  try {
    await updateHubNetwork(hubId, patch);
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) return false;
    if (patch.networkMode !== undefined || patch.relayUrl !== undefined) {
      const connecting = connectHub(hubId);
      // 同 Hub 主动重连会同步推进代际，错误也应归属新一代。
      epoch = currentHubEpoch();
      await connecting;
      const state = useMesh.getState();
      if (!isHubEpoch(epoch) || state.hubId !== hubId) return false;
      if (state.connection.state === "disconnected")
        throw state.connection.reason ?? fail("disconnected");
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
  await runEpoch(async (epoch) => {
    const reply = await invoke({ type: "rename_current_link", name });
    if (isHubEpoch(epoch) && reply.type === "link" && claimSyncSeq("links", seq)) {
      const { type: _, ...currentLink } = reply;
      useMesh.setState({ currentLink });
    }
  }, undefined);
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

interface HubSettingsPatch {
  name?: string;
  idleMinutes?: number;
  enabledModels?: Partial<Record<ProviderKind, string[]>>;
  delegatedModels?: Partial<Record<ProviderKind, string[]>>;
  hiddenModels?: Partial<Record<ProviderKind, string[]>>;
  pinnedModels?: Partial<Record<ProviderKind, string[]>>;
  autoCompact?: Partial<Record<ProviderKind, string>>;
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
  const targetHubId = useMesh.getState().hubId;
  const reqSeq = nextSyncSeq();
  return runEpoch(
    async (epoch) => {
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
        ...(patch.browserMcpEnabled !== undefined
          ? { browser_mcp_enabled: patch.browserMcpEnabled }
          : {}),
        ...(patch.hiddenModels !== undefined
          ? { hidden_models: normalizeDelegatedModels(patch.hiddenModels) }
          : {}),
        ...(patch.pinnedModels !== undefined
          ? { pinned_models: normalizeDelegatedModels(patch.pinnedModels) }
          : {}),
      });
      if (reply.type !== "hub_settings") return false;
      if (patch.relayUrl !== undefined && targetHubId) {
        // 同步剥离查询口令后的中继地址到请求发起时锁定的目标 Hub，防止切 Hub 后串写到另一台机器。
        const clean = normalizeRelayUrl(reply.relay_url);
        await updateHubNetwork(targetHubId, { relayUrl: clean });
      }
      if (!isHubEpoch(epoch) || useMesh.getState().hubId !== targetHubId) return true;
      applyHubSettingsReply(targetHubId, reply, false, reqSeq);
      return true;
    },
    false,
    (err, epoch) => {
      if (isHubEpoch(epoch) && useMesh.getState().hubId === targetHubId) reportError(err);
    },
  );
}

/** 修改 Hub 名称、空闲休眠时长、自定义启用模型、全局派工授权、自动压缩策略、内置浏览器开关或 WSS 中继地址（只传要改的字段）。 */
export function updateHubSettings(patch: HubSettingsPatch): Promise<boolean> {
  return enqueueSettingsWrite(() => submitHubSettings(patch), false);
}

/** 整表字段在出队后重读已提交快照，不能用入队前的旧表恢复其他 Link 刚撤销的授权。 */
function editSettings(
  build: (state: ReturnType<typeof useMesh.getState>) => HubSettingsPatch,
): Promise<boolean> {
  return enqueueSettingsWrite(
    () =>
      runEpoch(async (epoch) => {
        const { hubId, idleMinutes } = useMesh.getState();
        if (!hubId || idleMinutes === null || !isConnected()) return false;
        const seq = nextSyncSeq();
        const reply = expectReply(await invoke({ type: "get_hub_settings" }), "hub_settings");
        if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) return false;
        applyHubSettingsReply(hubId, reply, false, seq);
        if (!isHubEpoch(epoch)) return false;
        return submitHubSettings(build(useMesh.getState()));
      }, false),
    false,
  );
}

/** 切换单个模型的全局派工授权（保留其余厂商及失效/未探测项；设置未拉取前禁止盲写）。 */
export function toggleDelegatedModel(provider: ProviderKind, modelId: string): Promise<boolean> {
  const id = modelId.trim();
  if (!id) return Promise.resolve(false);
  return editSettings(({ delegatedModels }) => {
    const next = normalizeDelegatedModels(delegatedModels);
    const list = next[provider] ?? [];
    const rest = list.includes(id) ? list.filter((item) => item !== id) : [...list, id];
    if (rest.length > 0) next[provider] = rest;
    else delete next[provider];
    return { delegatedModels: next };
  });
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
      if (!silent && isHubEpoch(epoch)) reportError(err);
    },
  );
}

/** 切换单个厂商下某个模型是否可见（写入 `hidden_models` 黑名单并平滑迁移旧白名单，新发旗舰默认可见）。 */
export async function toggleProviderModel(
  provider: ProviderKind,
  modelId: string,
  allIds: string[],
): Promise<void> {
  await editSettings(({ enabledModels: curEnabled, modelPrefs }) => {
    const curHidden = modelPrefs.hidden_models?.[provider];
    const baseHidden =
      curHidden !== undefined
        ? curHidden
        : curEnabled[provider] !== undefined
          ? allIds.filter((id) => !curEnabled[provider]?.includes(id))
          : [];
    const hiding = !baseHidden.includes(modelId);
    const nextList = hiding ? [...baseHidden, modelId] : baseHidden.filter((id) => id !== modelId);
    const nextHidden: Partial<Record<ProviderKind, string[]>> = {
      ...(modelPrefs.hidden_models ?? {}),
    };
    if (nextList.length > 0) nextHidden[provider] = nextList;
    else delete nextHidden[provider];

    const nextEnabled: Partial<Record<ProviderKind, string[]>> = { ...curEnabled };
    delete nextEnabled[provider];

    const nextPinned: Partial<Record<ProviderKind, string[]>> = {
      ...(modelPrefs.pinned_models ?? {}),
    };
    if (hiding && nextPinned[provider]?.includes(modelId)) {
      const rest = nextPinned[provider]!.filter((id) => id !== modelId);
      if (rest.length > 0) nextPinned[provider] = rest;
      else delete nextPinned[provider];
    }
    return { enabledModels: nextEnabled, hiddenModels: nextHidden, pinnedModels: nextPinned };
  });
}

/** 批量设置单个厂商模型可见性（传 `null` 恢复全部显示；传 `[]` 将当前已知模型加入黑名单，未来新旗舰仍默认可见）。 */
export async function setProviderEnabledModels(
  provider: ProviderKind,
  ids: string[] | null,
  allIds?: string[],
): Promise<void> {
  await editSettings(({ enabledModels, modelPrefs }) => {
    const nextEnabled: Partial<Record<ProviderKind, string[]>> = { ...enabledModels };
    delete nextEnabled[provider];
    const nextHidden: Partial<Record<ProviderKind, string[]>> = {
      ...(modelPrefs.hidden_models ?? {}),
    };
    if (ids === null) {
      delete nextHidden[provider];
    } else if (ids.length === 0 && allIds && allIds.length > 0) {
      nextHidden[provider] = [...new Set(allIds)];
    } else if (allIds && allIds.length > 0) {
      const hidden = allIds.filter((id) => !ids.includes(id));
      if (hidden.length > 0) nextHidden[provider] = hidden;
      else delete nextHidden[provider];
    } else {
      nextEnabled[provider] = ids;
    }
    return { enabledModels: nextEnabled, hiddenModels: nextHidden };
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
  await runEpoch(async (epoch) => {
    const reply = await invoke({ type: "list_providers", force_refresh: true });
    if (isHubEpoch(epoch) && reply.type === "providers" && claimSyncSeq("providers", seq)) {
      useMesh.setState({ providers: reply.providers });
    }
  }, undefined);
}

export async function refreshLinks() {
  if (!isConnected()) return;
  const seq = nextSyncSeq();
  await runEpoch(async (epoch) => {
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
  await runEpoch(async (epoch) => {
    const reply = await invoke({ type: "list_processes" });
    if (isHubEpoch(epoch) && reply.type === "processes" && seq === processListSeq) {
      useMesh.setState({ processes: reply.processes });
    }
  }, undefined);
}

async function toggleSessionProcess(type: "wake_session" | "sleep_session", sessionId: string) {
  await runEpoch(async (epoch) => {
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
  return runEpoch(async (epoch) => {
    const reply = expectReply(await invoke({ type: "create_pairing_code" }), "pairing_code");
    return isHubEpoch(epoch) ? { code: reply.code, expiresAt: reply.expires_at * 1000 } : null;
  }, null);
}

export async function revokeLink(linkId: string): Promise<boolean> {
  const current = useMesh.getState().currentLink;
  if (!isConnected() || !current || current.id === linkId) return false;
  return runEpoch(async (epoch) => {
    await invoke({ type: "revoke_link", link_id: linkId });
    if (!isHubEpoch(epoch)) return false;
    await refreshLinks();
    return true;
  }, false);
}

export type DirListing = Extract<Reply, { type: "dirs" }>;

export async function listDirs(path: string | null): Promise<DirListing> {
  return expectReply(await invoke({ type: "list_dirs", path }), "dirs");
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
    command: a.summary,
    reason: a.detail,
  }));
  for (const q of reply.questions) {
    if (q.awaiting_parent) continue;
    const first = q.items[0];
    const single = q.items.length <= 1;
    items.push({
      kind: "question",
      sessionId: q.session_id,
      ts: q.created_at,
      id: q.id,
      prompt: single
        ? (first?.prompt ?? "")
        : q.items
            .map((item) => item.prompt.trim())
            .filter(Boolean)
            .join("\n"),
      options: single ? (first?.options ?? []) : [],
    });
  }
  return items.sort((a, b) => b.ts - a.ts);
}

/** 刷新 Hub 通用外部 MCP 清单。 */
export async function loadExternalMcps() {
  if (!isConnected()) return;
  const seq = nextSyncSeq();
  await runEpoch(async (epoch) => {
    const reply = await invoke({ type: "list_external_mcps" });
    if (isHubEpoch(epoch) && reply.type === "external_mcps" && claimSyncSeq("mcps", seq)) {
      useMesh.setState({ externalMcps: reply.servers });
    }
  }, undefined);
}

async function mutateExternalMcps(
  cmd:
    | { type: "save_external_mcp"; server: ExternalMcpServer }
    | { type: "delete_external_mcp"; name: string },
): Promise<boolean> {
  if (!isConnected()) return false;
  const seq = nextSyncSeq();
  return runEpoch(async (epoch) => {
    const reply = expectReply(await invoke(cmd), "external_mcps");
    if (!isHubEpoch(epoch)) return false;
    if (claimSyncSeq("mcps", seq)) useMesh.setState({ externalMcps: reply.servers });
    return true;
  }, false);
}

/** 新增或更新一条 Hub 通用外部 MCP 配置。 */
export const saveExternalMcp = (server: ExternalMcpServer) =>
  mutateExternalMcps({ type: "save_external_mcp", server });

/** 删除一条 Hub 通用外部 MCP 配置。 */
export const deleteExternalMcp = (name: string) =>
  mutateExternalMcps({ type: "delete_external_mcp", name });
