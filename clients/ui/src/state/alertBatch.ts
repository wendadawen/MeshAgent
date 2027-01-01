// 实时事件批次的通知收敛与重连补齐窗口：按 Hub、会话与真实请求/轮次 ID 建索引去重、
// 抵消已解决事项，在补齐期间抑制历史完成提醒，同时保留仍需真人决定的未解决审批/提问。

import type { EventEnvelope } from "../protocol";
import { cleanId } from "../lib/format";
import type { Alert } from "./types";

const MAX_DEDUP_KEYS = 512;

interface PendingDecision {
  sid: string;
  deferred: boolean;
  alert: Alert;
}

interface HubAlertState {
  lastSeenSeq: number;
  connectedOnce: boolean;
  // 首次接入不补报历史。续传时先记录未读快照，再收敛同会话的最后一次完成。
  completions: Map<string, Alert | null> | null;
  /** 补齐截止序号；为 null 时表示已进入实时模式。 */
  catchupUntil: number | null;
  /** 进入本次补齐窗口前的已确认水位，用于未收敛离开 Hub 时安全回退游标。 */
  catchupBaseSeq: number | null;
  /** 补齐窗口内仍未解决的真人决策（按 `sessionId\0requestId` 归并，有界 FIFO）。 */
  catchupPending: Map<string, PendingDecision>;
  /** 已知异步提问键，用于 `request_escalated` 继承 deferred 属性。 */
  deferredRequests: Set<string>;
  /** 已处理/提醒过的轮次键 `sessionId\0turnId`（有界 FIFO）。 */
  handledTurns: Set<string>;
  /** 本轮补齐窗口内新写入 `handledTurns` 的轮次键，未收敛回退时同步回滚防重放跳过清理。 */
  catchupAddedTurns: Set<string>;
  /** 已提醒过的审批/提问键 `sessionId\0requestId`（有界 FIFO）。 */
  notifiedRequests: Set<string>;
  /** 已解决的审批/提问键 `sessionId\0requestId`（有界 FIFO）。 */
  resolvedRequests: Set<string>;
  /** 已知已归档会话 ID 与对应时间戳（有界 FIFO），拦截同批与迟到提醒。 */
  archivedSessions: Map<string, number>;
}

interface AlertBatcher {
  onConnected(hubId: string | null, latestSeq: number, enteredConnected: boolean): void;
  processBatch(hubId: string | null, batch: EventEnvelope[], rawAlerts: Alert[]): Alert[];
  getLastSeenSeq(hubId: string | null): number;
  hasActiveCatchup(hubId: string | null): boolean;
  hasPendingCatchup(hubId: string | null): boolean;
  flushCatchup(hubId: string | null): Alert[];
  discardCatchup(hubId: string | null, rollbackSeq?: boolean, sealSeq?: number): void;
  advanceLastSeenSeq(hubId: string | null, seq: number): void;
  leaveHub(hubId: string | null): void;
  clearHub(hubId: string | null): void;
  reset(): void;
}

const emptyHubState = (): HubAlertState => ({
  lastSeenSeq: 0,
  connectedOnce: false,
  completions: null,
  catchupUntil: null,
  catchupBaseSeq: null,
  catchupPending: new Map(),
  deferredRequests: new Set(),
  handledTurns: new Set(),
  catchupAddedTurns: new Set(),
  notifiedRequests: new Set(),
  resolvedRequests: new Set(),
  archivedSessions: new Map(),
});

const makeKey = (sid: string, id: string) => `${sid}\0${id}`;
const alertKey = (sid: string, kind: Alert["kind"], id: string) => `${sid}\0${kind}\0${id}`;

/** 按真实 `(sessionId, kind, requestId/turnId)` 一次建索引，避免按位置猜测被前项无匹配卡住。 */
function indexAlerts(hubId: string, rawAlerts: Alert[]): Map<string, Alert> {
  const index = new Map<string, Alert>();
  for (const alert of rawAlerts) {
    const target = alert.target;
    if (!target || cleanId(target.hubId) !== hubId) continue;
    const sid = cleanId(target.sessionId);
    if (!sid) continue;
    const id =
      target.kind === "done" || target.kind === "failed"
        ? (cleanId(target.turnId) ?? "")
        : (cleanId(target.requestId) ?? "");
    const key = alertKey(sid, target.kind, id);
    if (!index.has(key)) index.set(key, alert);
  }
  return index;
}

/** 有界 FIFO 集合写入：已存在返回 false，新写入返回 true 并在超限时淘汰最旧键。 */
function addBounded(set: Set<string>, key: string, limit: number): boolean {
  if (set.has(key)) return false;
  set.add(key);
  if (set.size > limit) {
    const oldest = set.values().next().value;
    if (oldest !== undefined) set.delete(oldest);
  }
  return true;
}

/** 有界 FIFO 映射写入：同键不覆写，超限时淘汰最旧项。 */
function setBounded<V>(map: Map<string, V>, key: string, value: V, limit: number): void {
  if (map.has(key)) return;
  map.set(key, value);
  if (map.size > limit) {
    const oldest = map.keys().next().value;
    if (oldest !== undefined) map.delete(oldest);
  }
}

function dropSessionPending(
  pending: Map<string, PendingDecision>,
  sid: string,
  keepDeferred: boolean,
) {
  for (const [key, item] of pending) {
    if (item.sid === sid && !(keepDeferred && item.deferred)) pending.delete(key);
  }
}

function dropSessionDeferred(deferred: Set<string>, sid: string) {
  const prefix = `${sid}\0`;
  for (const key of deferred) {
    if (key.startsWith(prefix)) deferred.delete(key);
  }
}

function flushCompletions(state: HubAlertState, out: Alert[]) {
  if (!state.completions) return;
  for (const alert of state.completions.values()) if (alert) out.push(alert);
  state.completions.clear();
}
function flushPendingMap(
  state: HubAlertState,
  pending: Map<string, PendingDecision>,
  out: Alert[],
  limit: number,
) {
  for (const [key, item] of pending) {
    if (state.resolvedRequests.has(key) || state.notifiedRequests.has(key)) continue;
    addBounded(state.notifiedRequests, key, limit);
    out.push(item.alert);
  }
  pending.clear();
}

/** 补齐窗口在批次内结束时把未决项并入本批 livePending，让同批后续解决/结束事件仍能抵消。 */
function promoteCatchup(
  state: HubAlertState,
  livePending: Map<string, PendingDecision>,
  limit: number,
) {
  state.catchupUntil = null;
  state.catchupBaseSeq = null;
  state.catchupAddedTurns.clear();
  for (const [key, item] of state.catchupPending) {
    if (state.resolvedRequests.has(key) || state.notifiedRequests.has(key)) continue;
    setBounded(livePending, key, item, limit);
  }
  state.catchupPending.clear();
}

export function createAlertBatcher(maxKeys = MAX_DEDUP_KEYS): AlertBatcher {
  const limit = Math.max(1, maxKeys);
  const hubs = new Map<string, HubAlertState>();
  const ensureHub = (hubId: string): HubAlertState => {
    const existing = hubs.get(hubId);
    if (existing) return existing;
    const created = emptyHubState();
    hubs.set(hubId, created);
    return created;
  };

  return {
    onConnected(hubId, latestSeq, enteredConnected) {
      const cleanHub = cleanId(hubId);
      if (!cleanHub) return;
      let state = ensureHub(cleanHub);
      if (state.lastSeenSeq > 0 && latestSeq < state.lastSeenSeq) {
        state = emptyHubState();
        hubs.set(cleanHub, state);
      }
      if (!enteredConnected) return;
      if (state.connectedOnce) state.completions ??= new Map();
      state.connectedOnce = true;
      if (latestSeq > state.lastSeenSeq || state.catchupPending.size > 0) {
        if (state.catchupBaseSeq === null) state.catchupBaseSeq = state.lastSeenSeq;
        state.catchupUntil = latestSeq;
      } else {
        state.catchupUntil = null;
        state.catchupBaseSeq = null;
      }
    },

    processBatch(hubId, batch, rawAlerts) {
      const cleanHub = cleanId(hubId);
      if (!cleanHub || batch.length === 0) return [];
      const state = ensureHub(cleanHub);
      const alertIndex = indexAlerts(cleanHub, rawAlerts);
      const out: Alert[] = [];
      const livePending = new Map<string, PendingDecision>();
      let ordered = batch;
      let prevPosSeq = 0;
      let needsSort = false;
      for (const env of batch) {
        if (env.seq > 0) {
          if (env.seq < prevPosSeq) {
            needsSort = true;
            break;
          }
          prevPosSeq = env.seq;
        }
      }
      if (needsSort) {
        const positive = batch.filter((e) => e.seq > 0).sort((a, b) => a.seq - b.seq);
        let pi = 0;
        ordered = batch.map((e) => (e.seq > 0 ? positive[pi++]! : e));
      }

      for (const env of ordered) {
        if (env.seq > 0 && env.seq <= state.lastSeenSeq) continue;
        if (state.catchupUntil !== null && env.seq > state.catchupUntil) {
          promoteCatchup(state, livePending, limit);
        }

        const inCatchup =
          state.catchupUntil !== null && env.seq > 0 && env.seq <= state.catchupUntil;
        if (env.seq > 0) state.lastSeenSeq = env.seq;

        const ev = env.event;
        const sid =
          cleanId(env.session_id) ??
          (ev.type === "session_updated" ? cleanId(ev.session.id) : undefined);
        if (sid) {
          const markResolved = (id: string | undefined) => {
            if (!id) return;
            const key = makeKey(sid, id);
            addBounded(state.resolvedRequests, key, limit);
            state.catchupPending.delete(key);
            livePending.delete(key);
            state.deferredRequests.delete(key);
          };
          const recordDecision = (
            kind: "approval" | "question",
            id: string | undefined,
            deferred: boolean,
          ) => {
            if (state.archivedSessions.has(sid)) return;
            const alert = alertIndex.get(alertKey(sid, kind, id ?? ""));
            if (!alert) return;
            if (!id) {
              if (!inCatchup) out.push(alert);
              return;
            }
            const key = makeKey(sid, id);
            if (state.resolvedRequests.has(key) || state.notifiedRequests.has(key)) return;
            setBounded(
              inCatchup ? state.catchupPending : livePending,
              key,
              { sid, deferred, alert },
              limit,
            );
          };

          if (ev.type === "session_updated") {
            if (!ev.session.unread || ev.session.archived) state.completions?.delete(sid);
            else if (inCatchup && state.completions)
              setBounded(state.completions, sid, null, limit);
          } else if (ev.type === "turn_started") state.completions?.delete(sid);

          if (ev.type === "approval_resolved") {
            markResolved(cleanId(ev.approval_id));
          } else if (ev.type === "answer_pending" && ev.pending) {
            const key = makeKey(sid, ev.question_id);
            state.catchupPending.delete(key);
            livePending.delete(key);
          } else if (ev.type === "question_resolved") {
            markResolved(cleanId(ev.question_id));
          } else if (ev.type === "session_updated") {
            const ts = Number.isFinite(ev.session.updated_at) ? ev.session.updated_at : 0;
            const prevArchivedTs = state.archivedSessions.get(sid);
            if (ev.session.archived) {
              if (prevArchivedTs === undefined || ts >= prevArchivedTs) {
                state.archivedSessions.delete(sid);
                setBounded(state.archivedSessions, sid, ts, limit);
              }
              dropSessionPending(state.catchupPending, sid, false);
              dropSessionPending(livePending, sid, false);
              dropSessionDeferred(state.deferredRequests, sid);
            } else if (prevArchivedTs !== undefined && ts >= prevArchivedTs) {
              state.archivedSessions.delete(sid);
            }
          } else if (ev.type === "question_requested") {
            if (state.archivedSessions.has(sid)) continue;
            const id = cleanId(ev.request.id);
            if (id && ev.request.deferred)
              addBounded(state.deferredRequests, makeKey(sid, id), limit);
            if (!ev.request.awaiting_parent) recordDecision("question", id, ev.request.deferred);
          } else if (ev.type === "approval_requested") {
            recordDecision("approval", cleanId(ev.request.id), false);
          } else if (ev.type === "request_escalated") {
            const id = cleanId(ev.request_id);
            const deferred = Boolean(id && state.deferredRequests.has(makeKey(sid, id)));
            recordDecision("question", id, deferred);
          } else if (ev.type === "turn_finished") {
            const turnId = cleanId(ev.turn_id);
            const turnKey = turnId ? makeKey(sid, turnId) : null;
            const freshTurn = !turnKey || addBounded(state.handledTurns, turnKey, limit);
            if (freshTurn) {
              if (turnKey && inCatchup) state.catchupAddedTurns.add(turnKey);
              const keepDeferred = ev.ok && !ev.interrupted && !state.archivedSessions.has(sid);
              dropSessionPending(state.catchupPending, sid, keepDeferred);
              dropSessionPending(livePending, sid, keepDeferred);
              if (!keepDeferred) dropSessionDeferred(state.deferredRequests, sid);
              if (!ev.interrupted && !state.archivedSessions.has(sid)) {
                const alert = alertIndex.get(
                  alertKey(sid, ev.ok ? "done" : "failed", turnId ?? ""),
                );
                if (alert && !inCatchup) {
                  state.completions?.delete(sid);
                  out.push(alert);
                } else if (alert && state.completions?.has(sid)) state.completions.set(sid, alert);
              }
            }
          }
        }

        if (state.catchupUntil !== null && env.seq >= state.catchupUntil) {
          promoteCatchup(state, livePending, limit);
        }
      }

      if (state.catchupUntil === null) flushCompletions(state, out);
      flushPendingMap(state, livePending, out, limit);
      return out;
    },

    getLastSeenSeq(hubId) {
      const cleanHub = cleanId(hubId);
      return cleanHub ? (hubs.get(cleanHub)?.lastSeenSeq ?? 0) : 0;
    },

    hasActiveCatchup(hubId) {
      const cleanHub = cleanId(hubId);
      const state = cleanHub ? hubs.get(cleanHub) : undefined;
      return Boolean(state && state.catchupUntil !== null);
    },

    hasPendingCatchup(hubId) {
      const cleanHub = cleanId(hubId);
      const state = cleanHub ? hubs.get(cleanHub) : undefined;
      return Boolean(
        state &&
        state.catchupUntil !== null &&
        (state.catchupPending.size > 0 ||
          (state.completions && [...state.completions.values()].some(Boolean))),
      );
    },

    flushCatchup(hubId) {
      const cleanHub = cleanId(hubId);
      const state = cleanHub ? hubs.get(cleanHub) : undefined;
      if (!state || state.catchupUntil === null) return [];
      // 刷出未决审批、提问和续传中的未读结果，保持 catchupUntil 水位防护直至收齐或新连接接管，
      // 避免弱网静默超时提前放行后续迟到的历史 turn_finished 暴发。
      const out: Alert[] = [];
      flushCompletions(state, out);
      flushPendingMap(state, state.catchupPending, out, limit);
      return out;
    },

    discardCatchup(hubId, rollbackSeq = true, sealSeq = 0) {
      const cleanHub = cleanId(hubId);
      const state = cleanHub ? hubs.get(cleanHub) : undefined;
      if (!state) return;
      if (rollbackSeq) {
        if (state.catchupUntil !== null && state.catchupBaseSeq !== null) {
          state.lastSeenSeq = state.catchupBaseSeq;
          for (const turnKey of state.catchupAddedTurns) {
            state.handledTurns.delete(turnKey);
          }
        }
      } else {
        // 非回滚丢弃（如 stream_lagged）：密封已进入补齐水位或已知服务端最新序号，防旧序号事件变成实时弹窗风暴。
        const sealed = Math.max(
          state.lastSeenSeq,
          state.catchupUntil ?? 0,
          sealSeq > 0 ? sealSeq : 0,
        );
        state.lastSeenSeq = sealed;
      }
      state.catchupUntil = null;
      state.catchupBaseSeq = null;
      state.catchupAddedTurns.clear();
      state.completions = null;
      state.catchupPending.clear();
    },

    advanceLastSeenSeq(hubId, seq) {
      const cleanHub = cleanId(hubId);
      const state = cleanHub ? hubs.get(cleanHub) : undefined;
      if (!state || seq <= state.lastSeenSeq) return;
      state.lastSeenSeq = seq;
      if (state.catchupUntil !== null && seq >= state.catchupUntil) {
        state.catchupUntil = null;
        state.catchupBaseSeq = null;
        state.catchupAddedTurns.clear();
        state.completions = null;
        state.catchupPending.clear();
      }
    },

    leaveHub(hubId) {
      const cleanHub = cleanId(hubId);
      const state = cleanHub ? hubs.get(cleanHub) : undefined;
      if (!state) return;
      state.connectedOnce = false;
      // 离开 Hub 时同步清空 catchupPending 防止切回弹出幽灵通知，并同步回退水位与本轮补齐记录的 handledTurns。
      if (state.catchupUntil !== null && state.catchupBaseSeq !== null) {
        state.lastSeenSeq = state.catchupBaseSeq;
        for (const turnKey of state.catchupAddedTurns) {
          state.handledTurns.delete(turnKey);
        }
      }
      state.catchupUntil = null;
      state.catchupBaseSeq = null;
      state.catchupAddedTurns.clear();
      state.completions = null;
      state.catchupPending.clear();
    },

    clearHub(hubId) {
      const cleanHub = cleanId(hubId);
      if (cleanHub) hubs.delete(cleanHub);
    },

    reset() {
      hubs.clear();
    },
  };
}

export const alertBatch = createAlertBatcher();
