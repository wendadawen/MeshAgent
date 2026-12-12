// 会话相关的用户操作：每个操作只做一件事，失败统一弹出错误提示。

import type {
  ApprovalDecision,
  Command,
  ImageAttachment,
  PermissionMode,
  ProviderKind,
  SessionRoster,
} from "../protocol";
import { currentHubEpoch, invoke, isHubEpoch } from "./connection";
import { fail, reportError, toError, unexpected } from "./errors";
import { resolveLastChoice, usePrefs } from "./prefs";
import { isStatusBusy } from "./selectors";
import { loadingBuffers, sortSessions, toast, useMesh } from "./store";
import {
  EMPTY_TIMELINE,
  appendLocal,
  foldEvents,
  prependOlderEvents,
  reconcilePending,
  seedSessionStats,
} from "./timeline";
import type { Entry, QueuedMessage, SlashCommand } from "./types";

const MAX_CACHED_TIMELINES = 24;

function makeIdempotencyKey(): string {
  return typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
    ? crypto.randomUUID()
    : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

function pruneTimelines(
  timelines: Record<string, import("./types").Timeline>,
  keepIds: readonly (string | null | undefined)[],
): Record<string, import("./types").Timeline> {
  const keys = Object.keys(timelines);
  if (keys.length <= MAX_CACHED_TIMELINES) return timelines;
  const keep = new Set(keepIds.filter((id): id is string => Boolean(id)));
  const next: Record<string, import("./types").Timeline> = { ...timelines };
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

function requireActive(): string {
  const id = useMesh.getState().activeId;
  if (!id) throw fail("not_found", "未选择会话");
  return id;
}

function isBusy(sessionId: string): boolean {
  return isStatusBusy(useMesh.getState().sessions.find((s) => s.id === sessionId)?.status);
}

const markingRead = new Set<string>();

/** 标记会话已读并实时同步到 Hub（乐观消除本地未读态，并广播至其余已连接端）。 */
export async function markSessionRead(sessionId: string) {
  const s = useMesh.getState();
  const target = s.sessions.find((x) => x.id === sessionId);
  if (!target?.unread || markingRead.has(sessionId)) return;
  markingRead.add(sessionId);
  const epoch = currentHubEpoch();
  useMesh.setState((cur) => ({
    sessions: cur.sessions.map((x) => (x.id === sessionId ? { ...x, unread: false } : x)),
  }));
  try {
    if (useMesh.getState().connection.state === "connected") {
      await invoke({ type: "mark_session_read", session_id: sessionId });
    }
  } catch {
    // 断线或只读端静默忽略，重连后会以 Hub 最新状态为准
    if (isHubEpoch(epoch)) {
      useMesh.setState((cur) => ({
        sessions: cur.sessions.map((x) => (x.id === sessionId ? { ...x, unread: true } : x)),
      }));
    }
  } finally {
    markingRead.delete(sessionId);
  }
}

export function selectSession(sessionId: string) {
  useMesh.setState({ activeId: sessionId, mode: "chat", narrowView: "chat" });
  void markSessionRead(sessionId);
  void ensureLoaded(sessionId);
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
    const folded = foldEvents(buffered, reconciled);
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
      return {
        timelines: merged,
        queues: { ...s.queues, [sessionId]: latestQueue },
      };
    });
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
  } finally {
    if (isHubEpoch(epoch)) loadingBuffers.delete(sessionId);
  }
}

/** 按当前最早事件序号向前翻页加载更早消息（防并发重复请求、/clear 边界死循环与切 Hub 串台）。 */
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
  roster?: SessionRoster;
}

export async function createSession(input: NewSession): Promise<boolean> {
  const epoch = currentHubEpoch();
  const targetHubId = useMesh.getState().hubId;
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
      ...(input.roster && input.roster.rows.length > 0 ? { roster: input.roster } : {}),
      idempotency_key: makeIdempotencyKey(),
    });
    if (reply.type !== "session") throw unexpected(reply);
    if (!isHubEpoch(epoch)) return false;
    const { type: _t, ...session } = reply;
    useMesh.setState((s) => ({
      sessions: sortSessions([session, ...s.sessions.filter((x) => x.id !== session.id)]),
    }));
    const prefs = usePrefs.getState();
    const prev = resolveLastChoice(
      targetHubId ? prefs.lastByHub[targetHubId] : undefined,
      prefs.last,
    );
    prefs.setLastForHub(targetHubId, { ...input, dir: input.dir ?? prev.dir });
    selectSession(session.id);
    return true;
  } catch (err) {
    reportError(err);
    return false;
  }
}

export async function setSessionRoster(sessionId: string, roster: SessionRoster): Promise<boolean> {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "set_session_roster", session_id: sessionId, roster });
    if (reply.type !== "session") throw unexpected(reply);
    if (!isHubEpoch(epoch)) return false;
    const { type: _t, ...session } = reply;
    useMesh.setState((s) => ({
      sessions: sortSessions([session, ...s.sessions.filter((x) => x.id !== session.id)]),
    }));
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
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
    }));
    toast("已切换，下一轮自动延续上下文", "check");
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}

export async function send(
  text: string,
  images: ImageAttachment[],
  steer = false,
): Promise<boolean> {
  const body = text.trim();
  if (!body && images.length === 0) return false;
  try {
    const sessionId = requireActive();
    await mutate({
      type: "send_message",
      session_id: sessionId,
      text: body,
      images,
      steer,
      idempotency_key: makeIdempotencyKey(),
    });
    return true;
  } catch (err) {
    reportError(err);
    return false;
  }
}

/** 立即发送一条排队消息：原子从队列移除并作为插话/立即发送，避免双 RPC 断线丢消息。 */
export function sendQueuedNow(item: QueuedMessage) {
  return run(async () => {
    const sessionId = requireActive();
    await mutate({ type: "promote_queued_message", session_id: sessionId, queue_id: item.id });
  });
}

export async function cancelQueued(queueId: string): Promise<boolean> {
  try {
    await mutate({ type: "cancel_queued_message", session_id: requireActive(), queue_id: queueId });
    return true;
  } catch (err) {
    reportError(err);
    return false;
  }
}

export function interrupt() {
  return run(() => mutate({ type: "interrupt_session", session_id: requireActive() }));
}

export function decide(sessionId: string, approvalId: string, decision: ApprovalDecision) {
  return run(() =>
    mutate({ type: "respond_approval", session_id: sessionId, approval_id: approvalId, decision }),
  );
}

export function answer(sessionId: string, questionId: string, text: string) {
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
  model: string,
  effort: string | null,
  fast: boolean,
  thinking: boolean,
  contextTier?: string | null,
) {
  return run(async () => {
    const epoch = currentHubEpoch();
    const sessionId = requireActive();
    const provider = useMesh.getState().sessions.find((x) => x.id === sessionId)?.provider;
    await mutate({
      type: "set_session_model",
      session_id: sessionId,
      model,
      effort,
      fast,
      thinking,
      ...(contextTier !== undefined ? { context_tier: contextTier ?? "" } : {}),
    });
    if (provider && isHubEpoch(epoch)) {
      const targetHubId = useMesh.getState().hubId;
      const prefs = usePrefs.getState();
      const prev = resolveLastChoice(
        targetHubId ? prefs.lastByHub[targetHubId] : undefined,
        prefs.last,
      );
      prefs.setLastForHub(targetHubId, {
        ...prev,
        provider,
        model,
        effort,
        fast,
        thinking,
        contextTier: contextTier ?? null,
      });
    }
  });
}

export function setPermission(permission: PermissionMode) {
  return run(() =>
    mutate({ type: "set_session_permission", session_id: requireActive(), permission }),
  );
}

export function rename(sessionId: string, title: string) {
  return run(() => mutate({ type: "rename_session", session_id: sessionId, title }));
}

export async function archive(sessionId: string, archived: boolean) {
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

export function pin(sessionId: string, pinned: boolean) {
  return run(() => mutate({ type: "pin_session", session_id: sessionId, pinned }));
}

export function compact() {
  return run(async () => {
    const sessionId = requireActive();
    if (isBusy(sessionId)) throw fail("session_busy");
    await mutate({ type: "compact_session", session_id: sessionId });
  });
}

export function clear() {
  return run(async () => {
    const sessionId = requireActive();
    if (isBusy(sessionId)) throw fail("session_busy");
    await mutate({ type: "clear_session", session_id: sessionId });
  });
}

export const SLASH_COMMANDS: readonly SlashCommand[] = [
  { name: "/compact", description: "压缩上下文，保留关键摘要" },
  { name: "/clear", description: "清空当前会话的上下文" },
  { name: "/model", description: "切换当前会话使用的模型" },
  { name: "/help", description: "显示可用命令" },
];

const HELP_TEXT = [
  "### 可用命令",
  ...SLASH_COMMANDS.map((c) => `- \`${c.name}\` ${c.description}`),
].join("\n");

/** /help 只在本 Link 显示，不发给 Agent。 */
export function showHelp() {
  const sessionId = useMesh.getState().activeId;
  if (!sessionId) return;
  const ts = Date.now();
  const entries: Entry[] = [
    { kind: "user", key: `help-u${ts}`, ts, text: "/help", images: [] },
    {
      kind: "turn",
      key: `help-t${ts}`,
      ts,
      parts: [{ kind: "text", id: `help${ts}`, text: HELP_TEXT }],
      state: "done",
      error: null,
      finishedAt: null,
      durationMs: 0,
      waitMs: 0,
      provider: null,
      model: null,
      usage: null,
      retry: null,
      compactFrom: null,
      genMs: 0,
      genEstTokens: 0,
      lastStreamAt: null,
      streamSamples: [],
    },
  ];
  useMesh.setState((s) => ({
    timelines: {
      ...s.timelines,
      [sessionId]: appendLocal(s.timelines[sessionId] ?? EMPTY_TIMELINE, entries),
    },
  }));
}
