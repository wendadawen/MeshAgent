// 聚焦窗口应用内可点击跳转 Toast 分流与过期自动撤回：
// 维护稳定的 dedup tag 注册表，点击复用 notificationTarget 直达目标会话与锚点，
// 在进入目标会话、审批/提问解决或会话归档时精准撤回对应 Toast。

import type { NotifyTarget } from "../bridge/interface";
import type { EventEnvelope } from "../protocol";
import { cleanId } from "../lib/format";
import { onSessionsDropped } from "./sessionIndex";
import { dismissToast, toast, useMesh } from "./store";
import type { Alert } from "./types";

const MAX_NOTIFY_TOASTS = 3;
const MAX_DEFERRED_KEYS = 512;
const DONE_TOAST_MS = 8000;

interface TrackedNotifyToast {
  key: string;
  toastId: number;
  hubId: string;
  sessionId: string;
  kind: Alert["kind"];
  requestId?: string;
  turnId?: string;
  timer?: ReturnType<typeof setTimeout>;
}

type NotifyToastNavigator = (target: NotifyTarget) => boolean | void;

let navigator: NotifyToastNavigator | null = null;
const tracked = new Map<string, TrackedNotifyToast>();
const deferredRequests = new Set<string>();
let offToastSync: (() => void) | null = null;

function ensureToastWatcher() {
  if (tracked.size > 0 && !offToastSync) {
    offToastSync = useMesh.subscribe((state, prev) => {
      if (state.toasts !== prev.toasts) syncTracked();
    });
  } else if (tracked.size === 0 && offToastSync) {
    offToastSync();
    offToastSync = null;
  }
}

export function setNotifyToastNavigator(fn: NotifyToastNavigator | null) {
  navigator = fn;
}

/** 仅在连接层已挂载应用内路由时才把通知转为可点击 Toast，避免无路由时出现无效跳转按钮。 */
export function hasNotifyToastNavigator(): boolean {
  return navigator !== null;
}

function buildToastKey(target: NotifyTarget): string | null {
  const hubId = cleanId(target.hubId);
  const sessionId = cleanId(target.sessionId);
  if (!hubId || !sessionId) return null;
  if (target.kind === "approval" || target.kind === "question") {
    const reqId = cleanId(target.requestId);
    return reqId
      ? `req:${hubId}\0${sessionId}\0${reqId}`
      : `kind:${hubId}\0${sessionId}\0${target.kind}`;
  }
  const turnId = cleanId(target.turnId);
  return turnId
    ? `turn:${hubId}\0${sessionId}\0${turnId}`
    : `kind:${hubId}\0${sessionId}\0${target.kind}`;
}

function removeEntry(key: string) {
  const entry = tracked.get(key);
  if (!entry) return;
  tracked.delete(key);
  if (entry.timer) clearTimeout(entry.timer);
  dismissToast(entry.toastId);
  ensureToastWatcher();
}

function syncTracked() {
  const alive = new Set(useMesh.getState().toasts.map((t) => t.id));
  for (const [key, entry] of Array.from(tracked.entries())) {
    if (!alive.has(entry.toastId)) {
      if (entry.timer) clearTimeout(entry.timer);
      tracked.delete(key);
    }
  }
  ensureToastWatcher();
}

function pruneOverflow(maxKeep = MAX_NOTIFY_TOASTS) {
  syncTracked();
  while (tracked.size > maxKeep) {
    // 优先淘汰已结束的 done/failed 通知，保留尚未决定的审批/提问入口。
    let victim: string | undefined;
    for (const [key, entry] of tracked) {
      if (entry.kind === "done" || entry.kind === "failed") {
        victim = key;
        break;
      }
    }
    if (victim === undefined) victim = tracked.keys().next().value;
    if (victim === undefined) break;
    removeEntry(victim);
  }
}

/** 发出带「前往查看」跳转动作的应用内通知 Toast，同键自动去重替换。 */
export function showNotifyToast(alert: Alert, bodyText: string): number | null {
  const target = alert.target;
  if (!target) return null;
  const hubId = cleanId(target.hubId);
  const sessionId = cleanId(target.sessionId);
  const key = buildToastKey(target);
  if (!hubId || !sessionId || !key) return null;

  // 若同 dedup key 已存在通知条，先撤回旧条再发新条；入队前先按优先级腾出槽位，防 appendCappedToast 按插入序误淘汰活审批。
  removeEntry(key);
  pruneOverflow(MAX_NOTIFY_TOASTS - 1);

  const label = `${alert.title} · ${bodyText}`;
  const icon = alert.kind === "failed" || alert.kind === "approval" ? "alert" : "check";
  const tone = alert.kind === "failed" ? "error" : "info";
  const toastId = toast(label, icon, "", tone, {
    label: "前往查看",
    onClick: () => {
      if (!navigator) return;
      if (navigator(target) !== false && tracked.get(key)?.toastId === toastId) removeEntry(key);
    },
  });

  const entry: TrackedNotifyToast = {
    key,
    toastId,
    hubId,
    sessionId,
    kind: target.kind,
    ...(target.requestId ? { requestId: target.requestId } : {}),
    ...(target.turnId ? { turnId: target.turnId } : {}),
  };
  if (alert.kind === "done" || alert.kind === "failed") {
    entry.timer = setTimeout(() => removeEntry(key), DONE_TOAST_MS);
  }
  tracked.set(key, entry);
  ensureToastWatcher();
  pruneOverflow();
  return toastId;
}

/** 用户进入目标会话时自动撤回该会话下的所有过期应用内通知 Toast。 */
export function dismissNotifyToastsForSession(hubId: string | null, sessionId: string | null) {
  const cleanHub = cleanId(hubId);
  const cleanSid = cleanId(sessionId);
  if (!cleanHub || !cleanSid) return;
  for (const [key, entry] of Array.from(tracked.entries())) {
    if (entry.hubId === cleanHub && entry.sessionId === cleanSid) removeEntry(key);
  }
}

onSessionsDropped((hubId, droppedIds) => {
  for (const sid of droppedIds) dismissNotifyToastsForSession(hubId, sid);
});

/** 审批或提问已解决时精准撤回对应 requestId 的应用内通知 Toast。 */
function dismissNotifyToastForRequest(
  hubId: string | null,
  sessionId: string | null,
  requestId: string | null | undefined,
) {
  const cleanHub = cleanId(hubId);
  const cleanSid = cleanId(sessionId);
  const cleanReq = cleanId(requestId);
  if (!cleanHub || !cleanSid || !cleanReq) return;
  const key = `req:${cleanHub}\0${cleanSid}\0${cleanReq}`;
  removeEntry(key);
}

function deferredKey(hubId: string, sessionId: string, requestId: string) {
  return `${hubId}\0${sessionId}\0${requestId}`;
}

/** 有界 FIFO 记录异步提问键，防止长时间运行无界增长（供实时流与重连快照共用）。 */
export function rememberDeferredRequest(hubId: string, sessionId: string, requestId: string) {
  const cleanHub = cleanId(hubId);
  const cleanSid = cleanId(sessionId);
  const cleanReq = cleanId(requestId);
  if (!cleanHub || !cleanSid || !cleanReq) return;
  const key = deferredKey(cleanHub, cleanSid, cleanReq);
  if (deferredRequests.has(key)) return;
  deferredRequests.add(key);
  if (deferredRequests.size > MAX_DEFERRED_KEYS) {
    const oldest = deferredRequests.values().next().value;
    if (oldest !== undefined) deferredRequests.delete(oldest);
  }
}

function isDeferredQuestionInTimeline(sessionId: string, requestId: string): boolean {
  const tl = useMesh.getState().timelines[sessionId];
  if (!tl) return false;
  for (let i = tl.entries.length - 1; i >= 0; i -= 1) {
    const entry = tl.entries[i];
    if (entry?.kind !== "turn") continue;
    for (const part of entry.parts) {
      if (part.kind === "question" && part.id === requestId) return part.deferred;
    }
  }
  return false;
}

/** 批量检查实时事件（按 seq 水位去重与 updated_at 新鲜度校验），撤回已解决审批/提问、已结束回合决策、已读完成或已归档会话的通知 Toast。 */
export function dismissNotifyToastsForBatch(
  hubId: string | null,
  batch: EventEnvelope[],
  minSeq = 0,
) {
  const cleanHub = cleanId(hubId);
  if (!cleanHub || batch.length === 0) return;
  const sessionUpdatedAt = new Map<string, number>();
  for (const s of useMesh.getState().sessions) {
    sessionUpdatedAt.set(s.id, s.updated_at);
  }
  for (const env of batch) {
    if (minSeq > 0 && env.seq > 0 && env.seq <= minSeq) continue;
    const ev = env.event;
    if (ev.type === "question_requested" && env.session_id) {
      const reqId = cleanId(ev.request.id);
      if (reqId && ev.request.deferred) {
        rememberDeferredRequest(cleanHub, env.session_id, reqId);
      }
    } else if (ev.type === "approval_resolved") {
      dismissNotifyToastForRequest(cleanHub, env.session_id, ev.approval_id);
    } else if (ev.type === "question_resolved") {
      const cleanSid = cleanId(env.session_id);
      const cleanReq = cleanId(ev.question_id);
      if (cleanSid && cleanReq) deferredRequests.delete(deferredKey(cleanHub, cleanSid, cleanReq));
      dismissNotifyToastForRequest(cleanHub, env.session_id, ev.question_id);
    } else if (ev.type === "turn_finished" && env.session_id) {
      const cleanSid = cleanId(env.session_id);
      if (!cleanSid) continue;
      const keepDeferred = ev.ok && !ev.interrupted;
      for (const [key, entry] of Array.from(tracked.entries())) {
        if (entry.hubId !== cleanHub || entry.sessionId !== cleanSid) continue;
        if (entry.kind === "approval") {
          removeEntry(key);
        } else if (entry.kind === "question") {
          const isDeferred = Boolean(
            entry.requestId &&
            (deferredRequests.has(deferredKey(cleanHub, cleanSid, entry.requestId)) ||
              isDeferredQuestionInTimeline(cleanSid, entry.requestId)),
          );
          if (!keepDeferred || !isDeferred) removeEntry(key);
        }
      }
      if (!keepDeferred) {
        const prefix = `${cleanHub}\0${cleanSid}\0`;
        for (const k of Array.from(deferredRequests))
          if (k.startsWith(prefix)) deferredRequests.delete(k);
      }
    } else if (ev.type === "session_updated") {
      const prevTs = sessionUpdatedAt.get(ev.session.id);
      if (prevTs !== undefined && ev.session.updated_at < prevTs) continue;
      sessionUpdatedAt.set(ev.session.id, ev.session.updated_at);
      if (ev.session.archived) {
        const prefix = `${cleanHub}\0${ev.session.id}\0`;
        for (const k of Array.from(deferredRequests))
          if (k.startsWith(prefix)) deferredRequests.delete(k);
        dismissNotifyToastsForSession(cleanHub, ev.session.id);
      } else if (!ev.session.unread) {
        for (const [key, entry] of Array.from(tracked.entries())) {
          if (
            entry.hubId === cleanHub &&
            entry.sessionId === ev.session.id &&
            (entry.kind === "done" || entry.kind === "failed")
          ) {
            removeEntry(key);
          }
        }
      }
    }
  }
}

/** 切换或移除 Hub 时清理归属该 Hub 的全部通知 Toast。 */
export function dismissNotifyToastsForHub(hubId: string | null) {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return;
  const prefix = `${cleanHub}\0`;
  for (const k of Array.from(deferredRequests))
    if (k.startsWith(prefix)) deferredRequests.delete(k);
  for (const [key, entry] of Array.from(tracked.entries())) {
    if (entry.hubId === cleanHub) removeEntry(key);
  }
}

export function clearAllNotifyToasts() {
  deferredRequests.clear();
  for (const key of Array.from(tracked.keys())) removeEntry(key);
  ensureToastWatcher();
}

/** 锁存当前归属指定 Hub 的活跃待决审批/提问 Toast 实例（key -> toastId），防止对账误撤在途新弹出项。 */
export function snapshotPendingDecisionToasts(hubId: string | null): Map<string, number> {
  const snapshot = new Map<string, number>();
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return snapshot;
  syncTracked();
  for (const [key, entry] of tracked) {
    if (entry.hubId !== cleanHub) continue;
    if (entry.kind !== "approval" && entry.kind !== "question") continue;
    if (cleanId(entry.requestId)) snapshot.set(key, entry.toastId);
  }
  return snapshot;
}

/** 依据服务端权威 `list_pending` 快照撤回已在他端解决的僵尸 Toast；传入快照时仅撤回发起前已存在的实例。 */
export function reconcileNotifyToastsForPending(
  hubId: string | null,
  liveKeys: ReadonlySet<string>,
  onlySnapshot?: ReadonlyMap<string, number>,
) {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return;
  for (const [key, entry] of Array.from(tracked.entries())) {
    if (entry.hubId !== cleanHub) continue;
    if (entry.kind !== "approval" && entry.kind !== "question") continue;
    if (onlySnapshot && onlySnapshot.get(key) !== entry.toastId) continue;
    const reqId = cleanId(entry.requestId);
    if (!reqId) continue;
    if (!liveKeys.has(`${entry.sessionId}\0${reqId}`)) {
      deferredRequests.delete(deferredKey(cleanHub, entry.sessionId, reqId));
      removeEntry(key);
    }
  }
}

/** 是否存在当前归属指定 Hub 的活跃审批/提问通知 Toast。 */
export function hasPendingDecisionNotifyToasts(hubId: string | null): boolean {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return false;
  syncTracked();
  for (const entry of tracked.values()) {
    if (entry.hubId === cleanHub && (entry.kind === "approval" || entry.kind === "question")) {
      return true;
    }
  }
  return false;
}

/** 仅供单测检查当前活跃通知 Toast key 集合（同时剔除已被外部手动关闭的条目）。 */
export function activeNotifyToastKeys(): string[] {
  syncTracked();
  return Array.from(tracked.keys());
}
