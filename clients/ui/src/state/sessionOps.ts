// 排队消息原地编辑、搁置队列一键恢复与跨会话 SQLite FTS5 全文搜索 RPC。

import { currentHubEpoch, invoke, isHubEpoch } from "./connection";
import { reportActionError } from "./errors";
import { getQueueSeq, setQueueHeld } from "./queueMeta";
import { expectReply, invokeWithQuietWait, runEpoch, withLock } from "./rpc";
import { takeNextPinnedTop, upsertFreshSession } from "./sessionIndex";
import { inFlightQueueOps } from "./sessionSend";
import { useMesh } from "./store";
import type { SessionSearchHit } from "./types";

const inFlightResumeQueue = new Set<string>();

/** 原地更新排队中的消息正文，不改变原排队位置与图片附件（与撤回/立即发送共享防重入锁并走静默重连宽限）。 */
export function updateQueued(sessionId: string, queueId: string, text: string): Promise<boolean> {
  const trimmed = text.trim();
  const epoch = currentHubEpoch();
  return withLock(inFlightQueueOps, `${epoch}:${sessionId}:${queueId}`, false, () =>
    runEpoch(
      async (runId) => {
        const reply = await invokeWithQuietWait(
          {
            type: "update_queued_message",
            session_id: sessionId,
            queue_id: queueId,
            text: trimmed,
          },
          true,
          invoke,
        );
        if (!isHubEpoch(runId)) return false;
        expectReply(reply, "ok");
        return true;
      },
      false,
      (err, runId) => {
        if (isHubEpoch(runId)) reportActionError(err);
      },
    ),
  );
}

/** 恢复搁置态的排队队列（空闲态立即出队启动下一轮，带防重入锁与在途快照对比）。 */
export function resumeQueue(sessionId: string): Promise<boolean> {
  const epoch = currentHubEpoch();
  return withLock(inFlightResumeQueue, `${epoch}:${sessionId}`, false, () =>
    runEpoch(
      async (runId) => {
        const beforeSeq = getQueueSeq(sessionId);
        const beforeQueue = useMesh.getState().queues[sessionId];
        const reply = await invoke({ type: "resume_queue", session_id: sessionId });
        if (!isHubEpoch(runId)) return false;
        expectReply(reply, "ok");
        if (
          getQueueSeq(sessionId) === beforeSeq &&
          useMesh.getState().queues[sessionId] === beforeQueue
        ) {
          setQueueHeld(sessionId, false);
        }
        return true;
      },
      false,
      (err, runId) => {
        if (isHubEpoch(runId)) reportActionError(err);
      },
    ),
  );
}

/** 在 Hub SQLite FTS5 索引中执行跨会话全文搜索（返回命中会话与上下文摘录）。 */
export async function searchSessionsFullText(
  query: string,
  includeArchived = false,
  limit = 16,
): Promise<SessionSearchHit[]> {
  const trimmed = query.trim();
  if (!trimmed) return [];
  const reply = expectReply(
    await invoke({
      type: "search_sessions",
      query: trimmed,
      include_archived: includeArchived,
      limit,
    }),
    "search_sessions",
  );
  return reply.hits;
}

/** 拖拽重排置顶会话：严格单调递增时间戳防 ABA 竞态，失败按原时间戳无损回滚且不复活已删会话。 */
export function reorderPinned(sessionIds: string[]) {
  if (sessionIds.length < 2) return Promise.resolve();
  const prevPinnedAt = new Map<string, number | null>();
  const optimisticPinnedAt = new Map<string, number>();
  const hubId = useMesh.getState().hubId ?? "";
  const maxExisting = useMesh
    .getState()
    .sessions.reduce((m, s) => Math.max(m, s.pinned_at ?? 0), 0);
  const top = takeNextPinnedTop(hubId, maxExisting + sessionIds.length, sessionIds.length);
  const nextById = new Map(sessionIds.map((id, idx) => [id, top - idx]));

  useMesh.setState((s) => ({
    sessions: s.sessions.map((item) => {
      const next = nextById.get(item.id);
      if (next === undefined || item.pinned_at === null) return item;
      prevPinnedAt.set(item.id, item.pinned_at);
      optimisticPinnedAt.set(item.id, next);
      return { ...item, pinned_at: next };
    }),
  }));

  return runEpoch(
    async (epoch) => {
      const reply = await invoke({ type: "reorder_pinned_sessions", session_ids: sessionIds });
      if (!isHubEpoch(epoch)) return;
      const checked = expectReply(reply, "sessions");
      useMesh.setState((s) => {
        const liveIds = new Set(s.sessions.map((x) => x.id));
        return {
          sessions: checked.sessions.reduce(
            (acc, incoming) => (liveIds.has(incoming.id) ? upsertFreshSession(acc, incoming) : acc),
            s.sessions,
          ),
        };
      });
    },
    undefined,
    (err, epoch) => {
      if (!isHubEpoch(epoch)) return;
      if (prevPinnedAt.size > 0) {
        useMesh.setState((s) => ({
          sessions: s.sessions.map((item) => {
            if (!prevPinnedAt.has(item.id)) return item;
            // 仅当会话仍处于本次乐观写入的 pinned_at 时回滚，避免复活在途已取消置顶或覆盖更新重排。
            if (item.pinned_at !== optimisticPinnedAt.get(item.id)) return item;
            return { ...item, pinned_at: prevPinnedAt.get(item.id) ?? null };
          }),
        }));
      }
      reportActionError(err);
    },
  );
}
