// 会话已读状态同步：单独作为叶子模块供 actions 与 notificationTarget 共用，避免循环依赖。

import type { Command, Reply } from "../protocol";
import { isInteractive } from "./reconnectGrace";
import {
  currentHubEpoch,
  invoke as rpcInvoke,
  invokeWithQuietWait,
  isHubEpoch,
  withLock,
} from "./rpc";
import { useMesh } from "./store";
import type { Session } from "./types";

const markingRead = new Set<string>();

function rollbackUnread(
  sessionId: string,
  epoch: number,
  prevUpdatedAt: number,
  optimistic: Session | null,
) {
  if (!isHubEpoch(epoch) || !optimistic) return;
  useMesh.setState((cur) => {
    const idx = cur.sessions.findIndex((x) => x.id === sessionId);
    if (idx < 0) return cur;
    const x = cur.sessions[idx]!;
    // 仅当会话仍未归档、仍停留在本次乐观写入快照且未收到更新权威状态时回滚 unread。
    if (x.archived || x.unread || x.updated_at > prevUpdatedAt || x !== optimistic) return cur;
    const next = cur.sessions.slice();
    next[idx] = { ...x, unread: true };
    return { sessions: next };
  });
}

/** 标记会话已读并实时同步到 Hub（乐观消除本地未读态，静默重连宽限期内等恢复后补发并广播至其余端）。 */
export function markSessionRead(
  sessionId: string,
  options?: { allowHidden?: boolean; invokeFn?: (command: Command) => Promise<Reply> },
) {
  const s = useMesh.getState();
  const target = s.sessions.find((x) => x.id === sessionId);
  if (!target?.unread || !isInteractive(s) || (!options?.allowHidden && document.hidden)) {
    return Promise.resolve();
  }
  const epoch = currentHubEpoch();
  const prevUpdatedAt = target.updated_at;
  const runInvoke = options?.invokeFn ?? rpcInvoke;
  return withLock(markingRead, `${epoch}:${sessionId}`, undefined, async () => {
    let optimistic: Session | null = null;
    useMesh.setState((cur) => {
      const idx = cur.sessions.findIndex((x) => x.id === sessionId);
      if (idx < 0) return cur;
      const x = cur.sessions[idx]!;
      if (!x.unread || x.archived) return cur;
      optimistic = { ...x, unread: false };
      const next = cur.sessions.slice();
      next[idx] = optimistic;
      return { sessions: next };
    });
    if (!optimistic) return;
    try {
      await invokeWithQuietWait(
        { type: "mark_session_read", session_id: sessionId },
        true,
        runInvoke,
      );
    } catch {
      // 断线或只读端静默忽略，仅在无更新权威态时回滚本地未读态
      rollbackUnread(sessionId, epoch, prevUpdatedAt, optimistic);
    }
  });
}
