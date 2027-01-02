// 会话相关的用户操作：每个操作只做一件事，失败统一弹出错误提示（发送与队列控制由 sessionSend.ts 承载）。

import type {
  ApprovalDecision,
  QuestionAnswer,
  Command,
  PermissionMode,
  ProviderKind,
} from "../protocol";
import { refreshCollabIfDirty } from "./collabRefresh";
import { currentHubEpoch, invoke, isHubEpoch } from "./connection";
import { stashCurrentNewChat } from "./drafts";
import { fail, reportActionError, toError, unexpected } from "./errors";
import { isNarrowViewport } from "../lib/format";
import { claimSyncSeq, nextSyncSeq } from "./hubSync";
import { rememberModelPref, toModelPref } from "./modelPrefs";
import { beginModelAction, clearPendingModel, isModelActionCurrent, setModel } from "./modelSwitch";
import { clearNotificationTarget } from "./notificationTarget";
import { scheduleShellCacheWrite } from "./offlineCache";
import { usePrefs } from "./prefs";
import { expectReply, invokeWithQuietWait, runEpoch, withLock } from "./rpc";
import { isStatusBusy, type ReturnPoint } from "./types";
import { ensureLoaded, loadEarlier, retryLoadSession } from "./sessionLoad";
import { reorderPinned } from "./sessionOps";
import { markSessionRead as markSessionReadCore } from "./sessionRead";
import {
  observedTurnId,
  cancelQueued,
  openNewChat,
  send,
  sendQueuedNow,
  startChat,
} from "./sessionSend";
import { toast, useMesh } from "./store";
import { sessionById, upsertFreshSession } from "./sessionIndex";
import { touchTimeline } from "./timelineCache";
import { nextReturnStack, setNarrowView, takePendingComposerInsert } from "./ui";

export {
  cancelQueued,
  ensureLoaded,
  loadEarlier,
  openNewChat,
  reorderPinned,
  retryLoadSession,
  send,
  sendQueuedNow,
  setModel,
  startChat,
};

const run = (task: (epoch: number) => Promise<unknown>) =>
  runEpoch(task, undefined, (err, epoch) => {
    if (isHubEpoch(epoch)) reportActionError(err);
  });

async function mutate(command: Command, retryOnDisconnect = false): Promise<void> {
  const reply = await invokeWithQuietWait(command, retryOnDisconnect, invoke);
  if (reply.type !== "ok" && reply.type !== "session" && reply.type !== "message_accepted") {
    throw unexpected(reply);
  }
}

function isBusy(sessionId: string): boolean {
  return isStatusBusy(useMesh.getState().sessions.find((s) => s.id === sessionId)?.status);
}

/** 标记会话已读并实时同步到 Hub（统一经 connection.invoke 发出，便于测试与连接层拦截）。 */
export function markSessionRead(sessionId: string, options?: { allowHidden?: boolean }) {
  return markSessionReadCore(sessionId, { ...options, invokeFn: invoke });
}

export function selectSession(sessionId: string) {
  showSession(sessionId, "chat", nextReturnStack(useMesh.getState(), sessionId));
}

/** 手机返回一层：工作区回对话，对话回到来时的那一处，没有来路就回首页。 */
export function goBack() {
  const s = useMesh.getState();
  if (s.narrowView === "panel") {
    setNarrowView(sessionById(s.sessions, s.activeId) ? "chat" : "list");
    return;
  }
  const at = s.returnStack.findLastIndex((p) => sessionById(s.sessions, p.sessionId));
  const point = s.returnStack[at];
  if (point) showSession(point.sessionId, point.view, s.returnStack.slice(0, at));
  else setNarrowView("list");
}

function showSession(sessionId: string, view: ReturnPoint["view"], returnStack: ReturnPoint[]) {
  touchTimeline(sessionId);
  clearNotificationTarget();
  const prev = useMesh.getState();
  if (prev.activeId !== sessionId && !isNarrowViewport() && usePrefs.getState().panelMaximized) {
    usePrefs.getState().set({ panelMaximized: false });
  }
  const nextInsert =
    prev.activeId !== sessionId && prev.composerInsert?.sessionId !== sessionId
      ? takePendingComposerInsert(sessionId)
      : undefined;
  useMesh.setState((s) => {
    const switching = s.activeId !== sessionId;
    return {
      ...stashCurrentNewChat(s),
      activeId: sessionId,
      newChat: null,
      mode: "chat",
      narrowView: view,
      returnStack,
      // 跨会话切换时清理不属于目标会话的未消费脉冲请求，防止切回原会话幽灵触发。
      ...(switching && s.fileOpenRequest?.sessionId !== sessionId ? { fileOpenRequest: null } : {}),
      ...(switching && s.gitCommitRequest?.sessionId !== sessionId
        ? { gitCommitRequest: null }
        : {}),
      ...(nextInsert !== undefined ? { composerInsert: nextInsert } : {}),
    };
  });
  const next = useMesh.getState();
  if (next.sessions.length > 0) scheduleShellCacheWrite(next.hubId, next.sessions, sessionId);
  void markSessionRead(sessionId);
  void ensureLoaded(sessionId);
  void refreshCollabIfDirty(sessionId);
}

interface SwitchAgentInput {
  sessionId: string;
  provider: ProviderKind;
  model: string | null;
  effort: string | null;
  fast: boolean;
  thinking: boolean;
  contextTier?: string | null;
}

/** 会话中途无损切换执行 Agent（仅空闲/出错态可用）。 */
export function switchSessionAgent(input: SwitchAgentInput): Promise<boolean> {
  const switchSeq = beginModelAction(input.sessionId);
  return runEpoch(
    async (epoch) => {
      const reply = expectReply(
        await invoke({
          type: "switch_session_agent",
          session_id: input.sessionId,
          provider: input.provider,
          model: input.model,
          effort: input.effort,
          fast: input.fast,
          thinking: input.thinking,
          ...(input.contextTier ? { context_tier: input.contextTier } : {}),
        }),
        "session",
      );
      if (!isHubEpoch(epoch) || !isModelActionCurrent(input.sessionId, switchSeq)) return false;
      const { type: _t, ...session } = reply;
      clearPendingModel(input.sessionId, switchSeq);
      const existing = useMesh.getState().sessions.find((s) => s.id === input.sessionId);
      const isFresh = !existing || session.updated_at >= existing.updated_at;
      if (isFresh) claimSyncSeq("modelPrefs", nextSyncSeq());
      useMesh.setState((s) => {
        const nextSessions = upsertFreshSession(s.sessions, session);
        if (nextSessions === s.sessions) return s;
        return {
          sessions: nextSessions,
          modelPrefs: rememberModelPref(s.modelPrefs, session.provider, toModelPref(session)),
        };
      });
      const afterSwitch = useMesh.getState();
      if (afterSwitch.hubId && afterSwitch.sessions.length > 0) {
        scheduleShellCacheWrite(afterSwitch.hubId, afterSwitch.sessions, afterSwitch.activeId);
      }
      toast("已切换，下一轮自动延续上下文", "check");
      return true;
    },
    false,
    (err, epoch) => {
      if (isHubEpoch(epoch)) reportActionError(err);
    },
  );
}

export const interrupt = (sessionId: string) => {
  const id = observedTurnId(sessionId);
  return run(() =>
    mutate({ type: "interrupt_session", session_id: sessionId, ...(id ? { turn_id: id } : {}) }),
  );
};

const inFlightRequests = new Set<string>();

export function decide(
  sessionId: string,
  approvalId: string,
  decision: ApprovalDecision,
  reason?: string,
): Promise<boolean> {
  return withLock(
    inFlightRequests,
    `${currentHubEpoch()}:approval:${sessionId}:${approvalId}`,
    false,
    () => {
      clearNotificationTarget();
      return runEpoch(async () => {
        const note = decision === "deny" ? reason?.trim() || undefined : undefined;
        await mutate(
          {
            type: "respond_approval",
            session_id: sessionId,
            approval_id: approvalId,
            decision,
            ...(note ? { reason: note } : {}),
          },
          true,
        );
        return true;
      }, false);
    },
  );
}

export function answer(
  sessionId: string,
  questionId: string,
  answers: QuestionAnswer[],
): Promise<boolean> {
  return withLock(
    inFlightRequests,
    `${currentHubEpoch()}:question:${sessionId}:${questionId}`,
    false,
    () => {
      clearNotificationTarget();
      return runEpoch(async () => {
        await mutate(
          {
            type: "respond_question",
            session_id: sessionId,
            question_id: questionId,
            answer: answers,
          },
          true,
        );
        return true;
      }, false);
    },
  );
}

export const setPermission = (sessionId: string, permission: PermissionMode) =>
  run(() => mutate({ type: "set_session_permission", session_id: sessionId, permission }));

export const rename = (sessionId: string, title: string) =>
  run(() => mutate({ type: "rename_session", session_id: sessionId, title }));

/** 归档或恢复会话，返回是否成功。 */
export function archive(sessionId: string, archived: boolean): Promise<boolean> {
  if (archived) clearNotificationTarget();
  return runEpoch(
    async () => {
      await mutate({ type: "archive_session", session_id: sessionId, archived });
      return true;
    },
    false,
    (err, epoch) => {
      if (!isHubEpoch(epoch)) return;
      const error = toError(err);
      if (!archived || error.code !== "workspace") return reportActionError(error);
      const session = useMesh.getState().sessions.find((s) => s.id === sessionId);
      const kindLabel = session?.parent_id ? "子会话" : "会话";
      toast(
        `${kindLabel}「${session?.title || sessionId}」归档失败`,
        "alert",
        error.detail,
        "error",
      );
    },
  );
}

export const pin = (sessionId: string, pinned: boolean) =>
  run(() => mutate({ type: "pin_session", session_id: sessionId, pinned }));

export const compact = (sessionId: string) =>
  run(async () => {
    if (isBusy(sessionId)) throw fail("session_busy");
    await mutate({ type: "compact_session", session_id: sessionId });
  });
