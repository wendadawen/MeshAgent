// 连接周期内的时间线与实时态恢复辅助（切 Hub、重连恢复、漏帧降级与序号回退重置）。

import type { ClientBridge, HubConnectionState } from "../bridge/interface";
import { alertBatch } from "./alertBatch";
import { nextCollabTurnReqId, type CollabTurnEventsState } from "./collabModel";
import { clearCollabRefreshes } from "./collabRefresh";
import { dropHubDrafts, switchHubDrafts } from "./drafts";
import { clearHubFlights } from "./hubSync";
import { clearAllPendingModels } from "./modelSwitch";
import * as notifyNav from "./notificationTarget";
import { announceAlerts } from "./notify";
import {
  dismissNotifyToastsForHub,
  hasPendingDecisionNotifyToasts,
  reconcileNotifyToastsForPending,
  rememberDeferredRequest,
  snapshotPendingDecisionToasts,
} from "./notifyToast";
import * as localHub from "./localHub";
import * as rpc from "./rpc";
import { cancelHubCacheWrites } from "./offlineCache";
import { clearAllPendingSends } from "./pendingSends";
import { clearQuestionDraftsForHub } from "./questionDrafts";
import { clearQueueHeld } from "./queueMeta";
import { clearSessionMergeState } from "./sessionIndex";
import {
  createEmptyHubState,
  EMPTY_LIVE_STATE,
  isViewingSession,
  loadingBuffers,
  useMesh,
  type MeshState,
  type ReconnectGrace,
} from "./store";
import { forgetTimelines } from "./timelineCache";
import { resetComposerInserts } from "./ui";
import type { Alert, Timeline } from "./types";

const CATCHUP_QUIET_MS = 1200;

/** 弹出补齐或实时通知前按最新前台直视状态重算 away，避免用户已切入/切离会话后语义错位。 */
export function refreshAlertAway(alerts: Alert[]): Alert[] {
  if (alerts.length === 0) return alerts;
  const s = useMesh.getState();
  return alerts.map((alert) => {
    const sid = alert.target?.sessionId;
    return sid ? { ...alert, away: !isViewingSession(s, sid) } : alert;
  });
}

/** 补齐静默收敛器：末条事件被 StreamFilter 跳过导致 seq 未达 catchupUntil 时，静默期满仅刷出未决决策并保持补齐水位防护。 */
export function createCatchupFlushController(opts: {
  isActive: (epoch: number) => boolean;
  getBridge: () => ClientBridge | null;
}) {
  let timer = 0;
  const cancel = () => {
    if (timer) {
      window.clearTimeout(timer);
      timer = 0;
    }
  };
  const schedule = (hubId: string | null, epoch: number) => {
    cancel();
    if (!hubId || !alertBatch.hasPendingCatchup(hubId)) return;
    timer = window.setTimeout(() => {
      timer = 0;
      if (!opts.isActive(epoch)) return;
      const cur = useMesh.getState();
      if (cur.hubId !== hubId || cur.connection.state !== "connected") return;
      const flushed = alertBatch.flushCatchup(hubId);
      if (flushed.length > 0) announceAlerts(opts.getBridge(), refreshAlertAway(flushed));
    }, CATCHUP_QUIET_MS);
  };
  return { schedule, cancel };
}

/** 宿主回到前台时若当前活跃会话未加载或残留后台期失败态，立刻清错并递增加载代际触发恢复拉取。 */
export function recoverActiveSessionOnResume() {
  const { connection, activeId, timelines, sessionLoadErrors } = useMesh.getState();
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
}

function mapTimelines(
  source: Record<string, Timeline>,
  update: (tl: Timeline) => Timeline | null,
): Record<string, Timeline> | null {
  let changed = false;
  const next: Record<string, Timeline> = {};
  for (const [id, tl] of Object.entries(source)) {
    const updated = update(tl);
    if (updated) {
      changed = true;
      next[id] = updated;
    } else {
      next[id] = tl;
    }
  }
  return changed ? next : null;
}

function clearInFlightLoadingPatch(s: MeshState): Partial<MeshState> {
  const timelines = mapTimelines(s.timelines, (tl) =>
    tl.loadingMore || tl.loadEarlierFailed
      ? { ...tl, loadingMore: false, loadEarlierFailed: false }
      : null,
  );
  let collabChanged = false;
  const collabTurnEvents: Record<string, CollabTurnEventsState> = {};
  for (const [key, item] of Object.entries(s.collabTurnEvents)) {
    if (item.loading) {
      collabChanged = true;
      // 递增 reqId 使断连/切代际前的慢回包无法覆写协作过程事件并错误标记 loaded: true。
      collabTurnEvents[key] = { ...item, loading: false, reqId: nextCollabTurnReqId() };
    } else {
      collabTurnEvents[key] = item;
    }
  }
  return {
    ...(timelines ? { timelines } : {}),
    ...(collabChanged ? { collabTurnEvents } : {}),
  };
}

/** 同 Hub 递增 epoch 时复位所有在途分页与协作事件加载态，避免旧请求因代际过期永久卡死。 */
export function resetInFlightLoadingStates() {
  loadingBuffers.clear();
  useMesh.setState((s) => {
    const patch = clearInFlightLoadingPatch(s);
    return Object.keys(patch).length > 0 ? patch : s;
  });
}

/** 将建连/心跳后的连接态、游标、加载复位与握手元信息合并为单次状态补丁，减少订阅者重复重渲染。 */
export function buildConnectedStatePatch(
  s: MeshState,
  opts: {
    next: Extract<HubConnectionState, { state: "connected" }>;
    nextGrace: ReconnectGrace | null;
    enteredConnected: boolean;
    clearIdentity: boolean;
    resetLastSeq?: boolean;
  },
): Partial<MeshState> {
  const patch: Partial<MeshState> = {
    connection: opts.next,
    reconnectGrace: opts.nextGrace,
    lastSeq: opts.resetLastSeq ? opts.next.latestSeq : Math.max(s.lastSeq, opts.next.latestSeq),
  };
  if (opts.clearIdentity) {
    patch.currentLink = null;
    patch.links = [];
    patch.externalMcps = [];
  }
  if (opts.enteredConnected) {
    if (!opts.resetLastSeq) Object.assign(patch, clearInFlightLoadingPatch(s));
    patch.sessionLoadErrors = {};
    patch.sessionLoadGen = s.sessionLoadGen + 1;
    patch.currentLink = opts.next.link ?? null;
    const cleanName = opts.next.server.name.trim();
    if (cleanName) {
      if (s.hubName !== cleanName) patch.hubName = cleanName;
      if (s.hubId && s.hubs.some((item) => item.hubId === s.hubId && item.name !== cleanName)) {
        patch.hubs = s.hubs.map((item) =>
          item.hubId === s.hubId ? { ...item, name: cleanName } : item,
        );
      }
    }
  }
  return patch;
}

/** 漏帧恢复时原地保留旧画面（禁止闪白清空），仅使加载态失效并复位队列/计时/协作在途请求，待后台静默重拉后原子替换。 */
export function markLiveStateStaleForRecovery(discardPendingBatch: () => void) {
  discardPendingBatch();
  clearCollabRefreshes();
  loadingBuffers.clear();
  forgetTimelines();
  clearQueueHeld();
  useMesh.setState((s) => {
    const timelines = mapTimelines(s.timelines, (tl) => ({
      ...tl,
      loaded: false,
      loadingMore: false,
      loadEarlierFailed: false,
    }));
    const collabDirty = { ...s.collabDirty };
    for (const parentId of Object.keys(s.collabs)) {
      if (s.timelines[parentId]) collabDirty[parentId] = true;
    }
    let collabEventsChanged = false;
    const collabTurnEvents: Record<string, CollabTurnEventsState> = {};
    for (const [key, item] of Object.entries(s.collabTurnEvents)) {
      if (item.loading || item.loaded || !item.stale) {
        collabEventsChanged = true;
        collabTurnEvents[key] = {
          ...item,
          loading: false,
          loaded: false,
          stale: item.events.length > 0,
          reqId: nextCollabTurnReqId(),
        };
      } else {
        collabTurnEvents[key] = item;
      }
    }
    return {
      ...(timelines ? { timelines } : {}),
      ...(collabEventsChanged ? { collabTurnEvents } : {}),
      queues: {},
      runStartedAt: {},
      collabDirty,
      sessionLoadErrors: {},
      sessionLoadGen: s.sessionLoadGen + 1,
    };
  });
}

/** 当事件流游标不可信（服务端序号倒退）时，统一清空实时时间线并触发重拉；重置会话时同步复位面板、通知、草稿与在途状态。 */
export function invalidateLiveState(
  discardPendingBatch: () => void,
  options: {
    hubId?: string | null;
    resetSessions?: boolean;
    nextLastSeq?: number;
    extraPatch?: (s: MeshState) => Partial<MeshState>;
  } = {},
) {
  discardPendingBatch();
  clearCollabRefreshes();
  if (options.resetSessions) {
    clearHubFlights();
    clearAllPendingSends();
    clearAllPendingModels();
    clearSessionMergeState();
    const targetHub = options.hubId ?? useMesh.getState().hubId;
    notifyNav.clearNotificationTarget(targetHub ?? undefined);
    dismissNotifyToastsForHub(targetHub);
    clearQuestionDraftsForHub(targetHub);
  }
  loadingBuffers.clear();
  forgetTimelines();
  clearQueueHeld();
  if (options.resetSessions) resetComposerInserts();
  useMesh.setState((s) => {
    const targetHub = options.hubId ?? s.hubId;
    return {
      ...EMPTY_LIVE_STATE,
      sessionLoadGen: s.sessionLoadGen + 1,
      ...(options.resetSessions
        ? {
            sessions: [],
            activeId: null,
            panels: {},
            fileOpenRequest: null,
            gitCommitRequest: null,
            composerInsert: null,
            notificationTarget: null,
            drafts: {},
            newChat: null,
            hubDrafts: targetHub ? dropHubDrafts(s.hubDrafts, targetHub) : s.hubDrafts,
            toasts: s.toasts.filter((t) => t.tone !== "error" && !t.detail),
            narrowView: s.narrowView === "panel" ? "list" : s.narrowView,
          }
        : {}),
      ...(options.nextLastSeq !== undefined ? { lastSeq: options.nextLastSeq } : {}),
      ...(options.extraPatch ? options.extraPatch(s) : {}),
    };
  });
}

/** 原子清空归属当前 Hub 的状态切片并同步落定目标连接元信息（切离主机时保留按 Hub 隔离的内存草稿）。 */
export function clearHubState(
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
  clearSessionMergeState();
  clearQueueHeld();
  resetComposerInserts();
  if (prevHubId) {
    alertBatch.leaveHub(prevHubId);
    cancelHubCacheWrites(prevHubId);
    dismissNotifyToastsForHub(prevHubId);
  }
  useMesh.setState((s) => ({
    ...createEmptyHubState(),
    mcpsSyncedRev: s.mcpsSyncedRev + 1,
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

/** 重连后若仍存在活跃审批/提问通知 Toast，发起前锁存实例快照再向 `list_pending` 对账，不误撤在途新 Toast。 */
export function reconcilePendingToastsOnReconnect(hubId: string | null, epoch: number) {
  if (!hubId || !hasPendingDecisionNotifyToasts(hubId)) return;
  const snapshot = snapshotPendingDecisionToasts(hubId);
  if (snapshot.size === 0) return;
  void rpc
    .invoke({ type: "list_pending" })
    .then((reply) => {
      if (!rpc.isHubEpoch(epoch) || useMesh.getState().hubId !== hubId || reply.type !== "pending")
        return;
      const live = new Set<string>();
      for (const a of reply.approvals) live.add(`${a.session_id}\0${a.id}`);
      for (const q of reply.questions) {
        live.add(`${q.session_id}\0${q.id}`);
        if (q.deferred) rememberDeferredRequest(hubId, q.session_id, q.id);
      }
      reconcileNotifyToastsForPending(hubId, live, snapshot);
    })
    .catch(() => undefined);
}

/** 漏帧时同步查询服务端最新 `latestSeq`，推进水位前先刷空 16ms 待发队列以免吞掉在途新提醒。 */
export function syncLagSeqWatermark(hubId: string, epoch: number, flushPending?: () => void) {
  void rpc
    .getBridge()
    ?.getHubState(hubId)
    .then((st) => {
      if (!rpc.isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) return;
      if (st.state === "connected" && st.latestSeq > 0) {
        flushPending?.();
        alertBatch.advanceLastSeenSeq(hubId, st.latestSeq);
        useMesh.setState((s) => (st.latestSeq > s.lastSeq ? { lastSeq: st.latestSeq } : s));
      }
    })
    .catch(() => undefined);
}

const LOCAL_HUB_REFRESH_COOLDOWN_MS = 1000;

/** 按 Hub 维护单调递增的 state_changed 序号，用于丢弃晚到的旧 getHubState 快照。 */
export function createStateChangedTracker() {
  const seqByHub = new Map<string, number>();
  return {
    get: (hubId: string) => seqByHub.get(hubId) ?? 0,
    bump: (hubId: string | null | undefined) => {
      if (hubId) seqByHub.set(hubId, (seqByHub.get(hubId) ?? 0) + 1);
    },
    clear: () => seqByHub.clear(),
  };
}

/** 建连成功时去重防抖刷新本机 Hub 状态（首连立即执行，震荡期合并为单次尾缘补刷）。 */
export function createLocalHubRefreshScheduler(isGen: (gen: number) => boolean) {
  let inFlight: Promise<void> | null = null;
  let pendingGen: number | null = null;
  let lastStartedAt = 0;
  let timer = 0;
  let token = 0;
  const run = (gen: number) => {
    if (!isGen(gen)) return;
    if (inFlight) {
      pendingGen = gen;
      return;
    }
    const elapsed = Date.now() - lastStartedAt;
    if (lastStartedAt > 0 && elapsed < LOCAL_HUB_REFRESH_COOLDOWN_MS) {
      pendingGen = gen;
      if (!timer) {
        timer = window.setTimeout(() => {
          timer = 0;
          const nextGen = pendingGen;
          pendingGen = null;
          if (nextGen !== null) run(nextGen);
        }, LOCAL_HUB_REFRESH_COOLDOWN_MS - elapsed);
      }
      return;
    }
    const myToken = (token += 1);
    lastStartedAt = Date.now();
    inFlight = localHub
      .refreshLocalHubStatus(rpc.getBridge(), () => isGen(gen))
      .finally(() => {
        if (token !== myToken) return;
        inFlight = null;
        const nextGen = pendingGen;
        pendingGen = null;
        if (nextGen !== null && isGen(nextGen)) run(nextGen);
      });
  };
  const reset = () => {
    token += 1;
    inFlight = null;
    lastStartedAt = 0;
    pendingGen = null;
    if (timer) {
      window.clearTimeout(timer);
      timer = 0;
    }
  };
  return { schedule: run, cancel: reset };
}

/** 漏帧恢复协调：优先以事件自带 latestSeq 立即密封水位并抬高游标，缺失时回查并在推进前刷空 pending。 */
export function applyStreamLaggedRecovery(
  laggedHubId: string | undefined,
  latestSeq: number | undefined,
  hooks: {
    cancelCatchup: () => void;
    clearDispatched: () => void;
    drain: (mode: "flush" | "discard") => void;
    refresh: () => void;
  },
) {
  const cur = useMesh.getState();
  const hubId = cur.hubId;
  if (!hubId || (laggedHubId && laggedHubId !== hubId)) return;
  const eventSeq =
    typeof latestSeq === "number" && Number.isFinite(latestSeq) && latestSeq > 0 ? latestSeq : 0;
  const knownSeq = Math.max(
    cur.lastSeq,
    cur.connection.state === "connected" ? cur.connection.latestSeq : 0,
    eventSeq,
  );
  hooks.cancelCatchup();
  dismissNotifyToastsForHub(hubId);
  hooks.clearDispatched();
  alertBatch.discardCatchup(hubId, false, knownSeq);
  markLiveStateStaleForRecovery(() => hooks.drain("discard"));
  if (eventSeq > cur.lastSeq) {
    useMesh.setState((s) => (eventSeq > s.lastSeq ? { lastSeq: eventSeq } : s));
  } else if (eventSeq === 0) {
    syncLagSeqWatermark(hubId, rpc.currentHubEpoch(), () => hooks.drain("flush"));
  }
  hooks.refresh();
}

const pendingDisconnects = new Map<string, Promise<void>>();

/** 记录针对指定 Hub 的断开任务，供随后同 Hub 的 connect 严格等待其完成（防 A→B→A 乱序覆盖），同时不阻塞其他 Hub 切离。 */
export function trackHubDisconnect(hubId: string, op: () => Promise<void>): Promise<void> {
  const prev = pendingDisconnects.get(hubId);
  const run = prev ? prev.then(op, op) : op();
  const tail = run.then(
    () => undefined,
    () => undefined,
  );
  pendingDisconnects.set(hubId, tail);
  void tail.finally(() => {
    if (pendingDisconnects.get(hubId) === tail) pendingDisconnects.delete(hubId);
  });
  return run;
}

/** 若该 Hub 存在尚未完成的断开请求则等待其落位后再执行建连；无在途断开时同步启动，避免多余微任务延迟。 */
export function awaitHubDisconnectBeforeConnect(
  hubId: string,
  op: () => Promise<void>,
): Promise<void> {
  const pending = pendingDisconnects.get(hubId);
  return pending ? pending.then(op, op) : op();
}
