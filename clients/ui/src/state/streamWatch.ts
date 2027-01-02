// 当前连接已向 Hub 声明并确认的高频流订阅状态机（零外部依赖，防 SetFocus 在途竞态折叠残缺回合）。

import type { Event, EventEnvelope } from "../protocol";

let filterActive = false;
let confirmedWatched: string | null = null;
/** 不晚于此序号的事件仍按旧过滤发出，可能缺正文。 */
let completeAfter = 0;
let pendingTarget: string | null = null;
let pendingPromise: Promise<void> | null = null;
let switchSeq = 0;

/** 仅在新连接初始未受限（Hub 默认 StreamFilter::All）时直接确认单会话订阅，零首屏延迟。 */
export function confirmStreamWatchImmediate(sessionId: string) {
  switchSeq += 1;
  filterActive = true;
  confirmedWatched = sessionId;
  completeAfter = 0;
  pendingTarget = null;
  pendingPromise = null;
}

/** 悲观暂停订阅（切后台、退列表或离开会话时立刻生效，确保未确认期绝不折叠过滤流）。 */
export function setStreamUnwatched() {
  switchSeq += 1;
  filterActive = true;
  confirmedWatched = null;
  pendingTarget = null;
  pendingPromise = null;
}

/** 切入目标会话前进入待确认态：在 Hub 返回 SetFocus 确认并刷空预聚焦缓冲前，始终按未订阅拦截残缺事件。 */
export function beginStreamSwitch(
  sessionId: string,
  waitForConfirm: Promise<void>,
  resetConfirmed = false,
): number {
  switchSeq += 1;
  filterActive = true;
  if (resetConfirmed || confirmedWatched !== sessionId) {
    confirmedWatched = null;
  }
  pendingTarget = sessionId;
  pendingPromise = waitForConfirm;
  return switchSeq;
}

/** Hub 确认 SetFocus 后提交生效（若期间已被更新的切换覆盖则静默丢弃）。 */
export function confirmStreamWatch(seq: number, sessionId: string, sentSeq: number) {
  if (seq !== switchSeq) return;
  confirmedWatched = sessionId;
  completeAfter = sentSeq;
  pendingTarget = null;
  pendingPromise = null;
}

/** SetFocus 失败或被取消时释放等待门，但不提前放行确认态。 */
export function finishStreamSwitch(seq: number) {
  if (seq !== switchSeq) return;
  pendingTarget = null;
  pendingPromise = null;
}

/** 断连或释放焦点绑定时重置状态（供测试清理与重连重建）。 */
export function clearWatchedStreamSession() {
  switchSeq += 1;
  filterActive = false;
  confirmedWatched = null;
  pendingTarget = null;
  pendingPromise = null;
}

/** 该会话当前是否已获 Hub 确认处于无过滤推送范围内。 */
export function isSessionStreamWatched(sessionId: string): boolean {
  return !filterActive || confirmedWatched === sessionId;
}

/** 该会话是否已由 Hub 显式确认过单会话订阅（子会话默认不随 StreamFilter::All 推送，必须显式确认）。 */
export function isSessionExplicitlyConfirmed(sessionId: string): boolean {
  return filterActive && confirmedWatched === sessionId;
}

/** 若目标会话正等待 SetFocus 确认，返回可等待的同步屏障，保证 get_session 绝不早于服务端切流发出。 */
export function pendingStreamWatchPromise(sessionId: string): Promise<void> | null {
  return pendingTarget === sessionId ? pendingPromise : null;
}

const TURN_EVENTS: ReadonlySet<Event["type"]> = new Set<Event["type"]>([
  "user_message",
  "user_steered",
  "turn_started",
  "turn_finished",
  "text_delta",
  "thinking_delta",
  "stream_rollback",
  "tool_started",
  "tool_finished",
  "approval_requested",
  "question_requested",
]);

/** 批次是否属于某个轮次。Hub 不向未订阅的会话推正文，这类事件出现就说明内容不全。 */
export function hasTurnEvent(events: readonly EventEnvelope[]): boolean {
  return events.some((env) => TURN_EVENTS.has(env.event.type));
}

/** 这批事件之间是否可能缺了正文。 */
export function mayMissBody(sessionId: string, open: boolean, events: readonly EventEnvelope[]) {
  const suspect = isSessionStreamWatched(sessionId)
    ? events.filter((env) => filterActive && env.seq <= completeAfter)
    : events;
  return (open && suspect === events) || hasTurnEvent(suspect);
}
