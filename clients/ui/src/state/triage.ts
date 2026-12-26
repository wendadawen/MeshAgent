// 统一待处理分诊优先级计算、视觉退让分级与最近双会话 MRU 乒乓切换。

import { useMemo } from "react";
import { useMesh } from "./store";
import type { Session } from "./types";

/** 可行动待处理等级：待审批/待回答（含子会话冒泡） > 未读失败 > 未读完成。 */
export type TriageLevel = "waiting" | "error" | "unread";

/** 侧栏会话行的视觉退让分级。 */
export type SessionAttention = TriageLevel | "running" | "idle";

export interface TriageItem {
  session: Session;
  level: TriageLevel;
  rank: number;
  waitingCollab: boolean;
}

const TRIAGE_RANK: Record<TriageLevel, number> = {
  waiting: 0,
  error: 1,
  unread: 2,
};

/** 计算单条顶层会话的可行动待处理等级；已归档或子会话返回 null。 */
function triageInfoOf(
  session: Session,
  waitingParents: ReadonlySet<string>,
): { level: TriageLevel; rank: number; waitingCollab: boolean } | null {
  if (session.archived || session.parent_id) return null;
  const waitingCollab = waitingParents.has(session.id);
  if (session.status === "waiting_approval" || waitingCollab) {
    return { level: "waiting", rank: TRIAGE_RANK.waiting, waitingCollab };
  }
  if (session.status === "error" && session.unread) {
    return { level: "error", rank: TRIAGE_RANK.error, waitingCollab: false };
  }
  if (session.unread) {
    return { level: "unread", rank: TRIAGE_RANK.unread, waitingCollab: false };
  }
  return null;
}

/** 计算侧栏会话行的视觉关注层级（用于视觉退让与高亮前推）。 */
export function attentionOf(
  session: Session,
  waitingCollab: boolean,
  busyCollab = false,
): SessionAttention {
  if (session.archived) return "idle";
  if (session.status === "waiting_approval" || waitingCollab) return "waiting";
  if (session.status === "error" && session.unread) return "error";
  if (session.unread) return "unread";
  if (session.status === "running" || busyCollab) return "running";
  return "idle";
}

/** 汇总全局可行动待处理会话并按优先级 + 最近更新时间排序（排除当前查看的会话及其唯一等待冒泡）。 */
export function computeTriageQueue(
  sessions: readonly Session[],
  excludeId?: string | null,
): TriageItem[] {
  const top: Session[] = [];
  const activeTopIds = new Set<string>();
  for (const s of sessions) {
    if (!s.archived && !s.parent_id) {
      top.push(s);
      activeTopIds.add(s.id);
    }
  }
  const waitingParents = new Set<string>();
  const waitingChildTs = new Map<string, number>();
  const orphanWaiting: Session[] = [];
  for (const s of sessions) {
    if (s.archived || !s.parent_id) continue;
    // 当前正在查看的子会话不应把父会话再次冒成待处理目标，避免跳转到父会话形成死循环。
    if (excludeId && s.id === excludeId) continue;
    if (s.status !== "waiting_approval") continue;
    if (activeTopIds.has(s.parent_id)) {
      waitingParents.add(s.parent_id);
      const prevTs = waitingChildTs.get(s.parent_id) ?? 0;
      if (s.updated_at > prevTs) waitingChildTs.set(s.parent_id, s.updated_at);
    } else {
      orphanWaiting.push(s);
    }
  }
  const items: TriageItem[] = [];
  for (const s of top) {
    if (excludeId && s.id === excludeId) continue;
    const info = triageInfoOf(s, waitingParents);
    if (!info) continue;
    items.push({ session: s, ...info });
  }
  for (const child of orphanWaiting) {
    items.push({
      session: child,
      level: "waiting",
      rank: TRIAGE_RANK.waiting,
      waitingCollab: false,
    });
  }
  const sortTsOf = (item: TriageItem) =>
    Math.max(item.session.updated_at, waitingChildTs.get(item.session.id) ?? 0);
  items.sort((a, b) => a.rank - b.rank || sortTsOf(b) - sortTsOf(a));
  return items;
}

/** 获取除当前会话外的下一条最高优先级待处理会话。 */
export function getNextTriageSession(
  sessions: readonly Session[],
  currentId?: string | null,
): TriageItem | null {
  return computeTriageQueue(sessions, currentId)[0] ?? null;
}

/** 订阅当前 Hub 除本会话外的待处理总数、最高紧急等级与下一跳转目标。 */
export function useTriageSummary(excludeId?: string | null): {
  count: number;
  next: TriageItem | null;
  topLevel: TriageLevel | null;
} {
  const sessions = useMesh((s) => s.sessions);
  return useMemo(() => {
    const queue = computeTriageQueue(sessions, excludeId);
    const next = queue[0] ?? null;
    return {
      count: queue.length,
      next,
      topLevel: next?.level ?? null,
    };
  }, [sessions, excludeId]);
}

const MAX_MRU = 12;
const mruByHub = new Map<string | null, string[]>();

/** 切 Hub 时立即清空 MRU 历史，防止跨 Hub 同名 sessionId 串台跳转。 */
useMesh.subscribe((state, prev) => {
  if (state.hubId !== prev.hubId) {
    mruByHub.clear();
  }
});

/** 记录用户最近访问的会话 ID，供 Ctrl+Tab 快速乒乓切回（按 Hub 隔离）。 */
export function recordMruSession(sessionId: string | null | undefined) {
  if (!sessionId) return;
  const hubId = useMesh.getState().hubId;
  const current = mruByHub.get(hubId) ?? [];
  if (current[0] === sessionId) return;
  const next = [sessionId, ...current.filter((id) => id !== sessionId)];
  mruByHub.set(hubId, next.length > MAX_MRU ? next.slice(0, MAX_MRU) : next);
}

/** 清空 MRU 访问历史（切换 Hub 或单测重置时使用）。 */
export function resetMruSessions() {
  mruByHub.clear();
}

/** 计算 Ctrl+Tab 乒乓切回的目标会话 ID：优先最近访问的其他未归档会话，不足时回落到最近更新的主会话。 */
export function getPingPongTarget(
  sessions: readonly Session[],
  currentId: string | null,
): string | null {
  const hubId = useMesh.getState().hubId;
  const mruIds = mruByHub.get(hubId) ?? [];
  const liveById = new Map<string, Session>();
  for (const s of sessions) {
    if (!s.archived) liveById.set(s.id, s);
  }
  for (const id of mruIds) {
    if (id !== currentId && liveById.has(id)) return id;
  }
  let fallback: Session | null = null;
  for (const s of liveById.values()) {
    if (s.parent_id || s.id === currentId) continue;
    if (!fallback || s.updated_at > fallback.updated_at) fallback = s;
  }
  return fallback?.id ?? null;
}
