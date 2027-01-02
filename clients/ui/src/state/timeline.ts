// 把 Hub 事件增量折叠为对话条目：每个事件只替换受影响的那一条，已完成的回合保持引用不变。

import type { Event, EventEnvelope, SessionStats } from "../protocol";
import { VENDOR_NAME } from "../lib/format";
import {
  EMPTY_USAGE,
  addUsage,
  appendStream,
  applyDecision,
  isSyntheticPendingTurn,
  pushContextPoint,
  rollbackTurn,
  emptyTurn,
  upsertApprovalPart,
  upsertQuestionPart,
  upsertToolStarted,
} from "./timelineHelpers";
import {
  closeOpen,
  finalizeEntry,
  getCompactNoteTurnId,
  openTurn,
  prependOlderPage,
} from "./timelinePrepend";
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

const isValidSeq = (seq: unknown): seq is number => typeof seq === "number" && Number.isFinite(seq);

/** 用 Hub 下发的全量权威统计初始化时间线基线，保证各端首屏统计与曲线 100% 一致。 */
export function seedSessionStats(tl: Timeline, stats: SessionStats | undefined): Timeline {
  if (!stats || !isValidSeq(stats.as_of_seq) || stats.as_of_seq < tl.statsSeq) return tl;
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
  turnKey?: string;
  parts?: Part[];
  cardSlots?: Map<string, number>;
  samples?: TurnEntry["streamSamples"];
  seenTurnIds?: Set<string>;
}
function ensureTurnSlots(turn: TurnEntry, stream: StreamDraft): Map<string, number> {
  if (stream.turnKey !== turn.key || !stream.cardSlots) {
    stream.turnKey = turn.key;
    stream.cardSlots = new Map();
    for (let i = 0; i < turn.parts.length; i += 1) {
      const p = turn.parts[i];
      if (p && (p.kind === "tool" || p.kind === "approval" || p.kind === "question")) {
        stream.cardSlots.set(`${p.kind}:${p.id}`, i);
      }
    }
  }
  return stream.cardSlots;
}
function hasSeenTurnId(entries: readonly Entry[], turnId: string, stream: StreamDraft): boolean {
  if (!stream.seenTurnIds) {
    stream.seenTurnIds = new Set();
    for (const e of entries) {
      const id =
        e.kind === "turn" ? e.turnId : e.kind === "note" ? getCompactNoteTurnId(e) : undefined;
      if (id) stream.seenTurnIds.add(id);
    }
  }
  return stream.seenTurnIds.has(turnId);
}
export function foldEvents(events: EventEnvelope[], base: Timeline = EMPTY_TIMELINE): Timeline {
  const hit = base === EMPTY_TIMELINE ? collabPages.get(events) : undefined;
  if (hit) return hit;
  // 先校验有效序号并检测批内乱序；仅乱序时复制排序，避免提前抬高 lastSeq 吞掉同批较小序号事件。
  let prevSeq = -Infinity;
  let needsSort = false;
  let hasInvalid = false;
  for (let i = 0; i < events.length; i += 1) {
    const seq = events[i]!.seq;
    if (!isValidSeq(seq)) {
      hasInvalid = true;
      continue;
    }
    if (seq < prevSeq) needsSort = true;
    else prevSeq = seq;
  }
  const ordered =
    needsSort || hasInvalid
      ? events.filter((e) => isValidSeq(e.seq)).sort((a, b) => a.seq - b.seq)
      : events;
  const stream: StreamDraft = {};
  let draft = base;
  for (const env of ordered) {
    if (env.seq <= draft.lastSeq) continue;
    const type = env.event.type;
    if (type === "collab_turn_updated") continue;
    // 仅首次写入复制 entries；历史回合与外部快照永远不就地修改。
    if (draft === base) draft = { ...base, firstSeq: base.firstSeq ?? env.seq };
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
  return prependOlderPage(olderEvents, hasMore, current, EMPTY_TIMELINE, foldEvents);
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
      // 已闭合回合收到迟到 user_steered 时不再新建同 turnId 的重复 live 回合。
      if (!current && ev.turn_id && hasSeenTurnId(t.entries, ev.turn_id, stream)) return t;
      const images = ev.images ?? [];
      return withOpenTurn(t, env, (turn) => {
        const nextParts = turn.parts === stream.parts ? turn.parts : turn.parts.slice();
        nextParts.push({
          kind: "steer",
          id: `steer:${env.seq}`,
          text: ev.text,
          images,
          ts: env.ts,
        });
        stream.parts = nextParts;
        return {
          ...turn,
          turnId: ev.turn_id,
          lastStreamAt: null,
          timing: markPreBlocked(turn.timing),
          parts: nextParts,
        };
      });
    }
    case "turn_started": {
      const c = closeOpen(t);
      const turn = newTurn(c, env, ev.kind === "compact");
      if (turn.turnId) stream.seenTurnIds?.add(turn.turnId);
      c.open = c.entries.length;
      c.userPending = false;
      return push(c, turn);
    }
    case "thinking_delta":
      return withOpenStream(t, env, "think", ev.text, stream);
    case "text_delta":
      return withOpenStream(t, env, "text", ev.text, stream);
    case "stream_rollback":
      return withOpenTurn(t, env, (turn) => {
        const rolled = rollbackTurn(turn, ev.channel === "thinking" ? "think" : "text", ev.chars);
        stream.parts = undefined;
        stream.cardSlots = undefined;
        return rolled;
      });
    case "tool_started":
      return withOpenTurn(t, env, (turn) => {
        const slots = ensureTurnSlots(turn, stream);
        const parts = upsertToolStarted(
          turn.parts,
          ev.call_id,
          ev.name,
          ev.input_summary,
          env.ts,
          stream.parts,
          slots,
        );
        stream.parts = parts;
        return { ...turn, lastStreamAt: null, timing: markPreBlocked(turn.timing), parts };
      });
    case "tool_finished":
      return withOpenTurn(t, env, (turn) => {
        const slots = ensureTurnSlots(turn, stream);
        const key = `tool:${ev.call_id}`;
        const hinted = slots.get(key);
        let idx = -1;
        if (
          hinted !== undefined &&
          turn.parts[hinted]?.kind === "tool" &&
          turn.parts[hinted].id === ev.call_id
        ) {
          idx = hinted;
        } else {
          for (let i = turn.parts.length - 1; i >= 0; i -= 1) {
            const p = turn.parts[i];
            if (p && p.kind === "tool" && p.id === ev.call_id) {
              idx = i;
              slots.set(key, i);
              break;
            }
          }
        }
        const next = turn.parts === stream.parts ? turn.parts : turn.parts.slice();
        stream.parts = next;
        if (idx >= 0) {
          const p = next[idx] as Extract<Part, { kind: "tool" }>;
          const nextInput = ev.input_summary?.trim() ? ev.input_summary : p.input;
          next[idx] = {
            ...p,
            input: nextInput,
            ok: ev.ok,
            output: ev.output_summary,
            durationMs: Math.max(0, env.ts - p.startedAt),
          };
          return { ...turn, parts: next };
        }
        // 跨页切分在 tool_started 与 tool_finished 之间时暂存终态，等待向上翻页缝合。
        slots.set(key, next.length);
        next.push({
          kind: "tool",
          id: ev.call_id,
          name: "",
          input: ev.input_summary ?? "",
          output: ev.output_summary,
          ok: ev.ok,
          startedAt: env.ts,
          durationMs: null,
        });
        return { ...turn, timing: markPreBlocked(turn.timing), parts: next };
      });
    case "approval_requested":
      return withOpenTurn(t, env, (turn) => {
        const slots = ensureTurnSlots(turn, stream);
        const parts = upsertApprovalPart(turn.parts, ev.request, env.ts, stream.parts, slots);
        stream.parts = parts;
        return { ...turn, lastStreamAt: null, timing: markPreBlocked(turn.timing), parts };
      });
    case "approval_resolved":
      return resolveOrStash(t, ev.approval_id, {
        kind: "approval",
        decision: ev.decision,
        by: "human",
        resolvedAt: env.ts,
      });
    case "question_requested":
      return withOpenTurn(t, env, (turn) => {
        const slots = ensureTurnSlots(turn, stream);
        const parts = upsertQuestionPart(turn.parts, ev.request, env.ts, stream.parts, slots);
        stream.parts = parts;
        return { ...turn, lastStreamAt: null, timing: markPreBlocked(turn.timing), parts };
      });
    case "answer_pending":
      return resolveOrStash(t, ev.question_id, { kind: "delivery", pending: ev.pending });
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
      return finishTurn(t, env, ev, stream);
    case "auto_continue":
      // 回合不结束，只记下到点时间。
      return withOpenTurn(t, env, (turn) => ({
        ...turn,
        turnId: turn.turnId ?? ev.turn_id,
        resumeAt: ev.resume_at,
        lastStreamAt: null,
      }));
    case "agent_switched": {
      const c = closeOpen(t);
      const vendorLabel = VENDOR_NAME[ev.to_provider] ?? ev.to_provider ?? "未知";
      const target = `${vendorLabel} · ${ev.to_model}`;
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
      env.ts,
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
  if (applyDecision(t.entries, key, decision)) {
    if (t.open !== null) {
      const cur = t.entries[t.open];
      if (cur && isSyntheticPendingTurn(cur) && cur.kind === "turn" && cur.state !== "live") {
        t.open = null;
      }
    }
  } else if (!t.loaded || t.hasMore) {
    const prev = t.orphanDecisions?.[key];
    if (!prev || decision.kind !== "escalated")
      t.orphanDecisions = { ...t.orphanDecisions, [key]: decision };
  }
  return t;
}

function finishTurn(
  t: Timeline,
  env: EventEnvelope,
  ev: Extract<Event, { type: "turn_finished" }>,
  stream: StreamDraft,
): Timeline {
  const turn = openTurn(t);
  // 已存在同 turnId 的历史回合（含已折叠成 compact note 的回合）幂等返回，避免重复记账或误将时间线标旧。
  if (ev.turn_id && turn?.turnId !== ev.turn_id && hasSeenTurnId(t.entries, ev.turn_id, stream)) {
    return t;
  }
  const mismatchedOpen = Boolean(turn?.turnId && ev.turn_id && turn.turnId !== ev.turn_id);
  if (mismatchedOpen) {
    // 迟到或错配 turnId 的 turn_finished 绝不能误杀当前活跃回合，也不得提前累加统计。
    if (ev.error) {
      return push(t, { kind: "error", key: `e${env.seq}`, ts: env.ts, error: ev.error });
    }
    return t;
  }
  if (!turn && (t.loaded || t.entries.length)) {
    if (ev.error) {
      return push(t, { kind: "error", key: `e${env.seq}`, ts: env.ts, error: ev.error });
    }
    // 已加载或带权威基线的时间线收到无匹配进行中回合的新 turn_finished（seq > statsSeq），累加一次统计；已加载时标脏对账。
    if (!ev.interrupted && (t.loaded || t.statsAuthoritative)) {
      if (isValidSeq(env.seq) && env.seq > t.statsSeq) {
        t.turnCount++;
        if (ev.usage) {
          t.totalUsage = addUsage(t.totalUsage, ev.usage);
          t.hasUsage = true;
        }
        t.statsSeq = env.seq;
        if (ev.turn_id) stream.seenTurnIds?.add(ev.turn_id);
      }
      if (t.loaded) {
        return { ...t, loaded: false, loadingMore: false, userPending: false };
      }
    }
    return t;
  }
  if (isValidSeq(env.seq) && env.seq > t.statsSeq) {
    t.turnCount++;
    if (ev.usage) {
      t.totalUsage = addUsage(t.totalUsage, ev.usage);
      t.hasUsage = true;
    }
    t.statsSeq = env.seq;
  }
  const state = ev.interrupted ? "stopped" : ev.ok ? "done" : "error";
  const resolvedTurnId = turn?.turnId ?? ev.turn_id;
  if (resolvedTurnId) stream.seenTurnIds?.add(resolvedTurnId);
  const finished: TurnEntry = {
    ...(turn ?? newTurn(t, env, false)),
    turnId: resolvedTurnId,
    state,
    resumeAt: null,
    endSeq: env.seq,
    error: state === "error" ? (ev.error ?? { code: "turn_failed", detail: "" }) : null,
    finishedAt: env.ts,
    durationMs: ev.duration_ms ?? 0,
    waitMs: ev.wait_ms ?? 0,
    provider: ev.provider ?? null,
    model: ev.model ?? null,
    usage: ev.usage ?? null,
    ...(ev.git_base_sha ? { gitBaseSha: ev.git_base_sha } : {}),
    ...(ev.git_head_sha ? { gitHeadSha: ev.git_head_sha } : {}),
  };
  if (finished.compactFrom !== null && (state === "done" || finished.compactBoundary)) {
    t.context = finished.measuredContext ?? null;
    t.contextSeq = env.seq;
  }
  const index = t.open ?? t.entries.length;
  t.open = null;
  stream.parts = undefined;
  stream.cardSlots = undefined;
  return replaceAt(t, index, finalizeEntry(finished));
}
