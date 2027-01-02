// 会话已读状态同步：单独作为叶子模块供 actions 与 notificationTarget 共用，避免循环依赖。

import type { Command } from "../protocol";
import { isNarrowViewport } from "../lib/format";
import { toError } from "./errors";
import {
  currentHubEpoch,
  invokeWithQuietWait,
  isHubEpoch,
  subscribeHubEpoch,
  withLock,
} from "./rpc";
import { usePrefs } from "./prefs";
import { isViewingSession, useMesh } from "./store";
import type { Session } from "./types";

const markingRead = new Set<string>();

// 阅读意图与用户实际看到的版本绑定。离开聊天不取消，换 Hub 或清库立即作废。
function waitForConnection(epoch: number) {
  return new Promise<void>((resolve) => {
    const check = () => {
      const { connection } = useMesh.getState();
      if (
        isHubEpoch(epoch) &&
        (connection.state === "reconnecting" || connection.state === "connecting")
      )
        return;
      offStore();
      offEpoch();
      resolve();
    };
    const offStore = useMesh.subscribe(check);
    const offEpoch = subscribeHubEpoch(check);
    check();
  });
}

/** 标记会话已读并同步到 Hub。 */
export function markSessionRead(sessionId: string, options?: { allowHidden?: boolean }) {
  const s = useMesh.getState();
  const target = s.sessions.find((x) => x.id === sessionId);
  if (
    !target?.unread ||
    target.archived ||
    !s.hubId ||
    s.connection.state === "disconnected" ||
    (!options?.allowHidden && document.hidden)
  ) {
    return Promise.resolve();
  }
  const epoch = currentHubEpoch();
  const updated_at = target.updated_at;
  return withLock(markingRead, `${epoch}:${sessionId}:${updated_at}`, undefined, async () => {
    const optimistic: Session = { ...target, unread: false };
    useMesh.setState((cur) => ({
      sessions: cur.sessions.map((x) => (x === target ? optimistic : x)),
    }));
    const command: Command = { type: "mark_session_read", session_id: sessionId, updated_at };
    while (isHubEpoch(epoch)) {
      if (useMesh.getState().connection.state !== "connected") await waitForConnection(epoch);
      const cur = useMesh.getState();
      const current = cur.sessions.find((x) => x.id === sessionId);
      if (
        !isHubEpoch(epoch) ||
        cur.hubId !== s.hubId ||
        !current ||
        current.archived ||
        current.updated_at !== updated_at
      )
        return;
      if (cur.connection.state !== "connected") break;
      try {
        const reply = await invokeWithQuietWait(command);
        if (reply.type === "session" && reply.unread && reply.updated_at !== updated_at) break;
        return;
      } catch (err) {
        const code = toError(err).code;
        if (
          (code === "timeout" || code === "disconnected") &&
          useMesh.getState().connection.state === "reconnecting"
        )
          continue;
        break;
      }
    }
    if (isHubEpoch(epoch))
      useMesh.setState((cur) => ({
        sessions: cur.sessions.map((x) => (x === optimistic ? target : x)),
      }));
  });
}

/**
 * 用户主动离开正在看的会话（点别的会话、新建、回列表、进设置）即视为看过。
 * 点系统通知跳转不算：通知只在用户没看着窗口时弹出。
 */
export function markLeftSessionRead(nextId?: string) {
  const s = useMesh.getState();
  const sid = s.activeId;
  if (!sid || sid === nextId || !isViewingSession(s, sid)) return;
  // 弹窗、图片预览或最大化的右侧面板挡着对话时，没看到的回复仍算未读。
  const maximized =
    !isNarrowViewport() && usePrefs.getState().panelMaximized && Boolean(s.panels[sid]?.open);
  if (!s.dialog && !s.lightbox && !maximized) void markSessionRead(sid);
}
