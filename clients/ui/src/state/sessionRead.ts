// 会话已读状态同步：单独作为叶子模块供 actions 与 notificationTarget 共用，避免循环依赖。

import type { Command, Reply } from "../protocol";
import { currentHubEpoch, invoke as rpcInvoke, isHubEpoch } from "./rpc";
import { useMesh } from "./store";

const markingRead = new Set<string>();

/** 标记会话已读并实时同步到 Hub（乐观消除本地未读态，并广播至其余已连接端）。 */
export async function markSessionRead(
  sessionId: string,
  options?: { allowHidden?: boolean; invokeFn?: (command: Command) => Promise<Reply> },
) {
  const s = useMesh.getState();
  const target = s.sessions.find((x) => x.id === sessionId);
  if (
    !target?.unread ||
    s.connection.state !== "connected" ||
    (!options?.allowHidden && document.hidden)
  ) {
    return;
  }
  const epoch = currentHubEpoch();
  const key = `${epoch}:${sessionId}`;
  if (markingRead.has(key)) return;
  markingRead.add(key);
  const runInvoke = options?.invokeFn ?? rpcInvoke;
  try {
    useMesh.setState((cur) => ({
      sessions: cur.sessions.map((x) => (x.id === sessionId ? { ...x, unread: false } : x)),
    }));
    try {
      await runInvoke({ type: "mark_session_read", session_id: sessionId });
    } catch {
      // 断线或只读端静默忽略，重连后会以 Hub 最新状态为准
      if (isHubEpoch(epoch)) {
        useMesh.setState((cur) => ({
          sessions: cur.sessions.map((x) => (x.id === sessionId ? { ...x, unread: true } : x)),
        }));
      }
    }
  } finally {
    markingRead.delete(key);
  }
}
