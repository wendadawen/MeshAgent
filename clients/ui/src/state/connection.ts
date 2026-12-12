// Hub 连接：连接本 Link 保存的 Hub（还没有 Hub 时用同机 Hub 的首次配对码自动配对）、
// 连上后拉取会话、厂商、Hub 设置与本 Link 身份，断线时复查同机 Hub 是否在运行。

import type {
  ClientBridge,
  HubConnectionState,
  HubEntry,
  HubNetworkPatch,
  LocalHubStatus,
  SaveFileInput,
  WorkspaceEditor,
} from "../bridge/interface";
import type { Command, EventEnvelope, HubScope, ProviderKind, Reply } from "../protocol";
import { dispatchBack } from "./back";
import { refreshCollabIfDirty } from "./collaboration";
import { dropHubDrafts, switchHubDrafts } from "./drafts";
import { fail, reportError } from "./errors";
import * as localHub from "./localHub";
import { EMPTY_MODEL_PREFS, normalizeModelPrefs } from "./modelPrefs";
import * as notifyNav from "./notificationTarget";
import * as notify from "./notify";
import { usePrefs } from "./prefs";
import { ingest, loadingBuffers, restoreSessionList, toast, useMesh } from "./store";
import { initUpdater, onUpdateEvent } from "./updater";

const BATCH_MS = 16;
let bridge: ClientBridge | null = null;
let generation = 0;
/** 单调递增的 Hub 切换代际号：切 Hub 或移除 Hub 时立即递增，系统性作废所有在途旧回包。 */
let hubEpoch = 0;
const hubGen = new Map<string, number>();
/** 切 Hub 时同步清空 16ms 事件批处理队列，杜绝旧定时器误丢新 Hub 事件。 */
let clearPendingBatch: () => void = () => undefined;

export const currentHubEpoch = () => hubEpoch;
export const isHubEpoch = (epoch: number) => epoch === hubEpoch;
export const currentHubGen = (hubId: string | null) => (hubId ? (hubGen.get(hubId) ?? 0) : 0);
export const isHubGen = (hubId: string | null, gen: number) => currentHubGen(hubId) === gen;
const advanceHubEpoch = () => {
  hubEpoch += 1;
  clearPendingBatch();
  return hubEpoch;
};

export function capabilities() {
  return (
    bridge?.capabilities ?? {
      platform: "web" as const,
      canStartLocalHub: false,
      canNativeNotify: false,
      nativeBackgroundNotify: false,
      canManageBatteryOptimization: false,
      canAutoUpdate: false,
      canScanQr: false,
      hasHardwareKeyboard: true,
    }
  );
}

export const isIgnoringBatteryOptimizations = () =>
  bridge ? bridge.isIgnoringBatteryOptimizations() : Promise.resolve(true);
export const requestIgnoreBatteryOptimizations = () =>
  bridge ? bridge.requestIgnoreBatteryOptimizations() : Promise.resolve();
export const subscribeHostResume = (handler: () => void) =>
  bridge ? bridge.onHostResume(handler) : () => undefined;
export const requestCamera = () => (bridge ? bridge.requestCamera() : Promise.resolve(true));
export const canOpenLocalPath = () => Boolean(bridge?.openLocalPath);
export const canOpenWorkspaceEditor = () => Boolean(bridge?.openWorkspaceEditor);
export const canSetLocalHubAutoStart = () =>
  Boolean(bridge?.capabilities.canStartLocalHub && bridge.setLocalHubAutoStart);
export const canAutoStartLocalHub = (status: LocalHubStatus) =>
  canSetLocalHubAutoStart() && status.supported && status.autoStartSupported === true;
export const saveNativeFile = (input: SaveFileInput): Promise<string | null> =>
  bridge?.saveFile ? bridge.saveFile(input) : Promise.resolve(null);
export const writeNativeClipboard = (text: string): Promise<boolean | null> =>
  bridge?.writeClipboard ? bridge.writeClipboard(text) : Promise.resolve(null);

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

/** 使用系统默认浏览器打开外部 HTTP(S) 链接（阻断控制字符、内嵌凭证与无效主机名）。 */
export function openExternalUrl(url: string) {
  const clean = url.trim();
  if (!clean || /[\u0000-\u001f\u007f]/.test(clean)) return;
  try {
    const u = new URL(clean);
    const bad = !/^https?:$/.test(u.protocol) || u.username || u.password;
    if (bad || !u.hostname.replace(/\.$/, "").trim()) return;
    if (!bridge) window.open(u.href, "_blank", "noopener,noreferrer");
    else void bridge.openExternal(u.href).catch(reportError);
  } catch {
    // 非法 URL 静默拒绝，避免交给宿主外部打开。
  }
}

/** 在系统文件管理器中打开同机 Hub 数据目录或选中其中文件。 */
export function openLocalPath(path: string) {
  const clean = path.trim();
  if (!clean || !bridge?.openLocalPath) return;
  void bridge.openLocalPath(clean).catch(reportError);
}

export function openWorkspaceEditor(
  sessionId: string,
  editor: WorkspaceEditor,
  relativePath?: string,
) {
  const hubId = useMesh.getState().hubId;
  if (hubId && bridge?.openWorkspaceEditor)
    void bridge.openWorkspaceEditor(hubId, sessionId, editor, relativePath).catch(reportError);
}

export const isOnThisMachine = localHub.isOnThisMachine;

function requireBridge(): ClientBridge {
  if (!bridge) throw new Error("通信桥未就绪");
  return bridge;
}

/** 发送指令到当前 Hub。 */
export async function invoke(command: Command): Promise<Reply> {
  const hubId = useMesh.getState().hubId;
  if (!hubId) throw fail("disconnected");
  return requireBridge().invoke(hubId, command);
}

const EMPTY_LIVE_STATE = {
  timelines: {},
  collabs: {},
  collabDirty: {},
  collabTurnEvents: {},
  queues: {},
  runStartedAt: {},
};

const connectFromNotification = (hubId: string) => connectHub(hubId, { fromNotification: true });

/** 启动连接，返回停止函数（重复启动时旧的一次自动作废）。 */
export function startConnection(b: ClientBridge): () => void {
  bridge = b;
  const gen = (generation += 1);
  advanceHubEpoch();
  hubGen.clear();
  notifyNav.resetNotificationTarget();
  notify.resetAlertState();
  const pending: EventEnvelope[] = [];
  let timer = 0;
  clearPendingBatch = () => {
    if (timer) window.clearTimeout(timer);
    timer = 0;
    pending.length = 0;
  };
  const off = b.subscribe((event) => {
    if (gen !== generation) return;
    if (event.kind === "update_changed") return onUpdateEvent(event.update);
    if (event.kind === "stream_lagged") return onStreamLagged();
    if (event.kind === "notification_clicked")
      return void notifyNav.receiveNotificationClick(
        event.target,
        connectFromNotification,
        currentHubEpoch,
      );
    if (event.hubId !== useMesh.getState().hubId) return;
    if (event.kind === "state_changed") return onConnection(event.connection);
    pending.push(event.envelope);
    if (!timer) {
      const epoch = hubEpoch;
      const batchHubId = event.hubId;
      timer = window.setTimeout(() => {
        timer = 0;
        const batch = pending.splice(0);
        if (!isHubEpoch(epoch)) return;
        const scopes = new Set<HubScope>();
        const finishedProviders = new Set<ProviderKind>();
        for (const env of batch) {
          if (env.event.type === "hub_invalidated") scopes.add(env.event.scope);
          if (env.event.type === "turn_finished" && env.event.ok && env.event.provider)
            finishedProviders.add(env.event.provider);
        }
        notify.announceBatch(bridge, batchHubId, batch, ingest(batch));
        const activeId = useMesh.getState().activeId;
        if (activeId && useMesh.getState().collabDirty[activeId])
          void refreshCollabIfDirty(activeId, epoch);
        if (scopes.size > 0) void syncHubScopes(scopes, epoch);
        for (const provider of finishedProviders) void probeQuotasSilent(epoch, provider);
      }, BATCH_MS);
    }
  });
  const offBack = b.onBackRequest(dispatchBack);
  const offResume = b.onHostResume(() => {
    if (gen !== generation) return;
    const { hubId, connection } = useMesh.getState();
    if (!hubId) return;
    const shouldWake =
      connection.state === "reconnecting" ||
      connection.state === "connected" ||
      (connection.state === "disconnected" && connection.reason === null);
    if (shouldWake) void b.connect(hubId).catch(() => undefined);
  });
  const pushNotifyPrefs = () => {
    const { done, failed, approval } = usePrefs.getState().notify;
    void b.syncNotifyPrefs({ done, failed, approval }).catch(() => undefined);
  };
  pushNotifyPrefs();
  const offPrefs = usePrefs.subscribe((state, prev) => {
    if (state.notify !== prev.notify) pushNotifyPrefs();
  });
  useMesh.setState({ localHub: localHub.EMPTY_LOCAL_HUB, hubDrafts: {} });
  void bootstrap(b, gen);
  void initUpdater(b);
  return () => {
    offPrefs();
    offBack();
    offResume();
    off();
    clearPendingBatch();
    clearPendingBatch = () => undefined;
    if (gen === generation) {
      generation += 1;
      advanceHubEpoch();
      notifyNav.resetNotificationTarget();
      notify.resetAlertState();
    }
  };
}

async function bootstrap(b: ClientBridge, gen: number) {
  try {
    await refreshLocalHub(gen);
    const saved = await b.listHubs();
    if (gen !== generation) return;
    const hubs = saved.length > 0 ? saved : await localHub.adoptLocalHubWith(b);
    if (gen !== generation) return;
    useMesh.setState({ hubs });
    const rawCold = await b.takePendingNotification?.().catch(() => null);
    if (gen !== generation) return;
    if (notifyNav.resolveBootstrapNotification(rawCold, connectFromNotification, currentHubEpoch))
      return;
    const lastId = usePrefs.getState().lastHubId;
    const target = hubs.find((h) => h.hubId === lastId) ?? hubs[0];
    if (target) await connectHub(target.hubId);
  } catch (err) {
    if (gen === generation) reportError(err);
  }
}

/** 清空归属当前 Hub 的状态（切换或移除当前 Hub 时调用，切离主机时保留按 Hub 隔离的内存草稿）。 */
function clearHubState(prevHubId: string | null, nextHubId: string | null, dropHubId?: string) {
  loadingBuffers.clear();
  useMesh.setState((s) => ({
    ...EMPTY_LIVE_STATE,
    idleMinutes: null,
    enabledModels: {},
    delegatedModels: {},
    autoCompact: {},
    modelPrefs: EMPTY_MODEL_PREFS,
    relayUrl: null,
    quotas: [],
    currentLink: null,
    externalMcps: [],
    providers: [],
    links: [],
    processes: [],
    sessions: [],
    activeId: null,
    ...(dropHubId
      ? { drafts: {}, newChat: null, hubDrafts: dropHubDrafts(s.hubDrafts, dropHubId) }
      : switchHubDrafts(s, prevHubId, nextHubId)),
    panels: {},
    composerInsert: null,
    fileOpenRequest: null,
    notificationTarget: null,
    lastSeq: 0,
    lightbox: null,
    settingsPage: null,
    dialog: s.dialog?.kind === "addHub" ? s.dialog : null,
    narrowView: s.narrowView === "panel" ? "list" : s.narrowView,
  }));
}

/** 选中并连接指定 Hub（在首个 await 前同步递增代际号与切换上下文，杜绝连切 Hub 竞态串台）。 */
export async function connectHub(hubId: string, options?: { fromNotification?: boolean }) {
  if (!options?.fromNotification) notifyNav.clearNotificationTarget();
  const b = requireBridge();
  const prevHubId = useMesh.getState().hubId;
  const entry = useMesh.getState().hubs.find((hub) => hub.hubId === hubId);
  const epoch = advanceHubEpoch();
  if (prevHubId && prevHubId !== hubId) {
    notify.leaveHubAlerts(prevHubId);
    clearHubState(prevHubId, hubId);
  } else if (!prevHubId) useMesh.setState((s) => switchHubDrafts(s, null, hubId));
  usePrefs.getState().set({ lastHubId: hubId });
  useMesh.setState({ hubId, hubName: entry?.name ?? "Hub", connection: { state: "connecting" } });
  if (prevHubId && prevHubId !== hubId) {
    await b.disconnect(prevHubId).catch(() => {});
    if (!isHubEpoch(epoch)) return;
  }
  try {
    await b.connect(hubId);
  } catch (err) {
    if (isHubEpoch(epoch))
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    throw err;
  }
  if (!isHubEpoch(epoch)) return;
  const state = await b.getHubState(hubId);
  if (isHubEpoch(epoch)) onConnection(state);
}

/** 更新单个 Hub 在本 Link 保存的网络偏好，并刷新内存中的 Hub 列表。 */
export async function updateHubNetwork(hubId: string, patch: HubNetworkPatch): Promise<HubEntry> {
  const b = requireBridge();
  const updated = await b.updateHubNetwork(hubId, patch);
  useMesh.setState((s) => ({
    hubs: s.hubs.map((item) => (item.hubId === hubId ? updated : item)),
  }));
  return updated;
}

/** 启动同机 Hub：本 Link 还没有 Hub 时顺带完成首次配对，否则立即重连当前 Hub（不等重连退避）。 */
export function startLocalHub() {
  const gen = generation;
  return localHub.startLocalHubWith(requireBridge(), connectHub, () => gen === generation);
}

/** 优雅停止旧版同机 Hub，确认进程退出后以最新内嵌版本重新拉起并重连。 */
export function restartLocalHub() {
  const gen = generation;
  const stop = () => invoke({ type: "stop_hub" }).then(() => undefined);
  return localHub.restartLocalHubWith(requireBridge(), stop, connectHub, () => gen === generation);
}

/** 显式开启或关闭同机 Hub 登录自启（不启停服务，仅在当前连接周期有效时写回 useMesh.localHub）。 */
export async function setLocalHubAutoStart(enabled: boolean): Promise<LocalHubStatus | null> {
  const b = bridge;
  const gen = generation;
  const setter = b?.setLocalHubAutoStart;
  if (!b || !b.capabilities.canStartLocalHub || !setter) {
    throw fail("unsupported", "当前平台不支持设置登录时启动 Hub");
  }
  const next = await setter(enabled);
  if (gen !== generation) return null;
  useMesh.setState({ localHub: next });
  return next;
}

function refreshLocalHub(gen = generation) {
  return localHub.refreshLocalHubStatus(bridge, () => gen === generation);
}

/** 用配对码添加或重新配对 Hub：无当前 Hub 或重配当前 Hub（如被踢后重连）时立即用新凭证连接。 */
export async function pairHub(code: string): Promise<HubEntry> {
  const b = requireBridge();
  const entry = await b.pairHub(code);
  useMesh.setState({ hubs: await b.listHubs() });
  const currentHubId = useMesh.getState().hubId;
  if (!currentHubId || currentHubId === entry.hubId) {
    await connectHub(entry.hubId);
  }
  return entry;
}

export async function removeHub(hubId: string) {
  const b = requireBridge();
  notifyNav.clearNotificationTarget(hubId);
  notify.clearHubAlerts(hubId);
  hubGen.set(hubId, currentHubGen(hubId) + 1);
  const wasCurrent = useMesh.getState().hubId === hubId;
  const epoch = wasCurrent ? advanceHubEpoch() : currentHubEpoch();
  if (wasCurrent) {
    clearHubState(null, null, hubId);
    useMesh.setState({
      hubId: null,
      hubName: "Hub",
      connection: { state: "disconnected", reason: null },
    });
  } else {
    useMesh.setState((s) => ({ hubDrafts: dropHubDrafts(s.hubDrafts, hubId) }));
  }
  await b.removeHub(hubId);
  const hubs = await b.listHubs();
  useMesh.setState({ hubs });
  if (hubs.length === 0) usePrefs.getState().set({ lastHubId: null });
  if (wasCurrent && isHubEpoch(epoch) && hubs[0]) await connectHub(hubs[0].hubId);
}

function onConnection(next: HubConnectionState) {
  const prev = useMesh.getState().connection.state;
  // 重连须重新确认 Link 权限，不能用掉线前的管理员身份审批。
  if (next.state === "connected" && prev !== "connected") useMesh.setState({ currentLink: null });
  useMesh.setState({ connection: next });
  if (next.state !== "connected") {
    if (next.state === "disconnected" && next.reason !== null)
      notifyNav.clearNotificationTargetForEpoch(currentHubEpoch());
    refreshLocalHub().catch(reportError);
    return;
  }
  const hubId = useMesh.getState().hubId;
  const lastSeq = useMesh.getState().lastSeq;
  if (hubId) notify.onHubConnected(hubId, next.latestSeq, prev !== "connected");
  // Hub 重建库导致服务端序号倒退时，清空旧时间线与瞬态并重置游标，防止新事件被旧 seq 拦截。
  if (lastSeq > 0 && next.latestSeq < lastSeq) {
    clearPendingBatch();
    loadingBuffers.clear();
    useMesh.setState({ ...EMPTY_LIVE_STATE, lastSeq: next.latestSeq });
  } else {
    useMesh.setState({ lastSeq: Math.max(lastSeq, next.latestSeq) });
  }
  if (prev === "reconnecting" && lastSeq > 0 && next.latestSeq >= lastSeq) {
    const missed = Math.max(0, next.latestSeq - lastSeq);
    toast(missed > 0 ? `已重连，补齐 ${missed} 条事件` : "已重连", "check");
  }
  if (prev !== "connected") {
    // 仅在刚建立连接时用握手名初始化并同步本地列表，避免每轮心跳覆盖改名后的状态。
    applyHubName(hubId, next.server.name);
    void refreshHub();
  }
}

/** 桥接广播溢出导致漏帧时，清空本地过期时间线并触发活跃会话重拉，杜绝界面永久冻结。 */
function onStreamLagged() {
  const hubId = useMesh.getState().hubId;
  if (!hubId) return;
  notify.flushCatchupAlerts(bridge, hubId);
  clearPendingBatch();
  loadingBuffers.clear();
  useMesh.setState(EMPTY_LIVE_STATE);
  void refreshHub();
}

/** 将 `hub_settings` 回包统一写入状态并按需同步本地中继地址。 */
export function applyHubSettingsReply(
  hubId: string | null,
  reply: Extract<Reply, { type: "hub_settings" }>,
  syncRelay = true,
) {
  applyHubName(hubId, reply.name);
  if (syncRelay) syncHubRelay(hubId, reply.relay_url ?? null);
  useMesh.setState({
    idleMinutes: reply.idle_minutes,
    enabledModels: reply.enabled_models,
    delegatedModels: reply.delegated_models ?? {},
    autoCompact: reply.auto_compact ?? {},
    modelPrefs: normalizeModelPrefs(reply.model_prefs),
    relayUrl: reply.relay_url ?? null,
  });
}

async function syncCurrentLink(epoch: number) {
  const reply = await invoke({ type: "current_link" });
  if (!isHubEpoch(epoch) || reply.type !== "link") return;
  const { type: _, ...currentLink } = reply;
  useMesh.setState({ currentLink });
  if (currentLink.level === "admin") {
    const [linksReply, mcpsReply] = await Promise.all([
      invoke({ type: "list_links" }),
      invoke({ type: "list_external_mcps" }),
    ]);
    if (isHubEpoch(epoch)) {
      useMesh.setState({
        ...(linksReply.type === "links" ? { links: linksReply.links } : {}),
        ...(mcpsReply.type === "external_mcps" ? { externalMcps: mcpsReply.servers } : {}),
      });
    }
  } else {
    useMesh.setState({ links: [], externalMcps: [] });
  }
}

/** 收到 Hub 控制面变更广播后按域轻量同步，并按代际号防串台。 */
async function syncHubScopes(scopes: Set<HubScope>, epoch: number) {
  const tasks: Promise<unknown>[] = [];
  if (scopes.has("links")) tasks.push(syncCurrentLink(epoch));
  if (scopes.has("settings")) {
    tasks.push(
      invoke({ type: "get_hub_settings" }).then((reply) => {
        if (!isHubEpoch(epoch) || reply.type !== "hub_settings") return;
        applyHubSettingsReply(useMesh.getState().hubId, reply);
      }),
    );
  }
  if (scopes.has("providers")) {
    tasks.push(
      invoke({ type: "list_providers", force_refresh: false }).then((reply) => {
        if (!isHubEpoch(epoch) || reply.type !== "providers") return;
        useMesh.setState({ providers: reply.providers });
      }),
    );
  }
  if (scopes.has("mcps") && useMesh.getState().currentLink?.level === "admin") {
    tasks.push(
      invoke({ type: "list_external_mcps" }).then((reply) => {
        if (!isHubEpoch(epoch) || reply.type !== "external_mcps") return;
        useMesh.setState({ externalMcps: reply.servers });
      }),
    );
  }
  await Promise.allSettled(tasks);
}

/**
 * 连上 Hub 后拉取会话、厂商、Hub 设置与本 Link 身份。各项到了就各自生效，互不等待：
 * 厂商检测要跑各家 CLI 列模型，可能要几秒。全部写入均校验 Hub 代际号，杜绝切 Hub 串台。
 */
async function refreshHub() {
  const epoch = currentHubEpoch();
  notifyNav.markSessionsLoading(epoch);
  const results = await Promise.allSettled([
    invoke({ type: "list_sessions", include_archived: true, query: null })
      .then((reply) => {
        if (!isHubEpoch(epoch)) return;
        if (reply.type !== "sessions") {
          notifyNav.clearNotificationTargetForEpoch(epoch);
          return;
        }
        restoreSessionList(reply.sessions);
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
        notifyNav.clearNotificationTargetForEpoch(epoch);
        throw err;
      }),
    invoke({ type: "list_providers", force_refresh: false }).then((reply) => {
      if (isHubEpoch(epoch) && reply.type === "providers")
        useMesh.setState({ providers: reply.providers });
    }),
    invoke({ type: "get_hub_settings" }).then((reply) => {
      if (isHubEpoch(epoch) && reply.type === "hub_settings")
        applyHubSettingsReply(useMesh.getState().hubId, reply);
    }),
    syncCurrentLink(epoch),
  ]);
  if (!isHubEpoch(epoch)) return;
  const failed = results.find((r) => r.status === "rejected");
  if (failed?.status === "rejected") reportError(failed.reason);
  // 后台静默预热全厂商额度，不阻塞首屏且失败不打扰用户，确保对话顶栏胶囊立即可见。
  void probeQuotasSilent(epoch);
}

const QUOTA_THROTTLE_MS = 120_000;
const lastQuotaProbe = new Map<string, number>();

async function probeQuotasSilent(epoch: number, provider?: ProviderKind) {
  const key = `${epoch}:${provider ?? "all"}`;
  const now = Date.now();
  if (now - (lastQuotaProbe.get(key) ?? 0) < QUOTA_THROTTLE_MS) return;
  lastQuotaProbe.set(key, now);
  try {
    const reply = await invoke({ type: "probe_provider_quotas", provider: provider ?? null });
    if (!isHubEpoch(epoch) || reply.type !== "quotas") return;
    if (!provider) {
      useMesh.setState({ quotas: reply.quotas });
      return;
    }
    useMesh.setState((s) => {
      const next = new Map(reply.quotas.map((q) => [q.provider, q]));
      const merged = s.quotas.map((q) => next.get(q.provider) ?? q);
      for (const q of reply.quotas) {
        if (!merged.some((x) => x.provider === q.provider)) merged.push(q);
      }
      return { quotas: merged };
    });
  } catch {
    // 后台预拉额度失败静默忽略，用户点击弹层刷新时仍可显式报错。
  }
}

// 连接模块持有通信桥单例，热更新替换会清空通信桥导致界面卡在假离线，开发模式下直接整页刷新。
if (import.meta.hot) {
  import.meta.hot.accept(() => window.location.reload());
}

/** 将 Hub 广播/拉取到的脱敏中继地址自动落盘到本 Link 的本地 Hub 列表，确保已配对手机出局域网后可直接走中继。 */
function syncHubRelay(hubId: string | null, rawRelay: string | null) {
  if (!hubId) return;
  const clean = (rawRelay ?? "").split("?")[0]?.replace(/\/+$/, "") ?? "";
  const saved = useMesh.getState().hubs.find((h) => h.hubId === hubId)?.relayUrl ?? "";
  if (clean === saved) return;
  void updateHubNetwork(hubId, { relayUrl: clean }).catch(() => undefined);
}
