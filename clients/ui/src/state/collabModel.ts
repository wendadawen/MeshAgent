// 协作状态的纯域模型、单调合并归约与分区排序（零仓库与 RPC 依赖，供 store / collabRefresh / collaboration 共用）。

import type { CollabChild, CollabTurn, EventEnvelope, Session } from "../protocol";
import { isStatusBusy } from "./types";

export interface CollabTurnEventsState {
  events: EventEnvelope[];
  hasMore: boolean;
  loading: boolean;
  loaded: boolean;
  error: string | null;
  reqId?: number;
  stale?: boolean;
}

export type ChildState =
  "waiting" | "running" | "preparing" | "watching" | "error" | "interrupted" | "done";

const UNSAFE_KEYS = new Set(["__proto__", "constructor", "prototype"]);
const hasOwn = (obj: object, key: string): boolean =>
  Object.prototype.hasOwnProperty.call(obj, key);
const ownGet = <T>(record: Record<string, T>, key: string): T | undefined =>
  !UNSAFE_KEYS.has(key) && hasOwn(record, key) ? record[key] : undefined;

export const EMPTY_COLLAB: CollabChild[] = [];
export const EMPTY_TURN_EVENTS: EventEnvelope[] = [];

let collabTurnReqSeq = 0;
/** 分配全局单调递增的协作轮次事件请求号，确保断连/漏帧复位后旧在途回包一律被丢弃。 */
export function nextCollabTurnReqId(): number {
  return (collabTurnReqSeq += 1);
}

/** 唯一协作轮次归属键：严格绑定 Hub、父会话、子会话与轮次号。 */
export function collabTurnKey(hubId: string, parentId: string, childId: string, turnId: string) {
  return JSON.stringify([hubId, parentId, childId, turnId]);
}

function sortTurns(turns: readonly CollabTurn[]): CollabTurn[] {
  return [...turns].sort((a, b) => a.round - b.round || a.created_at - b.created_at);
}

export function childState(child: CollabChild): ChildState {
  const active = !child.archived;
  if (active && child.status === "waiting_approval") return "waiting";
  if (active && (child.status === "running" || child.turns.some((t) => t.status === "running"))) {
    return "running";
  }
  // 已创建但还没有轮次：留在活跃区，不显示成已完成。
  if (active && child.turns.length === 0 && child.status !== "error") return "preparing";
  // 子会话仍挂着未触发定时器或运行中后台命令时属于值守中，不得视作已完成。
  if (active && (child.active_bg_tasks ?? 0) > 0) return "watching";
  const last = child.turns.at(-1);
  if (child.status === "error" || last?.status === "error") return "error";
  if (last?.status === "interrupted") return "interrupted";
  return "done";
}

/** 按 turn_id 单调合并轮次状态：不回退终态与已处理时间，终态 done 不被迟到错误文案污染，防 undefined 产生 NaN。 */
function mergeCollabTurn(prev: CollabTurn | undefined, next: CollabTurn): CollabTurn {
  if (!prev) return next;
  const hasPrevEnd = typeof prev.end_seq === "number" && Number.isFinite(prev.end_seq);
  const hasNextEnd = typeof next.end_seq === "number" && Number.isFinite(next.end_seq);
  const merged: CollabTurn = {
    ...prev,
    round: next.round,
    status: prev.status !== "running" ? prev.status : next.status,
    start_seq: prev.start_seq ?? next.start_seq,
    end_seq:
      hasPrevEnd && hasNextEnd
        ? Math.max(prev.end_seq!, next.end_seq!)
        : (prev.end_seq ?? next.end_seq ?? null),
    handled_at: prev.handled_at ?? next.handled_at,
    finished_at: prev.finished_at ?? next.finished_at,
    summary: next.summary ?? prev.summary,
    error: prev.status === "done" ? prev.error : (next.error ?? prev.error),
  };
  return prev.round === merged.round &&
    prev.status === merged.status &&
    prev.start_seq === merged.start_seq &&
    prev.end_seq === merged.end_seq &&
    prev.handled_at === merged.handled_at &&
    prev.finished_at === merged.finished_at &&
    prev.summary === merged.summary &&
    prev.error === merged.error
    ? prev
    : merged;
}

/** 实时与快照统一：迟到的 running / waiting_approval 不能复活已收尾的同一轮；非归档且非已终态回退的 waiting_approval 始终保留。 */
function withTurns(
  child: CollabChild,
  turns: CollabTurn[],
  snapshot = false,
  staleWaiting = false,
): CollabChild {
  let status = child.status;
  if (!child.archived && turns.length) {
    if (turns.some((t) => t.status === "running"))
      status = status === "waiting_approval" ? status : "running";
    else if ((status !== "waiting_approval" || staleWaiting) && (!snapshot || isStatusBusy(status)))
      status = turns.at(-1)?.status === "error" ? "error" : "idle";
  }
  return { ...child, status, turns };
}

/** 按权威快照单调合并已有子会话与轮次状态，并裁剪快照中已不存在的被删子会话与轮次。 */
export function mergeCollabSnapshot(
  prevList: readonly CollabChild[] | undefined,
  incoming: readonly CollabChild[],
): CollabChild[] {
  const prevByChild = new Map(prevList?.map((c) => [c.child_id, c]));
  return incoming.map((child) => {
    const prev = prevByChild.get(child.child_id);
    const prevTurns = new Map((prev?.turns ?? []).map((t) => [t.turn_id, t]));
    const incomingTurns = Array.isArray(child.turns) ? child.turns : [];
    const turns = sortTurns(incomingTurns.map((t) => mergeCollabTurn(prevTurns.get(t.turn_id), t)));
    const prevSettled = Boolean(
      prev &&
      !isStatusBusy(prev.status) &&
      prev.turns.length > 0 &&
      prev.turns.every((t) => t.status !== "running"),
    );
    const incomingStillRunning = incomingTurns.some((t) => t.status === "running");
    const staleWaiting = child.status === "waiting_approval" && prevSettled && incomingStillRunning;
    return withTurns(child, turns, true, staleWaiting);
  });
}

function sessionChild(s: Session, turns: CollabTurn[] = [], activeBgTasks = 0): CollabChild {
  return {
    child_id: s.id,
    title: s.title,
    provider: s.provider,
    model: s.model,
    status: s.status,
    archived: s.archived,
    active_bg_tasks: s.archived ? 0 : activeBgTasks,
    turns,
  };
}

/** 收到 `collab_turn_updated` 时按父/子/轮次单调升级；未知子会话仅标脏等待有限补取。 */
export function applyCollabTurnUpdated(
  state: {
    hubId: string | null;
    sessions: readonly Session[];
    findSession?: (id: string) => Session | undefined;
    collabs: Record<string, CollabChild[]>;
    collabDirty: Record<string, true>;
    collabTurnEvents: Record<string, CollabTurnEventsState>;
  },
  envSessionId: string | null,
  turn: CollabTurn,
) {
  const { parent_id: parentId, child_id: childId, turn_id: turnId } = turn;
  if (!parentId || !childId || !turnId || (envSessionId && envSessionId !== parentId)) return state;
  const list = ownGet(state.collabs, parentId);
  const idx = list?.findIndex((c) => c.child_id === childId) ?? -1;
  let child = idx !== -1 ? list![idx]! : null;
  if (!child) {
    const s = state.findSession
      ? state.findSession(childId)
      : state.sessions.find((x) => x.id === childId);
    if (!s || s.parent_id !== parentId) {
      return ownGet(state.collabDirty, parentId) || UNSAFE_KEYS.has(parentId)
        ? state
        : { ...state, collabDirty: { ...state.collabDirty, [parentId]: true as const } };
    }
    child = sessionChild(s);
  }
  const prevTurns = child.turns ?? [];
  const tIdx = prevTurns.findIndex((t) => t.turn_id === turnId);
  const prevTurn = tIdx === -1 ? undefined : prevTurns[tIdx];
  const merged = mergeCollabTurn(prevTurn, turn);
  if (idx !== -1 && prevTurn === merged) return state;

  let turns: CollabTurn[];
  if (tIdx === -1) {
    const tail = prevTurns.at(-1);
    const inOrder =
      !tail ||
      merged.round > tail.round ||
      (merged.round === tail.round && merged.created_at >= tail.created_at);
    turns = inOrder ? [...prevTurns, merged] : sortTurns([...prevTurns, merged]);
  } else {
    const nextTurns = prevTurns.slice();
    nextTurns[tIdx] = merged;
    const sameOrder =
      prevTurn!.round === merged.round && prevTurn!.created_at === merged.created_at;
    turns = sameOrder ? nextTurns : sortTurns(nextTurns);
  }
  const nextChild = withTurns(child, turns);
  const base = list ?? [];
  let nextList: CollabChild[];
  if (idx === -1) {
    nextList = [...base, nextChild];
  } else {
    nextList = base.slice();
    nextList[idx] = nextChild;
  }

  const collabTurnEvents = invalidateTurnChanges(
    state.collabTurnEvents,
    state.hubId,
    child,
    nextChild,
  );
  // 终态协作事件落到 waiting_approval 时保留当前状态但标脏，等待快照权威对账待审批是否已解除。
  const needsWaitingSync =
    !child.archived &&
    child.status === "waiting_approval" &&
    turn.status !== "running" &&
    turns.every((t) => t.status !== "running");
  const collabDirty =
    needsWaitingSync && !ownGet(state.collabDirty, parentId) && !UNSAFE_KEYS.has(parentId)
      ? { ...state.collabDirty, [parentId]: true as const }
      : state.collabDirty;
  return {
    collabs: { ...state.collabs, [parentId]: nextList },
    collabDirty,
    collabTurnEvents,
  };
}

function staleTurnCache(cached: CollabTurnEventsState): CollabTurnEventsState {
  return { ...cached, loaded: false, ...(cached.loading ? { stale: true } : {}) };
}

export function dropRunningCollabDetails(
  collabs: Record<string, CollabChild[]>,
  events: Record<string, CollabTurnEventsState>,
  hubId: string | null,
  childId: string,
): Record<string, CollabTurnEventsState> {
  let next = events;
  for (const list of Object.values(collabs)) {
    const child = list.find((c) => c.child_id === childId);
    if (child) next = invalidateTurnChanges(next, hubId, undefined, child);
  }
  return next;
}

/** 轮次终态、结束游标和待审批边界改变时，已加载和在途的过程页都要失效。 */
function invalidateTurnChanges(
  events: Record<string, CollabTurnEventsState>,
  hubId: string | null,
  prev: CollabChild | undefined,
  child: CollabChild,
) {
  if (!hubId) return events;
  const before = new Map(prev?.turns.map((t) => [t.turn_id, t]));
  const shifted = (prev?.status === "waiting_approval") !== (child.status === "waiting_approval");
  let next = events;
  for (const turn of child.turns) {
    if (!prev && turn.status !== "running") continue;
    const old = before.get(turn.turn_id);
    if (
      old?.status === turn.status &&
      old.end_seq === turn.end_seq &&
      !(shifted && turn.status === "running")
    )
      continue;
    const key = collabTurnKey(hubId, turn.parent_id, child.child_id, turn.turn_id);
    const cached = ownGet(events, key);
    if (!cached || (!cached.loaded && !cached.loading)) continue;
    if (next === events) next = { ...events };
    next[key] = staleTurnCache(cached);
  }
  return next;
}

export function commitCollabSnapshot(
  hubId: string | null,
  prevList: readonly CollabChild[] | undefined,
  incoming: readonly CollabChild[],
  events: Record<string, CollabTurnEventsState>,
): { collab: CollabChild[]; collabTurnEvents: Record<string, CollabTurnEventsState> } {
  const collab = mergeCollabSnapshot(prevList, incoming);
  if (!hubId || !prevList) return { collab, collabTurnEvents: events };
  const previous = new Map(prevList.map((c) => [c.child_id, c]));
  const kept = new Set(collab.map((c) => c.child_id));
  let collabTurnEvents = events;
  for (const prev of prevList) {
    if (kept.has(prev.child_id)) continue;
    for (const turn of prev.turns) {
      const key = collabTurnKey(hubId, turn.parent_id, prev.child_id, turn.turn_id);
      if (!hasOwn(collabTurnEvents, key)) continue;
      if (collabTurnEvents === events) collabTurnEvents = { ...events };
      delete collabTurnEvents[key];
    }
  }
  for (const child of collab)
    collabTurnEvents = invalidateTurnChanges(
      collabTurnEvents,
      hubId,
      previous.get(child.child_id),
      child,
    );
  return { collab, collabTurnEvents };
}

/** 收到 `session_updated` 时增量同步子会话元数据；拦截旧 updated_at 倒灌复活已终态子会话，进出待审批时作废运行中轮次明细。 */
export function patchCollabOnSessionUpdated(
  collabs: Record<string, CollabChild[]>,
  timelines: Record<string, { loaded: boolean }>,
  session: Session,
  hubId: string | null = null,
  collabTurnEvents: Record<string, CollabTurnEventsState> = {},
  prevUpdatedAt?: number,
): {
  collabs: Record<string, CollabChild[]>;
  collabTurnEvents: Record<string, CollabTurnEventsState>;
  markDirty?: string;
} {
  const same = { collabs, collabTurnEvents };
  const pid = session.parent_id;
  if (!pid || UNSAFE_KEYS.has(pid)) return same;
  if (prevUpdatedAt !== undefined && session.updated_at < prevUpdatedAt) return same;
  const list = ownGet(collabs, pid);
  if (!list && !ownGet(timelines, pid)?.loaded) return same;
  const base = list ?? [];
  const idx = base.findIndex((c) => c.child_id === session.id);
  if (idx === -1) {
    return {
      collabs: {
        ...collabs,
        [pid]: [...base, sessionChild(session)],
      },
      collabTurnEvents,
      // 快照到达前由单条 session_updated 初始化时标脏，确保补拉全部直属子会话。
      ...(!list ? { markDirty: pid } : {}),
    };
  }
  const cur = base[idx]!;
  const curTurns = cur.turns ?? [];
  // 已终态（全部轮次均已结束且当前非活跃）的子会话拒绝更旧或同刻度的忙碌状态倒灌复活。
  const settled =
    curTurns.length > 0 &&
    curTurns.every((t) => t.status !== "running") &&
    !isStatusBusy(cur.status);
  const latestActivity = childLastActivityAt(cur);
  const status =
    settled &&
    !session.archived &&
    isStatusBusy(session.status) &&
    latestActivity > 0 &&
    session.updated_at <= latestActivity
      ? cur.status
      : session.status;
  const nextSession = status === session.status ? session : { ...session, status };
  if (
    cur.title === nextSession.title &&
    cur.provider === nextSession.provider &&
    cur.model === nextSession.model &&
    cur.status === nextSession.status &&
    cur.archived === nextSession.archived
  ) {
    return same;
  }
  const nextChild = sessionChild(nextSession, curTurns, cur.active_bg_tasks ?? 0);
  const nextList = base.slice();
  nextList[idx] = nextChild;
  const crossed = (cur.status === "waiting_approval") !== (nextChild.status === "waiting_approval");
  return {
    collabs: { ...collabs, [pid]: nextList },
    collabTurnEvents: crossed
      ? invalidateTurnChanges(collabTurnEvents, hubId, undefined, nextChild)
      : collabTurnEvents,
  };
}

export function isCollabChild(
  sessions: readonly Session[],
  collabs: Record<string, CollabChild[]>,
  sessionId: string,
  findSession?: (id: string) => Session | undefined,
): boolean {
  const found = findSession ? findSession(sessionId) : sessions.find((x) => x.id === sessionId);
  return found
    ? Boolean(found.parent_id)
    : Object.values(collabs).some((list) => list.some((c) => c.child_id === sessionId));
}

export function summarizeCollab(children: readonly CollabChild[]) {
  const counts = {
    waiting: 0,
    running: 0,
    preparing: 0,
    watching: 0,
    error: 0,
    interrupted: 0,
    done: 0,
  };
  for (const c of children) {
    counts[childState(c)] += 1;
  }
  return {
    ...counts,
    total: children.length,
    hasBusy: counts.running + counts.waiting > 0,
  };
}

const CHILD_STATE_PRIORITY: Record<ChildState, number> = {
  waiting: 0,
  running: 1,
  preparing: 2,
  watching: 3,
  error: 4,
  interrupted: 5,
  done: 6,
};

function childLastActivityAt(child: CollabChild): number {
  let latest = 0;
  for (const turn of child.turns) {
    const ts = turn.finished_at ?? turn.created_at;
    if (ts > latest) latest = ts;
  }
  return latest;
}

/** 单个子协作是否已完全终态、全部轮次均已回执且无活跃后台任务/定时器（或已归档）。未开始的新子会话不算已结清。 */
export function isChildSettledAndHandled(child: CollabChild): boolean {
  if (child.archived) return true;
  if ((child.active_bg_tasks ?? 0) > 0) return false;
  if (isStatusBusy(child.status) || child.turns.length === 0) return false;
  return child.turns.every((t) => t.status !== "running" && t.handled_at !== null);
}

/** 将子协作拆分为「当前待关注批次」与「已结清历史」，并按关注优先级与最近活跃时间倒序排列。 */
export function partitionCollabChildren(children: readonly CollabChild[]): {
  active: CollabChild[];
  history: CollabChild[];
} {
  const active: Array<{ child: CollabChild; index: number }> = [];
  const history: Array<{ child: CollabChild; index: number }> = [];
  children.forEach((child, index) => {
    if (isChildSettledAndHandled(child)) history.push({ child, index });
    else active.push({ child, index });
  });
  const recent = (a: (typeof active)[number], b: (typeof active)[number]) =>
    childLastActivityAt(b.child) - childLastActivityAt(a.child) || b.index - a.index;
  active.sort(
    (a, b) =>
      CHILD_STATE_PRIORITY[childState(a.child)] - CHILD_STATE_PRIORITY[childState(b.child)] ||
      recent(a, b),
  );
  history.sort(recent);
  return {
    active: active.map((item) => item.child),
    history: history.map((item) => item.child),
  };
}

export function isCollabAllSettledAndHandled(children: readonly CollabChild[]): boolean {
  return children.length > 0 && children.every(isChildSettledAndHandled);
}

export function canInterruptChild(parent: Session, child: CollabChild): boolean {
  if (parent.archived || child.archived) return false;
  const state = childState(child);
  return state === "running" || state === "waiting";
}
