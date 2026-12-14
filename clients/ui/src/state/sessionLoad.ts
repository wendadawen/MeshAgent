// 会话历史加载与向前翻页：按单次请求缓冲身份与 Hub 代际号隔离过期回包，按序回放加载期事件。

import { applyCollabTurnUpdated, commitCollabSnapshot } from "./collaboration";
import { currentHubEpoch, invoke, isHubEpoch } from "./connection";
import { errorText, reportError, toError, unexpected } from "./errors";
import { applyContextWatermark, loadingBuffers, useMesh, type LoadingBuffer } from "./store";
import {
  EMPTY_TIMELINE,
  foldEvents,
  prependOlderEvents,
  reconcilePending,
  seedSessionStats,
} from "./timeline";
import type { Timeline } from "./types";

const MAX_CACHED_TIMELINES = 24;
const MAX_STALE_RETRIES = 2;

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

function setSessionLoadError(sessionId: string, message: string) {
  useMesh.setState((s) => ({
    sessionLoadErrors: { ...s.sessionLoadErrors, [sessionId]: message },
  }));
}

function clearSessionLoadError(sessionId: string) {
  useMesh.setState((s) => {
    if (!(sessionId in s.sessionLoadErrors)) return s;
    const { [sessionId]: _cleared, ...rest } = s.sessionLoadErrors;
    return { sessionLoadErrors: rest };
  });
}

/** 主动重试加载指定会话历史（清除失败态、递增加载代际并立即触发拉取）。 */
export function retryLoadSession(sessionId: string): Promise<void> {
  useMesh.setState((s) => {
    const { [sessionId]: _cleared, ...rest } = s.sessionLoadErrors;
    return { sessionLoadErrors: rest, sessionLoadGen: s.sessionLoadGen + 1 };
  });
  return ensureLoaded(sessionId);
}

/** 首次打开会话时拉取最新一段历史；加载期间到达的实时事件先缓存再按序补上。 */
export async function ensureLoaded(sessionId: string, staleAttempt = 0): Promise<void> {
  const epoch = currentHubEpoch();
  const s0 = useMesh.getState();
  if (!s0.hubId || s0.timelines[sessionId]?.loaded || loadingBuffers.has(sessionId)) return;
  const buffer: LoadingBuffer = { events: [], stale: false };
  loadingBuffers.set(sessionId, buffer);
  if (s0.sessionLoadErrors[sessionId]) clearSessionLoadError(sessionId);
  let shouldRetryStale = false;
  try {
    const detail = await invoke({
      type: "get_session",
      session_id: sessionId,
      before_seq: null,
      limit: null,
    });
    if (!isHubEpoch(epoch) || loadingBuffers.get(sessionId) !== buffer) return;
    if (buffer.stale) {
      if (staleAttempt < MAX_STALE_RETRIES) {
        shouldRetryStale = true;
      } else {
        setSessionLoadError(sessionId, "会话状态已变更，请重试加载");
      }
    } else {
      if (detail.type !== "session_detail") throw unexpected(detail);
      const base = seedSessionStats(foldEvents(detail.events, EMPTY_TIMELINE), detail.stats);
      const detailSeq = Math.max(base.lastSeq, detail.stats?.as_of_seq ?? 0);
      const reconciled = reconcilePending(base, detail.pending_approvals, detail.pending_questions);
      const folded = foldEvents(
        buffer.events.filter((e) => e.event.type !== "collab_turn_updated"),
        reconciled,
      );
      let latestSession = detail.session;
      let latestQueue = detail.queue;
      for (const env of buffer.events) {
        if (env.event.type === "session_updated" && (env.seq === 0 || env.seq > detailSeq)) {
          if (env.event.session.updated_at >= latestSession.updated_at) {
            latestSession = env.event.session;
          }
        } else if (env.event.type === "context_updated" && (env.seq === 0 || env.seq > detailSeq)) {
          latestSession = applyContextWatermark(latestSession, env.event);
        } else if (env.event.type === "queue_updated" && (env.seq === 0 || env.seq > detailSeq)) {
          latestQueue = env.event.queue;
        }
      }
      const timeline: Timeline = {
        ...folded,
        loaded: true,
        hasMore: detail.has_more,
        loadingMore: false,
        loadEarlierFailed: false,
      };
      useMesh.setState((s) => {
        // 将最新访问的会话移至对象尾端，实现轻量 LRU 淘汰。
        const { [sessionId]: _old, ...rest } = s.timelines;
        const merged = pruneTimelines({ ...rest, [sessionId]: timeline }, [s.activeId, sessionId]);
        const { [sessionId]: _errCleared, ...restErrors } = s.sessionLoadErrors;
        const sessions = s.sessions.some((x) => x.id === latestSession.id)
          ? s.sessions.map((x) =>
              x.id === latestSession.id && latestSession.updated_at >= x.updated_at
                ? latestSession
                : x,
            )
          : s.sessions;
        if (latestSession.parent_id || detail.collab === undefined) {
          return {
            sessions,
            timelines: merged,
            sessionLoadErrors: restErrors,
            queues: { ...s.queues, [sessionId]: latestQueue },
          };
        }
        const { [sessionId]: _dirty, ...restDirty } = s.collabDirty;
        const snap = commitCollabSnapshot(
          s.hubId,
          s.collabs[sessionId],
          detail.collab,
          s.collabTurnEvents,
        );
        let next = {
          collabs: { ...s.collabs, [sessionId]: snap.collab },
          collabDirty: restDirty,
          collabTurnEvents: snap.collabTurnEvents,
        };
        for (const env of buffer.events) {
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
          sessionLoadErrors: restErrors,
          queues: { ...s.queues, [sessionId]: latestQueue },
          ...next,
        };
      });
    }
  } catch (err) {
    if (isHubEpoch(epoch) && loadingBuffers.get(sessionId) === buffer) {
      if (buffer.stale && staleAttempt < MAX_STALE_RETRIES) {
        shouldRetryStale = true;
      } else {
        reportError(err);
        setSessionLoadError(sessionId, errorText(toError(err)) || "加载会话失败");
      }
    }
  } finally {
    if (loadingBuffers.get(sessionId) === buffer) loadingBuffers.delete(sessionId);
  }
  if (shouldRetryStale && isHubEpoch(epoch)) {
    await ensureLoaded(sessionId, staleAttempt + 1);
  }
}

/** 按当前最早事件序号向前翻页加载更早消息（防并发重复请求与切 Hub 串台）。 */
export async function loadEarlier(sessionId: string) {
  const epoch = currentHubEpoch();
  const state = useMesh.getState();
  const targetHubId = state.hubId;
  const current = state.timelines[sessionId];
  if (
    !targetHubId ||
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
    return tl
      ? {
          timelines: {
            ...s.timelines,
            [sessionId]: { ...tl, loadingMore: true, loadEarlierFailed: false },
          },
        }
      : s;
  });
  let applied = false;
  let failed = false;
  try {
    const detail = await invoke({
      type: "get_session",
      session_id: sessionId,
      before_seq: beforeSeq,
      limit: null,
    });
    if (!isHubEpoch(epoch)) return;
    if (detail.type !== "session_detail") {
      failed = true;
      throw unexpected(detail);
    }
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
    failed = true;
    if (isHubEpoch(epoch)) reportError(err);
  } finally {
    if (!applied) {
      const sameEpoch = isHubEpoch(epoch);
      useMesh.setState((s) => {
        if (s.hubId !== targetHubId) return s;
        const latest = s.timelines[sessionId];
        if (!latest || !latest.loadingMore || latest.firstSeq !== beforeSeq) return s;
        return {
          timelines: {
            ...s.timelines,
            [sessionId]: {
              ...latest,
              loadingMore: false,
              ...(sameEpoch && failed ? { loadEarlierFailed: true } : {}),
            },
          },
        };
      });
    }
  }
}
