// 实时事件批次的通知收敛与重连补齐窗口：按 Hub、会话与真实请求/轮次 ID 去重、抵消已解决事项，
// 并在补齐期间抑制历史完成提醒，同时保留仍需真人决定的未解决审批/提问及其真实定位目标。

import type { EventEnvelope } from "../protocol";
import type { Alert } from "./types";

const MAX_DEDUP_KEYS = 512;

interface PendingDecision {
  sid: string;
  deferred: boolean;
  alert: Alert;
}

interface HubAlertState {
  lastSeenSeq: number;
  /** 补齐截止序号；为 null 时表示已进入实时模式。 */
  catchupUntil: number | null;
  /** 补齐窗口内仍未解决的真人决策（按 `sessionId\0requestId` 归并）。 */
  catchupPending: Map<string, PendingDecision>;
  /** 已知异步提问键，用于 `request_escalated` 继承 deferred 属性。 */
  deferredRequests: Set<string>;
  /** 已处理/提醒过的轮次键 `sessionId\0turnId`（有界 FIFO）。 */
  handledTurns: Set<string>;
  /** 已提醒过的审批/提问键 `sessionId\0requestId`（有界 FIFO）。 */
  notifiedRequests: Set<string>;
  /** 已解决的审批/提问键 `sessionId\0requestId`（有界 FIFO）。 */
  resolvedRequests: Set<string>;
}

export interface AlertBatcher {
  onConnected(hubId: string, latestSeq: number, enteredConnected: boolean): void;
  processBatch(hubId: string | null, batch: EventEnvelope[], rawAlerts: Alert[]): Alert[];
  flushCatchup(hubId: string | null): Alert[];
  leaveHub(hubId: string | null): void;
  clearHub(hubId: string | null): void;
  reset(): void;
}

const emptyHubState = (): HubAlertState => ({
  lastSeenSeq: 0,
  catchupUntil: null,
  catchupPending: new Map(),
  deferredRequests: new Set(),
  handledTurns: new Set(),
  notifiedRequests: new Set(),
  resolvedRequests: new Set(),
});

const cleanId = (value: string | null | undefined): string | undefined => {
  const trimmed = value?.trim();
  return trimmed ? trimmed : undefined;
};

const makeKey = (sid: string, id: string) => `${sid}\0${id}`;

/** 有界 FIFO 集合写入：已存在返回 false，新写入返回 true 并在超限时淘汰最旧键。 */
function addBounded(set: Set<string>, key: string): boolean {
  if (set.has(key)) return false;
  set.add(key);
  if (set.size > MAX_DEDUP_KEYS) {
    const oldest = set.values().next().value;
    if (oldest !== undefined) set.delete(oldest);
  }
  return true;
}

function alertMatchesEnvelope(alert: Alert, env: EventEnvelope): boolean {
  const sid = cleanId(env.session_id);
  if (!sid || !alert.target || alert.target.sessionId !== sid) return false;
  const ev = env.event;
  if (ev.type === "turn_finished") {
    return (
      !ev.interrupted &&
      alert.kind === (ev.ok ? "done" : "failed") &&
      alert.target.turnId === cleanId(ev.turn_id)
    );
  }
  if (ev.type === "approval_requested") {
    return alert.kind === "approval" && alert.target.requestId === cleanId(ev.request.id);
  }
  if (ev.type === "question_requested") {
    return (
      !ev.request.awaiting_parent &&
      alert.kind === "question" &&
      alert.target.requestId === cleanId(ev.request.id)
    );
  }
  if (ev.type === "request_escalated") {
    return (
      alert.kind === (ev.is_question ? "question" : "approval") &&
      alert.target.requestId === cleanId(ev.request_id)
    );
  }
  return false;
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

function flushPendingMap(
  state: HubAlertState,
  pending: Map<string, PendingDecision>,
  out: Alert[],
) {
  for (const [key, item] of pending) {
    if (state.resolvedRequests.has(key) || state.notifiedRequests.has(key)) continue;
    addBounded(state.notifiedRequests, key);
    out.push(item.alert);
  }
  pending.clear();
}

/** 补齐窗口在批次内结束时把未决项并入本批 livePending，让同批后续解决/结束事件仍能抵消。 */
function promoteCatchup(state: HubAlertState, livePending: Map<string, PendingDecision>) {
  state.catchupUntil = null;
  for (const [key, item] of state.catchupPending) {
    if (state.resolvedRequests.has(key) || state.notifiedRequests.has(key)) continue;
    if (!livePending.has(key)) livePending.set(key, item);
  }
  state.catchupPending.clear();
}

export function createAlertBatcher(): AlertBatcher {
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
      if (latestSeq > 0 && state.lastSeenSeq < latestSeq) state.catchupUntil = latestSeq;
      else if (state.catchupPending.size === 0) state.catchupUntil = null;
    },

    processBatch(hubId, batch, rawAlerts) {
      const cleanHub = cleanId(hubId);
      if (!cleanHub || batch.length === 0) return [];
      const state = ensureHub(cleanHub);
      const out: Alert[] = [];
      const livePending = new Map<string, PendingDecision>();
      let alertIdx = 0;

      for (const env of batch) {
        let alert: Alert | null = null;
        const candidate = rawAlerts[alertIdx];
        if (candidate && alertMatchesEnvelope(candidate, env)) {
          alert = candidate;
          alertIdx += 1;
        }
        if (env.seq > 0 && env.seq <= state.lastSeenSeq) continue;
        if (state.catchupUntil !== null && env.seq > state.catchupUntil) {
          promoteCatchup(state, livePending);
        }

        const inCatchup =
          state.catchupUntil !== null && env.seq > 0 && env.seq <= state.catchupUntil;
        if (env.seq > 0) state.lastSeenSeq = env.seq;

        const sid = cleanId(env.session_id);
        const ev = env.event;
        if (sid) {
          const markResolved = (id: string | undefined) => {
            if (!id) return;
            const key = makeKey(sid, id);
            addBounded(state.resolvedRequests, key);
            state.catchupPending.delete(key);
            livePending.delete(key);
            state.deferredRequests.delete(key);
          };
          const recordDecision = (id: string | undefined, deferred: boolean) => {
            if (!alert) return;
            if (!id) {
              if (!inCatchup) out.push(alert);
              return;
            }
            const key = makeKey(sid, id);
            if (state.resolvedRequests.has(key) || state.notifiedRequests.has(key)) return;
            const bucket = inCatchup ? state.catchupPending : livePending;
            if (!bucket.has(key)) bucket.set(key, { sid, deferred, alert });
          };

          if (ev.type === "approval_resolved") {
            markResolved(cleanId(ev.approval_id));
          } else if (ev.type === "question_resolved") {
            markResolved(cleanId(ev.question_id));
          } else if (ev.type === "session_cleared") {
            dropSessionPending(state.catchupPending, sid, false);
            dropSessionPending(livePending, sid, false);
            const prefix = `${sid}\0`;
            for (const key of state.deferredRequests) {
              if (key.startsWith(prefix)) state.deferredRequests.delete(key);
            }
          } else if (ev.type === "question_requested") {
            const id = cleanId(ev.request.id);
            if (id && ev.request.deferred) addBounded(state.deferredRequests, makeKey(sid, id));
            recordDecision(id, ev.request.deferred);
          } else if (ev.type === "approval_requested") {
            recordDecision(cleanId(ev.request.id), false);
          } else if (ev.type === "request_escalated") {
            const id = cleanId(ev.request_id);
            recordDecision(id, Boolean(id && state.deferredRequests.has(makeKey(sid, id))));
          } else if (ev.type === "turn_finished") {
            const turnId = cleanId(ev.turn_id);
            const freshTurn = !turnId || addBounded(state.handledTurns, makeKey(sid, turnId));
            if (freshTurn) {
              const keepDeferred = ev.ok && !ev.interrupted;
              dropSessionPending(state.catchupPending, sid, keepDeferred);
              dropSessionPending(livePending, sid, keepDeferred);
              if (!keepDeferred) {
                const prefix = `${sid}\0`;
                for (const key of state.deferredRequests) {
                  if (key.startsWith(prefix)) state.deferredRequests.delete(key);
                }
              }
              if (!inCatchup && alert) out.push(alert);
            }
          }
        }

        if (state.catchupUntil !== null && env.seq >= state.catchupUntil) {
          promoteCatchup(state, livePending);
        }
      }

      flushPendingMap(state, livePending, out);
      return out;
    },

    flushCatchup(hubId) {
      const cleanHub = cleanId(hubId);
      const state = cleanHub ? hubs.get(cleanHub) : undefined;
      if (!state || state.catchupUntil === null) return [];
      state.catchupUntil = null;
      const out: Alert[] = [];
      flushPendingMap(state, state.catchupPending, out);
      return out;
    },

    leaveHub(hubId) {
      const cleanHub = cleanId(hubId);
      const state = cleanHub ? hubs.get(cleanHub) : undefined;
      if (!state) return;
      state.catchupUntil = null;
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
