// 会话历史加载与向前翻页：按单次请求缓冲身份与 Hub 代际号隔离过期回包，按序回放加载期事件。

import type { EventEnvelope } from "../protocol";
import { applyCollabTurnUpdated, mergeCollabSnapshot } from "./collaboration";
import { currentHubEpoch, invoke, isHubEpoch } from "./connection";
import { reportError } from "./errors";
import { loadingBuffers, useMesh } from "./store";
import {
  EMPTY_TIMELINE,
  foldEvents,
  prependOlderEvents,
  reconcilePending,
  seedSessionStats,
} from "./timeline";
import type { Timeline } from "./types";

const MAX_CACHED_TIMELINES = 24;

function pruneTimelines(
  timelines: Record<string, Timeline>,
  keepIds: readonly (string | null | undefined)[],
): Record<string, Timeline> {
  const keys = Object.keys(timelines);
  if (keys.length <= MAX_CACHED_TIMELINES) return timelines;
  const keep = new Set(keepIds.filter((id): id is string => Boolean(id)));
  const next: Record<string, Timeline> = { ...timelines };
  let excess = keys.length - MAX_CACHED_TIMELINES;
  for (const key of keys) {
    if (excess <= 0) break;
    if (keep.has(key)) continue;
    delete next[key];
    excess -= 1;
  }
  return next;
}

/** 首次打开会话时拉取最新一段历史；加载期间到达的实时事件先缓存再按序补上。 */
export async function ensureLoaded(sessionId: string) {
  const epoch = currentHubEpoch();
  const s0 = useMesh.getState();
  if (!s0.hubId || s0.timelines[sessionId]?.loaded || loadingBuffers.has(sessionId)) return;
  const buffer: EventEnvelope[] = [];
  loadingBuffers.set(sessionId, buffer);
  try {
    const detail = await invoke({
      type: "get_session",
      session_id: sessionId,
      before_seq: null,
      limit: null,
    });
    if (
      !isHubEpoch(epoch) ||
      loadingBuffers.get(sessionId) !== buffer ||
      detail.type !== "session_detail"
    )
      return;
    const base = seedSessionStats(foldEvents(detail.events, EMPTY_TIMELINE), detail.stats);
    const detailSeq = Math.max(base.lastSeq, detail.stats?.as_of_seq ?? 0);
    const reconciled = reconcilePending(base, detail.pending_approvals, detail.pending_questions);
    const folded = foldEvents(
      buffer.filter((e) => e.event.type !== "collab_turn_updated"),
      reconciled,
    );
    let latestSession = detail.session;
    let latestQueue = detail.queue;
    for (const env of buffer) {
      if (env.event.type === "session_updated" && (env.seq === 0 || env.seq > detailSeq)) {
        latestSession = env.event.session;
      } else if (env.event.type === "queue_updated" && (env.seq === 0 || env.seq > detailSeq)) {
        latestQueue = env.event.queue;
      }
    }
    const timeline = {
      ...folded,
      loaded: true,
      hasMore: detail.has_more,
      loadingMore: false,
    };
    useMesh.setState((s) => {
      // 将最新访问的会话移至对象尾端，实现轻量 LRU 淘汰。
      const { [sessionId]: _old, ...rest } = s.timelines;
      const merged = pruneTimelines({ ...rest, [sessionId]: timeline }, [s.activeId, sessionId]);
      const sessions = s.sessions.some((x) => x.id === latestSession.id)
        ? s.sessions.map((x) => (x.id === latestSession.id ? latestSession : x))
        : s.sessions;
      if (latestSession.parent_id || detail.collab === undefined) {
        return { sessions, timelines: merged, queues: { ...s.queues, [sessionId]: latestQueue } };
      }
      const { [sessionId]: _dirty, ...restDirty } = s.collabDirty;
      let next = {
        collabs: {
          ...s.collabs,
          [sessionId]: mergeCollabSnapshot(s.collabs[sessionId], detail.collab),
        },
        collabDirty: restDirty,
        collabTurnEvents: s.collabTurnEvents,
      };
      for (const env of buffer) {
        if (env.event.type === "collab_turn_updated") {
          next = applyCollabTurnUpdated(
            { hubId: s.hubId, sessions, ...next },
            env.session_id,
            env.event.turn,
          );
        }
      }
      return {
        sessions,
        timelines: merged,
        queues: { ...s.queues, [sessionId]: latestQueue },
        ...next,
      };
    });
  } catch (err) {
    if (isHubEpoch(epoch) && loadingBuffers.get(sessionId) === buffer) reportError(err);
  } finally {
    if (loadingBuffers.get(sessionId) === buffer) loadingBuffers.delete(sessionId);
  }
}

/** 按当前最早事件序号向前翻页加载更早消息（防并发重复请求与切 Hub 串台）。 */
export async function loadEarlier(sessionId: string) {
  const epoch = currentHubEpoch();
  const state = useMesh.getState();
  const current = state.timelines[sessionId];
  if (
    !state.hubId ||
    !current ||
    !current.hasMore ||
    current.loadingMore ||
    current.firstSeq === null
  ) {
    return;
  }
  const beforeSeq = current.firstSeq;
  useMesh.setState((s) => {
    const tl = s.timelines[sessionId];
    return tl ? { timelines: { ...s.timelines, [sessionId]: { ...tl, loadingMore: true } } } : s;
  });
  let applied = false;
  try {
    const detail = await invoke({
      type: "get_session",
      session_id: sessionId,
      before_seq: beforeSeq,
      limit: null,
    });
    if (!isHubEpoch(epoch) || detail.type !== "session_detail") return;
    useMesh.setState((s) => {
      const latest = s.timelines[sessionId];
      if (!latest || !latest.loadingMore || latest.firstSeq !== beforeSeq) return s;
      applied = true;
      return {
        timelines: {
          ...s.timelines,
          [sessionId]: prependOlderEvents(detail.events, detail.has_more, latest),
        },
      };
    });
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  } finally {
    if (!applied && isHubEpoch(epoch)) {
      useMesh.setState((s) => {
        const latest = s.timelines[sessionId];
        return latest?.loadingMore
          ? { timelines: { ...s.timelines, [sessionId]: { ...latest, loadingMore: false } } }
          : s;
      });
    }
  }
}
