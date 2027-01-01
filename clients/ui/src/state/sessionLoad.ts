// 会话历史加载与向前翻页：按单次请求缓冲身份与 Hub 代际号隔离过期回包，按序回放加载期事件。

import type { EventEnvelope } from "../protocol";
import { applyCollabTurnUpdated, commitCollabSnapshot } from "./collabModel";
import { errorText, reportError, toError, unexpected } from "./errors";
import { readTimelineCache, scheduleTimelineCacheWrite } from "./offlineCache";
import { computePendingImageDigest, consumePendingSend, hasPendingSends } from "./pendingSends";
import { getQueueSeq, isFreshQueueSeq, setQueueHeld } from "./queueMeta";
import { currentHubEpoch, expectReply, invoke, invokeWithQuietWait, isHubEpoch } from "./rpc";
import { loadingBuffers, resumeVisibleTimeline, useMesh, type LoadingBuffer } from "./store";
import { isSessionStreamWatched, pendingStreamWatchPromise } from "./streamWatch";
import {
  captureHydrationGen,
  hasUnwatchedBodyGapRisk,
  invalidateSessionHydration,
  isHydrationCurrent,
  pruneTimelines,
  touchTimeline,
  trackPage,
} from "./timelineCache";
import { EMPTY_TIMELINE, foldEvents, prependOlderEvents, seedSessionStats } from "./timeline";
import { reconcilePending } from "./timelineHelpers";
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
  const targetSess = s0.sessions.find((x) => x.id === sessionId);
  const existedAtStart = Boolean(targetSess);
  const prevLastSeq = s0.timelines[sessionId]?.lastSeq ?? 0;
  if (!s0.timelines[sessionId] && targetSess?.status !== "waiting_approval") {
    // 切换至尚未加载的会话时异步水合离线快照，绑定 (hubId, sessionId) 水合代际防过期回包覆写。
    const hydrationToken = captureHydrationGen(targetHubId, sessionId);
    void readTimelineCache(targetHubId, sessionId)
      .then((snap) => {
        if (
          !snap ||
          !isHubEpoch(epoch) ||
          !isHydrationCurrent(targetHubId, sessionId, hydrationToken)
        )
          return;
        useMesh.setState((s) => {
          if (s.hubId !== targetHubId || s.timelines[sessionId]) return s;
          if (
            existedAtStart &&
            s.sessions.length > 0 &&
            !s.sessions.some((x) => x.id === sessionId)
          ) {
            return s;
          }
          if (s.sessions.find((x) => x.id === sessionId)?.status === "waiting_approval") return s;
          return { timelines: { ...s.timelines, [sessionId]: snap.timeline } };
        });
      })
      .catch(() => undefined);
  }
  if (s0.connection.state !== "connected") return;
  const buffer: LoadingBuffer = { events: [], stale: false };
  // 若目标会话正等待 Hub 确认 SetFocus 切流，循环等待最新在途切流确认后再发 get_session，
  // 防止等待期间触发新一轮切流导致早发 get_session 收到过滤残缺事件。
  while (true) {
    const pendingWatch = pendingStreamWatchPromise(sessionId);
    if (!pendingWatch) break;
    loadingBuffers.set(sessionId, buffer);
    try {
      await pendingWatch;
    } finally {
      if (loadingBuffers.get(sessionId) === buffer) loadingBuffers.delete(sessionId);
    }
    const cur = useMesh.getState();
    if (
      !isHubEpoch(epoch) ||
      cur.connection.state !== "connected" ||
      cur.timelines[sessionId]?.loaded ||
      loadingBuffers.has(sessionId) ||
      (!pendingStreamWatchPromise(sessionId) && !isSessionStreamWatched(sessionId))
    ) {
      return;
    }
    buffer.events.length = 0;
    buffer.stale = false;
  }
  loadingBuffers.set(sessionId, buffer);
  if (s0.sessionLoadErrors[sessionId]) clearSessionLoadError(sessionId);
  let shouldRetryStale = false;
  try {
    const reply = await invokeWithQuietWait(
      {
        type: "get_session",
        session_id: sessionId,
        limit: null,
      },
      true,
      invoke,
    );
    if (!isHubEpoch(epoch) || loadingBuffers.get(sessionId) !== buffer) return;
    if (buffer.stale) {
      if (staleAttempt < MAX_STALE_RETRIES) {
        shouldRetryStale = true;
      } else if (existedAtStart && !useMesh.getState().sessions.some((x) => x.id === sessionId)) {
        clearSessionLoadError(sessionId);
      } else {
        setSessionLoadError(sessionId, "会话状态已变更，请重试加载");
      }
    } else {
      const detail = expectReply(reply, "session_detail");
      const visibleDetailEvents = detail.events.filter(
        (e) => e.event.type !== "collab_turn_updated",
      );
      const base = seedSessionStats(foldEvents(visibleDetailEvents, EMPTY_TIMELINE), detail.stats);
      const detailSeq = Math.max(base.lastSeq, detail.stats?.as_of_seq ?? 0);
      const reconciled = reconcilePending(base, detail.pending_approvals, detail.pending_questions);
      const liveBufferEvents = buffer.events.filter((e) => e.event.type !== "collab_turn_updated");
      const freshBufferEvents = liveBufferEvents.filter((e) => e.seq > base.lastSeq);
      const hasUnwatchedGap =
        !isSessionStreamWatched(sessionId) &&
        hasUnwatchedBodyGapRisk(reconciled, freshBufferEvents);
      // 以 loaded=true 折叠缓冲事件，确保无匹配开回合的 turn_finished 能触发脏态重拉而非静默丢回合。
      const folded = foldEvents(liveBufferEvents, { ...reconciled, loaded: true });
      if (hasUnwatchedGap || !folded.loaded) {
        if (staleAttempt < MAX_STALE_RETRIES) {
          shouldRetryStale = true;
        } else if (existedAtStart && !useMesh.getState().sessions.some((x) => x.id === sessionId)) {
          clearSessionLoadError(sessionId);
        } else {
          setSessionLoadError(sessionId, "会话状态已变更，请重试加载");
        }
      } else if (existedAtStart && !useMesh.getState().sessions.some((x) => x.id === sessionId)) {
        // 目标会话在加载在途期间被删除：不回填孤儿时间线/协作快照或触发落盘。
        clearSessionLoadError(sessionId);
      } else {
        // 加载期间的实时 session_updated / context_updated / queue_updated 已由 store.ts::ingest 写入，
        // 仅在不存在更新事件时用 detail 快照补齐，避免重复维护两套合并逻辑产生分叉。
        const hasNewer = (type: EventEnvelope["event"]["type"]) =>
          buffer.events.some((e) => e.event.type === type && (e.seq === 0 || e.seq > detailSeq));
        const hasLiveSession = buffer.events.some(
          (e) =>
            (e.event.type === "session_updated" &&
              (e.seq === 0 ||
                e.seq > base.lastSeq ||
                e.event.session.updated_at >= detail.session.updated_at)) ||
            (e.event.type === "context_updated" && (e.seq === 0 || e.seq > detailSeq)),
        );
        const hasLiveQueue = hasNewer("queue_updated");
        const detailQueueSeq = Math.max(detailSeq, 0);
        const isQueueSnapshotFresh =
          !hasLiveQueue &&
          (detailQueueSeq > 0
            ? isFreshQueueSeq(sessionId, detailQueueSeq)
            : getQueueSeq(sessionId) === 0);
        // 首屏仅含不可见协作事件且服务端仍有更早历史时，以最小协作 seq 兜底作为翻页游标，避免永久截断历史。
        let resolvedFirstSeq = folded.firstSeq;
        if (detail.has_more && resolvedFirstSeq === null) {
          let minCollabSeq = Infinity;
          for (const e of detail.events) {
            if (e.event.type === "collab_turn_updated" && e.seq > 0 && e.seq < minCollabSeq) {
              minCollabSeq = e.seq;
            }
          }
          if (Number.isFinite(minCollabSeq)) resolvedFirstSeq = minCollabSeq;
        }
        const timeline: Timeline = {
          ...folded,
          firstSeq: resolvedFirstSeq,
          loaded: true,
          hasMore: detail.has_more && detail.events.length > 0 && resolvedFirstSeq !== null,
          loadingMore: false,
          loadEarlierFailed: false,
        };
        // 线上历史已就位：先作废该会话未结算的旧离线水合，并在 setState 外统计页体积避免 updater 副作用。
        invalidateSessionHydration(targetHubId, sessionId);
        trackPage(sessionId, detail.events, true);
        trackPage(
          sessionId,
          liveBufferEvents.filter((e) => e.seq > detailSeq),
        );
        if (isQueueSnapshotFresh) {
          setQueueHeld(
            sessionId,
            Boolean(detail.queue_held && detail.queue.length > 0),
            detailQueueSeq,
          );
        }
        useMesh.setState((s) => {
          const merged = pruneTimelines({ ...s.timelines, [sessionId]: timeline }, s.activeId);
          const { [sessionId]: _errCleared, ...restErrors } = s.sessionLoadErrors;
          const sessions =
            !hasLiveSession && s.sessions.some((x) => x.id === detail.session.id)
              ? s.sessions.map((x) => {
                  if (x.id !== detail.session.id || detail.session.updated_at < x.updated_at) {
                    return x;
                  }
                  // mark_session_read 不改 updated_at；并发 get_session 若早于 Hub 落盘已读，同时间戳快照不得把已消掉的未读绿点覆写回来。
                  const keepRead = detail.session.updated_at === x.updated_at && !x.unread;
                  return keepRead && detail.session.unread
                    ? { ...detail.session, unread: false }
                    : detail.session;
                })
              : s.sessions;
          const queues = isQueueSnapshotFresh
            ? { ...s.queues, [sessionId]: detail.queue }
            : s.queues;
          if (detail.session.parent_id) {
            return {
              sessions,
              timelines: merged,
              sessionLoadErrors: restErrors,
              queues,
            };
          }
          const { [sessionId]: _dirty, ...restDirty } = s.collabDirty;
          const snap = commitCollabSnapshot(
            s.hubId,
            s.collabs[sessionId],
            detail.collab ?? [],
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
            ...next,
          };
        });
        // get_session 直接带回的真实 user_message 也应消除对应本地乐观发送气泡；
        // 冷加载（prevLastSeq=0）时携带 imageDigest 与事件时间戳，在 consumePendingSend 内按 pendingSend.ts - 容差匹配，
        // 避免 detail.session.updated_at 被助手回复推新后漏消或历史同文误消。
        if (hasPendingSends(sessionId)) {
          for (const env of detail.events) {
            if (env.event.type !== "user_message") continue;
            if (prevLastSeq > 0 && env.seq <= prevLastSeq) continue;
            const images = env.event.images ?? [];
            consumePendingSend(
              sessionId,
              env.event.text,
              images.length,
              undefined,
              computePendingImageDigest(images),
              prevLastSeq > 0 ? undefined : env.ts,
            );
          }
        }
        scheduleTimelineCacheWrite(targetHubId, sessionId, timeline);
      }
    }
  } catch (err) {
    if (isHubEpoch(epoch) && loadingBuffers.get(sessionId) === buffer) {
      if (buffer.stale && staleAttempt < MAX_STALE_RETRIES) {
        shouldRetryStale = true;
      } else if (existedAtStart && !useMesh.getState().sessions.some((x) => x.id === sessionId)) {
        clearSessionLoadError(sessionId);
      } else {
        reportError(err);
        setSessionLoadError(sessionId, errorText(toError(err)) || "加载会话失败");
      }
    }
  } finally {
    if (loadingBuffers.get(sessionId) === buffer) loadingBuffers.delete(sessionId);
  }
  if (shouldRetryStale && isHubEpoch(epoch)) {
    if (existedAtStart && !useMesh.getState().sessions.some((x) => x.id === sessionId)) {
      clearSessionLoadError(sessionId);
      return;
    }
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
    state.connection.state !== "connected" ||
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
    const latest = useMesh.getState().timelines[sessionId];
    if (latest && latest.loaded && latest.loadingMore && latest.firstSeq === beforeSeq) {
      applied = true;
      const olderEvents = detail.events.filter(
        (e) => e.event.type !== "collab_turn_updated" && e.seq > 0 && e.seq < beforeSeq,
      );
      const foldedOlder = prependOlderEvents(olderEvents, detail.has_more, latest);
      const madeProgress =
        olderEvents.length > 0 && (foldedOlder.firstSeq ?? beforeSeq) < beforeSeq;
      let minOlderCollabSeq = beforeSeq;
      for (const e of detail.events) {
        if (e.event.type === "collab_turn_updated" && e.seq > 0 && e.seq < minOlderCollabSeq) {
          minOlderCollabSeq = e.seq;
        }
      }
      // 整页仅含不可见协作事件时推进 firstSeq 并保留 hasMore，避免误截断更早历史且防止死循环。
      const next =
        !detail.has_more || madeProgress
          ? foldedOlder
          : olderEvents.length === 0 && minOlderCollabSeq < beforeSeq
            ? { ...foldedOlder, firstSeq: minOlderCollabSeq, hasMore: true }
            : { ...foldedOlder, hasMore: false };
      touchTimeline(sessionId);
      trackPage(sessionId, olderEvents);
      useMesh.setState((s) => {
        const cur = s.timelines[sessionId];
        if (!cur || !cur.loaded || !cur.loadingMore || cur.firstSeq !== beforeSeq) return s;
        return { timelines: pruneTimelines({ ...s.timelines, [sessionId]: next }, s.activeId) };
      });
    }
  } catch (err) {
    failed = true;
    if (ownsPage() && useMesh.getState().timelines[sessionId]?.loadingMore) reportError(err);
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
