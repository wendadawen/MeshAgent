// 当前连接已向 Hub 声明的高频流订阅目标（独立轻模块，供 focusSync 写入、store 读取，零循环依赖）。

import type { Event, EventEnvelope } from "../protocol";

let filterActive = false;
let watchedSessionId: string | null = null;

/** 更新当前连接正在订阅高频正文/工具流的会话 ID（null 表示暂停全部正文流）。 */
export function setWatchedStreamSession(sessionId: string | null) {
  filterActive = true;
  watchedSessionId = sessionId;
}

/** 释放焦点绑定时恢复默认（未开启过滤，供测试清理与断连重置）。 */
export function clearWatchedStreamSession() {
  filterActive = false;
  watchedSessionId = null;
}

/** 该会话当前是否处于 Hub 高频正文/工具流推送范围内。 */
export function isSessionStreamWatched(sessionId: string): boolean {
  return !filterActive || watchedSessionId === sessionId;
}

function isStreamBodyEventType(type: Event["type"]): boolean {
  return (
    type === "text_delta" ||
    type === "thinking_delta" ||
    type === "stream_rollback" ||
    type === "tool_started" ||
    type === "tool_finished"
  );
}

/** 非关注会话收到回合结束且同批未携带正文/工具流时，说明服务端按 StreamFilter 跳过了正文，应标旧待切回重拉。 */
export function shouldMarkUnwatchedStale(
  sessionId: string,
  events: readonly EventEnvelope[],
): boolean {
  if (isSessionStreamWatched(sessionId)) return false;
  let sawTurnFinished = false;
  for (const env of events) {
    if (isStreamBodyEventType(env.event.type)) return false;
    if (env.event.type === "turn_finished") sawTurnFinished = true;
  }
  return sawTurnFinished;
}
