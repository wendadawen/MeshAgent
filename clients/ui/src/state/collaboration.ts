// 对话内协作状态与按轮只读回放：复用 useMesh，以 collab_turn_updated 单调升级，按 Hub+父子+轮次隔离。

import type { CollabChild, CollabTurn, EventEnvelope, Session } from "../protocol";
import { errorText, reportError, toError, unexpected } from "./errors";
import { currentHubEpoch, invoke, isHubEpoch } from "./rpc";
import { isStatusBusy } from "./selectors";
import { useMesh } from "./store";

export interface CollabTurnEventsState {
  events: EventEnvelope[];
  hasMore: boolean;
  loading: boolean;
  loaded: boolean;
  error: string | null;
  reqId?: number;
  stale?: boolean;
}

export type ChildState = "waiting" | "running" | "preparing" | "error" | "interrupted" | "done";

export const EMPTY_COLLAB: CollabChild[] = [];
export const EMPTY_TURN_EVENTS: EventEnvelope[] = [];

let reqSeq = 0;
const refreshReqByParent = new Map<string, number>();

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
  const last = child.turns.at(-1);
  if (child.status === "error" || last?.status === "error") return "error";
  if (last?.status === "interrupted") return "interrupted";
  return "done";
}

/** 按 turn_id 单调合并轮次状态：不回退终态与已处理时间，实时事件剥离的 summary/error 保留已有快照。 */
export function mergeCollabTurn(prev: CollabTurn | undefined, next: CollabTurn): CollabTurn {
  if (!prev) return next;
  const merged: CollabTurn = {
    ...prev,
    round: next.round,
    status: prev.status !== "running" ? prev.status : next.status,
    start_seq: prev.start_seq ?? next.start_seq,
    end_seq:
      prev.end_seq !== null && next.end_seq !== null
        ? Math.max(prev.end_seq, next.end_seq)
        : (prev.end_seq ?? next.end_seq),
    handled_at: prev.handled_at ?? next.handled_at,
    finished_at: prev.finished_at ?? next.finished_at,
    summary: next.summary ?? prev.summary,
    error: next.error ?? prev.error,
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

/** 实时与快照统一：迟到的 running / waiting_approval 不能复活已收尾的同一轮。 */
function withTurns(child: CollabChild, turns: CollabTurn[], snapshot = false): CollabChild {
  let status = child.status;
  if (!child.archived && turns.length) {
    if (turns.some((t) => t.status === "running"))
      status = status === "waiting_approval" ? status : "running";
    else if (!snapshot || isStatusBusy(status))
      status = turns.at(-1)?.status === "error" ? "error" : "idle";
  }
  return { ...child, status, turns };
}

/** 将快照与本地已有协作态单调合并，保留补取在途期间到达的实时新轮次与子会话。 */
export function mergeCollabSnapshot(
  prevList: readonly CollabChild[] | undefined,
  incoming: readonly CollabChild[],
): CollabChild[] {
  const prevByChild = new Map(prevList?.map((c) => [c.child_id, c]));
  const seenChildren = new Set<string>();
  const merged = incoming.map((child) => {
    seenChildren.add(child.child_id);
    const prev = prevByChild.get(child.child_id);
    const prevTurns = new Map(prev?.turns.map((t) => [t.turn_id, t]));
    const incomingIds = new Set(child.turns.map((t) => t.turn_id));
    const turns = sortTurns([
      ...child.turns.map((t) => mergeCollabTurn(prevTurns.get(t.turn_id), t)),
      ...(prev?.turns.filter((t) => !incomingIds.has(t.turn_id)) ?? []),
    ]);
    return withTurns(child, turns, true);
  });
  if (prevList) {
    for (const prev of prevList) {
      if (!seenChildren.has(prev.child_id)) merged.push(prev);
    }
  }
  return merged;
}

function sessionChild(s: Session, turns: CollabTurn[] = []): CollabChild {
  return {
    child_id: s.id,
    title: s.title,
    provider: s.provider,
    model: s.model,
    status: s.status,
    archived: s.archived,
    turns,
  };
}

/** 收到 `collab_turn_updated` 时按父/子/轮次单调升级；未知子会话仅标脏等待有限补取。 */
export function applyCollabTurnUpdated(
  state: {
    hubId: string | null;
    sessions: readonly Session[];
    collabs: Record<string, CollabChild[]>;
    collabDirty: Record<string, true>;
    collabTurnEvents: Record<string, CollabTurnEventsState>;
  },
  envSessionId: string | null,
  turn: CollabTurn,
) {
  const { parent_id: parentId, child_id: childId, turn_id: turnId } = turn;
  if (!parentId || !childId || !turnId || (envSessionId && envSessionId !== parentId)) return state;
  const list = state.collabs[parentId];
  const idx = list?.findIndex((c) => c.child_id === childId) ?? -1;
  let child = idx !== -1 ? list![idx]! : null;
  if (!child) {
    const s = state.sessions.find((x) => x.id === childId && x.parent_id === parentId);
    if (!s) {
      return state.collabDirty[parentId]
        ? state
        : { ...state, collabDirty: { ...state.collabDirty, [parentId]: true as const } };
    }
    child = sessionChild(s);
  }
  const tIdx = child.turns.findIndex((t) => t.turn_id === turnId);
  const prevTurn = tIdx === -1 ? undefined : child.turns[tIdx];
  const merged = mergeCollabTurn(prevTurn, turn);
  if (idx !== -1 && prevTurn === merged) return state;

  const turns = sortTurns(
    tIdx === -1 ? [...child.turns, merged] : child.turns.map((t, i) => (i === tIdx ? merged : t)),
  );
  const nextChild = withTurns(child, turns);
  const base = list ?? [];
  const nextList =
    idx === -1 ? [...base, nextChild] : base.map((c, i) => (i === idx ? nextChild : c));

  const collabTurnEvents = invalidateTurnChanges(
    state.collabTurnEvents,
    state.hubId,
    child,
    nextChild,
  );
  return {
    collabs: { ...state.collabs, [parentId]: nextList },
    collabDirty: state.collabDirty,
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
    const cached = events[key];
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
  let collabTurnEvents = events;
  for (const child of collab)
    collabTurnEvents = invalidateTurnChanges(
      collabTurnEvents,
      hubId,
      previous.get(child.child_id),
      child,
    );
  return { collab, collabTurnEvents };
}

/** 收到 `session_updated` 时增量同步子会话元数据；进出待审批时作废运行中轮次明细。 */
export function patchCollabOnSessionUpdated(
  collabs: Record<string, CollabChild[]>,
  timelines: Record<string, { loaded: boolean }>,
  session: Session,
  hubId: string | null = null,
  collabTurnEvents: Record<string, CollabTurnEventsState> = {},
): {
  collabs: Record<string, CollabChild[]>;
  collabTurnEvents: Record<string, CollabTurnEventsState>;
} {
  const same = { collabs, collabTurnEvents };
  const pid = session.parent_id;
  if (!pid) return same;
  const list = collabs[pid];
  if (!list && !timelines[pid]?.loaded) return same;
  const base = list ?? [];
  const idx = base.findIndex((c) => c.child_id === session.id);
  if (idx === -1) {
    return {
      collabs: {
        ...collabs,
        [pid]: [...base, sessionChild(session)],
      },
      collabTurnEvents,
    };
  }
  const cur = base[idx]!;
  if (
    cur.title === session.title &&
    cur.provider === session.provider &&
    cur.model === session.model &&
    cur.status === session.status &&
    cur.archived === session.archived
  ) {
    return same;
  }
  const nextChild = sessionChild(session, cur.turns);
  const crossed = (cur.status === "waiting_approval") !== (session.status === "waiting_approval");
  return {
    collabs: { ...collabs, [pid]: base.map((c, i) => (i === idx ? nextChild : c)) },
    collabTurnEvents: crossed
      ? invalidateTurnChanges(collabTurnEvents, hubId, undefined, nextChild)
      : collabTurnEvents,
  };
}

export function isCollabChild(
  sessions: readonly Session[],
  collabs: Record<string, CollabChild[]>,
  sessionId: string,
): boolean {
  const found = sessions.find((x) => x.id === sessionId);
  return found
    ? Boolean(found.parent_id)
    : Object.values(collabs).some((list) => list.some((c) => c.child_id === sessionId));
}

export function summarizeCollab(children: readonly CollabChild[]) {
  const counts = { waiting: 0, running: 0, preparing: 0, error: 0, interrupted: 0, done: 0 };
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
  error: 3,
  interrupted: 4,
  done: 5,
};

export function childLastActivityAt(child: CollabChild): number {
  let latest = 0;
  for (const turn of child.turns) {
    const ts = turn.finished_at ?? turn.created_at;
    if (ts > latest) latest = ts;
  }
  return latest;
}

/** 单个子协作是否已完全终态且全部轮次均已回执（或已归档）。未开始的新子会话不算已结清。 */
export function isChildSettledAndHandled(child: CollabChild): boolean {
  if (child.archived) return true;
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

export function canInterruptAll(session: Session, children: readonly CollabChild[]): boolean {
  return !session.archived && !session.parent_id && summarizeCollab(children).hasBusy;
}

export function canInterruptChild(parent: Session, child: CollabChild): boolean {
  if (parent.archived || parent.parent_id !== null || child.archived) return false;
  const state = childState(child);
  return state === "running" || state === "waiting";
}

/** 仅在重连或脏状态时有限补取一次协作快照（limit=1），绝不覆盖草稿或时间线。 */
export async function refreshCollabIfDirty(parentId: string, expectedEpoch?: number) {
  const epoch = expectedEpoch ?? currentHubEpoch();
  const state = useMesh.getState();
  const hubId = state.hubId;
  if (
    !hubId ||
    !isHubEpoch(epoch) ||
    state.connection.state !== "connected" ||
    !state.collabDirty[parentId]
  ) {
    return;
  }
  const reqKey = `${epoch}:${parentId}`;
  const reqId = (reqSeq += 1);
  refreshReqByParent.set(reqKey, reqId);
  useMesh.setState((s) => {
    const { [parentId]: _removed, ...rest } = s.collabDirty;
    return { collabDirty: rest };
  });
  try {
    const reply = await invoke({
      type: "get_session",
      session_id: parentId,
      before_seq: null,
      limit: 1,
    });
    if (
      !isHubEpoch(epoch) ||
      useMesh.getState().hubId !== hubId ||
      refreshReqByParent.get(reqKey) !== reqId
    )
      return;
    if (reply.type !== "session_detail" || reply.session.parent_id !== null) return;
    useMesh.setState((s) => {
      const next = commitCollabSnapshot(
        s.hubId,
        s.collabs[parentId],
        reply.collab ?? [],
        s.collabTurnEvents,
      );
      return {
        collabs: { ...s.collabs, [parentId]: next.collab },
        collabTurnEvents: next.collabTurnEvents,
      };
    });
  } catch {
    if (
      isHubEpoch(epoch) &&
      useMesh.getState().hubId === hubId &&
      refreshReqByParent.get(reqKey) === reqId
    ) {
      useMesh.setState((s) => ({ collabDirty: { ...s.collabDirty, [parentId]: true } }));
    }
  } finally {
    if (refreshReqByParent.get(reqKey) === reqId) refreshReqByParent.delete(reqKey);
  }
}

/** 展开轮次时按 Hub+父子+轮次只读拉取过程事件（绝不消费 handled_at 或触发命令）。 */
export async function loadCollabTurnEvents(
  parentId: string,
  childId: string,
  turnId: string,
  options: { more?: boolean; force?: boolean } = {},
) {
  const epoch = currentHubEpoch();
  const state = useMesh.getState();
  const hubId = state.hubId;
  if (!hubId || state.connection.state !== "connected") return;
  const key = collabTurnKey(hubId, parentId, childId, turnId);
  const existing = state.collabTurnEvents[key];
  if (existing?.loading) return;
  const afterSeq = options.more
    ? existing?.hasMore
      ? (existing.events.at(-1)?.seq ?? null)
      : null
    : null;
  if (options.more ? afterSeq === null : !options.force && existing?.loaded) return;

  const reqId = (reqSeq += 1);
  useMesh.setState((s) => {
    const cur = s.collabTurnEvents[key];
    return {
      collabTurnEvents: {
        ...s.collabTurnEvents,
        [key]: {
          events: cur?.events ?? [],
          hasMore: cur?.hasMore ?? false,
          loading: true,
          loaded: cur?.loaded ?? false,
          error: null,
          reqId,
          stale: false,
        },
      },
    };
  });
  try {
    const reply = await invoke({
      type: "get_collab_turn_events",
      parent_id: parentId,
      child_id: childId,
      turn_id: turnId,
      ...(afterSeq !== null ? { after_seq: afterSeq } : {}),
    });
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) return;
    if (reply.type !== "collab_turn_events") throw unexpected(reply);
    const owned = reply.events.filter((e) => !e.session_id || e.session_id === childId);
    useMesh.setState((s) => {
      const cur = s.collabTurnEvents[key];
      if (cur?.reqId !== reqId) return s;
      const bySeq = new Map<number, EventEnvelope>();
      for (const e of options.more ? cur.events : []) bySeq.set(e.seq, e);
      for (const e of owned) bySeq.set(e.seq, e);
      const events = [...bySeq.values()].sort((a, b) => a.seq - b.seq);
      return {
        collabTurnEvents: {
          ...s.collabTurnEvents,
          [key]: {
            events,
            hasMore: reply.has_more,
            loading: false,
            loaded: !cur.stale,
            error: null,
            reqId,
            stale: false,
          },
        },
      };
    });
  } catch (err) {
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) return;
    const message = errorText(toError(err));
    useMesh.setState((s) => {
      const cur = s.collabTurnEvents[key];
      return cur?.reqId === reqId
        ? {
            collabTurnEvents: {
              ...s.collabTurnEvents,
              [key]: { ...cur, loading: false, error: message },
            },
          }
        : s;
    });
  } finally {
    useMesh.setState((s) => {
      const cur = s.collabTurnEvents[key];
      if (!cur || !cur.loading || cur.reqId !== reqId) return s;
      return {
        collabTurnEvents: {
          ...s.collabTurnEvents,
          [key]: { ...cur, loading: false },
        },
      };
    });
  }
}

export async function interruptAll(sessionId: string): Promise<boolean> {
  const epoch = currentHubEpoch();
  if (!useMesh.getState().hubId) return false;
  try {
    const reply = await invoke({ type: "interrupt_session_all", session_id: sessionId });
    if (reply.type !== "ok") throw unexpected(reply);
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}
