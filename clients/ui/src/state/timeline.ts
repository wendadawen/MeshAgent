// 把 Hub 事件增量折叠为对话条目：每个事件只替换受影响的那一条，已完成的回合保持引用不变。

import type { Event, EventEnvelope, SessionStats } from "../protocol";
import { tokens, VENDOR_NAME } from "./format";
import {
  EMPTY_USAGE,
  addUsage,
  extractStreamDelta,
  mergeContextHistory,
  mergeSplitTurn,
  pushContextPoint,
  reconcilePending,
  upsertApprovalPart,
  upsertQuestionPart,
} from "./timelineHelpers";
export { reconcilePending };
import { EMPTY_TIMING, markStreamInterruption, recordStreamTiming } from "./timing";
import type { Entry, Part, Timeline, TurnEntry } from "./types";

export const EMPTY_TIMELINE: Timeline = {
  entries: [],
  open: null,
  firstSeq: null,
  lastSeq: 0,
  lastChatSeq: 0,
  loaded: false,
  cleared: false,
  hasMore: false,
  loadingMore: false,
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
  if (!stats) return tl;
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

export function foldEvents(events: EventEnvelope[], base: Timeline = EMPTY_TIMELINE): Timeline {
  return events.reduce(applyEvent, base);
}

/** 将更早一页历史事件折叠并无损拼接到当前时间线头部，无缝缝合跨页腰斩回合与上下文曲线。 */
export function prependOlderEvents(
  olderEvents: EventEnvelope[],
  hasMore: boolean,
  current: Timeline,
): Timeline {
  const foldedOlder = foldEvents(olderEvents, EMPTY_TIMELINE);
  const olderOpen = openTurn(foldedOlder);
  const currentFirst = current.entries[0];
  let olderEntries: Entry[];
  let currentEntries = current.entries;
  let openOffset: number;

  if (
    olderOpen &&
    foldedOlder.open !== null &&
    currentFirst?.kind === "turn" &&
    !currentFirst.hasStart &&
    (!olderOpen.turnId || !currentFirst.turnId || olderOpen.turnId === currentFirst.turnId)
  ) {
    // 较早页末尾未收口回合与当前页头部孤立回合属于同一回合的跨页切分，合并而非误判失败。
    const mergedTurn = mergeSplitTurn(olderOpen, currentFirst);
    olderEntries = foldedOlder.entries.slice(0, foldedOlder.open);
    const existingKeys = new Set(currentEntries.slice(1).map((entry) => entry.key));
    olderEntries = olderEntries.filter((entry) => !existingKeys.has(entry.key));
    currentEntries = [mergedTurn, ...currentEntries.slice(1)];
    openOffset = olderEntries.length;
  } else {
    const older = closeOpen(foldedOlder);
    const existingKeys = new Set(currentEntries.map((entry) => entry.key));
    olderEntries = older.entries.filter((entry) => !existingKeys.has(entry.key));
    openOffset = olderEntries.length;
  }

  const nextFirstSeq =
    foldedOlder.firstSeq !== null && current.firstSeq !== null
      ? Math.min(foldedOlder.firstSeq, current.firstSeq)
      : (foldedOlder.firstSeq ?? current.firstSeq);
  const cleared = current.cleared || foldedOlder.cleared;
  const contextHistory = current.statsAuthoritative
    ? current.contextHistory
    : mergeContextHistory(foldedOlder.contextHistory, current.contextHistory);
  const turnCount = current.statsAuthoritative
    ? current.turnCount
    : current.turnCount + foldedOlder.turnCount;
  const totalUsage = current.statsAuthoritative
    ? current.totalUsage
    : addUsage(current.totalUsage, foldedOlder.totalUsage);
  const hasUsage = current.statsAuthoritative
    ? current.hasUsage
    : current.hasUsage || foldedOlder.hasUsage;
  return {
    ...current,
    entries: [...olderEntries, ...currentEntries],
    open: current.open !== null ? current.open + openOffset : null,
    firstSeq: nextFirstSeq,
    cleared,
    hasMore: cleared ? false : hasMore,
    loadingMore: false,
    contextHistory,
    contextPeak: current.statsAuthoritative
      ? current.contextPeak
      : Math.max(current.contextPeak, foldedOlder.contextPeak),
    contextCompactions: current.statsAuthoritative
      ? current.contextCompactions
      : current.contextCompactions + foldedOlder.contextCompactions,
    turnCount,
    totalUsage,
    hasUsage,
  };
}

export function applyEvent(tl: Timeline, env: EventEnvelope): Timeline {
  if (env.seq <= tl.lastSeq) return tl;
  const firstSeq = tl.firstSeq === null ? env.seq : Math.min(tl.firstSeq, env.seq);
  const ev = env.event;
  const t: Timeline = {
    ...tl,
    firstSeq,
    lastSeq: env.seq,
    lastChatSeq: ev.type === "native_agents_updated" ? tl.lastChatSeq : env.seq,
  };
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
        timing: markStreamInterruption(turn.timing),
        parts: [
          ...turn.parts,
          { kind: "steer", id: `steer:${env.seq}`, text: ev.text, images: ev.images, ts: env.ts },
        ],
      }));
    }
    case "turn_started": {
      const c = closeOpen(t);
      return {
        ...push(c, newTurn(c, env, ev.kind === "compact")),
        open: c.entries.length,
        userPending: false,
      };
    }
    case "native_agents_updated": {
      // 历史页可能从快照开始，允许补建跨页片段；迟到的快照不能重启已结束的回合。
      if (t.open === null && (t.loaded || t.cleared || t.entries.length || t.turnCount)) return t;
      const nativeAgents = [...new Map(ev.agents.map((agent) => [agent.id, agent])).values()];
      return withOpenTurn(t, env, (turn) => ({ ...turn, nativeAgents }));
    }
    case "thinking_delta":
      return withOpenStream(t, env, "think", ev.text);
    case "text_delta":
      return withOpenStream(t, env, "text", ev.text);
    case "tool_started":
      return withOpenTurn(t, env, (turn) => ({
        ...turn,
        lastStreamAt: null,
        timing: markStreamInterruption(turn.timing),
        parts: [
          ...turn.parts,
          {
            kind: "tool",
            id: ev.call_id,
            name: ev.name,
            input: ev.input_summary,
            output: null,
            ok: null,
            startedAt: env.ts,
            durationMs: null,
          },
        ],
      }));
    case "tool_finished":
      return withOpenTurn(t, env, (turn) => {
        let matched = false;
        const next = turn.parts.map((p) => {
          if (p.kind !== "tool" || p.id !== ev.call_id) return p;
          matched = true;
          const nextInput = ev.input_summary?.trim() ? ev.input_summary : p.input;
          return {
            ...p,
            input: nextInput,
            ok: ev.ok,
            output: ev.output_summary,
            durationMs: Math.max(0, env.ts - p.startedAt),
          };
        });
        if (matched) return { ...turn, parts: next };
        // 跨页切分在 tool_started 与 tool_finished 之间时暂存终态，等待向上翻页缝合。
        return {
          ...turn,
          timing: markStreamInterruption(turn.timing),
          parts: [
            ...next,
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
        timing: markStreamInterruption(turn.timing),
        parts: upsertApprovalPart(turn.parts, ev.request, env.ts),
      }));
    case "approval_resolved":
      return resolveOrStash(
        t,
        env,
        ev.approval_id,
        (p) =>
          p.kind === "approval"
            ? {
                ...p,
                decision: ev.decision,
                historySourceId: ev.history_source_id,
                by: ev.resolved_by ?? "human",
                awaitingParent: false,
                resolvedAt: env.ts,
              }
            : p,
        {
          kind: "approval",
          decision: ev.decision,
          historySourceId: ev.history_source_id,
          by: ev.resolved_by ?? "human",
          resolvedAt: env.ts,
        },
      );
    case "question_requested":
      return withOpenTurn(t, env, (turn) => ({
        ...turn,
        lastStreamAt: null,
        timing: markStreamInterruption(turn.timing),
        parts: upsertQuestionPart(turn.parts, ev.request, env.ts),
      }));
    case "question_resolved":
      return resolveOrStash(
        t,
        env,
        ev.question_id,
        (p) =>
          p.kind === "question"
            ? {
                ...p,
                answer: ev.answer,
                by: ev.resolved_by ?? "human",
                awaitingParent: false,
                resolvedAt: env.ts,
              }
            : p,
        {
          kind: "question",
          answer: ev.answer,
          by: ev.resolved_by ?? "human",
          resolvedAt: env.ts,
        },
      );
    case "request_escalated":
      return resolveOrStash(
        t,
        env,
        ev.request_id,
        (p) =>
          p.kind === "approval" || p.kind === "question" ? { ...p, awaitingParent: false } : p,
        { kind: "escalated" },
      );
    case "context_updated": {
      if (ev.measured === false && !ev.reset) return t;
      const measured = ev.measured !== false;
      const counted = env.seq > t.statsSeq;
      return {
        ...t,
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
    case "session_cleared":
      return {
        ...EMPTY_TIMELINE,
        loaded: t.loaded,
        cleared: true,
        lastSeq: env.seq,
        lastChatSeq: env.seq,
        statsSeq: env.seq,
        statsAuthoritative: t.statsAuthoritative,
        context: 0,
        contextHistory: [
          { seq: env.seq, ts: env.ts, used: 0, limit: 0, reset: "clear", measured: false },
        ],
      };
    case "agent_switched": {
      const c = closeOpen(t);
      const hasContext =
        Boolean(ev.handoff_path) || c.entries.some((e) => e.kind === "user" || e.kind === "turn");
      const target = `${VENDOR_NAME[ev.to_provider]} · ${ev.to_model}`;
      const suffix = ev.resumed
        ? "（待恢复原线程）"
        : ev.handoff_path
          ? "（已归档历史）"
          : hasContext
            ? "（待续接对话）"
            : "";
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
          text: `已切换至 ${target}${suffix}`,
          switched: {
            provider: ev.to_provider,
            model: ev.to_model,
            handoffPath: ev.handoff_path ?? null,
            hasContext,
            resumed: ev.resumed ?? false,
          },
        }),
        context: null,
        statsSeq: Math.max(c.statsSeq, env.seq),
        contextHistory: nextHistory,
      };
    }
    default:
      return t;
  }
}

function push(t: Timeline, entry: Entry): Timeline {
  return { ...t, entries: [...t.entries, entry] };
}

function replaceAt(t: Timeline, index: number, entry: Entry): Timeline {
  const entries = t.entries.slice();
  entries[index] = entry;
  return { ...t, entries };
}

function openTurn(t: Timeline): TurnEntry | null {
  const e = t.open === null ? undefined : t.entries[t.open];
  return e?.kind === "turn" ? e : null;
}

function newTurn(t: Timeline, env: EventEnvelope, isCompact: boolean): TurnEntry {
  return {
    kind: "turn",
    key: `t${env.seq}`,
    turnId: env.event.type === "turn_started" ? env.event.turn_id : undefined,
    hasStart: env.event.type === "turn_started",
    ts: env.ts,
    parts: [],
    state: "live",
    error: null,
    finishedAt: null,
    durationMs: 0,
    waitMs: 0,
    provider: null,
    model: null,
    usage: null,
    retry: t.userPending ? t.lastUser : null,
    // 仅由协议显式标注 `kind === "compact"` 的回合才记为压缩回合，绝不靠启发式误吞正文。
    compactFrom: isCompact ? (t.context ?? 0) : null,
    genMs: 0,
    genEstTokens: 0,
    lastStreamAt: null,
    streamSamples: [],
    timing: EMPTY_TIMING,
  };
}

/** 对当前回合做整体更新；回合尚未开始（如断线补齐从中途开始）时补建一个。 */
function withOpenTurn(
  t: Timeline,
  env: EventEnvelope,
  update: (turn: TurnEntry) => TurnEntry,
): Timeline {
  let base = t;
  let turn = openTurn(base);
  if (!turn) {
    turn = newTurn(base, env, false);
    base = { ...push(base, turn), open: base.entries.length, userPending: false };
  }
  return replaceAt(base, base.open ?? 0, update(turn));
}

/** 追加思考或正文增量，并同步累计活跃吐字耗时、滑窗样本与首/末输出时间锚点。 */
function withOpenStream(
  t: Timeline,
  env: EventEnvelope,
  kind: "think" | "text",
  text: string,
): Timeline {
  return withOpenTurn(t, env, (turn) => {
    const { visibleDelta, hasNonWhitespace } = extractStreamDelta(turn.parts, kind, text);
    const stream = recordStreamTiming(turn, env.ts, kind, visibleDelta, hasNonWhitespace);
    return { ...turn, parts: appendText(turn.parts, kind, text, env.seq), ...stream };
  });
}

function appendText(parts: Part[], kind: "think" | "text", text: string, seq: number): Part[] {
  const last = parts[parts.length - 1];
  if (last && last.kind === kind)
    return [...parts.slice(0, -1), { ...last, text: last.text + text }];
  return [...parts, { kind, id: `${kind}${seq}`, text }];
}

function resolveOrStash(
  t: Timeline,
  env: EventEnvelope,
  id: string,
  patch: (p: Part) => Part,
  orphan: import("./types").OrphanDecision,
): Timeline {
  for (let i = t.entries.length - 1; i >= 0; i -= 1) {
    const e = t.entries[i];
    if (e?.kind !== "turn") continue;
    const idx = e.parts.findIndex(
      (p) => (p.kind === "approval" || p.kind === "question") && p.id === id,
    );
    if (idx < 0) continue;
    const parts = e.parts.slice();
    const target = parts[idx];
    if (target) parts[idx] = patch(target);
    return replaceAt(t, i, { ...e, parts });
  }
  return withOpenTurn(t, env, (turn) => ({
    ...turn,
    orphanDecisions: { ...(turn.orphanDecisions ?? {}), [id]: orphan },
  }));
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

function finishTurn(
  t: Timeline,
  env: EventEnvelope,
  ev: Extract<Event, { type: "turn_finished" }>,
): Timeline {
  const counted = env.seq > t.statsSeq;
  const nextStats: Pick<Timeline, "turnCount" | "totalUsage" | "hasUsage" | "statsSeq"> = counted
    ? {
        turnCount: t.turnCount + 1,
        totalUsage: ev.usage ? addUsage(t.totalUsage, ev.usage) : t.totalUsage,
        hasUsage: t.hasUsage || ev.usage !== null,
        statsSeq: Math.max(t.statsSeq, env.seq),
      }
    : {
        turnCount: t.turnCount,
        totalUsage: t.totalUsage,
        hasUsage: t.hasUsage,
        statsSeq: t.statsSeq,
      };
  const state = ev.interrupted ? "stopped" : ev.ok ? "done" : "error";
  const turn = openTurn(t);
  if (!turn || t.open === null) {
    const base = { ...t, ...nextStats };
    // 历史页恰好落在 turn_finished 边界时，保留无起点残片等待向上翻页缝合。
    if (!t.loaded && !t.cleared && t.entries.length === 0 && t.turnCount === 0) {
      return push(base, {
        ...newTurn(t, env, false),
        turnId: ev.turn_id,
        state,
        error: state === "error" ? (ev.error ?? { code: "turn_failed", detail: "" }) : null,
        finishedAt: env.ts,
        durationMs: ev.duration_ms ?? 0,
        waitMs: ev.wait_ms ?? 0,
        provider: ev.provider ?? null,
        model: ev.model ?? null,
        usage: ev.usage ?? null,
      });
    }
    return ev.error
      ? push(base, { kind: "error", key: `e${env.seq}`, ts: env.ts, error: ev.error })
      : base;
  }
  if (turn.compactFrom !== null && state === "done" && turn.parts.length === 0) {
    const text =
      t.context === null || turn.compactFrom === 0
        ? "上下文已压缩"
        : `上下文已压缩 · ${tokens(turn.compactFrom)} → ${tokens(t.context)}`;
    return {
      ...replaceAt(t, t.open, { kind: "note", key: turn.key, ts: env.ts, text }),
      ...nextStats,
      open: null,
    };
  }
  const finished: TurnEntry = {
    ...turn,
    parts: settlePending(turn.parts, state === "done"),
    state,
    error: state === "error" ? (ev.error ?? { code: "turn_failed", detail: "" }) : null,
    finishedAt: env.ts,
    durationMs: ev.duration_ms ?? 0,
    waitMs: ev.wait_ms ?? 0,
    provider: ev.provider ?? null,
    model: ev.model ?? null,
    usage: ev.usage ?? null,
    lastStreamAt: null,
    streamSamples: [],
  };
  return { ...replaceAt(t, t.open, finished), ...nextStats, open: null };
}
