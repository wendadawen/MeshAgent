// Hub 连接与同步管理：连接本 Link 保存的 Hub、自动配对、拉取会话与厂商设置、断线复查同机 Hub。

import type { ClientBridge, HubConnectionState, HubEntry } from "../bridge/interface";
import type { EventEnvelope, HubScope, ProviderKind } from "../protocol";
import { alertBatch } from "./alertBatch";
import { clearCollabRefreshes, refreshCollabIfDirty } from "./collabRefresh";
import { dispatchBack } from "./back";
import {
  awaitHubDisconnectBeforeConnect,
  buildConnectedStatePatch,
  clearHubState,
  createCatchupFlushController,
  invalidateLiveState,
  markLiveStateStaleForRecovery,
  reconcilePendingToastsOnReconnect,
  recoverActiveSessionOnResume,
  refreshAlertAway,
  resetInFlightLoadingStates,
  syncLagSeqWatermark,
  trackHubDisconnect,
} from "./connectionRecovery";
import { bindDesktopBrowser } from "./desktopBrowser";
import { dropHubDrafts, switchHubDrafts } from "./drafts";
import { reportError } from "./errors";
import { bindHubFocusSync } from "./focusSync";
import { NARROW_MEDIA_QUERY } from "../lib/format";
import {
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
import { clearDispatchedChildren } from "./ingest";
import { cancelAllCacheWrites, clearHubOfflineCache } from "./offlineCache";
import { usePrefs, bindSystemThemeSync } from "./prefs";
import { clearQuestionDraftsForHub } from "./questionDrafts";
import { clearQueueHeld } from "./queueMeta";
import { clearReconnectGrace, transitionReconnectGrace } from "./reconnectGrace";
import { clearReviewAnnotationsForHub } from "./reviewAnnotations";
import * as rpc from "./rpc";
import { clearSessionMergeState, onSessionsDropped } from "./sessionIndex";
import { ingest, loadingBuffers, resumeVisibleTimeline, toast, useMesh } from "./store";
import { invalidateAllHydrations } from "./timelineCache";
import { isStatusBusy } from "./types";
import { initUpdater, onUpdateEvent, stopUpdater } from "./updater";
import { emitWorkspaceEvent, isEphemeralWorkspaceEvent } from "./workspaceEvents";

const BATCH_MS = 16;
type BatchDrainMode = "flush" | "sync_only" | "discard";
let drainPendingBatch: (mode?: BatchDrainMode) => void = () => undefined;
let scheduleCatchupFlush: (hubId: string | null, epoch: number) => void = () => undefined;
let cancelCatchupFlush: () => void = () => undefined;
let activeStop: (() => void) | null = null;
let hubListSeq = 0;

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
} from "./rpc";
export const isWindowFullScreen = (): Promise<boolean> =>
  rpc.getBridge()?.isFullScreen?.() ?? Promise.resolve(false);
export const subscribeWindowFullScreen = (listener: (fullscreen: boolean) => void): (() => void) =>
  rpc.getBridge()?.onFullScreenChange?.(listener) ?? (() => undefined);

/** 切换/移除或同 Hub 重连时清理在途批次并递增代际号（同 Hub 重连先 sync_only 刷空尾部增量）。 */
function resetHubEpoch(drainMode: "discard" | "sync_only" = "discard") {
  cancelCatchupFlush();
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

/** 启动连接，返回停止函数（重复启动时自动回收上一次监听与定时器）。 */
export function startConnection(b: ClientBridge): () => void {
  activeStop?.();
  activeStop = null;
  hubListSeq += 1;
  rpc.setBridge(b);
  const gen = rpc.nextGeneration();
  resetHubEpoch();
  rpc.resetHubGens();
  loadingBuffers.clear();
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
  const catchupCtrl = createCatchupFlushController({
    isActive: (epoch) => rpc.isGeneration(gen) && rpc.isHubEpoch(epoch),
    getBridge: rpc.getBridge,
  });
  scheduleCatchupFlush = catchupCtrl.schedule;
  cancelCatchupFlush = catchupCtrl.cancel;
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
    dismissNotifyToastsForBatch(batchHubId, batch, alertBatch.getLastSeenSeq(batchHubId));
    announceAlerts(
      rpc.getBridge(),
      refreshAlertAway(alertBatch.processBatch(batchHubId, batch, ingest(batch))),
    );
    if (mode === "sync_only") return;
    if (alertBatch.hasPendingCatchup(batchHubId)) catchupCtrl.schedule(batchHubId, batchEpoch);
    else catchupCtrl.cancel();
    const opened = hasSessionUpdate
      ? notifyNav.applyNotificationOnSessionsUpdated(batchHubId, batchEpoch, rpc.isHubEpoch)
      : null;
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
    if (event.kind === "notification_clicked") return void handleNotificationClick(event.target);
    if (event.hubId !== useMesh.getState().hubId) return;
    if (event.kind === "state_changed") {
      if (pending.length > 0 && pendingHubId === event.hubId) drain("flush");
      return onConnection(event.connection);
    }
    if (event.kind === "envelope_batch") {
      if (!event.envelopes.length) return;
      if (!pending.length) {
        pendingHubId = event.hubId;
        pendingEpoch = rpc.currentHubEpoch();
      }
      for (const envelope of event.envelopes) pending.push(envelope);
      return drain();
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
  const offBrowser = bindDesktopBrowser(b);
  const narrow = window.matchMedia?.(NARROW_MEDIA_QUERY);
  narrow?.addEventListener?.("change", resumeVisibleTimeline);
  const offPrefs = bindNotifyPrefs(b);
  const offTheme = bindSystemThemeSync(b);
  const offActiveSession = bindActiveSessionSync(b);
  const offHubFocus = bindHubFocusSync(b, () => drain("flush"));
  const offNotifyToast = bindNotifyToastCleanup(b);
  const offDroppedCleanup = onSessionsDropped((_droppedHubId, droppedIds) => {
    const curActive = useMesh.getState().activeId;
    if ((!curActive || droppedIds.includes(curActive)) && usePrefs.getState().panelMaximized) {
      usePrefs.getState().set({ panelMaximized: false });
    }
  });
  const offResume = b.onHostResume(() => {
    if (!rpc.isGeneration(gen)) return;
    offHubFocus.onHostResume();
    resumeVisibleTimeline();
    const { hubId, connection } = useMesh.getState();
    if (!hubId) return;
    recoverActiveSessionOnResume();
    const wake = connection.state !== "disconnected" || connection.reason === null;
    if (wake) void b.connect(hubId).catch(() => undefined);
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
  let stopped = false;
  const stop = () => {
    if (stopped) return;
    stopped = true;
    if (activeStop === stop) activeStop = null;
    stopUpdater(b);
    offNotifyToast();
    offDroppedCleanup();
    offHubFocus();
    offActiveSession();
    offTheme();
    offPrefs();
    setNotifyToastNavigator(null);
    clearAllNotifyToasts();
    narrow?.removeEventListener?.("change", resumeVisibleTimeline);
    offBack();
    offBrowser();
    offResume();
    off();
    catchupCtrl.cancel();
    if (rpc.isGeneration(gen)) {
      cancelAllCacheWrites();
      clearReviewAnnotationsForHub(useMesh.getState().hubId);
      clearQueueHeld();
      hubListSeq += 1;
      rpc.nextGeneration();
      resetHubEpoch();
      drainPendingBatch = () => undefined;
      scheduleCatchupFlush = () => undefined;
      cancelCatchupFlush = () => undefined;
      notifyNav.resetNotificationTarget();
      alertBatch.reset();
    }
  };
  activeStop = stop;
  return stop;
}

async function refreshHubList(b: ClientBridge, gen: number): Promise<HubEntry[] | null> {
  const seq = (hubListSeq += 1);
  const hubs = await b.listHubs();
  if (!rpc.isGeneration(gen) || seq !== hubListSeq) return null;
  useMesh.setState({ hubs });
  return hubs;
}

async function bootstrap(b: ClientBridge, gen: number) {
  let resolvedNotify = false;
  try {
    await refreshLocalHub(gen).catch(() => undefined);
    if (!rpc.isGeneration(gen)) return;
    const listSeq = (hubListSeq += 1);
    let hubs = await b.listHubs();
    if (!rpc.isGeneration(gen) || listSeq !== hubListSeq) return;
    if (hubs.length === 0) {
      try {
        hubs = await localHub.adoptLocalHubWith(b);
      } catch (err) {
        if (rpc.isGeneration(gen)) reportError(err);
      }
    }
    if (!rpc.isGeneration(gen) || listSeq !== hubListSeq) return;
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
    cancelCatchupFlush();
    clearHubState(prevHubId, hubId, undefined, nextMeta);
  } else if (!prevHubId) {
    useMesh.setState((s) => ({ ...switchHubDrafts(s, null, hubId), ...nextMeta }));
  } else {
    resetInFlightLoadingStates();
    useMesh.setState(nextMeta);
  }
  if (!sameHub) void hydrateHubOffline(hubId, epoch);
  if (prevHubId && prevHubId !== hubId) {
    await trackHubDisconnect(prevHubId, () => b.disconnect(prevHubId).catch(() => {}));
    if (!rpc.isHubEpoch(epoch)) return;
  }
  let state: HubConnectionState;
  try {
    await awaitHubDisconnectBeforeConnect(hubId, async () => {
      if (!rpc.isHubEpoch(epoch)) return;
      await b.connect(hubId);
    });
    if (!rpc.isHubEpoch(epoch)) return;
    state = await b.getHubState(hubId);
    if (!rpc.isHubEpoch(epoch)) return;
  } catch (err) {
    if (!rpc.isHubEpoch(epoch)) return;
    alertBatch.discardCatchup(hubId);
    invalidateLinkScopes();
    useMesh.setState({
      connection: { state: "disconnected", reason: null },
      currentLink: null,
      links: [],
      externalMcps: [],
    });
    throw err;
  }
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
  const hubs = await refreshHubList(b, gen);
  if (!hubs) return entry;
  const currentHubId = useMesh.getState().hubId;
  if (!currentHubId || currentHubId === entry.hubId) await connectHub(entry.hubId);
  return entry;
}

export async function removeHub(hubId: string) {
  const b = rpc.requireBridge();
  const gen = rpc.currentGeneration();
  await b.removeHub(hubId);
  if (!rpc.isGeneration(gen)) return;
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
  await cacheCleared;
  if (!rpc.isGeneration(gen)) return;
  const hubs = await refreshHubList(b, gen);
  if (!hubs) return;
  if (hubs.length === 0) usePrefs.getState().set({ lastHubId: null });
  if (wasCurrent && rpc.isHubEpoch(epoch) && hubs[0]) await connectHub(hubs[0].hubId);
}

function onConnection(next: HubConnectionState) {
  const prevState = useMesh.getState();
  const prevConn = prevState.connection;
  const prev = prevConn.state;
  const epoch = rpc.currentHubEpoch();
  const { prevGrace, nextGrace } = transitionReconnectGrace(
    prevConn,
    next,
    () => rpc.isHubEpoch(epoch),
    clearLinkIdentity,
  );
  // 静默闪断宽限期内仅作废 links/mcps 同步标记（重连后必重新核验），保留界面身份避免设置页闪退与表单销毁；
  // 宽限期超时、重试升级或真正断连时立刻清空身份状态。
  const keepGraceIdentity = next.state === "reconnecting" && nextGrace !== null;
  const clearIdentity =
    !keepGraceIdentity &&
    (next.state !== "connected" || (prev !== "connected" && prevGrace === null));
  if (keepGraceIdentity || clearIdentity) invalidateLinkScopes();
  if (next.state !== "connected") {
    useMesh.setState({
      connection: next,
      reconnectGrace: nextGrace,
      ...(clearIdentity ? { currentLink: null, links: [], externalMcps: [] } : {}),
    });
    cancelCatchupFlush();
    if (prev === "connected") {
      clearHubFlights(next.state !== "reconnecting");
    } else if (next.state === "disconnected") {
      clearHubFlights(true);
    }
    if (next.state === "disconnected") {
      alertBatch.discardCatchup(prevState.hubId);
      if (next.reason !== null && notifyNav.isPermanentConnectError(next.reason.code)) {
        notifyNav.clearNotificationTargetForEpoch(epoch);
      }
    }
    refreshLocalHub().catch(reportError);
    return;
  }
  const lastSeq = prevState.lastSeq;
  const activeHubId = prevState.hubId;
  // Hub 重建库导致服务端序号倒退时，递增代际并清空旧时间线、会话缓存与瞬态，防止旧库在途 RPC 复活已删会话。
  const seqRolledBack = lastSeq > 0 && next.latestSeq < lastSeq;
  let activeEpoch = epoch;
  const connPatch = (s: ReturnType<typeof useMesh.getState>) =>
    buildConnectedStatePatch(s, {
      next,
      nextGrace,
      enteredConnected: prev !== "connected",
      clearIdentity,
      resetLastSeq: seqRolledBack,
    });
  if (seqRolledBack) {
    activeEpoch = resetHubEpoch("discard");
    clearDispatchedChildren();
    void clearHubOfflineCache(activeHubId);
    invalidateLiveState(() => drainPendingBatch("discard"), {
      hubId: activeHubId,
      resetSessions: true,
      nextLastSeq: next.latestSeq,
      extraPatch: connPatch,
    });
  } else {
    if (prev !== "connected") loadingBuffers.clear();
    useMesh.setState(connPatch);
  }
  alertBatch.onConnected(activeHubId, next.latestSeq, prev !== "connected");
  scheduleCatchupFlush(activeHubId, activeEpoch);
  // 仅当断连已超出静默宽限期（用户已感知到重连提示）时才弹“已重连”轻提示，避免短闪断频繁刷屏。
  if (prev === "reconnecting" && prevGrace === null && lastSeq > 0 && next.latestSeq >= lastSeq) {
    const missed = Math.max(0, next.latestSeq - lastSeq);
    toast(missed > 0 ? `已重连，补齐 ${missed} 条事件` : "已重连", "check");
  }
  if (prev !== "connected" || seqRolledBack) {
    // 静默闪断宽限期且无活跃/常驻会话时信任 since_seq 跳过全量切片；其余重连必须重拉 sessions 校准。
    const hasVolatileSession =
      prevState.sessions.some((s) => !s.archived && (isStatusBusy(s.status) || s.process_alive)) ||
      Object.values(prevState.collabs).some((list) =>
        list.some(
          (c) =>
            !c.archived && (isStatusBusy(c.status) || c.turns.some((t) => t.status === "running")),
        ),
      );
    const skipSynced =
      prev === "reconnecting" &&
      prevGrace !== null &&
      !seqRolledBack &&
      lastSeq > 0 &&
      !hasVolatileSession;
    void refreshHub(false, { skipSynced });
    if (prev === "reconnecting") reconcilePendingToastsOnReconnect(activeHubId, activeEpoch);
    const activeId = useMesh.getState().activeId;
    if (activeId && useMesh.getState().collabDirty[activeId]) {
      void refreshCollabIfDirty(activeId, activeEpoch);
    }
  } else if (isSessionsScopeSynced(activeEpoch)) {
    const opened = notifyNav.applyNotificationOnSessionsReady(
      useMesh.getState().hubId,
      activeEpoch,
      rpc.isHubEpoch,
    );
    const activeId = opened ?? useMesh.getState().activeId;
    if (activeId && useMesh.getState().collabDirty[activeId]) {
      void refreshCollabIfDirty(activeId, activeEpoch);
    }
  }
}

/** 桥接广播溢出导致漏帧时，仅处理归属当前 Hub 的漏帧事件：清过期通知、丢弃半截补齐缓冲、原地保旧画面并全量对账重拉。 */
function onStreamLagged(laggedHubId?: string) {
  const cur = useMesh.getState();
  const hubId = cur.hubId;
  if (!hubId || (laggedHubId && laggedHubId !== hubId)) return;
  const knownSeq = Math.max(
    cur.lastSeq,
    cur.connection.state === "connected" ? cur.connection.latestSeq : 0,
  );
  cancelCatchupFlush();
  dismissNotifyToastsForHub(hubId);
  clearDispatchedChildren();
  alertBatch.discardCatchup(hubId, false, knownSeq);
  markLiveStateStaleForRecovery(() => drainPendingBatch("discard"));
  syncLagSeqWatermark(hubId, rpc.currentHubEpoch());
  void refreshHub(true);
}

// 连接模块持有通信桥单例，热更新替换会清空通信桥导致界面卡在假离线，开发模式下直接整页刷新。
if (import.meta.hot) {
  import.meta.hot.accept(() => window.location.reload());
}
