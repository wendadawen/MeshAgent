// 新建对话、消息发送与排队消息控制：按幂等键与前置让帧队列保证乱序零重复与失败无损回填。

import type { ErrorCode, ImageAttachment, PermissionMode, ProviderKind } from "../protocol";
import { currentHubEpoch, currentHubGen, isHubEpoch, isHubGen } from "./connection";
import {
  clearSentDraft,
  commitCreatedNewChatDraft,
  hasDraft,
  markUnsent,
  prependHubDraft,
  resendKeyOf,
} from "./drafts";
import { loadNewChat } from "./draftPersistence";
import { reportActionError, toError } from "./errors";
import { claimSyncSeq, nextSyncSeq } from "./hubSync";
import { rememberModelPref, toModelPref } from "./modelPrefs";
import { clearNotificationTarget } from "./notificationTarget";
import { scheduleShellCacheWrite } from "./offlineCache";
import {
  addPendingSend,
  afterNextPaint,
  failPendingSend,
  forgetSteer,
  HEAVY_IMAGE_BASE64_CHARS,
  patchPendingSend,
  rememberSteer,
  runWithPreDispatchGate,
} from "./pendingSends";
import { resolveLastChoice, usePrefs } from "./prefs";
import { isInteractive } from "./reconnectGrace";
import { expectReply, invokeWithQuietWait, newIdempotencyKey, runEpoch, withLock } from "./rpc";
import { isStatusBusy, NEW_CHAT_KEY } from "./types";
import { ensureLoaded } from "./sessionLoad";
import { markLeftSessionRead } from "./sessionRead";
import { recordLocalSessionCreated, upsertFreshSession } from "./sessionIndex";
import { useMesh } from "./store";
import { resetComposerInserts } from "./ui";
import type { Draft, NewChatDraft, QueuedMessage } from "./types";

/** 仅在断线/超时/传输异常等不确定失败时保留幂等键，明确业务拒绝则下次重发生成新键。 */
const UNCERTAIN_SEND_ERRORS: ReadonlySet<ErrorCode> = new Set([
  "timeout",
  "disconnected",
  "transport",
  "unknown",
]);

export function isBusy(sessionId: string): boolean {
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

/** 打开新建会话页：写过内容的草稿连同所选项原样恢复，指定了目录时只换目录。 */
export function openNewChat(options: { dir?: string | null; noDir?: boolean } = {}) {
  markLeftSessionRead();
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
  const saved =
    state.newChat ??
    (state.hubId && hasDraft(state.drafts[NEW_CHAT_KEY]) ? loadNewChat(state.hubId) : undefined);
  const explicit = options.dir !== undefined || options.noDir !== undefined;
  const candidate =
    options.dir ??
    last.dir ??
    parent?.cwd ??
    state.sessions.find((s) => !s.archived && !s.parent_id && s.cwd)?.cwd ??
    null;
  const noDir = options.noDir ?? !candidate;
  const dir = noDir ? null : candidate;
  const moved = explicit && saved && (saved.dir !== dir || saved.noDir !== noDir);
  // 换目录等于重开一页：页面据 `id` 重新校验目录，文字和图片仍在同一份草稿里。
  const newChat: NewChatDraft =
    saved && !moved ? saved : { ...saved, key: NEW_CHAT_KEY, id: newIdempotencyKey(), dir, noDir };
  resetComposerInserts();
  useMesh.setState({
    activeId: null,
    returnStack: [],
    mode: "chat",
    narrowView: "chat",
    dialog: null,
    fileOpenRequest: null,
    gitCommitRequest: null,
    composerInsert: null,
    newChat,
  });
}

const startingChats = new Set<string>();

/** 先固定新会话归属，再发送首条消息，等待期间切换会话不会改变投递目标。 */
export async function startChat(
  id: string,
  input: NewSession,
  draft: Draft,
  takeImages?: () => Promise<ImageAttachment[]> | null,
): Promise<boolean> {
  clearNotificationTarget();
  const state = useMesh.getState();
  if (
    state.newChat?.id !== id ||
    !isInteractive(state) ||
    (!draft.text.trim() && !draft.images.length && !takeImages)
  )
    return false;
  const targetHubId = state.hubId;
  const hubGen = currentHubGen(targetHubId);
  return withLock(startingChats, id, false, () => {
    // 点发送时还没处理完的图片跟着首条消息走，失败时连同它们一起放回。
    const processing = takeImages?.() ?? null;
    let whole = draft;
    let cleared = false;
    if (isHubGen(targetHubId, hubGen)) {
      // 与已有会话保持一致：提交瞬间乐观清空新建草稿，避免等待建会话期间续打文字与已发首句粘连。
      useMesh.setState((s) => {
        const patch = clearSentDraft(s, targetHubId, NEW_CHAT_KEY, draft);
        if ("drafts" in patch || "hubDrafts" in patch) cleared = true;
        return patch;
      });
    }
    const putBack = () => {
      if (cleared && isHubGen(targetHubId, hubGen)) {
        useMesh.setState((s) => prependHubDraft(s, targetHubId, NEW_CHAT_KEY, whole));
      }
    };
    return runEpoch(
      async (epoch) => {
        if (processing) {
          whole = { ...draft, images: await processing };
          // 图片处理失败后什么都不剩，就不建空会话；等待期间换了 Hub 则原样放回。
          if (!isHubEpoch(epoch) || (!whole.text.trim() && !whole.images.length)) {
            putBack();
            return false;
          }
        }
        const reply = expectReply(
          await invokeWithQuietWait({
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
            idempotency_key: id,
          }),
          "session",
        );
        if (!isHubGen(targetHubId, hubGen)) return false;
        const { type: _t, ...session } = reply;
        if (!isHubEpoch(epoch)) {
          useMesh.setState((s) => {
            const next = commitCreatedNewChatDraft(s, targetHubId, id, session.id, whole);
            if (s.hubId !== targetHubId) return next;
            recordLocalSessionCreated(session.id);
            return {
              ...next,
              sessions: upsertFreshSession(s.sessions, session),
              ...(s.newChat?.id === id ? { activeId: session.id, newChat: null } : {}),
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
        if (useMesh.getState().newChat?.id === id) resetComposerInserts();
        useMesh.setState((s) => ({
          ...commitCreatedNewChatDraft(s, targetHubId, id, session.id),
          sessions: upsertFreshSession(s.sessions, session),
          modelPrefs: rememberModelPref(s.modelPrefs, session.provider, toModelPref(session)),
          ...(s.newChat?.id === id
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
        const firstKey = (!processing && resendKeyOf(draft)) || newIdempotencyKey();
        const res = await sendMessageWithKey(
          session.id,
          draft.text,
          whole.images,
          false,
          undefined,
          firstKey,
        );
        if (!res.ok && isHubGen(targetHubId, hubGen)) {
          const restored = res.uncertain ? markUnsent(whole, firstKey) : whole;
          // 创建成功后发送失败时，在对应 Hub 真实会话里恢复草稿，重试不再创建空会话。
          useMesh.setState((s) => prependHubDraft(s, targetHubId, session.id, restored));
        }
        return res.ok;
      },
      false,
      (err, epoch) => {
        putBack();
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
/** 输入框里的图片可能还在压缩，允许稍后就绪。 */
type SendImages = ImageAttachment[] | Promise<ImageAttachment[]>;

async function sendMessageWithKey(
  sessionId: string,
  text: string,
  images: SendImages,
  steer: boolean,
  draftSnapshot?: Draft,
  explicitKey?: string,
  retryOf?: string,
): Promise<{ ok: boolean; uncertain: boolean }> {
  clearNotificationTarget();
  const turnId = steer ? observedTurnId(sessionId) : retryOf;
  const body = text.trim();
  let ready = Array.isArray(images) ? images : [];
  if (!body && Array.isArray(images) && ready.length === 0) return { ok: false, uncertain: false };
  const epoch = currentHubEpoch();
  const targetHubId = useMesh.getState().hubId;
  const hubGen = currentHubGen(targetHubId);
  // 还有图片在处理时内容已和超时那次不同，不能沿用原键。
  const reusable = Array.isArray(images) && draftSnapshot ? resendKeyOf(draftSnapshot) : undefined;
  const sendKey = explicitKey ?? reusable ?? newIdempotencyKey();
  let cleared = false;
  if (draftSnapshot && isHubGen(targetHubId, hubGen)) {
    // 发出前立即乐观清空本次发送的草稿，避免等待 RPC 期间新输入与旧文本粘连。
    useMesh.setState((s) => {
      const patch = clearSentDraft(s, targetHubId, sessionId, draftSnapshot);
      if ("drafts" in patch || "hubDrafts" in patch) cleared = true;
      return patch;
    });
  }
  if (isHubGen(targetHubId, hubGen)) {
    const mode = steer ? "steer" : isBusy(sessionId) ? "queue" : "send";
    addPendingSend({ key: sendKey, sessionId, text: body, images: ready, ts: Date.now(), mode });
  }
  const st0 = useMesh.getState();
  if (!st0.timelines[sessionId]?.loaded && st0.sessionLoadErrors[sessionId]) {
    void ensureLoaded(sessionId);
  }
  const restoreDraft = (uncertain: boolean) => {
    if (!cleared || !draftSnapshot || !isHubGen(targetHubId, hubGen)) return;
    const unsent = { text: draftSnapshot.text, images: ready };
    const restored = uncertain ? markUnsent(unsent, sendKey) : unsent;
    useMesh.setState((s) => prependHubDraft(s, targetHubId, sessionId, restored));
  };
  const heavy = (list: ImageAttachment[]) =>
    list.reduce((sum, img) => sum + img.data_base64.length, 0) >= HEAVY_IMAGE_BASE64_CHARS;
  const prepare = Array.isArray(images)
    ? heavy(images)
      ? afterNextPaint
      : null
    : async () => {
        ready = await images.catch(() => []);
        patchPendingSend(sessionId, sendKey, { images: ready });
        if (heavy(ready)) await afterNextPaint();
      };
  return runWithPreDispatchGate(sessionId, prepare, async () => {
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== targetHubId) {
      failPendingSend(sessionId, sendKey);
      restoreDraft(false);
      return { ok: false, uncertain: false };
    }
    if (!body && ready.length === 0) {
      failPendingSend(sessionId, sendKey);
      return { ok: false, uncertain: false };
    }
    if (steer) rememberSteer(sendKey, sessionId, body, ready);
    try {
      const reply = expectReply(
        await invokeWithQuietWait({
          type: "send_message",
          session_id: sessionId,
          text: body,
          images: ready,
          steer,
          ...(turnId ? { turn_id: turnId } : {}),
          idempotency_key: sendKey,
        }),
        "message_accepted",
      );
      patchPendingSend(sessionId, sendKey, {
        accepted: true,
        ...(reply.queued ? { mode: "queue" } : {}),
      });
      if (reply.queued) forgetSteer(sendKey);
      return { ok: true, uncertain: false };
    } catch (err) {
      // 回包丢了，但 Hub 已经把这条消息推回来：就是发送成功。
      if (failPendingSend(sessionId, sendKey)) return { ok: true, uncertain: false };
      const uncertain = UNCERTAIN_SEND_ERRORS.has(toError(err).code);
      if (!uncertain) forgetSteer(sendKey);
      restoreDraft(uncertain);
      if (isHubEpoch(epoch)) reportActionError(err);
      return { ok: false, uncertain };
    }
  });
}

/** 发送消息。图片还在处理时可传 Promise：消息先显示，图片就绪后再发，后发的消息不会抢先。 */
export async function send(
  sessionId: string,
  text: string,
  images: SendImages,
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
    runEpoch(async () => {
      const reply = await invokeWithQuietWait({
        type: "promote_queued_message",
        session_id: sessionId,
        queue_id: item.id,
        idempotency_key: newIdempotencyKey(),
      });
      expectReply(reply, "message_accepted");
    }, undefined),
  );
}

/** 撤回一条排队消息：返回服务端下发的完整消息（含原始图片附件），失败或重复点击返回 `null`。 */
export function cancelQueued(sessionId: string, queueId: string): Promise<QueuedMessage | null> {
  return withLock(inFlightQueueOps, `${currentHubEpoch()}:${sessionId}:${queueId}`, null, () =>
    runEpoch<QueuedMessage | null>(async () => {
      const reply = await invokeWithQuietWait({
        type: "cancel_queued_message",
        session_id: sessionId,
        queue_id: queueId,
        idempotency_key: newIdempotencyKey(),
      });
      return expectReply(reply, "queued_message").message;
    }, null),
  );
}
