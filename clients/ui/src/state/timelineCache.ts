// 仅缓存同一 Hub 的已加载时间线。挂起正文不参与提醒和控制状态的第二次结算。
import type { EventEnvelope } from "../protocol";
import { foldEvents } from "./timeline";
import type { Timeline } from "./types";

const MAX_CACHED = 24;
const MAX_EVENTS = 24_000;
const MAX_BYTES = 48 * 1024 * 1024;
const MAX_PENDING = 256;
const MAX_PENDING_BYTES = 512 * 1024;

type Timelines = Record<string, Timeline>;
interface Usage {
  count: number;
  bytes: number;
  pending: EventEnvelope[];
  pendingBytes: number;
  stale: boolean;
}
const recent = new Map<string, Usage>();

/** 按 (hubId, sessionId) 维护离线水合代际号：线上加载、waiting_approval 清空、重连重置或删会话时递增作废旧回调。 */
const hydrationGens = new Map<string, number>();
let globalHydrationGen = 0;

interface HydrationToken {
  global: number;
  session: number;
}

const hydrationKey = (hubId: string, sessionId: string) => `${hubId}\0${sessionId}`;

export function captureHydrationGen(hubId: string, sessionId: string): HydrationToken {
  return {
    global: globalHydrationGen,
    session: hydrationGens.get(hydrationKey(hubId, sessionId)) ?? 0,
  };
}

export function isHydrationCurrent(
  hubId: string,
  sessionId: string,
  token: HydrationToken,
): boolean {
  return (
    globalHydrationGen === token.global &&
    (hydrationGens.get(hydrationKey(hubId, sessionId)) ?? 0) === token.session
  );
}

export function invalidateSessionHydration(hubId: string | null, sessionId: string) {
  if (!hubId) return;
  const key = hydrationKey(hubId, sessionId);
  hydrationGens.set(key, (hydrationGens.get(key) ?? 0) + 1);
}

export function invalidateAllHydrations() {
  globalHydrationGen += 1;
  hydrationGens.clear();
}

/** 保守估算字符串与事件对象开销；不重新序列化图片或扫描历史。 */
function estimate(env: EventEnvelope) {
  const e = env.event;
  let chars = 0;
  switch (e.type) {
    case "user_message":
    case "user_steered":
      chars = e.text.length;
      for (const image of e.images) chars += image.data_base64.length;
      break;
    case "text_delta":
    case "thinking_delta":
      chars = e.text.length;
      break;
    case "tool_started":
      chars = e.input_summary.length;
      break;
    case "tool_finished":
      chars = e.output_summary.length + (e.input_summary?.length ?? 0);
      break;
    case "approval_requested":
      chars = e.request.summary.length + (e.request.detail?.length ?? 0);
      break;
    case "question_requested":
      for (const item of e.request.items) chars += item.prompt.length;
      break;
    case "question_resolved":
      chars = e.answer.length;
      break;
    case "turn_finished":
      chars = e.error?.detail?.length ?? 0;
      break;
    case "queue_updated":
      for (const q of e.queue) {
        chars += q.text.length;
        for (const image of q.images) chars += image.data_base64.length;
      }
      break;
    case "session_updated":
      chars = 512 + e.session.title.length + (e.session.cwd?.length ?? 0);
      break;
    default:
      break;
  }
  return 192 + 2 * chars;
}

function usage(id: string) {
  let entry = recent.get(id);
  if (!entry) {
    entry = { count: 0, bytes: 0, pending: [], pendingBytes: 0, stale: false };
    recent.set(id, entry);
  }
  return entry;
}

export function touchTimeline(id: string) {
  const value = recent.get(id);
  if (value) {
    recent.delete(id);
    recent.set(id, value);
  }
}

/** 清空指定会话尚未折叠的后台挂起缓冲，防止被 StreamFilter 标旧的残缺事件在切回时误折叠。 */
export function clearPendingTimeline(id: string) {
  const entry = recent.get(id);
  if (!entry) return;
  entry.pending = [];
  entry.pendingBytes = 0;
  entry.stale = false;
}

export function forgetTimelines(next?: Timelines) {
  if (!next) {
    recent.clear();
    invalidateAllHydrations();
    return;
  }
  for (const id of recent.keys()) if (!next[id]) recent.delete(id);
}

export function trackPage(id: string, events: EventEnvelope[], reset = false) {
  if (reset) recent.delete(id);
  const entry = usage(id);
  entry.count += events.length;
  for (const env of events) entry.bytes += estimate(env);
}

/** 任何路径切换活跃会话（包括通知）时都按访问顺序淘汰，活跃会话始终保留。 */
export function pruneTimelines(timelines: Timelines, activeId: string | null): Timelines {
  // 先清掉已不在 timelines 中的幽灵计数条目，避免按虚高体积误删正常会话。
  for (const id of recent.keys()) {
    if (!(id in timelines)) recent.delete(id);
  }
  let count = 0,
    bytes = 0;
  for (const item of recent.values()) {
    count += item.count + item.pending.length;
    bytes += item.bytes + item.pendingBytes;
  }
  let next = timelines;
  for (const [id, item] of recent) {
    if (recent.size <= MAX_CACHED && count <= MAX_EVENTS && bytes <= MAX_BYTES) break;
    if (id === activeId) continue;
    count -= item.count + item.pending.length;
    bytes -= item.bytes + item.pendingBytes;
    recent.delete(id);
    if (next === timelines) next = { ...timelines };
    delete next[id];
  }
  return next;
}

export function resumeTimeline(id: string, tl: Timeline): Timeline {
  if (!tl.loaded) return tl;
  const entry = recent.get(id);
  if (!entry) return tl;
  // 超限后拒绝在有缺口的时间线上继续推进游标，保留原快照直至首页重载完成。
  if (entry.stale) return { ...tl, loaded: false, loadingMore: false };
  if (!entry.pending.length) return tl;
  const next = foldEvents(entry.pending, tl);
  if (next !== tl) {
    entry.count += entry.pending.length;
    entry.bytes += entry.pendingBytes;
  }
  entry.pending = [];
  entry.pendingBytes = 0;
  return next;
}

/** 审批/提问卡片属于同步控制状态。只结算纯控制段，不越过待折叠的正文推进游标。 */
function decision(env: EventEnvelope) {
  const type = env.event.type;
  return (
    type === "approval_requested" ||
    type === "approval_resolved" ||
    type === "question_requested" ||
    type === "question_resolved" ||
    type === "request_escalated"
  );
}
function controlOnly(env: EventEnvelope) {
  const type = env.event.type;
  return (
    type === "turn_started" ||
    type === "session_updated" ||
    type === "queue_updated" ||
    decision(env)
  );
}

export function applyTimelineBatch(
  id: string,
  tl: Timeline,
  events: EventEnvelope[],
  visible: boolean,
): Timeline {
  if (!tl.loaded) return tl;
  const entry = usage(id);
  if (visible) {
    const base = resumeTimeline(id, tl);
    if (entry.stale) return base;
    const next = foldEvents(events, base);
    if (next !== base) trackPage(id, events);
    return next;
  }
  if (entry.stale) return { ...tl, loaded: false, loadingMore: false };
  for (const env of events) {
    if (env.seq <= (entry.pending.at(-1)?.seq ?? tl.lastSeq)) continue;
    const bytes = estimate(env);
    if (entry.pending.length >= MAX_PENDING || entry.pendingBytes + bytes > MAX_PENDING_BYTES) {
      entry.pending = [];
      entry.pendingBytes = 0;
      entry.stale = true;
      break;
    }
    entry.pendingBytes += bytes;
    entry.pending.push(env);
  }
  if (entry.stale) return { ...tl, loaded: false, loadingMore: false };
  if (events.some(decision) && entry.pending.every(controlOnly)) return resumeTimeline(id, tl);
  return tl;
}
