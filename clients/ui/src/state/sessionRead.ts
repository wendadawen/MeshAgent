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

const markingRead = new Set<string>();

function rollbackUnread(sessionId: string, epoch: number) {
  if (!isHubEpoch(epoch)) return;
  useMesh.setState((cur) => ({
    sessions: cur.sessions.map((x) => (x.id === sessionId ? { ...x, unread: true } : x)),
  }));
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
  const runInvoke = options?.invokeFn ?? rpcInvoke;
  return withLock(markingRead, `${epoch}:${sessionId}`, undefined, async () => {
    useMesh.setState((cur) => ({
      sessions: cur.sessions.map((x) => (x.id === sessionId ? { ...x, unread: false } : x)),
    }));
    try {
      await invokeWithQuietWait(
        { type: "mark_session_read", session_id: sessionId },
        true,
        runInvoke,
      );
    } catch {
      // 断线或只读端静默忽略，回滚本地未读态并在重连后以 Hub 最新状态为准
      rollbackUnread(sessionId, epoch);
    }
  });
}
