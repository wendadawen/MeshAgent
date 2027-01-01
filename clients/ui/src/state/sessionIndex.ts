// 仅给已发布、不可变的列表建索引，批内草稿不进入缓存。
import { shallow } from "zustand/vanilla/shallow";
import type { NotifyTarget } from "../bridge/interface";
import type { CollabChild } from "../protocol";
import type { CollabTurnEventsState } from "./collabModel";
import { cleanId } from "../lib/format";
import {
  isStatusBusy,
  type Alert,
  type ProviderKind,
  type QueuedMessage,
  type Session,
  type SessionStatus,
  type Timeline,
  type Toast,
} from "./types";

const TOAST_MAX = 3;

export function appendCappedToast(list: Toast[], item: Toast): Toast[] {
  const next = [...list, item];
  while (next.length > TOAST_MAX) {
    const candidates = next.slice(0, -1);
    let dropIdx = candidates.findIndex(
      (entry) => !entry.pinned && !entry.action && !entry.detail && entry.tone !== "error",
    );
    if (dropIdx < 0) {
      dropIdx = candidates.findIndex((entry) => !entry.pinned && !entry.action && !entry.detail);
    }
    if (dropIdx < 0) dropIdx = candidates.findIndex((entry) => !entry.pinned && !entry.action);
    if (dropIdx < 0) dropIdx = candidates.findIndex((entry) => !entry.pinned && !entry.detail);
    if (dropIdx < 0) dropIdx = candidates.findIndex((entry) => !entry.pinned);
    if (dropIdx < 0) break;
    next.splice(dropIdx, 1);
  }
  return next;
}

export function buildAlertTarget(
  hubId: string | null,
  sessionId: string,
  kind: Alert["kind"],
  ids: { turnId?: string; requestId?: string },
): NotifyTarget | undefined {
  const cleanHub = cleanId(hubId);
  const cleanSession = cleanId(sessionId);
  if (!cleanHub || !cleanSession) return undefined;
  const turnId = cleanId(ids.turnId);
  const requestId = cleanId(ids.requestId);
  return {
    hubId: cleanHub,
    sessionId: cleanSession,
    kind,
    ...(turnId ? { turnId } : {}),
    ...(requestId ? { requestId } : {}),
  };
}

/** 未实测的水位事件不覆盖已用量，且仅在上限有效（正数/有限）时更新上限，避免闪成 0/0 或 undefined。 */
export function applyContextWatermark(
  session: Session,
  ev: { used?: number; limit?: number; measured?: boolean },
): Session {
  const used =
    ev.measured === false || typeof ev.used !== "number" || !Number.isFinite(ev.used)
      ? session.context_used
      : ev.used;
  const hasValidLimit =
    typeof ev.limit === "number" &&
    Number.isFinite(ev.limit) &&
    (ev.measured !== false || ev.limit > 0);
  const limit = hasValidLimit ? ev.limit! : session.context_limit;
  if (used === session.context_used && limit === session.context_limit) return session;
  return { ...session, context_used: used, context_limit: limit };
}

const positions = new WeakMap<readonly Session[], ReadonlyMap<string, number>>();
function sessionPositions(sessions: readonly Session[]) {
  let index = positions.get(sessions);
  if (!index) {
    const built = new Map<string, number>();
    sessions.forEach((s, i) => built.set(s.id, i));
    positions.set(sessions, built);
    index = built;
  }
  return index;
}

export function sessionById(sessions: readonly Session[], id: string | null) {
  if (!id) return undefined;
  const index = sessionPositions(sessions).get(id);
  return index === undefined ? undefined : sessions[index];
}

function groupSessions(sessions: readonly Session[]) {
  const waitingParents = new Set<string>();
  const busyParents = new Set<string>();
  const children = new Map<string, string[]>();
  const top: Session[] = [];
  for (const item of sessions) {
    if (item.archived) continue;
    if (!item.parent_id) {
      top.push(item);
      continue;
    }
    const ids = children.get(item.parent_id);
    if (ids) ids.push(item.id);
    else children.set(item.parent_id, [item.id]);
    if (item.status === "waiting_approval") waitingParents.add(item.parent_id);
    if (busyParent(item)) busyParents.add(item.parent_id);
  }
  for (const ids of children.values()) ids.sort();
  return { top, children, waitingParents, busyParents };
}
const groups = new WeakMap<readonly Session[], ReturnType<typeof groupSessions>>();
export function sessionGroups(sessions: readonly Session[]) {
  let index = groups.get(sessions);
  if (!index) {
    index = groupSessions(sessions);
    groups.set(sessions, index);
  }
  return index;
}

const activeSessionCounts = new WeakMap<
  readonly { status: SessionStatus; archived?: boolean }[],
  number
>();
/** 按引用 WeakMap 缓存未归档活跃会话计数（running / waiting_approval），避免多处 selector 重复 O(N) 扫描。 */
export function countActiveSessionsCached(
  sessions: readonly { status: SessionStatus; archived?: boolean }[],
): number {
  let count = activeSessionCounts.get(sessions);
  if (count === undefined) {
    count = 0;
    for (const s of sessions) {
      if (!s.archived && isStatusBusy(s.status)) count += 1;
    }
    activeSessionCounts.set(sessions, count);
  }
  return count;
}

const childCountMaps = new WeakMap<readonly Session[], ReadonlyMap<string, number>>();
/** 按引用 WeakMap 缓存各父会话直属子会话总数（含已归档），供 Workspace 标签页等高频 selector O(1) 读取。 */
export function countChildrenByParent(sessions: readonly Session[], parentId: string): number {
  let map = childCountMaps.get(sessions);
  if (!map) {
    const built = new Map<string, number>();
    for (const s of sessions) {
      if (s.parent_id) built.set(s.parent_id, (built.get(s.parent_id) ?? 0) + 1);
    }
    childCountMaps.set(sessions, built);
    map = built;
  }
  return map.get(parentId) ?? 0;
}

function busyParent(s: Session) {
  return !s.archived && (s.status === "running" || s.status === "waiting_approval")
    ? s.parent_id
    : null;
}

function sameSession(a: Session, b: Session) {
  if (a === b) return true;
  if (a.updated_at !== b.updated_at) return false;
  const aKeys = Object.keys(a) as (keyof Session)[];
  const bKeys = Object.keys(b) as (keyof Session)[];
  for (const key of aKeys) {
    if (key !== "agent_models" && a[key] !== b[key]) return false;
  }
  for (const key of bKeys) {
    if (key !== "agent_models" && !(key in a) && b[key] !== undefined) return false;
  }
  // agent_models 是唯一嵌套字段；反序列化后即使值未变也会换引用。
  if (a.agent_models === b.agent_models) return true;
  const aModels = a.agent_models ?? {};
  const bModels = b.agent_models ?? {};
  const keys = Object.keys(aModels) as ProviderKind[];
  return (
    keys.length === Object.keys(bModels).length &&
    keys.every((key) => key in bModels && shallow(aModels[key], bModels[key]))
  );
}

/** 按事件顺序维护局部快照；只在首次写入时复制数组，排序延迟到提交。 */
export class SessionBatch {
  private added?: Map<string, number>;
  private busyCounts?: Map<string, number>;
  private ordered = true;
  private list: Session[];
  constructor(private readonly base: Session[]) {
    this.list = base;
  }
  get sessions() {
    return this.list;
  }
  get = (id: string) => {
    const pos = this.added?.get(id) ?? sessionPositions(this.base).get(id);
    return pos === undefined ? undefined : this.list[pos];
  };
  private count(s: Session, delta: number) {
    const id = busyParent(s);
    if (id && this.busyCounts) this.busyCounts.set(id, (this.busyCounts.get(id) ?? 0) + delta);
  }
  hasBusyChild(id: string) {
    if (!this.busyCounts) {
      this.busyCounts = new Map();
      for (const s of this.list) this.count(s, 1);
    }
    return (this.busyCounts.get(id) ?? 0) > 0;
  }
  upsert(incoming: Session) {
    const pos = this.added?.get(incoming.id) ?? sessionPositions(this.base).get(incoming.id);
    const old = pos === undefined ? undefined : this.list[pos];
    if (old && old.updated_at > incoming.updated_at) return false;
    // mark_session_read 不改 updated_at；同时间戳快照不得把乐观消读的 unread: false 覆写回 true。
    const effective =
      old && old.updated_at === incoming.updated_at && !old.unread && incoming.unread
        ? { ...incoming, unread: false }
        : incoming;
    if (old && sameSession(old, effective)) return false;
    if (this.list === this.base) this.list = this.base.slice();
    if (this.busyCounts) {
      if (old) this.count(old, -1);
      this.count(effective, 1);
    }
    if (!old || sessionSortTs(old) !== sessionSortTs(effective)) this.ordered = false;
    if (pos === undefined) {
      (this.added ??= new Map()).set(effective.id, this.list.length);
      this.list.push(effective);
      return true;
    }
    this.list[pos] = effective;
    return false;
  }
  finish() {
    if (!this.ordered) this.list.sort(compareSessions);
    else if (this.list !== this.base) positions.set(this.list, sessionPositions(this.base));
    return this.list;
  }
}

let sessionMutationSeq = 0;
const localCreatedSeq = new Map<string, number>();
const lastPinnedTopByHub = new Map<string, number>();

/** 按 Hub 独立推进置顶重排单调时间戳，防超前时钟 Hub 污染其他 Hub 排序。 */
export function takeNextPinnedTop(hubId: string, minBase: number, count: number): number {
  const prevTop = lastPinnedTopByHub.get(hubId) ?? 0;
  const top = Math.max(Date.now(), minBase, prevTop + count, count);
  lastPinnedTopByHub.set(hubId, top);
  return top;
}

/** 移除 Hub 时清理该 Hub 的置顶重排单调时钟水位。 */
export function clearPinnedTop(hubId: string) {
  lastPinnedTopByHub.delete(hubId);
}

type DroppedSessionsListener = (hubId: string | null, droppedIds: readonly string[]) => void;
const droppedListeners = new Set<DroppedSessionsListener>();

/** 注册会话列表权威裁剪后的清理回调（供连接层与桌面浏览器等模块订阅）。 */
export function onSessionsDropped(listener: DroppedSessionsListener): () => void {
  droppedListeners.add(listener);
  return () => {
    droppedListeners.delete(listener);
  };
}

export function emitSessionsDropped(hubId: string | null, droppedIds: readonly string[]) {
  if (droppedIds.length === 0) return;
  for (const listener of [...droppedListeners]) listener(hubId, droppedIds);
}

/** 首页会话与项目分组排序时间戳：仅取用户主动发消息时间（缺省或旧端回退 updated_at），定时唤醒与后台执行不触发上浮。 */
export function sessionSortTs(s: Session): number {
  return typeof s.last_user_message_at === "number" && s.last_user_message_at > 0
    ? s.last_user_message_at
    : s.updated_at;
}

function compareSessions(a: Session, b: Session): number {
  return (
    sessionSortTs(b) - sessionSortTs(a) || b.created_at - a.created_at || a.id.localeCompare(b.id)
  );
}

function sortSessions(list: Session[]): Session[] {
  return [...list].sort(compareSessions);
}

/** 捕获发起 `list_sessions` 时的本地变更序号，合并列表时保留请求发出后本地新建的会话。 */
export function captureSessionListToken(): number {
  return sessionMutationSeq;
}

/** 记录本地新建或实时首次出现的会话序号，避免慢 `list_sessions` 回包将其误删。 */
export function recordLocalSessionCreated(sessionId: string) {
  sessionMutationSeq += 1;
  localCreatedSeq.set(sessionId, sessionMutationSeq);
}

/** 切换或移除 Hub 时清空会话新鲜度追踪缓存。 */
export function clearSessionMergeState() {
  localCreatedSeq.clear();
}

/** 仅当新快照不旧于本地同 ID 会话时写入，防止乱序回包覆盖较新元数据。 */
export function upsertFreshSession(list: Session[], incoming: Session): Session[] {
  const existing = list.find((s) => s.id === incoming.id);
  if (existing && existing.updated_at > incoming.updated_at) return list;
  return sortSessions([incoming, ...list.filter((s) => s.id !== incoming.id)]);
}

/** 合并服务端会话列表与本地新鲜会话（入参按 id 去重防重复行），返回排序后的列表与已消失需作废缓存的会话 ID。 */
export function mergeRestoredSessions(
  localSessions: Session[],
  incomingList: Session[],
  listToken?: number,
): { sessions: Session[]; droppedIds: string[] } {
  const localById = new Map(localSessions.map((x) => [x.id, x]));
  const mergedById = new Map<string, Session>();
  const incomingIds = new Set<string>();
  const droppedIds: string[] = [];
  if (Array.isArray(incomingList)) {
    for (const incoming of incomingList) {
      if (!incoming || typeof incoming.id !== "string" || !incoming.id) continue;
      incomingIds.add(incoming.id);
      const prev = mergedById.get(incoming.id) ?? localById.get(incoming.id);
      if (prev && prev.updated_at > incoming.updated_at) {
        mergedById.set(incoming.id, prev);
      } else if (
        prev &&
        prev.updated_at === incoming.updated_at &&
        !prev.unread &&
        incoming.unread
      ) {
        // mark_session_read 不改 updated_at；并发 list_sessions 若早于 Hub 落盘已读，同时间戳快照不得把已消掉的未读绿点覆写回来。
        mergedById.set(incoming.id, { ...incoming, unread: false });
      } else {
        mergedById.set(incoming.id, incoming);
      }
    }
  }
  const mergedList = [...mergedById.values()];
  for (const local of localSessions) {
    if (incomingIds.has(local.id)) continue;
    const createdAtSeq = localCreatedSeq.get(local.id);
    if (listToken !== undefined && createdAtSeq !== undefined && createdAtSeq > listToken) {
      mergedList.push(local);
    } else {
      localCreatedSeq.delete(local.id);
      droppedIds.push(local.id);
    }
  }
  return { sessions: sortSessions(mergedList), droppedIds };
}

function omitIds<T>(record: Record<string, T>, ids: readonly string[]): Record<string, T> {
  if (ids.length === 0) return record;
  let next = record;
  for (const id of ids) {
    if (!(id in next)) continue;
    if (next === record) next = { ...record };
    delete next[id];
  }
  return next;
}

function omitMissingIds<T>(
  record: Record<string, T>,
  liveIds: ReadonlySet<string>,
  droppedIds: readonly string[],
): Record<string, T> {
  let next = omitIds(record, droppedIds);
  for (const id of Object.keys(next)) {
    if (!liveIds.has(id)) {
      if (next === record) next = { ...next };
      delete next[id];
    }
  }
  return next;
}

function omitCollabTurnEvents(
  record: Record<string, CollabTurnEventsState>,
  ids: readonly string[],
): Record<string, CollabTurnEventsState> {
  if (ids.length === 0) return record;
  const dropped = new Set(ids);
  let next = record;
  for (const key of Object.keys(record)) {
    try {
      const parsed: unknown = JSON.parse(key);
      if (
        Array.isArray(parsed) &&
        ((typeof parsed[1] === "string" && dropped.has(parsed[1])) ||
          (typeof parsed[2] === "string" && dropped.has(parsed[2])))
      ) {
        if (next === record) next = { ...record };
        delete next[key];
      }
    } catch {
      // 忽略异常键
    }
  }
  return next;
}

function pruneRestoredCollabs(
  prevCollabs: Record<string, CollabChild[]>,
  droppedIds: readonly string[],
  nextSessions: readonly Session[],
): { collabs: Record<string, CollabChild[]>; prunedChildIds: string[] } {
  const dropped = new Set(droppedIds);
  const liveIds = new Set(nextSessions.map((s) => s.id));
  let collabs = prevCollabs;
  const prunedChildIds: string[] = [];
  for (const [parentId, list] of Object.entries(prevCollabs)) {
    if (dropped.has(parentId) || !liveIds.has(parentId)) {
      if (collabs === prevCollabs) collabs = { ...prevCollabs };
      delete collabs[parentId];
      for (const child of list) prunedChildIds.push(child.child_id);
      continue;
    }
    const kept = list.filter(
      (child) => !dropped.has(child.child_id) && liveIds.has(child.child_id),
    );
    if (kept.length === list.length) continue;
    if (collabs === prevCollabs) collabs = { ...prevCollabs };
    for (const child of list) {
      if (dropped.has(child.child_id) || !liveIds.has(child.child_id)) {
        prunedChildIds.push(child.child_id);
      }
    }
    if (kept.length > 0) collabs[parentId] = kept;
    else delete collabs[parentId];
  }
  return { collabs, prunedChildIds };
}

/** 对账重连后的权威会话列表与本地缓存时间线：仅按 nextSessions 判矛盾，清理已消失会话的关联切片并标记脏协作父会话。 */
export function reconcileRestoredTimelines(
  nextSessions: readonly Session[],
  droppedIds: readonly string[],
  prevTimelines: Record<string, Timeline>,
  prevCollabDirty: Record<string, true>,
  prevCollabs: Record<string, CollabChild[]>,
  prevCollabTurnEvents: Record<string, CollabTurnEventsState>,
  prevQueues: Record<string, QueuedMessage[]>,
  prevRunStartedAt: Record<string, number>,
): {
  timelines: Record<string, Timeline>;
  collabDirty: Record<string, true>;
  collabs: Record<string, CollabChild[]>;
  collabTurnEvents: Record<string, CollabTurnEventsState>;
  queues: Record<string, QueuedMessage[]>;
  runStartedAt: Record<string, number>;
  contradictedIds: string[];
} {
  const liveIds = new Set(nextSessions.map((s) => s.id));
  const timelines = { ...omitIds(prevTimelines, droppedIds) };
  const collabDirty = { ...omitIds(prevCollabDirty, droppedIds) };
  const { collabs, prunedChildIds } = pruneRestoredCollabs(prevCollabs, droppedIds, nextSessions);
  const droppedForTurns =
    prunedChildIds.length > 0 ? [...droppedIds, ...prunedChildIds] : droppedIds;
  const collabTurnEvents = omitCollabTurnEvents(prevCollabTurnEvents, droppedForTurns);
  const queues = omitMissingIds(prevQueues, liveIds, droppedIds);
  const runStartedAt = omitMissingIds(prevRunStartedAt, liveIds, droppedIds);
  const contradictedIds: string[] = [];
  for (const session of nextSessions) {
    const existing = timelines[session.id];
    const contradicted = Boolean(
      existing &&
      existing.loaded &&
      session.status !== "running" &&
      session.status !== "waiting_approval" &&
      (existing.open !== null || existing.userPending),
    );
    if (session.status === "waiting_approval" || contradicted) {
      if (existing?.entries.length) {
        timelines[session.id] = {
          ...existing,
          loaded: false,
          loadingMore: false,
          loadEarlierFailed: false,
        };
      } else delete timelines[session.id];
      contradictedIds.push(session.id);
    }
    if (session.parent_id && timelines[session.parent_id]?.loaded) {
      collabDirty[session.parent_id] = true;
    }
  }
  for (const parentId of Object.keys(collabs)) {
    if (timelines[parentId]?.loaded) collabDirty[parentId] = true;
  }
  return {
    timelines,
    collabDirty,
    collabs,
    collabTurnEvents,
    queues,
    runStartedAt,
    contradictedIds,
  };
}
