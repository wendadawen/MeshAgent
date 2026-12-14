// Hub 连接：连接本 Link 保存的 Hub（还没有 Hub 时用同机 Hub 的首次配对码自动配对）、
// 连上后拉取会话、厂商、Hub 设置与本 Link 身份，断线时复查同机 Hub 是否在运行。

import type {
  ClientBridge,
  HubConnectionState,
  HubEntry,
  HubNetworkPatch,
  SaveFileInput,
  WorkspaceEditor,
} from "../bridge/interface";
import type { Command, EventEnvelope, HubScope, ProviderKind, Reply } from "../protocol";
import { alertBatch } from "./alertBatch";
import { dispatchBack } from "./back";
import { refreshCollabIfDirty, type CollabTurnEventsState } from "./collaboration";
import { dropHubDrafts, switchHubDrafts } from "./drafts";
import { reportError } from "./errors";
import { parseSafeHttpUrl } from "./format";
import {
  applyHubName,
  clearLinkIdentity,
  clearQuotaThrottle,
  probeQuotasSilent,
  refreshHub,
  syncHubScopes,
} from "./hubSync";
import * as localHub from "./localHub";
import * as notifyNav from "./notificationTarget";
import { announceAlerts, bindNotifyPrefs } from "./notify";
import { usePrefs } from "./prefs";
import * as rpc from "./rpc";
import {
  clearSessionMergeState,
  createEmptyHubState,
  EMPTY_LIVE_STATE,
  ingest,
  loadingBuffers,
  toast,
  useMesh,
} from "./store";
import type { Timeline } from "./types";
import { clearWebTargetSyncState } from "./ui";
import { initUpdater, onUpdateEvent } from "./updater";

const BATCH_MS = 16;
let clearPendingBatch: () => void = () => undefined;

export const currentHubEpoch = rpc.currentHubEpoch;
export const isHubEpoch = rpc.isHubEpoch;
export const currentHubGen = rpc.currentHubGen;
export const isHubGen = rpc.isHubGen;
export const isOnThisMachine = localHub.isOnThisMachine;

export function capabilities() {
  return rpc.capabilities();
}
export function invoke(command: Command): Promise<Reply> {
  return rpc.invoke(command);
}
export function updateHubNetwork(hubId: string, patch: HubNetworkPatch): Promise<HubEntry> {
  return rpc.updateHubNetwork(hubId, patch);
}

const advanceHubEpoch = () => {
  const epoch = rpc.bumpHubEpoch();
  clearPendingBatch();
  clearQuotaThrottle();
  return epoch;
};

export const isIgnoringBatteryOptimizations = () => {
  const b = rpc.getBridge();
  return b ? b.isIgnoringBatteryOptimizations() : Promise.resolve(true);
};
export const requestIgnoreBatteryOptimizations = () => {
  const b = rpc.getBridge();
  return b ? b.requestIgnoreBatteryOptimizations() : Promise.resolve();
};
export const subscribeHostResume = (handler: () => void) => {
  const b = rpc.getBridge();
  return b ? b.onHostResume(handler) : () => undefined;
};
export const requestCamera = () => {
  const b = rpc.getBridge();
  return b ? b.requestCamera() : Promise.resolve(true);
};
export const canOpenLocalPath = () => Boolean(rpc.getBridge()?.openLocalPath);
export const canOpenWorkspaceEditor = () => Boolean(rpc.getBridge()?.openWorkspaceEditor);
export const saveNativeFile = (input: SaveFileInput): Promise<string | null> => {
  const b = rpc.getBridge();
  return b?.saveFile ? b.saveFile(input) : Promise.resolve(null);
};
export const writeNativeClipboard = (text: string): Promise<boolean | null> => {
  const b = rpc.getBridge();
  return b?.writeClipboard ? b.writeClipboard(text) : Promise.resolve(null);
};

/** 使用系统默认浏览器打开外部 HTTP(S) 链接（阻断控制字符、内嵌凭证与无效主机名）。 */
export function openExternalUrl(url: string) {
  const u = parseSafeHttpUrl(url);
  if (!u) return;
  const b = rpc.getBridge();
  if (!b) window.open(u.href, "_blank", "noopener,noreferrer");
  else void b.openExternal(u.href).catch(reportError);
}

/** 在系统文件管理器中打开同机 Hub 数据目录或选中其中文件。 */
export function openLocalPath(path: string) {
  const clean = path.trim();
  const b = rpc.getBridge();
  if (!clean || !b?.openLocalPath) return;
  void b.openLocalPath(clean).catch(reportError);
}

export function openWorkspaceEditor(
  sessionId: string,
  editor: WorkspaceEditor,
  relativePath?: string,
) {
  const hubId = useMesh.getState().hubId;
  const b = rpc.getBridge();
  if (hubId && b?.openWorkspaceEditor) {
    void b.openWorkspaceEditor(hubId, sessionId, editor, relativePath).catch(reportError);
  }
}

const connectFromNotification = (hubId: string) => connectHub(hubId, { fromNotification: true });

/** 启动连接，返回停止函数（重复启动时旧的一次自动作废）。 */
export function startConnection(b: ClientBridge): () => void {
  rpc.setBridge(b);
  const gen = rpc.nextGeneration();
  advanceHubEpoch();
  rpc.resetHubGens();
  loadingBuffers.clear();
  clearWebTargetSyncState();
  clearSessionMergeState();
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
    if (!rpc.isGeneration(gen)) return;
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
      const epoch = currentHubEpoch();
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
        announceAlerts(rpc.getBridge(), alertBatch.processBatch(event.hubId, batch, ingest(batch)));
        const activeId = useMesh.getState().activeId;
        if (activeId && useMesh.getState().collabDirty[activeId]) {
          void refreshCollabIfDirty(activeId, epoch);
        }
        if (scopes.size > 0) void syncHubScopes(scopes, epoch);
        for (const provider of finishedProviders) void probeQuotasSilent(epoch, provider);
      }, BATCH_MS);
    }
  });
  const offBack = b.onBackRequest(dispatchBack);
  const offResume = b.onHostResume(() => {
    if (!rpc.isGeneration(gen)) return;
    const { hubId, connection } = useMesh.getState();
    if (!hubId) return;
    const shouldWake =
      connection.state === "reconnecting" ||
      connection.state === "connected" ||
      (connection.state === "disconnected" && connection.reason === null);
    if (shouldWake) void b.connect(hubId).catch(() => undefined);
  });
  const offPrefs = bindNotifyPrefs(b);
  useMesh.setState({
    sessions: [],
    sessionLoadErrors: {},
    sessionLoadGen: 0,
    localHub: localHub.EMPTY_LOCAL_HUB,
    localHubBusy: false,
    hubDrafts: {},
  });
  void bootstrap(b, gen);
  void initUpdater(b);
  return () => {
    offPrefs();
    offBack();
    offResume();
    off();
    if (rpc.isGeneration(gen)) {
      rpc.nextGeneration();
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
    if (!rpc.isGeneration(gen)) return;
    let hubs = await b.listHubs();
    if (!rpc.isGeneration(gen)) return;
    if (hubs.length === 0) {
      try {
        hubs = await localHub.adoptLocalHubWith(b);
      } catch (err) {
        if (rpc.isGeneration(gen)) reportError(err);
      }
    }
    if (!rpc.isGeneration(gen)) return;
    useMesh.setState({ hubs });
    const rawCold = await b.takePendingNotification?.().catch(() => null);
    if (!rpc.isGeneration(gen)) return;
    resolvedNotify = true;
    if (notifyNav.resolveBootstrapNotification(rawCold, connectFromNotification, currentHubEpoch)) {
      return;
    }
    const lastId = usePrefs.getState().lastHubId;
    const target = hubs.find((h) => h.hubId === lastId) ?? hubs[0];
    if (target) await connectHub(target.hubId);
  } catch (err) {
    if (rpc.isGeneration(gen)) reportError(err);
  } finally {
    if (rpc.isGeneration(gen) && !resolvedNotify) {
      notifyNav.resolveBootstrapNotification(null, connectFromNotification, currentHubEpoch);
    }
  }
}

/** 原子清空归属当前 Hub 的状态切片（切离主机时保留按 Hub 隔离的内存草稿）。 */
function clearHubState(prevHubId: string | null, nextHubId: string | null, dropHubId?: string) {
  loadingBuffers.clear();
  clearWebTargetSyncState();
  clearSessionMergeState();
  if (prevHubId) alertBatch.leaveHub(prevHubId);
  useMesh.setState((s) => ({
    ...createEmptyHubState(),
    ...(dropHubId
      ? { drafts: {}, newChat: null, hubDrafts: dropHubDrafts(s.hubDrafts, dropHubId) }
      : switchHubDrafts(s, prevHubId, nextHubId)),
    lightbox: null,
    settingsPage: null,
    dialog: s.dialog?.kind === "addHub" ? s.dialog : null,
    narrowView: s.narrowView === "panel" ? "list" : s.narrowView,
  }));
}

/** 同 Hub 递增 epoch 时复位所有在途分页与协作事件加载态，避免旧请求因代际过期永久卡死。 */
function resetInFlightLoadingStates() {
  loadingBuffers.clear();
  useMesh.setState((s) => {
    let timelinesChanged = false;
    const timelines: Record<string, Timeline> = {};
    for (const [id, tl] of Object.entries(s.timelines)) {
      if (tl.loadingMore || tl.loadEarlierFailed) {
        timelinesChanged = true;
        timelines[id] = { ...tl, loadingMore: false, loadEarlierFailed: false };
      } else {
        timelines[id] = tl;
      }
    }
    let collabChanged = false;
    const collabTurnEvents: Record<string, CollabTurnEventsState> = {};
    for (const [key, item] of Object.entries(s.collabTurnEvents)) {
      if (item.loading) {
        collabChanged = true;
        collabTurnEvents[key] = { ...item, loading: false };
      } else {
        collabTurnEvents[key] = item;
      }
    }
    if (!timelinesChanged && !collabChanged) return s;
    return {
      ...(timelinesChanged ? { timelines } : {}),
      ...(collabChanged ? { collabTurnEvents } : {}),
    };
  });
}

/** 重连恢复时清除会话首屏与向前翻页失败标记，并递增加载代际号触发自动补拉。 */
function clearLoadFailuresOnReconnect() {
  useMesh.setState((s) => {
    let timelinesChanged = false;
    const timelines: Record<string, Timeline> = {};
    for (const [id, tl] of Object.entries(s.timelines)) {
      if (tl.loadEarlierFailed) {
        timelinesChanged = true;
        timelines[id] = { ...tl, loadEarlierFailed: false };
      } else {
        timelines[id] = tl;
      }
    }
    return {
      ...(timelinesChanged ? { timelines } : {}),
      sessionLoadErrors: {},
      sessionLoadGen: s.sessionLoadGen + 1,
    };
  });
}

/** 选中并连接指定 Hub（在首个 await 前同步递增代际号与切换上下文，杜绝连切 Hub 竞态串台）。 */
export async function connectHub(hubId: string, options?: { fromNotification?: boolean }) {
  if (!options?.fromNotification) notifyNav.clearNotificationTarget();
  const b = rpc.requireBridge();
  const prevHubId = useMesh.getState().hubId;
  const entry = useMesh.getState().hubs.find((hub) => hub.hubId === hubId);
  const epoch = advanceHubEpoch();
  if (prevHubId && prevHubId !== hubId) clearHubState(prevHubId, hubId);
  else if (!prevHubId) useMesh.setState((s) => switchHubDrafts(s, null, hubId));
  else resetInFlightLoadingStates();
  usePrefs.getState().set({ lastHubId: hubId });
  useMesh.setState({ hubId, hubName: entry?.name ?? "Hub", connection: { state: "connecting" } });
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

/** 启动同机 Hub：本 Link 还没有 Hub 时顺带完成首次配对，否则立即重连当前 Hub（不等重连退避）。 */
export function startLocalHub() {
  const gen = rpc.currentGeneration();
  return localHub.startLocalHubWith(rpc.requireBridge(), connectHub, () => rpc.isGeneration(gen));
}

/** 优雅停止旧版同机 Hub，确认进程退出后以最新内嵌版本重新拉起并重连。 */
export function restartLocalHub() {
  const gen = rpc.currentGeneration();
  const stop = () => invoke({ type: "stop_hub" }).then(() => undefined);
  return localHub.restartLocalHubWith(rpc.requireBridge(), stop, connectHub, () =>
    rpc.isGeneration(gen),
  );
}

function refreshLocalHub(gen = rpc.currentGeneration()) {
  return localHub.refreshLocalHubStatus(rpc.getBridge(), () => rpc.isGeneration(gen));
}

export async function pairHub(code: string): Promise<HubEntry> {
  const b = rpc.requireBridge();
  const gen = rpc.currentGeneration();
  const entry = await b.pairHub(code);
  if (!rpc.isGeneration(gen)) return entry;
  const hubs = await b.listHubs();
  if (!rpc.isGeneration(gen)) return entry;
  useMesh.setState({ hubs });
  const currentHubId = useMesh.getState().hubId;
  if (!currentHubId || currentHubId === entry.hubId) await connectHub(entry.hubId);
  return entry;
}

export async function removeHub(hubId: string) {
  const b = rpc.requireBridge();
  const gen = rpc.currentGeneration();
  notifyNav.clearNotificationTarget(hubId);
  alertBatch.clearHub(hubId);
  rpc.bumpHubGen(hubId);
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
  if (!rpc.isGeneration(gen)) return;
  const hubs = await b.listHubs();
  if (!rpc.isGeneration(gen)) return;
  useMesh.setState({ hubs });
  if (hubs.length === 0) usePrefs.getState().set({ lastHubId: null });
  if (wasCurrent && isHubEpoch(epoch) && hubs[0]) await connectHub(hubs[0].hubId);
}

function onConnection(next: HubConnectionState) {
  const prev = useMesh.getState().connection.state;
  if (next.state !== "connected" || prev !== "connected") clearLinkIdentity();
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
  // Hub 重建库导致服务端序号倒退时，清空旧时间线、会话缓存与瞬态并重置游标，防止新事件被旧 seq 拦截。
  if (lastSeq > 0 && next.latestSeq < lastSeq) {
    clearPendingBatch();
    loadingBuffers.clear();
    clearSessionMergeState();
    useMesh.setState({ ...EMPTY_LIVE_STATE, sessions: [], lastSeq: next.latestSeq });
  } else {
    useMesh.setState({ lastSeq: Math.max(lastSeq, next.latestSeq) });
  }
  if (prev === "reconnecting" && lastSeq > 0 && next.latestSeq >= lastSeq) {
    const missed = Math.max(0, next.latestSeq - lastSeq);
    toast(missed > 0 ? `已重连，补齐 ${missed} 条事件` : "已重连", "check");
  }
  if (prev !== "connected") {
    // 仅在刚建立连接时用握手名与本 Link 身份初始化，避免每轮心跳覆盖改名后的状态。
    clearLoadFailuresOnReconnect();
    applyHubName(useMesh.getState().hubId, next.server.name);
    if (next.link) useMesh.setState({ currentLink: next.link });
    void refreshHub();
  }
}

/** 桥接广播溢出导致漏帧时，清空本地过期时间线并触发活跃会话重拉，杜绝界面永久冻结。 */
function onStreamLagged() {
  if (!useMesh.getState().hubId) return;
  announceAlerts(rpc.getBridge(), alertBatch.flushCatchup(useMesh.getState().hubId));
  clearPendingBatch();
  loadingBuffers.clear();
  useMesh.setState(EMPTY_LIVE_STATE);
  void refreshHub();
}

// 连接模块持有通信桥单例，热更新替换会清空通信桥导致界面卡在假离线，开发模式下直接整页刷新。
if (import.meta.hot) {
  import.meta.hot.accept(() => window.location.reload());
}
