// 仅缓存同一 Hub 的已加载时间线。挂起正文不参与提醒和控制状态的第二次结算。
import type { EventEnvelope } from "../protocol";
import { hasStreamBodyEvent, isSessionStreamWatched, isStreamBodyEventType } from "./streamWatch";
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
  pendingSeqs: Set<number>;
  maxPendingSeq: number;
  pendingOutOfOrder: boolean;
  pendingBytes: number;
  stale: boolean;
}
const recent = new Map<string, Usage>();

const MAX_HYDRATION_GENS = 256;
/** 按 (hubId, sessionId) 维护离线水合代际号：线上加载、waiting_approval 清空、重连重置或删会话时递增作废旧回调。 */
const hydrationGens = new Map<string, number>();
let globalHydrationGen = 0;
let hydrationSeq = 0;
let hydrationEvictedUpTo = 0;

interface HydrationToken {
  global: number;
  session: number;
  capturedAt: number;
}

const hydrationKey = (hubId: string, sessionId: string) => `${hubId}\0${sessionId}`;

export function captureHydrationGen(hubId: string, sessionId: string): HydrationToken {
  return {
    global: globalHydrationGen,
    session: hydrationGens.get(hydrationKey(hubId, sessionId)) ?? 0,
    capturedAt: hydrationSeq,
  };
}

export function isHydrationCurrent(
  hubId: string,
  sessionId: string,
  token: HydrationToken,
): boolean {
  if (globalHydrationGen !== token.global) return false;
  const current = hydrationGens.get(hydrationKey(hubId, sessionId)) ?? 0;
  if (current !== token.session) return false;
  // 若该会话失效记录已因超出上限被淘汰，则早于淘汰水位的零代际令牌一律视为过期。
  if (current === 0 && token.capturedAt < hydrationEvictedUpTo) return false;
  return true;
}

export function invalidateSessionHydration(hubId: string | null, sessionId: string) {
  if (!hubId) return;
  const key = hydrationKey(hubId, sessionId);
  hydrationGens.delete(key);
  hydrationGens.set(key, (hydrationSeq += 1));
  while (hydrationGens.size > MAX_HYDRATION_GENS) {
    const oldest = hydrationGens.entries().next().value;
    if (!oldest) break;
    hydrationGens.delete(oldest[0]);
    if (oldest[1] > hydrationEvictedUpTo) hydrationEvictedUpTo = oldest[1];
  }
}

export function invalidateAllHydrations() {
  globalHydrationGen += 1;
  hydrationGens.clear();
  hydrationEvictedUpTo = 0;
}

/** 保守估算字符串与事件对象开销；不重新序列化图片或扫描历史。 */
function estimate(env: EventEnvelope) {
  const e = env?.event;
  if (!e) return 192;
  let chars = 0;
  switch (e.type) {
    case "user_message":
    case "user_steered":
      chars = e.text?.length ?? 0;
      for (const image of e.images ?? []) chars += image?.data_base64?.length ?? 0;
      break;
    case "text_delta":
    case "thinking_delta":
      chars = e.text?.length ?? 0;
      break;
    case "tool_started":
      chars = e.input_summary?.length ?? 0;
      break;
    case "tool_finished":
      chars = (e.output_summary?.length ?? 0) + (e.input_summary?.length ?? 0);
      break;
    case "approval_requested":
      chars = (e.request?.summary?.length ?? 0) + (e.request?.detail?.length ?? 0);
      break;
    case "question_requested":
      for (const item of e.request?.items ?? []) chars += item?.prompt?.length ?? 0;
      break;
    case "question_resolved":
      chars = e.answer?.length ?? 0;
      break;
    case "turn_finished":
      chars = e.error?.detail?.length ?? 0;
      break;
    case "queue_updated":
      for (const q of e.queue ?? []) {
        chars += q?.text?.length ?? 0;
        for (const image of q?.images ?? []) chars += image?.data_base64?.length ?? 0;
      }
      break;
    case "session_updated":
      chars = 512 + (e.session?.title?.length ?? 0) + (e.session?.cwd?.length ?? 0);
      break;
    default:
      break;
  }
  return 192 + 2 * chars;
}

function usage(id: string) {
  let entry = recent.get(id);
  if (!entry) {
    entry = {
      count: 0,
      bytes: 0,
      pending: [],
      pendingSeqs: new Set(),
      maxPendingSeq: 0,
      pendingOutOfOrder: false,
      pendingBytes: 0,
      stale: false,
    };
    recent.set(id, entry);
  }
  return entry;
}

function resetPending(entry: Usage) {
  entry.pending = [];
  entry.pendingSeqs.clear();
  entry.maxPendingSeq = 0;
  entry.pendingOutOfOrder = false;
  entry.pendingBytes = 0;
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
  resetPending(entry);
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
  const keys = Object.keys(timelines);
  let totalKeys = keys.length;
  // 先清掉已不在 timelines 中的幽灵计数条目，避免按虚高体积误删正常会话。
  for (const id of recent.keys()) {
    if (!(id in timelines)) recent.delete(id);
  }
  let next = timelines;
  // 优先淘汰未登记在 recent 中的离线水合条目，防止缓存总数无限突破 MAX_CACHED。
  if (totalKeys > MAX_CACHED) {
    for (const id of keys) {
      if (totalKeys <= MAX_CACHED) break;
      if (id === activeId || recent.has(id)) continue;
      if (next === timelines) next = { ...timelines };
      delete next[id];
      totalKeys -= 1;
    }
  }
  let count = 0,
    bytes = 0;
  for (const item of recent.values()) {
    count += item.count + item.pending.length;
    bytes += item.bytes + item.pendingBytes;
  }
  for (const [id, item] of recent) {
    if (totalKeys <= MAX_CACHED && count <= MAX_EVENTS && bytes <= MAX_BYTES) break;
    if (id === activeId) continue;
    count -= item.count + item.pending.length;
    bytes -= item.bytes + item.pendingBytes;
    recent.delete(id);
    if (next === timelines) next = { ...timelines };
    delete next[id];
    totalKeys -= 1;
  }
  return next;
}

/** 判断指定会话当前挂起缓冲中是否携带正文/工具流事件（用于判断恢复折叠后能否安全写入离线缓存）。 */
export function hasPendingStreamBody(id: string): boolean {
  const entry = recent.get(id);
  return Boolean(entry && hasStreamBodyEvent(entry.pending));
}

/**
 * 未确认态下检测真正可能漏正文/工具流的风险信号（不依赖全局单调 env.seq 连续性）：
 * - 已有进行中回合（open !== null）期间收到无正文流的回合内控制事件；
 * - 收到未经历完整正文流的 turn_finished / user_steered；
 * - 收到属于进行中回合的 approval_requested / question_requested（无正文流且非后台首段纯控制）。
 */
export function hasUnwatchedBodyGapRisk(
  tl: Timeline,
  events: readonly EventEnvelope[],
  allowInitialTurnControl = false,
): boolean {
  let turnOpen = tl.open !== null;
  let sawBodyInTurn = false;
  let freshTurnInBatch = false;
  for (const env of events) {
    const type = env.event.type;
    // 跳过不进入正文流的纯元事件，防止独立元事件批次在未确认态触发假阳性整段重拉风暴。
    if (type === "session_updated" || type === "queue_updated" || type === "context_updated") {
      continue;
    }
    if (isStreamBodyEventType(type)) {
      turnOpen = true;
      sawBodyInTurn = true;
      freshTurnInBatch = false;
      continue;
    }
    if (type === "turn_started") {
      if (turnOpen && !sawBodyInTurn) return true;
      turnOpen = true;
      sawBodyInTurn = false;
      freshTurnInBatch = true;
      continue;
    }
    if (type === "turn_finished") {
      if (!sawBodyInTurn) return true;
      turnOpen = false;
      sawBodyInTurn = false;
      freshTurnInBatch = false;
      continue;
    }
    if (type === "user_steered") {
      if (!sawBodyInTurn) return true;
      turnOpen = true;
      continue;
    }
    if (type === "approval_requested" || type === "question_requested") {
      if (sawBodyInTurn) {
        turnOpen = true;
        continue;
      }
      if (allowInitialTurnControl && freshTurnInBatch) continue;
      return true;
    }
    if (turnOpen && !sawBodyInTurn) {
      if (!decision(env) && type !== "agent_switched") continue;
      if (allowInitialTurnControl && freshTurnInBatch && decision(env)) continue;
      return true;
    }
    if (type === "user_message") {
      turnOpen = false;
      sawBodyInTurn = false;
      freshTurnInBatch = false;
    }
  }
  return false;
}

function markEntryStale(entry: Usage, tl: Timeline): Timeline {
  resetPending(entry);
  entry.stale = true;
  return { ...tl, loaded: false, loadingMore: false };
}

export function resumeTimeline(
  id: string,
  tl: Timeline,
  allowInitialTurnControl = false,
): Timeline {
  if (!tl.loaded) return tl;
  const entry = recent.get(id);
  if (!entry) return tl;
  // 超限后拒绝在有缺口的时间线上继续推进游标，保留原快照直至首页重载完成。
  if (entry.stale) return { ...tl, loaded: false, loadingMore: false };
  if (!entry.pending.length) return tl;
  const fresh = entry.pending.filter((env) => env.seq > tl.lastSeq);
  if (!fresh.length) {
    resetPending(entry);
    return tl;
  }
  if (entry.pendingOutOfOrder && fresh.some((e, i) => i > 0 && e.seq < fresh[i - 1]!.seq)) {
    fresh.sort((a, b) => a.seq - b.seq);
  }
  if (!isSessionStreamWatched(id) && hasUnwatchedBodyGapRisk(tl, fresh, allowInitialTurnControl)) {
    return markEntryStale(entry, tl);
  }
  const next = foldEvents(fresh, tl);
  if (next !== tl) {
    entry.count += fresh.length;
    entry.bytes += entry.pendingBytes;
  }
  resetPending(entry);
  return next;
}

/** 审批/提问卡片属于同步控制状态。只结算纯控制段，不越过待折叠的正文推进游标。 */
function decision(env: EventEnvelope) {
  const type = env.event.type;
  return (
    type === "approval_requested" ||
    type === "approval_resolved" ||
    type === "question_requested" ||
    type === "answer_pending" ||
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
  const watched = isSessionStreamWatched(id);
  if (visible) {
    if (entry.stale) return { ...tl, loaded: false, loadingMore: false };
    const pendingFresh = entry.pending.length
      ? entry.pending.filter((env) => env.seq > tl.lastSeq)
      : [];
    // 以 tl.lastSeq 为下界并按 seq 去重，保留介于 lastSeq 与 pending 尾部之间的乱序事件。
    const incomingFresh = events.filter(
      (env) => env.seq > tl.lastSeq && !(pendingFresh.length > 0 && entry.pendingSeqs.has(env.seq)),
    );
    if (pendingFresh.length === 0 && incomingFresh.length === 0) {
      if (entry.pending.length) resetPending(entry);
      return tl;
    }
    const combined = pendingFresh.length > 0 ? [...pendingFresh, ...incomingFresh] : incomingFresh;
    if (combined.some((e, i) => i > 0 && e.seq < combined[i - 1]!.seq)) {
      combined.sort((a, b) => a.seq - b.seq);
    }
    if (!watched && hasUnwatchedBodyGapRisk(tl, combined)) {
      return markEntryStale(entry, tl);
    }
    resetPending(entry);
    const next = foldEvents(combined, tl);
    if (next !== tl) trackPage(id, combined);
    return next;
  }
  if (entry.stale) return { ...tl, loaded: false, loadingMore: false };
  // 后台挂起与前台同口径：增量维护 pendingSeqs / maxPendingSeq，O(1) 去重与乱序判定。
  let maxPendingSeq = Math.max(entry.maxPendingSeq, tl.lastSeq);
  let sawOutOfOrder = entry.pendingOutOfOrder;
  for (const env of events) {
    if (env.seq <= tl.lastSeq || entry.pendingSeqs.has(env.seq)) continue;
    const bytes = estimate(env);
    if (entry.pending.length >= MAX_PENDING || entry.pendingBytes + bytes > MAX_PENDING_BYTES) {
      resetPending(entry);
      entry.stale = true;
      break;
    }
    if (env.seq < maxPendingSeq) sawOutOfOrder = true;
    else maxPendingSeq = env.seq;
    entry.pendingSeqs.add(env.seq);
    entry.pendingBytes += bytes;
    entry.pending.push(env);
  }
  entry.maxPendingSeq = maxPendingSeq;
  entry.pendingOutOfOrder = sawOutOfOrder;
  if (entry.stale) return { ...tl, loaded: false, loadingMore: false };
  if (sawOutOfOrder) {
    entry.pending.sort((a, b) => a.seq - b.seq);
    entry.pendingOutOfOrder = false;
    // 观测到更低乱序事件时暂不推进 tl.lastSeq，留待切回前台统一按序折叠防越过未决间隙。
    return tl;
  }
  if (events.some(decision) && entry.pending.every(controlOnly)) {
    if (watched || !hasUnwatchedBodyGapRisk(tl, entry.pending, true)) {
      return resumeTimeline(id, tl, true);
    }
    // 过滤受限态下存在漏正文风险：拒绝提前折叠推进 lastSeq，标旧等待切回权威重拉。
    return markEntryStale(entry, tl);
  }
  return tl;
}
