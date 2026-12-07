// 第 6 期 Cursor 风格 `/side` 旁路对话与跨组件输入框引用操作。

import type { ImageAttachment, Session } from "../protocol";
import { ensureLoaded, selectSession } from "./actions";
import { currentHubEpoch, invoke, isHubEpoch } from "./connection";
import { reportError, unexpected } from "./errors";
import { toast, useMesh } from "./store";

function makeIdempotencyKey(): string {
  return typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
    ? crypto.randomUUID()
    : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

/** 打开或重置主会话对应的 `/side` 旁路对话，并在成功后展开旁路抽屉。 */
export async function openSideSession(
  mainSessionId: string,
  reset = false,
): Promise<Session | null> {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({
      type: "open_side_session",
      main_session_id: mainSessionId,
      reset,
    });
    if (!isHubEpoch(epoch)) return null;
    if (reply.type !== "session") throw unexpected(reply);
    const { type: _, ...side } = reply;
    useMesh.setState((s) => ({
      sessions: [side, ...s.sessions.filter((x) => x.id !== side.id)].sort(
        (a, b) => b.updated_at - a.updated_at,
      ),
      sideOpen: { ...s.sideOpen, [mainSessionId]: true },
    }));
    void ensureLoaded(side.id);
    return side;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return null;
  }
}

/** 收起当前主会话的旁路抽屉（不归档旁路会话，下次打开仍可续聊）。 */
export function closeSideDrawer(mainSessionId: string) {
  useMesh.setState((s) => ({
    sideOpen: { ...s.sideOpen, [mainSessionId]: false },
  }));
}

/** 切换旁路抽屉开关：若已展开则收起，否则按需创建/复用并展开。 */
export async function toggleSideDrawer(mainSessionId: string) {
  if (useMesh.getState().sideOpen[mainSessionId]) {
    closeSideDrawer(mainSessionId);
    return;
  }
  await openSideSession(mainSessionId, false);
}

/** 将旁路对话转正为独立顶层会话并立即切过去。 */
export async function promoteSideSession(
  mainSessionId: string,
  sideSessionId: string,
): Promise<boolean> {
  const epoch = currentHubEpoch();
  try {
    const reply = await invoke({ type: "promote_side_session", session_id: sideSessionId });
    if (!isHubEpoch(epoch)) return false;
    if (reply.type !== "session") throw unexpected(reply);
    const { type: _, ...promoted } = reply;
    useMesh.setState((s) => ({
      sessions: [promoted, ...s.sessions.filter((x) => x.id !== promoted.id)].sort(
        (a, b) => b.updated_at - a.updated_at,
      ),
      sideOpen: { ...s.sideOpen, [mainSessionId]: false },
    }));
    selectSession(promoted.id);
    toast("已转正为独立会话");
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}

/** 向指定会话（如旁路对话）发消息，无需切换全局 activeId。 */
export async function sendToSession(
  sessionId: string,
  text: string,
  images: ImageAttachment[] = [],
  steer = false,
): Promise<boolean> {
  const body = text.trim();
  if (!body && images.length === 0) return false;
  try {
    const reply = await invoke({
      type: "send_message",
      session_id: sessionId,
      text: body,
      images,
      steer,
      idempotency_key: makeIdempotencyKey(),
    });
    if (reply.type !== "message_accepted" && reply.type !== "ok") throw unexpected(reply);
    return true;
  } catch (err) {
    reportError(err);
    return false;
  }
}

/** 中断指定会话（如旁路对话）的当前运行回合。 */
export async function interruptSession(sessionId: string): Promise<void> {
  try {
    const reply = await invoke({ type: "interrupt_session", session_id: sessionId });
    if (reply.type !== "ok") throw unexpected(reply);
  } catch (err) {
    reportError(err);
  }
}

/** 切换指定会话（如旁路对话）的模型与思考配置。 */
export async function setSessionModel(
  sessionId: string,
  model: string,
  effort: string | null,
  fast: boolean,
  thinking: boolean,
): Promise<void> {
  try {
    const reply = await invoke({
      type: "set_session_model",
      session_id: sessionId,
      model,
      effort,
      fast,
      thinking,
    });
    if (reply.type !== "session" && reply.type !== "ok") throw unexpected(reply);
  } catch (err) {
    reportError(err);
  }
}

/** 向指定主会话输入框插入一段引用（如文件行号 `` `path:L12` `` 或旁路回复摘要）。 */
export function insertToComposer(sessionId: string, text: string) {
  useMesh.setState((s) => ({
    composerInsert: {
      sessionId,
      text,
      tick: (s.composerInsert?.tick ?? 0) + 1,
    },
    focusTick: s.focusTick + 1,
  }));
}

/** 消费完毕后立即清空脉冲，避免切换会话再切回时反复重插旧引用。 */
export function clearComposerInsert(tick: number) {
  useMesh.setState((s) => (s.composerInsert?.tick === tick ? { composerInsert: null } : s));
}

/** 提取某主会话旁路对话中最新一条完整助手回复（供 `@side` 快速引用）。 */
export function latestSideReply(mainSessionId: string): string | null {
  const state = useMesh.getState();
  const side = state.sessions.find((s) => s.side_of === mainSessionId && !s.archived);
  if (!side) return null;
  const tl = state.timelines[side.id];
  if (!tl) return null;
  for (let i = tl.entries.length - 1; i >= 0; i -= 1) {
    const entry = tl.entries[i];
    if (!entry || entry.kind !== "turn") continue;
    const body = entry.parts
      .filter((p) => p.kind === "text")
      .map((p) => p.text)
      .join("\n")
      .trim();
    if (body) return body;
  }
  return null;
}
