// Hub 连接：连接本 Link 保存的 Hub（还没有 Hub 时用同机 Hub 的首次配对码自动配对）、
// 连上后拉取会话、厂商、Hub 设置与本 Link 身份，断线时复查同机 Hub 是否在运行。

import type { ClientBridge, HubConnectionState, HubEntry } from "../bridge/interface";
import type { EventEnvelope, HubScope, ProviderKind } from "../protocol";
import { alertBatch } from "./alertBatch";
import { clearCollabRefreshes, refreshCollabIfDirty } from "./collabRefresh";
import { dispatchBack } from "./back";
import {
  clearLoadFailuresOnReconnect,
  invalidateLiveState,
  markLiveStateStaleForRecovery,
  resetInFlightLoadingStates,
} from "./connectionRecovery";
import { dropHubDrafts, switchHubDrafts } from "./drafts";
import { reportError } from "./errors";
import { bindHubFocusSync } from "./focusSync";
import { NARROW_MEDIA_QUERY } from "./format";
import {
  applyHubName,
  clearLinkIdentity,
  clearHubFlights,
  clearQuotaThrottle,
  hydrateHubOffline,
  invalidateLinkScopes,
  isSessionsScopeSynced,
  probeQuotasSilent,
  refreshHub,
  syncHubScopes,
} from "./hubSync";
import * as localHub from "./localHub";
import { clearAllPendingModels } from "./modelSwitch";
import * as notifyNav from "./notificationTarget";
import {
  announceAlerts,
  bindActiveSessionSync,
  bindNotifyPrefs,
  bindNotifyToastCleanup,
} from "./notify";
import {
  clearAllNotifyToasts,
  dismissNotifyToastsForBatch,
  dismissNotifyToastsForHub,
  setNotifyToastNavigator,
} from "./notifyToast";
import { cancelHubCacheWrites, clearHubOfflineCache } from "./offlineCache";
import { usePrefs, bindSystemThemeSync } from "./prefs";
import { clearQuestionDraftsForHub } from "./questionDrafts";
import { clearReconnectGrace, transitionReconnectGrace } from "./reconnectGrace";
import { clearReviewAnnotationsForHub } from "./reviewAnnotations";
import * as rpc from "./rpc";
import {
  clearSessionMergeState,
  createEmptyHubState,
  ingest,
  loadingBuffers,
  resumeVisibleTimeline,
  toast,
  useMesh,
} from "./store";
import { forgetTimelines, invalidateAllHydrations } from "./timelineCache";
import { clearWebTargetSyncState } from "./ui";
import { initUpdater, onUpdateEvent } from "./updater";
import { emitWorkspaceEvent, isEphemeralWorkspaceEvent } from "./workspaceEvents";

const BATCH_MS = 16;
type BatchDrainMode = "flush" | "sync_only" | "discard";
let drainPendingBatch: (mode?: BatchDrainMode) => void = () => undefined;

export const isOnThisMachine = localHub.isOnThisMachine;
export {
  canNativeHtmlPreview,
  canOpenLocalPath,
  canOpenWorkspaceEditor,
  capabilities,
  createNativeHtmlPreview,
  currentHubEpoch,
  currentHubGen,
  invoke,
  isHubEpoch,
  isHubGen,
  isIgnoringBatteryOptimizations,
  openExternalUrl,
  openLocalPath,
  openWorkspaceEditor,
  requestCamera,
  requestIgnoreBatteryOptimizations,
  saveNativeFile,
  subscribeHostResume,
  updateHubNetwork,
  writeNativeClipboard,
} from "./rpc";

/** 切换/移除或同 Hub 重连时清理在途批次并递增代际号（同 Hub 重连先 sync_only 刷空尾部增量）。 */
function resetHubEpoch(drainMode: "discard" | "sync_only" = "discard") {
  drainPendingBatch(drainMode);
  clearCollabRefreshes();
  clearAllPendingModels();
  clearHubFlights();
  clearReconnectGrace();
  invalidateAllHydrations();
  const epoch = rpc.bumpHubEpoch();
  clearQuotaThrottle();
  return epoch;
}

const connectFromNotification = (hubId: string) => connectHub(hubId, { fromNotification: true });

/** 启动连接，返回停止函数（重复启动时旧的一次自动作废）。 */
export function startConnection(b: ClientBridge): () => void {
  rpc.setBridge(b);
  const gen = rpc.nextGeneration();
  resetHubEpoch();
  rpc.resetHubGens();
  loadingBuffers.clear();
  clearWebTargetSyncState();
  clearSessionMergeState();
  notifyNav.resetNotificationTarget();
  clearAllNotifyToasts();
  alertBatch.reset();
  const handleNotificationClick = (target: unknown) => {
    const ok = notifyNav.receiveNotificationClick(
      target,
      connectFromNotification,
      rpc.currentHubEpoch,
    );
    if (ok) {
      const opened = useMesh.getState().activeId;
      if (opened && useMesh.getState().collabDirty[opened]) {
        void refreshCollabIfDirty(opened, rpc.currentHubEpoch());
      }
    }
    return ok;
  };
  setNotifyToastNavigator(handleNotificationClick);
  const pending: EventEnvelope[] = [];
  let pendingHubId: string | null = null;
  let pendingEpoch = 0;
  let timer = 0;
  const drain = (mode: BatchDrainMode = "flush") => {
    if (timer) {
      window.clearTimeout(timer);
      timer = 0;
    }
    const batch = pending.splice(0);
    const batchHubId = pendingHubId;
    const batchEpoch = pendingEpoch;
    pendingHubId = null;
    if (mode === "discard" || batch.length === 0 || !batchHubId || !rpc.isHubEpoch(batchEpoch))
      return;
    if (useMesh.getState().hubId !== batchHubId) return;
    const scopes = new Set<HubScope>();
    const finishedProviders = new Set<ProviderKind>();
    let hasSessionUpdate = false;
    for (const env of batch) {
      if (env.event.type === "hub_invalidated") scopes.add(env.event.scope);
      if (env.event.type === "session_updated") hasSessionUpdate = true;
      if (env.event.type === "turn_finished" && env.event.ok && env.event.provider) {
        finishedProviders.add(env.event.provider);
      }
    }
    dismissNotifyToastsForBatch(batchHubId, batch);
    announceAlerts(rpc.getBridge(), alertBatch.processBatch(batchHubId, batch, ingest(batch)));
    const opened = hasSessionUpdate
      ? notifyNav.applyNotificationOnSessionsUpdated(batchHubId, batchEpoch, rpc.isHubEpoch)
      : null;
    if (mode === "sync_only") return;
    const activeId = opened ?? useMesh.getState().activeId;
    if (activeId && useMesh.getState().collabDirty[activeId]) {
      void refreshCollabIfDirty(activeId, batchEpoch);
    }
    if (scopes.size > 0) void syncHubScopes(scopes, batchEpoch);
    for (const provider of finishedProviders) void probeQuotasSilent(batchEpoch, provider);
  };
  drainPendingBatch = drain;
  const off = b.subscribe((event) => {
    if (!rpc.isGeneration(gen)) return;
    if (event.kind === "update_changed") return onUpdateEvent(event.update);
    if (event.kind === "stream_lagged") return onStreamLagged(event.hubId);
    if (event.kind === "notification_clicked") {
      handleNotificationClick(event.target);
      return;
    }
    if (event.hubId !== useMesh.getState().hubId) return;
    if (event.kind === "state_changed") {
      if (pending.length > 0 && pendingHubId === event.hubId) drain("flush");
      return onConnection(event.connection);
    }
    if (event.kind === "envelope_batch") {
      // 原生已经按时限、条数和字节拆好批次；旧的单件仍须排在前面。
      if (!event.envelopes.length) return;
      if (!pending.length) {
        pendingHubId = event.hubId;
        pendingEpoch = rpc.currentHubEpoch();
      }
      for (const envelope of event.envelopes) pending.push(envelope);
      drain();
      return;
    }
    if (isEphemeralWorkspaceEvent(event.envelope)) {
      if (pending.length) drain();
      emitWorkspaceEvent(event.envelope);
      return;
    }
    pending.push(event.envelope);
    if (!timer) {
      pendingHubId = event.hubId;
      pendingEpoch = rpc.currentHubEpoch();
      timer = window.setTimeout(() => drain("flush"), BATCH_MS);
    }
  });
  const offBack = b.onBackRequest(dispatchBack);
  const narrow = window.matchMedia?.(NARROW_MEDIA_QUERY);
  narrow?.addEventListener?.("change", resumeVisibleTimeline);
  const offPrefs = bindNotifyPrefs(b);
  const offTheme = bindSystemThemeSync(b);
  const offActiveSession = bindActiveSessionSync(b);
  const offHubFocus = bindHubFocusSync(b, () => drain("flush"));
  const offNotifyToast = bindNotifyToastCleanup(b);
  const offResume = b.onHostResume(() => {
    if (!rpc.isGeneration(gen)) return;
    offHubFocus.onHostResume();
    resumeVisibleTimeline();
    const { hubId, connection, activeId, timelines, sessionLoadErrors } = useMesh.getState();
    if (!hubId) return;
    // 回到前台若当前会话尚未加载或残留后台期失败态，立刻清错并递增加载代际恢复拉取。
    if (
      activeId &&
      connection.state === "connected" &&
      (typeof document === "undefined" || !document.hidden) &&
      (!timelines[activeId]?.loaded || Boolean(sessionLoadErrors[activeId])) &&
      !loadingBuffers.has(activeId)
    ) {
      useMesh.setState((s) => {
        const { [activeId]: _cleared, ...restErrors } = s.sessionLoadErrors;
        return { sessionLoadErrors: restErrors, sessionLoadGen: s.sessionLoadGen + 1 };
      });
    }
    const shouldWake =
      connection.state === "connecting" ||
      connection.state === "reconnecting" ||
      connection.state === "connected" ||
      (connection.state === "disconnected" && connection.reason === null);
    if (shouldWake) void b.connect(hubId).catch(() => undefined);
  });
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
    offNotifyToast();
    offHubFocus();
    offActiveSession();
    offTheme();
    offPrefs();
    setNotifyToastNavigator(null);
    clearAllNotifyToasts();
    narrow?.removeEventListener?.("change", resumeVisibleTimeline);
    offBack();
    offResume();
    off();
    if (rpc.isGeneration(gen)) {
      rpc.nextGeneration();
      resetHubEpoch();
      drainPendingBatch = () => undefined;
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
    const rawCold = await b.takePendingNotification().catch(() => null);
    if (!rpc.isGeneration(gen)) return;
    resolvedNotify = true;
    if (
      notifyNav.resolveBootstrapNotification(rawCold, connectFromNotification, rpc.currentHubEpoch)
    ) {
      return;
    }
    const lastId = usePrefs.getState().lastHubId;
    const target = hubs.find((h) => h.hubId === lastId) ?? hubs[0];
    if (target) await connectHub(target.hubId);
  } catch (err) {
    if (rpc.isGeneration(gen)) reportError(err);
  } finally {
    if (rpc.isGeneration(gen) && !resolvedNotify) {
      notifyNav.resolveBootstrapNotification(null, connectFromNotification, rpc.currentHubEpoch);
    }
  }
}

/** 原子清空归属当前 Hub 的状态切片并同步落定目标连接元信息（切离主机时保留按 Hub 隔离的内存草稿）。 */
function clearHubState(
  prevHubId: string | null,
  nextHubId: string | null,
  dropHubId?: string,
  meta?: {
    hubId: string | null;
    hubName: string;
    connection: HubConnectionState;
    reconnectGrace?: null;
  },
) {
  loadingBuffers.clear();
  forgetTimelines();
  clearWebTargetSyncState();
  clearSessionMergeState();
  if (prevHubId) {
    alertBatch.leaveHub(prevHubId);
    cancelHubCacheWrites(prevHubId);
    dismissNotifyToastsForHub(prevHubId);
    clearReviewAnnotationsForHub(prevHubId);
  }
  if (dropHubId && dropHubId !== prevHubId) clearReviewAnnotationsForHub(dropHubId);
  useMesh.setState((s) => ({
    ...createEmptyHubState(),
    ...(dropHubId
      ? {
          hubs: s.hubs.filter((h) => h.hubId !== dropHubId),
          drafts: {},
          newChat: null,
          hubDrafts: dropHubDrafts(s.hubDrafts, dropHubId),
        }
      : switchHubDrafts(s, prevHubId, nextHubId)),
    ...(meta ?? {}),
    lightbox: null,
    settingsPage: null,
    dialog: s.dialog?.kind === "addHub" ? s.dialog : null,
    narrowView: s.narrowView === "panel" ? "list" : s.narrowView,
  }));
}

/** 选中并连接指定 Hub（在首个 await 前同步递增代际号与切换上下文，杜绝连切 Hub 竞态串台）。 */
export async function connectHub(hubId: string, options?: { fromNotification?: boolean }) {
  if (!options?.fromNotification) notifyNav.clearNotificationTarget();
  const b = rpc.requireBridge();
  const prevHubId = useMesh.getState().hubId;
  const entry = useMesh.getState().hubs.find((hub) => hub.hubId === hubId);
  const sameHub = Boolean(prevHubId && prevHubId === hubId);
  const epoch = resetHubEpoch(sameHub ? "sync_only" : "discard");
  const nextMeta = {
    hubId,
    hubName: entry?.name ?? "Hub",
    connection: { state: "connecting" } as HubConnectionState,
  };
  usePrefs.getState().set({ lastHubId: hubId });
  if (prevHubId && prevHubId !== hubId) {
    clearHubState(prevHubId, hubId, undefined, nextMeta);
  } else if (!prevHubId) {
    useMesh.setState((s) => ({ ...switchHubDrafts(s, null, hubId), ...nextMeta }));
  } else {
    resetInFlightLoadingStates();
    useMesh.setState(nextMeta);
  }
  if (!sameHub) void hydrateHubOffline(hubId, epoch);
  if (prevHubId && prevHubId !== hubId) {
    await b.disconnect(prevHubId).catch(() => {});
    if (!rpc.isHubEpoch(epoch)) return;
  }
  try {
    await b.connect(hubId);
  } catch (err) {
    if (rpc.isHubEpoch(epoch)) {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    }
    throw err;
  }
  if (!rpc.isHubEpoch(epoch)) return;
  const state = await b.getHubState(hubId);
  if (rpc.isHubEpoch(epoch)) onConnection(state);
}

/** 启动同机 Hub：本 Link 还没有 Hub 时顺带完成首次配对，否则立即重连当前 Hub（不等重连退避）。 */
export function startLocalHub() {
  const gen = rpc.currentGeneration();
  return localHub.startLocalHubWith(rpc.requireBridge(), connectHub, () => rpc.isGeneration(gen));
}

/** 优雅停止旧版同机 Hub，确认进程退出后以最新内嵌版本重新拉起并重连。 */
export function restartLocalHub() {
  const gen = rpc.currentGeneration();
  const stop = () => rpc.invoke({ type: "stop_hub" }).then(() => undefined);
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
  dismissNotifyToastsForHub(hubId);
  clearQuestionDraftsForHub(hubId);
  clearReviewAnnotationsForHub(hubId);
  usePrefs.getState().clearHubPrefs(hubId);
  const cacheCleared = clearHubOfflineCache(hubId);
  alertBatch.clearHub(hubId);
  rpc.bumpHubGen(hubId);
  const wasCurrent = useMesh.getState().hubId === hubId;
  const epoch = wasCurrent ? resetHubEpoch() : rpc.currentHubEpoch();
  if (wasCurrent) {
    clearHubState(null, null, hubId, {
      hubId: null,
      hubName: "Hub",
      connection: { state: "disconnected", reason: null },
      reconnectGrace: null,
    });
  } else {
    useMesh.setState((s) => ({
      hubs: s.hubs.filter((h) => h.hubId !== hubId),
      hubDrafts: dropHubDrafts(s.hubDrafts, hubId),
    }));
  }
  await Promise.all([cacheCleared, b.removeHub(hubId)]);
  if (!rpc.isGeneration(gen)) return;
  const hubs = await b.listHubs();
  if (!rpc.isGeneration(gen)) return;
  useMesh.setState({ hubs });
  if (hubs.length === 0) usePrefs.getState().set({ lastHubId: null });
  if (wasCurrent && rpc.isHubEpoch(epoch) && hubs[0]) await connectHub(hubs[0].hubId);
}

function onConnection(next: HubConnectionState) {
  const prevConn = useMesh.getState().connection;
  const prev = prevConn.state;
  const { prevGrace, nextGrace } = transitionReconnectGrace(prevConn, next, clearLinkIdentity);
  // 静默闪断宽限期内仅作废 links/mcps 同步标记（重连后必重新核验），保留界面身份避免设置页闪退与表单销毁；
  // 宽限期超时、重试升级或真正断连时立刻清空身份状态。
  if (next.state === "reconnecting" && nextGrace !== null) {
    invalidateLinkScopes();
  } else if (next.state !== "connected" || (prev !== "connected" && prevGrace === null)) {
    clearLinkIdentity();
  }
  useMesh.setState({ connection: next, reconnectGrace: nextGrace });
  if (next.state !== "connected") {
    if (prev === "connected") clearHubFlights(next.state !== "reconnecting");
    if (next.state === "disconnected" && next.reason !== null) {
      notifyNav.clearNotificationTargetForEpoch(rpc.currentHubEpoch());
    }
    refreshLocalHub().catch(reportError);
    return;
  }
  const lastSeq = useMesh.getState().lastSeq;
  alertBatch.onConnected(useMesh.getState().hubId, next.latestSeq, prev !== "connected");
  // Hub 重建库导致服务端序号倒退时，清空旧时间线、会话缓存与瞬态并重置游标，防止新事件被旧 seq 拦截。
  const seqRolledBack = lastSeq > 0 && next.latestSeq < lastSeq;
  if (seqRolledBack) {
    void clearHubOfflineCache(useMesh.getState().hubId);
    invalidateLiveState(() => drainPendingBatch("discard"), {
      resetSessions: true,
      nextLastSeq: next.latestSeq,
    });
  } else {
    useMesh.setState({ lastSeq: Math.max(lastSeq, next.latestSeq) });
  }
  // 仅当断连已超出静默宽限期（用户已感知到重连提示）时才弹“已重连”轻提示，避免短闪断频繁刷屏。
  if (prev === "reconnecting" && prevGrace === null && lastSeq > 0 && next.latestSeq >= lastSeq) {
    const missed = Math.max(0, next.latestSeq - lastSeq);
    toast(missed > 0 ? `已重连，补齐 ${missed} 条事件` : "已重连", "check");
  }
  if (prev !== "connected" || seqRolledBack) {
    if (prev !== "connected") {
      // 仅在刚建立连接时用握手名与本 Link 身份初始化，避免每轮心跳覆盖改名后的状态；
      // 先清空断线前遗留的在途加载槽，防止旧套接字晚到报错反咬新连接或卡住 ensureLoaded。
      resetInFlightLoadingStates();
      clearLoadFailuresOnReconnect();
      applyHubName(useMesh.getState().hubId, next.server.name);
      useMesh.setState({ currentLink: next.link ?? null });
    }
    // 同 Hub 携带有效 since_seq 的闪断重连会由服务端增量补齐所有 session_updated / hub_invalidated，
    // 跳过已完成初始同步的大体积切片（如全量会话列表），大幅压低弱网重连流量突刺。
    const skipSynced = prev === "reconnecting" && !seqRolledBack && lastSeq > 0;
    void refreshHub(false, { skipSynced });
    const activeId = useMesh.getState().activeId;
    if (activeId && useMesh.getState().collabDirty[activeId]) {
      void refreshCollabIfDirty(activeId, rpc.currentHubEpoch());
    }
  } else if (isSessionsScopeSynced(rpc.currentHubEpoch())) {
    const epoch = rpc.currentHubEpoch();
    const opened = notifyNav.applyNotificationOnSessionsReady(
      useMesh.getState().hubId,
      epoch,
      rpc.isHubEpoch,
    );
    const activeId = opened ?? useMesh.getState().activeId;
    if (activeId && useMesh.getState().collabDirty[activeId]) {
      void refreshCollabIfDirty(activeId, epoch);
    }
  }
}

/** 桥接广播溢出导致漏帧时，仅处理归属当前 Hub 的漏帧事件：清过期通知、丢弃半截补齐缓冲、原地保旧画面并全量对账重拉。 */
function onStreamLagged(laggedHubId?: string) {
  const hubId = useMesh.getState().hubId;
  if (!hubId || (laggedHubId && laggedHubId !== hubId)) return;
  dismissNotifyToastsForHub(hubId);
  alertBatch.discardCatchup(hubId);
  markLiveStateStaleForRecovery(() => drainPendingBatch("discard"));
  void refreshHub(true);
}

// 连接模块持有通信桥单例，热更新替换会清空通信桥导致界面卡在假离线，开发模式下直接整页刷新。
if (import.meta.hot) {
  import.meta.hot.accept(() => window.location.reload());
}
