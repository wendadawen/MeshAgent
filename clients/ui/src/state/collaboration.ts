// 对话内协作状态与只读回放：复用 useMesh，按 Hub + 父子 + 轮次隔离归属，增量刷新不覆盖草稿与时间线。

import type { CollabChild, CollabTurn, Event, EventEnvelope, Session } from "../protocol";
import { currentHubEpoch, invoke, isHubEpoch } from "./connection";
import { errorText, reportError, toError, unexpected } from "./errors";
import { isStatusBusy } from "./selectors";
import { sortSessions, toast, useMesh, type MeshState } from "./store";

export interface CollabTurnEventsState {
  events: EventEnvelope[];
  hasMore: boolean;
  loading: boolean;
  loaded: boolean;
  error: string | null;
}

export interface CollabSummary {
  total: number;
  done: number;
  running: number;
  waiting: number;
  error: number;
  interrupted: number;
  totalRounds: number;
  hasAttached: boolean;
  hasBusyAttached: boolean;
}

export const EMPTY_COLLAB: CollabChild[] = [];
export const EMPTY_TURN_EVENTS: EventEnvelope[] = [];

const inFlightRefresh = new Set<string>();
const queuedRefresh = new Set<string>();
const latestRefreshReq = new Map<string, number>();
const activeTurnReqs = new Map<string, number>();
const staleParents = new Set<string>();
const detachingChildren = new Set<string>();
let reqSeq = 0;

/** 生成唯一协作轮次归属键：严格绑定 Hub、父会话、子会话与轮次号。 */
export function collabTurnKey(
  hubId: string,
  parentId: string,
  childId: string,
  turnId: string,
): string {
  return JSON.stringify([hubId, parentId, childId, turnId]);
}

/** 切 Hub、掉帧重拉或序号回滚时清空协作在途状态，杜绝旧回包串台。 */
export function resetCollabRuntime() {
  inFlightRefresh.clear();
  queuedRefresh.clear();
  latestRefreshReq.clear();
  activeTurnReqs.clear();
  staleParents.clear();
  detachingChildren.clear();
}

export function markCollabParentsStale(parentIds: Iterable<string>, epoch = currentHubEpoch()) {
  for (const parentId of parentIds) {
    if (parentId) staleParents.add(`${epoch}:${parentId}`);
  }
}

export function isCollabStale(parentId: string): boolean {
  return staleParents.has(`${currentHubEpoch()}:${parentId}`);
}

export function clearCollabStale(parentId: string, epoch = currentHubEpoch()) {
  staleParents.delete(`${epoch}:${parentId}`);
}

/** 判断指定会话当前是否为附着子会话（用于抑制仅附属会话完成的独立通知）。 */
export function isAttachedCollabChild(
  sessions: readonly Session[],
  collabs: Record<string, CollabChild[]>,
  sessionId: string,
): boolean {
  const session = sessions.find((x) => x.id === sessionId);
  if (session) return Boolean(session.parent_id);
  return Object.values(collabs).some((list) =>
    list.some((child) => child.child_id === sessionId && !child.detached),
  );
}

/** 取最新一轮协作快照（按轮次号与创建时间兜底，不依赖数组顺序）。 */
export function latestCollabTurn(turns: readonly CollabTurn[]): CollabTurn | undefined {
  let latest: CollabTurn | undefined;
  for (const turn of turns) {
    if (
      !latest ||
      turn.round > latest.round ||
      (turn.round === latest.round && turn.created_at >= latest.created_at)
    ) {
      latest = turn;
    }
  }
  return latest;
}

/** 汇总主会话协作完成数、活跃数与总轮次。 */
export function summarizeCollab(children: readonly CollabChild[]): CollabSummary {
  let done = 0;
  let running = 0;
  let waiting = 0;
  let error = 0;
  let interrupted = 0;
  let totalRounds = 0;
  let hasAttached = false;
  for (const child of children) {
    totalRounds += child.turns.length;
    const attached = !child.detached && !child.archived;
    if (attached) hasAttached = true;
    const lastTurn = latestCollabTurn(child.turns);
    const childWaiting = attached && child.status === "waiting_approval";
    const childRunning =
      attached &&
      !childWaiting &&
      (child.status === "running" || child.turns.some((turn) => turn.status === "running"));
    if (childWaiting) {
      waiting += 1;
    } else if (childRunning) {
      running += 1;
    } else if (child.status === "error" || lastTurn?.status === "error") {
      error += 1;
    } else if (lastTurn?.status === "interrupted") {
      interrupted += 1;
    } else if (lastTurn ? lastTurn.status === "done" : child.status === "idle") {
      done += 1;
    }
  }
  return {
    total: children.length,
    done,
    running,
    waiting,
    error,
    interrupted,
    totalRounds,
    hasAttached,
    hasBusyAttached: running + waiting > 0,
  };
}

/** 收到 `session_updated` 时增量修补协作快照（脱离后保留旧快照，不覆写标题或模型）。 */
export function patchCollabOnSessionUpdated(
  collabs: Record<string, CollabChild[]>,
  timelines: Record<string, { loaded: boolean }>,
  session: Session,
): Record<string, CollabChild[]> {
  const parentId = session.parent_id;
  if (parentId) {
    const list = collabs[parentId];
    if (!list && !timelines[parentId]?.loaded) return collabs;
    const base = list ?? [];
    const idx = base.findIndex((item) => item.child_id === session.id);
    if (idx === -1) {
      const created: CollabChild = {
        child_id: session.id,
        title: session.title,
        provider: session.provider,
        model: session.model,
        status: session.status,
        detached: false,
        archived: session.archived,
        turns: [],
      };
      return { ...collabs, [parentId]: [...base, created] };
    }
    const cur = base[idx];
    if (!cur || cur.detached) return collabs;
    if (
      cur.title === session.title &&
      cur.provider === session.provider &&
      cur.model === session.model &&
      cur.status === session.status &&
      cur.archived === session.archived
    ) {
      return collabs;
    }
    const next = [...base];
    next[idx] = {
      ...cur,
      title: session.title,
      provider: session.provider,
      model: session.model,
      status: session.status,
      archived: session.archived,
    };
    return { ...collabs, [parentId]: next };
  }

  let nextCollabs: Record<string, CollabChild[]> | null = null;
  for (const [pid, list] of Object.entries(collabs)) {
    const idx = list.findIndex((item) => item.child_id === session.id && !item.detached);
    if (idx === -1) continue;
    const cur = list[idx];
    if (!cur) continue;
    const updated = [...list];
    updated[idx] = markChildDetachedSnapshot(cur);
    nextCollabs = { ...(nextCollabs ?? collabs), [pid]: updated };
  }
  return nextCollabs ?? collabs;
}

/** 收到子会话 `turn_finished` 时增量回写对应轮次终态。 */
export function patchCollabOnTurnFinished(
  collabs: Record<string, CollabChild[]>,
  sessions: readonly Session[],
  sessionId: string,
  ev: Extract<Event, { type: "turn_finished" }>,
): Record<string, CollabChild[]> {
  const parentId =
    sessions.find((x) => x.id === sessionId)?.parent_id ??
    Object.entries(collabs).find(([, list]) =>
      list.some((item) => item.child_id === sessionId && !item.detached),
    )?.[0] ??
    null;
  if (!parentId) return collabs;
  const list = collabs[parentId];
  if (!list) return collabs;
  const childIdx = list.findIndex((item) => item.child_id === sessionId && !item.detached);
  if (childIdx === -1) return collabs;
  const child = list[childIdx];
  if (!child) return collabs;
  const turnIdx = child.turns.findIndex((turn) => turn.turn_id === ev.turn_id);
  if (turnIdx === -1) return collabs;
  const turn = child.turns[turnIdx];
  if (!turn) return collabs;
  const status: CollabTurn["status"] = ev.interrupted ? "interrupted" : ev.ok ? "done" : "error";
  const error =
    !ev.ok && !ev.interrupted ? (ev.error ? errorText(ev.error) : turn.error) : turn.error;
  if (turn.status === status && turn.error === error) return collabs;
  const nextTurns = [...child.turns];
  nextTurns[turnIdx] = { ...turn, status, error };
  const nextList = [...list];
  nextList[childIdx] = { ...child, turns: nextTurns };
  return { ...collabs, [parentId]: nextList };
}

function markChildDetachedSnapshot(child: CollabChild): CollabChild {
  const turns = child.turns.map((turn) =>
    turn.status === "running" ? { ...turn, status: "interrupted" as const } : turn,
  );
  const last = latestCollabTurn(turns);
  return {
    ...child,
    detached: true,
    status: last?.status === "error" ? "error" : "idle",
    turns,
  };
}

/** 响应实时事件批：仅对受影响的当前主会话做轻量协作快照刷新，其余主会话标记脏态延迟刷新。 */
export function onCollabEvents(
  batch: readonly EventEnvelope[],
  prev: Pick<MeshState, "sessions" | "collabs">,
  epoch: number,
) {
  if (!isHubEpoch(epoch) || batch.length === 0) return;
  const state = useMesh.getState();
  const affected = new Set<string>();
  for (const env of batch) {
    const ev = env.event;
    if (ev.type === "session_updated") {
      if (ev.session.parent_id) {
        affected.add(ev.session.parent_id);
      } else {
        const before = prev.sessions.find((x) => x.id === ev.session.id);
        if (before?.parent_id) {
          affected.add(before.parent_id);
        } else if (
          before &&
          before.archived !== ev.session.archived &&
          (prev.collabs[ev.session.id]?.length ?? 0) > 0
        ) {
          affected.add(ev.session.id);
        }
      }
    } else if (ev.type === "turn_started" || ev.type === "turn_finished") {
      if (!env.session_id) continue;
      const session = state.sessions.find((x) => x.id === env.session_id);
      if (session?.parent_id) affected.add(session.parent_id);
    }
  }
  for (const parentId of affected) {
    if (!state.timelines[parentId]?.loaded) continue;
    if (state.activeId === parentId) {
      void refreshCollab(parentId, epoch);
    } else {
      staleParents.add(`${epoch}:${parentId}`);
    }
  }
}

/** 若该主会话在后台期间有协作变更，切回时按需刷新一次快照。 */
export async function refreshCollabIfStale(parentId: string) {
  const epoch = currentHubEpoch();
  const key = `${epoch}:${parentId}`;
  if (!staleParents.delete(key)) return;
  await refreshCollab(parentId, epoch);
}

/** 仅刷新指定主会话的协作快照（limit=1），绝不覆盖草稿、时间线或排队消息。 */
export async function refreshCollab(parentId: string, expectedEpoch?: number) {
  const epoch = expectedEpoch ?? currentHubEpoch();
  const state = useMesh.getState();
  const hubId = state.hubId;
  if (!hubId || !isHubEpoch(epoch) || state.connection.state !== "connected") return;
  const refreshKey = `${epoch}:${parentId}`;
  if (inFlightRefresh.has(refreshKey)) {
    queuedRefresh.add(refreshKey);
    return;
  }
  inFlightRefresh.add(refreshKey);
  staleParents.delete(refreshKey);
  const reqId = (reqSeq += 1);
  latestRefreshReq.set(refreshKey, reqId);
  try {
    const reply = await invoke({
      type: "get_session",
      session_id: parentId,
      before_seq: null,
      limit: 1,
    });
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) return;
    if (latestRefreshReq.get(refreshKey) !== reqId) return;
    if (reply.type !== "session_detail" || reply.session.parent_id !== null) return;
    const nextList = reply.collab ?? [];
    useMesh.setState((s) => {
      const prevList = s.collabs[parentId] ?? [];
      const nextTurnEvents = invalidateChangedTurns(
        s.collabTurnEvents,
        hubId,
        parentId,
        prevList,
        nextList,
      );
      return {
        collabs: { ...s.collabs, [parentId]: nextList },
        ...(nextTurnEvents !== s.collabTurnEvents ? { collabTurnEvents: nextTurnEvents } : {}),
      };
    });
  } catch {
    // 后台增量刷新失败不打断用户当前输入，待下次事件或重连自动恢复。
  } finally {
    inFlightRefresh.delete(refreshKey);
    if (queuedRefresh.delete(refreshKey) && isHubEpoch(epoch)) {
      void refreshCollab(parentId, epoch);
    }
  }
}

function invalidateChangedTurns(
  cache: Record<string, CollabTurnEventsState>,
  hubId: string,
  parentId: string,
  prevList: readonly CollabChild[],
  nextList: readonly CollabChild[],
): Record<string, CollabTurnEventsState> {
  const prevByTurn = new Map<string, CollabTurn>();
  for (const child of prevList) {
    for (const turn of child.turns) {
      prevByTurn.set(`${child.child_id}:${turn.turn_id}`, turn);
    }
  }
  let nextCache: Record<string, CollabTurnEventsState> | null = null;
  for (const child of nextList) {
    for (const turn of child.turns) {
      const key = collabTurnKey(hubId, parentId, child.child_id, turn.turn_id);
      const entry = cache[key];
      if (!entry?.loaded) continue;
      const before = prevByTurn.get(`${child.child_id}:${turn.turn_id}`);
      if (!before || before.status !== turn.status || before.end_seq !== turn.end_seq) {
        nextCache = { ...(nextCache ?? cache), [key]: { ...entry, loaded: false } };
      }
    }
  }
  return nextCache ?? cache;
}

function mergeEventsBySeq(
  base: readonly EventEnvelope[],
  incoming: readonly EventEnvelope[],
): EventEnvelope[] {
  const bySeq = new Map<number, EventEnvelope>();
  for (const env of base) bySeq.set(env.seq, env);
  for (const env of incoming) bySeq.set(env.seq, env);
  return [...bySeq.values()].sort((a, b) => a.seq - b.seq);
}

/** 按 Hub + 父子 + 轮次只读拉取该轮事件分页（绝不触发命令或消耗已读/处理态）。 */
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
  let afterSeq: number | null = null;
  if (options.more) {
    if (!existing?.hasMore) return;
    afterSeq = existing.events.at(-1)?.seq ?? null;
    if (afterSeq === null) return;
  } else if (!options.force && existing?.loaded) {
    return;
  }

  const reqId = (reqSeq += 1);
  activeTurnReqs.set(key, reqId);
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
    if (activeTurnReqs.get(key) !== reqId) return;
    if (reply.type !== "collab_turn_events") throw unexpected(reply);
    const ownedEvents = reply.events.filter((env) => !env.session_id || env.session_id === childId);
    useMesh.setState((s) => {
      const cur = s.collabTurnEvents[key];
      const merged = options.more
        ? mergeEventsBySeq(cur?.events ?? [], ownedEvents)
        : mergeEventsBySeq([], ownedEvents);
      return {
        collabTurnEvents: {
          ...s.collabTurnEvents,
          [key]: {
            events: merged,
            hasMore: reply.has_more,
            loading: false,
            loaded: true,
            error: null,
          },
        },
      };
    });
  } catch (err) {
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) return;
    if (activeTurnReqs.get(key) !== reqId) return;
    const message = errorText(toError(err));
    useMesh.setState((s) => {
      const cur = s.collabTurnEvents[key];
      return {
        collabTurnEvents: {
          ...s.collabTurnEvents,
          [key]: {
            events: cur?.events ?? [],
            hasMore: cur?.hasMore ?? false,
            loading: false,
            loaded: cur?.loaded ?? false,
            error: message,
          },
        },
      };
    });
  }
}

/** 明确停止全部：同时打断主会话和仍附着的子会话（支持父空闲而子仍忙）。 */
export async function interruptAll(sessionId: string): Promise<boolean> {
  const epoch = currentHubEpoch();
  const hubId = useMesh.getState().hubId;
  if (!hubId) return false;
  try {
    const reply = await invoke({ type: "interrupt_session_all", session_id: sessionId });
    if (reply.type !== "ok") throw unexpected(reply);
    if (isHubEpoch(epoch) && useMesh.getState().hubId === hubId) {
      void refreshCollab(sessionId, epoch);
    }
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}

/** 单独继续：将未归档子会话脱离为独立会话并选中，不重发命令，原主对话保留旧快照。 */
export async function detachChild(
  parentId: string,
  childId: string,
  onSelect: (sessionId: string) => void,
): Promise<Session | null> {
  const epoch = currentHubEpoch();
  const state = useMesh.getState();
  const hubId = state.hubId;
  if (!hubId || state.connection.state !== "connected") return null;
  const lockKey = `${epoch}:${childId}`;
  if (detachingChildren.has(lockKey)) return null;
  detachingChildren.add(lockKey);
  try {
    const reply = await invoke({ type: "detach_session", session_id: childId });
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) return null;
    if (reply.type !== "session") throw unexpected(reply);
    const { type: _t, ...detached } = reply;
    useMesh.setState((s) => {
      const parentCollab = s.collabs[parentId];
      const nextParentCollab = parentCollab?.map((item) =>
        item.child_id === childId ? markChildDetachedSnapshot(item) : item,
      );
      return {
        sessions: sortSessions([detached, ...s.sessions.filter((x) => x.id !== detached.id)]),
        ...(nextParentCollab ? { collabs: { ...s.collabs, [parentId]: nextParentCollab } } : {}),
      };
    });
    staleParents.add(`${epoch}:${parentId}`);
    onSelect(detached.id);
    toast("已转为独立会话", "check");
    return detached;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return null;
  } finally {
    detachingChildren.delete(lockKey);
  }
}

/** 是否允许对主会话触发「停止全部」（覆盖父忙或父空闲而子仍忙）。 */
export function canInterruptAll(session: Session, children: readonly CollabChild[]): boolean {
  if (session.archived || session.parent_id) return false;
  const summary = summarizeCollab(children);
  return summary.hasAttached && (isStatusBusy(session.status) || summary.hasBusyAttached);
}
