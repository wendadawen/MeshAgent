// 新建对话、消息发送与排队消息控制：按幂等键与前置让帧队列保证乱序零重复与失败无损回填。

import type {
  Command,
  ErrorCode,
  ImageAttachment,
  PermissionMode,
  ProviderKind,
} from "../protocol";
import { currentHubEpoch, currentHubGen, invoke, isHubEpoch, isHubGen } from "./connection";
import {
  attachDraftSendKey,
  clearSentDraft,
  commitCreatedNewChatDraft,
  prepareNewChatState,
  prependHubDraft,
  readDraftSendKey,
  restoreFailedNewChatDraft,
} from "./drafts";
import { reportActionError, toError, unexpected } from "./errors";
import { claimSyncSeq, nextSyncSeq } from "./hubSync";
import { rememberModelPref, toModelPref } from "./modelPrefs";
import { clearNotificationTarget } from "./notificationTarget";
import { scheduleShellCacheWrite } from "./offlineCache";
import {
  addPendingSend,
  afterNextPaint,
  HEAVY_IMAGE_BASE64_CHARS,
  removePendingSend,
  runWithPreDispatchGate,
  schedulePendingSendCleanup,
  updatePendingSend,
} from "./pendingSends";
import { resolveLastChoice, usePrefs } from "./prefs";
import { isInteractive } from "./reconnectGrace";
import { expectReply, invokeWithQuietWait, runEpoch, withLock } from "./rpc";
import { isStatusBusy } from "./types";
import { ensureLoaded } from "./sessionLoad";
import { recordLocalSessionCreated, upsertFreshSession } from "./sessionIndex";
import { useMesh } from "./store";
import { resetComposerInserts } from "./ui";
import type { Draft, QueuedMessage } from "./types";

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

async function mutateWithReply(command: Command, retryOnDisconnect = false) {
  const reply = await invokeWithQuietWait(command, retryOnDisconnect, invoke);
  if (reply.type !== "ok" && reply.type !== "session" && reply.type !== "message_accepted") {
    throw unexpected(reply);
  }
  return reply;
}

function isBusy(sessionId: string): boolean {
  return isStatusBusy(useMesh.getState().sessions.find((s) => s.id === sessionId)?.status);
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
  if (prefs.panelMaximized) prefs.set({ panelMaximized: false });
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
  resetComposerInserts();
  useMesh.setState((s) => ({
    activeId: null,
    mode: "chat",
    narrowView: "chat",
    dialog: null,
    fileOpenRequest: null,
    gitCommitRequest: null,
    composerInsert: null,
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
            invoke,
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
        const prefs = usePrefs.getState();
        if (prefs.panelMaximized) prefs.set({ panelMaximized: false });
        if (useMesh.getState().newChat?.key === key) resetComposerInserts();
        useMesh.setState((s) => ({
          ...commitCreatedNewChatDraft(s, targetHubId, key, session.id, draft, false, cleared),
          sessions: upsertFreshSession(s.sessions, session),
          modelPrefs: rememberModelPref(s.modelPrefs, session.provider, toModelPref(session)),
          ...(s.newChat?.key === key
            ? {
                activeId: session.id,
                newChat: null,
                fileOpenRequest: null,
                gitCommitRequest: null,
                composerInsert: null,
              }
            : {}),
        }));
        const afterCreate = useMesh.getState();
        if (afterCreate.hubId === targetHubId && afterCreate.sessions.length > 0) {
          scheduleShellCacheWrite(afterCreate.hubId, afterCreate.sessions, afterCreate.activeId);
        }
        prefs.setLastForHub(targetHubId, {
          permission: input.permission,
          dir: input.dir,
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
        if (isHubEpoch(epoch)) reportActionError(err);
      },
    );
  });
}

export function observedTurnId(sid: string): string | undefined {
  const { timelines, collabs } = useMesh.getState();
  const timeline = timelines[sid];
  const entry = timeline && timeline.open !== null ? timeline.entries[timeline.open] : undefined;
  if (entry?.kind === "turn" && entry.turnId) return entry.turnId;
  for (const children of Object.values(collabs)) {
    const current = children
      .find((c) => c.child_id === sid)
      ?.turns.find((t) => t.status === "running");
    if (current) return current.turn_id;
  }
  return undefined;
}
async function sendMessageWithKey(
  sessionId: string,
  text: string,
  source: ImageAttachment[] | Promise<ImageAttachment[]>,
  steer: boolean,
  draftSnapshot?: Draft,
  explicitKey?: string,
  retryOf?: string,
): Promise<{ ok: boolean; uncertain: boolean }> {
  clearNotificationTarget();
  const turnId = steer ? observedTurnId(sessionId) : retryOf;
  const body = text.trim();
  let images = Array.isArray(source) ? source : [];
  if (!body && Array.isArray(source) && images.length === 0) return { ok: false, uncertain: false };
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
  const showOptimistic = isHubGen(targetHubId, hubGen);
  if (showOptimistic) {
    const mode = steer ? "steer" : isBusy(sessionId) ? "queue" : "send";
    addPendingSend({ key: idempotencyKey, sessionId, text: body, images, ts: Date.now(), mode });
  }
  const st0 = useMesh.getState();
  if (!st0.timelines[sessionId]?.loaded && st0.sessionLoadErrors[sessionId]) {
    void ensureLoaded(sessionId);
  }
  const restoreDraft = (uncertain: boolean) => {
    if (!cleared || !draftSnapshot || !isHubGen(targetHubId, hubGen)) return;
    const base: Draft = { text: draftSnapshot.text, images };
    const restored = uncertain ? attachDraftSendKey(base, idempotencyKey) : base;
    useMesh.setState((s) => prependHubDraft(s, targetHubId, sessionId, restored));
  };
  const imageChars = images.reduce((sum, img) => sum + img.data_base64.length, 0);
  const prepare = !Array.isArray(source)
    ? async () => {
        images = await source.catch(() => []);
        if (showOptimistic) updatePendingSend(sessionId, idempotencyKey, { images });
      }
    : imageChars >= HEAVY_IMAGE_BASE64_CHARS
      ? afterNextPaint
      : null;
  return runWithPreDispatchGate(sessionId, prepare, async () => {
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== targetHubId) {
      if (showOptimistic) removePendingSend(sessionId, idempotencyKey);
      restoreDraft(false);
      return { ok: false, uncertain: false };
    }
    if (!body && images.length === 0) {
      if (showOptimistic) removePendingSend(sessionId, idempotencyKey);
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
          ...(turnId ? { turn_id: turnId } : {}),
          idempotency_key: idempotencyKey,
        },
        true,
      );
      keepUntilEvent = true;
      if (reply.type === "message_accepted" && reply.queued) {
        updatePendingSend(sessionId, idempotencyKey, { mode: "queue" });
      }
      return { ok: true, uncertain: false };
    } catch (err) {
      const uncertain = UNCERTAIN_SEND_ERRORS.has(toError(err).code);
      restoreDraft(uncertain);
      if (isHubEpoch(epoch)) reportActionError(err);
      return { ok: false, uncertain };
    } finally {
      // 同 Hub 重连递增 epoch 不清空 pendingSends，故仅校验 hubId 仍为目标主机并兜底排程清理防气泡永久卡死。
      if (showOptimistic && useMesh.getState().hubId === targetHubId) {
        if (isHubEpoch(epoch) && !keepUntilEvent) removePendingSend(sessionId, idempotencyKey);
        else schedulePendingSendCleanup(sessionId, idempotencyKey);
      }
    }
  });
}

/** 图片还在处理时传 Promise：消息立即显示并清空草稿，图片就绪后再发出。 */
export async function send(
  sessionId: string,
  text: string,
  images: ImageAttachment[] | Promise<ImageAttachment[]>,
  steer = false,
  draftSnapshot?: Draft,
  retryOf?: string,
): Promise<boolean> {
  return (
    await sendMessageWithKey(sessionId, text, images, steer, draftSnapshot, undefined, retryOf)
  ).ok;
}

export const inFlightQueueOps = new Set<string>();

/** 立即发送一条排队消息：原子从队列移除并作为插话/立即发送，防连点重复提交。 */
export function sendQueuedNow(sessionId: string, item: QueuedMessage) {
  return withLock(inFlightQueueOps, `${currentHubEpoch()}:${sessionId}:${item.id}`, undefined, () =>
    runEpoch(
      () =>
        mutateWithReply(
          { type: "promote_queued_message", session_id: sessionId, queue_id: item.id },
          true,
        ),
      undefined,
      (err, epoch) => {
        if (isHubEpoch(epoch)) reportActionError(err);
      },
    ),
  );
}

/** 撤回一条排队消息：返回服务端下发的完整消息（含原始图片附件），失败或重复点击返回 `null`。 */
export function cancelQueued(sessionId: string, queueId: string): Promise<QueuedMessage | null> {
  return withLock(inFlightQueueOps, `${currentHubEpoch()}:${sessionId}:${queueId}`, null, () =>
    runEpoch<QueuedMessage | null>(
      async () => {
        const reply = expectReply(
          await invokeWithQuietWait(
            {
              type: "cancel_queued_message",
              session_id: sessionId,
              queue_id: queueId,
            },
            true,
            invoke,
          ),
          "queued_message",
        );
        return reply.message;
      },
      null,
      (err, epoch) => {
        if (isHubEpoch(epoch)) reportActionError(err);
      },
    ),
  );
}
