// 会话相关的用户操作：每个操作只做一件事，失败统一弹出错误提示。

import type {
  ApprovalDecision,
  Command,
  ErrorCode,
  ImageAttachment,
  PermissionMode,
  ProviderKind,
} from "../protocol";
import { refreshCollabIfDirty } from "./collaboration";
import { currentHubEpoch, currentHubGen, invoke, isHubEpoch, isHubGen } from "./connection";
import { claimSyncSeq, nextSyncSeq } from "./hubSync";
import {
  attachDraftSendKey,
  clearSentDraft,
  commitCreatedNewChatDraft,
  prepareNewChatState,
  prependHubDraft,
  readDraftSendKey,
  restoreFailedNewChatDraft,
  stashCurrentNewChat,
} from "./drafts";
import { fail, reportError, toError, unexpected } from "./errors";
import { isNarrowViewport } from "./format";
import { rememberModelPref, toModelPref } from "./modelPrefs";
import { clearPendingModel, setModel } from "./modelSwitch";
import { clearNotificationTarget } from "./notificationTarget";
import { dismissNotifyToastsForSession } from "./notifyToast";
import { scheduleShellCacheWrite } from "./offlineCache";
import {
  addPendingSend,
  afterNextPaint,
  HEAVY_IMAGE_BASE64_CHARS,
  removePendingSend,
  runWithPreDispatchGate,
  schedulePendingSendCleanup,
} from "./pendingSends";
import { resolveLastChoice, usePrefs } from "./prefs";
import {
  awaitQuietReconnectAfterDisconnect,
  isInteractive,
  isQuietReconnecting,
  waitForReconnectIfQuiet,
} from "./reconnectGrace";
import { expectReply, runEpoch } from "./rpc";
import { isStatusBusy } from "./selectors";
import { ensureLoaded, loadEarlier, retryLoadSession } from "./sessionLoad";
import { reorderPinned } from "./sessionOps";
import { markSessionRead as markSessionReadCore } from "./sessionRead";
import { touchTimeline } from "./timelineCache";
import { recordLocalSessionCreated, toast, upsertFreshSession, useMesh } from "./store";
import type { Draft, QueuedMessage } from "./types";

export { ensureLoaded, loadEarlier, reorderPinned, retryLoadSession, setModel };

/** 仅在断线/超时/传输异常等不确定失败时保留幂等键，明确业务拒绝则下次重发生成新键。 */
const UNCERTAIN_SEND_ERRORS: ReadonlySet<ErrorCode> = new Set([
  "timeout",
  "disconnected",
  "transport",
  "unknown",
]);

function makeIdempotencyKey(): string {
  return typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
    ? crypto.randomUUID()
    : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

const run = (task: (epoch: number) => Promise<unknown>) => runEpoch(task, undefined);

/** 按键防重入锁：同一键在飞期间直接返回回落值，结束时自动释放。 */
async function withLock<T>(
  set: Set<string>,
  key: string,
  fallback: T,
  task: () => Promise<T>,
): Promise<T> {
  if (set.has(key)) return fallback;
  set.add(key);
  try {
    return await task();
  } finally {
    set.delete(key);
  }
}

async function invokeWithQuietWait(command: Command, retryOnDisconnect = false) {
  const epoch = currentHubEpoch();
  if (isQuietReconnecting(useMesh.getState())) {
    const recovered = await waitForReconnectIfQuiet(epoch);
    if (!recovered || !isHubEpoch(epoch)) throw fail("disconnected");
  }
  try {
    return await invoke(command);
  } catch (err) {
    // 幂等操作撞上断线临界竞态（RPC 拒绝早于 state_changed 到达 JS）：若进入静默宽限并恢复则无感补发一次。
    if (
      retryOnDisconnect &&
      toError(err).code === "disconnected" &&
      (await awaitQuietReconnectAfterDisconnect(epoch)) &&
      isHubEpoch(epoch)
    ) {
      return await invoke(command);
    }
    throw err;
  }
}

async function mutateWithReply(command: Command, retryOnDisconnect = false) {
  const reply = await invokeWithQuietWait(command, retryOnDisconnect);
  if (reply.type !== "ok" && reply.type !== "session" && reply.type !== "message_accepted") {
    throw unexpected(reply);
  }
  return reply;
}

async function mutate(command: Command, retryOnDisconnect = false): Promise<void> {
  await mutateWithReply(command, retryOnDisconnect);
}

function isBusy(sessionId: string): boolean {
  return isStatusBusy(useMesh.getState().sessions.find((s) => s.id === sessionId)?.status);
}

/** 标记会话已读并实时同步到 Hub（统一经 connection.invoke 发出，便于测试与连接层拦截）。 */
export function markSessionRead(sessionId: string, options?: { allowHidden?: boolean }) {
  return markSessionReadCore(sessionId, { ...options, invokeFn: invoke });
}

export function selectSession(sessionId: string) {
  touchTimeline(sessionId);
  clearNotificationTarget();
  const prev = useMesh.getState();
  if (prev.activeId !== sessionId && !isNarrowViewport() && usePrefs.getState().panelMaximized) {
    usePrefs.getState().set({ panelMaximized: false });
  }
  dismissNotifyToastsForSession(prev.hubId, sessionId);
  useMesh.setState((s) => ({
    ...stashCurrentNewChat(s),
    activeId: sessionId,
    newChat: null,
    mode: "chat",
    narrowView: "chat",
  }));
  const next = useMesh.getState();
  if (next.sessions.length > 0) scheduleShellCacheWrite(next.hubId, next.sessions, sessionId);
  void markSessionRead(sessionId);
  void ensureLoaded(sessionId);
  void refreshCollabIfDirty(sessionId);
}

interface NewSession {
  provider: ProviderKind;
  model: string | null;
  effort: string | null;
  fast: boolean;
  thinking: boolean;
  contextTier?: string | null;
  dir: string | null;
  permission: PermissionMode;
}

/** 尚未发送的对话只是一份本地草稿，不占用 Hub 会话、进程或历史记录。 */
export function openNewChat(
  options: { dir?: string | null; noDir?: boolean; initialDraft?: string } = {},
) {
  clearNotificationTarget();
  const state = useMesh.getState();
  const active = state.sessions.find((s) => s.id === state.activeId);
  const parent = active?.parent_id ? state.sessions.find((s) => s.id === active.parent_id) : active;
  const prefs = usePrefs.getState();
  const last = resolveLastChoice(
    state.hubId ? prefs.lastByHub[state.hubId] : undefined,
    prefs.last,
  );
  const candidate =
    options.dir ??
    last.dir ??
    parent?.cwd ??
    state.sessions.find((s) => !s.archived && !s.parent_id && s.cwd)?.cwd ??
    null;
  const noDir = options.noDir ?? !candidate;
  const dir = noDir ? null : candidate;
  useMesh.setState((s) => ({
    activeId: null,
    mode: "chat",
    narrowView: "chat",
    dialog: null,
    ...prepareNewChatState(s, options, dir, noDir, makeIdempotencyKey),
  }));
}

const startingChats = new Set<string>();

/** 先固定新会话归属，再发送首条消息，等待期间切换会话不会改变投递目标。 */
export async function startChat(key: string, input: NewSession, draft: Draft): Promise<boolean> {
  clearNotificationTarget();
  const state = useMesh.getState();
  if (
    state.newChat?.key !== key ||
    !isInteractive(state) ||
    (!draft.text.trim() && !draft.images.length)
  )
    return false;
  const targetHubId = state.hubId;
  const hubGen = currentHubGen(targetHubId);
  const savedNewChat = state.newChat;
  return withLock(startingChats, key, false, () => {
    let cleared = false;
    if (isHubGen(targetHubId, hubGen)) {
      // 与已有会话保持一致：提交瞬间乐观清空新建草稿，避免等待建会话期间续打文字与已发首句粘连。
      useMesh.setState((s) => {
        const patch = clearSentDraft(s, targetHubId, key, draft);
        if ("drafts" in patch || "hubDrafts" in patch) cleared = true;
        return patch;
      });
    }
    return runEpoch(
      async (epoch) => {
        const reply = expectReply(
          await invokeWithQuietWait(
            {
              type: "create_session",
              provider: input.provider,
              model: input.model,
              effort: input.effort,
              fast: input.fast,
              thinking: input.thinking,
              ...(input.contextTier ? { context_tier: input.contextTier } : {}),
              cwd: input.dir,
              title: null,
              permission: input.permission,
              idempotency_key: key,
            },
            true,
          ),
          "session",
        );
        if (!isHubGen(targetHubId, hubGen)) return false;
        const { type: _t, ...session } = reply;
        if (!isHubEpoch(epoch)) {
          useMesh.setState((s) => {
            const next = commitCreatedNewChatDraft(
              s,
              targetHubId,
              key,
              session.id,
              draft,
              true,
              cleared,
            );
            if (s.hubId !== targetHubId) return next;
            recordLocalSessionCreated(session.id);
            return {
              ...next,
              sessions: upsertFreshSession(s.sessions, session),
              ...(s.newChat?.key === key ? { activeId: session.id, newChat: null } : {}),
            };
          });
          const afterStale = useMesh.getState();
          if (afterStale.hubId === targetHubId && afterStale.sessions.length > 0) {
            scheduleShellCacheWrite(afterStale.hubId, afterStale.sessions, afterStale.activeId);
          }
          return false;
        }
        claimSyncSeq("modelPrefs", nextSyncSeq());
        recordLocalSessionCreated(session.id);
        useMesh.setState((s) => ({
          ...commitCreatedNewChatDraft(s, targetHubId, key, session.id, draft, false, cleared),
          sessions: upsertFreshSession(s.sessions, session),
          modelPrefs: rememberModelPref(s.modelPrefs, session.provider, toModelPref(session)),
          ...(s.newChat?.key === key ? { activeId: session.id, newChat: null } : {}),
        }));
        const afterCreate = useMesh.getState();
        if (afterCreate.hubId === targetHubId && afterCreate.sessions.length > 0) {
          scheduleShellCacheWrite(afterCreate.hubId, afterCreate.sessions, afterCreate.activeId);
        }
        const prefs = usePrefs.getState();
        const prev = resolveLastChoice(
          targetHubId ? prefs.lastByHub[targetHubId] : undefined,
          prefs.last,
        );
        prefs.setLastForHub(targetHubId, {
          permission: input.permission,
          dir: input.dir ?? prev.dir,
        });
        const firstKey = readDraftSendKey(draft) || makeIdempotencyKey();
        const res = await sendMessageWithKey(
          session.id,
          draft.text,
          draft.images,
          false,
          undefined,
          firstKey,
        );
        if (!res.ok && isHubGen(targetHubId, hubGen)) {
          const base: Draft = { text: draft.text, images: draft.images };
          const restored = res.uncertain ? attachDraftSendKey(base, firstKey) : base;
          // 创建成功后发送失败时，在对应 Hub 真实会话里恢复草稿，重试不再创建空会话。
          useMesh.setState((s) => prependHubDraft(s, targetHubId, session.id, restored));
        }
        return res.ok;
      },
      false,
      (err, epoch) => {
        if (cleared && isHubGen(targetHubId, hubGen)) {
          useMesh.setState((s) => restoreFailedNewChatDraft(s, targetHubId, savedNewChat, draft));
        }
        if (isHubEpoch(epoch)) reportError(err);
      },
    );
  });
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
  return runEpoch(async (epoch) => {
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
    if (!isHubEpoch(epoch)) return false;
    const { type: _t, ...session } = reply;
    clearPendingModel(input.sessionId);
    claimSyncSeq("modelPrefs", nextSyncSeq());
    useMesh.setState((s) => ({
      sessions: upsertFreshSession(s.sessions, session),
      modelPrefs: rememberModelPref(s.modelPrefs, session.provider, toModelPref(session)),
    }));
    const afterSwitch = useMesh.getState();
    if (afterSwitch.hubId && afterSwitch.sessions.length > 0) {
      scheduleShellCacheWrite(afterSwitch.hubId, afterSwitch.sessions, afterSwitch.activeId);
    }
    toast("已切换，下一轮自动延续上下文", "check");
    return true;
  }, false);
}

async function sendMessageWithKey(
  sessionId: string,
  text: string,
  images: ImageAttachment[],
  steer: boolean,
  draftSnapshot?: Draft,
  explicitKey?: string,
): Promise<{ ok: boolean; uncertain: boolean }> {
  clearNotificationTarget();
  const body = text.trim();
  if (!body && images.length === 0) return { ok: false, uncertain: false };
  const epoch = currentHubEpoch();
  const targetHubId = useMesh.getState().hubId;
  const hubGen = currentHubGen(targetHubId);
  const idempotencyKey = explicitKey || readDraftSendKey(draftSnapshot) || makeIdempotencyKey();
  let cleared = false;
  if (draftSnapshot && isHubGen(targetHubId, hubGen)) {
    // 发出前立即乐观清空本次发送的草稿，避免等待 RPC 期间新输入与旧文本粘连。
    useMesh.setState((s) => {
      const patch = clearSentDraft(s, targetHubId, sessionId, draftSnapshot);
      if ("drafts" in patch || "hubDrafts" in patch) cleared = true;
      return patch;
    });
  }
  const showOptimistic = !steer && !isBusy(sessionId) && isHubGen(targetHubId, hubGen);
  if (showOptimistic) {
    addPendingSend({ key: idempotencyKey, sessionId, text: body, images, ts: Date.now() });
  }
  const st0 = useMesh.getState();
  if (!st0.timelines[sessionId]?.loaded && st0.sessionLoadErrors[sessionId]) {
    void ensureLoaded(sessionId);
  }
  const restoreDraft = (uncertain: boolean) => {
    if (!cleared || !draftSnapshot || !isHubGen(targetHubId, hubGen)) return;
    const base: Draft = { text: draftSnapshot.text, images: draftSnapshot.images };
    const restored = uncertain ? attachDraftSendKey(base, idempotencyKey) : base;
    useMesh.setState((s) => prependHubDraft(s, targetHubId, sessionId, restored));
  };
  const imageChars = images.reduce((sum, img) => sum + img.data_base64.length, 0);
  const prepare = imageChars >= HEAVY_IMAGE_BASE64_CHARS ? afterNextPaint : null;
  return runWithPreDispatchGate(sessionId, prepare, async () => {
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== targetHubId) {
      if (showOptimistic) removePendingSend(sessionId, idempotencyKey);
      restoreDraft(false);
      return { ok: false, uncertain: false };
    }
    let keepUntilEvent = false;
    try {
      const reply = await mutateWithReply(
        {
          type: "send_message",
          session_id: sessionId,
          text: body,
          images,
          steer,
          idempotency_key: idempotencyKey,
        },
        true,
      );
      keepUntilEvent =
        showOptimistic && !(reply && reply.type === "message_accepted" && reply.queued);
      return { ok: true, uncertain: false };
    } catch (err) {
      const uncertain = UNCERTAIN_SEND_ERRORS.has(toError(err).code);
      restoreDraft(uncertain);
      if (isHubEpoch(epoch)) reportError(err);
      return { ok: false, uncertain };
    } finally {
      if (showOptimistic) {
        if (keepUntilEvent) schedulePendingSendCleanup(sessionId, idempotencyKey);
        else removePendingSend(sessionId, idempotencyKey);
      }
    }
  });
}

export async function send(
  sessionId: string,
  text: string,
  images: ImageAttachment[],
  steer = false,
  draftSnapshot?: Draft,
): Promise<boolean> {
  return (await sendMessageWithKey(sessionId, text, images, steer, draftSnapshot)).ok;
}

const inFlightQueueOps = new Set<string>();

/** 立即发送一条排队消息：原子从队列移除并作为插话/立即发送，防连点重复提交。 */
export function sendQueuedNow(sessionId: string, item: QueuedMessage) {
  return withLock(inFlightQueueOps, `${currentHubEpoch()}:${sessionId}:${item.id}`, undefined, () =>
    run(() =>
      mutate({ type: "promote_queued_message", session_id: sessionId, queue_id: item.id }, true),
    ),
  );
}

/** 撤回一条排队消息：返回服务端下发的完整消息（含原始图片附件），失败或重复点击返回 `null`。 */
export function cancelQueued(sessionId: string, queueId: string): Promise<QueuedMessage | null> {
  return withLock(inFlightQueueOps, `${currentHubEpoch()}:${sessionId}:${queueId}`, null, () =>
    runEpoch<QueuedMessage | null>(async () => {
      const reply = expectReply(
        await invokeWithQuietWait(
          {
            type: "cancel_queued_message",
            session_id: sessionId,
            queue_id: queueId,
          },
          true,
        ),
        "queued_message",
      );
      return reply.message;
    }, null),
  );
}

export const interrupt = (sessionId: string) =>
  run(() => mutate({ type: "interrupt_session", session_id: sessionId }));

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

export function answer(sessionId: string, questionId: string, text: string): Promise<boolean> {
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
            answer: text,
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

export function archive(sessionId: string, archived: boolean) {
  if (archived) clearNotificationTarget();
  return runEpoch(
    () => mutate({ type: "archive_session", session_id: sessionId, archived }),
    undefined,
    (err, epoch) => {
      if (!isHubEpoch(epoch)) return;
      const error = toError(err);
      if (!archived || error.code !== "workspace") return reportError(error);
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
