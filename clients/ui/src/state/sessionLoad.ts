// 会话历史加载与向前翻页：按单次请求缓冲身份与 Hub 代际号隔离过期回包，按序回放加载期事件。

import type { EventEnvelope } from "../protocol";
import { applyCollabTurnUpdated, commitCollabSnapshot } from "./collaboration";
import { currentHubEpoch, invoke, isHubEpoch } from "./connection";
import { errorText, reportError, toError, unexpected } from "./errors";
import { readTimelineCache, scheduleTimelineCacheWrite } from "./offlineCache";
import { expectReply } from "./rpc";
import { loadingBuffers, resumeVisibleTimeline, useMesh, type LoadingBuffer } from "./store";
import { touchTimeline, trackPage, pruneTimelines } from "./timelineCache";
import {
  EMPTY_TIMELINE,
  foldEvents,
  prependOlderEvents,
  reconcilePending,
  seedSessionStats,
} from "./timeline";
import type { Timeline } from "./types";

const MAX_STALE_RETRIES = 2;
const pageRequests = new Map<string, symbol>();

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
  touchTimeline(sessionId);
  if (useMesh.getState().activeId === sessionId) resumeVisibleTimeline();
  const s0 = useMesh.getState();
  if (!s0.hubId || s0.timelines[sessionId]?.loaded || loadingBuffers.has(sessionId)) return;
  const targetHubId = s0.hubId;
  if (!s0.timelines[sessionId]) {
    // 切换至尚未加载的会话时异步水合离线快照，仅在尚未到达线上真源时填充避免覆盖新数据。
    void readTimelineCache(targetHubId, sessionId).then((snap) => {
      if (!snap || !isHubEpoch(epoch)) return;
      useMesh.setState((s) => {
        if (s.hubId !== targetHubId || s.timelines[sessionId]) return s;
        return { timelines: { ...s.timelines, [sessionId]: snap.timeline } };
      });
    });
  }
  const buffer: LoadingBuffer = { events: [], stale: false };
  loadingBuffers.set(sessionId, buffer);
  if (s0.sessionLoadErrors[sessionId]) clearSessionLoadError(sessionId);
  let shouldRetryStale = false;
  try {
    const reply = await invoke({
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
      const detail = expectReply(reply, "session_detail");
      const base = seedSessionStats(foldEvents(detail.events, EMPTY_TIMELINE), detail.stats);
      const detailSeq = Math.max(base.lastSeq, detail.stats?.as_of_seq ?? 0);
      const reconciled = reconcilePending(base, detail.pending_approvals, detail.pending_questions);
      const folded = foldEvents(
        buffer.events.filter((e) => e.event.type !== "collab_turn_updated"),
        reconciled,
      );
      // 加载期间的实时 session_updated / context_updated / queue_updated 已由 store.ts::ingest 写入，
      // 仅在不存在更新事件时用 detail 快照补齐，避免重复维护两套合并逻辑产生分叉。
      const hasNewer = (type: EventEnvelope["event"]["type"]) =>
        buffer.events.some((e) => e.event.type === type && (e.seq === 0 || e.seq > detailSeq));
      const hasLiveSession = hasNewer("session_updated") || hasNewer("context_updated");
      const hasLiveQueue = hasNewer("queue_updated");
      const timeline: Timeline = {
        ...folded,
        loaded: true,
        hasMore: detail.has_more,
        loadingMore: false,
        loadEarlierFailed: false,
      };
      useMesh.setState((s) => {
        trackPage(sessionId, detail.events, true);
        trackPage(
          sessionId,
          buffer.events.filter((e) => e.seq > base.lastSeq),
        );
        const merged = pruneTimelines({ ...s.timelines, [sessionId]: timeline }, s.activeId);
        const { [sessionId]: _errCleared, ...restErrors } = s.sessionLoadErrors;
        const sessions =
          !hasLiveSession && s.sessions.some((x) => x.id === detail.session.id)
            ? s.sessions.map((x) =>
                x.id === detail.session.id && detail.session.updated_at >= x.updated_at
                  ? detail.session
                  : x,
              )
            : s.sessions;
        const queues = hasLiveQueue ? s.queues : { ...s.queues, [sessionId]: detail.queue };
        const liveRefreshing =
          s.liveRefreshing && s.activeId === sessionId ? false : s.liveRefreshing;
        if (detail.session.parent_id || detail.collab === undefined) {
          return {
            sessions,
            timelines: merged,
            sessionLoadErrors: restErrors,
            queues,
            liveRefreshing,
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
          queues,
          liveRefreshing,
          ...next,
        };
      });
      scheduleTimelineCacheWrite(targetHubId, sessionId, timeline);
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
    !current.loaded ||
    !current.hasMore ||
    current.loadingMore ||
    current.firstSeq === null
  ) {
    return;
  }
  const beforeSeq = current.firstSeq;
  // 同 Hub 重连、漏帧重拉后，游标可能相同，只有这次请求能结算自己的加载态。
  const request = Symbol();
  pageRequests.set(sessionId, request);
  const ownsPage = () => isHubEpoch(epoch) && pageRequests.get(sessionId) === request;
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
      type: "get_session_history",
      session_id: sessionId,
      before_seq: beforeSeq,
      limit: null,
    });
    if (!ownsPage()) return;
    if (detail.type !== "session_history_page" && detail.type !== "session_detail") {
      failed = true;
      throw unexpected(detail);
    }
    useMesh.setState((s) => {
      const latest = s.timelines[sessionId];
      if (!latest || !latest.loadingMore || latest.firstSeq !== beforeSeq) return s;
      applied = true;
      const next = prependOlderEvents(detail.events, detail.has_more, latest);
      trackPage(
        sessionId,
        detail.events.filter((e) => e.seq < beforeSeq),
      );
      return { timelines: pruneTimelines({ ...s.timelines, [sessionId]: next }, s.activeId) };
    });
  } catch (err) {
    failed = true;
    if (ownsPage()) reportError(err);
  } finally {
    const currentRequest = ownsPage();
    if (pageRequests.get(sessionId) === request) pageRequests.delete(sessionId);
    if (currentRequest && !applied) {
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
              ...(failed ? { loadEarlierFailed: true } : {}),
            },
          },
        };
      });
    }
  }
}
