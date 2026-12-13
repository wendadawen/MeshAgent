// 对话内协作状态与按轮只读回放：复用 useMesh，以 collab_turn_updated 单调升级，按 Hub+父子+轮次隔离。

import type { CollabChild, CollabTurn, EventEnvelope, Session } from "../protocol";
import { currentHubEpoch, invoke, isHubEpoch } from "./connection";
import { errorText, reportError, toError, unexpected } from "./errors";
import { isStatusBusy } from "./selectors";
import { sortSessions, toast, useMesh } from "./store";

export interface CollabTurnEventsState {
  events: EventEnvelope[];
  hasMore: boolean;
  loading: boolean;
  loaded: boolean;
  error: string | null;
  reqId?: number;
  stale?: boolean;
}

export type ChildState = "waiting" | "running" | "error" | "interrupted" | "done";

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
  const attached = !child.detached && !child.archived;
  if (attached && child.status === "waiting_approval") return "waiting";
  if (attached && (child.status === "running" || child.turns.some((t) => t.status === "running"))) {
    return "running";
  }
  const last = child.turns.at(-1);
  if (child.status === "error" || last?.status === "error") return "error";
  if (last?.status === "interrupted") return "interrupted";
  return "done";
}

function markDetached(child: CollabChild): CollabChild {
  const turns = child.turns.map((t) =>
    t.status === "running" ? { ...t, status: "interrupted" as const } : t,
  );
  return {
    ...child,
    detached: true,
    status: turns.at(-1)?.status === "error" ? "error" : "idle",
    turns,
  };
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
    const attached = !child.detached && !child.archived;
    const status =
      attached && turns.some((t) => t.status === "running")
        ? child.status === "waiting_approval"
          ? "waiting_approval"
          : "running"
        : child.status;
    return { ...child, status, turns };
  });
  if (prevList) {
    for (const prev of prevList) {
      if (!seenChildren.has(prev.child_id)) merged.push(prev);
    }
  }
  return merged;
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
    child = {
      child_id: s.id,
      title: s.title,
      provider: s.provider,
      model: s.model,
      status: s.status,
      detached: false,
      archived: s.archived,
      turns: [],
    };
  }
  const tIdx = child.turns.findIndex((t) => t.turn_id === turnId);
  if (child.detached && tIdx === -1) return state;
  const prevTurn = tIdx === -1 ? undefined : child.turns[tIdx];
  const merged = mergeCollabTurn(prevTurn, turn);
  if (idx !== -1 && prevTurn === merged) return state;

  const turns = sortTurns(
    tIdx === -1 ? [...child.turns, merged] : child.turns.map((t, i) => (i === tIdx ? merged : t)),
  );
  const attached = !child.detached && !child.archived;
  const running = turns.some((t) => t.status === "running");
  const status = !attached
    ? child.status
    : running
      ? child.status === "waiting_approval"
        ? "waiting_approval"
        : "running"
      : turns.at(-1)?.status === "error"
        ? "error"
        : "idle";
  const nextChild: CollabChild = { ...child, status, turns };
  const base = list ?? [];
  const nextList =
    idx === -1 ? [...base, nextChild] : base.map((c, i) => (i === idx ? nextChild : c));

  let collabTurnEvents = state.collabTurnEvents;
  if (state.hubId) {
    const key = collabTurnKey(state.hubId, parentId, childId, turnId);
    const cached = collabTurnEvents[key];
    if (
      cached &&
      (cached.loaded || cached.loading) &&
      (prevTurn?.status !== merged.status || prevTurn?.end_seq !== merged.end_seq)
    ) {
      collabTurnEvents = {
        ...collabTurnEvents,
        [key]: { ...cached, loaded: false, ...(cached.loading ? { stale: true } : {}) },
      };
    }
  }
  return {
    collabs: { ...state.collabs, [parentId]: nextList },
    collabDirty: state.collabDirty,
    collabTurnEvents,
  };
}

/** 收到 `session_updated` 时增量同步子会话元数据或脱离快照，不发起额外拉取。 */
export function patchCollabOnSessionUpdated(
  collabs: Record<string, CollabChild[]>,
  timelines: Record<string, { loaded: boolean }>,
  session: Session,
): Record<string, CollabChild[]> {
  const pid = session.parent_id;
  if (pid) {
    const list = collabs[pid];
    if (!list && !timelines[pid]?.loaded) return collabs;
    const base = list ?? [];
    const idx = base.findIndex((c) => c.child_id === session.id);
    if (idx === -1) {
      return {
        ...collabs,
        [pid]: [
          ...base,
          {
            child_id: session.id,
            title: session.title,
            provider: session.provider,
            model: session.model,
            status: session.status,
            detached: false,
            archived: session.archived,
            turns: [],
          },
        ],
      };
    }
    const cur = base[idx]!;
    if (
      cur.detached ||
      (cur.title === session.title &&
        cur.provider === session.provider &&
        cur.model === session.model &&
        cur.status === session.status &&
        cur.archived === session.archived)
    ) {
      return collabs;
    }
    return {
      ...collabs,
      [pid]: base.map((c, i) =>
        i === idx
          ? {
              ...cur,
              title: session.title,
              provider: session.provider,
              model: session.model,
              status: session.status,
              archived: session.archived,
            }
          : c,
      ),
    };
  }
  let next: Record<string, CollabChild[]> | null = null;
  for (const [parentId, list] of Object.entries(collabs)) {
    const idx = list.findIndex((c) => c.child_id === session.id && !c.detached);
    if (idx !== -1) {
      next = {
        ...(next ?? collabs),
        [parentId]: list.map((c, i) => (i === idx ? markDetached(c) : c)),
      };
    }
  }
  return next ?? collabs;
}

export function isAttachedCollabChild(
  sessions: readonly Session[],
  collabs: Record<string, CollabChild[]>,
  sessionId: string,
): boolean {
  const found = sessions.find((x) => x.id === sessionId);
  return found
    ? Boolean(found.parent_id)
    : Object.values(collabs).some((list) =>
        list.some((c) => c.child_id === sessionId && !c.detached),
      );
}

export function summarizeCollab(children: readonly CollabChild[]) {
  const counts = { waiting: 0, running: 0, error: 0, interrupted: 0, done: 0 };
  let totalRounds = 0;
  let hasAttached = false;
  for (const c of children) {
    totalRounds += c.turns.length;
    if (!c.detached && !c.archived) hasAttached = true;
    counts[childState(c)] += 1;
  }
  return {
    ...counts,
    total: children.length,
    totalRounds,
    hasAttached,
    hasBusyAttached: counts.running + counts.waiting > 0,
  };
}

export function canInterruptAll(session: Session, children: readonly CollabChild[]): boolean {
  if (session.archived || session.parent_id) return false;
  const s = summarizeCollab(children);
  return s.hasAttached && (isStatusBusy(session.status) || s.hasBusyAttached);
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
    useMesh.setState((s) => ({
      collabs: {
        ...s.collabs,
        [parentId]: mergeCollabSnapshot(s.collabs[parentId], reply.collab ?? []),
      },
    }));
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

export async function detachChild(
  parentId: string,
  childId: string,
  onSelect: (id: string) => void,
) {
  const epoch = currentHubEpoch();
  const { hubId, connection } = useMesh.getState();
  if (!hubId || connection.state !== "connected") return null;
  try {
    const reply = await invoke({ type: "detach_session", session_id: childId });
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) return null;
    if (reply.type !== "session") throw unexpected(reply);
    const { type: _t, ...detached } = reply;
    useMesh.setState((s) => ({
      sessions: sortSessions([detached, ...s.sessions.filter((x) => x.id !== detached.id)]),
      collabDirty: { ...s.collabDirty, [parentId]: true },
      ...(s.collabs[parentId]
        ? {
            collabs: {
              ...s.collabs,
              [parentId]: s.collabs[parentId].map((c) =>
                c.child_id === childId ? markDetached(c) : c,
              ),
            },
          }
        : {}),
    }));
    onSelect(detached.id);
    toast("已转为独立会话", "check");
    return detached;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return null;
  }
}
