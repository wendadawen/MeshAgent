// 会话历史加载与向前翻页：按单次请求缓冲身份与 Hub 代际号隔离过期回包，按序回放加载期事件。

import type { EventEnvelope } from "../protocol";
import { applyCollabTurnUpdated, commitCollabSnapshot } from "./collabModel";
import { errorText, reportError, toError, unexpected } from "./errors";
import { readTimelineCache, scheduleTimelineCacheWrite } from "./offlineCache";
import { confirmSends, sendKeysOf } from "./ingest";
import { pendingSendsOf } from "./pendingSends";
import { getQueueSeq, isFreshQueueSeq, setQueueHeld } from "./queueMeta";
import { currentHubEpoch, expectReply, invoke, invokeWithQuietWait, isHubEpoch } from "./rpc";
import { mergeSessionSnapshot } from "./sessionIndex";
import { loadingBuffers, useMesh, type LoadingBuffer } from "./store";
import { hasTurnEvent, isSessionStreamWatched, pendingStreamWatchPromise } from "./streamWatch";
import {
  captureHydrationGen,
  invalidateSessionHydration,
  isHydrationCurrent,
  pruneTimelines,
} from "./timelineCache";
import {
  EMPTY_TIMELINE,
  foldEvents,
  keepEarlier,
  prependOlderEvents,
  seedSessionStats,
  startsClean,
} from "./timeline";
import { reconcilePending } from "./timelineHelpers";
import type { Timeline } from "./types";

const MAX_STALE_RETRIES = 2;
/** 离开期间新增内容较多时，最多再往前补这么多页去接上已翻出的旧内容。 */
const MAX_BRIDGE_PAGES = 4;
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
  const s0 = useMesh.getState();
  if (!s0.hubId || s0.timelines[sessionId]?.loaded || loadingBuffers.has(sessionId)) return;
  const targetHubId = s0.hubId;
  const targetSess = s0.sessions.find((x) => x.id === sessionId);
  const existedAtStart = Boolean(targetSess);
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
  // 请求发出前已受理的消息必然在这次返回的历史或排队里。
  const acceptedBefore = pendingSendsOf(sessionId).flatMap((x) => (x.accepted ? [x.key] : []));
  try {
    const reply = await invokeWithQuietWait({
      type: "get_session",
      session_id: sessionId,
      limit: null,
    });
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
      const old = useMesh.getState().timelines[sessionId];
      let pageEvents = detail.events;
      let hasMore = detail.has_more;
      const fold = () =>
        foldEvents(
          pageEvents.filter((e) => e.event.type !== "collab_turn_updated"),
          EMPTY_TIMELINE,
        );
      let page = fold();
      const unjoined = () =>
        old &&
        !old.fromCache &&
        (old.firstSeq ?? Infinity) < (page.firstSeq ?? Infinity) &&
        ((page.firstSeq ?? Infinity) > old.lastSeq || !startsClean(page));
      for (let i = 0; i < MAX_BRIDGE_PAGES && hasMore && pageEvents[0] && unjoined(); i += 1) {
        const earlier = expectReply(
          await invoke({
            type: "get_session_history",
            session_id: sessionId,
            before_seq: pageEvents[0].seq,
            limit: null,
          }),
          "session_history_page",
        );
        if (!isHubEpoch(epoch) || loadingBuffers.get(sessionId) !== buffer) return;
        if (earlier.events.length === 0) break;
        pageEvents = [...earlier.events, ...pageEvents];
        hasMore = earlier.has_more;
        page = fold();
      }
      const base = { ...seedSessionStats(page, detail.stats), hasMore };
      const detailSeq = Math.max(base.lastSeq, detail.stats?.as_of_seq ?? 0);
      const reconciled = reconcilePending(base, detail.pending_approvals, detail.pending_questions);
      const freshEvents = buffer.events.filter(
        (e) => e.event.type !== "collab_turn_updated" && e.seq > base.lastSeq,
      );
      // 没订阅正文时，进行中的轮次只拿到了这一刻的内容：先显示出来，打开时再拉一次。
      const complete =
        isSessionStreamWatched(sessionId) ||
        (reconciled.open === null && !hasTurnEvent(freshEvents));
      const folded = complete
        ? foldEvents(freshEvents, { ...reconciled, loaded: true })
        : reconciled;
      if (complete && !folded.loaded) {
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
        if (hasMore && resolvedFirstSeq === null) {
          let minCollabSeq = Infinity;
          for (const e of pageEvents) {
            if (e.event.type === "collab_turn_updated" && e.seq > 0 && e.seq < minCollabSeq) {
              minCollabSeq = e.seq;
            }
          }
          if (Number.isFinite(minCollabSeq)) resolvedFirstSeq = minCollabSeq;
        }
        const timeline: Timeline = keepEarlier(useMesh.getState().timelines[sessionId], {
          ...folded,
          firstSeq: resolvedFirstSeq,
          loaded: complete,
          hasMore: hasMore && pageEvents.length > 0 && resolvedFirstSeq !== null,
          loadingMore: false,
          loadEarlierFailed: false,
        });
        invalidateSessionHydration(targetHubId, sessionId);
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
              ? s.sessions.map((x) =>
                  x.id === detail.session.id ? mergeSessionSnapshot(x, detail.session) : x,
                )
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
        confirmSends(
          useMesh,
          sessionId,
          new Set([
            ...acceptedBefore,
            ...sendKeysOf([...pageEvents, ...buffer.events]),
            // 排队事件可能已被挤出最新一页，排队条目本身也带着发送键。
            ...detail.queue.flatMap((item) => item.send_key ?? []),
          ]),
          true,
        );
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
