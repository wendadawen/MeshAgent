// 会话相关的用户操作：每个操作只做一件事，失败统一弹出错误提示。

import type {
  ApprovalDecision,
  Command,
  ImageAttachment,
  PermissionMode,
  ProviderKind,
} from "../protocol";
import {
  applyCollabTurnUpdated,
  detachChild,
  interruptAll,
  mergeCollabSnapshot,
  refreshCollabIfDirty,
} from "./collaboration";
import { currentHubEpoch, currentHubGen, invoke, isHubEpoch, isHubGen } from "./connection";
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
import { historyBlockReason, loadingBuffers, sortSessions, toast, useMesh } from "./store";
import {
  EMPTY_TIMELINE,
  foldEvents,
  prependOlderEvents,
  reconcilePending,
  seedSessionStats,
} from "./timeline";
import type { ApprovalPart, Draft, QueuedMessage, Timeline } from "./types";

const MAX_CACHED_TIMELINES = 24;

function makeIdempotencyKey(): string {
  return typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
    ? crypto.randomUUID()
    : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

function pruneTimelines(
  timelines: Record<string, Timeline>,
  keepIds: readonly (string | null | undefined)[],
): Record<string, Timeline> {
  const keys = Object.keys(timelines);
  if (keys.length <= MAX_CACHED_TIMELINES) return timelines;
  const keep = new Set(keepIds.filter((id): id is string => Boolean(id)));
  const next: Record<string, Timeline> = { ...timelines };
  let excess = keys.length - MAX_CACHED_TIMELINES;
  for (const key of keys) {
    if (excess <= 0) break;
    if (keep.has(key)) continue;
    delete next[key];
    excess -= 1;
  }
  return next;
}

async function run(task: () => Promise<unknown>) {
  try {
    await task();
  } catch (err) {
    reportError(err);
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

/** 首次打开会话时拉取最新一段历史；加载期间到达的实时事件先缓存再补上，按 Hub 代际号丢弃过时回包。 */
export async function ensureLoaded(sessionId: string) {
  const epoch = currentHubEpoch();
  if (
    !useMesh.getState().hubId ||
    useMesh.getState().timelines[sessionId]?.loaded ||
    loadingBuffers.has(sessionId)
  ) {
    return;
  }
  loadingBuffers.set(sessionId, []);
  try {
    const detail = await invoke({
      type: "get_session",
      session_id: sessionId,
      before_seq: null,
      limit: null,
    });
    if (!isHubEpoch(epoch) || detail.type !== "session_detail") return;
    const buffered = loadingBuffers.get(sessionId) ?? [];
    const base = seedSessionStats(foldEvents(detail.events, EMPTY_TIMELINE), detail.stats);
    const reconciled = reconcilePending(base, detail.pending_approvals, detail.pending_questions);
    const folded = foldEvents(
      buffered.filter((e) => e.event.type !== "collab_turn_updated"),
      reconciled,
    );
    let latestQueue = detail.queue;
    for (const env of buffered) {
      if (env.event.type === "queue_updated") latestQueue = env.event.queue;
    }
    const timeline = {
      ...folded,
      loaded: true,
      hasMore: folded.cleared ? false : detail.has_more,
      loadingMore: false,
    };
    useMesh.setState((s) => {
      // 将最新访问的会话移至对象尾端，实现轻量 LRU 淘汰。
      const { [sessionId]: _old, ...rest } = s.timelines;
      const merged = pruneTimelines({ ...rest, [sessionId]: timeline }, [s.activeId, sessionId]);
      if (detail.session.parent_id || detail.collab === undefined) {
        return { timelines: merged, queues: { ...s.queues, [sessionId]: latestQueue } };
      }
      const { [sessionId]: _dirty, ...restDirty } = s.collabDirty;
      let next = {
        collabs: {
          ...s.collabs,
          [sessionId]: mergeCollabSnapshot(s.collabs[sessionId], detail.collab),
        },
        collabDirty: restDirty,
        collabTurnEvents: s.collabTurnEvents,
      };
      for (const env of buffered) {
        if (env.event.type === "collab_turn_updated") {
          next = applyCollabTurnUpdated(
            { hubId: s.hubId, sessions: s.sessions, ...next },
            env.session_id,
            env.event.turn,
          );
        }
      }
      return { timelines: merged, queues: { ...s.queues, [sessionId]: latestQueue }, ...next };
    });
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  } finally {
    if (isHubEpoch(epoch)) loadingBuffers.delete(sessionId);
  }
}

/** 按当前最早事件序号向前翻页加载更早消息（防并发重复请求、清屏边界死循环与切 Hub 串台）。 */
export async function loadEarlier(sessionId: string) {
  const epoch = currentHubEpoch();
  const state = useMesh.getState();
  const current = state.timelines[sessionId];
  if (
    !state.hubId ||
    !current ||
    !current.hasMore ||
    current.cleared ||
    current.loadingMore ||
    current.firstSeq === null
  ) {
    return;
  }
  const beforeSeq = current.firstSeq;
  useMesh.setState((s) => {
    const tl = s.timelines[sessionId];
    return tl ? { timelines: { ...s.timelines, [sessionId]: { ...tl, loadingMore: true } } } : s;
  });
  let applied = false;
  try {
    const detail = await invoke({
      type: "get_session",
      session_id: sessionId,
      before_seq: beforeSeq,
      limit: null,
    });
    if (!isHubEpoch(epoch) || detail.type !== "session_detail") return;
    useMesh.setState((s) => {
      const latest = s.timelines[sessionId];
      if (!latest || latest.firstSeq !== beforeSeq) return s;
      applied = true;
      return {
        timelines: {
          ...s.timelines,
          [sessionId]: prependOlderEvents(detail.events, detail.has_more, latest),
        },
      };
    });
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  } finally {
    if (!applied && isHubEpoch(epoch)) {
      useMesh.setState((s) => {
        const latest = s.timelines[sessionId];
        return latest?.loadingMore
          ? { timelines: { ...s.timelines, [sessionId]: { ...latest, loadingMore: false } } }
          : s;
      });
    }
  }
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

/** 立即发送一条排队消息：原子从队列移除并作为插话/立即发送，避免双 RPC 断线丢消息。 */
export function sendQueuedNow(sessionId: string, item: QueuedMessage) {
  return run(() =>
    mutate({ type: "promote_queued_message", session_id: sessionId, queue_id: item.id }),
  );
}

export async function cancelQueued(sessionId: string, queueId: string): Promise<boolean> {
  const epoch = currentHubEpoch();
  try {
    await mutate({ type: "cancel_queued_message", session_id: sessionId, queue_id: queueId });
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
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
    if (useMesh.getState().hubId === hubId) reportError(err);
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
    const provider = useMesh.getState().sessions.find((x) => x.id === sessionId)?.provider;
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
    const target = reply.type === "session" ? reply.provider : provider;
    const pref =
      reply.type === "session"
        ? toModelPref(reply)
        : toModelPref({ model, effort, fast, thinking, context_tier: contextTier ?? null });
    if (target && pref) {
      useMesh.setState((s) => ({ modelPrefs: rememberModelPref(s.modelPrefs, target, pref) }));
    }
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
