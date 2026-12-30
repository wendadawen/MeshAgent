// 当前连接已向 Hub 声明并确认的高频流订阅状态机（零外部依赖，防 SetFocus 在途竞态折叠残缺回合）。

import type { Event, EventEnvelope } from "../protocol";

let filterActive = false;
let confirmedWatched: string | null = null;
let pendingTarget: string | null = null;
let pendingPromise: Promise<void> | null = null;
let switchSeq = 0;

/** 仅在新连接初始未受限（Hub 默认 StreamFilter::All）时直接确认单会话订阅，零首屏延迟。 */
export function confirmStreamWatchImmediate(sessionId: string) {
  switchSeq += 1;
  filterActive = true;
  confirmedWatched = sessionId;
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
export function confirmStreamWatch(seq: number, sessionId: string) {
  if (seq !== switchSeq) return;
  confirmedWatched = sessionId;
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

export function isStreamBodyEventType(type: Event["type"]): boolean {
  return (
    type === "text_delta" ||
    type === "thinking_delta" ||
    type === "stream_rollback" ||
    type === "tool_started" ||
    type === "tool_finished"
  );
}

/** 判断事件批次是否包含正文/工具流事件（服务端启用 StreamFilter 时非关注会话不会收到此类事件）。 */
export function hasStreamBodyEvent(events: readonly EventEnvelope[]): boolean {
  return events.some((env) => isStreamBodyEventType(env.event.type));
}

/**
 * 未获确认的会话收到回合结束且该回合未携带任何正文/工具流时，说明服务端按 StreamFilter 跳过了正文：
 * 按回合分段检查，避免同批混杂旧回合正文与新回合被过滤结束时早退漏标 stale。
 */
export function shouldMarkUnwatchedStale(
  sessionId: string,
  events: readonly EventEnvelope[],
): boolean {
  if (isSessionStreamWatched(sessionId)) return false;
  let needsSort = false;
  let prevSeq = -Infinity;
  for (let i = 0; i < events.length; i += 1) {
    const seq = events[i]!.seq;
    if (typeof seq === "number" && Number.isFinite(seq)) {
      if (seq < prevSeq) {
        needsSort = true;
        break;
      }
      prevSeq = seq;
    }
  }
  const ordered = needsSort ? [...events].sort((a, b) => a.seq - b.seq) : events;
  let sawBodyInTurn = false;
  for (const env of ordered) {
    const type = env.event.type;
    if (isStreamBodyEventType(type)) {
      sawBodyInTurn = true;
    } else if (type === "turn_started") {
      sawBodyInTurn = false;
    } else if (type === "turn_finished") {
      if (!sawBodyInTurn) return true;
      sawBodyInTurn = false;
    }
  }
  return false;
}
