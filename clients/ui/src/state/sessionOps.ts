// 排队消息原地编辑、搁置队列一键恢复与跨会话 SQLite FTS5 全文搜索 RPC。

import { invoke } from "./connection";
import { setQueueHeld } from "./queueMeta";
import { expectReply, runEpoch } from "./rpc";
import type { SessionSearchHit } from "./types";

/** 原地更新排队中的消息正文，不改变原排队位置与图片附件。 */
export function updateQueued(sessionId: string, queueId: string, text: string): Promise<boolean> {
  const trimmed = text.trim();
  return runEpoch(async () => {
    const reply = await invoke({
      type: "update_queued_message",
      session_id: sessionId,
      queue_id: queueId,
      text: trimmed,
    });
    expectReply(reply, "ok");
    return true;
  }, false);
}

/** 恢复搁置态的排队队列（空闲态立即出队启动下一轮）。 */
export function resumeQueue(sessionId: string): Promise<boolean> {
  return runEpoch(async () => {
    const reply = await invoke({ type: "resume_queue", session_id: sessionId });
    expectReply(reply, "ok");
    setQueueHeld(sessionId, false);
    return true;
  }, false);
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
