// 会话相关的用户操作：每个操作只做一件事，失败统一弹出错误提示。

import type {
  ApprovalDecision,
  Command,
  ImageAttachment,
  PermissionMode,
  ProviderKind,
} from "../protocol";
import { detachChild, interruptAll, refreshCollabIfDirty } from "./collaboration";
import { currentHubEpoch, currentHubGen, invoke, isHubEpoch, isHubGen } from "./connection";
import { claimSyncSeq, nextSyncSeq } from "./hubSync";
import {
  clearSentDraft,
  commitCreatedNewChatDraft,
  prepareNewChatState,
  prependHubDraft,
  stashCurrentNewChat,
} from "./drafts";
import { fail, reportError, toError, unexpected } from "./errors";
import { rememberModelPref, toModelPref } from "./modelPrefs";
import { clearNotificationTarget } from "./notificationTarget";
import { resolveLastChoice, usePrefs } from "./prefs";
import { isStatusBusy } from "./selectors";
import { ensureLoaded, loadEarlier } from "./sessionLoad";
import { historyBlockReason, sortSessions, toast, useMesh } from "./store";
import type { ApprovalPart, Draft, QueuedMessage } from "./types";

export { ensureLoaded, loadEarlier };

function makeIdempotencyKey(): string {
  return typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
    ? crypto.randomUUID()
    : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

async function run(task: () => Promise<unknown>) {
  const epoch = currentHubEpoch();
  try {
    await task();
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  }
}

async function mutate(command: Command) {
  const reply = await invoke(command);
  if (reply.type !== "ok" && reply.type !== "session" && reply.type !== "message_accepted") {
    throw unexpected(reply);
  }
}

function isBusy(sessionId: string): boolean {
  return isStatusBusy(useMesh.getState().sessions.find((s) => s.id === sessionId)?.status);
}

const markingRead = new Set<string>();

/** 标记会话已读并实时同步到 Hub（乐观消除本地未读态，并广播至其余已连接端）。 */
export async function markSessionRead(sessionId: string) {
  const s = useMesh.getState();
  const target = s.sessions.find((x) => x.id === sessionId);
  if (!target?.unread || s.connection.state !== "connected" || document.hidden) return;
  const epoch = currentHubEpoch();
  const key = `${epoch}:${sessionId}`;
  if (markingRead.has(key)) return;
  markingRead.add(key);
  useMesh.setState((cur) => ({
    sessions: cur.sessions.map((x) => (x.id === sessionId ? { ...x, unread: false } : x)),
  }));
  try {
    await invoke({ type: "mark_session_read", session_id: sessionId });
  } catch {
    // 断线或只读端静默忽略，重连后会以 Hub 最新状态为准
    if (isHubEpoch(epoch)) {
      useMesh.setState((cur) => ({
        sessions: cur.sessions.map((x) => (x.id === sessionId ? { ...x, unread: true } : x)),
      }));
    }
  } finally {
    markingRead.delete(key);
  }
}

export function selectSession(sessionId: string) {
  clearNotificationTarget();
  useMesh.setState((s) => ({
    ...stashCurrentNewChat(s),
    activeId: sessionId,
    newChat: null,
    mode: "chat",
    narrowView: "chat",
  }));
  void markSessionRead(sessionId);
  void ensureLoaded(sessionId);
  void refreshCollabIfDirty(sessionId);
}

export interface NewSession {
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
    startingChats.has(key) ||
    state.newChat?.key !== key ||
    state.connection.state !== "connected" ||
    (!draft.text.trim() && !draft.images.length)
  )
    return false;
  const epoch = currentHubEpoch();
  const targetHubId = state.hubId;
  const hubGen = currentHubGen(targetHubId);
  startingChats.add(key);
  try {
    const reply = await invoke({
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
    });
    if (reply.type !== "session") throw unexpected(reply);
    if (!isHubGen(targetHubId, hubGen)) return false;
    const { type: _t, ...session } = reply;
    if (!isHubEpoch(epoch)) {
      useMesh.setState((s) => {
        const next = commitCreatedNewChatDraft(s, targetHubId, key, session.id, draft, true);
        if (s.hubId !== targetHubId) return next;
        return {
          ...next,
          sessions: sortSessions([session, ...s.sessions.filter((x) => x.id !== session.id)]),
          ...(s.newChat?.key === key ? { activeId: session.id, newChat: null } : {}),
        };
      });
      return false;
    }
    claimSyncSeq("modelPrefs", nextSyncSeq());
    useMesh.setState((s) => ({
      ...commitCreatedNewChatDraft(s, targetHubId, key, session.id, draft, false),
      sessions: sortSessions([session, ...s.sessions.filter((x) => x.id !== session.id)]),
      modelPrefs: rememberModelPref(s.modelPrefs, session.provider, toModelPref(session)),
      ...(s.newChat?.key === key ? { activeId: session.id, newChat: null } : {}),
    }));
    const prefs = usePrefs.getState();
    const prev = resolveLastChoice(
      targetHubId ? prefs.lastByHub[targetHubId] : undefined,
      prefs.last,
    );
    prefs.setLastForHub(targetHubId, { permission: input.permission, dir: input.dir ?? prev.dir });
    const ok = await send(session.id, draft.text, draft.images);
    if (!ok && isHubGen(targetHubId, hubGen)) {
      // 创建成功后发送失败时，在对应 Hub 真实会话里恢复草稿，重试不再创建空会话。
      useMesh.setState((s) => prependHubDraft(s, targetHubId, session.id, draft));
    }
    return ok;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  } finally {
    startingChats.delete(key);
  }
}

export interface SwitchAgentInput {
  sessionId: string;
  provider: ProviderKind;
  model: string | null;
  effort: string | null;
  fast: boolean;
  thinking: boolean;
  contextTier?: string | null;
}

/** 会话中途无损切换执行 Agent（仅空闲/出错态可用）。 */
export async function switchSessionAgent(input: SwitchAgentInput): Promise<boolean> {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({
      type: "switch_session_agent",
      session_id: input.sessionId,
      provider: input.provider,
      model: input.model,
      effort: input.effort,
      fast: input.fast,
      thinking: input.thinking,
      ...(input.contextTier ? { context_tier: input.contextTier } : {}),
    });
    if (reply.type !== "session") throw unexpected(reply);
    if (!isHubEpoch(epoch)) return false;
    const { type: _t, ...session } = reply;
    claimSyncSeq("modelPrefs", nextSyncSeq());
    useMesh.setState((s) => ({
      sessions: sortSessions([session, ...s.sessions.filter((x) => x.id !== session.id)]),
      modelPrefs: rememberModelPref(s.modelPrefs, session.provider, toModelPref(session)),
    }));
    toast("已切换，下一轮自动延续上下文", "check");
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}

export async function send(
  sessionId: string,
  text: string,
  images: ImageAttachment[],
  steer = false,
  draftSnapshot?: Draft,
): Promise<boolean> {
  clearNotificationTarget();
  const body = text.trim();
  if (!body && images.length === 0) return false;
  const epoch = currentHubEpoch();
  const targetHubId = useMesh.getState().hubId;
  const hubGen = currentHubGen(targetHubId);
  try {
    await mutate({
      type: "send_message",
      session_id: sessionId,
      text: body,
      images,
      steer,
      idempotency_key: makeIdempotencyKey(),
    });
    if (draftSnapshot && isHubGen(targetHubId, hubGen)) {
      useMesh.setState((s) => clearSentDraft(s, targetHubId, sessionId, draftSnapshot));
    }
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}

const inFlightQueueOps = new Set<string>();

/** 立即发送一条排队消息：原子从队列移除并作为插话/立即发送，防连点重复提交。 */
export function sendQueuedNow(sessionId: string, item: QueuedMessage) {
  const opKey = `${currentHubEpoch()}:${sessionId}:${item.id}`;
  if (inFlightQueueOps.has(opKey)) return Promise.resolve();
  inFlightQueueOps.add(opKey);
  return run(() =>
    mutate({ type: "promote_queued_message", session_id: sessionId, queue_id: item.id }),
  ).finally(() => inFlightQueueOps.delete(opKey));
}

export async function cancelQueued(sessionId: string, queueId: string): Promise<boolean> {
  const epoch = currentHubEpoch();
  const opKey = `${epoch}:${sessionId}:${queueId}`;
  if (inFlightQueueOps.has(opKey)) return false;
  inFlightQueueOps.add(opKey);
  try {
    await mutate({ type: "cancel_queued_message", session_id: sessionId, queue_id: queueId });
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  } finally {
    inFlightQueueOps.delete(opKey);
  }
}

export const interrupt = (sessionId: string) =>
  run(() => mutate({ type: "interrupt_session", session_id: sessionId }));

export { interruptAll };

export const detachCollabChild = (parentId: string, childId: string) =>
  detachChild(parentId, childId, selectSession);

function cachedApproval(sessionId: string, approvalId: string) {
  const entries = useMesh.getState().timelines[sessionId]?.entries ?? [];
  for (let i = entries.length - 1; i >= 0; i--) {
    const entry = entries[i];
    if (entry?.kind !== "turn") continue;
    const part = entry.parts.find((p) => p.kind === "approval" && p.id === approvalId);
    if (part?.kind === "approval") return part;
  }
}

/** 只接受当前卡片的决定。点击时重新核对归属、权限和来源，不能信任渲染时的候选列表。 */
export async function decideHistory(
  hubId: string | null,
  sessionId: string,
  approval: ApprovalPart,
  sourceId: string | null,
): Promise<boolean> {
  clearNotificationTarget();
  const epoch = currentHubEpoch();
  const state = useMesh.getState();
  if (
    state.hubId !== hubId ||
    historyBlockReason(state, sessionId) ||
    approval.history !== true ||
    approval.cancelled ||
    approval.decision !== null ||
    cachedApproval(sessionId, approval.id) !== approval
  )
    return false;
  try {
    if (sourceId === null) {
      await mutate({
        type: "respond_approval",
        session_id: sessionId,
        approval_id: approval.id,
        decision: "deny",
      });
    } else {
      if (
        !sourceId ||
        sourceId === sessionId ||
        !state.sessions.some((s) => s.id === sourceId && !s.archived)
      )
        return false;
      await mutate({
        type: "grant_history",
        session_id: sessionId,
        approval_id: approval.id,
        source_session_id: sourceId,
      });
    }
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}

export function decide(sessionId: string, approvalId: string, decision: ApprovalDecision) {
  clearNotificationTarget();
  // 待处理菜单可能仍持有同步前的普通审批，查阅请求只能由专用卡片处理。
  if (cachedApproval(sessionId, approvalId)?.history) return Promise.resolve();
  return run(() =>
    mutate({ type: "respond_approval", session_id: sessionId, approval_id: approvalId, decision }),
  );
}

export function answer(sessionId: string, questionId: string, text: string) {
  clearNotificationTarget();
  return run(() =>
    mutate({
      type: "respond_question",
      session_id: sessionId,
      question_id: questionId,
      answer: text,
    }),
  );
}

export function setModel(
  sessionId: string,
  model: string,
  effort: string | null,
  fast: boolean,
  thinking: boolean,
  contextTier?: string | null,
) {
  return run(async () => {
    const epoch = currentHubEpoch();
    const prev = useMesh.getState().sessions.find((x) => x.id === sessionId);
    const reply = await invoke({
      type: "set_session_model",
      session_id: sessionId,
      model,
      effort,
      fast,
      thinking,
      ...(contextTier !== undefined ? { context_tier: contextTier ?? "" } : {}),
    });
    if (reply.type !== "ok" && reply.type !== "session") throw unexpected(reply);
    if (!isHubEpoch(epoch)) return;
    const nextTier =
      contextTier !== undefined ? contextTier : prev?.model === model ? prev.context_tier : null;
    const target = reply.type === "session" ? reply.provider : prev?.provider;
    const pref =
      reply.type === "session"
        ? toModelPref(reply)
        : toModelPref({ model, effort, fast, thinking, context_tier: nextTier ?? null });
    if (target && pref) claimSyncSeq("modelPrefs", nextSyncSeq());
    const { type: _type, ...updated } = reply;
    useMesh.setState((s) => ({
      ...("id" in updated
        ? {
            sessions: sortSessions([updated, ...s.sessions.filter((x) => x.id !== updated.id)]),
          }
        : {}),
      ...(target && pref ? { modelPrefs: rememberModelPref(s.modelPrefs, target, pref) } : {}),
    }));
  });
}

export const setPermission = (sessionId: string, permission: PermissionMode) =>
  run(() => mutate({ type: "set_session_permission", session_id: sessionId, permission }));

export const rename = (sessionId: string, title: string) =>
  run(() => mutate({ type: "rename_session", session_id: sessionId, title }));

export async function archive(sessionId: string, archived: boolean) {
  if (archived) clearNotificationTarget();
  const epoch = currentHubEpoch();
  try {
    await mutate({ type: "archive_session", session_id: sessionId, archived });
  } catch (err) {
    if (!isHubEpoch(epoch)) return;
    const error = toError(err);
    if (!archived || error.code !== "workspace") return reportError(error);
    const session = useMesh.getState().sessions.find((s) => s.id === sessionId);
    toast(`子会话「${session?.title || sessionId}」归档失败`, "alert", error.detail, "error");
  }
}

export const pin = (sessionId: string, pinned: boolean) =>
  run(() => mutate({ type: "pin_session", session_id: sessionId, pinned }));

export const compact = (sessionId: string) =>
  run(async () => {
    if (isBusy(sessionId)) throw fail("session_busy");
    await mutate({ type: "compact_session", session_id: sessionId });
  });
