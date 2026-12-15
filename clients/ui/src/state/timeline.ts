// 把 Hub 事件增量折叠为对话条目：每个事件只替换受影响的那一条，已完成的回合保持引用不变。

import type { Event, EventEnvelope, SessionStats } from "../protocol";
import { tokens, VENDOR_NAME } from "./format";
import {
  EMPTY_USAGE,
  addUsage,
  appendStream,
  mergeContextHistory,
  mergeSplitTurn,
  pushContextPoint,
  reconcilePending,
  rollbackTurn,
  emptyTurn,
  applyDecision,
  upsertApprovalPart,
  upsertQuestionPart,
  upsertToolStarted,
} from "./timelineHelpers";
export { reconcilePending };
import { markPreBlocked, recordStreamTiming } from "./timing";
import type { Entry, Part, Timeline, TurnEntry, OrphanDecision } from "./types";

export const EMPTY_TIMELINE: Timeline = {
  entries: [],
  open: null,
  firstSeq: null,
  lastSeq: 0,
  loaded: false,
  hasMore: false,
  loadingMore: false,
  loadEarlierFailed: false,
  lastUser: null,
  userPending: false,
  context: null,
  contextHistory: [],
  contextPeak: 0,
  contextCompactions: 0,
  turnCount: 0,
  totalUsage: EMPTY_USAGE,
  hasUsage: false,
  statsSeq: 0,
  statsAuthoritative: false,
};

/** 用 Hub 下发的全量权威统计初始化时间线基线，保证各端首屏统计与曲线 100% 一致。 */
export function seedSessionStats(tl: Timeline, stats: SessionStats | undefined): Timeline {
  if (!stats || stats.as_of_seq < tl.statsSeq) return tl;
  return {
    ...tl,
    turnCount: stats.turn_count,
    totalUsage: stats.total_usage,
    hasUsage: stats.has_usage,
    contextHistory: stats.context_history,
    contextPeak: stats.context_peak ?? Math.max(0, ...stats.context_history.map((p) => p.used)),
    contextCompactions:
      stats.context_compactions ??
      stats.context_history.filter((p) => p.reset === "compact").length,
    statsSeq: Math.max(tl.statsSeq, stats.as_of_seq),
    statsAuthoritative: true,
  };
}

// 只有协作回放页登记缓存。普通折叠和跨页拼接的可变草稿绝不跨调用复用。
const collabPages = new WeakMap<EventEnvelope[], Timeline>();
export function cacheCollabPage(
  events: EventEnvelope[],
  previous: EventEnvelope[],
  extra: EventEnvelope[],
) {
  const base = previous.length ? foldEvents(previous) : EMPTY_TIMELINE;
  collabPages.set(events, foldEvents(extra, base));
}
interface StreamDraft {
  parts?: Part[];
  samples?: TurnEntry["streamSamples"];
}
export function foldEvents(events: EventEnvelope[], base: Timeline = EMPTY_TIMELINE): Timeline {
  const hit = base === EMPTY_TIMELINE ? collabPages.get(events) : undefined;
  if (hit) return hit;
  const stream: StreamDraft = {};
  let draft = base;
  for (const env of events) {
    if (env.seq <= draft.lastSeq) continue;
    // 仅首次写入复制 entries；历史回合与外部快照永远不就地修改。
    if (draft === base) draft = { ...base, firstSeq: base.firstSeq ?? env.seq };
    const type = env.event.type;
    if (
      draft.entries === base.entries &&
      type !== "session_updated" &&
      type !== "queue_updated" &&
      (type !== "context_updated" || draft.open !== null)
    )
      draft.entries = base.entries.slice();
    draft.lastSeq = env.seq;
    draft = reduceEvent(draft, env, stream);
  }
  return draft;
}

/** 先按游标去掉重叠区间，再折叠；权威统计不受翻页影响。 */
export function prependOlderEvents(
  olderEvents: EventEnvelope[],
  hasMore: boolean,
  current: Timeline,
): Timeline {
  const before = current.firstSeq ?? Infinity;
  const old = foldEvents(olderEvents.filter((e) => e.seq < before));
  const flags = { hasMore, loadingMore: false, loadEarlierFailed: false };
  if (old === EMPTY_TIMELINE) return { ...current, ...flags };
  if (old.entries === EMPTY_TIMELINE.entries) old.entries = [];
  const older = openTurn(old);
  const first = current.entries[0];
  let skip = 0;
  let context = current.contextSeq ? current.context : old.context;
  let contextSeq = current.contextSeq ?? old.contextSeq;
  let open = current.open === null ? null : current.open + old.entries.length;
  if (
    older &&
    old.open !== null &&
    first?.kind === "turn" &&
    !first.hasStart &&
    (!older.turnId || !first.turnId || older.turnId === first.turnId)
  ) {
    const turn = mergeSplitTurn(older, first);
    old.entries[old.open] = finalizeEntry(turn);
    if (
      turn.compactFrom !== null &&
      turn.state !== "live" &&
      (turn.state === "done" || turn.compactBoundary) &&
      (!current.contextSeq || current.contextSeq <= (first.endSeq ?? 0))
    ) {
      context = turn.measuredContext ?? null;
      contextSeq = first.endSeq;
    }
    skip = 1;
    if (open !== null) open--;
  } else if (first) {
    closeOpen(old);
    // 水位更新和 turn_finished 也可能各在一页，保留夹在两页之间的实测值。
    if (
      !old.entries.length &&
      first.kind === "turn" &&
      !first.hasStart &&
      (old.headContext !== undefined || old.headCompactBoundary)
    ) {
      old.entries.push({
        ...first,
        measuredContext: first.measuredContext ?? old.headContext,
        compactBoundary: old.headCompactBoundary || first.compactBoundary,
      });
      skip = 1;
    } else if (first.kind === "note" && first.compactTo !== undefined && old.context !== null) {
      old.entries.push({
        ...first,
        text: compactText(old.context, first.compactTo),
        compactTo: undefined,
      });
      skip = 1;
    } else if (first.kind === "turn" && first.hasStart && old.userPending && !first.retry) {
      old.entries.push({ ...first, retry: old.lastUser });
      skip = 1;
    }
  } else if (older && old.open !== null) {
    open = old.open;
    old.entries[old.open] = {
      ...older,
      measuredContext: current.headContext ?? older.measuredContext,
      compactBoundary: current.headCompactBoundary || older.compactBoundary,
    };
  }
  const unresolved = { ...old.orphanDecisions, ...current.orphanDecisions };
  for (const [key, value] of Object.entries(unresolved)) {
    if (applyDecision(old.entries, key, value)) delete unresolved[key];
  }
  const entries = old.entries.concat(current.entries.slice(skip));
  const stats = current.statsAuthoritative
    ? {}
    : {
        contextHistory: mergeContextHistory(old.contextHistory, current.contextHistory),
        contextPeak: Math.max(current.contextPeak, old.contextPeak),
        contextCompactions: current.contextCompactions + old.contextCompactions,
        turnCount: current.turnCount + old.turnCount,
        totalUsage: addUsage(current.totalUsage, old.totalUsage),
        hasUsage: current.hasUsage || old.hasUsage,
        statsSeq: Math.max(current.statsSeq, old.statsSeq),
      };
  return {
    ...current,
    ...flags,
    ...stats,
    entries,
    open,
    firstSeq: old.firstSeq,
    lastSeq: Math.max(old.lastSeq, current.lastSeq),
    context,
    contextSeq,
    lastUser: current.lastUser ?? old.lastUser,
    userPending: first ? current.userPending : old.userPending,
    headContext: !old.entries.length ? (current.headContext ?? old.headContext) : old.headContext,
    headCompactBoundary:
      old.headCompactBoundary || (!old.entries.length && current.headCompactBoundary),
    orphanDecisions: hasMore && Object.keys(unresolved).length ? unresolved : undefined,
  };
}

export function applyEvent(tl: Timeline, env: EventEnvelope): Timeline {
  return foldEvents([env], tl);
}

function reduceEvent(t: Timeline, env: EventEnvelope, stream: StreamDraft): Timeline {
  const ev = env.event;
  switch (ev.type) {
    case "user_message": {
      const images = ev.images ?? [];
      const c = closeOpen(t);
      return push(
        { ...c, lastUser: { text: ev.text, images }, userPending: true },
        {
          kind: "user",
          key: `u${env.seq}`,
          ts: env.ts,
          text: ev.text,
          images,
        },
      );
    }
    case "user_steered": {
      const current = openTurn(t);
      if (current?.turnId && current.turnId !== ev.turn_id) return t;
      return withOpenTurn(t, env, (turn) => ({
        ...turn,
        turnId: ev.turn_id,
        lastStreamAt: null,
        timing: markPreBlocked(turn.timing),
        parts: [
          ...turn.parts,
          { kind: "steer", id: `steer:${env.seq}`, text: ev.text, images: ev.images, ts: env.ts },
        ],
      }));
    }
    case "turn_started": {
      const c = closeOpen(t);
      const turn = newTurn(c, env, ev.kind === "compact");
      c.open = c.entries.length;
      c.userPending = false;
      return push(c, turn);
    }
    case "thinking_delta":
      return withOpenStream(t, env, "think", ev.text, stream);
    case "text_delta":
      return withOpenStream(t, env, "text", ev.text, stream);
    case "stream_rollback":
      return withOpenTurn(t, env, (turn) =>
        rollbackTurn(turn, ev.channel === "thinking" ? "think" : "text", ev.chars),
      );
    case "tool_started":
      return withOpenTurn(t, env, (turn) => ({
        ...turn,
        lastStreamAt: null,
        timing: markPreBlocked(turn.timing),
        parts: upsertToolStarted(turn.parts, ev.call_id, ev.name, ev.input_summary, env.ts),
      }));
    case "tool_finished":
      return withOpenTurn(t, env, (turn) => {
        for (let i = turn.parts.length - 1; i >= 0; i -= 1) {
          const p = turn.parts[i];
          if (p && p.kind === "tool" && p.id === ev.call_id) {
            const next = turn.parts.slice();
            const nextInput = ev.input_summary?.trim() ? ev.input_summary : p.input;
            next[i] = {
              ...p,
              input: nextInput,
              ok: ev.ok,
              output: ev.output_summary,
              durationMs: Math.max(0, env.ts - p.startedAt),
            };
            return { ...turn, parts: next };
          }
        }
        // 跨页切分在 tool_started 与 tool_finished 之间时暂存终态，等待向上翻页缝合。
        return {
          ...turn,
          timing: markPreBlocked(turn.timing),
          parts: [
            ...turn.parts,
            {
              kind: "tool",
              id: ev.call_id,
              name: "",
              input: ev.input_summary ?? "",
              output: ev.output_summary,
              ok: ev.ok,
              startedAt: env.ts,
              durationMs: null,
            },
          ],
        };
      });
    case "approval_requested":
      return withOpenTurn(t, env, (turn) => ({
        ...turn,
        lastStreamAt: null,
        timing: markPreBlocked(turn.timing),
        parts: upsertApprovalPart(turn.parts, ev.request, env.ts),
      }));
    case "approval_resolved":
      return resolveOrStash(t, ev.approval_id, {
        kind: "approval",
        decision: ev.decision,
        by: "human",
        resolvedAt: env.ts,
      });
    case "question_requested":
      return withOpenTurn(t, env, (turn) => ({
        ...turn,
        lastStreamAt: null,
        timing: markPreBlocked(turn.timing),
        parts: upsertQuestionPart(turn.parts, ev.request, env.ts),
      }));
    case "question_resolved":
      return resolveOrStash(t, ev.question_id, {
        kind: "question",
        answer: ev.answer,
        by: ev.resolved_by ?? "human",
        resolvedAt: env.ts,
      });
    case "request_escalated":
      return resolveOrStash(t, ev.request_id, { kind: "escalated" });
    case "context_updated": {
      if (ev.measured === false && !ev.reset) return t;
      const measured = ev.measured !== false;
      const turn = openTurn(t);
      if (turn && t.open !== null && (turn.compactFrom !== null || !turn.hasStart)) {
        t.entries[t.open] = {
          ...turn,
          measuredContext: measured ? ev.used : turn.measuredContext,
          compactBoundary: ev.reset === "compact" || turn.compactBoundary,
        };
      } else if (t.entries.length === 0) {
        if (measured) t.headContext = ev.used;
        if (ev.reset === "compact") t.headCompactBoundary = true;
      }
      const counted = env.seq > t.statsSeq;
      return {
        ...t,
        contextSeq: measured || ev.reset !== "compact" ? env.seq : t.contextSeq,
        context: measured ? ev.used : ev.reset === "compact" ? t.context : null,
        statsSeq: Math.max(t.statsSeq, env.seq),
        contextPeak: measured && counted ? Math.max(t.contextPeak, ev.used) : t.contextPeak,
        contextCompactions: t.contextCompactions + (counted && ev.reset === "compact" ? 1 : 0),
        contextHistory: counted
          ? pushContextPoint(t.contextHistory, {
              seq: env.seq,
              ts: env.ts,
              used: ev.used,
              limit: ev.limit,
              reset: ev.reset,
              measured: ev.measured,
            })
          : t.contextHistory,
      };
    }
    case "turn_finished":
      return finishTurn(t, env, ev);
    case "agent_switched": {
      const c = closeOpen(t);
      const target = `${VENDOR_NAME[ev.to_provider]} · ${ev.to_model}`;
      const nextHistory =
        env.seq > c.statsSeq
          ? pushContextPoint(c.contextHistory, {
              seq: env.seq,
              ts: env.ts,
              used: 0,
              limit: 0,
              reset: "switch",
              measured: false,
            })
          : c.contextHistory;
      return {
        ...push(c, {
          kind: "note",
          key: `sw${env.seq}`,
          ts: env.ts,
          text: `已切换至 ${target}`,
          switched: {
            provider: ev.to_provider,
            model: ev.to_model,
          },
        }),
        context: null,
        contextSeq: env.seq,
        statsSeq: Math.max(c.statsSeq, env.seq),
        contextHistory: nextHistory,
      };
    }
    default:
      return t;
  }
}

function push(t: Timeline, entry: Entry): Timeline {
  t.entries.push(entry);
  return t;
}

function replaceAt(t: Timeline, index: number, entry: Entry): Timeline {
  t.entries[index] = entry;
  return t;
}

function openTurn(t: Timeline): TurnEntry | null {
  const e = t.open === null ? undefined : t.entries[t.open];
  return e?.kind === "turn" ? e : null;
}

function newTurn(t: Timeline, env: EventEnvelope, isCompact: boolean): TurnEntry {
  const started = env.event.type === "turn_started";
  return {
    ...emptyTurn(`t${env.seq}`, env.ts),
    turnId: env.event.type === "turn_started" ? env.event.turn_id : undefined,
    hasStart: started,
    retry: t.userPending ? t.lastUser : null,
    compactFrom: isCompact ? (t.context ?? 0) : null,
    ...(!started && !t.entries.length
      ? { measuredContext: t.headContext, compactBoundary: t.headCompactBoundary }
      : {}),
  };
}

/** 对当前回合做整体更新；回合尚未开始（如断线补齐从中途开始）时补建一个。 */
function withOpenTurn(
  t: Timeline,
  env: EventEnvelope,
  update: (turn: TurnEntry) => TurnEntry,
): Timeline {
  let turn = openTurn(t);
  if (!turn) {
    turn = newTurn(t, env, false);
    t.open = t.entries.length;
    t.userPending = false;
    return push(t, update(turn));
  }
  return replaceAt(t, t.open ?? 0, update(turn));
}

/** 追加思考或正文增量，并同步累计活跃吐字耗时、滑窗样本与首/末输出时间锚点。 */
function withOpenStream(
  t: Timeline,
  env: EventEnvelope,
  kind: "think" | "text",
  text: string,
  draft: StreamDraft,
): Timeline {
  return withOpenTurn(t, env, (turn) => {
    const { visibleDelta, hasNonWhitespace, parts } = appendStream(
      turn.parts,
      kind,
      text,
      env.seq,
      draft.parts,
    );
    draft.parts = parts;
    const stream = recordStreamTiming(turn, env.ts, visibleDelta, hasNonWhitespace, draft.samples);
    // 空白块可以原样返回旧样本；仅新分配的数组可认领为私有。
    if (turn.streamSamples !== stream.streamSamples) draft.samples = stream.streamSamples;
    return { ...turn, parts, ...stream };
  });
}

function resolveOrStash(t: Timeline, id: string, decision: OrphanDecision): Timeline {
  const key = `${decision.kind === "approval" ? "approval" : "question"}:${id}`;
  if (!applyDecision(t.entries, key, decision) && (!t.loaded || t.hasMore)) {
    const prev = t.orphanDecisions?.[key];
    if (!prev || decision.kind !== "escalated")
      t.orphanDecisions = { ...t.orphanDecisions, [key]: decision };
  }
  return t;
}

/** 回合结束时：仍未处理的审批与同步提问视为已取消；正常结束时保留异步提问卡片待用户点击。 */
function settlePending(parts: Part[], keepDeferred = false): Part[] {
  return parts.map((p) => {
    if (p.kind === "approval" && p.decision === null) return { ...p, cancelled: true };
    if (p.kind === "question" && p.answer === null && !(keepDeferred && p.deferred))
      return { ...p, cancelled: true };
    if (p.kind === "tool" && p.ok === null) return { ...p, ok: false };
    return p;
  });
}

/** 新的用户消息或回合到来时，仍未结束的旧回合直接收尾。 */
function closeOpen(t: Timeline): Timeline {
  const turn = openTurn(t);
  if (!turn || t.open === null) return t;
  return {
    ...replaceAt(t, t.open, { ...turn, state: "done", parts: settlePending(turn.parts) }),
    open: null,
  };
}

function compactText(before: number, after: number | undefined) {
  return after === undefined || !before || after >= before
    ? "上下文已压缩"
    : `上下文已压缩 · ${tokens(before)} → ${tokens(after)}`;
}

/** 正常结束和跨页缝合后都按同一规则收尾。 */
function finalizeEntry(turn: TurnEntry): Entry {
  if (turn.state === "live") return turn;
  if (turn.compactFrom !== null && turn.state === "done" && !turn.parts.length) {
    const after = turn.measuredContext;
    return {
      kind: "note",
      key: turn.key,
      ts: turn.finishedAt ?? turn.ts,
      text: compactText(turn.compactFrom, after),
      ...(turn.compactFrom === 0 && after !== undefined ? { compactTo: after } : {}),
    };
  }
  return {
    ...turn,
    parts: settlePending(turn.parts, turn.state === "done"),
    lastStreamAt: null,
    streamSamples: [],
  };
}

function finishTurn(
  t: Timeline,
  env: EventEnvelope,
  ev: Extract<Event, { type: "turn_finished" }>,
): Timeline {
  const turn = openTurn(t);
  if (
    turn?.turnId &&
    turn.turnId !== ev.turn_id &&
    t.entries.some((e) => e.kind === "turn" && e.turnId === ev.turn_id)
  )
    return t;
  if (env.seq > t.statsSeq) {
    t.turnCount++;
    if (ev.usage) {
      t.totalUsage = addUsage(t.totalUsage, ev.usage);
      t.hasUsage = true;
    }
    t.statsSeq = env.seq;
  }
  if (!turn && (t.loaded || t.entries.length))
    return ev.error
      ? push(t, { kind: "error", key: `e${env.seq}`, ts: env.ts, error: ev.error })
      : t;
  const state = ev.interrupted ? "stopped" : ev.ok ? "done" : "error";
  const finished: TurnEntry = {
    ...(turn ?? newTurn(t, env, false)),
    turnId: turn?.turnId ?? ev.turn_id,
    state,
    endSeq: env.seq,
    error: state === "error" ? (ev.error ?? { code: "turn_failed", detail: "" }) : null,
    finishedAt: env.ts,
    durationMs: ev.duration_ms ?? 0,
    waitMs: ev.wait_ms ?? 0,
    provider: ev.provider ?? null,
    model: ev.model ?? null,
    usage: ev.usage ?? null,
  };
  if (finished.compactFrom !== null && (state === "done" || finished.compactBoundary)) {
    t.context = finished.measuredContext ?? null;
    t.contextSeq = env.seq;
  }
  const index = t.open ?? t.entries.length;
  t.open = null;
  return replaceAt(t, index, finalizeEntry(finished));
}
