// 实时事件批次合入与重连会话列表恢复（与 store.ts 单向解耦，零运行时环依赖）。

import type { StoreApi } from "zustand";
import type { EventEnvelope } from "../protocol";
import {
  applyCollabTurnUpdated,
  dropRunningCollabDetails,
  isCollabChild,
  patchCollabOnSessionUpdated,
} from "./collabModel";
import { titleOf } from "../lib/format";
import { hasSettledTimelineCacheEvent } from "./offlineCacheCodec";
import { scheduleShellCacheWrite, scheduleTimelineCacheWrite } from "./offlineCache";
import { consumePendingSend, hasPendingSends } from "./pendingSends";
import { applyQueueHeldUpdates, isFreshQueueSeq, recordQueueSeq } from "./queueMeta";
import {
  applyContextWatermark,
  buildAlertTarget,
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
import type { Alert, Session } from "./types";
import { emitWorkspaceEvent, isEphemeralWorkspaceEvent } from "./workspaceEvents";

export interface DeferredPendingItem {
  text: string;
  imageCount: number;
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
  const currentHubId = store.getState().hubId;
  store.setState((s) => {
    const { sessions, droppedIds } = mergeRestoredSessions(s.sessions, list, listToken);
    const keepActive = s.activeId && sessions.some((x) => x.id === s.activeId);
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
    for (const id of [...droppedIds, ...contradictedIds]) {
      clearPendingTimeline(id);
      invalidatedIds.add(id);
      const pending = loadingBuffers.get(id);
      if (pending) pending.stale = true;
    }
    return {
      sessions,
      timelines,
      collabDirty,
      collabs,
      collabTurnEvents,
      queues,
      runStartedAt,
      sessionLoadErrors: {},
      sessionLoadGen: s.sessionLoadGen + 1,
      pendingVersion: s.pendingVersion + 1,
      activeId:
        keepActive || s.newChat
          ? s.activeId
          : (sessions.find((x) => !x.archived && !x.parent_id)?.id ?? null),
    };
  });
  for (const sid of invalidatedIds) invalidateSessionHydration(currentHubId, sid);
  const next = store.getState();
  if (next.hubId && next.sessions.length > 0) {
    scheduleShellCacheWrite(next.hubId, next.sessions, next.activeId);
  }
}

/** 把一批实时事件合并进仓库，返回其中值得提醒用户的动静。 */
export function runIngest(
  store: StoreApi<MeshState>,
  loadingBuffers: Map<string, LoadingBuffer>,
  isViewing: ViewingCheck,
  deferPendingConsume: (sid: string, item: DeferredPendingItem) => void,
  batch: EventEnvelope[],
): Alert[] {
  const alerts: Alert[] = [];
  if (batch.length === 0) return alerts;
  const regular: EventEnvelope[] = [];
  for (const env of batch) {
    if (isEphemeralWorkspaceEvent(env)) {
      emitWorkspaceEvent(env);
    } else {
      regular.push(env);
    }
  }
  if (regular.length === 0) return alerts;
  const activeHubId = store.getState().hubId;
  const consumedPending: Array<{ sid: string; text: string; imageCount: number }> = [];
  const heldUpdates: Array<{ sid: string; held: boolean }> = [];
  const settledTimelines: string[] = [];
  let sessionsChanged = false;
  for (const env of regular) {
    if (
      env.event.type === "session_updated" &&
      (env.event.session.status === "waiting_approval" || env.event.session.archived)
    ) {
      invalidateSessionHydration(activeHubId, env.event.session.id);
    }
  }
  store.setState((s) => {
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
      if (env.seq > 0) lastSeq = Math.max(lastSeq, env.seq);
      const ev = env.event;
      const sid = env.session_id;
      if (ev.type === "session_updated") {
        const prevSess = batchSessions.get(ev.session.id);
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
        if (ev.session.archived) {
          heldUpdates.push({ sid: ev.session.id, held: false });
          if (queues[ev.session.id]?.length) {
            const { [ev.session.id]: _cleared, ...restQueues } = queues;
            queues = restQueues;
          }
        }
      }
      if (ev.type === "collab_turn_updated") {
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
      if (ev.type === "user_message") {
        if (tl?.loaded) consumedPending.push({ sid, text: ev.text, imageCount: ev.images.length });
        else if (hasPendingSends(sid)) {
          deferPendingConsume(sid, { text: ev.text, imageCount: ev.images.length });
        }
      } else if (ev.type === "queue_updated") {
        if (isFreshQueueSeq(sid, env.seq)) {
          recordQueueSeq(sid, env.seq);
          queues = { ...queues, [sid]: ev.queue };
          heldUpdates.push({ sid, held: Boolean(ev.held && ev.queue.length > 0) });
        }
      } else if (ev.type === "context_updated") {
        const session = batchSessions.get(sid);
        if (session) batchSessions.upsert(applyContextWatermark(session, ev));
      } else if (ev.type === "turn_started") {
        if (!(tl?.loaded && env.seq > 0 && env.seq <= tl.lastSeq)) {
          runStartedAt = { ...runStartedAt, [sid]: env.ts };
        }
      } else if (ev.type === "turn_finished") {
        const { [sid]: _done, ...rest } = runStartedAt;
        runStartedAt = rest;
        pendingVersion += 1;
        if (
          !ev.interrupted &&
          !isCollabChild(batchSessions.sessions, collabs, sid, batchSessions.get) &&
          (!ev.ok ||
            (!ev.suppress_notify && !queues[sid]?.length && !batchSessions.hasBusyChild(sid)))
        ) {
          pushAlert(sid, ev.ok ? "done" : "failed", ev.error, { turnId: ev.turn_id });
        }
      } else if (ev.type === "approval_requested") {
        collabTurnEvents = dropRunningCollabDetails(collabs, collabTurnEvents, s.hubId, sid);
        pendingVersion += 1;
        pushAlert(sid, "approval", null, { requestId: ev.request.id });
      } else if (ev.type === "question_requested") {
        pendingVersion += 1;
        if (!ev.request.awaiting_parent) {
          pushAlert(sid, "question", null, { requestId: ev.request.id });
        }
      } else if (ev.type === "approval_resolved" || ev.type === "question_resolved") {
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
  for (const item of consumedPending) {
    consumePendingSend(item.sid, item.text, item.imageCount);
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
