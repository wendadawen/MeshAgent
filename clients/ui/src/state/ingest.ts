// 实时事件批次合入与重连会话列表恢复（与 store.ts 单向解耦，零运行时环依赖）。

import type { StoreApi } from "zustand";
import type { CollabChild, EventEnvelope } from "../protocol";
import {
  applyCollabTurnUpdated,
  dropRunningCollabDetails,
  isCollabChild,
  patchCollabOnSessionUpdated,
} from "./collabModel";
import { titleOf } from "../lib/format";
import { hasSettledTimelineCacheEvent } from "./offlineCacheCodec";
import { scheduleShellCacheWrite, scheduleTimelineCacheWrite } from "./offlineCache";
import { dropReceivedDraft } from "./drafts";
import { clearPendingSendsForSession, dropPendingSends, markSendReceived } from "./pendingSends";
import { clearQuestionDraftsForSession } from "./questionDrafts";
import {
  applyQueueHeldUpdates,
  clearQueueSession,
  isFreshQueueSeq,
  isQueueHeld,
  pruneQueueMeta,
  recordQueueSeq,
} from "./queueMeta";
import {
  applyContextWatermark,
  buildAlertTarget,
  emitSessionsDropped,
  mergeRestoredSessions,
  reconcileRestoredTimelines,
  recordLocalSessionCreated,
  SessionBatch,
} from "./sessionIndex";
import type { LoadingBuffer, MeshState } from "./store";
import {
  hasStreamBodyEvent,
  isSessionStreamWatched,
  shouldMarkUnwatchedStale,
} from "./streamWatch";
import {
  applyTimelineBatch,
  clearPendingTimeline,
  invalidateSessionHydration,
  pruneTimelines,
} from "./timelineCache";
import { isStatusBusy, type Alert, type QueuedMessage, type Session } from "./types";
import { emitWorkspaceEvent, isEphemeralWorkspaceEvent } from "./workspaceEvents";

/** 记录经 `queue_updated(held: true)` 进入搁置态的队列快照引用，随快照替换自动失效且零内存泄漏。 */
const heldQueues = new WeakSet<QueuedMessage[]>();
/** 记录父会话当前回合内新派发的直属子会话 ID（按 parentId 归属），避免独立运行的旧子会话永久静音父完成通知。 */
const dispatchedChildrenByParent = new Map<string, Set<string>>();
let trackedHubId: string | null = null;
let trackedLastSeq = 0;

function syncTurnCollabScope(hubId: string | null, lastSeq: number) {
  if (hubId !== trackedHubId || lastSeq < trackedLastSeq) {
    dispatchedChildrenByParent.clear();
  }
  trackedHubId = hubId;
  trackedLastSeq = lastSeq;
}

/** 漏帧恢复或服务端序号倒退时清空回合级派工记录，避免旧子会话持续静音父完成通知。 */
export function clearDispatchedChildren() {
  dispatchedChildrenByParent.clear();
}

function recordDispatchedChild(parentId: string, childId: string) {
  let set = dispatchedChildrenByParent.get(parentId);
  if (!set) {
    set = new Set();
    dispatchedChildrenByParent.set(parentId, set);
  }
  set.add(childId);
}

function clearDispatchedChild(parentId: string, childId: string) {
  const set = dispatchedChildrenByParent.get(parentId);
  if (!set) return;
  set.delete(childId);
  if (set.size === 0) dispatchedChildrenByParent.delete(parentId);
}

function hasBusyDispatchedChild(
  parentId: string,
  findSession: (id: string) => Session | undefined,
  collabs: Record<string, CollabChild[]>,
): boolean {
  const set = dispatchedChildrenByParent.get(parentId);
  if (!set || set.size === 0) return false;
  const collabList = collabs[parentId];
  for (const childId of set) {
    const child = findSession(childId);
    if (child?.archived) continue;
    if (child && isStatusBusy(child.status)) return true;
    const collab = collabList?.find((c) => c.child_id === childId);
    if (collab && !collab.archived && collab.turns.some((t) => t.status === "running")) {
      return true;
    }
  }
  return false;
}

/** 事件里带回的发送键：已开始的消息与仍在排队的消息都算送达。 */
export function sendKeysOf(events: readonly EventEnvelope[]): Set<string> {
  const keys = new Set<string>();
  for (const { event } of events) {
    if (event.type === "user_message" || event.type === "user_steered") {
      if (event.send_key) keys.add(event.send_key);
    } else if (event.type === "queue_updated") {
      for (const item of event.queue) if (item.send_key) keys.add(item.send_key);
    }
  }
  return keys;
}

/** 按发送键核销：收回回填的草稿；消息已经可见时撤下本地待发消息。 */
export function confirmSends(
  store: StoreApi<MeshState>,
  sid: string,
  keys: ReadonlySet<string>,
  visible: boolean,
) {
  if (keys.size === 0) return;
  for (const key of keys) markSendReceived(key);
  const unsent = store.getState().drafts[sid]?.unsent?.key;
  if (unsent && keys.has(unsent)) {
    store.setState((s) => dropReceivedDraft(s, s.hubId, sid, unsent));
  }
  if (visible) dropPendingSends(sid, keys);
}

type ViewingCheck = (
  s: Pick<MeshState, "activeId" | "mode" | "narrowView">,
  sid: string,
) => boolean;

/** 重连时合并会话列表：按 updated_at 保留较新元数据与在途新建会话，并清理已消失或状态矛盾会话。 */
export function runRestoreSessionList(
  store: StoreApi<MeshState>,
  loadingBuffers: Map<string, LoadingBuffer>,
  list: Session[],
  listToken?: number,
) {
  const invalidatedIds = new Set<string>();
  let droppedList: string[] = [];
  const currentHubId = store.getState().hubId;
  store.setState((s) => {
    const { sessions, droppedIds } = mergeRestoredSessions(s.sessions, list, listToken);
    droppedList = droppedIds;
    const droppedSet = new Set(droppedIds);
    const keepActive = Boolean(s.activeId && sessions.some((x) => x.id === s.activeId));
    const {
      timelines,
      collabDirty,
      collabs,
      collabTurnEvents,
      queues,
      runStartedAt,
      contradictedIds,
    } = reconcileRestoredTimelines(
      sessions,
      droppedIds,
      s.timelines,
      s.collabDirty,
      s.collabs,
      s.collabTurnEvents,
      s.queues,
      s.runStartedAt,
    );
    let drafts = s.drafts;
    let panels = s.panels;
    for (const id of droppedIds) {
      dispatchedChildrenByParent.delete(id);
      if (id in drafts) {
        if (drafts === s.drafts) drafts = { ...drafts };
        delete drafts[id];
      }
      if (id in panels) {
        if (panels === s.panels) panels = { ...panels };
        delete panels[id];
      }
    }
    for (const id of [...droppedIds, ...contradictedIds]) {
      clearPendingTimeline(id);
      invalidatedIds.add(id);
      const pending = loadingBuffers.get(id);
      if (pending) pending.stale = true;
    }
    const clearFileReq = Boolean(s.fileOpenRequest && droppedSet.has(s.fileOpenRequest.sessionId));
    const clearGitReq = Boolean(s.gitCommitRequest && droppedSet.has(s.gitCommitRequest.sessionId));
    const clearComposer = Boolean(s.composerInsert && droppedSet.has(s.composerInsert.sessionId));
    return {
      sessions,
      timelines,
      collabDirty,
      collabs,
      collabTurnEvents,
      queues,
      runStartedAt,
      drafts,
      panels,
      ...(clearFileReq ? { fileOpenRequest: null } : {}),
      ...(clearGitReq ? { gitCommitRequest: null } : {}),
      ...(clearComposer ? { composerInsert: null } : {}),
      sessionLoadErrors: {},
      sessionLoadGen: s.sessionLoadGen + 1,
      pendingVersion: s.pendingVersion + 1,
      activeId: keepActive
        ? s.activeId
        : s.newChat
          ? null
          : (sessions.find((x) => !x.archived && !x.parent_id)?.id ?? null),
    };
  });
  for (const id of droppedList) {
    clearPendingSendsForSession(id);
    clearQuestionDraftsForSession(currentHubId, id);
    clearQueueSession(id);
  }
  const keepSessionIds = new Set(store.getState().sessions.map((x) => x.id));
  pruneQueueMeta(keepSessionIds);
  for (const sid of invalidatedIds) invalidateSessionHydration(currentHubId, sid);
  emitSessionsDropped(currentHubId, droppedList);
  const next = store.getState();
  if (next.hubId && next.sessions.length > 0) {
    scheduleShellCacheWrite(next.hubId, next.sessions, next.activeId);
  }
}

/** 按后台任务变更的子会话集合标脏对应父会话的协作快照，返回本次标脏的父会话 ID 列表。 */
export function markParentsCollabDirty(
  store: StoreApi<MeshState>,
  sessionIds: Iterable<string>,
): string[] {
  const cur = store.getState();
  const dirtyParents: string[] = [];
  for (const sid of sessionIds) {
    const parentId = cur.sessions.find((x) => x.id === sid)?.parent_id;
    if (
      parentId &&
      !cur.collabDirty[parentId] &&
      !dirtyParents.includes(parentId) &&
      (parentId in cur.collabs || cur.activeId === parentId)
    ) {
      dirtyParents.push(parentId);
    }
  }
  if (dirtyParents.length > 0) {
    store.setState((s) => {
      const nextDirty = { ...s.collabDirty };
      for (const pid of dirtyParents) nextDirty[pid] = true;
      return { collabDirty: nextDirty };
    });
  }
  return dirtyParents;
}

/** 把一批实时事件合并进仓库，返回其中值得提醒用户的动静。 */
export function runIngest(
  store: StoreApi<MeshState>,
  loadingBuffers: Map<string, LoadingBuffer>,
  isViewing: ViewingCheck,
  batch: EventEnvelope[],
): Alert[] {
  const alerts: Alert[] = [];
  if (batch.length === 0) return alerts;
  const regular: EventEnvelope[] = [];
  const bgChangedSessions = new Set<string>();
  for (const env of batch) {
    if (isEphemeralWorkspaceEvent(env)) {
      emitWorkspaceEvent(env);
      if (env.session_id) bgChangedSessions.add(env.session_id);
    } else {
      regular.push(env);
    }
  }
  if (bgChangedSessions.size > 0) markParentsCollabDirty(store, bgChangedSessions);
  if (regular.length === 0) return alerts;
  const activeHubId = store.getState().hubId;
  const arrived = new Map<string, EventEnvelope[]>();
  const heldUpdates: Array<{ sid: string; held: boolean }> = [];
  const heldBySid = new Map<string, boolean>();
  const archivedIds = new Set<string>();
  const settledTimelines: string[] = [];
  let sessionsChanged = false;
  for (const env of regular) {
    if (
      env?.event?.type === "session_updated" &&
      env.event.session &&
      (env.event.session.status === "waiting_approval" || env.event.session.archived)
    ) {
      invalidateSessionHydration(activeHubId, env.event.session.id);
    }
  }
  store.setState((s) => {
    syncTurnCollabScope(s.hubId, s.lastSeq);
    const batchSessions = new SessionBatch(s.sessions);
    let {
      queues,
      runStartedAt,
      timelines,
      collabs,
      collabDirty,
      collabTurnEvents,
      lastSeq,
      pendingVersion,
      sessionLoadGen,
    } = s;
    const bySession = new Map<string, EventEnvelope[]>();
    const loadingBySession = new Map<string, EventEnvelope[]>();
    const pushAlert = (
      sid: string,
      kind: Alert["kind"],
      error: Alert["error"],
      ids: { turnId?: string; requestId?: string },
    ) => {
      alerts.push({
        title: titleOf(batchSessions.get(sid)),
        kind,
        error,
        away: !isViewing(s, sid),
        target: buildAlertTarget(s.hubId, sid, kind, ids),
      });
    };
    for (const env of regular) {
      if (!env?.event) continue;
      if (env.seq > 0) lastSeq = Math.max(lastSeq, env.seq);
      const ev = env.event;
      const sid = env.session_id;
      if (ev.type === "session_updated") {
        if (!ev.session) continue;
        const prevSess = batchSessions.get(ev.session.id);
        const isStaleUpdate = prevSess !== undefined && prevSess.updated_at > ev.session.updated_at;
        if (batchSessions.upsert(ev.session)) {
          recordLocalSessionCreated(ev.session.id);
        }
        const patched = patchCollabOnSessionUpdated(
          collabs,
          timelines,
          ev.session,
          s.hubId,
          collabTurnEvents,
          prevSess?.updated_at,
        );
        collabs = patched.collabs;
        collabTurnEvents = patched.collabTurnEvents;
        if (patched.markDirty) {
          collabDirty = { ...collabDirty, [patched.markDirty]: true };
        }
        if (ev.session.archived && !isStaleUpdate) {
          archivedIds.add(ev.session.id);
          heldBySid.set(ev.session.id, false);
          heldUpdates.push({ sid: ev.session.id, held: false });
          dispatchedChildrenByParent.delete(ev.session.id);
          if (ev.session.parent_id) clearDispatchedChild(ev.session.parent_id, ev.session.id);
          if (queues[ev.session.id]?.length) {
            if (queues === s.queues) queues = { ...queues };
            delete queues[ev.session.id];
          }
        } else if (!ev.session.archived && !isStaleUpdate) {
          archivedIds.delete(ev.session.id);
          if (ev.session.parent_id) {
            const wasBusy = Boolean(
              prevSess && !prevSess.archived && isStatusBusy(prevSess.status),
            );
            if (!wasBusy && ev.session.status === "running") {
              recordDispatchedChild(ev.session.parent_id, ev.session.id);
            } else if (!isStatusBusy(ev.session.status)) {
              clearDispatchedChild(ev.session.parent_id, ev.session.id);
            }
          }
        }
      }
      if (ev.type === "collab_turn_updated") {
        if (!ev.turn) continue;
        if (sid) loadingBuffers.get(sid)?.events.push(env);
        const updated = applyCollabTurnUpdated(
          {
            hubId: s.hubId,
            sessions: batchSessions.sessions,
            collabs,
            collabDirty,
            collabTurnEvents,
            findSession: batchSessions.get,
          },
          sid,
          ev.turn,
        );
        collabs = updated.collabs;
        collabDirty = updated.collabDirty;
        collabTurnEvents = updated.collabTurnEvents;
        const { parent_id: parentId, child_id: childId, turn_id: turnId, status } = ev.turn;
        if (parentId && childId) {
          const mergedChild = collabs[parentId]?.find((c) => c.child_id === childId);
          if (status === "running") {
            const mergedTurn = mergedChild?.turns.find((t) => t.turn_id === turnId);
            if (!mergedTurn || mergedTurn.status === "running") {
              recordDispatchedChild(parentId, childId);
            }
          } else if (!mergedChild || !mergedChild.turns.some((t) => t.status === "running")) {
            clearDispatchedChild(parentId, childId);
          }
        }
        continue;
      }
      if (!sid) continue;
      const loadingBuf = loadingBuffers.get(sid);
      if (loadingBuf) {
        loadingBuf.events.push(env);
        const list = loadingBySession.get(sid);
        if (list) list.push(env);
        else loadingBySession.set(sid, [env]);
      }
      const tl = timelines[sid];
      if (tl?.loaded) {
        const pending = bySession.get(sid);
        if (pending) pending.push(env);
        else bySession.set(sid, [env]);
      }
      if (ev.type === "user_message" || ev.type === "user_steered" || ev.type === "queue_updated") {
        const list = arrived.get(sid);
        if (list) list.push(env);
        else arrived.set(sid, [env]);
      }
      if (ev.type === "queue_updated") {
        if (batchSessions.get(sid)?.archived) continue;
        if (isFreshQueueSeq(sid, env.seq)) {
          recordQueueSeq(sid, env.seq);
          const qItems = ev.queue ?? [];
          const isHeld = Boolean(ev.held && qItems.length > 0);
          if (isHeld) heldQueues.add(qItems);
          else heldQueues.delete(qItems);
          if (queues === s.queues) queues = { ...queues };
          queues[sid] = qItems;
          heldBySid.set(sid, isHeld);
          heldUpdates.push({ sid, held: isHeld });
        }
      } else if (ev.type === "context_updated") {
        const session = batchSessions.get(sid);
        if (session) batchSessions.upsert(applyContextWatermark(session, ev));
      } else if (ev.type === "turn_started") {
        if (!(tl?.loaded && env.seq > 0 && env.seq <= tl.lastSeq)) {
          if (runStartedAt === s.runStartedAt) runStartedAt = { ...runStartedAt };
          runStartedAt[sid] = env.ts;
          // 新回合开始时清空上一轮协作派发记录，确保独立运行的旧子会话不会静默本轮完成通知。
          dispatchedChildrenByParent.delete(sid);
        }
      } else if (ev.type === "turn_finished") {
        if (tl?.loaded && env.seq > 0 && env.seq <= tl.lastSeq) continue;
        if (sid in runStartedAt) {
          if (runStartedAt === s.runStartedAt) runStartedAt = { ...runStartedAt };
          delete runStartedAt[sid];
        }
        pendingVersion += 1;
        const queue = queues[sid];
        const latestHeld = heldBySid.get(sid);
        const queueIsHeld =
          latestHeld !== undefined
            ? latestHeld
            : Boolean(queue && heldQueues.has(queue)) || isQueueHeld(sid);
        const hasActiveQueue = Boolean(queue && queue.length > 0 && !queueIsHeld);
        const waitingDispatchedCollab = hasBusyDispatchedChild(sid, batchSessions.get, collabs);
        dispatchedChildrenByParent.delete(sid);
        if (
          !ev.interrupted &&
          !isCollabChild(batchSessions.sessions, collabs, sid, batchSessions.get) &&
          (!ev.ok || (!ev.suppress_notify && !hasActiveQueue && !waitingDispatchedCollab))
        ) {
          pushAlert(sid, ev.ok ? "done" : "failed", ev.error, { turnId: ev.turn_id });
        }
      } else if (ev.type === "approval_requested") {
        if (!ev.request) continue;
        collabTurnEvents = dropRunningCollabDetails(collabs, collabTurnEvents, s.hubId, sid);
        pendingVersion += 1;
        pushAlert(sid, "approval", null, { requestId: ev.request.id });
      } else if (ev.type === "question_requested") {
        if (!ev.request) continue;
        pendingVersion += 1;
        if (!ev.request.awaiting_parent) {
          pushAlert(sid, "question", null, { requestId: ev.request.id });
        }
      } else if (
        ev.type === "answer_pending" ||
        ev.type === "approval_resolved" ||
        ev.type === "question_resolved"
      ) {
        if (ev.type === "approval_resolved") {
          collabTurnEvents = dropRunningCollabDetails(collabs, collabTurnEvents, s.hubId, sid);
        }
        pendingVersion += 1;
      } else if (ev.type === "request_escalated") {
        pendingVersion += 1;
        pushAlert(sid, "question", null, { requestId: ev.request_id });
      }
    }
    // 按单会话整批判断 loadingBuf 是否收到过滤残缺回合，避免把同批含正文与 turn_finished 拆成单条误标 stale。
    for (const [id, events] of loadingBySession) {
      const buf = loadingBuffers.get(id);
      if (buf && shouldMarkUnwatchedStale(id, events)) buf.stale = true;
    }
    let invalidatedAny = false;
    for (const [id, events] of bySession) {
      const tl = timelines[id];
      if (!tl) continue;
      if (shouldMarkUnwatchedStale(id, events)) {
        clearPendingTimeline(id);
        if (timelines === s.timelines) timelines = { ...timelines };
        timelines[id] = { ...tl, loaded: false, loadingMore: false };
        invalidatedAny = true;
        continue;
      }
      const next = applyTimelineBatch(id, tl, events, isViewing(s, id));
      if (next === tl) continue;
      if (timelines === s.timelines) timelines = { ...timelines };
      timelines[id] = next;
      if (tl.loaded && !next.loaded) invalidatedAny = true;
      else if (
        next.loaded &&
        (isSessionStreamWatched(id) || hasStreamBodyEvent(events)) &&
        hasSettledTimelineCacheEvent(events)
      ) {
        settledTimelines.push(id);
      }
    }
    if (invalidatedAny) sessionLoadGen += 1;
    if (bySession.size) timelines = pruneTimelines(timelines, s.activeId);
    trackedLastSeq = lastSeq;
    const sessions = batchSessions.finish();
    sessionsChanged = sessions !== s.sessions;
    const patch = {
      sessions,
      queues,
      runStartedAt,
      timelines,
      collabs,
      collabDirty,
      collabTurnEvents,
      lastSeq,
      pendingVersion,
      sessionLoadGen,
    };
    const changed = (Object.keys(patch) as (keyof typeof patch)[]).some((k) => patch[k] !== s[k]);
    return changed ? patch : s;
  });
  applyQueueHeldUpdates(heldUpdates);
  for (const sid of archivedIds) clearQueueSession(sid);
  for (const [sid, events] of arrived) {
    // 历史未加载时消息还看不见，待发消息留到 ensureLoaded 核销；排队栏不依赖历史。
    const queued = events.filter((env) => env.event.type === "queue_updated");
    confirmSends(store, sid, sendKeysOf(queued), true);
    confirmSends(store, sid, sendKeysOf(events), Boolean(store.getState().timelines[sid]?.loaded));
  }
  const after = store.getState();
  if (after.hubId && after.hubId === activeHubId) {
    if (sessionsChanged && after.sessions.length > 0) {
      scheduleShellCacheWrite(after.hubId, after.sessions, after.activeId);
    }
    for (const sid of settledTimelines) {
      const tl = after.timelines[sid];
      if (tl?.loaded) scheduleTimelineCacheWrite(after.hubId, sid, tl);
    }
  }
  return alerts;
}
