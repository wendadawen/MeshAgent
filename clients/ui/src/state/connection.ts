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
import { alertBatch } from "./alertBatch";
import { dispatchBack } from "./back";
import { refreshCollabIfDirty } from "./collaboration";
import { dropHubDrafts, switchHubDrafts } from "./drafts";
import { fail, reportError } from "./errors";
import {
  applyHubName,
  clearQuotaThrottle,
  probeQuotasSilent,
  refreshHubWith,
  syncHubScopes,
  type HubSyncDeps,
} from "./hubSync";
import * as localHub from "./localHub";
import { EMPTY_MODEL_PREFS } from "./modelPrefs";
import * as notifyNav from "./notificationTarget";
import { announceAlerts, bindNotifyPrefs } from "./notify";
import { usePrefs } from "./prefs";
import { ingest, loadingBuffers, toast, useMesh } from "./store";
import { initUpdater, onUpdateEvent } from "./updater";

const BATCH_MS = 16;
let bridge: ClientBridge | null = null;
let generation = 0;
let hubEpoch = 0;
let hubGenSeq = 0;
let hubGenBase = 0;
const hubGen = new Map<string, number>();
let clearPendingBatch: () => void = () => undefined;

export const currentHubEpoch = () => hubEpoch;
export const isHubEpoch = (epoch: number) => epoch === hubEpoch;
export const currentHubGen = (hubId: string | null) =>
  hubId ? (hubGen.get(hubId) ?? hubGenBase) : hubGenBase;
export const isHubGen = (hubId: string | null, gen: number) => currentHubGen(hubId) === gen;
const advanceHubEpoch = () => {
  hubEpoch += 1;
  clearPendingBatch();
  clearQuotaThrottle();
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
  hubGenBase = hubGenSeq += 1;
  hubGen.clear();
  notifyNav.resetNotificationTarget();
  alertBatch.reset();
  const pending: EventEnvelope[] = [];
  let timer = 0;
  clearPendingBatch = () => {
    if (timer) {
      window.clearTimeout(timer);
      timer = 0;
    }
    pending.length = 0;
  };
  const off = b.subscribe((event) => {
    if (gen !== generation) return;
    if (event.kind === "update_changed") return onUpdateEvent(event.update);
    if (event.kind === "stream_lagged") return onStreamLagged();
    if (event.kind === "notification_clicked") {
      if (
        notifyNav.receiveNotificationClick(event.target, connectFromNotification, currentHubEpoch)
      ) {
        const opened = useMesh.getState().activeId;
        if (opened && useMesh.getState().collabDirty[opened]) {
          void refreshCollabIfDirty(opened, currentHubEpoch());
        }
      }
      return;
    }
    if (event.hubId !== useMesh.getState().hubId) return;
    if (event.kind === "state_changed") return onConnection(event.connection);
    pending.push(event.envelope);
    if (!timer) {
      const epoch = hubEpoch;
      timer = window.setTimeout(() => {
        timer = 0;
        const batch = pending.splice(0);
        if (!isHubEpoch(epoch)) return;
        const scopes = new Set<HubScope>();
        const finishedProviders = new Set<ProviderKind>();
        for (const env of batch) {
          if (env.event.type === "hub_invalidated") scopes.add(env.event.scope);
          if (env.event.type === "turn_finished" && env.event.ok && env.event.provider) {
            finishedProviders.add(env.event.provider);
          }
        }
        announceAlerts(bridge, alertBatch.processBatch(event.hubId, batch, ingest(batch)));
        const activeId = useMesh.getState().activeId;
        if (activeId && useMesh.getState().collabDirty[activeId]) {
          void refreshCollabIfDirty(activeId, epoch);
        }
        if (scopes.size > 0) void syncHubScopes(syncDeps, scopes, epoch);
        for (const provider of finishedProviders) {
          void probeQuotasSilent(syncDeps, epoch, provider);
        }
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
  const offPrefs = bindNotifyPrefs(b);
  useMesh.setState({ localHub: localHub.EMPTY_LOCAL_HUB, localHubBusy: false, hubDrafts: {} });
  void bootstrap(b, gen);
  void initUpdater(b);
  return () => {
    offPrefs();
    offBack();
    offResume();
    off();
    if (gen === generation) {
      generation += 1;
      advanceHubEpoch();
      clearPendingBatch = () => undefined;
      notifyNav.resetNotificationTarget();
      alertBatch.reset();
    }
  };
}

async function bootstrap(b: ClientBridge, gen: number) {
  let resolvedNotify = false;
  try {
    await refreshLocalHub(gen).catch(() => undefined);
    if (gen !== generation) return;
    const saved = await b.listHubs();
    if (gen !== generation) return;
    let hubs = saved;
    if (hubs.length === 0) {
      try {
        hubs = await localHub.adoptLocalHubWith(b);
      } catch (err) {
        if (gen === generation) reportError(err);
      }
    }
    if (gen !== generation) return;
    useMesh.setState({ hubs });
    const rawCold = await b.takePendingNotification?.().catch(() => null);
    if (gen !== generation) return;
    resolvedNotify = true;
    if (notifyNav.resolveBootstrapNotification(rawCold, connectFromNotification, currentHubEpoch))
      return;
    const lastId = usePrefs.getState().lastHubId;
    const target = hubs.find((h) => h.hubId === lastId) ?? hubs[0];
    if (target) await connectHub(target.hubId);
  } catch (err) {
    if (gen === generation) reportError(err);
  } finally {
    if (gen === generation && !resolvedNotify) {
      notifyNav.resolveBootstrapNotification(null, connectFromNotification, currentHubEpoch);
    }
  }
}

/** 清空归属当前 Hub 的状态（切换或移除当前 Hub 时调用，切离主机时保留按 Hub 隔离的内存草稿）。 */
function clearHubState(prevHubId: string | null, nextHubId: string | null, dropHubId?: string) {
  loadingBuffers.clear();
  if (prevHubId) alertBatch.leaveHub(prevHubId);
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
  if (prevHubId && prevHubId !== hubId) clearHubState(prevHubId, hubId);
  else if (!prevHubId) useMesh.setState((s) => switchHubDrafts(s, null, hubId));
  usePrefs.getState().set({ lastHubId: hubId });
  useMesh.setState({
    hubId,
    hubName: entry?.name ?? "Hub",
    connection: { state: "connecting" },
  });
  if (prevHubId && prevHubId !== hubId) {
    await b.disconnect(prevHubId).catch(() => {});
    if (!isHubEpoch(epoch)) return;
  }
  try {
    await b.connect(hubId);
  } catch (err) {
    if (isHubEpoch(epoch)) {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    }
    throw err;
  }
  if (!isHubEpoch(epoch)) return;
  const state = await b.getHubState(hubId);
  if (isHubEpoch(epoch)) onConnection(state);
}

export async function updateHubNetwork(hubId: string, patch: HubNetworkPatch): Promise<HubEntry> {
  const b = requireBridge();
  const gen = generation;
  const updated = await b.updateHubNetwork(hubId, patch);
  if (gen === generation) {
    useMesh.setState((s) => ({
      hubs: s.hubs.map((item) => (item.hubId === hubId ? updated : item)),
    }));
  }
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

export async function pairHub(code: string): Promise<HubEntry> {
  const b = requireBridge();
  const gen = generation;
  const entry = await b.pairHub(code);
  if (gen !== generation) return entry;
  const hubs = await b.listHubs();
  if (gen !== generation) return entry;
  useMesh.setState({ hubs });
  const currentHubId = useMesh.getState().hubId;
  if (!currentHubId || currentHubId === entry.hubId) await connectHub(entry.hubId);
  return entry;
}

export async function removeHub(hubId: string) {
  const b = requireBridge();
  const gen = generation;
  notifyNav.clearNotificationTarget(hubId);
  alertBatch.clearHub(hubId);
  hubGen.set(hubId, (hubGenSeq += 1));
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
  if (gen !== generation) return;
  const hubs = await b.listHubs();
  if (gen !== generation) return;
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
    if (next.state === "disconnected" && next.reason !== null) {
      notifyNav.clearNotificationTargetForEpoch(currentHubEpoch());
    }
    refreshLocalHub().catch(reportError);
    return;
  }
  const lastSeq = useMesh.getState().lastSeq;
  alertBatch.onConnected(useMesh.getState().hubId, next.latestSeq, prev !== "connected");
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
    applyHubName(useMesh.getState().hubId, next.server.name);
    void refreshHub();
  }
}

/** 桥接广播溢出导致漏帧时，清空本地过期时间线并触发活跃会话重拉，杜绝界面永久冻结。 */
function onStreamLagged() {
  if (!useMesh.getState().hubId) return;
  announceAlerts(bridge, alertBatch.flushCatchup(useMesh.getState().hubId));
  clearPendingBatch();
  loadingBuffers.clear();
  useMesh.setState(EMPTY_LIVE_STATE);
  void refreshHub();
}

const syncDeps: HubSyncDeps = {
  invoke,
  currentHubEpoch,
  isHubEpoch,
  updateHubNetwork,
  refreshCollabIfDirty,
};

function refreshHub() {
  return refreshHubWith(syncDeps);
}

// 连接模块持有通信桥单例，热更新替换会清空通信桥导致界面卡在假离线，开发模式下直接整页刷新。
if (import.meta.hot) {
  import.meta.hot.accept(() => window.location.reload());
}
